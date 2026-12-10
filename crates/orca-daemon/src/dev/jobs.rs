//! Background jobs for instance operations, with a step list the UI and CLI
//! render as progress ("Start shared services ✓, Build and start …").

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde::Serialize;
use tokio::sync::Mutex;

/// Keep at most this many finished jobs around for inspection.
const MAX_JOBS: usize = 50;
/// Cap log lines per job so a chatty build can't grow memory without bound.
const MAX_LOG_LINES: usize = 4000;

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub key: &'static str,
    pub label: &'static str,
    pub status: StepStatus,
    /// One line of result or error, shown under the step.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Running,
    Succeeded,
    Failed,
    /// Stopped by `POST /dev/jobs/{id}/cancel`.
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub id: String,
    pub project: String,
    pub instance: Option<String>,
    pub action: String,
    pub status: JobStatus,
    pub steps: Vec<Step>,
    pub log: Vec<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    /// Arbitrary result for the caller (URLs, env path …).
    pub result: Option<serde_json::Value>,
    #[serde(skip)]
    control: Arc<Control>,
}

/// What a cancel needs: the flag the job's commands check, and the
/// processes it runs now.
#[derive(Debug, Default)]
struct Control {
    cancelled: std::sync::atomic::AtomicBool,
    pids: std::sync::Mutex<Vec<u32>>,
}

/// A process a job runs, killed (with its process group on Unix) when the
/// job is cancelled; forgotten when this is dropped.
pub struct Running {
    control: Arc<Control>,
    pid: u32,
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(mut pids) = self.control.pids.lock() {
            pids.retain(|p| *p != self.pid);
        }
    }
}

type Registry = Mutex<Vec<Arc<Mutex<Job>>>>;

fn registry() -> &'static Registry {
    static JOBS: OnceLock<Registry> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Handle a running operation uses to report progress.
#[derive(Clone)]
pub struct JobHandle(Arc<Mutex<Job>>);

impl JobHandle {
    pub async fn create(
        project: &str,
        instance: Option<&str>,
        action: &str,
        steps: &[(&'static str, &'static str)],
    ) -> Self {
        let id = format!("{:012x}", rand::random::<u64>() & 0xffff_ffff_ffff);
        let job = Job {
            id,
            project: project.to_string(),
            instance: instance.map(str::to_string),
            action: action.to_string(),
            status: JobStatus::Running,
            steps: steps
                .iter()
                .map(|(key, label)| Step {
                    key,
                    label,
                    status: StepStatus::Pending,
                    detail: None,
                })
                .collect(),
            log: Vec::new(),
            error: None,
            started_at: chrono::Utc::now().to_rfc3339(),
            finished_at: None,
            result: None,
            control: Arc::default(),
        };
        let handle = Arc::new(Mutex::new(job));
        let mut reg = registry().lock().await;
        reg.push(handle.clone());
        // Drop the oldest finished jobs beyond the cap.
        while reg.len() > MAX_JOBS {
            let Some(pos) = futures::future::join_all(reg.iter().map(|j| async { j.lock().await.status }))
                .await
                .iter()
                .position(|s| *s != JobStatus::Running)
            else {
                break;
            };
            reg.remove(pos);
        }
        JobHandle(handle)
    }

    pub async fn snapshot(&self) -> Job {
        self.0.lock().await.clone()
    }

    pub async fn start(&self, key: &str) {
        self.set(key, StepStatus::Running, None).await;
    }

    pub async fn done(&self, key: &str, detail: Option<String>) {
        self.set(key, StepStatus::Done, detail).await;
    }

    pub async fn skip(&self, key: &str, detail: &str) {
        self.set(key, StepStatus::Skipped, Some(detail.to_string())).await;
    }

    async fn set(&self, key: &str, status: StepStatus, detail: Option<String>) {
        let mut job = self.0.lock().await;
        if let Some(step) = job.steps.iter_mut().find(|s| s.key == key) {
            step.status = status;
            if detail.is_some() {
                step.detail = detail;
            }
        }
    }

    pub async fn log(&self, line: impl Into<String>) {
        let mut job = self.0.lock().await;
        job.log.push(line.into());
        if job.log.len() > MAX_LOG_LINES {
            let excess = job.log.len() - MAX_LOG_LINES;
            job.log.drain(..excess);
        }
    }

    /// Whether the job was cancelled: its commands stop, and nothing new starts.
    pub async fn is_cancelled(&self) -> bool {
        self.0
            .lock()
            .await
            .control
            .cancelled
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Prepare a command the job runs so a cancel can stop it and what it
    /// starts: its own process group on Unix.
    pub fn prepare(cmd: &mut tokio::process::Command) {
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(not(unix))]
        let _ = cmd;
    }

    /// Note a process the job started (made with [`JobHandle::prepare`]),
    /// for a cancel to kill. Fails when the job was cancelled already; the
    /// process is killed then.
    pub async fn track(&self, pid: Option<u32>) -> anyhow::Result<Option<Running>> {
        let control = self.0.lock().await.control.clone();
        let Some(pid) = pid else { return Ok(None) };
        if control.cancelled.load(std::sync::atomic::Ordering::SeqCst) {
            kill_tree(pid);
            anyhow::bail!("cancelled");
        }
        control.pids.lock().unwrap_or_else(|e| e.into_inner()).push(pid);
        Ok(Some(Running { control, pid }))
    }

