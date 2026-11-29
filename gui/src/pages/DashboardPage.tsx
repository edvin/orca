import { createResource, createSignal, createEffect, on, onMount, onCleanup, For, Show } from "solid-js";
import { databasesApi } from "../lib/databases";
import { invoke } from "@tauri-apps/api/core";
import type { ContainerStats, SystemHealth, GatewayStatus, GatewayRoute } from "../lib/types";
import { useRefresh } from "../lib/useRefresh";
import { usePoller } from "../lib/poller";
import { containersStore, imagesStore, stacksStore } from "../lib/dockerStore";
import { useHealth, refreshHealth } from "../lib/healthStore";
import { devApi } from "../lib/dev";
import type { DevProject } from "../lib/dev";
import { formatBytes } from "../lib/format";
import { getDashboardCpuHistory, getDashboardMemHistory, getCpuChartHistory, getMemChartHistory } from "../lib/metricsStore";
import { useContainerStats } from "../lib/statsStore";

import TimeChart from "../components/TimeChart";
import AiNudge from "../components/AiNudge";
import DesktopNudge from "../components/DesktopNudge";
import AppsOverview from "../components/AppsOverview";
import { workspaceApi, type WorkspaceStatus } from "../lib/workspace";
import { openFolderDialog } from "../lib/openFolder";
import LastUpdated from "../components/LastUpdated";
import { t, tn, msg } from "../lib/i18n";

/** Wrap an invoke call with a timeout (ms). Rejects on timeout. */
function invokeWithTimeout<T>(cmd: string, args?: Record<string, unknown>, timeoutMs = 10_000): Promise<T> {
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`${cmd} timed out after ${timeoutMs / 1000}s`)), timeoutMs);
    invoke(cmd, args)
      .then((v) => { clearTimeout(timer); resolve(v as T); })
      .catch((e) => { clearTimeout(timer); reject(e); });
  });
}

type CardState = "loading" | "ready" | "error";

interface DashboardPageProps {
  onNavigate?: (page: string) => void;
}

