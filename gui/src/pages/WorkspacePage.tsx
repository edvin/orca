// The team workspace: join it with one repo URL, then set up any of its
// projects with one click (or by asking an AI tool). Secrets are filled in
// here, from the team's secret manager, never typed into a chat.

import { openFolderDialog } from "../lib/openFolder";
import { createEffect, createResource, createSignal, For, on, onCleanup, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { open as shellOpen } from "@tauri-apps/plugin-shell";
import { showToast } from "../components/Toast";
import { confirm as confirmDialog } from "../components/ConfirmDialog";
import FolderActions from "../components/FolderActions";
import AppIcon from "../components/AppIcon";
import { iconSrc } from "../lib/icons";
import SecretsDialog from "../components/SecretsDialog";
import WorkspaceUpdateDialog from "../components/WorkspaceUpdateDialog";
import { JobCancel, JobProgress, JobSteps } from "../components/dev/DevBits";
import { ago, followJob, tildify, type DevJob } from "../lib/dev";
import { certExpiry } from "../lib/format";
import { databasesApi, ENGINE_NAME, shortFrom, type ProjectNeeds } from "../lib/databases";
import {
  clearWorkspaceJoin,
  pendingWorkspaceJoin,
  pendingWorkspaceSetup,
  clearWorkspaceSetup,
  workspaceApi,
  type FolderSuggestion,
  type MachineCheck,
  type WorkspaceProject,
  type WorkspaceStatus,
} from "../lib/workspace";
import T from "../components/T";
import { t, tn } from "../lib/i18n";

const DOCS = "https://orca-desktop.com/docs/workspaces/";
const dockerLogin = (host: string) => `docker login ${host}`;
const openUrl = (url: string) => shellOpen(url).catch(() => window.open(url, "_blank", "noopener,noreferrer"));

export default function WorkspacePage(props: { onNavigate?: (target: string) => void }) {
  // A failed status call isn't "not joined": it keeps the last answer, or
  // shows the error with Retry, never the Join form.
  const [wsError, setWsError] = createSignal<string | null>(null);
  let lastWs: WorkspaceStatus | undefined;
  const [ws, { refetch, mutate }] = createResource(() => workspaceApi.status().then(
    (s) => { setWsError(null); return (lastWs = s); },
    (e) => { setWsError(String(e)); return lastWs; },
  ));
  // The job running per project ("" for the workspace itself).
  const [jobs, setJobs] = createSignal<Record<string, DevJob>>({});
  const [secretsFor, setSecretsFor] = createSignal<WorkspaceProject | null>(null);

  // A landing page "Not set up" card: show that project and its Set up button.
  const [focused, setFocused] = createSignal<string | null>(null);
  createEffect(on([pendingWorkspaceSetup, () => ws()?.projects], ([key, projects]) => {
    if (!key || !projects) return;
    clearWorkspaceSetup();
    if (!projects.some((p) => p.key === key)) {
      showToast(t("The workspace has no project called {project}", { project: key }), "error");
      return;
    }
    setFocused(key);
    requestAnimationFrame(() => document.getElementById(`ws-project-${key}`)?.scrollIntoView({ block: "center", behavior: "smooth" }));
    setTimeout(() => setFocused((k) => (k === key ? null : k)), 4000);
  }));

  // The databases each project's orca.yaml requires, and where they come from.
  const [dbNeeds, { refetch: refetchDbs }] = createResource(() => databasesApi.quick().then((o) => o.projects).catch(() => [] as ProjectNeeds[]));
  const dbTimer = setInterval(() => { if (!document.hidden) void refetchDbs(); }, 15_000);
  onCleanup(() => clearInterval(dbTimer));
  // The same folder, whether written with ~ or in full, with or without a trailing slash.
  const samePath = (p: string) => tildify(p).replace(/\/+$/, "");
  const dbsOf = (dir: string) => (dbNeeds() ?? []).find((n) => samePath(n.dir) === samePath(dir))?.databases ?? [];

  // "Workspace updated", until dismissed (per update, on this machine).
  const SEEN_KEY = "orca.workspace.seenUpdate";
  const [seenUpdate, setSeenUpdate] = createSignal((() => { try { return localStorage.getItem(SEEN_KEY); } catch { return null; } })());
  const dismissUpdate = (at: string) => {
    setSeenUpdate(at);
    try { localStorage.setItem(SEEN_KEY, at); } catch { /* the banner just comes back */ }
  };
  const freshUpdate = () => {
    const u = ws()?.last_update;
    return u && u.at !== seenUpdate() && u.commits.length > 0 ? u : null;
  };

  const timer = setInterval(() => { if (!document.hidden && !Object.values(jobs()).some((j) => j.status === "running")) void refetch(); }, 5_000);
  onCleanup(() => clearInterval(timer));

  const track = async (key: string, start: Promise<DevJob>) => {
    try {
      const job = await start;
      const done = await followJob(job.id, (j) => setJobs({ ...jobs(), [key]: j }));
      await refetch();
      return done;
    } catch (e) {
      showToast(String(e), "error");
      return null;
    }
  };

  const setup = async (p: WorkspaceProject, rerun = false) => {
    const done = await track(p.key, workspaceApi.setup(p.key, rerun));
    if (!done) return;
    if (done.status === "failed") {
      showToast(t("{project}: {error}", { project: p.key, error: done.error ?? t("setup failed") }), "error");
      return;
    }
    const result = done.result as { missing_secrets?: string[]; urls?: string[]; warnings?: string[] } | null;
    for (const w of result?.warnings ?? []) showToast(t("{project}: {error}", { project: p.key, error: w }), "info");
    if (result?.missing_secrets?.length) {
      const fresh = ws()?.projects?.find((x) => x.key === p.key) ?? p;
      setSecretsFor(fresh);
      return;
    }
    showToast(t("{project} is running", { project: p.key }), "success");
    // Done: the progress gives way to the project's URLs.
    const { [p.key]: _, ...rest } = jobs();
    setJobs(rest);
  };

  // "Check this machine": asks git servers and the network, so only on click.
  const [checks, setChecks] = createSignal<MachineCheck[] | null>(null);
  const [checking, setChecking] = createSignal(false);
  const runCheck = async () => {
    setChecking(true);
    try {
      setChecks((await workspaceApi.check()).checks);
    } catch (e) {
      showToast(String(e), "error");
    } finally {
      setChecking(false);
    }
  };

  const clearWorkspaceJob = () => {
    const { [""]: _, ...rest } = jobs();
    setJobs(rest);
  };

  // An update from upstream is only applied once the user has looked at it.
  const [reviewing, setReviewing] = createSignal(false);
  const update = async () => {
    const done = await track("", workspaceApi.update());
    if (done?.status === "succeeded") {
      if ((done.result as { pending?: unknown } | null)?.pending) {
        clearWorkspaceJob();
        setReviewing(true);
        return;
      }
      // A fetch that didn't work is skipped, not failed: say so, and keep the
      // steps showing why. ("No upstream branch" is skipped too, and fine.)
      const fetch = done.steps.find((st) => st.key === "clone");
      const fetchFailed = fetch?.status === "failed" || (fetch?.status === "skipped" && /^Couldn't fetch/.test(fetch.detail ?? ""));
      if (fetchFailed) {
        const why = fetch?.detail?.match(/^Couldn't fetch \((.*)\)/)?.[1] ?? fetch?.detail ?? t("unknown error");
        showToast(t("Couldn't fetch the workspace: {error}. Applied it as it is in its folder.", { error: why }), "info");
        return;
      }
      showToast(t("Workspace up to date"), "success");
      clearWorkspaceJob();
    }
  };
  const applyUpdate = async (sha: string, from: string) => {
    setReviewing(false);
    const done = await track("", workspaceApi.applyUpdate(sha, from));
    if (done?.status === "succeeded") {
      showToast(t("Workspace updated"), "success");
      clearWorkspaceJob();
    } else if (done?.status === "failed") {
      showToast(done.error ?? t("unknown error"), "error");
    }
  };
  const skipUpdate = async (sha: string) => {
    setReviewing(false);
    await workspaceApi.dismissUpdate(sha).catch((e) => showToast(String(e), "error"));
    void refetch();
  };

  // Where this machine clones projects, in place of the workspace file's
  // folder: a dedicated volume, say. Projects already cloned stay put.
  const setCloneRoot = (path: string | null) =>
    workspaceApi.setCloneInto(path).then(() => void refetch(), (e) => showToast(String(e), "error"));
  const chooseCloneRoot = async () => {
    const path = await invoke<string | null>("pick_folder", { title: t("Where should new projects be cloned?") }).catch(() => null);
    if (path) await setCloneRoot(path);
  };

  const leave = async () => {
    const ok = await confirmDialog({
      title: t("Leave the workspace?"),
      message: t("Orca forgets the workspace, removes its routes and puts the gateway's domain, certificate, title and logo back as they were. The cloned projects, their .env files and running services stay."),
      confirmLabel: t("Leave"),
      danger: true,
    });
    if (!ok) return;
    await workspaceApi.leave().catch((e) => showToast(String(e), "error"));
    mutate((lastWs = { joined: false }));
  };

  return (
    <div class="workspace-page">
      <div class="page-header">
        <h1 class="page-title">{t("Workspace")}</h1>
        {/* Leave stays even when the workspace file is broken. */}
        <Show when={ws()?.joined}>
          <div class="page-actions">
            <Show when={!ws()?.error}>
              <Show when={ws()?.path}>{(p) => <FolderActions path={p()} compact />}</Show>
              <button class="btn btn-iconed" onClick={() => void runCheck()} disabled={checking()}
                title={t("Checks that this computer is ready for the workspace: ports, domain, certificate, registry logins and access to every repository. It only looks.")}>
                <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M12 3 5 6v5c0 4.4 3 8.3 7 9.5 4-1.2 7-5.1 7-9.5V6Z" /><path d="m9 12 2 2 4-4" /></svg>
                {checking() ? t("Checking…") : t("Check this machine")}
              </button>
              <button class="btn btn-iconed" onClick={() => void update()} disabled={jobs()[""]?.status === "running"}
                title={t("Fetch the workspace and apply it: shared services, routes, gateway. New changes from your team are shown for you to review first.")}>
                <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M20 12a8 8 0 1 1-2.3-5.6" /><path d="M20 4v5h-5" /></svg>
                {jobs()[""]?.status === "running" ? t("Updating…") : t("Update")}
              </button>
            </Show>
            <button class="btn btn-iconed" onClick={() => void leave()} title={t("Leave the workspace: its routes go, your projects and their containers stay")}>
              <svg viewBox="0 0 24 24" aria-hidden="true"><path d="M15 4h3a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2h-3" /><path d="m10 16-4-4 4-4" /><path d="M6 12h10" /></svg>
              {t("Leave")}
            </button>
          </div>
        </Show>
      </div>

      {/* Also when the file is broken: the fix may be the update. */}
      <Show when={reviewing()}>
        <WorkspaceUpdateDialog
          path={ws()?.path}
          busy={jobs()[""]?.status === "running"}
          onApply={(sha, from) => void applyUpdate(sha, from)}
          onDismiss={(sha) => void skipUpdate(sha)}
          onClose={() => setReviewing(false)}
        />
      </Show>

      <Show when={ws()} fallback={
        <Show when={wsError()} fallback={<div class="ws-muted">{t("Loading…")}</div>}>
          {(err) => (
            <div class="ws-alert bad" role="alert">
              <b>{t("Couldn't load the workspace")}</b>
              <span class="selectable">{err()}</span>
              <span><button class="btn btn-sm" onClick={() => void refetch()}>{t("Retry")}</button></span>
            </div>
          )}
        </Show>
      }>
        {(w) => (
          <Show when={w().joined} fallback={<JoinPanel onJoined={() => void refetch()} />}>
            <Show when={!w().error} fallback={
              <div class="ws-alert bad">
                <b>{t("The workspace file has a problem")}</b>
                <span>{w().error}</span>
                <span class="ws-muted">{t("Fix it in {path}, then click Update.", { path: w().path ?? "" })}</span>
                <button
                  class="btn btn-sm"
                  disabled={jobs()[""]?.status === "running"}
                  onClick={() => {
                    // A file fixed in its folder shows at once; the pull and
                    // apply follow, with the page refreshed when they're done.
                    void refetch();
                    void update();
                  }}
                >
                  {jobs()[""]?.status === "running" ? t("Updating…") : t("Update")}
                </button>
                <Show when={w().pending_update}>
                  {(p) => (
                    <>
                      <span>{tn(p().commits.length + p().more, "The workspace has {count} new commit to review", "The workspace has {count} new commits to review")}</span>
                      <button class="btn btn-sm btn-primary" disabled={jobs()[""]?.status === "running"} onClick={() => setReviewing(true)}>{t("Review…")}</button>
                    </>
                  )}
                </Show>
              </div>
            }>
              <Show when={w().pending_update && !w().pending_update!.dismissed ? w().pending_update : null}>
                {(p) => (
                  <div class="ws-alert ws-pending">
                    <b>{tn(p().commits.length + p().more, "The workspace has {count} new commit to review", "The workspace has {count} new commits to review")}</b>
                    <span>{t("Nothing from it runs until you apply it.")}</span>
                    <button class="btn btn-sm btn-primary" disabled={jobs()[""]?.status === "running"} onClick={() => setReviewing(true)}>{t("Review…")}</button>
                  </div>
                )}
              </Show>
              <Show when={freshUpdate()}>
                {(u) => (
                  <div class="ws-updated">
                    <div class="ws-updated-head">
                      <b>{t("Workspace updated {when}", { when: ago(u().at) })}</b>
                      <button class="ws-updated-close" title={t("Dismiss")} onClick={() => dismissUpdate(u().at)}>×</button>
                    </div>
                    <ul>
                      <For each={u().commits}>{(c) => <li>{c}</li>}</For>
                      <Show when={u().more > 0}><li class="ws-muted">{tn(u().more, "and {count} more", "and {count} more")}</li></Show>
                    </ul>
                  </div>
                )}
              </Show>
              <div class="ws-hero">
                <div class="ws-brand">
                  <Show when={w().logo}>{(src) => <img class="ws-logo" src={src()} alt="" />}</Show>
                  <div>
                    <div class="ws-name">{w().name}</div>
                    <Show when={w().description}><div class="ws-desc">{w().description}</div></Show>
                  </div>
                </div>
                <div class="ws-facts">
                  <span class="ws-chip" title={t("The gateway serves every project under this domain")}>*.{w().domain}</span>
                  <span class="ws-chip" title={w().certificate === "workspace" ? t("The certificate comes with the workspace") : t("Orca's own certificate authority signs the names")}>
                    {w().certificate === "workspace" ? t("Team certificate") : t("Orca CA")}
                    <Show when={certExpiry(w().certificate_expires)}>{(e) => <span class={`cert-expiry ${e().level}`}> · {e().text}</span>}</Show>
                  </span>
                  <Show when={w().network}><span class="ws-chip" title={t("Docker network every project joins")}>{w().network}</span></Show>
                  <Show when={w().shared}>
                    {(s) => <span class={`ws-chip ${s().running === s().total ? "ok" : "warn"}`}>{tn(s().total, "{running}/{count} shared service", "{running}/{count} shared services", { running: s().running })}</span>}
                  </Show>
                </div>
              </div>

              <Show when={jobs()[""]}>{(j) => <div class="ws-job"><JobSteps steps={j().steps} /><JobCancel job={j()} /></div>}</Show>

              <Show when={checking()}>
                <div class="ws-check">
                  <div class="ws-check-head">
                    <b>{t("Checking this machine…")}</b>
                  </div>
                  <div class="ws-muted ws-check-what">
                    {t("Whether the gateway can use ports 80 and 443, {domain} reaches this computer, the certificate is trusted, you're logged in to the image registries, and you can reach each project's git repository. It only looks: nothing is changed.", {
                      domain: w().domain ? `*.${w().domain}` : t("the domain"),
                    })}
                  </div>
                </div>
              </Show>
              <Show when={!checking() && checks()}>
                {(list) => (
                  <div class="ws-check">
                    <div class="ws-check-head">
                      <b>{list().some((c) => c.status === "bad") ? t("This machine needs a few things") : list().some((c) => c.status === "warn") ? t("Almost there") : t("This machine is ready")}</b>
                      <button class="ws-updated-close" title={t("Close")} onClick={() => setChecks(null)}>×</button>
                    </div>
                    <For each={list().filter((c) => c.status !== "skip")}>
                      {(c) => (
                        <div class={`ws-check-row ${c.status}`}>
                          <span class="ws-check-mark">{c.status === "ok" ? "✓" : c.status === "warn" ? "!" : "✕"}</span>
                          <div>
                            <div><b>{c.label}</b> <span class="ws-muted">{c.detail}</span></div>
                            <Show when={c.fix}>{(f) => <div class="ws-check-fix">{f()}</div>}</Show>
                          </div>
                        </div>
                      )}
                    </For>
                  </div>
                )}
              </Show>

              <For each={(w().registries ?? []).filter((r) => !r.logged_in)}>
                {(r) => (
                  <div class="ws-alert">
                    <b>{t("Log in to {host}", { host: r.host })}</b>
                    <span>{t("Projects pull their images from it. Run this once in a terminal:")}</span>
                    <code class="mono">{dockerLogin(r.host)}</code>
                    <button class="btn btn-sm" onClick={() => navigator.clipboard.writeText(dockerLogin(r.host)).then(() => showToast(t("Copied"), "success"), () => {})}>{t("Copy")}</button>
                  </div>
                )}
              </For>

              <Show when={(w().shared_urls ?? []).length > 0}>
                <div class="ws-section-title">{t("Shared services")}</div>
                <div class="ws-shared">
                  <For each={w().shared_urls}>
                    {(u) => (
                      <button class="app-url app-url-icon" title={u.url} onClick={() => void openUrl(u.url)}>
                        <Show when={iconSrc(u.icon)}>{(src) => <img src={src()} alt="" />}</Show>
                        {u.title} ↗
                      </button>
                    )}
                  </For>
                </div>
              </Show>

              <div class="ws-section-title">
                {t("Projects")}
                <span class="ws-muted"> · {t("or ask your AI tool: “spin up {project}”", { project: w().projects?.[0]?.key ?? t("a project") })}</span>
              </div>
              <Show when={w().clone_root}>
                {(root) => (
                  <p class="ws-muted ws-clone-root">
                    <T text="New projects are cloned into {folder}." folder={<span class="mono" title={root()}>{tildify(root())}</span>} />{" "}
                    <button class="btn-link" onClick={() => void chooseCloneRoot()}>{t("Change")}</button>
                    <Show when={w().clone_root_chosen}>
                      {" · "}
                      <button class="btn-link" onClick={() => void setCloneRoot(null)}
                        title={t("Back to the folder the workspace file names")}>{t("Use the workspace's folder")}</button>
                    </Show>
                  </p>
                )}
              </Show>
              <div class="ws-grid">
                <For each={[...(w().projects ?? [])].sort((a, b) => (a.group ?? a.key).localeCompare(b.group ?? b.key) || a.key.localeCompare(b.key))}>
                  {(p) => (
                    <ProjectCard
                      project={p}
                      job={jobs()[p.key]}
                      onSetup={(rerun) => void setup(p, rerun)}
                      onSecrets={() => setSecretsFor(p)}
                      onFolderChosen={() => void refetch()}
                      onNavigate={props.onNavigate}
                      focused={focused() === p.key}
                      databases={dbsOf(p.dir)}
                    />
                  )}
                </For>
              </div>
            </Show>
          </Show>
        )}
      </Show>

      <Show when={secretsFor()}>
        {(p) => (
          <SecretsDialog
            project={p()}
            clis={ws()?.secret_clis}
            onClose={() => setSecretsFor(null)}
            onSaved={(allFilled) => {
              const project = p();
              setSecretsFor(null);
              void refetch();
              if (allFilled) void setup(project);
            }}
          />
        )}
      </Show>
    </div>
  );
}

function ProjectCard(props: {
  project: WorkspaceProject;
  job?: DevJob;
  onSetup: (rerun: boolean) => void;
  onSecrets: () => void;
  onFolderChosen: () => void;
  onNavigate?: (target: string) => void;
  focused?: boolean;
  databases?: ProjectNeeds["databases"];
}) {
  const p = () => props.project;
  const busy = () => props.job?.status === "running";
  const missing = () => p().secrets.filter((s) => !s.filled);
  const state = () => (p().running ? "running" : p().cloned ? "cloned" : "new");
  // Its stack page once it has containers, running or not; before that,
  // what's in its folder (services, profiles, orca.yaml).
  const open = () => {
    const s = p().stack;
    if (s) props.onNavigate?.(`stack:${s}`);
    else if (p().cloned) void openFolderDialog(p().dir);
  };
  const canOpen = () => !!p().stack || p().cloned;
  const useFolder = (path: string) =>
    workspaceApi.setFolder(p().key, path).then(props.onFolderChosen, (e) => showToast(String(e), "error"));
  // A checkout Orca didn't find: on another volume, or outside the usual code folders.
  const chooseFolder = async () => {
    const path = await invoke<string | null>("pick_folder", {}).catch(() => null);
    if (path) await useFolder(path);
  };
  return (
    <div class="ws-card" id={`ws-project-${p().key}`} classList={{ running: p().running, focused: props.focused }}>
      <div class="ws-card-head">
        <AppIcon src={iconSrc(p().icon)} name={p().key} size={26} />
        <Show when={canOpen()} fallback={<b>{p().key}</b>}>
          <span class="ws-card-name">
            <button class="stack-link" onClick={open} title={p().stack ? t("Open its stack: services, logs, compose file and orca.yaml") : t("See what's in its folder: services, profiles, orca.yaml")}>
              {p().key}<span class="stack-link-chevron">›</span>
            </button>
          </span>
        </Show>
        <Show when={p().group}>{(g) => <span class="ws-card-group" title={t("Its group in the workspace file")}>{g()}</span>}</Show>
        <span class={`app-dot ${p().running ? "running" : ""}`} />
        <span class={`ws-state ${state()}`}>{p().running ? t("Running") : p().cloned ? t("Cloned") : t("Not cloned")}</span>
      </div>
      <Show when={p().description}><div class="ws-card-desc">{p().description}</div></Show>
      <div class="ws-card-repo mono" title={p().repo}>{p().repo}</div>
      <Show when={p().cloned && p().elsewhere}>
        <div class="ws-card-repo" title={p().dir}>{t("Your checkout in {path}", { path: tildify(p().dir) })}</div>
      </Show>
      <Show when={!p().cloned && (p().checkouts?.length ?? 0) > 0}>
        <div class="ws-card-checkouts">
          <span>{t("Already checked out in more than one folder. Which one is {project}?", { project: p().key })}</span>
          <For each={p().checkouts}>
            {(c) => <button class="btn btn-sm" title={c} onClick={() => void useFolder(c)}>{t("Use {path}", { path: tildify(c) })}</button>}
          </For>
        </div>
      </Show>
      <Show when={!p().cloned && !busy() && (p().checkouts?.length ?? 0) === 0}>
        <p class="ws-muted ws-join-where">
          {t("Already have it checked out?")}{" "}
          <button class="btn-link" onClick={() => void chooseFolder()}>{t("Choose its folder…")}</button>
        </p>
      </Show>
      <For each={props.databases ?? []}>
        {(r) => (
          <button class="ws-card-db" classList={{ bad: !!r.error }}
            title={r.error ?? (r.source?.kind === "own" ? `${r.from}: ${r.source?.why}` : t("Database {database} on {server}. Open the Databases page.", { database: r.database, server: r.from }))}
            onClick={() => props.onNavigate?.("databases")}>
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="5" rx="8" ry="3" /><path d="M4 5v14c0 1.7 3.6 3 8 3s8-1.3 8-3V5" /></svg>
            {r.error ? t("Database: {error}", { error: r.error }) : `${ENGINE_NAME[r.engine!]} · ${shortFrom(r)}`}
          </button>
        )}
      </For>

      <Show when={p().running && p().urls.length > 0}>
        <div class="app-card-urls">
          <For each={p().urls}>{(u) => <button class="app-url" onClick={() => void openUrl(u)}>{u.replace(/^https:\/\//, "")} ↗</button>}</For>
        </div>
      </Show>

      <Show when={p().cloned && missing().length > 0 && !busy()}>
        <button class="ws-secrets-warn" onClick={props.onSecrets}>
          🔑 {tn(missing().length, "{count} secret to fill in", "{count} secrets to fill in")}
        </button>
      </Show>

      <Show when={props.job}>
        {(j) => (
          <div class="ws-card-job">
            <Show when={busy()} fallback={<JobSteps steps={j().steps} />}><JobProgress steps={j().steps} /></Show>
            <JobCancel job={j()} />
            <Show when={j().status === "failed" && j().error}>
              <div class="ws-card-error">{j().error}</div>
            </Show>
          </div>
        )}
      </Show>

      <div class="ws-card-actions">
        <Show when={!p().running}>
          <button class="btn btn-sm btn-primary" disabled={busy()} onClick={() => props.onSetup(false)} title={p().start ?? undefined}>
            {busy() ? t("Working…") : p().cloned ? t("Start") : t("Set up")}
          </button>
        </Show>
        <Show when={p().cloned}><FolderActions path={p().dir} compact /></Show>
        <Show when={p().cloned && p().setup && !busy()}>
          <button class="btn-link ws-rerun" title={p().setup ?? ""} onClick={() => props.onSetup(true)}>{t("Run setup again")}</button>
        </Show>
      </div>
    </div>
  );
}

function JoinPanel(props: { onJoined: () => void }) {
  const [repo, setRepo] = createSignal("");
  const [folder, setFolder] = createSignal("");
  const [showFolder, setShowFolder] = createSignal(false);
  const [job, setJob] = createSignal<DevJob | null>(null);
  const [suggested, setSuggested] = createSignal<FolderSuggestion | null>(null);

  // Where it'll go, once a repo is typed: beside the user's checkouts, or
  // their copy of it. A local folder is joined where it is.
  let suggestTimer: ReturnType<typeof setTimeout> | undefined;
  createEffect(on(repo, (r) => {
    clearTimeout(suggestTimer);
    const url = r.trim();
    if (!url || url.startsWith("/") || url.startsWith("~") || url.startsWith(".")) { setSuggested(null); return; }
    suggestTimer = setTimeout(() => {
      workspaceApi.suggestFolder(url).then((s) => { if (repo().trim() === url) setSuggested(s); }, () => setSuggested(null));
    }, 300);
  }));
  onCleanup(() => clearTimeout(suggestTimer));
  // A workspace already checked out: joined where it is, nothing cloned.
  const pickFolder = async () => {
    const path = await invoke<string | null>("pick_folder", { title: t("Choose the workspace's folder") }).catch(() => null);
    if (path) setRepo(path);
  };
  // A path rather than a git URL: that folder is joined where it is.
  const isFolder = () => /^(\/|~\/)/.test(repo().trim());
  const changeFolder = () => {
    setFolder(suggested()?.folder ?? "");
    setShowFolder(true);
  };

  // An orca://workspace?repo=… link fills the form in.
  createEffect(on(pendingWorkspaceJoin, (r) => {
    if (r) {
      setRepo(r);
      clearWorkspaceJoin();
    }
  }));

  const join = async () => {
    try {
      const started = await workspaceApi.join(repo().trim(), folder().trim() || undefined);
      const done = await followJob(started.id, setJob);
      if (done.status === "succeeded") {
        showToast(t("Workspace joined"), "success");
        props.onJoined();
      }
    } catch (e) {
      showToast(String(e), "error");
    }
  };
  const running = () => job()?.status === "running";

  return (
    <div class="ws-join">
      <div class="ws-join-icon">⌂</div>
      <div class="ws-join-title">{t("Join your team's workspace")}</div>
      <p class="ws-join-sub">
        {t("One repo sets up your whole local environment: the shared services, the gateway on your team's domain with its certificate, and every project, ready to set up with one click or by asking your AI tool.")}
      </p>
      <form class="ws-join-form" onSubmit={(e) => { e.preventDefault(); if (repo().trim() && !running()) void join(); }}>
        <input class="form-input mono" placeholder="git@git.example.com:team/dev-workspace.git" value={repo()}
          onInput={(e) => setRepo(e.currentTarget.value)} disabled={running()} />
        <button class="btn btn-primary" type="submit" disabled={!repo().trim() || running()}>{running() ? t("Joining…") : t("Join")}</button>
      </form>
      <p class="ws-muted ws-join-trust">
        {t("Joining runs commands from that repository on this computer: its shared services, setup and start commands. Only join workspaces you trust. Later changes to it are shown to you before they're applied.")}
      </p>
      <Show when={!repo().trim() && !running()}>
        <p class="ws-muted ws-join-where">
          {t("Already have it checked out?")}{" "}
          <button class="btn-link" onClick={() => void pickFolder()}>{t("Choose its folder…")}</button>
        </p>
      </Show>
      <Show when={showFolder()} fallback={
        <Show when={suggested() || !isFolder()} fallback={
          <p class="ws-muted ws-join-where">
            <T text="Joins your copy in {folder} where it is; projects go beside it." folder={<span class="mono">{tildify(repo().trim())}</span>} />
          </p>
        }>
        <Show when={suggested()} fallback={
          <Show when={repo().trim()}>
            <button class="ai-connect-more" onClick={changeFolder}>{t("Keep your code somewhere other than {folder}?", { folder: "~/code" })}</button>
          </Show>
        }>
          {(s) => (
            <p class="ws-muted ws-join-where">
              <Show when={s().existing} fallback={
                <>
                  <T
                    text="Clones to {folder}{checkouts}; projects go to {parent} too."
                    folder={<span class="mono">{s().folder}</span>}
                    checkouts={s().checkouts > 0 ? tn(s().checkouts, ", next to your {count} checkout", ", next to your {count} checkouts") : ""}
                    parent={<span class="mono">{s().parent}</span>}
                  />{" "}
                </>
              }>
                <T
                  text="Uses your copy in {folder}; projects go beside it in {parent}."
                  folder={<span class="mono">{s().folder}</span>}
                  parent={<span class="mono">{s().parent}</span>}
                />{" "}
              </Show>
              <button class="btn-link" onClick={changeFolder} disabled={running()}>{t("Change")}</button>
            </p>
          )}
        </Show>
        </Show>
      }>
        <input class="form-input mono ws-join-folder" placeholder="~/projects/dev-workspace" value={folder()}
          onInput={(e) => setFolder(e.currentTarget.value)} disabled={running()} />
        <p class="ws-muted ws-join-hint">{t("Projects are cloned next to the workspace, so put it where your checkouts are: ones already there are used as they are.")}</p>
      </Show>
      <Show when={job()}>
        {(j) => (
          <div class="ws-job">
            <JobSteps steps={j().steps} />
            <JobCancel job={j()} />
            <Show when={j().status === "failed" && j().error}><div class="ws-card-error">{j().error}</div></Show>
          </div>
        )}
      </Show>
      <p class="ws-muted ws-join-foot">
        <T
          text="Setting one up for your team? {create}: it's one YAML file in a repo."
          create={<button class="btn-link" onClick={() => void openUrl(DOCS)}>{t("Create a workspace")}</button>}
        />
      </p>
    </div>
  );
}
