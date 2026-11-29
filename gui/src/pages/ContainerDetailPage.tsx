import { createSignal, createEffect, onMount, Show, For } from "solid-js";
import { pendingContainerTab, takeContainerTab } from "../lib/containerTab";
import { invoke } from "@tauri-apps/api/core";
import { open as shellOpen } from "@tauri-apps/plugin-shell";
import type { Container, ContainerStats } from "../lib/types";
import { useRefresh } from "../lib/useRefresh";
import { usePoller } from "../lib/poller";
import { containersStore } from "../lib/dockerStore";
import { containerStateLabel, formatBytes, splitImage } from "../lib/format";
import { showToast } from "../components/Toast";
import { confirmDanger } from "../components/ConfirmDialog";
import LogViewer from "../components/LogViewer";
import XTerminal from "../components/XTerminal";
import Spinner from "../components/Spinner";
import { recordMetrics } from "../lib/metricsStore";
import { copyToClipboard } from "../lib/clipboard";
import Breadcrumb from "../components/Breadcrumb";
import Dropdown from "../components/Dropdown";
import HelpLink from "../components/HelpLink";
import ContainerOverview from "../components/ContainerOverview";
import PortMappings from "../components/PortMappings";
import { portGroups } from "../lib/ports";
import { logError } from "../lib/activityStore";
import { t } from "../lib/i18n";
import T from "../components/T";

interface ContainerDetailPageProps {
  containerId: string;
  onBack: () => void;
  onNavigate?: (target: string) => void;
  breadcrumbStack?: string | null;
}

// Example values, shown as placeholders: an image name and a tag, not prose.
const EXAMPLE_NAME = "myapp";
const DEFAULT_TAG = "latest";

type DetailTab = "overview" | "logs" | "terminal" | "inspect" | "volumes" | "resources" | "export" | "files";

