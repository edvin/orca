import { createSignal, onMount, onCleanup, Show, createMemo } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { copyToClipboard } from "../lib/clipboard";
import Dropdown from "./Dropdown";
import VirtualLogList from "./VirtualLogList";
import { ansiToHtml, hasAnsi, stripAnsi } from "../lib/ansi";
import { LogBuffer, FilteredView, createFrameBatcher } from "../lib/logBuffer";
import { t, tn, intlLocale } from "../lib/i18n";

interface LogViewerProps {
  containerId: string;
  containerName: string;
  onClose?: () => void;
}

// Cap the in-memory log buffer so a long-running follow doesn't grow
// unbounded and freeze the renderer.
const MAX_LINES = 20_000;

/** The "match case" toggle's symbol, like ".*" for regex: not a word. */
const MATCH_CASE = "Aa";

function escapeHtml(str: string): string {
  return str
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#039;");
}

function escapeRegex(str: string): string {
  return str.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/**
 * Compile a case-/regex-config'd highlight pattern once. Returns null when
 * the filter is empty or the user-supplied regex fails to compile.
 *
 * The pattern uses a non-capturing-but-anchored alternation so user
 * capturing groups can't shift the parity of `split()` results — the
 * previous implementation relied on odd-indexed chunks being matches,
 * which a pattern like `(foo|bar)` could break.
 */
function compileHighlight(filter: string, isRegex: boolean, caseSensitive: boolean): RegExp | null {
  if (!filter) return null;
  const flags = caseSensitive ? "g" : "gi";
  const source = isRegex ? filter : escapeRegex(filter);
  try {
    return new RegExp(source, flags);
  } catch {
    return null;
  }
}

function highlightLine(line: string, regex: RegExp | null): string {
  if (!regex) return escapeHtml(line);
  let out = "";
  let last = 0;
  // Reset lastIndex — regex is reused across many calls.
  regex.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = regex.exec(line)) !== null) {
    if (m.index > last) out += escapeHtml(line.slice(last, m.index));
    out += `<mark class="log-hl">${escapeHtml(m[0])}</mark>`;
    last = m.index + m[0].length;
    // Guard against zero-length matches spinning forever.
    if (m[0].length === 0) regex.lastIndex++;
  }
  if (last < line.length) out += escapeHtml(line.slice(last));
  return out;
}