    /// Mark the running step failed and the job finished with an error.
    /// A cancelled job stays cancelled.
    pub async fn fail(&self, err: &anyhow::Error) {
        let msg = format!("{err:#}");
        let mut job = self.0.lock().await;
        if job.status == JobStatus::Cancelled {
            return;
        }
        if let Some(step) = job.steps.iter_mut().find(|s| s.status == StepStatus::Running) {
            step.status = StepStatus::Failed;
            step.detail = Some(msg.clone());
        }
        for step in job.steps.iter_mut().filter(|s| s.status == StepStatus::Pending) {
            step.status = StepStatus::Skipped;
        }
        job.status = JobStatus::Failed;
        job.error = Some(msg);
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    }

    pub async fn succeed(&self, result: Option<serde_json::Value>) {
        let mut job = self.0.lock().await;
        if job.status == JobStatus::Cancelled {
            return;
        }
        job.status = JobStatus::Succeeded;
        job.result = result;
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
    }
}

pub async fn get(id: &str) -> Option<Job> {
    let reg = registry().lock().await;
    for j in reg.iter() {
        let job = j.lock().await;
        if job.id == id {
            return Some(job.clone());
        }
    }
    None
}

/// Cancel a running job: kill the processes it runs, and mark it and its
/// running step cancelled. `None`: no such job. A finished job is returned
/// as it is.
pub async fn cancel(id: &str) -> Option<Job> {
    let handle = {
        let reg = registry().lock().await;
        let mut found = None;
        for j in reg.iter() {
            if j.lock().await.id == id {
                found = Some(j.clone());
                break;
            }
        }
        found?
    };
    let pids = {
        let mut job = handle.lock().await;
        if job.status != JobStatus::Running {
            return Some(job.clone());
        }
        job.control.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        job.status = JobStatus::Cancelled;
        job.error = Some("Cancelled".into());
        job.finished_at = Some(chrono::Utc::now().to_rfc3339());
        for step in job.steps.iter_mut() {
            match step.status {
                StepStatus::Running => {
                    step.status = StepStatus::Failed;
                    step.detail = Some("Cancelled".into());
                }
                StepStatus::Pending => step.status = StepStatus::Skipped,
                _ => {}
            }
        }
        job.log.push("Cancelled".into());
        job.control.pids.lock().unwrap_or_else(|e| e.into_inner()).clone()
    };
    for pid in pids {
        kill_tree(pid);
    }
    Some(handle.lock().await.clone())
}

/// Kill a process and what it started: its process group on Unix (the job's
/// commands lead their own), its process tree on Windows.
fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: plain signal sends; a negative pid names the process group.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGTERM);
            libc::kill(pid as i32, libc::SIGTERM);
        }
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            // SAFETY: as above.
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .output();
    }
}

/// Jobs for a project, newest first, without their logs.
pub async fn list(project: Option<&str>) -> Vec<Job> {
    let reg = registry().lock().await;
    let mut out = Vec::new();
    for j in reg.iter().rev() {
        let job = j.lock().await;
        if project.is_none_or(|p| job.project == p) {
            let mut copy = job.clone();
            copy.log.clear();
            out.push(copy);
        }
    }
    out
}

/// The running job for an instance, if any.
pub async fn running_for(project: &str, instance: &str) -> Option<String> {
    let reg = registry().lock().await;
    for j in reg.iter().rev() {
        let job = j.lock().await;
        if job.status == JobStatus::Running && job.project == project && job.instance.as_deref() == Some(instance) {
            return Some(job.id.clone());
        }
    }
    None
}

/// Per-key async locks (per project, per instance).
pub struct Locks(Mutex<HashMap<String, Arc<Mutex<()>>>>);

impl Locks {
    pub fn get() -> &'static Locks {
        static LOCKS: OnceLock<Locks> = OnceLock::new();
        LOCKS.get_or_init(|| Locks(Mutex::new(HashMap::new())))
    }

    pub async fn lock(&self, key: &str) -> tokio::sync::OwnedMutexGuard<()> {
        let m = {
            let mut map = self.0.lock().await;
            map.entry(key.to_string()).or_default().clone()
        };
        m.lock_owned().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cancel_kills_the_running_command_and_marks_the_job() {
        let job = JobHandle::create("p", Some("i"), "up", &[("a", "First"), ("b", "Second")]).await;
        job.start("a").await;
        let mut cmd = tokio::process::Command::new("sh");
        // A child of the shell too: the whole group goes.
        cmd.args(["-c", "sleep 30 & sleep 30; wait"]);
        JobHandle::prepare(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let running = job.track(child.id()).await.unwrap();
        let id = job.snapshot().await.id;

        let after = cancel(&id).await.unwrap();
        assert_eq!(after.status, JobStatus::Cancelled);
        assert_eq!(after.steps[0].status, StepStatus::Failed);
        assert_eq!(after.steps[1].status, StepStatus::Skipped);
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait())
            .await
            .expect("the command was killed")
            .unwrap();
        assert!(!status.success());
        drop(running);

        // What the job does next doesn't undo the cancel, and starts nothing.
        job.fail(&anyhow::anyhow!("compose failed")).await;
        assert_eq!(job.snapshot().await.status, JobStatus::Cancelled);
        assert!(job.is_cancelled().await);
        let mut cmd = tokio::process::Command::new("sleep");
        cmd.arg("30");
        JobHandle::prepare(&mut cmd);
        let mut late = cmd.spawn().unwrap();
        assert!(job.track(late.id()).await.is_err());
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), late.wait())
            .await
            .unwrap();

        // A finished job is left as it is.
        assert_eq!(cancel(&id).await.unwrap().status, JobStatus::Cancelled);
        assert!(cancel("nope").await.is_none());
    }
}