export default function ContainerDetailPage(props: ContainerDetailPageProps) {
  const [container, setContainer] = createSignal<Container | null>(null);
  const [stats, setStats] = createSignal<ContainerStats | null>(null);
  const [inspectData, setInspectData] = createSignal<any>(null);
  const [activeTab, setActiveTab] = createSignal<DetailTab>((takeContainerTab(props.containerId) as DetailTab | null) ?? "overview");
  const [_loading, setLoading] = createSignal(false);
  const [actionInProgress, setActionInProgress] = createSignal(false);
  const [dockerRunCmd, setDockerRunCmd] = createSignal<string | null>(null);
  const [composeYaml, setComposeYaml] = createSignal<string | null>(null);

  // Resource editing state
  const [editMemory, setEditMemory] = createSignal("");
  const [editCpu, setEditCpu] = createSignal("");
  const [editRestart, setEditRestart] = createSignal("no");
  const [resourceSaving, setResourceSaving] = createSignal(false);

  // File browser state
  interface FileEntry { name: string; size: string; permissions: string; modified: string; is_dir: boolean; link_target?: string }
  const [fileBrowserPath, setFileBrowserPath] = createSignal("/");
  const [files, setFiles] = createSignal<FileEntry[]>([]);
  const [filesLoading, setFilesLoading] = createSignal(false);
  const [fileError, setFileError] = createSignal<string | null>(null);
  const [fileContent, setFileContent] = createSignal<string | null>(null);
  const [fileContentPath, setFileContentPath] = createSignal("");

  // Gateway expose state
  const [showExposeDialog, setShowExposeDialog] = createSignal(false);
  const [exposeHostname, setExposeHostname] = createSignal("");
  const [exposePort, setExposePort] = createSignal("80");
  const [exposing, setExposing] = createSignal(false);
  const [existingRoute, setExistingRoute] = createSignal<{ hostname: string; url: string } | null>(null);
  // Configured gateway domain (e.g. "localhost", "dev.example.com"). We
  // load this when opening the expose dialog so the suffix / preview
  // / POST body all use the user's actual configured domain rather than
  // hardcoding ".localhost".
  const [exposeDomain, setExposeDomain] = createSignal("localhost");
  // Bumped after exposing or unexposing, so the overview re-reads the routes.
  const [routesVersion, setRoutesVersion] = createSignal(0);

  // Commit dialog state
  const [showCommitDialog, setShowCommitDialog] = createSignal(false);
  const [commitRepo, setCommitRepo] = createSignal("");
  const [commitTag, setCommitTag] = createSignal("latest");
  const [committing, setCommitting] = createSignal(false);

  // Export tar state
  const [exportTarPath, setExportTarPath] = createSignal("");
  const [exportingTar, setExportingTar] = createSignal(false);

  // Rename state
  const [renaming, setRenaming] = createSignal(false);
  const [renameValue, setRenameValue] = createSignal("");


  // The container comes from the shared list (refreshed by Docker events);
  // keep the last one seen in case it disappears.
  const containerList = containersStore.use();
  createEffect(() => {
    const c = containerList.list().find((x) => x.id === props.containerId);
    if (c) setContainer({ ...c });
  });
  const fetchContainer = () => containerList.refresh();

  useRefresh(fetchContainer);

  const fetchStats = async () => {
    try {
      const s = (await invoke("container_stats", { id: props.containerId })) as ContainerStats;
      setStats(s);
      recordMetrics(props.containerId, {
        timestamp: Date.now(),
        cpu: s.cpu_percent,
        memory: s.memory_usage_bytes,
        memoryLimit: s.memory_limit_bytes,
        networkRx: s.network_rx_bytes,
        networkTx: s.network_tx_bytes,
      });
    } catch {
      // Container may not be running
    }
  };

  const fetchInspect = async () => {
    try {
      const data = await invoke("inspect_container", { id: props.containerId });
      setInspectData(data);
    } catch {
      // May fail
    }
  };

  // Stats only while the overview tab shows a running container.
  usePoller(() => {
    if (activeTab() === "overview" && container()?.state === "Running") return fetchStats();
  }, 3000);

  onMount(async () => {
    setLoading(true);
    await fetchInspect();
    setLoading(false);
  });

  const switchTab = (tab: DetailTab) => {
    setActiveTab(tab);
    if (tab === "overview" && container()?.state === "Running") void fetchStats();

    if (tab === "resources") {
      initResourceFields();
    }
    if (tab === "export") {
      fetchExportData();
    }
    if (tab === "files") {
      setFileBrowserPath("/");
      setFileContent(null);
      setFileError(null);
      fetchContainerFiles("/");
    }
  };
  // "Shell" on this very container while its page is open.
  createEffect(() => {
    if (!pendingContainerTab()) return;
    const tab = takeContainerTab(props.containerId);
    if (tab) switchTab(tab as DetailTab);
  });

  const fetchExportData = async () => {
    try {
      const [run, compose] = await Promise.allSettled([
        invoke("export_docker_run", { id: props.containerId }),
        invoke("export_compose", { id: props.containerId }),
      ]);
      if (run.status === "fulfilled") setDockerRunCmd(run.value as string);
      if (compose.status === "fulfilled") setComposeYaml(compose.value as string);
    } catch {
      // May fail
    }
  };

  const initResourceFields = () => {
    const data = inspectData();
    if (!data) return;
    // Memory: show in MB if set, empty if unlimited
    const memBytes = data.memory_limit;
    if (memBytes && memBytes > 0) {
      const mb = memBytes / (1024 * 1024);
      if (mb >= 1024 && mb % 1024 === 0) {
        setEditMemory(`${mb / 1024}`);
      } else {
        setEditMemory(`${Math.round(mb)}`);
      }
    } else {
      setEditMemory("");
    }
    // CPU: show cores if set
    const cpuCores = data.cpu_limit;
    if (cpuCores && cpuCores > 0) {
      setEditCpu(`${cpuCores}`);
    } else {
      setEditCpu("");
    }
    // Restart policy
    setEditRestart(data.restart_policy || "no");
  };

  // --- File Browser ---
  const fetchContainerFiles = async (path: string) => {
    setFilesLoading(true);
    setFileContent(null);
    setFileError(null);
    try {
      const result = (await invoke("container_list_files", { id: props.containerId, path })) as { entries: FileEntry[]; path: string };
      setFiles(result.entries);
      setFileBrowserPath(path || "/");
    } catch (e) {
      const msg = typeof e === "string" ? e : (e as any)?.message || String(e);
      logError(`Failed to browse container files: ${msg}`, `Container ${props.containerId}, path "${path}"`);
      setFileError(msg);
      setFiles([]);
    } finally {
      setFilesLoading(false);
    }
  };

  const navigateToDir = (dirName: string) => {
    const current = fileBrowserPath();
    const newPath = current === "/" ? `/${dirName}` : `${current}/${dirName}`;
    fetchContainerFiles(newPath);
  };

  const navigateUp = () => {
    const current = fileBrowserPath();
    const parent = current.substring(0, current.lastIndexOf("/")) || "/";
    fetchContainerFiles(parent);
  };

  const navigateToSegment = (index: number) => {
    const segments = fileBrowserPath().split("/").filter(Boolean);
    const newPath = "/" + segments.slice(0, index + 1).join("/");
    fetchContainerFiles(newPath);
  };

  const readContainerFile = async (filePath: string) => {
    const current = fileBrowserPath();
    const fullPath = current === "/" ? `/${filePath}` : `${current}/${filePath}`;
    try {
      const result = (await invoke("container_read_file", { id: props.containerId, path: fullPath })) as { content: string };
      setFileContent(result.content);
      setFileContentPath(filePath);
    } catch (e) {
      logError(`Failed to read container file: ${e}`, `Container ${props.containerId}, path "${fullPath}"`);
      showToast(t("Failed to read file: {error}", { error: String(e) }), "error");
    }
  };

  // --- Container Commit ---
  const doCommit = async () => {
    const repo = commitRepo().trim();
    if (!repo) {
      showToast(t("Repository name is required"), "error");
      return;
    }
    setCommitting(true);
    try {
      const tag = commitTag().trim() || "latest";
      await invoke("commit_container", { id: props.containerId, repo, tag });
      showToast(t("Image created: {image}", { image: `${repo}:${tag}` }), "success");
      setShowCommitDialog(false);
      setCommitRepo("");
      setCommitTag("latest");
    } catch (e) {
      logError(`Failed to commit container: ${e}`, `Container ${container()?.name || props.containerId}`);
      showToast(t("Commit failed: {error}", { error: String(e) }), "error");
    } finally {
      setCommitting(false);
    }
  };

  // --- Container Export to Tar ---
  const doExportTar = async () => {
    const path = exportTarPath().trim();
    if (!path) {
      showToast(t("File path is required"), "error");
      return;
    }
    setExportingTar(true);
    try {
      await invoke("export_container_tar", { id: props.containerId, path });
      showToast(t("Container exported to {path}", { path }), "success");
      setExportTarPath("");
    } catch (e) {
      logError(`Failed to export container: ${e}`, `Container ${container()?.name || props.containerId}`);
      showToast(t("Export failed: {error}", { error: String(e) }), "error");
    } finally {
      setExportingTar(false);
    }
  };

  const startRename = () => {
    const c = container();
    if (!c) return;
    setRenameValue(c.name);
    setRenaming(true);
  };

  const doRename = async () => {
    const newName = renameValue().trim();
    const c = container();
    if (!newName || !c || newName === c.name) {
      setRenaming(false);
      return;
    }
    try {
      await invoke("rename_container", { id: props.containerId, name: newName });
      showToast(t("Container renamed to \"{name}\"", { name: newName }), "success");
      await fetchContainer();
    } catch (e) {
      logError(`Failed to rename container: ${e}`, `Container ${c.name}`);
      showToast(t("Rename failed: {error}", { error: String(e) }), "error");
    }
    setRenaming(false);
  };

  const openExposeDialog = async () => {
    const c = container();
    if (!c) return;
    // Pull the configured gateway domain so the hostname suffix and URL
    // preview reflect the user's real setup (matches how GatewayPage
    // handleAddRoute / handleSaveEdit resolve the domain).
    try {
      const s = (await invoke("gateway_status")) as { domain?: string } | null;
      setExposeDomain(s?.domain || "localhost");
    } catch {
      setExposeDomain("localhost");
    }
    // Check if route already exists
    try {
      const routes = (await invoke("gateway_list_routes")) as Array<{ hostname: string; container_name: string; url: string }>;
      const existing = routes.find((r) => r.container_name === c.name);
      if (existing) {
        setExistingRoute({ hostname: existing.hostname, url: existing.url || `https://${existing.hostname}` });
        setShowExposeDialog(true);
        return;
      }
    } catch {}
    setExistingRoute(null);
    // Pre-fill hostname from container name
    const sanitized = c.name.toLowerCase().replace(/[^a-z0-9-]/g, "-").replace(/^-+|-+$/g, "");
    setExposeHostname(sanitized);
    // Use container's first exposed port if available
    if (c.ports && c.ports.length > 0) {
      setExposePort(String(c.ports[0].container_port));
    } else {
      setExposePort("80");
    }
    setShowExposeDialog(true);
  };

  const handleExpose = async (e: Event) => {
    e.preventDefault();
    const c = container();
    if (!c) return;
    const hostname = exposeHostname().trim();
    const port = parseInt(exposePort(), 10);
    if (!hostname || isNaN(port)) return;

    const domain = exposeDomain() || "localhost";
    const fullHostname = hostname.includes(".") ? hostname : `${hostname}.${domain}`;
    setExposing(true);
    try {
      await invoke("gateway_add_route", {
        hostname: fullHostname,
        containerName: c.name,
        port,
      });
      showToast(t("Exposed {name} at {hostname}", { name: c.name, hostname: fullHostname }), "success");
      // stays open on the new route, so its page is one click away
      setExistingRoute({ hostname: fullHostname, url: `https://${fullHostname}` });
      setRoutesVersion((v) => v + 1);
    } catch (err) {
      logError(`Failed to expose container: ${err}`);
      showToast(t("Failed to expose: {error}", { error: String(err) }), "error");
    }
    setExposing(false);
  };

  const handleUnexpose = async () => {
    const route = existingRoute();
    if (!route) return;
    try {
      await invoke("gateway_remove_route", { hostname: route.hostname });
      showToast(t("Route {hostname} removed", { hostname: route.hostname }), "success");
      setShowExposeDialog(false);
      setExistingRoute(null);
      setRoutesVersion((v) => v + 1);
    } catch (err) {
      logError(`Failed to remove route: ${err}`);
      showToast(t("Failed to remove: {error}", { error: String(err) }), "error");
    }
  };

  const saveResources = async () => {
    setResourceSaving(true);
    try {
      const memStr = editMemory().trim();
      const cpuStr = editCpu().trim();

      // Build the update params
      const params: any = { id: props.containerId };

      if (memStr) {
        const num = parseFloat(memStr);
        if (!isNaN(num) && memStr === `${num}`) {
          params.memory_limit = `${num}m`;
        } else {
          params.memory_limit = memStr;
        }
      }

      if (cpuStr) {
        const cpuNum = parseFloat(cpuStr);
        if (!isNaN(cpuNum) && cpuNum > 0) {
          params.cpu_limit = cpuNum;
        }
      }

      params.restart_policy = editRestart();

      await invoke("update_container", params);
      showToast(t("Resources updated"), "success");
      // Re-fetch to reflect new values
      await fetchInspect();
    } catch (err) {
      const cName = container()?.name || props.containerId;
      logError(`Failed to update container resources: ${err}`, `Container "${cName}"`);
      showToast(t("Update failed: {error}", { error: String(err) }), "error");
    }
    setResourceSaving(false);
  };

  const doAction = async (action: string) => {
    setActionInProgress(true);
    try {
      await invoke(action, { id: props.containerId });
      showToast(action === "start_container" ? t("Container start successful") : t("Container stop successful"), "success");
      await fetchContainer();
    } catch (err) {
      const cName = container()?.name || props.containerId;
      logError(`Failed to ${action.replace("_container", "")} container: ${err}`, `Container "${cName}"`);
      showToast(action === "start_container" ? t("Start failed: {error}", { error: String(err) }) : t("Stop failed: {error}", { error: String(err) }), "error");
    }
    setActionInProgress(false);
  };

  const doRestart = async () => {
    setActionInProgress(true);
    try {
      await invoke("stop_container", { id: props.containerId });
      await invoke("start_container", { id: props.containerId });
      showToast(t("Container restart successful"), "success");
      await fetchContainer();
    } catch (err) {
      const cName = container()?.name || props.containerId;
      logError(`Failed to restart container: ${err}`, `Container "${cName}"`);
      showToast(t("Restart failed: {error}", { error: String(err) }), "error");
    }
    setActionInProgress(false);
  };

  const doRemove = async () => {
    const c = container();
    if (!c) return;
    if (!await confirmDanger(t("Remove container"), t("Remove container '{name}'? This cannot be undone.", { name: c.name }))) return;
    setActionInProgress(true);
    try {
      await invoke("remove_container", { id: props.containerId });
      showToast(t("Container removed"), "success");
      props.onBack();
    } catch (err) {
      const cName = container()?.name || props.containerId;
      logError(`Failed to remove container: ${err}`, `Container "${cName}"`);
      showToast(t("Remove failed: {error}", { error: String(err) }), "error");
      setActionInProgress(false);
    }
  };

  const stateClass = (state: string) => {
    switch (state) {
      case "Running": return "state-running";
      case "Exited": return "state-exited";
      case "Created": return "state-created";
      case "Paused": return "state-paused";
      default: return "state-stopped";
    }
  };

  const getContainerEnv = (): string[] => {
    const data = inspectData();
    if (!data) return [];
    const env = data?.Config?.Env || data?.config?.env || data?.env || [];
    return Array.isArray(env) ? env : [];
  };

  const getContainerMounts = (): any[] => {
    const data = inspectData();
    if (!data) return [];
    return data?.mounts || data?.Mounts || [];
  };

  return (
    <div class="detail-page">
      {/* Breadcrumb */}
      <Breadcrumb
        items={
          props.breadcrumbStack
            ? [
                { label: t("Containers"), onClick: () => props.onNavigate?.("containers") },
                { label: props.breadcrumbStack, onClick: () => props.onNavigate?.(`stack:${props.breadcrumbStack}`) },
                { label: container()?.name ?? "..." },
              ]
            : [
                { label: t("Containers"), onClick: () => props.onBack() },
                { label: container()?.name ?? "..." },
              ]
        }
      />

      {/* Header bar */}
      <div class="detail-page-header">

        <Show when={container()} fallback={
          <div class="detail-page-info">
            <div class="detail-page-name">{t("Loading...")}</div>
          </div>
        }>
          {(c) => (
            <>
              <div class="detail-page-info">
                <Show when={renaming()} fallback={
                  <div
                    class="detail-page-name"
                    onClick={startRename}
                    title={t("Click to rename")}
                    style={{ cursor: "pointer" }}
                  >
                    {c().name}
                    <span class={`state-badge detail-state ${stateClass(c().state)}`}>
                      <Show when={c().state === "Running"}><span class="detail-state-dot" /></Show>
                      {containerStateLabel(c().state)}{c().state === "Running" && c().health_status === "healthy" ? ` · ${t("Healthy")}` : c().state === "Running" && c().health_status === "unhealthy" ? ` · ${t("Unhealthy")}` : ""}
                    </span>
                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="#8b949e" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style={{ "margin-left": "6px", "vertical-align": "middle", opacity: "0.6" }}><path d="M17 3a2.83 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/></svg>
                  </div>
                }>
                  <div class="detail-page-name" style={{ display: "flex", "align-items": "center", gap: "8px" }}>
                    <input
                      class="form-input"
                      type="text"
                      value={renameValue()}
                      onInput={(e) => setRenameValue(e.currentTarget.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") doRename();
                        if (e.key === "Escape") setRenaming(false);
                      }}
                      autofocus
                      style={{
                        "font-size": "18px",
                        "font-weight": "600",
                        padding: "2px 8px",
                        width: "auto",
                        "min-width": "200px",
                        background: "#161b22",
                        border: "1px solid #58a6ff",
                      }}
                    />
                    <button class="btn btn-primary" style={{ padding: "4px 12px", "font-size": "12px" }} onClick={doRename}>{t("Save")}</button>
                    <button class="btn" style={{ padding: "4px 12px", "font-size": "12px" }} onClick={() => setRenaming(false)}>{t("Cancel")}</button>
                  </div>
                </Show>
                <div class="detail-page-image" title={c().image}>
                  <button class="image-ref" onClick={() => props.onNavigate?.(`image:${c().image.split("@")[0]}`)} title={t("{image}\nShow it on the Images page", { image: c().image })}>
                    <Show when={splitImage(c().image).from}><span class="image-ref-from">{splitImage(c().image).from}/</span></Show>
                    <span class="image-ref-name">{splitImage(c().image).name}</span>
                    <Show when={splitImage(c().image).digest}><span class="image-ref-from">@{splitImage(c().image).digest}</span></Show>
                    <svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9 6l6 6-6 6" /></svg>
                  </button>
                </div>
              </div>

              <div class="detail-page-actions container-actions">
                <Show when={actionInProgress()}>
                  <Spinner size={14} />
                </Show>
                <Show when={c().state !== "Running"}>
                  <button class="btn btn-sm btn-primary btn-iconed" onClick={() => doAction("start_container")} disabled={actionInProgress()}>
                    <svg viewBox="0 0 24 24"><path d="M7 4l13 8-13 8z" /></svg>{t("Start")}
                  </button>
                </Show>
                <Show when={c().state === "Running"}>
                  <button class="btn btn-sm btn-iconed" onClick={() => doAction("stop_container")} disabled={actionInProgress()}>
                    <svg viewBox="0 0 24 24"><rect x="6" y="6" width="12" height="12" rx="1.5" /></svg>{t("Stop")}
                  </button>
                  <button class="btn btn-sm btn-iconed" onClick={doRestart} disabled={actionInProgress()}>
                    <svg viewBox="0 0 24 24"><path d="M20 12a8 8 0 1 1-3-6.2M20 4v5h-5" /></svg>{t("Restart")}
                  </button>
                </Show>
                <button class="btn btn-sm btn-iconed" onClick={openExposeDialog} disabled={actionInProgress()}
                  title={t("Give this container an https://….localhost address through the gateway")}>
                  <svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9" /><path d="M3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18" /></svg>{t("Expose via gateway")}
                </button>
                <button class="btn btn-sm btn-iconed" onClick={() => setShowCommitDialog(true)} disabled={actionInProgress()}
                  title={t("Save the container's current file system as a new image")}>
                  <svg viewBox="0 0 24 24"><path d="M12 3v12M7 10l5 5 5-5M4 21h16" /></svg>{t("Save as image")}
                </button>
                <Show when={c().state !== "Running"}>
                  <button class="btn btn-sm btn-danger-outline" onClick={doRemove} disabled={actionInProgress()}>
                    {t("Remove")}
                  </button>
                </Show>
              </div>
            </>
          )}
        </Show>
      </div>

      {/* Tab bar */}
      <div class="detail-tab-bar">
        <button
          class={`detail-tab-item ${activeTab() === "overview" ? "active" : ""}`}
          onClick={() => switchTab("overview")}
        >
          {t("Overview")}
        </button>
        <button
          class={`detail-tab-item ${activeTab() === "logs" ? "active" : ""}`}
          onClick={() => switchTab("logs")}
        >
          {t("Logs")}
        </button>
        <Show when={container()?.state === "Running"}>
          <button
            class={`detail-tab-item ${activeTab() === "terminal" ? "active" : ""}`}
            onClick={() => switchTab("terminal")}
          >
            {t("Terminal")}
          </button>
        </Show>
        <Show when={container()?.state === "Running"}>
          <button
            class={`detail-tab-item ${activeTab() === "files" ? "active" : ""}`}
            onClick={() => switchTab("files")}
          >
            {t("Files")}
          </button>
        </Show>
        <button
          class={`detail-tab-item ${activeTab() === "inspect" ? "active" : ""}`}
          onClick={() => switchTab("inspect")}
        >
          {t("Inspect")}
        </button>
        <button
          class={`detail-tab-item ${activeTab() === "volumes" ? "active" : ""}`}
          onClick={() => switchTab("volumes")}
        >
          {t("Volumes")}
        </button>
        <button
          class={`detail-tab-item ${activeTab() === "resources" ? "active" : ""}`}
          onClick={() => switchTab("resources")}
        >
          {t("Resources")}
        </button>
        <button
          class={`detail-tab-item ${activeTab() === "export" ? "active" : ""}`}
          onClick={() => switchTab("export")}
        >
          {t("Export")}
        </button>
      </div>

      {/* Tab content */}
      <div class="detail-tab-content">
        {/* Overview tab */}
        <Show when={activeTab() === "overview" && container()}>
          {(c) => (
            <ContainerOverview
              container={c()}
              stats={stats()}
              inspect={inspectData()}
              onTab={(tab) => switchTab(tab)}
              onExpose={openExposeDialog}
              onOpenStack={(s) => props.onNavigate?.(`stack:${s}`)}
              onOpenImage={(ref) => props.onNavigate?.(`image:${ref}`)}
              routesVersion={routesVersion()}
            />
          )}
        </Show>

        {/* Logs tab */}
        <Show when={activeTab() === "logs" && container()}>
          {(c) => (
            <LogViewer
              containerId={c().id}
              containerName={c().name}
            />
          )}
        </Show>

        {/* Terminal tab */}
        <Show when={activeTab() === "terminal" && container()?.state === "Running" && container()}>
          {(c) => (
            <XTerminal
              containerId={c().id}
              containerName={c().name}
            />
          )}
        </Show>

        {/* Inspect tab */}
        <Show when={activeTab() === "inspect"}>
          <div class="detail-inspect">
            <Show when={container()}>
              {(c) => (
                <div class="detail-info-section">
                  {/* Environment variables */}
                  <h3 class="detail-section-title">{t("Environment variables")}</h3>
                  <Show when={getContainerEnv().length > 0} fallback={
                    <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("Not available")}</div>
                  }>
                    <div class="detail-env-list">
                      <For each={getContainerEnv()}>
                        {(envVar) => {
                          const parts = (envVar as string).split("=");
                          const key = parts[0];
                          const val = parts.slice(1).join("=");
                          return (
                            <div class="mono" style={{ "line-height": "1.8", "font-size": "12px" }}>
                              <span style={{ color: "#58a6ff" }}>{key}</span>=<span>{val}</span>
                            </div>
                          );
                        }}
                      </For>
                    </div>
                  </Show>

                  {/* Ports */}
                  <h3 class="detail-section-title" style={{ "margin-top": "24px" }}>{t("Port mappings")}</h3>
                  <Show when={c().ports.length > 0} fallback={
                    <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("No ports exposed")}</div>
                  }>
                    <div style={{ "margin-top": "8px" }}>
                      <PortMappings groups={portGroups(c().image, c().ports)} cards />
                    </div>
                  </Show>

                  {/* Mounts */}
                  <h3 class="detail-section-title" style={{ "margin-top": "24px" }}>{t("Mounts")}</h3>
                  <Show when={getContainerMounts().length > 0} fallback={
                    <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("None")}</div>
                  }>
                    <For each={getContainerMounts()}>
                      {(m: any) => {
                        const mountType = m.type || m.Type || (m.source?.startsWith("/") ? "bind" : "volume");
                        const isVolume = mountType === "volume";
                        const volumeName = isVolume ? (m.name || m.Name || m.source || m.Source) : null;
                        return (
                          <div class="mono" style={{ "line-height": "1.8", "font-size": "12px", display: "flex", "align-items": "center", gap: "4px" }}>
                            <Show when={isVolume && volumeName && props.onNavigate} fallback={
                              <span style={{ color: "#8b949e" }}>{m.source || m.Source}</span>
                            }>
                              <a
                                style={{ color: "#58a6ff", cursor: "pointer" }}
                                onClick={() => props.onNavigate?.(`volume:${volumeName}`)}
                              >
                                {m.source || m.Source}
                              </a>
                            </Show>
                            <span style={{ color: "#484f58" }}> {"\u2192"} </span>
                            <span>{m.destination || m.Destination}</span>
                            <span style={{ color: "#6e7681", "font-size": "11px", "margin-left": "4px" }}>({m.rw === false ? "ro" : "rw"})</span>
                          </div>
                        );
                      }}
                    </For>
                  </Show>

                  {/* Labels */}
                  <h3 class="detail-section-title" style={{ "margin-top": "24px" }}>{t("Labels")}</h3>
                  <Show when={Object.keys(c().labels).length > 0} fallback={
                    <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("None")}</div>
                  }>
                    <For each={Object.entries(c().labels)}>
                      {([k, v]) => (
                        <div class="mono" style={{ "line-height": "1.8", "font-size": "12px" }}>
                          <span style={{ color: "#58a6ff" }}>{k}</span>=<span>{v}</span>
                        </div>
                      )}
                    </For>
                  </Show>

                  {/* Diagnostics */}
                  <Show when={inspectData() && (c().state === "Exited" || c().state === "Dead" || c().state === "Created")}>
                    <h3 class="detail-section-title" style={{ "margin-top": "24px", color: "#f85149" }}>{t("Diagnostics")}</h3>
                    <div style={{ background: "#da363311", border: "1px solid #da363333", "border-radius": "8px", padding: "14px", "font-size": "13px" }}>
                      <Show when={inspectData()?.exit_code !== undefined && inspectData()?.exit_code !== null}>
                        <div>
                          <span style={{ color: "#8b949e" }}>{t("Exit code:")}</span>{" "}
                          <span class="mono" style={{ color: inspectData()?.exit_code === 0 ? "#3fb950" : "#f85149" }}>
                            {inspectData()?.exit_code}
                          </span>
                        </div>
                      </Show>
                      <Show when={inspectData()?.error}>
                        <div style={{ "margin-top": "6px" }}>
                          <span style={{ color: "#8b949e" }}>{t("Error:")}</span>{" "}
                          <span class="mono" style={{ color: "#f85149" }}>{inspectData()?.error}</span>
                        </div>
                      </Show>
                      <Show when={inspectData()?.oom_killed}>
                        <div style={{ "margin-top": "6px", color: "#f85149", "font-weight": "600" }}>
                          {t("Container was killed due to out-of-memory (OOM)")}
                        </div>
                      </Show>
                      <Show when={inspectData()?.started_at}>
                        <div style={{ "margin-top": "6px" }}>
                          <span style={{ color: "#8b949e" }}>{t("Started:")}</span>{" "}
                          <span class="mono">{inspectData()?.started_at}</span>
                        </div>
                      </Show>
                      <Show when={inspectData()?.finished_at}>
                        <div style={{ "margin-top": "6px" }}>
                          <span style={{ color: "#8b949e" }}>{t("Finished:")}</span>{" "}
                          <span class="mono">{inspectData()?.finished_at}</span>
                        </div>
                      </Show>
                      <Show when={!inspectData()?.error && inspectData()?.exit_code !== 0 && inspectData()?.exit_code !== undefined}>
                        <div style={{ "margin-top": "10px", color: "#8b949e", "font-style": "italic" }}>
                          {t("Tip: Check the Logs tab for more details about why this container exited.")}
                        </div>
                      </Show>
                    </div>
                  </Show>
                </div>
              )}
            </Show>
          </div>
        </Show>

        {/* Volumes tab */}
        <Show when={activeTab() === "volumes"}>
          <div class="detail-overview">
            <div class="detail-info-section">
              <h3 class="detail-section-title">{t("Mounts & volumes")}</h3>
              <Show when={getContainerMounts().length > 0} fallback={
                <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("No mounts configured for this container.")}</div>
              }>
                <div style={{ display: "flex", "flex-direction": "column", gap: "12px" }}>
                  <For each={getContainerMounts()}>
                    {(m: any) => {
                      const mountType = m.type || m.Type || (m.source && m.source.startsWith("/") ? "bind" : "volume");
                      const mountSource = m.source || m.Source || "-";
                      const mountDest = m.destination || m.Destination || m.target || m.Target || "-";
                      const isReadOnly = m.rw === false || m.RW === false || m.read_only === true || m.mode === "ro";
                      const mode = isReadOnly ? "ro" : "rw";
                      const volumeName = mountType === "volume" ? (m.name || m.Name || mountSource) : null;
                      return (
                        <div style={{
                          background: "rgba(255, 255, 255, 0.03)",
                          border: "1px solid rgba(255, 255, 255, 0.06)",
                          "border-radius": "8px",
                          padding: "16px",
                        }}>
                          <div style={{ display: "flex", "align-items": "center", gap: "8px", "margin-bottom": "12px" }}>
                            <span style={{
                              padding: "2px 8px",
                              "border-radius": "4px",
                              "font-size": "11px",
                              "font-weight": "600",
                              "text-transform": "uppercase",
                              background: mountType === "volume" ? "rgba(88, 166, 255, 0.15)" : mountType === "bind" ? "rgba(163, 113, 247, 0.15)" : "rgba(139, 148, 158, 0.15)",
                              color: mountType === "volume" ? "#58a6ff" : mountType === "bind" ? "#a371f7" : "#8b949e",
                            }}>
                              {mountType}
                            </span>
                            <span style={{
                              padding: "2px 8px",
                              "border-radius": "4px",
                              "font-size": "11px",
                              "font-weight": "600",
                              background: mode === "ro" ? "rgba(248, 81, 73, 0.15)" : "rgba(63, 185, 80, 0.15)",
                              color: mode === "ro" ? "#f85149" : "#3fb950",
                            }}>
                              {mode}
                            </span>
                          </div>
                          <div class="card-grid">
                            <div class="card-label">{t("Source")}</div>
                            <div class="card-value mono" style={{ "font-size": "12px", "word-break": "break-all" }}>{mountSource}</div>
                            <div class="card-label">{t("Destination")}</div>
                            <div class="card-value mono" style={{ "font-size": "12px", "word-break": "break-all" }}>{mountDest}</div>
                          </div>
                          <Show when={volumeName && props.onNavigate}>
                            <div style={{ "margin-top": "12px", display: "flex", gap: "8px" }}>
                              <button
                                class="btn btn-sm"
                                onClick={() => props.onNavigate?.(`volume:${volumeName}`)}
                                style={{ "font-size": "12px" }}
                              >
                                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><ellipse cx="12" cy="5" rx="9" ry="3"/><path d="M3 5V19A9 3 0 0021 19V5"/><path d="M3 12A9 3 0 0021 12"/></svg>
                                {t("View volume")}
                              </button>
                              <button
                                class="btn btn-sm"
                                onClick={() => props.onNavigate?.(`volume:${volumeName}`)}
                                style={{ "font-size": "12px" }}
                              >
                                <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M4 7v10c0 1.1.9 2 2 2h12a2 2 0 002-2V7"/><path d="M7 4h10a2 2 0 012 2v1H5V6a2 2 0 012-2z"/><line x1="9" y1="11" x2="15" y2="11"/></svg>
                                {t("Browse files")}
                              </button>
                            </div>
                          </Show>
                        </div>
                      );
                    }}
                  </For>
                </div>
              </Show>
            </div>
          </div>
        </Show>

        {/* Resources tab */}
        <Show when={activeTab() === "resources"}>
          <div class="detail-overview">
            <div class="detail-info-section">
              <h3 class="detail-section-title">{t("Resource limits")}</h3>
              <p style={{ color: "#8b949e", "font-size": "13px", "margin-bottom": "16px" }}>
                {t("Changes apply to the running container right away.")}{" "}
                <HelpLink path="/docs/containers/#change-resource-limits-live" />
              </p>

              <div style={{ display: "flex", "flex-direction": "column", gap: "16px", "max-width": "480px" }}>
                {/* Memory Limit */}
                <div style={{
                  background: "rgba(255, 255, 255, 0.03)",
                  border: "1px solid rgba(255, 255, 255, 0.06)",
                  "border-radius": "8px",
                  padding: "16px",
                }}>
                  <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "8px" }}>
                    <label style={{ color: "#e6edf3", "font-size": "13px", "font-weight": "500" }}>{t("Memory limit")}</label>
                    <Show when={inspectData()?.memory_limit}>
                      <span style={{ color: "#8b949e", "font-size": "12px" }}>
                        {t("Current: {value}", { value: formatBytes(inspectData()?.memory_limit || 0) })}
                      </span>
                    </Show>
                  </div>
                  <div style={{ display: "flex", "align-items": "center", gap: "8px" }}>
                    <input
                      type="text"
                      class="form-input"
                      placeholder={t("e.g. 512 (MB)")}
                      value={editMemory()}
                      onInput={(e) => setEditMemory(e.currentTarget.value)}
                      style={{ flex: "1" }}
                    />
                    <span style={{ color: "#8b949e", "font-size": "13px", "min-width": "24px" }}>{t("MB")}</span>
                  </div>
                  <div style={{ color: "#484f58", "font-size": "11px", "margin-top": "6px" }}>
                    {t("Leave empty for no limit. Supports values like 512, 1024, or 2048.")}
                  </div>
                </div>

                {/* CPU Limit */}
                <div style={{
                  background: "rgba(255, 255, 255, 0.03)",
                  border: "1px solid rgba(255, 255, 255, 0.06)",
                  "border-radius": "8px",
                  padding: "16px",
                }}>
                  <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "8px" }}>
                    <label style={{ color: "#e6edf3", "font-size": "13px", "font-weight": "500" }}>{t("CPU limit")}</label>
                    <Show when={inspectData()?.cpu_limit}>
                      <span style={{ color: "#8b949e", "font-size": "12px" }}>
                        {t("Current: {cores} cores", { cores: inspectData()?.cpu_limit?.toFixed(2) })}
                      </span>
                    </Show>
                  </div>
                  <div style={{ display: "flex", "align-items": "center", gap: "8px" }}>
                    <input
                      type="text"
                      class="form-input"
                      placeholder={t("e.g. 0.5, 1.0, 2.0")}
                      value={editCpu()}
                      onInput={(e) => setEditCpu(e.currentTarget.value)}
                      style={{ flex: "1" }}
                    />
                    <span style={{ color: "#8b949e", "font-size": "13px", "min-width": "40px" }}>{t("cores")}</span>
                  </div>
                  <div style={{ color: "#484f58", "font-size": "11px", "margin-top": "6px" }}>
                    {t("Leave empty for no limit. Use decimal values: 0.5 = half a core, 2.0 = two cores.")}
                  </div>
                </div>

                {/* Restart Policy */}
                <div style={{
                  background: "rgba(255, 255, 255, 0.03)",
                  border: "1px solid rgba(255, 255, 255, 0.06)",
                  "border-radius": "8px",
                  padding: "16px",
                }}>
                  <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "8px" }}>
                    <label style={{ color: "#e6edf3", "font-size": "13px", "font-weight": "500" }}>{t("Restart policy")}</label>
                    <Show when={inspectData()?.restart_policy}>
                      <span style={{ color: "#8b949e", "font-size": "12px" }}>
                        {t("Current: {value}", { value: inspectData()?.restart_policy })}
                      </span>
                    </Show>
                  </div>
                  <Dropdown
                    value={editRestart()}
                    options={[
                      { value: "no", label: t("No") },
                      { value: "always", label: t("Always") },
                      { value: "unless-stopped", label: t("Unless stopped") },
                      { value: "on-failure", label: t("On failure") },
                    ]}
                    onChange={(v) => setEditRestart(v)}
                  />
                  <div style={{ color: "#484f58", "font-size": "11px", "margin-top": "6px" }}>
                    {t("Controls whether the container restarts automatically after exiting or on system reboot.")}
                  </div>
                </div>

                {/* Save button */}
                <div style={{ display: "flex", gap: "8px", "margin-top": "4px" }}>
                  <button
                    class="btn btn-primary"
                    onClick={saveResources}
                    disabled={resourceSaving()}
                  >
                    {resourceSaving() ? t("Saving...") : t("Apply changes")}
                  </button>
                  <button
                    class="btn"
                    onClick={initResourceFields}
                    disabled={resourceSaving()}
                  >
                    {t("Reset")}
                  </button>
                </div>
              </div>
            </div>
          </div>
        </Show>

        {/* Files tab */}
        <Show when={activeTab() === "files"}>
          <Show when={container()?.state === "Running"} fallback={
            <div style={{ padding: "24px", "text-align": "center", color: "#8b949e" }}>
              {t("File browser is only available for running containers.")}
            </div>
          }>
            <div style={{ display: "flex", "flex-direction": "column", height: "100%" }}>
              {/* Breadcrumb */}
              <div style={{ padding: "8px 16px", background: "#161b22", "border-bottom": "1px solid #21262d", "font-size": "12px", display: "flex", "align-items": "center", gap: "2px", "flex-wrap": "wrap" }}>
                <button
                  style={{ background: "none", border: "none", color: fileBrowserPath() === "/" || fileBrowserPath() === "" ? "#e6edf3" : "#58a6ff", cursor: "pointer", padding: "2px 6px", "font-size": "12px", "border-radius": "4px" }}
                  onClick={() => fetchContainerFiles("/")}
                  title={t("Root")}
                >
                  <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style={{ "vertical-align": "middle" }}><path d="M4 20h16a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.93a2 2 0 0 1-1.66-.9l-.82-1.2A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13c0 1.1.9 2 2 2Z"/></svg>
                </button>
                <For each={fileBrowserPath().split("/").filter(Boolean)}>
                  {(segment, i) => {
                    const segments = () => fileBrowserPath().split("/").filter(Boolean);
                    const isLast = () => i() === segments().length - 1;
                    return (
                      <>
                        <span style={{ color: "#484f58", "font-size": "10px" }}>{"\u203A"}</span>
                        <button
                          style={{
                            background: "none", border: "none",
                            color: isLast() ? "#e6edf3" : "#58a6ff",
                            cursor: "pointer", padding: "2px 6px", "font-size": "12px", "border-radius": "4px",
                            "font-weight": isLast() ? "600" : "400",
                          }}
                          onClick={() => navigateToSegment(i())}
                        >{segment}</button>
                      </>
                    );
                  }}
                </For>
              </div>

              <div style={{ flex: "1", overflow: "auto" }}>
                <Show when={fileContent() !== null} fallback={
                  <Show when={!filesLoading()} fallback={
                    <div style={{ padding: "20px", "text-align": "center", color: "#8b949e" }}><Spinner size={14} /> {t("Loading files...")}</div>
                  }>
                    <Show when={files().length > 0} fallback={
                      <Show when={fileError()} fallback={
                        <div style={{ padding: "20px", "text-align": "center", color: "#8b949e" }}>{t("Empty directory")}</div>
                      }>
                        <div style={{ padding: "16px 20px", color: "#f85149", background: "rgba(248, 81, 73, 0.1)", "border-radius": "6px", margin: "12px 16px", "font-size": "13px" }}>
                          <strong>{t("Error:")}</strong> {fileError()}
                        </div>
                      </Show>
                    }>
                      {/* Back button */}
                      <Show when={fileBrowserPath() !== "/"}>
                        <div
                          class="file-browser-row"
                          style={{ color: "#8b949e" }}
                          onClick={navigateUp}
                        >
                          <span style={{ color: "#8b949e", width: "16px", "text-align": "center", "flex-shrink": "0", "font-size": "10px" }}>{"\u25C0"}</span>
                          <span>{t(".. (parent)")}</span>
                        </div>
                      </Show>
                      <For each={files()}>
                        {(f) => (
                          <div
                            class="file-browser-row"
                            onClick={() => f.is_dir ? navigateToDir(f.name) : readContainerFile(f.name)}
                          >
                            <span style={{ color: f.is_dir ? "#58a6ff" : "#8b949e", width: "16px", "text-align": "center", "flex-shrink": "0" }}>
                              {f.is_dir ? "\u{1F4C1}" : "\u{1F4C4}"}
                            </span>
                            <span style={{ flex: "1", color: f.is_dir ? "#58a6ff" : "#e6edf3", "min-width": "0", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}>
                              {f.name}
                              <Show when={f.link_target}>
                                <span style={{ color: "#484f58", "margin-left": "6px" }}>{"\u2192"} {f.link_target}</span>
                              </Show>
                            </span>
                            <span class="mono" style={{ color: "#484f58", "font-size": "11px", "flex-shrink": "0" }}>{f.permissions}</span>
                            <span style={{ color: "#484f58", "font-size": "11px", "flex-shrink": "0", "min-width": "60px", "text-align": "right" }}>{f.size}</span>
                          </div>
                        )}
                      </For>
                    </Show>
                  </Show>
                }>
                  {/* File content viewer */}
                  <div style={{ display: "flex", "flex-direction": "column", height: "100%" }}>
                    <div style={{ padding: "8px 16px", background: "#161b22", "border-bottom": "1px solid #21262d", display: "flex", "align-items": "center", "justify-content": "space-between" }}>
                      <span style={{ "font-size": "12px", color: "#e6edf3" }}>{fileContentPath()}</span>
                      <button class="btn btn-sm" onClick={() => setFileContent(null)} style={{ "font-size": "11px", padding: "2px 8px" }}>{t("Back")}</button>
                    </div>
                    <pre style={{
                      padding: "12px 16px",
                      margin: 0,
                      "font-family": "'JetBrains Mono NF', monospace",
                      "font-size": "12px",
                      "line-height": "1.5",
                      color: "#c9d1d9",
                      "white-space": "pre-wrap",
                      "word-break": "break-all",
                      overflow: "auto",
                      flex: "1",
                    }}>{fileContent()}</pre>
                  </div>
                </Show>
              </div>
            </div>
          </Show>
        </Show>

        {/* Export tab */}
        <Show when={activeTab() === "export"}>
          <div class="detail-export">
            <div class="detail-info-section">
              <h3 class="detail-section-title">{t("Docker run command")}</h3>
              <Show when={dockerRunCmd()} fallback={
                <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("Loading...")}</div>
              }>
                {(cmd) => (
                  <div class="detail-export-block">
                    <pre class="detail-export-code">{cmd()}</pre>
                    <button
                      class="btn btn-sm detail-export-copy"
                      onClick={() => copyToClipboard(cmd())}
                    >
                      {t("Copy")}
                    </button>
                  </div>
                )}
              </Show>

              <h3 class="detail-section-title" style={{ "margin-top": "24px" }}>{t("Compose YAML")}</h3>
              <Show when={composeYaml()} fallback={
                <div style={{ color: "#8b949e", padding: "8px 0" }}>{t("Loading...")}</div>
              }>
                {(yaml) => (
                  <div class="detail-export-block">
                    <pre class="detail-export-code">{yaml()}</pre>
                    <button
                      class="btn btn-sm detail-export-copy"
                      onClick={() => copyToClipboard(yaml())}
                    >
                      {t("Copy")}
                    </button>
                  </div>
                )}
              </Show>
              <h3 class="detail-section-title" style={{ "margin-top": "24px" }}>{t("Export filesystem to tar")}</h3>
              <p style={{ color: "#8b949e", "font-size": "13px", "margin-bottom": "12px" }}>
                {t("Saves the container's files, as they are now, to a tar archive.")}{" "}
                <HelpLink path="/docs/containers/#export-a-container" />
              </p>
              <div style={{ display: "flex", gap: "8px", "align-items": "center" }}>
                <input
                  class="form-input"
                  type="text"
                  placeholder="/path/to/container-export.tar"
                  value={exportTarPath()}
                  onInput={(e) => setExportTarPath(e.currentTarget.value)}
                  onKeyDown={(e) => { if (e.key === "Enter") doExportTar(); }}
                  style={{ flex: 1 }}
                  disabled={exportingTar()}
                />
                <button
                  class="btn btn-primary"
                  onClick={doExportTar}
                  disabled={exportingTar() || !exportTarPath().trim()}
                >
                  {exportingTar() ? (<><Spinner size={12} />{" "}{t("Exporting...")}</>) : t("Export")}
                </button>
              </div>
            </div>
          </div>
        </Show>
      </div>

      {/* Commit Container Dialog */}
      <Show when={showCommitDialog()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay")) setShowCommitDialog(false); (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ width: "560px", "max-width": "92vw" }}>
            <div class="modal-header">
              <div class="modal-head-main">
                <span class="modal-icon"><svg viewBox="0 0 24 24"><path d="M12 3v12M7 10l5 5 5-5M4 21h16" /></svg></span>
                <div>
                  <h2 class="modal-title">{t("Save as image")}</h2>
                  <div class="modal-subtitle">{t("A new image with this container's files as they are now.")}</div>
                </div>
              </div>
              <button class="modal-close" onClick={() => setShowCommitDialog(false)}>{"\u00d7"}</button>
            </div>
            <form onSubmit={(e) => { e.preventDefault(); if (commitRepo().trim() && !committing()) void doCommit(); }}>
              <div class="modal-body">
                <div class="form-row">
                  <div class="form-group" style={{ flex: 2 }}>
                    <label class="form-label">{t("Repository")}</label>
                    <input
                      class="form-input mono"
                      type="text"
                      placeholder={EXAMPLE_NAME}
                      value={commitRepo()}
                      onInput={(e) => setCommitRepo(e.currentTarget.value)}
                      autofocus
                    />
                  </div>
                  <div class="form-group" style={{ flex: 1 }}>
                    <label class="form-label">{t("Tag")}</label>
                    <input
                      class="form-input mono"
                      type="text"
                      placeholder={DEFAULT_TAG}
                      value={commitTag()}
                      onInput={(e) => setCommitTag(e.currentTarget.value)}
                    />
                  </div>
                </div>
                <span class="form-hint">
                  <T text="It appears on the Images page as {image}." image={<span class="mono">{commitRepo().trim() || "myapp"}:{commitTag().trim() || "latest"}</span>} />
                </span>
              </div>
              <div class="modal-footer">
                <button type="button" class="btn" onClick={() => setShowCommitDialog(false)} disabled={committing()}>{t("Cancel")}</button>
                <button type="submit" class="btn btn-primary" disabled={committing() || !commitRepo().trim()}>
                  {committing() ? t("Saving...") : t("Save as image")}
                </button>
              </div>
            </form>
          </div>
        </div>
      </Show>

      {/* Expose via gateway Dialog */}
      <Show when={showExposeDialog()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdTarget = e.target; }}
          onClick={(e) => { if ((e.currentTarget as any).__mdTarget === e.target && (e.target as HTMLElement).classList.contains("modal-overlay")) setShowExposeDialog(false); }}>
          <div class="modal-dialog">
            <div class="modal-header">
              <h2 class="modal-title">{existingRoute() ? t("Gateway route") : t("Expose via gateway")}</h2>
              <button class="modal-close" onClick={() => setShowExposeDialog(false)}>{"\u00d7"}</button>
            </div>
            <Show when={existingRoute()} fallback={
              <form onSubmit={handleExpose}>
                <div class="modal-body">
                  <div class="form-group">
                    <label class="form-label">{t("Hostname")} <span style={{ color: "#f85149" }}>*</span></label>
                    <div style={{ display: "flex", "align-items": "center", gap: "4px" }}>
                      <input
                        class="form-input"
                        type="text"
                        placeholder={EXAMPLE_NAME}
                        value={exposeHostname()}
                        onInput={(e) => setExposeHostname(e.currentTarget.value)}
                        autofocus
                        style={{ flex: "1" }}
                      />
                      <span style={{ color: "#8b949e", "font-size": "13px" }}>.{exposeDomain()}</span>
                    </div>
                  </div>
                  <div class="form-group">
                    <label class="form-label">{t("Port")} <span style={{ color: "#f85149" }}>*</span></label>
                    <input
                      class="form-input"
                      type="number"
                      value={exposePort()}
                      onInput={(e) => setExposePort(e.currentTarget.value)}
                      min="1"
                      max="65535"
                    />
                  </div>
                  <Show when={exposeHostname().trim()}>
                    <div style={{ "font-size": "12px", color: "#8b949e", "margin-top": "8px" }}>
                      <T text="URL: {url}" url={<span class="mono" style={{ color: "#58a6ff" }}>https://{exposeHostname().includes(".") ? exposeHostname() : `${exposeHostname()}.${exposeDomain()}`}</span>} />
                    </div>
                  </Show>
                </div>
                <div class="modal-footer">
                  <button type="button" class="btn" onClick={() => setShowExposeDialog(false)} disabled={exposing()}>{t("Cancel")}</button>
                  <button type="submit" class="btn btn-primary" disabled={exposing() || !exposeHostname().trim()}>
                    {exposing() ? t("Exposing...") : t("Expose")}
                  </button>
                </div>
              </form>
            }>
              {(route) => (
                <div class="modal-body">
                  <p style={{ color: "#c9d1d9", "font-size": "13px", "margin-bottom": "12px" }}>
                    {t("This container is exposed via the gateway.")}
                  </p>
                  <div class="card" style={{ "margin-bottom": "16px" }}>
                    <div class="card-grid">
                      <span class="card-label">{t("Hostname")}</span>
                      <span class="card-value mono">{route().hostname}</span>
                      <span class="card-label">{t("URL")}</span>
                      <a href={route().url} class="card-value mono" style={{ color: "#58a6ff", "text-decoration": "none" }} title={t("Open {url}", { url: route().url })}
                        onClick={(e) => { e.preventDefault(); void shellOpen(route().url); }}>{route().url}</a>
                    </div>
                  </div>
                  <div style={{ display: "flex", gap: "8px", "justify-content": "flex-end" }}>
                    <button class="btn" onClick={() => setShowExposeDialog(false)}>{t("Close")}</button>
                    <button class="btn" style={{ color: "#f85149", "border-color": "#f85149" }} onClick={handleUnexpose}>
                      {t("Remove route")}
                    </button>
                    <button class="btn btn-primary" onClick={() => void shellOpen(route().url)}>{t("Open")}</button>
                  </div>
                </div>
              )}
            </Show>
          </div>
        </div>
      </Show>
    </div>
  );
}