export default function DashboardPage(props: DashboardPageProps) {
  // Containers, images and stacks come from the shared lists (refreshed by
  // Docker events); gateway, dev projects and stats are polled here.
  const containerList = containersStore.use();
  const imageList = imagesStore.use();
  const stackList = stacksStore.use();
  const containers = containerList.list;
  const images = imageList.list;
  const stacks = stackList.list;
  const [health, setHealth] = createSignal<SystemHealth | null>(null);
  const lastUpdated = () => {
    const at = containerList.updatedAt();
    return at ? new Date(at) : null;
  };

  const [gatewayStatus, setGatewayStatus] = createSignal<GatewayStatus | null>(null);
  const [gatewayRoutes, setGatewayRoutes] = createSignal<GatewayRoute[]>([]);
  const [devProjects, setDevProjects] = createSignal<DevProject[] | null>(null);

  const [healthState, setHealthState] = createSignal<CardState>("loading");
  const [containersError, setContainersError] = createSignal("");
  const [imagesError, setImagesError] = createSignal("");
  const [stacksError, setStacksError] = createSignal("");
  const [healthError, setHealthError] = createSignal("");

  let connectionFailCount = 0;

  const isConnectionError = (e: string) =>
    e.includes("hyper") || e.includes("Connect") || e.includes("connection") ||
    e.includes("not running") || e.includes("timed out") || e.includes("500");

  /** English text marked with msg(), or the error as it came: shown through t(). */
  const friendlyError = (e: string) => {
    if (isConnectionError(e)) {
      connectionFailCount++;
      if (connectionFailCount > 6) {
        return msg("Docker not reachable. Try Restart Orca on System Health page.");
      }
      return msg("Waiting for Docker...");
    }
    connectionFailCount = 0;
    return e;
  };

  const cardState = (list: { error: () => string | null; loaded: () => boolean }): CardState =>
    list.error() ? "error" : list.loaded() ? "ready" : "loading";
  const containersState = () => cardState(containerList);
  const imagesState = () => cardState(imageList);
  const stacksState = () => cardState(stackList);
  createEffect(on(containerList.error, (e) => {
    if (e) setContainersError(friendlyError(e));
    else connectionFailCount = 0;
  }));
  createEffect(on(imageList.error, (e) => { if (e) setImagesError(friendlyError(e)); }));
  createEffect(on(stackList.error, (e) => { if (e) setStacksError(friendlyError(e)); }));

  const fetchGateway = async () => {
    try {
      const v = await invokeWithTimeout<GatewayStatus>("gateway_status");
      setGatewayStatus(v);
      setGatewayRoutes(v?.running ? (await invokeWithTimeout<GatewayRoute[]>("gateway_list_routes")) || [] : []);
    } catch {
      setGatewayStatus(null);
      setGatewayRoutes([]);
    }
  };
  const gatewayPoller = usePoller(fetchGateway, 5000);

  // A manual refresh (Ctrl+R) fetches everything now instead of waiting for the polls.
  useRefresh(() => {
    containerList.refresh();
    imageList.refresh();
    stackList.refresh();
    gatewayPoller.now();
    refreshStats();
    refreshHealth();
  });

  // Health comes from the app-wide poll.
  const shared = useHealth();
  createEffect(() => {
    const h = shared.health();
    const e = shared.healthError();
    if (e) {
      setHealthError(friendlyError(e));
      setHealthState("error");
    } else if (h) {
      setHealth(h);
      setHealthState("ready");
    }
  });

  // Reset page-local state when switching hosts (the shared lists reset themselves).
  // NOTE: clearAllMetrics() is NOT called here — the metricsStore module
  // registers its own `orca-host-switch` listener so metrics are cleared
  // even when the Dashboard isn't mounted.
  const handleHostSwitch = () => {
    setHealthState("loading");
    gatewayPoller.now();
  };
  // Databases projects require, when there are any.
  const [dbs] = createResource(() => databasesApi.quick().catch(() => null));

  // Worktree instances: a quick view of what's running per project.
  const loadProjects = () => devApi.listProjects(false).then(setDevProjects).catch(() => setDevProjects([]));
  usePoller(loadProjects, 10000);
  // The joined workspace, so its projects and shared services group together.
  const [workspace, setWorkspace] = createSignal<WorkspaceStatus | null>(null);
  usePoller(() => workspaceApi.status().then(setWorkspace).catch(() => setWorkspace(null)), 10000);
  const devRunning = () =>
    (devProjects() ?? []).flatMap((p) => p.instances ?? []).filter((i) => i.status === "running" || i.status === "partial").length;
  const devTotal = () => (devProjects() ?? []).reduce((n, p) => n + (p.instances ?? []).length, 0);

  onMount(() => {
    document.addEventListener("orca-host-switch", handleHostSwitch);
    // Keep the metrics store bounded: prune any container ids we no longer
    // see as alive. Without this, short-lived containers accumulate in
    // `metricsHistory` / the CPU alert state over a long session.
    const pruneTimer = setInterval(() => {
      import("../lib/metricsStore").then(({ pruneMetricsExcept }) =>
        pruneMetricsExcept(containers().map((c) => c.id)),
      );
    }, 30000);
    onCleanup(() => {
      document.removeEventListener("orca-host-switch", handleHostSwitch);
      clearInterval(pruneTimer);
    });
  });

  // Stats of all running containers, shared with the containers table.
  const { stats: containerStats, refresh: refreshStats } = useContainerStats();

  const runningCount = () => containers().filter((c) => c.state === "Running").length;
  const totalImageSize = () => images().reduce((sum, img) => sum + img.size_bytes, 0);
  const runningStacks = () => stacks().filter((s) => s.status === "Running").length;

  // Count containers with ports that could be exposed via gateway but aren't yet
  const suggestableCount = () => {
    const gw = gatewayStatus();
    if (!gw?.running) return 0;
    const routedNames = new Set(gatewayRoutes().map((r) => r.container_name));
    return containers().filter(
      (c) => c.state === "Running" && c.ports.length > 0 && c.name !== "orca-gateway" && !routedNames.has(c.name)
    ).length;
  };

  const totalCpu = () => {
    const stats = containerStats();
    return Object.values(stats).reduce((sum, s) => sum + s.cpu_percent, 0);
  };

  const totalMemory = () => {
    const stats = containerStats();
    return Object.values(stats).reduce((sum, s) => sum + s.memory_usage_bytes, 0);
  };

  const topCpu = () => {
    const stats = containerStats();
    const all = containers()
      .filter((c) => stats[c.id])
      .map((c) => ({ container: c, stats: stats[c.id] }))
      .sort((a, b) => b.stats.cpu_percent - a.stats.cpu_percent);
    return all.slice(0, 5);
  };

  const topMemory = () => {
    const stats = containerStats();
    const all = containers()
      .filter((c) => stats[c.id])
      .map((c) => ({ container: c, stats: stats[c.id] }))
      .sort((a, b) => b.stats.memory_usage_bytes - a.stats.memory_usage_bytes);
    return all.slice(0, 5);
  };

  const memPercent = (s: ContainerStats) =>
    s.memory_limit_bytes > 0 ? (s.memory_usage_bytes / s.memory_limit_bytes) * 100 : 0;

  // Scaled to what containers use, so the line moves; the machine's total
  // is in the title instead.
  const memoryMax = () => {
    const hist = getDashboardMemHistory();
    const peak = hist.length ? Math.max(...hist.map((d) => d.value)) : 0;
    const total = health()?.system_resources?.memory_total_bytes;
    const max = Math.max(peak * 1.5, 512 * 1024 * 1024);
    return total ? Math.min(max, total) : max;
  };
  const memoryTotal = () => health()?.system_resources?.memory_total_bytes;

  return (
    <div>
      <div class="page-header">
        <h1 class="page-title">
          {t("Dashboard")}
          <LastUpdated timestamp={lastUpdated()} />
        </h1>
        <div class="page-actions">
          <button class="btn btn-primary" onClick={() => openFolderDialog()}>{t("Open folder")}</button>
        </div>
      </div>

      <AppsOverview
        stacks={stacks()}
        routes={gatewayRoutes()}
        loaded={stacksState() === "ready" && devProjects() !== null}
        hasProjects={(devProjects() ?? []).length > 0}
        devProjects={devProjects() ?? []}
        workspace={workspace()}
        onNavigate={props.onNavigate}
      />

      <DesktopNudge onNavigate={props.onNavigate} />
      <AiNudge onNavigate={props.onNavigate} />

      {/* Summary cards — each resolves independently */}
      <div class="dashboard-grid">
        <div class="dashboard-stat-card">
          <div class="dashboard-stat-label">{t("Containers")}</div>
          <Show when={containersState() !== "loading"} fallback={
            <><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></>
          }>
            <Show when={containersState() === "ready"} fallback={
              <div class="dashboard-stat-error">{t(containersError())}</div>
            }>
              <div class="dashboard-stat-value">{containers().length}</div>
              <div class="dashboard-stat-sub">
                <span style={{ color: "#3fb950" }}>{tn(runningCount(), "{count} running", "{count} running")}</span>
                {containers().length - runningCount() > 0 && (
                  <span style={{ color: "#8b949e" }}>
                    {" / "}{tn(containers().length - runningCount(), "{count} stopped", "{count} stopped")}
                  </span>
                )}
              </div>
            </Show>
          </Show>
        </div>

        <div class="dashboard-stat-card">
          <div class="dashboard-stat-label">{t("Images")}</div>
          <Show when={imagesState() !== "loading"} fallback={
            <><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></>
          }>
            <Show when={imagesState() === "ready"} fallback={
              <div class="dashboard-stat-error">{t(imagesError())}</div>
            }>
              <div class="dashboard-stat-value">{images().length}</div>
              <div class="dashboard-stat-sub">{t("{size} total", { size: formatBytes(totalImageSize()) })}</div>
            </Show>
          </Show>
        </div>

        <div class="dashboard-stat-card">
          <div class="dashboard-stat-label">{t("Stacks")}</div>
          <Show when={stacksState() !== "loading"} fallback={
            <><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></>
          }>
            <Show when={stacksState() === "ready"} fallback={
              <div class="dashboard-stat-error">{t(stacksError())}</div>
            }>
              <div class="dashboard-stat-value">{stacks().length}</div>
              <div class="dashboard-stat-sub">
                <span style={{ color: "#3fb950" }}>{tn(runningStacks(), "{count} running", "{count} running")}</span>
              </div>
            </Show>
          </Show>
        </div>

        <div class="dashboard-stat-card">
          <div class="dashboard-stat-label">{t("System")}</div>
          <Show when={healthState() !== "loading"} fallback={
            <><div class="skeleton-line skeleton-line-short" /><div class="skeleton-line skeleton-line-medium" /></>
          }>
            <Show when={healthState() === "ready" && health()?.system_resources} fallback={
              <Show when={healthState() === "error"} fallback={
                <div class="dashboard-stat-value" style={{ "font-size": "14px", color: "#8b949e" }}>{t("No data")}</div>
              }>
                <div class="dashboard-stat-error">{t(healthError())}</div>
              </Show>
            }>
              {(res) => (
                <>
                  <div class="dashboard-stat-value" style={{ "font-size": "20px" }}>
                    {tn(res().cpu_count, "{count} CPU", "{count} CPUs")}
                  </div>
                  <div class="dashboard-stat-sub">
                    {t("{used} / {total} RAM", { used: formatBytes(res().memory_total_bytes - res().memory_available_bytes), total: formatBytes(res().memory_total_bytes) })}
                  </div>
                </>
              )}
            </Show>
          </Show>
        </div>
        <Show when={health()?.gpu}>
          {(gpu) => (
            <div class="dashboard-stat-card">
              <div class="dashboard-stat-label">{t("GPU")}</div>
              <div class="dashboard-stat-value" style={{ "font-size": "16px" }}>
                {gpu().utilization_percent}%
              </div>
              <div class="dashboard-stat-sub">
                {t("{used} / {total} GB VRAM", { used: (gpu().memory_used_mb / 1024).toFixed(1), total: (gpu().memory_total_mb / 1024).toFixed(1) })}
              </div>
              <div style={{ "font-size": "10px", color: "#6e7681", "margin-top": "2px" }}>
                {gpu().name}
              </div>
            </div>
          )}
        </Show>

        <Show when={(dbs()?.servers.length ?? 0) > 0 || (dbs()?.projects.length ?? 0) > 0}>
          <div class="dashboard-stat-card" style={{ cursor: "pointer" }} onClick={() => props.onNavigate?.("databases")} title={t("Go to Databases")}>
            <div class="dashboard-stat-label">{t("Databases")}</div>
            <div class="dashboard-stat-value">
              {dbs()!.servers.reduce((n, s) => n + s.databases.length, 0)}
              <span style={{ "font-size": "13px", color: "#8b949e", "font-weight": 400 }}>{" "}{tn(dbs()!.servers.length, "on {count} server", "on {count} servers")}</span>
            </div>
            <div class="dashboard-stat-sub">
              <Show when={dbs()!.projects.some((p) => p.databases.some((d) => d.error))} fallback={
                (() => {
                  const shared = dbs()!.servers.filter((s) => s.source === "workspace").length;
                  const orca = dbs()!.servers.length - shared;
                  return [shared && tn(shared, "{count} shared by the workspace", "{count} shared by the workspace"), orca && tn(orca, "{count} run by Orca", "{count} run by Orca")].filter(Boolean).join(" · ");
                })()
              }>
                <span style={{ color: "#f85149" }}>{t("A project's database can't be provided")}</span>
              </Show>
            </div>
          </div>
        </Show>

        <div
          class="dashboard-stat-card"
          style={{ cursor: "pointer" }}
          onClick={() => props.onNavigate?.("projects")}
          title={t("Go to Worktrees")}
        >
          <div class="dashboard-stat-label">{t("Worktree instances")}</div>
          <Show
            when={(devProjects()?.length ?? 0) > 0}
            fallback={
              <>
                <div class="dashboard-stat-value" style={{ "font-size": "14px", color: "#8b949e" }}>{t("No projects")}</div>
                <div class="dashboard-stat-sub">{t("Run each git worktree as its own copy of the app")}</div>
              </>
            }
          >
            <div class="dashboard-stat-value">
              {devRunning()}
              <span style={{ "font-size": "13px", color: "#8b949e", "font-weight": 400 }}>{" "}{t("/ {total} running", { total: devTotal() })}</span>
            </div>
            <div class="dashboard-stat-sub">
              {(devProjects() ?? [])
                .map((p) => {
                  const n = (p.instances ?? []).filter((i) => i.status === "running" || i.status === "partial").length;
                  return `${p.id}${n ? ` (${n})` : ""}`;
                })
                .join(" · ")}
            </div>
          </Show>
        </div>

        <div
          class="dashboard-stat-card"
          style={{ cursor: "pointer" }}
          onClick={() => props.onNavigate?.("gateway")}
          title={t("Go to Gateway")}
        >
          <div class="dashboard-stat-label">{t("Gateway")}</div>
          <Show when={gatewayStatus()} fallback={
            <div class="dashboard-stat-value" style={{ "font-size": "14px", color: "#8b949e" }}>--</div>
          }>
            {(gw) => (
              <>
                <div class="dashboard-stat-value" style={{ "font-size": "14px" }}>
                  <span style={{
                    display: "inline-block",
                    width: "8px",
                    height: "8px",
                    "border-radius": "50%",
                    background: gw().running ? "#3fb950" : "#8b949e",
                    "margin-right": "6px",
                    "vertical-align": "middle",
                  }} />
                  {gw().running ? t("Running") : t("Inactive")}
                </div>
                <div class="dashboard-stat-sub">
                  <Show when={gw().running} fallback={
                    <span style={{ color: "#8b949e" }}>{t("Enable for clean hostnames")}</span>
                  }>
                    <span style={{ color: "#3fb950" }}>{tn(gw().routes_active, "{count} route", "{count} routes")}</span>
                    <span style={{ color: "#8b949e" }}>{" "}{t("on *.{domain}", { domain: gw().domain })}</span>
                  </Show>
                </div>
                <Show when={gw().running && suggestableCount() > 0}>
                  <div style={{ "font-size": "11px", color: "#58a6ff", "margin-top": "4px" }}>
                    {tn(suggestableCount(), "{count} container could be exposed", "{count} containers could be exposed")}
                  </div>
                </Show>
              </>
            )}
          </Show>
        </div>
      </div>

      {/* Resource usage charts */}
      <div class="dashboard-chart-row">
        <div class="dashboard-chart-card">
          <div style={{ padding: "16px" }}>
            <div style={{ display: "flex", "justify-content": "space-between", "align-items": "center", "margin-bottom": "12px" }}>
              <span style={{ color: "#8b949e", "font-size": "13px" }}>{t("CPU used by containers")}</span>
              <span style={{ color: "#e6edf3", "font-size": "18px", "font-weight": "600" }}>{totalCpu().toFixed(1)}%</span>
            </div>
            <TimeChart
              data={getDashboardCpuHistory()}
              height={120}
              color="#58a6ff"
              fillColor="#58a6ff"
              maxValue={100}
              unit="%"
              formatValue={(v) => `${v.toFixed(0)}%`}
            />
          </div>
        </div>

        <div class="dashboard-chart-card">
          <div style={{ padding: "16px" }}>
            <div style={{ display: "flex", "justify-content": "space-between", "align-items": "center", "margin-bottom": "12px" }}>
              <span style={{ color: "#8b949e", "font-size": "13px" }}>
                {t("Memory used by containers")}
                <Show when={memoryTotal()}>{(total) => <span style={{ color: "#6e7681" }}> · {t("of {size}", { size: formatBytes(total()) })}</span>}</Show>
              </span>
              <span style={{ color: "#e6edf3", "font-size": "18px", "font-weight": "600" }}>{formatBytes(totalMemory())}</span>
            </div>
            <TimeChart
              data={getDashboardMemHistory()}
              height={120}
              color="#3fb950"
              fillColor="#3fb950"
              maxValue={memoryMax()}
              unit="B"
              formatValue={(v) => formatBytes(v)}
            />
          </div>
        </div>
      </div>

      {/* Top consumers */}
      <div class="consumers-grid">
        <div class="consumer-card">
          <div class="consumer-title">{t("Top CPU consumers")}</div>
          <Show when={topCpu().length > 0} fallback={
            <div style={{ color: "#484f58", "font-size": "12px" }}>{t("No running containers. Start a container to see resource usage here.")}</div>
          }>
            <table class="table" style={{ "font-size": "12px" }}>
              <thead>
                <tr>
                  <th>{t("Name")}</th>
                  <th>{t("Image")}</th>
                  <th>{t("CPU")}</th>
                  <th style={{ width: "80px" }}>{t("Trend")}</th>
                </tr>
              </thead>
              <tbody>
                <For each={topCpu()}>
                  {(item) => (
                    <tr
                      class="clickable-row"
                      onClick={() => props.onNavigate?.(`container:${item.container.id}`)}
                    >
                      <td style={{ "font-weight": "500", color: "#58a6ff", cursor: "pointer" }}>{item.container.name}</td>
                      <td class="mono" style={{ color: "#8b949e", "max-width": "140px", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}>{item.container.image}</td>
                      <td style={{ color: item.stats.cpu_percent > 80 ? "#f85149" : item.stats.cpu_percent > 50 ? "#d29922" : "#3fb950" }}>
                        {item.stats.cpu_percent.toFixed(1)}%
                      </td>
                      <td>
                        <TimeChart
                          data={getCpuChartHistory(item.container.id)}
                          height={40}
                          color="#58a6ff"
                          fillColor="#58a6ff"
                          mini
                        />
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </Show>
        </div>

        <div class="consumer-card">
          <div class="consumer-title">{t("Top memory consumers")}</div>
          <Show when={topMemory().length > 0} fallback={
            <div style={{ color: "#484f58", "font-size": "12px" }}>{t("No running containers. Start a container to see resource usage here.")}</div>
          }>
            <table class="table" style={{ "font-size": "12px" }}>
              <thead>
                <tr>
                  <th>{t("Name")}</th>
                  <th>{t("Image")}</th>
                  <th>{t("Memory")}</th>
                  <th style={{ width: "80px" }}>{t("Trend")}</th>
                </tr>
              </thead>
              <tbody>
                <For each={topMemory()}>
                  {(item) => (
                    <tr
                      class="clickable-row"
                      onClick={() => props.onNavigate?.(`container:${item.container.id}`)}
                    >
                      <td style={{ "font-weight": "500", color: "#58a6ff", cursor: "pointer" }}>{item.container.name}</td>
                      <td class="mono" style={{ color: "#8b949e", "max-width": "140px", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}>{item.container.image}</td>
                      <td>
                        {formatBytes(item.stats.memory_usage_bytes)}
                        <span style={{ color: "#484f58", "margin-left": "4px", "font-size": "10px" }}>
                          ({memPercent(item.stats).toFixed(0)}%)
                        </span>
                      </td>
                      <td>
                        <TimeChart
                          data={getMemChartHistory(item.container.id)}
                          height={40}
                          color="#3fb950"
                          fillColor="#3fb950"
                          mini
                        />
                      </td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </Show>
        </div>
      </div>
    </div>
  );
}