export default function LogViewer(props: LogViewerProps) {
  // The lines live in a plain capped buffer; `version` is bumped once per
  // applied batch so dependants re-run without copying the array.
  const buffer = new LogBuffer<string>(MAX_LINES);
  const view = new FilteredView<string>();
  const [version, setVersion] = createSignal(0);
  const bump = () => setVersion((v) => v + 1);
  const lineCount = () => {
    version();
    return buffer.length;
  };
  const [loading, setLoading] = createSignal(true);
  const [autoScroll, setAutoScroll] = createSignal(true);
  const [filter, setFilter] = createSignal("");
  const [useRegex, setUseRegex] = createSignal(false);
  const [caseSensitive, setCaseSensitive] = createSignal(false);
  const [tail, setTail] = createSignal(500);
  const [fontSize, setFontSize] = createSignal(
    parseInt(localStorage.getItem("log-font-size") || "13", 10)
  );
  // While the user has scrolled up, we stop trimming the head of the buffer
  // so their viewport doesn't silently jump to unrelated content. New lines
  // queue in `pendingLines` and are flushed when they re-enable autoscroll.
  let pendingLines: string[] = [];
  const [pendingCount, setPendingCount] = createSignal(0);
  let logContainer: HTMLDivElement | undefined;
  let filterRef: HTMLInputElement | undefined;

  const changeFontSize = (delta: number) => {
    const next = Math.max(9, Math.min(24, fontSize() + delta));
    setFontSize(next);
    localStorage.setItem("log-font-size", String(next));
  };

  const processLines = (raw: string[]): string[] => {
    const out: string[] = [];
    for (const chunk of raw) {
      for (const l of chunk.replace(/\r/g, "").split("\n")) {
        const line = l.trimEnd();
        if (line.length > 0) out.push(line);
      }
    }
    return out;
  };

  // Live lines arrive in batches from the Tauri side (one event per ~50 ms);
  // apply them at most once per frame.
  const incoming = createFrameBatcher<string>((raw) => {
    const newLines = processLines(raw);
    if (newLines.length === 0) return;
    // When the user has scrolled up, trimming the head of the buffer
    // would shift their viewport to unrelated content. Freeze the buffer
    // and queue incoming lines until they re-enable autoscroll.
    if (!autoScroll() && buffer.length + newLines.length > MAX_LINES) {
      for (const l of newLines) pendingLines.push(l);
      if (pendingLines.length > MAX_LINES) pendingLines.splice(0, pendingLines.length - MAX_LINES);
      setPendingCount(pendingLines.length);
      return;
    }
    buffer.push(newLines);
    bump();
  }, MAX_LINES);

  const fetchLogs = async () => {
    setLoading(true);
    incoming.cancel();
    pendingLines = [];
    setPendingCount(0);
    try {
      const result = (await invoke("container_logs", {
        id: props.containerId,
        tail: tail(),
      })) as string[];
      buffer.reset(processLines(result));
    } catch (e) {
      buffer.reset([t("Error fetching logs: {error}", { error: String(e) })]);
    }
    bump();
    setLoading(false);
  };

  // Only intercept Ctrl/Cmd+F when the keydown target is inside our own
  // log container — otherwise we hijack find from every other pane,
  // including xterm and the YAML editor.
  const handleKeyDown = (e: KeyboardEvent) => {
    if (!((e.ctrlKey || e.metaKey) && e.key === "f")) return;
    const target = e.target as Node | null;
    if (!logContainer || !target || !logContainer.contains(target)) return;
    e.preventDefault();
    filterRef?.focus();
  };

  onMount(() => {
    let unlisten: UnlistenFn | null = null;
    let disposed = false;
    const containerId = props.containerId;

    // Register cleanup synchronously so the onCleanup survives the async
    // fetchLogs().then(...) chain. Use the captured `containerId` — reading
    // `props.containerId` here throws a stale-accessor error when LogViewer
    // is rendered inside `<Show>{(c) => <LogViewer .../>}</Show>` and Show
    // unmounts, which bubbles up and breaks further reactive updates.
    onCleanup(() => {
      disposed = true;
      incoming.cancel();
      try { unlisten?.(); } catch {}
      invoke("unsubscribe_container_logs", { id: containerId }).catch(() => {});
      document.removeEventListener("keydown", handleKeyDown);
    });

    fetchLogs().then(async () => {
      if (disposed) return;
      unlisten = await listen<{ containerId: string; lines: string[] }>(
        "container-log-lines",
        (event) => {
          if (disposed) return;
          if (event.payload.containerId === containerId) {
            incoming.push(event.payload.lines);
          }
        }
      );
      if (disposed) {
        try { unlisten(); } catch {}
        unlisten = null;
        return;
      }

      invoke("subscribe_container_logs", {
        id: containerId,
        tail: 0,
      }).catch((e) => {
        console.error("Failed to subscribe to log stream:", e);
      });
    });

    document.addEventListener("keydown", handleKeyDown);
  });

  // Line predicate for the current filter: returns the number of matches
  // (0 hides the line), so the match count accumulates incrementally.
  // null = no filter, or an invalid regex (fall back to no filtering).
  const matcher = createMemo((): ((line: string) => number) | null => {
    const f = filter();
    if (!f) return null;
    try {
      const flags = caseSensitive() ? "g" : "gi";
      const regex = useRegex() ? new RegExp(f, flags) : new RegExp(escapeRegex(f), flags);
      return (line) => line.match(regex)?.length ?? 0;
    } catch {
      return null;
    }
  });

  // Seqs of the lines that pass the filter. While the filter is unchanged
  // only newly appended lines are tested. (No separate "consecutive empty
  // lines" pass: processLines already drops blank lines.)
  const filtered = createMemo(
    () => {
      version();
      view.update(buffer, matcher());
      return view.seqs;
    },
    undefined,
    { equals: false },
  );

  const matchCount = () => {
    filtered();
    return filter() ? view.total : 0;
  };

  const filteredText = () => filtered().map((seq) => stripAnsi(buffer.at(seq))).join("\n");

  // Memoize the compiled highlight regex so we don't rebuild it per rendered
  // line — the previous version called `new RegExp` on every rendered row.
  const highlightRegex = createMemo(() =>
    compileHighlight(filter(), useRegex(), caseSensitive()),
  );

  const flushPendingLines = () => {
    if (pendingLines.length === 0) return;
    buffer.push(pendingLines);
    pendingLines = [];
    setPendingCount(0);
    bump();
  };

  const resumeAutoScroll = () => {
    setAutoScroll(true);
    flushPendingLines();
  };

  const handleScrolled = (atBottom: boolean) => {
    // If user scrolled up more than 50px from bottom, disable auto-scroll
    const wasOn = autoScroll();
    setAutoScroll(atBottom);
    // Scrolling back to the bottom should unfreeze the buffer.
    if (!wasOn && atBottom) flushPendingLines();
  };

  const copyAll = () => {
    copyToClipboard(filteredText());
  };

  const downloadLogs = () => {
    const text = filteredText();
    const timestamp = new Date().toISOString().replace(/[:.]/g, "-").slice(0, 19);
    const safeName = props.containerName.replace(/[^a-zA-Z0-9_-]/g, "_");
    const filename = `${safeName}-${timestamp}.log`;

    const blob = new Blob([text], { type: "text/plain" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(url);
  };

  const reloadLogs = async () => {
    // Unsubscribe, re-fetch, re-subscribe
    await invoke("unsubscribe_container_logs", { id: props.containerId }).catch(() => {});
    await fetchLogs();
    invoke("subscribe_container_logs", {
      id: props.containerId,
      tail: 0,
    }).catch((e) => {
      console.error("Failed to re-subscribe to log stream:", e);
    });
  };

  const toggleBtnStyle = (active: boolean) => ({
    background: active ? "#388bfd30" : "transparent",
    color: active ? "#58a6ff" : "#8b949e",
    border: active ? "1px solid #388bfd" : "1px solid #30363d",
    "border-radius": "4px",
    padding: "2px 6px",
    cursor: "pointer",
    "font-size": "12px",
    "font-family": "'JetBrains Mono NF', monospace",
    "font-weight": "600",
    "line-height": "1",
    height: "26px",
    display: "inline-flex",
    "align-items": "center",
  });

  return (
    <div class="log-viewer">
      <div class="log-header">
        <div class="log-header-left">
          <span class="log-title">{t("Logs: {name}", { name: props.containerName })}</span>
          <span class="log-count">{tn(filtered().length, "{count} line", "{count} lines")}</span>
        </div>
        <div class="log-header-right">
          <div style={{ position: "relative", display: "inline-flex", "align-items": "center", gap: "4px" }}>
            <input
              ref={filterRef}
              class="search-input"
              style={{ width: "320px", "padding-right": "28px" }}
              type="text"
              placeholder={t("Filter logs... (Ctrl+F)")}
              value={filter()}
              onInput={(e) => setFilter(e.currentTarget.value)}
            />
            <Show when={filter().length > 0}>
              <button
                class="search-clear-btn"
                onClick={() => setFilter("")}
                title={t("Clear filter")}
                type="button"
              >
                &times;
              </button>
            </Show>
            <button
              onClick={() => setUseRegex(!useRegex())}
              title={useRegex() ? t("Regex mode (click to switch to plain text)") : t("Plain text mode (click to switch to regex)")}
              style={toggleBtnStyle(useRegex())}
            >
              .*
            </button>
            <button
              onClick={() => setCaseSensitive(!caseSensitive())}
              title={caseSensitive() ? t("Case sensitive (click for insensitive)") : t("Case insensitive (click for sensitive)")}
              style={toggleBtnStyle(caseSensitive())}
            >
              {MATCH_CASE}
            </button>
            <Show when={filter().length > 0}>
              <span style={{ "font-size": "11px", color: "#8b949e", "white-space": "nowrap" }}>
                {tn(matchCount(), "{count} match", "{count} matches")}
              </span>
            </Show>
          </div>
          <Dropdown
            value={String(tail())}
            options={[
              { value: "100", label: tn(100, "{count} line", "{count} lines") },
              { value: "500", label: tn(500, "{count} line", "{count} lines") },
              { value: "2000", label: tn(2000, "{count} line", "{count} lines", { count: (2000).toLocaleString(intlLocale()) }) },
              { value: "10000", label: tn(10000, "{count} line", "{count} lines", { count: (10000).toLocaleString(intlLocale()) }) },
            ]}
            onChange={(v) => {
              setTail(Number(v));
              reloadLogs();
            }}
            style={{ width: "120px", "font-size": "12px" }}
          />
          <button
            class={`btn btn-sm ${autoScroll() ? "btn-primary" : ""}`}
            onClick={() => {
              if (autoScroll()) {
                setAutoScroll(false);
              } else {
                resumeAutoScroll();
              }
            }}
          >
            {t("Auto-scroll")}
          </button>
          <div style={{ display: "flex", "align-items": "center", gap: "1px", background: "#21262d", "border-radius": "4px", padding: "0 2px" }}>
            <button class="action-icon" onClick={() => changeFontSize(-1)} title={t("Decrease font size")} style={{ "font-size": "14px", "font-weight": "700", width: "24px" }}>&minus;</button>
            <span style={{ "font-size": "10px", color: "#8b949e", "min-width": "24px", "text-align": "center" }}>{fontSize()}</span>
            <button class="action-icon" onClick={() => changeFontSize(1)} title={t("Increase font size")} style={{ "font-size": "14px", "font-weight": "700", width: "24px" }}>+</button>
          </div>
          <button class="action-icon" onClick={copyAll} title={t("Copy all logs")}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="14" x="8" y="8" rx="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></svg>
          </button>
          <button class="action-icon" onClick={downloadLogs} title={t("Download logs")}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 01-2 2H5a2 2 0 01-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
          </button>
          <button class="action-icon" onClick={reloadLogs} title={t("Refresh")}>
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="23 4 23 10 17 10"/><path d="M20.49 15a9 9 0 11-2.12-9.36L23 10"/></svg>
          </button>
          <Show when={props.onClose}>
            <button class="action-icon" onClick={() => props.onClose?.()} title={t("Close")}>
              {"\u2715"}
            </button>
          </Show>
        </div>
      </div>
      <Show
        when={!loading() || lineCount() > 0}
        fallback={
          <div class="log-loading">{t("Loading logs...")}</div>
        }
      >
        <div style={{ position: "relative", flex: "1", "min-height": "0", display: "flex", "flex-direction": "column" }}>
        <Show when={pendingCount() > 0}>
          <button
            onClick={resumeAutoScroll}
            style={{
              position: "absolute",
              bottom: "12px",
              left: "50%",
              transform: "translateX(-50%)",
              "z-index": "10",
              background: "#388bfd",
              color: "#fff",
              border: "none",
              "border-radius": "999px",
              padding: "6px 14px",
              "font-size": "12px",
              "font-weight": "600",
              cursor: "pointer",
              "box-shadow": "0 4px 12px rgba(0,0,0,0.4)",
              "font-family": "inherit",
            }}
            title={t("Click to resume auto-scroll and load buffered lines")}
          >
            {tn(pendingCount(), "{count} new line — click to resume", "{count} new lines — click to resume")}
          </button>
        </Show>
        <VirtualLogList
          ref={logContainer}
          class="log-content"
          keys={filtered()}
          textLength={(seq) => buffer.at(seq).length}
          fontSize={fontSize()}
          lineHeight={1.4}
          follow={autoScroll()}
          onScrolled={handleScrolled}
          empty={
            <div style={{ color: "#8b949e", padding: "8px" }}>
              {t("(no log output)")}
            </div>
          }
          renderRow={(seq) => {
            const line = buffer.at(seq);
            return (
              <div
                class="log-line"
                // eslint-disable-next-line solid/no-innerhtml -- highlightLine produces pre-escaped HTML with safe <mark> tags
                innerHTML={hasAnsi(line) ? ansiToHtml(line, (text) => highlightLine(text, highlightRegex())) : highlightLine(line, highlightRegex())}
              />
            );
          }}
        />
        </div>
      </Show>
    </div>
  );
}
