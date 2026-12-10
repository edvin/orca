import { createSignal, createEffect, onMount, onCleanup, For, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type { EnvironmentStatus, HealthCheck, MachineInfo, SystemHealth } from "../lib/types";
import { useRefresh } from "../lib/useRefresh";
import { useHealth } from "../lib/healthStore";
import { formatBytes } from "../lib/format";
import { showToast } from "../components/Toast";
import { confirm, confirmDanger } from "../components/ConfirmDialog";
import { logError } from "../lib/activityStore";
import DockerDesktopMove from "../components/DockerDesktopMove";
import EngineHelp from "../components/EngineHelp";
import { engineApi, isWindows, setupAction } from "../lib/engine";
import { msg, t, tn } from "../lib/i18n";

export default function EnvironmentPage() {
  const [status, setStatus] = createSignal<EnvironmentStatus | null>(null);
  // Why the checks couldn't load, so the page says so instead of loading forever.
  const [statusError, setStatusError] = createSignal<string | null>(null);
  const [loading, setLoading] = createSignal(true);
  const [machine, setMachine] = createSignal<MachineInfo | null>(null);
  const [health, setHealth] = createSignal<SystemHealth | null>(null);

  // The engine Orca uses (macOS): "Orca", or one picked in Settings.
  const [engineName, setEngineName] = createSignal<string | null>(null);

  const isMacOS = () => navigator.platform.includes("Mac");

  // Action dialog state
  const [actionDialogOpen, setActionDialogOpen] = createSignal(false);
  const [actionName, setActionName] = createSignal("");
  const [actionRunning, setActionRunning] = createSignal(false);
  const [actionLog, setActionLog] = createSignal("");
  const [actionSuccess, setActionSuccess] = createSignal<boolean | null>(null);
  let mouseDownOnOverlay = false;
  let logRef: HTMLPreElement | undefined;
  // One click runs one fix: set from the first click (before its confirm)
  // until the fix has finished.
  let fixInFlight = false;
  // Seconds the running fix has taken, shown while it runs.
  const [actionElapsed, setActionElapsed] = createSignal(0);
  let elapsedTimer: ReturnType<typeof setInterval> | undefined;
  onCleanup(() => clearInterval(elapsedTimer));

  // Tauri listener handles for env-fix streaming. Kept at component scope so
  // a fast unmount or a subsequent runFix invocation can tear them down
  // synchronously — preventing leaked listeners.
  let unlistenFixLine: UnlistenFn | null = null;
  let unlistenFixDone: UnlistenFn | null = null;
  const teardownFixListeners = () => {
    try { unlistenFixLine?.(); } catch {}
    try { unlistenFixDone?.(); } catch {}
    unlistenFixLine = null;
    unlistenFixDone = null;
  };
  onCleanup(teardownFixListeners);

  createEffect(() => {
    actionLog();
    if (logRef) logRef.scrollTop = logRef.scrollHeight;
  });

  // `quiet`: refresh what's shown without the loading state, for the
  // updates below.
  const refresh = async (quiet = false) => {
    if (!quiet) setLoading(true);
    try {
      const [envRes, machineRes, healthRes, ddRes] = await Promise.allSettled([
        invoke("env_status"),
        invoke("get_machine_info"),
        invoke("system_health"),
        engineApi.status(),
      ]);
      if (envRes.status === "fulfilled") {
        setStatus(envRes.value as EnvironmentStatus);
        setStatusError(null);
      } else {
        setStatusError(String(envRes.reason) || t("The environment checks did not load."));
      }
      if (machineRes.status === "fulfilled") setMachine(machineRes.value as MachineInfo);
      if (healthRes.status === "fulfilled") setHealth(healthRes.value as SystemHealth);
      if (ddRes.status === "fulfilled" && ddRes.value) setEngineName(ddRes.value.name);
      // If all three failed, show a fallback state so the page isn't stuck on loading
      if (envRes.status === "rejected" && machineRes.status === "rejected" && healthRes.status === "rejected") {
        setHealth({ docker_connected: false, docker_version: null, disk_usage: null, system_resources: null, warnings: [t("Could not reach Docker. The setup wizard below will help you get started.")] } as SystemHealth);
      }
    } catch {
      // Don't show toast for expected failures during first setup
    } finally {
      setLoading(false);
    }
  };

  useRefresh(() => void refresh());

  // The title bar and status bar read the app's shared health poll. This
  // page's checks were read once, so after a restart the header could say
  // Running while the page still showed the engine starting and the VM
  // "Broken". Follow the shared poll: when it sees the engine come up or go
  // away, read the checks again; and while the engine isn't connected,
  // read them every few seconds.
  const { health: sharedHealth } = useHealth();
  const startingIn = (h: SystemHealth | null | undefined) =>
    !!h?.warnings?.some((w) => w.startsWith("Orca's engine is starting"));
  let quietRefreshing = false;
  const quietRefresh = async () => {
    if (quietRefreshing || loading() || actionRunning()) return;
    quietRefreshing = true;
    try { await refresh(true); } finally { quietRefreshing = false; }
  };
  createEffect(() => {
    const shared = sharedHealth();
    const mine = health();
    if (!shared || !mine) return;
    if (shared.docker_connected !== mine.docker_connected || startingIn(shared) !== startingIn(mine)) {
      void quietRefresh();
    }
  });
  onMount(() => {
    const timer = setInterval(() => {
      if (health() && health()!.docker_connected !== true) void quietRefresh();
    }, 5000);
    onCleanup(() => clearInterval(timer));
  });

  const runFix = async (action: string, checkName: string) => {
    if (fixInFlight || actionRunning()) return;
    fixInFlight = true;
    try {
      await runFixOnce(action, checkName);
    } finally {
      fixInFlight = false;
    }
  };

  const runFixOnce = async (action: string, checkName: string) => {
    // Destructive actions are confirmed here (not at each call site) so every
    // entry point — the header button AND a health-check Fix button that wires
    // straight to runFix — gets the same guard.
    if (action === "recreate_lima_orca") {
      const ok = await confirmDanger({
        title: t("Recreate Docker VM?"),
        message: t(
          "This permanently deletes the existing Lima VM and rebuilds it on Ubuntu 26.04 with vsock networking. Containers, images, and volumes inside it will be lost — you'll re-pull and re-run them.",
        ),
        confirmLabel: t("Recreate VM"),
      });
      if (!ok) return;
    }
    if (action === "recreate_wsl_engine") {
      const ok = await confirmDanger({
        title: t("Rebuild Orca's engine?"),
        message: t(
          "This deletes Orca's WSL distro and makes it again from Ubuntu's newest WSL image. Containers, images and volumes inside it will be lost. Your own distros aren't touched.",
        ),
        confirmLabel: t("Rebuild"),
      });
      if (!ok) return;
    }
    if (action === "update_docker_engine") {
      const ok = await confirm({
        title: t("Update Docker Engine?"),
        message: t(
          "Docker restarts inside the VM. Running containers stop for a moment and are started again. Containers, images and volumes are kept.",
        ),
        confirmLabel: t("Update"),
      });
      if (!ok) return;
    }

    // Tear down any listeners from a previous runFix to avoid accumulation
    // on re-entry.
    teardownFixListeners();

    setActionName(checkName);
    setActionLog("");
    setActionRunning(true);
    setActionSuccess(null);
    setActionDialogOpen(true);
    setActionElapsed(0);
    const started = Date.now();
    clearInterval(elapsedTimer);
    elapsedTimer = setInterval(() => setActionElapsed(Math.floor((Date.now() - started) / 1000)), 1000);

    // Resolver for the done promise, captured so we can synchronously
    // register both listeners up front (matching XTerminal.tsx's pattern).
    let resolveDone: (success: boolean) => void = () => {};
    const donePromise = new Promise<boolean>((resolve) => { resolveDone = resolve; });

    // Whether the streaming fix was started. Once it was, the fix runs in the
    // daemon whatever happens here, so it is never started a second time: a
    // slow fix (recreating the VM) used to hit a 10-minute timeout and run
    // again through the fallback below.
    let streamStarted = false;
    try {
      // Await both subscriptions BEFORE kicking off the streaming invoke.
      // Store unlisten handles in component-scoped lets so onCleanup can
      // reach them even if we never return from the awaits below.
      unlistenFixLine = await listen<string>("env-fix-line", (event) => {
        setActionLog((prev) => prev + event.payload + "\n");
      });
      unlistenFixDone = await listen<string>("env-fix-done", (event) => {
        resolveDone(event.payload === "success");
      });

      // Start the streaming fix (returns immediately, events stream in)
      await invoke("env_fix_stream", { action });
      streamStarted = true;

      // Wait for completion (events arrive as each step runs), however long
      // it takes; the stream reports an error if the connection drops.
      setActionSuccess(await donePromise);
    } catch (e) {
      if (streamStarted) {
        logError(`Environment fix stream error for ${checkName}: ${e}`);
        setActionLog((prev) => prev + `\n${t("Error: {error}", { error: String(e) })}\n`);
        setActionSuccess(false);
        return;
      }
      // Streaming couldn't start: fall back to non-streaming invoke
      logError(`Environment fix stream error for ${checkName}: ${e}`);
      try {
        setActionLog((prev) => prev || "");
        setActionLog((prev) => prev + (prev ? `\n${t("Falling back to direct method...")}\n\n` : `${t("Setting up...")}\n\n`));
        const result = (await invoke("env_fix", { action })) as { output: string };
        setActionLog((prev) => prev + (result.output || `${t("Setup completed.")}\n`));
        setActionSuccess(true);
      } catch (e2) {
        logError(`Environment fix failed for ${checkName}: ${e2}`);
        setActionLog((prev) => prev + `\n${t("Error: {error}", { error: String(e2) })}\n`);
        setActionSuccess(false);
      }
    } finally {
      teardownFixListeners();
      clearInterval(elapsedTimer);
      setActionRunning(false);
      // Auto-restart daemon after successful fix (Docker may have been restarted)
      if (actionSuccess()) {
        setActionLog((prev) => prev + `\n>>> ${t("Restarting Orca daemon...")}\n`);
        try {
          await invoke("stop_daemon");
          await new Promise(r => setTimeout(r, 2000));
          await invoke("start_daemon");
          await new Promise(r => setTimeout(r, 3000));
          setActionLog((prev) => prev + `>>> ${t("Daemon restarted successfully.")}\n`);
        } catch {
          setActionLog((prev) => prev + `>>> ${t("Daemon restart failed. Close and reopen Orca Desktop.")}\n`);
        }
        await refresh();
      }
    }
  };

  const closeActionDialog = async () => {
    setActionDialogOpen(false);
    if (actionSuccess()) {
      showToast(t("Restarting Orca daemon to reconnect to Docker..."), "info");
      try {
        await invoke("stop_daemon");
        await new Promise(r => setTimeout(r, 2000));
        await invoke("start_daemon");
        await new Promise(r => setTimeout(r, 3000));
      } catch {}
      showToast(t("Daemon restarted"), "success");
    }
    await refresh();
  };

  const handleOverlayMouseDown = (e: MouseEvent) => {
    mouseDownOnOverlay = (e.target as HTMLElement).classList.contains("modal-overlay");
  };

  const handleOverlayClick = (e: MouseEvent) => {
    if (mouseDownOnOverlay && (e.target as HTMLElement).classList.contains("modal-overlay") && !actionRunning()) closeActionDialog();
    mouseDownOnOverlay = false;
  };

  onMount(() => void refresh());

  const statusColor = (check: HealthCheck) => {
    switch (check.status) {
      case "Pass": return "#3fb950";
      case "Warning": return "#d29922";
      case "Fail": return "#f85149";
    }
  };

  const platformLabel = (p: string) => {
    switch (p) {
      case "linux": return "Linux";
      case "macos": return "macOS";
      case "windows": return "Windows";
      default: return p;
    }
  };

  // A fix button names what it does.
  const fixLabel = (action: string, fallback: string) =>
    ({
      rescue_lima_orca: t("Rescue"),
      repair_lima_orca: t("Repair"),
      recreate_lima_orca: t("Recreate"),
      update_docker_engine: t("Update"),
      setup_docker_cli: t("Set up"),
    })[action] ?? fallback;
  // The engine's own trouble (not "set it up"): System Health offers the
  // VM's console and AI help with it.
  const engineTrouble = () =>
    status()?.checks.some((c) => c.status !== "Pass" && ["rescue_lima_orca", "repair_lima_orca"].includes(c.fix_action ?? ""));
  const engineStarting = () => health()?.warnings?.some((w) => w.startsWith("Orca's engine is starting"));

  const passCount = () => status()?.checks.filter(c => c.status === "Pass").length || 0;
  const totalCount = () => status()?.checks.length || 0;

  // Diagnose dialog
  const [diagnoseOpen, setDiagnoseOpen] = createSignal(false);
  const [diagnoseLog, setDiagnoseLog] = createSignal("");
  const [diagnoseRunning, setDiagnoseRunning] = createSignal(false);
  const [diagnoseResult, setDiagnoseResult] = createSignal<boolean | null>(null);

  const [restartingOrca, setRestartingOrca] = createSignal(false);
  const [restartingDocker, setRestartingDocker] = createSignal(false);

  const _restartOrcaDaemon = async () => {
    setRestartingOrca(true);
    try {
      showToast(t("Restarting Orca daemon..."), "info");
      await invoke("stop_daemon");
      await new Promise(r => setTimeout(r, 1500));
      await invoke("start_daemon");
      await new Promise(r => setTimeout(r, 2000));
      showToast(t("Orca daemon restarted"), "success");
      await refresh();
    } catch (e) {
      logError(`Failed to restart Orca daemon: ${e}`);
      showToast(t("Restart failed: {error}", { error: String(e) }), "error");
    } finally {
      setRestartingOrca(false);
    }
  };

  const restartDocker = async () => {
    setRestartingDocker(true);
    try {
      showToast(t("Restarting Docker and Orca daemon..."), "info");

      // Restart Docker through the daemon while it still runs: the Lima VM
      // on macOS, Docker in WSL2 on Windows, the docker service on Linux.
      try { await invoke("env_fix", { action: "start_docker" }); } catch (e) { logError(`Restarting Docker: ${e}`); }

      // Then restart the Orca daemon so it connects to the fresh Docker.
      try { await invoke("stop_daemon"); } catch {}
      await new Promise(r => setTimeout(r, 1000));

      // Start the Orca daemon (it will connect to the fresh Docker)
      try { await invoke("start_daemon"); } catch {}
      await new Promise(r => setTimeout(r, 3000));

      showToast(t("Docker and Orca daemon restarted"), "success");
      await refresh();
    } catch (e) {
      logError(`Failed to restart Docker: ${e}`);
      showToast(t("Docker restart failed: {error}", { error: String(e) }), "error");
    } finally {
      setRestartingDocker(false);
    }
  };

  const runDiagnose = async () => {
    setDiagnoseLog(`${t("Testing connection methods...")}\n\n`);
    setDiagnoseRunning(true);
    setDiagnoseResult(null);
    setDiagnoseOpen(true);
    try {
      const result = (await invoke("reconnect_runtime")) as {
        connected: boolean;
        method?: string;
        version?: string;
        log: string[];
      };
      setDiagnoseLog(result.log.join("\n"));
      setDiagnoseResult(result.connected);

      // If Docker was found, the daemon hot-swapped the connection — just refresh
      if (result.connected) {
        await refresh();
      }
    } catch (e) {
      logError(`Connection diagnostics failed: ${e}`);
      setDiagnoseLog(t("Failed to run diagnostics: {error}", { error: String(e) }));
      setDiagnoseResult(false);
    } finally {
      setDiagnoseRunning(false);
    }
  };

  return (
    <div>
      <div class="page-header">
        <h1 class="page-title">{t("System Health")}</h1>
        <div class="page-actions">
          <Show when={!health()?.docker_connected}>
            <button class="btn btn-primary" disabled={actionRunning()} onClick={() => {
              runFix(setupAction(), msg("Docker Setup"));
            }}>
              {t("Set up Docker")}
            </button>
          </Show>
          <Show when={navigator.platform.includes("Mac")}>
            <button
              class="btn"
              disabled={actionRunning()}
              onClick={() => runFix("recreate_lima_orca", msg("Recreate Docker VM"))}
            >
              {t("Recreate VM")}
            </button>
          </Show>
          <Show when={isWindows()}>
            <button
              class="btn"
              disabled={actionRunning()}
              onClick={() => runFix("recreate_wsl_engine", msg("Rebuild Orca's engine"))}
            >
              {t("Rebuild engine")}
            </button>
          </Show>
          <button class="btn" onClick={restartDocker} disabled={restartingDocker() || restartingOrca()}>
            {restartingDocker() ? t("Restarting...") : t("Restart Docker & Orca")}
          </button>
          <button class="btn" onClick={runDiagnose}>
            {t("Diagnose")}
          </button>
          <button class="btn" onClick={() => void refresh()} disabled={loading()}>
            {loading() ? t("Checking...") : t("Re-check")}
          </button>
        </div>
      </div>

      <Show when={!status() && statusError()}>
        <div class="card" style={{ "max-width": "800px", "margin-bottom": "16px", "border-color": "rgba(248,81,73,0.4)" }}>
          <div style={{ color: "#f85149", "font-weight": "600", "font-size": "14px", "margin-bottom": "6px" }}>{t("System Health could not load")}</div>
          <div style={{ color: "#c9d1d9", "font-size": "13px" }}>{statusError()}</div>
          <button class="btn btn-sm" style={{ "margin-top": "10px" }} onClick={() => void refresh()}>{t("Try again")}</button>
        </div>
      </Show>
      <Show
        when={status()}
        fallback={
          <div style={{ display: statusError() ? "none" : "flex", "flex-direction": "column", gap: "16px", "max-width": "800px" }}>
            <div class="skeleton-card" style={{ height: "120px" }}><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line" /><div class="skeleton-line skeleton-line-medium" /></div>
            <div style={{ display: "grid", "grid-template-columns": "1fr 1fr", gap: "12px" }}>
              <div class="skeleton-card" style={{ height: "80px" }}><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></div>
              <div class="skeleton-card" style={{ height: "80px" }}><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></div>
            </div>
          </div>
        }
      >
        {(s) => (
          <div>
            {/* Docker Desktop's things (and on Windows an earlier Orca's Docker), until brought over or left */}
            <DockerDesktopMove onSetup={() => runFix(setupAction(), msg("Docker Setup"))} onMoved={() => void refresh()} />
            <Show when={isWindows()}>
              <DockerDesktopMove from="earlier" onSetup={() => runFix(setupAction(), msg("Docker Setup"))} onMoved={() => void refresh()} />
            </Show>

            {/* === READY STATE — only show when daemon can actually reach Docker === */}
            <Show when={health()?.docker_connected === true}>
              {/* Hero status card */}
              <div style={{
                background: "linear-gradient(135deg, rgba(63, 185, 80, 0.06) 0%, rgba(88, 166, 255, 0.04) 100%)",
                border: "1px solid rgba(63, 185, 80, 0.15)",
                "border-radius": "12px",
                padding: "32px",
                "margin-bottom": "24px",
                display: "flex",
                "align-items": "center",
                gap: "24px",
              }}>
                {/* Animated checkmark circle */}
                <div style={{
                  width: "56px", height: "56px", "border-radius": "50%",
                  background: "rgba(63, 185, 80, 0.12)",
                  display: "flex", "align-items": "center", "justify-content": "center",
                  "flex-shrink": "0",
                }}>
                  <svg width="28" height="28" viewBox="0 0 24 24" fill="none" stroke="#3fb950" stroke-width="2.5" stroke-linecap="round" stroke-linejoin="round">
                    <polyline points="20 6 9 17 4 12" />
                  </svg>
                </div>
                <div style={{ flex: "1" }}>
                  <div style={{ "font-size": "20px", "font-weight": "700", color: "#e6edf3", "margin-bottom": "4px" }}>
                    {t("All systems operational")}
                  </div>
                  <div style={{ "font-size": "14px", color: "#8b949e", "line-height": "1.5" }}>
                    {platformLabel(s().platform)} {"\u2022"} {t("Runtime: {runtime}", {
                      runtime: isMacOS() || isWindows()
                        ? engineName() === "Orca" || !engineName()
                          ? isWindows() ? "Orca (WSL)" : "Orca (Lima)"
                          : engineName()
                        : s().platform === "linux"
                        ? t("Native Docker")
                        : s().suggested_runtime,
                    })} {"\u2022"} {tn(totalCount(), "{passed}/{count} check passed", "{passed}/{count} checks passed", { passed: passCount() })}
                  </div>
                </div>
              </div>

              {/* Health check grid — filter out irrelevant items */}
              <div style={{ display: "grid", "grid-template-columns": "repeat(auto-fill, minmax(320px, 1fr))", gap: "12px" }}>
                <For each={s().checks.filter(c => {
                  if (c.name.includes("Docker Desktop") && c.status === "Pass" && !c.details) return false;
                  if (c.description?.includes("Not installed") && !c.fix_action) return false;
                  return true;
                })}>
                  {(check) => (
                    <div style={{
                      background: "#161b22",
                      border: `1px solid ${check.status === "Pass" ? "#21262d" : check.status === "Warning" ? "rgba(210, 153, 34, 0.3)" : "rgba(248, 81, 73, 0.3)"}`,
                      "border-radius": "10px",
                      padding: "16px 18px",
                      display: "flex",
                      "align-items": "flex-start",
                      gap: "12px",
                    }}>
                      {/* Status indicator */}
                      <div style={{
                        width: "8px", height: "8px", "border-radius": "50%",
                        background: statusColor(check),
                        "margin-top": "6px", "flex-shrink": "0",
                        "box-shadow": `0 0 8px ${statusColor(check)}40`,
                      }} />
                      <div style={{ flex: "1", "min-width": "0" }}>
                        <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", gap: "8px" }}>
                          <div style={{ "font-weight": "600", "font-size": "13px", color: "#e6edf3" }}>{check.name}</div>
                          <Show when={check.fix_action && check.status !== "Pass"}>
                            <button class="btn btn-sm" style={{ "font-size": "11px", padding: "2px 8px" }}
                              disabled={actionRunning()}
                              onClick={() => runFix(check.fix_action!, check.name)}
                            >{fixLabel(check.fix_action!, t("Fix"))}</button>
                          </Show>
                        </div>
                        <div style={{ "font-size": "12px", color: "#8b949e", "margin-top": "3px", "line-height": "1.4" }}>
                          {check.description}
                        </div>
                        <Show when={check.details}>
                          <div style={{
                            "font-size": "11px", color: "#58a6ff", "margin-top": "4px",
                            "font-family": "'JetBrains Mono NF', monospace", opacity: "0.8",
                          }}>
                            {check.details}
                          </div>
                        </Show>
                      </div>
                    </div>
                  )}
                </For>
              </div>
            </Show>

            {/* Warnings banner */}
            <Show when={health()?.warnings && health()!.warnings.length > 0}>
              <div style={{ "margin-top": "20px" }}>
                <For each={health()!.warnings}>
                  {(warning) => (
                    <div style={{
                      display: "flex",
                      "align-items": "center",
                      gap: "10px",
                      padding: "12px 16px",
                      background: "rgba(210, 153, 34, 0.08)",
                      border: "1px solid rgba(210, 153, 34, 0.25)",
                      "border-radius": "10px",
                      "margin-bottom": "8px",
                      "font-size": "13px",
                      color: "#d29922",
                    }}>
                      <span style={{ "font-size": "16px" }}>{"\u26A0"}</span>
                      <span>{warning}</span>
                    </div>
                  )}
                </For>
              </div>
            </Show>

            {/* System Info — shown when ready */}
            <Show when={s().ready && (machine() || health())}>
              <div style={{ "margin-top": "24px" }}>
                <div style={{ "font-size": "13px", "font-weight": "600", color: "#8b949e", "text-transform": "uppercase", "letter-spacing": "0.5px", "margin-bottom": "12px" }}>
                  {t("System info")}
                </div>
                <div style={{ display: "grid", "grid-template-columns": "repeat(auto-fill, minmax(320px, 1fr))", gap: "12px" }}>
                  <Show when={machine()}>
                    {(m) => (
                      <div style={{ background: "rgba(22, 27, 34, 0.5)", border: "1px solid rgba(255,255,255,0.06)", "border-radius": "10px", padding: "16px 18px" }}>
                        <div style={{ "font-weight": "600", "font-size": "13px", "margin-bottom": "10px" }}>{t("Runtime")}</div>
                        <div class="card-grid" style={{ "font-size": "12px" }}>
                          <span class="card-label">{t("Backend")}</span>
                          <span class="card-value">{m().backend} · {m().config.runtime}</span>
                          <span class="card-label">{t("State")}</span>
                          <span class={`state-badge ${m().state === "Running" ? "state-running" : "state-stopped"}`}>{m().state}</span>
                          <span class="card-label">{t("CPUs")}</span>
                          <span class="card-value">{m().config.cpus}</span>
                          <span class="card-label">{t("Memory")}</span>
                          <span class="card-value">{formatBytes(m().config.memory_mb * 1024 * 1024)}</span>
                        </div>
                      </div>
                    )}
                  </Show>
                  <Show when={health()?.system_resources}>
                    {(res) => (
                      <div style={{ background: "rgba(22, 27, 34, 0.5)", border: "1px solid rgba(255,255,255,0.06)", "border-radius": "10px", padding: "16px 18px" }}>
                        <div style={{ "font-weight": "600", "font-size": "13px", "margin-bottom": "10px" }}>{t("Resources")}</div>
                        <div class="card-grid" style={{ "font-size": "12px" }}>
                          <span class="card-label">{t("Memory")}</span>
                          <span class="card-value">
                            {formatBytes(res().memory_total_bytes - res().memory_available_bytes)} / {formatBytes(res().memory_total_bytes)}
                          </span>
                          <span class="card-label">{t("Disk")}</span>
                          <span class="card-value">
                            {formatBytes(res().disk_total_bytes - res().disk_free_bytes)} / {formatBytes(res().disk_total_bytes)}
                            <span style={{ color: "#6e7681", "margin-left": "4px" }}>({res().disk_usage_percent.toFixed(0)}%)</span>
                          </span>
                        </div>
                      </div>
                    )}
                  </Show>
                </div>
              </div>
            </Show>

            {/* === SETUP / RECONNECT STATE — show when daemon can't reach Docker === */}
            <Show when={health()?.docker_connected !== true}>
              <div style={{
                "margin-bottom": "24px",
                background: s().ready
                  ? "linear-gradient(135deg, rgba(210, 169, 34, 0.08) 0%, rgba(248, 81, 73, 0.05) 100%)"
                  : "linear-gradient(135deg, rgba(88, 166, 255, 0.08) 0%, rgba(139, 92, 246, 0.08) 100%)",
                border: s().ready
                  ? "1px solid rgba(210, 169, 34, 0.2)"
                  : "1px solid rgba(88, 166, 255, 0.2)",
                "border-radius": "12px",
                padding: "32px",
              }}>
                <div style={{ "font-size": "24px", "font-weight": "700", "margin-bottom": "8px", color: "var(--text-primary)" }}>
                  {s().ready ? t("Docker connection issue") : t("Container runtime setup")}
                </div>
                <div style={{ "font-size": "14px", color: "var(--text-muted)", "margin-bottom": "24px", "line-height": "1.5" }}>
                  {engineStarting()
                    ? t("Orca's engine is starting. After a restart its VM can take a few minutes; Orca connects by itself.")
                    : s().ready
                    ? t("Docker is installed but Orca can't connect to it. Try restarting the Orca daemon or Docker service.")
                    : s().platform === "macos"
                    ? t("Set up a container runtime to get started. Orca uses a lightweight Linux VM via Lima on macOS.")
                    : s().platform === "windows"
                    ? t("Orca runs Docker in a WSL distro of its own, made from Ubuntu. Your own distros aren't changed.")
                    : t("Set up a container runtime to get started. Install Docker or Podman on your system.")}
                </div>

                <div style={{ display: "flex", "flex-direction": "column", gap: "12px" }}>
                  <For each={s().checks.filter(c => {
                    // Hide irrelevant checks: "Not installed" items with no fix action
                    if (c.name.includes("Docker Desktop") && c.status === "Pass" && !c.details) return false;
                    if (c.description?.includes("Not installed") && !c.fix_action) return false;
                    return true;
                  })}>
                    {(check, i) => (
                      <div style={{
                        display: "flex", "align-items": "center", gap: "14px",
                        padding: "14px 16px",
                        background: "rgba(0, 0, 0, 0.2)", "border-radius": "8px",
                        border: `1px solid ${check.status === "Pass" ? "rgba(63, 185, 80, 0.3)" : "rgba(255, 255, 255, 0.06)"}`,
                      }}>
                        <div style={{
                          width: "28px", height: "28px", "border-radius": "50%",
                          display: "flex", "align-items": "center", "justify-content": "center",
                          "font-size": "13px", "font-weight": "600", "flex-shrink": "0",
                          background: check.status === "Pass" ? "#3fb950" : "rgba(255, 255, 255, 0.08)",
                          color: check.status === "Pass" ? "#fff" : "var(--text-muted)",
                        }}>
                          {check.status === "Pass" ? "\u2713" : i() + 1}
                        </div>
                        <div style={{ flex: "1", "min-width": "0" }}>
                          <div style={{ "font-weight": "600", "font-size": "14px", color: check.status === "Pass" ? "#3fb950" : "var(--text-primary)" }}>
                            {check.name}
                          </div>
                          <div style={{ "font-size": "12px", color: "var(--text-muted)", "margin-top": "2px" }}>
                            {check.status === "Pass" ? check.details || check.description : check.description}
                          </div>
                          <Show when={check.status !== "Pass" && check.details && check.fix_action !== "setup_docker_macos"}>
                            <div style={{ "font-size": "11px", color: "#8b949e", "margin-top": "6px", "white-space": "pre-wrap", "font-family": "'JetBrains Mono NF', monospace" }}>
                              {check.details}
                            </div>
                          </Show>
                        </div>
                        <Show when={check.fix_action && check.status !== "Pass"}>
                          <button class="btn btn-primary" disabled={actionRunning()} onClick={() => runFix(check.fix_action!, check.name)} style={{ "flex-shrink": "0" }}>{fixLabel(check.fix_action!, t("Install"))}</button>
                        </Show>
                        <Show when={check.status === "Pass"}>
                          <span style={{ color: "#3fb950", "font-size": "12px", "font-weight": "600", "flex-shrink": "0" }}>{t("Done")}</span>
                        </Show>
                      </div>
                    )}
                  </For>
                </div>

                <Show when={s().checks.filter(c => c.fix_action && c.status !== "Pass").length === 0 && !s().ready}>
                  <div style={{ "margin-top": "16px", "font-size": "13px", color: "var(--text-muted)", "text-align": "center" }}>
                    {t("Or install Docker manually, then click Re-check.")}
                  </div>
                </Show>
                <Show when={engineTrouble() || (engineStarting() && isMacOS())}>
                  <EngineHelp problem={
                    s().checks.find((c) => c.status !== "Pass" && c.fix_action)?.description
                      ?? t("Orca's engine doesn't come up.")
                  } />
                </Show>
              </div>
            </Show>
          </div>
        )}
      </Show>

      {/* Diagnose Connection Dialog */}
      <Show when={diagnoseOpen()}>
        <div class="modal-overlay"
          onMouseDown={handleOverlayMouseDown}
          onClick={(e) => { if (mouseDownOnOverlay && (e.target as HTMLElement).classList.contains("modal-overlay") && !diagnoseRunning()) setDiagnoseOpen(false); mouseDownOnOverlay = false; }}
        >
          <div class="modal-dialog" style={{ "max-width": "680px" }}>
            <div class="modal-header">
              <span class="modal-title">
                <Show when={diagnoseRunning()} fallback={
                  <Show when={diagnoseResult()} fallback={
                    <Show when={diagnoseResult() === false} fallback={<span>{t("Connection diagnostics")}</span>}>
                      <span style={{ color: "#f85149" }}>{t("Connection failed")}</span>
                    </Show>
                  }>
                    <span style={{ color: "#3fb950" }}>{t("Connection available")}</span>
                  </Show>
                }>
                  <span>{t("Testing connections...")}</span>
                </Show>
              </span>
              <Show when={!diagnoseRunning()}>
                <button class="modal-close" onClick={() => setDiagnoseOpen(false)}>{"\u00d7"}</button>
              </Show>
            </div>
            <div style={{ padding: "0" }}>
              <Show when={diagnoseRunning()}>
                <div style={{ height: "3px", background: "#21262d", overflow: "hidden" }}>
                  <div style={{ height: "100%", width: "30%", background: "#58a6ff", animation: "progress-slide 1.5s ease-in-out infinite", "border-radius": "2px" }} />
                </div>
              </Show>
              <pre style={{
                padding: "16px", margin: 0,
                "font-family": "'JetBrains Mono NF', monospace",
                "font-size": "12px", "line-height": "1.6",
                color: "#c9d1d9", "white-space": "pre-wrap",
                "word-break": "break-all", height: "min(450px, 60vh)", overflow: "auto",
                background: "#0d1117",
              }}>{diagnoseLog()}</pre>
            </div>
            <div class="modal-footer">
              <Show when={!diagnoseRunning()}>
                <button class="btn" onClick={() => setDiagnoseOpen(false)}>{t("Close")}</button>
                <button class="btn btn-primary" onClick={runDiagnose}>{t("Retry")}</button>
              </Show>
            </div>
          </div>
        </div>
      </Show>

      {/* Action Progress Dialog */}
      <Show when={actionDialogOpen()}>
        <div class="modal-overlay" onMouseDown={handleOverlayMouseDown} onClick={handleOverlayClick}>
          <div class="modal-dialog" style={{ "max-width": "900px", width: "90vw" }}>
            <div class="modal-header">
              <span class="modal-title">
                <Show when={actionRunning()} fallback={
                  <Show when={actionSuccess()} fallback={
                    <span style={{ color: "#f85149" }}>{"\u2717"} {t("{action} failed", { action: t(actionName()) })}</span>
                  }>
                    <span style={{ color: "#3fb950" }}>{"\u2713"} {t("{action} complete", { action: t(actionName()) })}</span>
                  </Show>
                }>
                  <span>{t("Installing {action}...", { action: t(actionName()) })}</span>
                </Show>
              </span>
              <Show when={!actionRunning()}>
                <button class="modal-close" onClick={closeActionDialog}>{"\u00d7"}</button>
              </Show>
            </div>
            <div style={{ padding: "0" }}>
              <Show when={actionRunning()}>
                <div style={{ height: "3px", background: "#21262d", overflow: "hidden" }}>
                  <div style={{ height: "100%", width: "30%", background: "#58a6ff", animation: "progress-slide 1.5s ease-in-out infinite", "border-radius": "2px" }} />
                </div>
              </Show>
              <pre style={{
                padding: "16px", margin: 0,
                "font-family": "'JetBrains Mono NF', monospace",
                "font-size": "12px", "line-height": "1.6",
                color: "#c9d1d9", "white-space": "pre-wrap",
                "word-break": "break-all", height: "min(500px, 60vh)", overflow: "auto",
                background: "#0d1117",
              }} ref={logRef}>{actionLog()}</pre>
            </div>
            <div class="modal-footer">
              <Show when={!actionRunning()}>
                <button class="btn btn-primary" onClick={closeActionDialog}>{t("Close")}</button>
              </Show>
              <Show when={actionRunning()}>
                <span style={{ "font-size": "12px", color: "var(--text-muted)" }}>
                  {t("This may take several minutes...")}{" "}
                  {t("Running for {time}", { time: `${Math.floor(actionElapsed() / 60)}:${String(actionElapsed() % 60).padStart(2, "0")}` })}
                </span>
              </Show>
            </div>
          </div>
        </div>
      </Show>

      {/* eslint-disable-next-line orca/no-untranslated-text -- CSS */}
      <style>{`
        @keyframes progress-slide {
          0% { transform: translateX(-100%); }
          50% { transform: translateX(233%); }
          100% { transform: translateX(-100%); }
        }
      `}</style>
    </div>
  );
}
