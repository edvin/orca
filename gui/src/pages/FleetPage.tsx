import { createSignal, createMemo, createEffect, onCleanup, For, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { useRefresh } from "../lib/useRefresh";
import { formatBytes } from "../lib/format";
import { confirmDanger } from "../components/ConfirmDialog";
import { showToast } from "../components/Toast";
import type { RemoteHost, HostStatus } from "../lib/types";
import { usePoller } from "../lib/poller";
import { intlLocale, msg, t, tn } from "../lib/i18n";
import { isUnencryptedRemote, UNENCRYPTED_HOST_WARNING } from "../lib/hostUrl";

// Module-level signal — persists across navigation
const [lastSeen, setLastSeen] = createSignal<Record<string, number>>({});

// Re-entrancy guard for probeAll. A 30s interval + onMount + useRefresh
// can all fire probeAll concurrently; without this the batch loops
// interleave and fight over setHosts. When a probe is already in flight,
// callers await the existing promise instead of starting a new run.
let probingPromise: Promise<void> | null = null;

// Tag color palette (cycling through category-style colors)
const TAG_COLORS = [
  { bg: "rgba(88, 166, 255, 0.1)", color: "#58a6ff", border: "rgba(88, 166, 255, 0.15)" },
  { bg: "rgba(63, 185, 80, 0.1)", color: "#3fb950", border: "rgba(63, 185, 80, 0.15)" },
  { bg: "rgba(210, 169, 34, 0.1)", color: "#d29922", border: "rgba(210, 169, 34, 0.15)" },
  { bg: "rgba(163, 113, 247, 0.1)", color: "#a371f7", border: "rgba(163, 113, 247, 0.15)" },
  { bg: "rgba(248, 81, 73, 0.1)", color: "#f85149", border: "rgba(248, 81, 73, 0.15)" },
  { bg: "rgba(121, 192, 255, 0.1)", color: "#79c0ff", border: "rgba(121, 192, 255, 0.15)" },
  { bg: "rgba(139, 148, 158, 0.1)", color: "#8b949e", border: "rgba(139, 148, 158, 0.15)" },
];

function tagColor(tag: string) {
  let hash = 0;
  for (let i = 0; i < tag.length; i++) {
    hash = ((hash << 5) - hash + tag.charCodeAt(i)) | 0;
  }
  return TAG_COLORS[Math.abs(hash) % TAG_COLORS.length];
}

function relativeTime(ts: number): string {
  const diff = Date.now() - ts;
  const seconds = Math.floor(diff / 1000);
  if (seconds < 60) return t("just now");
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return tn(minutes, "{count} minute ago", "{count} minutes ago");
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return tn(hours, "{count} hour ago", "{count} hours ago");
  const days = Math.floor(hours / 24);
  return tn(days, "{count} day ago", "{count} days ago");
}

interface FleetPageProps {
  onNavigate: (page: string) => void;
}

const BATCH_SIZE = 3;

export default function FleetPage(props: FleetPageProps) {
  const [hosts, setHosts] = createSignal<HostStatus[]>([]);
  const [_loading, setLoading] = createSignal(true);
  const [lastUpdated, setLastUpdated] = createSignal<Date | null>(null);
  const [activeTag, setActiveTag] = createSignal<string | null>(null);
  const [selectMode, setSelectMode] = createSignal(false);
  const [selectedHosts, setSelectedHosts] = createSignal<Set<string | null>>(new Set());
  const [probeProgress, setProbeProgress] = createSignal<{ current: number; total: number } | null>(null);
  const [compareOpen, setCompareOpen] = createSignal(false);
  const [compareData, setCompareData] = createSignal<any>(null);
  const [compareLoading, setCompareLoading] = createSignal(false);

  // All unique tags across all hosts
  const allTags = createMemo(() => {
    const tags = new Set<string>();
    for (const host of hosts()) {
      for (const tag of (host.tags || [])) {
        tags.add(tag);
      }
    }
    return [...tags].sort();
  });

  // Filtered hosts based on active tag
  const filteredHosts = createMemo(() => {
    const tag = activeTag();
    if (!tag) return hosts();
    return hosts().filter(h => (h.tags || []).includes(tag));
  });

  const buildHostList = async (): Promise<HostStatus[]> => {
    const remotes = (await invoke("list_remote_hosts")) as RemoteHost[];
    const localHost: HostStatus = {
      id: null,
      name: msg("Local"),
      url: "127.0.0.1:9477",
      online: false,
      checking: true,
    };
    const remoteHosts: HostStatus[] = remotes.map((h) => ({
      id: h.id,
      name: h.name,
      url: h.url.replace(/^https?:\/\//, "").replace(/\/api\/v1\/?$/, ""),
      unencrypted: isUnencryptedRemote(h.url),
      tags: h.tags || [],
      online: false,
      checking: true,
    }));
    return [localHost, ...remoteHosts];
  };

  const probeHost = async (host: HostStatus): Promise<HostStatus> => {
    try {
      const data = (await invoke("probe_host", {
        hostId: host.id,
      })) as any;
      return {
        ...host,
        checking: false,
        online: data.online === true,
        version: data.version || undefined,
        docker_connected: data.docker_connected ?? undefined,
        cpu_count: data.cpu_count ?? undefined,
        memory_total: data.memory_total ?? undefined,
        memory_available: data.memory_available ?? undefined,
        disk_usage_percent: data.disk_usage_percent ?? undefined,
        containers_running: data.containers_running ?? undefined,
        containers_total: data.containers_total ?? undefined,
        images_total: data.images_total ?? undefined,
        os: data.os ?? undefined,
        arch: data.arch ?? undefined,
      } as HostStatus;
    } catch (e) {
      return {
        ...host,
        checking: false,
        online: false,
        error: String(e),
      } as HostStatus;
    }
  };

  const probeAll = async (): Promise<void> => {
    // Await any in-flight probe instead of kicking off a second one in
    // parallel — otherwise two runs fight over setHosts and lastSeen.
    if (probingPromise) return probingPromise;
    probingPromise = (async () => {
      try {
        const hostList = await buildHostList();
        // Show the checking state immediately
        setHosts(hostList);
        setLoading(false);
        setProbeProgress({ current: 0, total: hostList.length });

        // Staggered batch probing for better UX with large fleets
        const updated = [...hostList];
        for (let i = 0; i < hostList.length; i += BATCH_SIZE) {
          const batch = hostList.slice(i, i + BATCH_SIZE);
          setProbeProgress({ current: i, total: hostList.length });

          const results = await Promise.allSettled(
            batch.map(host => probeHost(host))
          );

          // Update each host incrementally
          for (let j = 0; j < batch.length; j++) {
            const idx = i + j;
            const result = results[j];
            updated[idx] = result.status === "fulfilled"
              ? result.value
              : { ...hostList[idx], checking: false, online: false, error: t("Probe failed") };
          }
          setHosts([...updated]);
        }

        // Track last-seen timestamps for online hosts — functional update
        // so a concurrent writer can't clobber our entries.
        const now = Date.now();
        setLastSeen((prev) => {
          const next = { ...prev };
          for (const host of updated) {
            const key = host.id || "__local__";
            if (host.online) next[key] = now;
          }
          return next;
        });
        setHosts(updated);
        setLastUpdated(new Date());
        setProbeProgress(null);
      } finally {
        probingPromise = null;
      }
    })();
    return probingPromise;
  };

  const probeSelected = async () => {
    const selected = selectedHosts();
    if (selected.size === 0) return;
    const current = hosts();
    const toProbe = current.filter(h => selected.has(h.id));

    // Mark selected as checking
    setHosts(current.map(h => selected.has(h.id) ? { ...h, checking: true } : h));

    for (let i = 0; i < toProbe.length; i += BATCH_SIZE) {
      const batch = toProbe.slice(i, i + BATCH_SIZE);
      const results = await Promise.allSettled(
        batch.map(host => probeHost(host))
      );
      setHosts(prev => {
        const updated = [...prev];
        for (let j = 0; j < batch.length; j++) {
          const result = results[j];
          const probed = result.status === "fulfilled" ? result.value : { ...batch[j], checking: false, online: false, error: t("Probe failed") };
          const idx = updated.findIndex(h => h.id === batch[j].id);
          if (idx >= 0) updated[idx] = probed;
        }
        return updated;
      });
    }

    // Update last-seen — functional update to avoid clobbering a
    // concurrent probeAll's writes.
    const now = Date.now();
    const currentHosts = hosts();
    setLastSeen((prev) => {
      const next = { ...prev };
      for (const host of currentHosts) {
        const key = host.id || "__local__";
        if (host.online) next[key] = now;
      }
      return next;
    });
    setLastUpdated(new Date());
  };

  const removeSelected = async () => {
    const selected = selectedHosts();
    const toRemove = hosts().filter(h => selected.has(h.id) && h.id !== null);
    if (toRemove.length === 0) {
      showToast(t("Cannot remove local host"), "error");
      return;
    }
    const ok = await confirmDanger(
      t("Remove selected hosts"),
      tn(
        toRemove.length,
        "Remove {count} host from fleet? This only removes the configuration — it does not stop remote daemons.",
        "Remove {count} hosts from fleet? This only removes the configuration — it does not stop remote daemons.",
      ),
    );
    if (!ok) return;

    const errors: string[] = [];
    for (const host of toRemove) {
      try {
        await invoke("remove_remote_host", { id: host.id });
      } catch (e) {
        errors.push(t("Failed to remove {name}: {error}", { name: host.name, error: String(e) }));
      }
    }
    setSelectedHosts(new Set<string | null>());
    setSelectMode(false);
    const removed = toRemove.length - errors.length;
    if (errors.length) {
      showToast(tn(removed, "{count} removed, {failed} failed: {error}", "{count} removed, {failed} failed: {error}", { failed: errors.length, error: errors[0] }), "error");
    } else {
      showToast(tn(removed, "Removed {count} host", "Removed {count} hosts"), "success");
    }
    await probeAll();
  };

  const toggleSelect = (hostId: string | null) => {
    const current = new Set<string | null>(selectedHosts());
    if (current.has(hostId)) {
      current.delete(hostId);
    } else {
      current.add(hostId);
    }
    setSelectedHosts(current);
  };

  const selectAll = () => {
    setSelectedHosts(new Set<string | null>(filteredHosts().map(h => h.id)));
  };

  const deselectAll = () => {
    setSelectedHosts(new Set<string | null>());
  };

  const openCompare = async () => {
    const selected = selectedHosts();
    if (selected.size !== 2) return;
    setCompareLoading(true);
    setCompareOpen(true);
    try {
      const hostIds = [...selected];
      const result = await invoke("compare_hosts", { hostIds }) as any;
      setCompareData(result);
    } catch (e) {
      showToast(t("Compare failed: {error}", { error: String(e) }), "error");
      setCompareOpen(false);
    } finally {
      setCompareLoading(false);
    }
  };

  // Escape to close compare modal
  createEffect(() => {
    if (!compareOpen()) return;
    const handler = (e: KeyboardEvent) => {
      if (e.key === "Escape") setCompareOpen(false);
    };
    window.addEventListener("keydown", handler);
    onCleanup(() => window.removeEventListener("keydown", handler));
  });

  useRefresh(probeAll);

  usePoller(probeAll, 30000);

  const handleCardClick = async (host: HostStatus, e: MouseEvent) => {
    if (selectMode()) {
      e.preventDefault();
      e.stopPropagation();
      toggleSelect(host.id);
      return;
    }
    try {
      await invoke("switch_host", { id: host.id });
      props.onNavigate("dashboard");
    } catch (e) {
      console.error("Failed to switch host:", e);
    }
  };

  const totalRunning = () =>
    hosts().reduce((sum, h) => sum + (h.containers_running || 0), 0);
  const onlineCount = () => hosts().filter((h) => h.online).length;

  const versionMismatch = () => {
    const onlineHosts = hosts().filter((h) => h.online && h.version);
    if (onlineHosts.length < 2) return false;
    const versions = new Set(onlineHosts.map((h) => h.version));
    return versions.size > 1;
  };

  return (
    <div class="fleet-page" style={{ padding: "28px 32px", "overflow-y": "auto", height: "100%" }}>
      {/* Header */}
      <div style={{ display: "flex", "align-items": "center", "justify-content": "space-between", "margin-bottom": "16px" }}>
        <div>
          <h1 style={{ margin: "0 0 4px 0", "font-size": "22px", "font-weight": "600", color: "#e6edf3" }}>
            {t("Fleet")}
          </h1>
          <span style={{ color: "#8b949e", "font-size": "13px" }}>
            {tn(hosts().length, "{online} of {count} host online", "{online} of {count} hosts online", { online: onlineCount() })}
            <Show when={totalRunning() > 0}>
              {" "}&middot; {tn(totalRunning(), "{count} container running across fleet", "{count} containers running across fleet")}
            </Show>
          </span>
        </div>
        <div style={{ display: "flex", "align-items": "center", gap: "8px" }}>
          <Show when={probeProgress()}>
            <span style={{ color: "#8b949e", "font-size": "12px" }}>
              {tn(probeProgress()!.total, "Checking {current}/{count} host...", "Checking {current}/{count} hosts...", {
                current: Math.min(probeProgress()!.current + BATCH_SIZE, probeProgress()!.total),
              })}
            </span>
          </Show>
          <Show when={!probeProgress() && lastUpdated()}>
            <span style={{ color: "#484f58", "font-size": "12px" }}>
              {t("Updated {time}", { time: lastUpdated()!.toLocaleTimeString(intlLocale()) })}
            </span>
          </Show>
          <button
            onClick={() => {
              if (selectMode()) {
                setSelectMode(false);
                setSelectedHosts(new Set<string | null>());
              } else {
                setSelectMode(true);
              }
            }}
            style={{
              padding: "6px 14px", "font-size": "13px", "border-radius": "6px",
              background: selectMode() ? "#1f6feb" : "#21262d",
              border: `1px solid ${selectMode() ? "#1f6feb" : "#30363d"}`,
              color: "#e6edf3", cursor: "pointer",
            }}
          >
            {selectMode() ? t("Cancel select") : t("Select")}
          </button>
          <button
            onClick={probeAll}
            disabled={!!probeProgress()}
            style={{
              padding: "6px 14px", "font-size": "13px", "border-radius": "6px",
              background: "#21262d", border: "1px solid #30363d",
              color: "#e6edf3", cursor: probeProgress() ? "not-allowed" : "pointer",
              opacity: probeProgress() ? "0.5" : "1",
            }}
          >
            {t("Test all")}
          </button>
        </div>
      </div>

      {/* Bulk action bar */}
      <Show when={selectMode()}>
        <div style={{
          display: "flex", "align-items": "center", gap: "8px",
          padding: "8px 12px", background: "#161b22", border: "1px solid #30363d",
          "border-radius": "8px", "margin-bottom": "12px",
        }}>
          <span style={{ color: "#8b949e", "font-size": "13px", "margin-right": "4px" }}>
            {tn(selectedHosts().size, "{count} selected", "{count} selected")}
          </span>
          <button
            onClick={selectAll}
            style={{
              padding: "4px 10px", "font-size": "12px", "border-radius": "6px",
              background: "#21262d", border: "1px solid #30363d",
              color: "#e6edf3", cursor: "pointer",
            }}
          >
            {t("Select all")}
          </button>
          <button
            onClick={deselectAll}
            style={{
              padding: "4px 10px", "font-size": "12px", "border-radius": "6px",
              background: "#21262d", border: "1px solid #30363d",
              color: "#e6edf3", cursor: "pointer",
            }}
          >
            {t("Deselect all")}
          </button>
          <div style={{ flex: "1" }} />
          <button
            onClick={probeSelected}
            disabled={selectedHosts().size === 0}
            style={{
              padding: "4px 10px", "font-size": "12px", "border-radius": "6px",
              background: "#21262d", border: "1px solid #30363d",
              color: "#58a6ff", cursor: selectedHosts().size === 0 ? "not-allowed" : "pointer",
              opacity: selectedHosts().size === 0 ? "0.5" : "1",
            }}
          >
            {t("Test selected")}
          </button>
          <button
            onClick={openCompare}
            disabled={selectedHosts().size !== 2}
            style={{
              padding: "4px 10px", "font-size": "12px", "border-radius": "6px",
              background: selectedHosts().size === 2 ? "rgba(88, 166, 255, 0.1)" : "#21262d",
              border: `1px solid ${selectedHosts().size === 2 ? "rgba(88, 166, 255, 0.2)" : "#30363d"}`,
              color: "#58a6ff", cursor: selectedHosts().size !== 2 ? "not-allowed" : "pointer",
              opacity: selectedHosts().size !== 2 ? "0.5" : "1",
            }}
          >
            {t("Compare")}
          </button>
          <button
            onClick={removeSelected}
            disabled={selectedHosts().size === 0}
            style={{
              padding: "4px 10px", "font-size": "12px", "border-radius": "6px",
              background: "rgba(248, 81, 73, 0.1)", border: "1px solid rgba(248, 81, 73, 0.2)",
              color: "#f85149", cursor: selectedHosts().size === 0 ? "not-allowed" : "pointer",
              opacity: selectedHosts().size === 0 ? "0.5" : "1",
            }}
          >
            {t("Remove selected")}
          </button>
        </div>
      </Show>

      {/* Tag filter pills */}
      <Show when={allTags().length > 0}>
        <div style={{ display: "flex", "flex-wrap": "wrap", gap: "6px", "margin-bottom": "16px" }}>
          <button
            onClick={() => setActiveTag(null)}
            style={{
              padding: "3px 12px", "border-radius": "14px", "font-size": "12px",
              "font-weight": "500", cursor: "pointer", border: "1px solid",
              background: activeTag() === null ? "rgba(139, 148, 158, 0.2)" : "transparent",
              color: activeTag() === null ? "#e6edf3" : "#8b949e",
              "border-color": activeTag() === null ? "#8b949e" : "#30363d",
            }}
          >
            {t("All")}
          </button>
          <For each={allTags()}>
            {(tag) => {
              const c = tagColor(tag);
              const isActive = () => activeTag() === tag;
              return (
                <button
                  onClick={() => setActiveTag(isActive() ? null : tag)}
                  style={{
                    padding: "3px 12px", "border-radius": "14px", "font-size": "12px",
                    "font-weight": "500", cursor: "pointer",
                    background: isActive() ? c.bg : "transparent",
                    color: isActive() ? c.color : "#8b949e",
                    border: `1px solid ${isActive() ? c.border : "#30363d"}`,
                  }}
                >
                  {tag}
                </button>
              );
            }}
          </For>
        </div>
      </Show>

      {/* Version mismatch warning */}
      <Show when={versionMismatch()}>
        <div style={{ padding: "10px 16px", background: "rgba(210, 169, 34, 0.1)", border: "1px solid rgba(210, 169, 34, 0.2)", "border-radius": "8px", "font-size": "12px", color: "#d29922", "margin-bottom": "12px" }}>
          <div style={{ "font-weight": 600, "margin-bottom": "4px" }}>{t("Version mismatch detected")}</div>
          <div style={{ color: "#8b949e" }}>
            {t("Some hosts are running different daemon versions. To upgrade, SSH into each host and run:")}
          </div>
          <code style={{ display: "block", "margin-top": "6px", padding: "6px 10px", background: "#0d1117", "border-radius": "4px", color: "#e6edf3", "font-size": "12px" }}>
            sudo apt update && sudo apt upgrade orca-daemon
          </code>
        </div>
      </Show>

      {/* Grid */}
      <div
        style={{
          display: "grid",
          "grid-template-columns": "repeat(auto-fill, minmax(320px, 1fr))",
          gap: "16px",
        }}
      >
        <For each={filteredHosts()}>
          {(host) => (
            <div
              class="fleet-card"
              onClick={(e) => handleCardClick(host, e)}
              style={{
                background: "#161b22",
                border: `1px solid ${selectedHosts().has(host.id) ? "#1f6feb" : host.online ? "#1a7f37" : host.checking ? "#30363d" : "#da3633"}`,
                "border-radius": "10px",
                padding: "20px",
                cursor: "pointer",
                transition: "all 0.2s ease",
                opacity: host.online || host.checking ? "1" : "0.65",
                position: "relative",
                overflow: "hidden",
              }}
              onMouseEnter={(e) => {
                (e.currentTarget as HTMLElement).style.transform = "translateY(-2px)";
                (e.currentTarget as HTMLElement).style.boxShadow = host.online
                  ? "0 4px 20px rgba(26, 127, 55, 0.15)"
                  : "0 4px 20px rgba(0,0,0,0.3)";
              }}
              onMouseLeave={(e) => {
                (e.currentTarget as HTMLElement).style.transform = "none";
                (e.currentTarget as HTMLElement).style.boxShadow = "none";
              }}
            >
              {/* Select checkbox in select mode */}
              <Show when={selectMode()}>
                <div
                  style={{
                    position: "absolute", top: "10px", right: "10px",
                    width: "20px", height: "20px", "border-radius": "4px",
                    border: `2px solid ${selectedHosts().has(host.id) ? "#1f6feb" : "#484f58"}`,
                    background: selectedHosts().has(host.id) ? "#1f6feb" : "transparent",
                    display: "flex", "align-items": "center", "justify-content": "center",
                    "z-index": "1",
                  }}
                >
                  <Show when={selectedHosts().has(host.id)}>
                    <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="#fff" stroke-width="3" stroke-linecap="round" stroke-linejoin="round">
                      <polyline points="20 6 9 17 4 12" />
                    </svg>
                  </Show>
                </div>
              </Show>

              {/* Header row: status dot + name */}
              <div style={{ display: "flex", "align-items": "center", gap: "10px", "margin-bottom": "4px" }}>
                <Show when={host.checking}>
                  <span
                    style={{
                      width: "10px",
                      height: "10px",
                      "border-radius": "50%",
                      background: "#484f58",
                      display: "inline-block",
                      "flex-shrink": "0",
                      animation: "pulse 1.5s infinite",
                    }}
                  />
                </Show>
                <Show when={!host.checking}>
                  <span
                    style={{
                      width: "10px",
                      height: "10px",
                      "border-radius": "50%",
                      background: host.online ? "#3fb950" : "#f85149",
                      "box-shadow": host.online ? "0 0 8px rgba(63, 185, 80, 0.4)" : "0 0 8px rgba(248, 81, 73, 0.4)",
                      display: "inline-block",
                      "flex-shrink": "0",
                    }}
                  />
                </Show>
                <span style={{ "font-size": "16px", "font-weight": "600", color: "#e6edf3" }}>
                  {host.id === null ? t(host.name) : host.name}
                </span>
                <Show when={host.id === null}>
                  <span
                    style={{
                      "font-size": "10px",
                      "font-weight": "600",
                      padding: "1px 6px",
                      "border-radius": "4px",
                      background: "#1f6feb22",
                      color: "#58a6ff",
                      "text-transform": "uppercase",
                      "letter-spacing": "0.5px",
                    }}
                  >
                    {t("Local")}
                  </span>
                </Show>
              </div>

              {/* URL */}
              <div style={{ color: "#484f58", "font-size": "12px", "margin-bottom": "6px", "font-family": "monospace" }}>
                {host.url}
                <Show when={host.unencrypted}>
                  <span title={t(UNENCRYPTED_HOST_WARNING)} aria-label={t(UNENCRYPTED_HOST_WARNING)} style={{ "margin-left": "6px", color: "#d29922", "font-family": "inherit" }}>{t("Not encrypted")}</span>
                </Show>
              </div>

              {/* Tags */}
              <Show when={(host.tags || []).length > 0}>
                <div style={{ display: "flex", "flex-wrap": "wrap", gap: "4px", "margin-bottom": "10px" }}>
                  <For each={host.tags || []}>
                    {(tag) => {
                      const c = tagColor(tag);
                      return (
                        <span style={{
                          padding: "1px 7px",
                          "border-radius": "10px",
                          "font-size": "10px",
                          "font-weight": "500",
                          background: c.bg,
                          color: c.color,
                          border: `1px solid ${c.border}`,
                        }}>
                          {tag}
                        </span>
                      );
                    }}
                  </For>
                </div>
              </Show>

              {/* Checking state */}
              <Show when={host.checking}>
                <div style={{ color: "#8b949e", "font-size": "13px", "font-style": "italic" }}>
                  {t("Checking...")}
                </div>
              </Show>

              {/* Offline error */}
              <Show when={!host.checking && !host.online}>
                <div style={{ color: "#f85149", "font-size": "13px" }}>
                  {t("Offline")}
                  <Show when={host.error}>
                    <span style={{ color: "#8b949e", "font-size": "12px", display: "block", "margin-top": "4px", "word-break": "break-all" }}>
                      {host.error}
                    </span>
                  </Show>
                  {(() => {
                    const key = host.id || "__local__";
                    const ts = lastSeen()[key];
                    return <Show when={ts}><span style={{ color: "#8b949e", "font-size": "12px", display: "block", "margin-top": "4px" }}>
                        {t("Last seen {when}", { when: relativeTime(ts) })}
                      </span></Show>;
                  })()}
                </div>
              </Show>

              {/* Online details */}
              <Show when={!host.checking && host.online}>
                {/* Version */}
                <Show when={host.version}>
                  <div style={{ color: "#8b949e", "font-size": "13px", "margin-bottom": "4px" }}>
                    {t("Orca {version}", { version: host.version ?? "" })}
                    <Show when={host.docker_connected === false}>
                      <span style={{ color: "#d29922", "margin-left": "8px" }}>{t("(Docker disconnected)")}</span>
                    </Show>
                  </div>
                </Show>

                {/* OS / Architecture */}
                <Show when={host.os || host.arch}>
                  <div style={{ color: "#484f58", "font-size": "12px", "margin-bottom": "10px" }}>
                    {[host.os, host.arch].filter(Boolean).join(" \u00B7 ")}
                  </div>
                </Show>

                {/* Resources row */}
                <Show when={host.cpu_count != null || host.memory_total != null}>
                  <div style={{ display: "flex", gap: "16px", "margin-bottom": "8px", color: "#c9d1d9", "font-size": "13px" }}>
                    <Show when={host.cpu_count != null}>
                      {/* eslint-disable-next-line orca/no-untranslated-text -- a unit */}
                      <span>{host.cpu_count} CPU</span>
                    </Show>
                    <Show when={host.memory_total != null}>
                      {/* eslint-disable-next-line orca/no-untranslated-text -- a unit */}
                      <span>{formatBytes(host.memory_total!)} RAM</span>
                    </Show>
                  </div>
                </Show>

                {/* Disk usage */}
                <Show when={host.disk_usage_percent != null}>
                  <div style={{ "margin-bottom": "10px" }}>
                    <div style={{ display: "flex", "justify-content": "space-between", "font-size": "12px", color: "#8b949e", "margin-bottom": "4px" }}>
                      <span>{t("Disk")}</span>
                      <span>{host.disk_usage_percent!.toFixed(1)}%</span>
                    </div>
                    <div style={{ height: "4px", background: "#21262d", "border-radius": "2px", overflow: "hidden" }}>
                      <div
                        style={{
                          height: "100%",
                          width: `${Math.min(host.disk_usage_percent!, 100)}%`,
                          background: host.disk_usage_percent! > 90 ? "#f85149" : host.disk_usage_percent! > 75 ? "#d29922" : "#3fb950",
                          "border-radius": "2px",
                          transition: "width 0.3s ease",
                        }}
                      />
                    </div>
                  </div>
                </Show>

                {/* Containers + Images */}
                <div style={{ display: "flex", gap: "16px", "font-size": "13px" }}>
                  <Show when={host.containers_total != null}>
                    <span style={{ color: "#c9d1d9" }}>
                      <span style={{ color: "#3fb950", "font-weight": "600" }}>
                        {host.containers_running ?? 0}
                      </span>
                      <span style={{ color: "#8b949e" }}>
                        {" "}/ {tn(host.containers_total ?? 0, "{count} container", "{count} containers")}
                      </span>
                    </span>
                  </Show>
                  <Show when={host.images_total != null}>
                    <span style={{ color: "#8b949e" }}>
                      {tn(host.images_total ?? 0, "{count} image", "{count} images")}
                    </span>
                  </Show>
                </div>
              </Show>
            </div>
          )}
        </For>
      </div>

      {/* Compare Modal */}
      <Show when={compareOpen()}>
        <CompareModal
          data={compareData()}
          loading={compareLoading()}
          onClose={() => setCompareOpen(false)}
        />
      </Show>

      {/* eslint-disable-next-line orca/no-untranslated-text -- CSS */}
      <style>{`
        .fleet-card:active {
          transform: scale(0.98) !important;
        }
      `}</style>
    </div>
  );
}

// ---- Compare Modal Component ----

interface CompareModalProps {
  data: any;
  loading: boolean;
  onClose: () => void;
}

function CompareModal(props: CompareModalProps) {
  const hosts = () => props.data?.hosts || [];
  const left = () => hosts()[0];
  const right = () => hosts()[1];

  // Extract image names from containers for diff
  const containerImages = (host: any) => {
    if (!host?.containers) return new Set<string>();
    const arr = Array.isArray(host.containers) ? host.containers : [];
    return new Set(arr.map((c: any) => c.image || ""));
  };

  // Extract image repo tags for diff
  const imageRepoTags = (host: any) => {
    if (!host?.images) return new Set<string>();
    const arr = Array.isArray(host.images) ? host.images : [];
    const tags = new Set<string>();
    for (const img of arr) {
      for (const tag of (img.repo_tags || [])) {
        tags.add(tag);
      }
    }
    return tags;
  };

  const leftContainerImages = createMemo(() => containerImages(left()));
  const rightContainerImages = createMemo(() => containerImages(right()));
  const leftImageTags = createMemo(() => imageRepoTags(left()));
  const rightImageTags = createMemo(() => imageRepoTags(right()));

  const containerOnlyLeft = (c: any) => !rightContainerImages().has(c.image || "");
  const containerOnlyRight = (c: any) => !leftContainerImages().has(c.image || "");
  const imageOnlyLeft = (tag: string) => !rightImageTags().has(tag);
  const imageOnlyRight = (tag: string) => !leftImageTags().has(tag);

  const sysRes = (host: any) => host?.health?.system_resources || {};

  const stateColor = (state: string) => {
    if (state === "Running" || state === "running") return "#3fb950";
    if (state === "Exited" || state === "exited") return "#8b949e";
    return "#d29922";
  };

  return (
    <div
      data-own-escape
      onClick={(e) => { if (e.target === e.currentTarget) props.onClose(); }}
      style={{
        position: "fixed", inset: "0", "z-index": "9999",
        background: "rgba(0, 0, 0, 0.7)", "backdrop-filter": "blur(8px)",
        display: "flex", "align-items": "center", "justify-content": "center",
      }}
    >
      <div style={{
        width: "min(95vw, 1100px)", "max-height": "85vh",
        background: "rgba(22, 27, 34, 0.95)", border: "1px solid #30363d",
        "border-radius": "14px", "box-shadow": "0 20px 60px rgba(0,0,0,0.6)",
        display: "flex", "flex-direction": "column", overflow: "hidden",
      }}>
        {/* Header */}
        <div style={{
          display: "flex", "align-items": "center", "justify-content": "space-between",
          padding: "16px 24px", "border-bottom": "1px solid #21262d",
        }}>
          <h2 style={{ margin: 0, "font-size": "16px", "font-weight": 600, color: "#e6edf3" }}>
            {t("Host comparison")}
          </h2>
          <button
            onClick={() => props.onClose()}
            style={{
              background: "none", border: "none", color: "#8b949e", cursor: "pointer",
              "font-size": "20px", padding: "4px 8px", "line-height": "1",
            }}
          >
            &times;
          </button>
        </div>

        {/* Body */}
        <div style={{ flex: "1", "overflow-y": "auto", padding: "20px 24px" }}>
          <Show when={props.loading}>
            <div style={{ "text-align": "center", color: "#8b949e", padding: "40px 0" }}>
              {t("Fetching data from hosts...")}
            </div>
          </Show>

          <Show when={!props.loading && hosts().length === 2}>
            <div style={{ display: "grid", "grid-template-columns": "1fr 1px 1fr", gap: "0" }}>
              {/* Left column */}
              <div style={{ padding: "0 16px 0 0" }}>
                <HostColumn
                  host={left()}
                  sysRes={sysRes(left())}
                  containerHighlight={containerOnlyLeft}
                  imageHighlight={imageOnlyLeft}
                  stateColor={stateColor}
                />
              </div>

              {/* Divider */}
              <div style={{ background: "#30363d" }} />

              {/* Right column */}
              <div style={{ padding: "0 0 0 16px" }}>
                <HostColumn
                  host={right()}
                  sysRes={sysRes(right())}
                  containerHighlight={containerOnlyRight}
                  imageHighlight={imageOnlyRight}
                  stateColor={stateColor}
                />
              </div>
            </div>
          </Show>
        </div>
      </div>
    </div>
  );
}

// ---- Single Host Column ----

interface HostColumnProps {
  host: any;
  sysRes: any;
  containerHighlight: (c: any) => boolean;
  imageHighlight: (tag: string) => boolean;
  stateColor: (state: string) => string;
}

function HostColumn(props: HostColumnProps) {
  const host = () => props.host;
  const containers = () => {
    const arr = host()?.containers;
    return Array.isArray(arr) ? arr : [];
  };
  const images = () => {
    const arr = host()?.images;
    return Array.isArray(arr) ? arr : [];
  };
  const res = () => props.sysRes || {};
  const health = () => host()?.health || {};
  const isOnline = () => health()?.docker_connected !== false;

  return (
    <div>
      {/* Host header */}
      <div style={{ display: "flex", "align-items": "center", gap: "8px", "margin-bottom": "16px" }}>
        <span style={{
          width: "10px", height: "10px", "border-radius": "50%", "flex-shrink": "0",
          background: isOnline() ? "#3fb950" : "#f85149",
          "box-shadow": isOnline() ? "0 0 8px rgba(63,185,80,0.4)" : "0 0 8px rgba(248,81,73,0.4)",
          display: "inline-block",
        }} />
        <span style={{ "font-size": "15px", "font-weight": 600, color: "#e6edf3" }}>
          {host()?.name || t("Unknown")}
        </span>
        <Show when={health()?.docker_version}>
          <span style={{ "font-size": "11px", color: "#484f58" }}>
            {t("Docker {version}", { version: health().docker_version })}
          </span>
        </Show>
      </div>

      {/* Resources */}
      <Show when={res().cpu_count || res().memory_total_bytes}>
        <div style={{
          display: "flex", gap: "12px", "margin-bottom": "14px", "flex-wrap": "wrap",
        }}>
          <Show when={res().cpu_count}>
            <div style={{
              padding: "6px 12px", background: "#0d1117", "border-radius": "6px",
              border: "1px solid #21262d", "font-size": "12px",
            }}>
              {/* eslint-disable-next-line orca/no-untranslated-text -- a unit */}
              <span style={{ color: "#8b949e" }}>CPU </span>
              <span style={{ color: "#e6edf3", "font-weight": 600 }}>{tn(res().cpu_count, "{count} core", "{count} cores")}</span>
            </div>
          </Show>
          <Show when={res().memory_total_bytes}>
            <div style={{
              padding: "6px 12px", background: "#0d1117", "border-radius": "6px",
              border: "1px solid #21262d", "font-size": "12px",
            }}>
              {/* eslint-disable-next-line orca/no-untranslated-text -- a unit */}
              <span style={{ color: "#8b949e" }}>RAM </span>
              <span style={{ color: "#e6edf3", "font-weight": 600 }}>
                {t("{free} free / {total}", { free: formatBytes(res().memory_available_bytes || 0), total: formatBytes(res().memory_total_bytes) })}
              </span>
            </div>
          </Show>
          <Show when={res().disk_usage_percent != null}>
            <div style={{
              padding: "6px 12px", background: "#0d1117", "border-radius": "6px",
              border: "1px solid #21262d", "font-size": "12px",
            }}>
              <span style={{ color: "#8b949e" }}>{t("Disk")} </span>
              <span style={{
                color: res().disk_usage_percent > 90 ? "#f85149" : res().disk_usage_percent > 75 ? "#d29922" : "#e6edf3",
                "font-weight": 600,
              }}>
                {res().disk_usage_percent?.toFixed(1)}%
              </span>
            </div>
          </Show>
        </div>
      </Show>

      {/* Containers */}
      <div style={{ "margin-bottom": "16px" }}>
        <div style={{
          "font-size": "12px", "font-weight": 600, color: "#8b949e",
          "text-transform": "uppercase", "letter-spacing": "0.5px", "margin-bottom": "8px",
        }}>
          {t("Containers ({count})", { count: containers().length })}
        </div>
        <Show when={containers().length === 0}>
          <div style={{ color: "#484f58", "font-size": "12px", "font-style": "italic" }}>
            {t("No containers")}
          </div>
        </Show>
        <For each={containers()}>
          {(c: any) => {
            const unique = props.containerHighlight(c);
            return (
              <div style={{
                display: "flex", "align-items": "center", gap: "8px",
                padding: "6px 10px", "margin-bottom": "4px",
                background: unique ? "rgba(210, 169, 34, 0.08)" : "#0d1117",
                border: `1px solid ${unique ? "rgba(210, 169, 34, 0.2)" : "#21262d"}`,
                "border-radius": "6px", "font-size": "12px",
              }}>
                <span style={{
                  width: "7px", height: "7px", "border-radius": "50%",
                  background: props.stateColor(c.state || ""),
                  "flex-shrink": "0",
                }} />
                <span style={{ color: "#e6edf3", "font-weight": 500, "min-width": "0", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap", flex: "1" }}>
                  {c.name}
                </span>
                <span style={{ color: "#484f58", "font-size": "11px", "flex-shrink": "0" }}>
                  {(c.image || "").replace(/^docker\.io\/library\//, "").replace(/^docker\.io\//, "")}
                </span>
                <Show when={unique}>
                  <span style={{
                    "font-size": "10px", color: "#d29922", "font-weight": 600,
                    padding: "0 5px", "border-radius": "3px",
                    background: "rgba(210, 169, 34, 0.12)", "flex-shrink": "0",
                  }}>
                    {t("unique")}
                  </span>
                </Show>
              </div>
            );
          }}
        </For>
      </div>

      {/* Images */}
      <div>
        <div style={{
          "font-size": "12px", "font-weight": 600, color: "#8b949e",
          "text-transform": "uppercase", "letter-spacing": "0.5px", "margin-bottom": "8px",
        }}>
          {t("Images ({count})", { count: images().length })}
        </div>
        <Show when={images().length === 0}>
          <div style={{ color: "#484f58", "font-size": "12px", "font-style": "italic" }}>
            {t("No images")}
          </div>
        </Show>
        <For each={images()}>
          {(img: any) => {
            const tags: string[] = img.repo_tags || [];
            const displayTag = tags.length > 0 ? tags[0] : (img.id || "").substring(0, 16);
            const unique = tags.length > 0 && props.imageHighlight(tags[0]);
            return (
              <div style={{
                display: "flex", "align-items": "center", gap: "8px",
                padding: "5px 10px", "margin-bottom": "3px",
                background: unique ? "rgba(210, 169, 34, 0.08)" : "#0d1117",
                border: `1px solid ${unique ? "rgba(210, 169, 34, 0.2)" : "#21262d"}`,
                "border-radius": "6px", "font-size": "12px",
              }}>
                <span style={{ color: "#e6edf3", "min-width": "0", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap", flex: "1" }}>
                  {displayTag.replace(/^docker\.io\/library\//, "").replace(/^docker\.io\//, "")}
                </span>
                <span style={{ color: "#484f58", "font-size": "11px", "flex-shrink": "0" }}>
                  {formatBytes(img.size_bytes || 0)}
                </span>
                <Show when={unique}>
                  <span style={{
                    "font-size": "10px", color: "#d29922", "font-weight": 600,
                    padding: "0 5px", "border-radius": "3px",
                    background: "rgba(210, 169, 34, 0.12)", "flex-shrink": "0",
                  }}>
                    {t("unique")}
                  </span>
                </Show>
              </div>
            );
          }}
        </For>
      </div>
    </div>
  );
}
