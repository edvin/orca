// Databases: the servers projects get a database on (the workspace's shared
// ones, and the ones Orca runs itself), the databases on them with what to
// do with each, and every project whose orca.yaml requires one.

import { createResource, createSignal, For, onCleanup, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { open as shellOpen } from "@tauri-apps/plugin-shell";
import { showToast } from "../components/Toast";
import { confirmDanger } from "../components/ConfirmDialog";
import HelpLink from "../components/HelpLink";
import AppIcon from "../components/AppIcon";
import CopyButton from "../components/CopyButton";
import Spinner from "../components/Spinner";
import T from "../components/T";
import { intlLocale, t } from "../lib/i18n";
import { iconSrc } from "../lib/icons";
import { tildify } from "../lib/dev";
import type { GatewayRoute } from "../lib/types";
import {
  bytes,
  databasesApi,
  ENGINE_ICON,
  ENGINE_NAME,
  REQUIRE_SNIPPET,
  type ConnectionInfo,
  type DatabaseInfo,
  type DatabaseServer,
  type DatabasesOverview,
  type OwnService,
  type Snapshot,
  serverPhrase,
} from "../lib/databases";
import Modal from "../components/Modal";

/** How often the poll measures database sizes too. */
const SIZES_EVERY_MS = 60_000;

/** An orca.yaml key, shown as written. */
const REPLACES_KEY = "replaces";

const openUrl = (url: string) => shellOpen(url).catch(() => window.open(url, "_blank", "noopener,noreferrer"));

export default function DatabasesPage(props: { onNavigate?: (target: string) => void }) {
  // A failed load keeps what was shown before, and says why.
  const [loadError, setLoadError] = createSignal<string | null>(null);
  // Sizes run a query in every database server, so the 10 s poll leaves
  // them out and shows the last ones: they're measured at most once a
  // minute, and whenever the page loads or something was changed here.
  let sizesAt = 0;
  let sizes = new Map<string, number | null>();
  const [data, { refetch }] = createResource<DatabasesOverview | null, "poll">(async (_, { value, refetching }) => {
    try {
      const full = refetching !== "poll" || Date.now() - sizesAt >= SIZES_EVERY_MS;
      const o = full ? await databasesApi.overview() : await databasesApi.quick();
      if (full) {
        sizesAt = Date.now();
        sizes = new Map(o.servers.flatMap((s) => s.databases.map((d) => [`${s.id}/${d.name}`, d.size] as const)));
      } else {
        for (const s of o.servers) for (const d of s.databases) d.size = sizes.get(`${s.id}/${d.name}`) ?? null;
      }
      setLoadError(null);
      return o;
    } catch (e) {
      setLoadError(String(e));
      return value ?? null;
    }
  });
  const [own, { refetch: refetchOwn }] = createResource(() => databasesApi.ownServices().catch(() => [] as OwnService[]));
  const [routes] = createResource(() => invoke<GatewayRoute[]>("gateway_list_routes").catch(() => [] as GatewayRoute[]));
  const timer = setInterval(() => { if (!document.hidden) void refetch("poll"); }, 10_000);
  onCleanup(() => clearInterval(timer));

  const [busy, setBusy] = createSignal<string | null>(null);
  const [connection, setConnection] = createSignal<{ server: DatabaseServer; db: DatabaseInfo; info: ConnectionInfo } | null>(null);
  // By id, looked up in the polled overview, so the dialog follows the server
  // starting and stopping.
  const [snapshotsFor, setSnapshotsFor] = createSignal<{ serverId: string; dbName: string } | null>(null);
  const snapshotsTarget = () => {
    const target = snapshotsFor();
    const server = target && data()?.servers.find((s) => s.id === target.serverId);
    const db = server?.databases.find((d) => d.name === target!.dbName);
    return server && db ? { server, db } : null;
  };

  /** The workspace's phpMyAdmin or pgAdmin, when it routes one. */
  const adminTool = (s: DatabaseServer) => {
    const want = s.engine === "postgres" ? /pgadmin|adminer/i : /phpmyadmin|adminer/i;
    const r = (routes() ?? []).find((r) => r.enabled && want.test(`${r.presentation?.title ?? ""} ${r.hostname}`));
    return r ? { title: r.presentation?.title ?? r.hostname, url: r.url ?? `https://${r.hostname}` } : null;
  };

  const run = async (key: string, f: () => Promise<unknown>, done: string) => {
    setBusy(key);
    try {
      await f();
      showToast(done, "success");
      await refetch();
    } catch (e) {
      showToast(String(e), "error");
    } finally {
      setBusy(null);
    }
  };

  const connect = async (server: DatabaseServer, db: DatabaseInfo) => {
    try {
      setConnection({ server, db, info: await databasesApi.connection(server.id, db.name) });
    } catch (e) {
      showToast(String(e), "error");
    }
  };

  const reset = async (server: DatabaseServer, db: DatabaseInfo) => {
    const ok = await confirmDanger({
      title: t("Reset {name}", { name: db.name }),
      message: db.seed
        ? t("Every table and row in {name} is deleted, and it starts empty. Then Orca runs its seed command: {seed}. Take a snapshot first if you might want it back.", { name: db.name, seed: db.seed })
        : t("Every table and row in {name} is deleted, and it starts empty. Take a snapshot first if you might want it back.", { name: db.name }),
      confirmLabel: t("Reset database"),
    });
    if (!ok) return;
    await run(`reset:${server.id}/${db.name}`, async () => {
      const r = await databasesApi.reset(server.id, db.name);
      if (r.seed_output) showToast(t("Seeded: {output}", { output: r.seed_output.split("\n").filter(Boolean).pop() }), "info");
    }, t("{name} is empty again", { name: db.name }));
  };

  const snapshot = (server: DatabaseServer, db: DatabaseInfo) =>
    run(`snap:${server.id}/${db.name}`, () => databasesApi.snapshot(server.id, db.name), t("Saved a snapshot of {name}", { name: db.name }));

  /** The database the project's orca.yaml requires now, on a shared or Orca
   *  server: what its own container's data goes into. */
  const targetOf = (o: OwnService) => {
    const need = data()?.projects.find((p) => p.project === o.project);
    // The one that replaces this service, else one of the same engine.
    const req = need?.databases.find((r) => r.server && r.replaces === o.service)
      ?? need?.databases.find((r) => r.server && r.engine === o.engine);
    const server = data()?.servers.find((s) => s.id === req?.server);
    const db = server?.databases.find((d) => d.name === req?.database);
    return server && db ? { server, db } : null;
  };
  const importInto = async (o: OwnService) => {
    const target = targetOf(o);
    if (!target) return;
    const params = { database: o.database, container: o.container, engine: ENGINE_NAME[o.engine], target: target.db.name, server: target.server.label };
    const copies = o.database
      ? t("Copies {database} from {container} (its own {engine}) into {target} on {server}, replacing what's there. Orca takes a snapshot of {target} first, so you can restore it.", params)
      : t("Copies the database from {container} (its own {engine}) into {target} on {server}, replacing what's there. Orca takes a snapshot of {target} first, so you can restore it.", params);
    const ok = await confirmDanger({
      title: t("Import {project}'s data", { project: o.project }),
      message: o.running ? copies : `${copies} ${t("{container} is stopped: Orca starts it for the copy and stops it again.", { container: o.container })}`,
      confirmLabel: t("Import data"),
    });
    if (!ok) return;
    await run(`import:${o.container}`, async () => {
      const r = await databasesApi.import(target.server.id, target.db.name, o.container);
      showToast(t("Copied {from} into {database} ({size})", { from: r.from, database: r.database, size: bytes(r.bytes) }), "success");
      await refetchOwn();
    }, t("{project} now has its data on {server}", { project: o.project, server: target.server.label }));
  };

  const needsAny = () => (data()?.projects.length ?? 0) > 0;
  const serversAny = () => (data()?.servers.length ?? 0) > 0;

  return (
    <div class="db-page">
      <div class="page-header">
        <div>
          <h1 class="page-title">{t("Databases")}</h1>
          <div class="dev-subtitle">
            {t("A database and a user of its own for each project that requires one.")}{" "}
            <HelpLink path="/docs/databases/" />
          </div>
        </div>
      </div>

      <Show when={loadError()}>
        {(err) => (
          <div class="card" style={{ "max-width": "800px", "margin-bottom": "16px", "border-color": "rgba(248,81,73,0.4)" }}>
            <div style={{ color: "#f85149", "font-weight": "600", "font-size": "14px", "margin-bottom": "6px" }}>{t("Databases could not load")}</div>
            <div style={{ color: "#c9d1d9", "font-size": "13px" }}>{err()}</div>
            <button class="btn btn-sm" style={{ "margin-top": "10px" }} disabled={data.loading} onClick={() => void refetch()}>{t("Try again")}</button>
          </div>
        )}
      </Show>
      <Show when={data() !== undefined} fallback={<div class="db-muted">{t("Loading…")}</div>}>
        <Show when={needsAny() || serversAny()} fallback={<Show when={data()}><GetStarted /></Show>}>
          {/* What each project needs, and where it comes from */}
          <Show when={needsAny()}>
            <div class="db-section-title">{t("Projects")}</div>
            <div class="db-needs">
              <For each={data()!.projects}>
                {(p) => (
                  <div class="db-need">
                    <div class="db-need-head">
                      <span class={`app-dot ${p.running ? "running" : ""}`} />
                      <b>{p.project}</b>
                      <span class="db-muted mono">{tildify(p.dir)}</span>
                    </div>
                    <For each={p.databases}>
                      {(r) => (
                        <div class="db-need-row" classList={{ bad: !!r.error, own: r.source?.kind === "own" }}>
                          <Show when={!r.error} fallback={<><span class="db-mark bad">✕</span><span>{r.error}</span></>}>
                            <span class={`db-mark ${r.source?.kind === "own" ? "own" : "ok"}`}>{r.source?.kind === "own" ? "○" : "✓"}</span>
                            <span>
                              {ENGINE_NAME[r.engine!]}{r.version ? ` ${r.version}` : ""}
                              {" → "}
                              <Show when={r.source?.kind !== "own"} fallback={<>{serverPhrase(r)} <span class="db-muted">({r.source?.why})</span></>}>
                                <T text="{database} on {server}" database={<b class="mono">{r.database}</b>} server={serverPhrase(r)} />
                                <Show when={r.replaces}>{(svc) => <span class="db-muted">{t(", instead of its own {service}", { service: svc() })}</span>}</Show>
                              </Show>
                            </span>
                          </Show>
                        </div>
                      )}
                    </For>
                  </div>
                )}
              </For>
            </div>
          </Show>

          {/* The servers, and the databases on each */}
          <div class="db-section-title">{t("Servers")}</div>
          <Show when={serversAny()} fallback={<div class="db-muted db-pad">{t("None yet: one starts the first time a project needs it.")}</div>}>
            <For each={data()!.servers}>
              {(s) => (
                <div class="db-server">
                  <div class="db-server-head">
                    <AppIcon src={iconSrc(ENGINE_ICON[s.engine])} name={s.engine} size={30} />
                    <div class="db-server-title">
                      <div>
                        <b>{ENGINE_NAME[s.engine]}{s.version ? ` ${s.version}` : ""}</b>
                        <span class={`db-badge ${s.source}`}>{s.source === "workspace" ? t("Workspace") : t("Run by Orca")}</span>
                      </div>
                      <div class="db-muted">
                        <span class={`app-dot ${s.running ? "running" : ""}`} /> {s.running ? t("Running") : t("Stopped")}
                        <Show when={s.container}>{(c) => <> · <T text="{address} inside containers" address={<span class="mono">{c()}</span>} /></>}</Show>
                        <Show when={s.port}>{(p) => <> · <T text="{address} from this computer" address={<span class="mono">localhost:{p()}</span>} /></>}</Show>
                      </div>
                    </div>
                    <div class="db-server-actions">
                      <Show when={adminTool(s)}>
                        {(tool) => <button class="btn btn-sm" onClick={() => void openUrl(tool().url)}>{t("Open {name} ↗", { name: tool().title })}</button>}
                      </Show>
                      <Show when={s.source === "orca"}>
                        <Show when={s.running} fallback={
                          <button class="btn btn-sm btn-primary" disabled={busy() === s.id} onClick={() => void run(s.id, () => databasesApi.start(s.id), t("{engine} started", { engine: ENGINE_NAME[s.engine] }))}>{t("Start")}</button>
                        }>
                          <button class="btn btn-sm" disabled={busy() === s.id} title={t("Projects using it lose their database until it starts again")}
                            onClick={() => void run(s.id, () => databasesApi.stop(s.id), t("{engine} stopped", { engine: ENGINE_NAME[s.engine] }))}>{t("Stop")}</button>
                        </Show>
                      </Show>
                    </div>
                  </div>
                  <Show when={s.databases.length > 0} fallback={<div class="db-muted db-pad">{t("No databases on it yet.")}</div>}>
                    <table class="table db-table">
                      <thead>
                        <tr><th>{t("Database")}</th><th>{t("Project")}</th><th>{t("User")}</th><th style={{ "text-align": "right" }}>{t("Size")}</th><th style={{ "text-align": "right" }}>{t("Actions")}</th></tr>
                      </thead>
                      <tbody>
                        <For each={s.databases}>
                          {(d) => (
                            <tr>
                              <td class="mono">{d.name}</td>
                              <td>
                                <Show when={d.project} fallback={<span class="db-muted" title={t("Not made by Orca for a project")}>—</span>}>
                                  <button class="btn-link" onClick={() => props.onNavigate?.(`stack:${d.project}`)}>{d.project}</button>
                                </Show>
                              </td>
                              <td class="mono db-muted">{d.user ?? "—"}</td>
                              <td class="mono" style={{ "text-align": "right" }}>{bytes(d.size)}</td>
                              <td style={{ "text-align": "right", "white-space": "nowrap" }}>
                                <button class="btn btn-sm" disabled={!s.running} onClick={() => void connect(s, d)}>{t("Connect")}</button>
                                <button class="btn btn-sm" disabled={!s.running || !!busy()} onClick={() => void snapshot(s, d)}>
                                  {busy() === `snap:${s.id}/${d.name}` ? <Spinner size={11} /> : t("Snapshot")}
                                </button>
                                <button class="btn btn-sm" onClick={() => setSnapshotsFor({ serverId: s.id, dbName: d.name })}>
                                  {t("Restore")}{d.snapshots ? ` (${d.snapshots})` : ""}
                                </button>
                                <Show when={d.project}>
                                  <button class="btn btn-sm btn-danger-outline" disabled={!s.running || !!busy()} onClick={() => void reset(s, d)}>
                                    {busy() === `reset:${s.id}/${d.name}` ? <Spinner size={11} /> : t("Reset")}
                                  </button>
                                </Show>
                              </td>
                            </tr>
                          )}
                        </For>
                      </tbody>
                    </table>
                  </Show>
                </div>
              )}
            </For>
          </Show>

          {/* Projects' own database containers: what a move onto shared servers starts from */}
          <Show when={(own() ?? []).length > 0}>
            <div class="db-section-title">{t("Projects' own database containers")}</div>
            <div class="db-own">
              <For each={own()}>
                {(o) => (
                  <div class="db-own-row">
                    <AppIcon src={iconSrc(ENGINE_ICON[o.engine])} name={o.engine} size={22} />
                    <div class="db-own-main">
                      <div>
                        <b>{o.project}</b> <span class="db-muted">· {o.service} · {ENGINE_NAME[o.engine]}{o.version ? ` ${o.version}` : ""}{o.database ? ` · ${o.database}` : ""}</span>
                      </div>
                      <div class="db-muted">
                        <span class="mono">{o.container}</span> · {o.running ? t("running") : t("stopped")}
                        <Show when={o.replaced && o.now_from}>{(f) => <> · {t("its data now lives on {server}", { server: f() })}</>}</Show>
                      </div>
                    </div>
                    <Show when={o.replaced && targetOf(o)} fallback={
                      <Show when={!o.required}>
                        <span class="db-own-hint">
                          <T text="Not shared yet: {link}" link={<HelpLink path="/docs/databases/#move-a-project-onto-a-shared-server">{t("How to move it")}</HelpLink>} />
                        </span>
                      </Show>
                    }>
                      {(target) => (
                        <button class="btn btn-sm btn-primary" disabled={!!busy()} title={t("Copy its data into {database} on {server}", { database: target().db.name, server: target().server.label })} onClick={() => void importInto(o)}>
                          {busy() === `import:${o.container}` ? <Spinner size={11} /> : t("Import into {database}", { database: target().db.name })}
                        </button>
                      )}
                    </Show>
                  </div>
                )}
              </For>
            </div>
          </Show>

          <details class="db-howto">
            <summary>{t("Give another project a database")}</summary>
            <HowTo />
          </details>
        </Show>
      </Show>

      <Show when={connection()}>
        {(c) => <ConnectionDialog {...c()} onClose={() => setConnection(null)} />}
      </Show>
      <Show when={snapshotsTarget()}>
        {(target) => <SnapshotsDialog server={target().server} db={target().db} onClose={() => { setSnapshotsFor(null); void refetch(); }} />}
      </Show>
    </div>
  );
}

/** Nothing requires a database yet: what this is, and how to start. */
function GetStarted() {
  return (
    <div class="db-empty">
      <div class="db-empty-icon">
        <svg width="40" height="40" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round">
          <ellipse cx="12" cy="5" rx="8" ry="3" /><path d="M4 5v14c0 1.7 3.6 3 8 3s8-1.3 8-3V5" /><path d="M4 12c0 1.7 3.6 3 8 3s8-1.3 8-3" />
        </svg>
      </div>
      <h2>{t("No project requires a database yet")}</h2>
      <p>
        {t("Instead of each project running its own database container, a project can say what it needs, and Orca gives it a database and a user of its own: on your team's shared server when the workspace has one, otherwise on one Orca runs.")}
      </p>
      <HowTo />
    </div>
  );
}

function HowTo() {
  return (
    <div class="db-howto-body">
      <ol class="db-steps">
        <li><T text="Add this to the project's {file}:" file={<span class="mono">orca.yaml</span>} /></li>
      </ol>
      <div class="db-snippet">
        <pre class="mono">{REQUIRE_SNIPPET}</pre>
        <CopyButton text={REQUIRE_SNIPPET} label={t("Copy")} />
      </div>
      <ol class="db-steps" start={2}>
        <li><T text="Start the project. Orca creates its database and user, writes the connection into its {file}, and, with {key}, leaves its own database container out." file={<span class="mono">.env</span>} key={<span class="mono">{REPLACES_KEY}</span>} /></li>
        <li>{t("Its database shows up here, to connect to, snapshot, restore or reset.")}</li>
      </ol>
      <p class="db-muted">
        <T text="Teams can share one server per engine through their workspace's {section} section." section={<span class="mono">databases:</span>} />{" "}
        <HelpLink path="/docs/databases/#shared-servers-in-a-workspace">{t("How")}</HelpLink>
      </p>
    </div>
  );
}

function Field(props: { label: string; value: string; secret?: boolean }) {
  const [shown, setShown] = createSignal(!props.secret);
  return (
    <div class="db-field">
      <span class="db-field-label">{props.label}</span>
      <span class="mono db-field-value" title={shown() ? props.value : undefined}>{shown() ? props.value : "••••••••••••"}</span>
      <Show when={props.secret}>
        <button class="btn btn-sm" onClick={() => setShown(!shown())}>{shown() ? t("Hide") : t("Show")}</button>
      </Show>
      <CopyButton text={props.value} />
    </div>
  );
}

function ConnectionDialog(props: { server: DatabaseServer; db: DatabaseInfo; info: ConnectionInfo; onClose: () => void }) {
  const i = () => props.info;
  return (
    <Modal class="db-dialog" onClose={() => props.onClose()} title={t("Connect to {name}", { name: props.db.name })}>
      <div class="db-fields">
        <Show when={i().host_port}>{(p) => <Field label={t("From this computer")} value={`127.0.0.1:${p()}`} />}</Show>
        <Show when={props.server.container}>{(c) => <Field label={t("From containers")} value={`${c()}:${props.server.engine === "postgres" ? 5432 : 3306}`} />}</Show>
        <Field label={t("Database")} value={i().database} />
        <Show when={i().user}>{(u) => <Field label={t("User")} value={u()} />}</Show>
        <Show when={i().password}>{(p) => <Field label={t("Password")} value={p()} secret />}</Show>
      </div>
      <Show when={i().outside}>
        {(u) => <div class="db-url"><span class="db-muted">{t("For database tools (TablePlus, DBeaver, DataGrip):")}</span><Field label={t("URL")} value={u()} secret /></div>}
      </Show>
      <Show when={i().inside}>
        {(u) => <div class="db-url"><span class="db-muted"><T text="For the project's containers (already in its {file}):" file={<span class="mono">.env</span>} /></span><Field label={t("URL")} value={u()} secret /></div>}
      </Show>
    </Modal>
  );
}

function SnapshotsDialog(props: { server: DatabaseServer; db: DatabaseInfo; onClose: () => void }) {
  const [list, { refetch }] = createResource(() => databasesApi.snapshots(props.server.id, props.db.name).catch(() => [] as Snapshot[]));
  const [label, setLabel] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const act = async (f: () => Promise<unknown>, done: string) => {
    setBusy(true);
    try { await f(); showToast(done, "success"); await refetch(); } catch (e) { showToast(String(e), "error"); } finally { setBusy(false); }
  };
  const restore = async (s: Snapshot) => {
    const ok = await confirmDanger({
      title: t("Restore {name}", { name: props.db.name }),
      message: t("{name} is replaced with the snapshot from {time}. What's in it now is lost unless you take a snapshot first.", { name: props.db.name, time: new Date(s.at * 1000).toLocaleString(intlLocale()) }),
      confirmLabel: t("Restore snapshot"),
    });
    if (ok) await act(() => databasesApi.restore(props.server.id, props.db.name, s.name), t("{name} restored", { name: props.db.name }));
  };
  const remove = async (s: Snapshot) => {
    const ok = await confirmDanger({
      title: t("Delete snapshot"),
      message: t("The snapshot of {name} from {time} ({snapshot}) is deleted from this computer, and can't be restored after that.", { name: props.db.name, time: new Date(s.at * 1000).toLocaleString(intlLocale()), snapshot: s.name }),
      confirmLabel: t("Delete snapshot"),
    });
    if (ok) await act(() => databasesApi.deleteSnapshot(props.server.id, props.db.name, s.name), t("Snapshot deleted"));
  };
  return (
    <Modal class="db-dialog" busy={busy()} onClose={() => props.onClose()} title={t("Snapshots of {name}", { name: props.db.name })}>
      <form class="db-snap-new" onSubmit={(e) => { e.preventDefault(); void act(() => databasesApi.snapshot(props.server.id, props.db.name, label()), t("Snapshot saved")).then(() => setLabel("")); }}>
        <input class="form-input" placeholder={t("Label, such as before-migration (optional)")} value={label()} onInput={(e) => setLabel(e.currentTarget.value)} />
        <button class="btn btn-primary" type="submit" disabled={busy() || !props.server.running}>{t("Take snapshot")}</button>
      </form>
      <Show when={(list() ?? []).length > 0} fallback={<div class="db-muted db-pad">{t("No snapshots yet. They're compressed SQL dumps kept on this computer.")}</div>}>
        <div class="db-snaps">
          <For each={list()}>
            {(s) => (
              <div class="db-snap">
                <div>
                  <div>{new Date(s.at * 1000).toLocaleString(intlLocale())}</div>
                  <div class="db-muted mono">{s.name} · {bytes(s.bytes)}</div>
                </div>
                <button class="btn btn-sm btn-primary" disabled={busy() || !props.server.running} onClick={() => void restore(s)}>{t("Restore")}</button>
                <button class="btn btn-sm" disabled={busy()} onClick={() => void remove(s)}>{t("Delete")}</button>
              </div>
            )}
          </For>
        </div>
      </Show>
    </Modal>
  );
}
