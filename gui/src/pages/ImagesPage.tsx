import { createSignal, createEffect, onMount, onCleanup, For, Index, Show, untrack } from "solid-js";
import DockerUnreachable from "../components/DockerUnreachable";
import { onIntent } from "../lib/pageIntent";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { Image, ImageSearchResult, ScanResult } from "../lib/types";
import { useRefresh } from "../lib/useRefresh";
import { formatBytes, formatTimestamp, shortId } from "../lib/format";
import { showToast } from "../components/Toast";
import { confirmDanger } from "../components/ConfirmDialog";
import RunContainerDialog from "../components/RunContainerDialog";
import CopyButton from "../components/CopyButton";
import Spinner from "../components/Spinner";
import { SkeletonRow } from "../components/Skeleton";
import LastUpdated from "../components/LastUpdated";
import SortableHeader from "../components/SortableHeader";
import { useSort } from "../lib/useSort";
import { escapeHtml, safeHref } from "../lib/sanitize";
import { logError } from "../lib/activityStore";
import T from "../components/T";
import { t, tn } from "../lib/i18n";

// Docker's own names, shown as written.
const DOCKERFILE = "Dockerfile";
const LATEST = "latest";

interface ImagesPageProps {
  autoOpenPull?: boolean;
  onPullOpened?: () => void;
  /** Open with the list filtered to this image (from a container's page). */
  find?: string | null;
  onFound?: () => void;
  onNavigate?: (target: string) => void;
}

export default function ImagesPage(props: ImagesPageProps) {
  const [images, setImages] = createSignal<Image[]>([]);
  const [search, setSearch] = createSignal("");
  const [pullRef, setPullRef] = createSignal("");
  const [pulling, setPulling] = createSignal(false);
  const [pullStatus, setPullStatus] = createSignal("");
  const [pullLayers, setPullLayers] = createSignal<Record<string, { status: string; current: number; total: number }>>({});
  const [selected, setSelected] = createSignal<Set<string>>(new Set());
  const [showPull, setShowPull] = createSignal(false);
  const [showPruneConfirm, setShowPruneConfirm] = createSignal(false);
  const [pruning, setPruning] = createSignal(false);
  const [deletingImageId, setDeletingImageId] = createSignal<string | null>(null);
  const [batchDeleteProgress, setBatchDeleteProgress] = createSignal<{ done: number; total: number } | null>(null);
  let pullInputRef: HTMLInputElement | undefined;
  const [showBuild, setShowBuild] = createSignal(false);
  onIntent("images", (a) => { if (a === "build") setShowBuild(true); });
  const [buildPath, setBuildPath] = createSignal("");
  const [buildDockerfile, setBuildDockerfile] = createSignal("");
  const [buildTag, setBuildTag] = createSignal("");
  const [building, setBuilding] = createSignal(false);
  const [_buildLog, setBuildLog] = createSignal<string[]>([]);
  const [buildOutput, setBuildOutput] = createSignal<string[]>([]);
  const [showAuth, setShowAuth] = createSignal(false);
  const [authUsername, setAuthUsername] = createSignal("");
  const [authPassword, setAuthPassword] = createSignal("");
  const [runImage, setRunImage] = createSignal<string | null>(null);
  const [inspecting, setInspecting] = createSignal<string | null>(null);
  const [inspectData, setInspectData] = createSignal<any>(null);
  const [imageHistoryData, setImageHistoryData] = createSignal<any[]>([]);
  const [layersDialogImage, setLayersDialogImage] = createSignal<any>(null);
  const [searchResults, setSearchResults] = createSignal<ImageSearchResult[]>([]);
  const [selectedResultIndex, setSelectedResultIndex] = createSignal(-1);
  const [searching, setSearching] = createSignal(false);
  const [showSearchDropdown, setShowSearchDropdown] = createSignal(false);

  // Import state
  const [showImport, setShowImport] = createSignal(false);
  const [importPath, setImportPath] = createSignal("");
  const [importing, setImporting] = createSignal(false);
  const [lastUpdated, setLastUpdated] = createSignal<Date | null>(null);
  const { sortField, sortDir, toggleSort, sortFn } = useSort<Image>("tag");
  let searchTimer: ReturnType<typeof setTimeout> | undefined;
  // Generation counter for Docker Hub search — guards against stale
  // responses (slow earlier queries resolving after a newer query).
  let searchGen = 0;

  // Image file browser state
  interface FileEntry { name: string; size: string; permissions: string; modified: string; is_dir: boolean; link_target?: string }
  const [fileBrowserImage, setFileBrowserImage] = createSignal<string | null>(null);
  const [fileBrowserPath, setFileBrowserPath] = createSignal("/");
  const [files, setFiles] = createSignal<FileEntry[]>([]);
  const [filesLoading, setFilesLoading] = createSignal(false);
  const [fileError, setFileError] = createSignal<string | null>(null);
  const [fileContent, setFileContent] = createSignal<string | null>(null);
  const [fileContentPath, setFileContentPath] = createSignal("");

  // Vulnerability scanning state
  const [scanResult, setScanResult] = createSignal<ScanResult | null>(null);
  const [reportPath, setReportPath] = createSignal<string | null>(null);
  const [scanning, setScanning] = createSignal(false);
  const [scanImageId, setScanImageId] = createSignal<string | null>(null);

  // Tag dialog state
  const [showTagDialog, setShowTagDialog] = createSignal(false);
  const [tagSource, setTagSource] = createSignal("");
  const [tagSourceLabel, setTagSourceLabel] = createSignal("");
  const [tagRepo, setTagRepo] = createSignal("");
  const [tagValue, setTagValue] = createSignal("latest");
  const [tagging, setTagging] = createSignal(false);

  // Build args state
  const [buildArgs, setBuildArgs] = createSignal<Array<{key: string, value: string}>>([]);

  // Save image to tar state
  const [showSaveTar, setShowSaveTar] = createSignal(false);
  const [saveTarImageId, setSaveTarImageId] = createSignal("");
  const [saveTarImageLabel, setSaveTarImageLabel] = createSignal("");
  const [saveTarPath, setSaveTarPath] = createSignal("");
  const [savingTar, setSavingTar] = createSignal(false);

  const [listError, setListError] = createSignal<string | null>(null);
  const refresh = async () => {
    try {
      const result = (await invoke("list_images")) as Image[];
      setImages(result);
      setLastUpdated(new Date());
      setListError(null);
    } catch (e) {
      setListError(String(e) || "list_images failed");
    }
  };

  useRefresh(refresh);

  // Auto-scroll build output to bottom when new lines arrive
  createEffect(() => {
    buildOutput(); // track dependency
    if (buildOutputRef) {
      requestAnimationFrame(() => {
        buildOutputRef!.scrollTop = buildOutputRef!.scrollHeight;
      });
    }
  });

  onMount(() => {
    refresh();
  });

  // Auto-open pull dialog if requested (e.g. from Cmd+K → Pull Image)
  // Uses createEffect so it works even when already on the images page
  createEffect(() => {
    if (props.find) {
      setSearch(props.find);
      props.onFound?.();
    }
  });

  createEffect(() => {
    if (props.autoOpenPull) {
      setShowPull(true);
      props.onPullOpened?.();
    }
  });
  // Shared handle for the pull-progress listener so that closing the dialog
  // (or unmounting the page) while a pull is in flight reliably detaches the
  // listener — the previous flow only cleared it inside the "done"/"error"
  // branches of the handler itself.
  let pullUnlisten: (() => void) | null = null;

  // AbortController for the build stream. Held at component scope so
  // onCleanup can cancel an in-flight build on unmount — previously the
  // reader loop had no cancellation path.
  let buildAbort: AbortController | null = null;

  onCleanup(() => {
    if (searchTimer) clearTimeout(searchTimer);
    try { pullUnlisten?.(); } catch {}
    pullUnlisten = null;
    try { buildAbort?.abort(); } catch {}
    buildAbort = null;
  });

  const doSearch = async (q: string) => {
    if (q.length < 2) {
      // Invalidate any in-flight request too so its response is ignored.
      searchGen++;
      setSearchResults([]);
      setShowSearchDropdown(false);
      setSearching(false);
      return;
    }
    const myGen = ++searchGen;
    setSearching(true);
    setShowSearchDropdown(true);
    try {
      const results = (await invoke("search_images", { query: q })) as ImageSearchResult[];
      // Only apply the result if this is still the most recent request.
      if (myGen !== searchGen) return;
      setSearchResults(results);
    } catch (e) {
      if (myGen !== searchGen) return;
      logError(`Failed to search images: ${e}`, `Query "${q}"`);
      setSearchResults([]);
    } finally {
      if (myGen === searchGen) setSearching(false);
    }
  };

  const onPullInput = (value: string) => {
    setPullRef(value);
    setSelectedResultIndex(-1);
    if (searchTimer) clearTimeout(searchTimer);
    searchTimer = setTimeout(() => doSearch(value.trim()), 500);
  };

  const selectSearchResult = (name: string) => {
    setPullRef(name);
    setShowSearchDropdown(false);
    setSearchResults([]);
    setSelectedResultIndex(-1);
  };

  const filtered = () => {
    const q = search().toLowerCase();
    let list = images();
    if (q) {
      list = list.filter(
        (img) =>
          img.repo_tags.some((tag) => tag.toLowerCase().includes(q)) ||
          img.id.includes(q)
      );
    }
    return sortFn(list, (item, field) => {
      switch (field) {
        case "tag": return item.repo_tags[0] || "";
        case "size": return item.size_bytes;
        case "created": return item.created_at;
        default: return "";
      }
    });
  };

  const toggleSelect = (id: string, e: MouseEvent) => {
    e.stopPropagation();
    const next = new Set(selected());
    if (next.has(id)) next.delete(id);
    else next.add(id);
    setSelected(next);
  };

  const selectAll = () => {
    if (selected().size === filtered().length) {
      setSelected(new Set<string>());
    } else {
      setSelected(new Set<string>(filtered().map((i) => i.id)));
    }
  };

  const removeImage = async (id: string, tag: string, e: MouseEvent) => {
    e.stopPropagation();
    if (!await confirmDanger(t("Remove image"), t("Remove image '{image}'?", { image: tag }))) return;
    setDeletingImageId(id);
    try {
      await invoke("remove_image", { id });
      showToast(t("Image removed"), "success");
      await refresh();
    } catch (err) {
      // Parse Docker error JSON if present
      let msg = String(err);
      try {
        const parsed = JSON.parse(msg);
        if (parsed.error) msg = parsed.error;
      } catch {}
      // Extract the readable part from Docker's error format
      if (msg.includes("conflict:")) msg = msg.split("conflict:").pop()!.trim();
      else if (msg.includes("is being used")) msg = msg.substring(msg.indexOf("image"));
      logError(`Failed to remove image: ${msg}`, `Image "${tag}"`);
      showToast(t("Cannot remove '{image}': {error}", { image: tag, error: msg }), "error");
    } finally {
      setDeletingImageId(null);
    }
  };

  const batchDelete = async () => {
    const ids = Array.from(selected());
    if (ids.length === 0) return;
    const count = ids.length;
    if (!await confirmDanger(
      t("Delete images"),
      tn(count, "Delete {count} selected image? This cannot be undone.", "Delete {count} selected images? This cannot be undone.")
    )) return;

    setBatchDeleteProgress({ done: 0, total: count });
    // Delete in multiple passes — child images may block parent deletion
    let totalDeleted = 0;
    // The last pass's failures: earlier ones may have cleared once a child went.
    let lastErrors: string[] = [];
    try {
      for (let pass = 0; pass < 3; pass++) {
        const remaining = Array.from(selected());
        if (remaining.length === 0) break;
        try {
          const result = (await invoke("batch_delete_images", {
            ids: remaining,
            force: true,
          })) as any;
          const deleted = result.deleted?.length || 0;
          totalDeleted += deleted;
          lastErrors = (result.errors ?? []).map(String);
          setBatchDeleteProgress({ done: totalDeleted, total: count });
          // Remove successfully deleted from selection
          const deletedSet = new Set(result.deleted || []);
          setSelected(new Set(remaining.filter((id: string) => !deletedSet.has(id))));
          await refresh();
          if (lastErrors.length === 0) break; // All done
        } catch (e) {
          logError(`Failed to batch delete images: ${e}`, `${remaining.length} images remaining`);
          lastErrors = remaining.map(() => String(e));
          break;
        }
      }
    } finally {
      setBatchDeleteProgress(null);
    }
    showToast(
      lastErrors.length
        ? tn(totalDeleted, "{count} removed, {failed} failed: {error}", "{count} removed, {failed} failed: {error}", { failed: lastErrors.length, error: lastErrors[0] })
        : tn(totalDeleted, "Deleted {count} image", "Deleted {count} images"),
      lastErrors.length ? "error" : "success"
    );
    setSelected(new Set<string>());
    await refresh();
  };

  const pruneUnused = async () => {
    setPruning(true);
    try {
      const result = (await invoke("prune_images")) as any;
      const count = result.images_deleted?.length || 0;
      const space = formatBytes(result.space_reclaimed || 0);
      showToast(tn(count, "Pruned {count} image, freed {space}", "Pruned {count} images, freed {space}", { space }), "success");
      await refresh();
    } catch (e) {
      logError(`Failed to prune images: ${e}`);
      showToast(t("Prune failed: {error}", { error: String(e) }), "error");
    } finally {
      setPruning(false);
      setShowPruneConfirm(false);
    }
  };

  const doPull = async (overrideRef?: string) => {
    let ref_ = (overrideRef || pullRef()).trim();
    if (!ref_) return;
    // Append :latest if no tag specified
    if (!ref_.includes(":")) ref_ += ":latest";
    setPulling(true);
    setPullStatus(t("Pulling {image}...", { image: ref_ }));
    setPullLayers({});

    // Tear down any previous pull listener before registering a new one —
    // this guards against a user starting a second pull while a first is
    // still running and both listeners firing on every event.
    try { pullUnlisten?.(); } catch {}
    pullUnlisten = null;
    try {
      pullUnlisten = await listen<any>("pull-progress", (event) => {
        const data = event.payload;
        if (data.event === "progress" && data.layer) {
          setPullLayers((prev) => {
            const next = {
              ...prev,
              [data.layer]: { status: data.status, current: data.current, total: data.total },
            };
            // Update status with layer count
            const layers = Object.values(next);
            const done = layers.filter((l: any) => l.status === "Pull complete" || l.status === "Already exists").length;
            const total = layers.length;
            if (total > 0) setPullStatus(tn(total, "Pulling {image}... {done}/{count} layer", "Pulling {image}... {done}/{count} layers", { image: ref_, done }));
            return next;
          });
        } else if (data.event === "done") {
          setPullStatus("");
          setPullRef("");
          setPullLayers({});
          setAuthUsername("");
          setAuthPassword("");
          setShowPull(false);
          setPulling(false);
          showToast(t("Pulled {image}", { image: ref_ }), "success");
          refresh();
          try { pullUnlisten?.(); } catch {}
          pullUnlisten = null;
        } else if (data.event === "error") {
          setPullStatus("");
          setPullLayers({});
          setPulling(false);
          logError(`Failed to pull image: ${data.error}`, `Image "${ref_}"`);
          showToast(t("Pull failed: {error}", { error: String(data.error) }), "error");
          try { pullUnlisten?.(); } catch {}
          pullUnlisten = null;
        }
      });

      const pullArgs: Record<string, any> = { reference: ref_ };
      if (showAuth() && authUsername().trim() && authPassword().trim()) {
        pullArgs.username = authUsername().trim();
        pullArgs.password = authPassword().trim();
      }
      await invoke("pull_image_stream", pullArgs);
    } catch (e) {
      setPullStatus("");
      setPullLayers({});
      logError(`Failed to pull image: ${e}`, `Image "${ref_}"`);
      showToast(t("Pull failed: {error}", { error: String(e) }), "error");
      setPulling(false);
    }
    try { pullUnlisten?.(); } catch {}
    pullUnlisten = null;
  };

  let buildOutputRef: HTMLDivElement | undefined;

  const doBuild = async () => {
    const path = buildPath().trim();
    if (!path) return;

    // Abort any previous in-flight build so a re-invocation doesn't leak
    // a reader loop.
    try { buildAbort?.abort(); } catch {}
    const controller = new AbortController();
    buildAbort = controller;

    setBuilding(true);
    setBuildOutput([]);
    setBuildLog([]);
    try {
      const daemon = await invoke("get_daemon_base") as { url: string; token: string };
      const response = await fetch(`${daemon.url}/images/build`, {
        method: "POST",
        headers: {
          "Content-Type": "application/json",
          "Authorization": `Bearer ${daemon.token}`,
        },
        body: JSON.stringify({
          context_path: path,
          dockerfile: buildDockerfile().trim() || undefined,
          tag: buildTag().trim() || undefined,
          build_args: buildArgs().reduce((acc, { key, value }) => {
            if (key.trim()) acc[key.trim()] = value;
            return acc;
          }, {} as Record<string, string>),
        }),
        signal: controller.signal,
      });

      if (!response.ok) {
        const text = await response.text();
        throw new Error(text || `HTTP ${response.status}`);
      }

      const reader = response.body!.getReader();
      const decoder = new TextDecoder();
      let buffer = "";
      let hadError = false;

      while (!controller.signal.aborted) {
        const { done, value } = await reader.read();
        if (done) break;
        buffer += decoder.decode(value, { stream: true });
        const lines = buffer.split("\n");
        buffer = lines.pop() || "";
        for (const line of lines) {
          if (line.startsWith("data: ")) {
            const data = line.slice(6);
            if (data === "{}") continue;
            try {
              const parsed = JSON.parse(data);
              const text = parsed.stream || parsed.error || parsed.status || "";
              if (parsed.error) hadError = true;
              if (text) {
                setBuildOutput(prev => [...prev, text]);
              }
            } catch {
              if (data.trim()) {
                setBuildOutput(prev => [...prev, data]);
              }
            }
          }
        }
      }

      if (controller.signal.aborted) {
        // Unmount / user cancellation — don't surface a toast.
      } else if (hadError) {
        showToast(t("Build failed -- check build output"), "error");
      } else {
        showToast(t("Image built successfully"), "success");
        await refresh();
      }
    } catch (e: any) {
      // Swallow abort errors — they mean the component unmounted or the
      // user cancelled, not a real build failure.
      if (e?.name === "AbortError" || controller.signal.aborted) {
        // no-op
      } else {
        logError(`Failed to build image: ${e}`, `Context "${path}"${buildTag().trim() ? `, tag "${buildTag().trim()}"` : ""}`);
        showToast(t("Build error: {error}", { error: String(e) }), "error");
        setBuildOutput(prev => [...prev, `Error: ${e}`]);
      }
    }
    if (buildAbort === controller) buildAbort = null;
    setBuilding(false);
  };

  const doImport = async () => {
    const path = importPath().trim();
    if (!path) return;
    setImporting(true);
    try {
      await invoke("import_image", { path });
      showToast(t("Image imported successfully"), "success");
      setShowImport(false);
      setImportPath("");
      await refresh();
    } catch (e) {
      logError(`Failed to import image: ${e}`, `Path "${path}"`);
      showToast(t("Import failed: {error}", { error: String(e) }), "error");
    } finally {
      setImporting(false);
    }
  };

  const doSaveTar = async () => {
    const path = saveTarPath().trim();
    if (!path) return;
    setSavingTar(true);
    try {
      await invoke("save_image_tar", { id: saveTarImageId(), path });
      showToast(t("Image saved to {path}", { path }), "success");
      setShowSaveTar(false);
      setSaveTarPath("");
    } catch (e) {
      logError(`Failed to save image: ${e}`, `Path "${path}"`);
      showToast(t("Save failed: {error}", { error: String(e) }), "error");
    } finally {
      setSavingTar(false);
    }
  };

  const handlePullKeyDown = (e: KeyboardEvent) => {
    const results = searchResults();
    const idx = selectedResultIndex();

    if (e.key === "ArrowDown") {
      e.preventDefault();
      if (results.length > 0) {
        setShowSearchDropdown(true);
        setSelectedResultIndex(Math.min(idx + 1, results.length - 1));
      }
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (idx > 0) {
        setSelectedResultIndex(idx - 1);
      } else {
        setSelectedResultIndex(-1);
        pullInputRef?.focus();
      }
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (idx >= 0 && idx < results.length) {
        // A result is highlighted — pull it
        selectSearchResult(results[idx].name);
        doPull(results[idx].name);
      } else if (results.length > 0 && showSearchDropdown()) {
        // Results visible but none selected — pull the first result
        selectSearchResult(results[0].name);
        doPull(results[0].name);
      }
      // If no results yet (search pending or empty), do nothing — don't pull raw text
    } else if (e.key === "Escape") {
      e.preventDefault();
      if (idx >= 0) {
        // A result is selected — deselect and re-focus input
        setSelectedResultIndex(-1);
        pullInputRef?.focus();
      } else if (showSearchDropdown()) {
        // Dropdown open — close it
        setShowSearchDropdown(false);
        setSelectedResultIndex(-1);
        pullInputRef?.focus();
      } else if (!pulling()) {
        // Nothing open — close the dialog
        setShowPull(false);
      }
    }
  };

  // --- Image File Browser ---
  const openFileBrowser = (imageId: string) => {
    setFileBrowserImage(imageId);
    setFileBrowserPath("/");
    setFileContent(null);
    setFileContentPath("");
    setFileError(null);
    fetchImageFiles(imageId, "/");
  };

  const closeFileBrowser = () => {
    setFileBrowserImage(null);
    setFiles([]);
    setFileContent(null);
    setFileError(null);
  };

  const fetchImageFiles = async (imageId: string, path: string) => {
    setFilesLoading(true);
    setFileContent(null);
    setFileError(null);
    try {
      const result = (await invoke("image_list_files", { id: imageId, path })) as { entries: FileEntry[]; path: string };
      setFiles(result.entries);
      setFileBrowserPath(path || "/");
    } catch (e) {
      const msg = typeof e === "string" ? e : (e as any)?.message || String(e);
      logError(`Failed to browse image files: ${msg}`, `Image ${imageId}, path "${path}"`);
      setFileError(msg);
      setFiles([]);
    } finally {
      setFilesLoading(false);
    }
  };

  const navigateToDir = (dirName: string) => {
    const imageId = fileBrowserImage();
    if (!imageId) return;
    const current = fileBrowserPath();
    const newPath = current === "/" ? `/${dirName}` : `${current}/${dirName}`;
    fetchImageFiles(imageId, newPath);
  };

  const navigateUp = () => {
    const imageId = fileBrowserImage();
    if (!imageId) return;
    const current = fileBrowserPath();
    const parent = current.substring(0, current.lastIndexOf("/")) || "/";
    fetchImageFiles(imageId, parent);
  };

  const navigateToSegment = (index: number) => {
    const imageId = fileBrowserImage();
    if (!imageId) return;
    const segments = fileBrowserPath().split("/").filter(Boolean);
    const newPath = "/" + segments.slice(0, index + 1).join("/");
    fetchImageFiles(imageId, newPath);
  };

  const readImageFile = async (filePath: string) => {
    const imageId = fileBrowserImage();
    if (!imageId) return;
    const current = fileBrowserPath();
    const fullPath = current === "/" ? `/${filePath}` : `${current}/${filePath}`;
    try {
      const result = (await invoke("image_read_file", { id: imageId, path: fullPath })) as { content: string };
      setFileContent(result.content);
      setFileContentPath(filePath);
    } catch (e) {
      logError(`Failed to read image file: ${e}`, `Image ${imageId}, path "${fullPath}"`);
      showToast(t("Failed to read file: {error}", { error: String(e) }), "error");
    }
  };

  const doScanImage = async (imageId: string) => {
    setScanning(true);
    setScanImageId(imageId);
    setScanResult(null);
    try {
      const result = (await invoke("scan_image", { id: imageId })) as ScanResult;
      setScanResult(result);
    } catch (e) {
      logError(`Failed to scan image: ${e}`, `Image ${imageId}`);
      showToast(t("Scan failed: {error}", { error: String(e) }), "error");
      setScanImageId(null);
    } finally {
      setScanning(false);
    }
  };

  const exportScanReport = async (img: Image, scan: ScanResult) => {
    const imageName = img.repo_tags?.[0] || img.id.slice(0, 12);
    const timestamp = new Date().toISOString().slice(0, 19).replace("T", " ");
    const vulns = (scan.results || [])
      .flatMap((r) => (r.Vulnerabilities || []).map((v) => ({ ...v, _target: r.Target })))
      .sort((a, b) => {
        const order: Record<string, number> = { CRITICAL: 0, HIGH: 1, MEDIUM: 2, LOW: 3 };
        return (order[a.Severity] ?? 4) - (order[b.Severity] ?? 4);
      });

    const severityColor = (s: string) => {
      switch (s) {
        case "CRITICAL": return { bg: "#da3633", fg: "#fff" };
        case "HIGH": return { bg: "#ea580c", fg: "#fff" };
        case "MEDIUM": return { bg: "#ca8a04", fg: "#fff" };
        case "LOW": return { bg: "#484f58", fg: "#fff" };
        default: return { bg: "#9ca3af", fg: "#000" };
      }
    };

    // Every value interpolated into the report comes from the Trivy
    // database or Docker metadata and must be HTML-escaped. URLs must
    // additionally be allow-listed to an http(s) scheme before becoming
    // an `href`.
    const vulnRows = vulns.map((v) => {
      const c = severityColor(v.Severity);
      const url = safeHref(v.PrimaryURL);
      const idCell = url
        ? `<a href="${escapeHtml(url)}" target="_blank" rel="noopener noreferrer">${escapeHtml(v.VulnerabilityID)}</a>`
        : escapeHtml(v.VulnerabilityID);
      return `<tr>
        <td><span class="badge" style="background:${c.bg};color:${c.fg}">${escapeHtml(v.Severity)}</span></td>
        <td>${idCell}</td>
        <td class="mono">${escapeHtml(v.PkgName)}</td>
        <td class="mono">${escapeHtml(v.InstalledVersion)}</td>
        <td class="mono ${v.FixedVersion ? "fixed" : "no-fix"}">${escapeHtml(v.FixedVersion || "\u2014")}</td>
        <td class="desc">${escapeHtml(v.Title || "\u2014")}</td>
      </tr>`;
    }).join("\n");

    const html = `<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Vulnerability Report — ${escapeHtml(imageName)}</title>
<style>
  @import url('https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500&display=swap');
  * { margin: 0; padding: 0; box-sizing: border-box; }
  body { font-family: 'Inter', -apple-system, sans-serif; background: #0a0e14; color: #e6edf3; min-height: 100vh; }
  .container { max-width: 1200px; margin: 0 auto; padding: 48px 32px; }
  .header { margin-bottom: 40px; }
  .header h1 { font-size: 28px; font-weight: 700; letter-spacing: -0.5px; margin-bottom: 8px; }
  .header h1 span { color: #58a6ff; }
  .header .meta { font-size: 13px; color: #8b949e; display: flex; gap: 20px; margin-top: 8px; }
  .header .meta span { display: flex; align-items: center; gap: 4px; }
  .summary { display: grid; grid-template-columns: repeat(5, 1fr); gap: 12px; margin-bottom: 32px; }
  .summary-card { background: rgba(255,255,255,0.03); border: 1px solid rgba(255,255,255,0.06); border-radius: 12px; padding: 20px; text-align: center; }
  .summary-card .number { font-size: 32px; font-weight: 700; letter-spacing: -1px; }
  .summary-card .label { font-size: 11px; text-transform: uppercase; letter-spacing: 1px; color: #8b949e; margin-top: 4px; }
  .summary-card.critical .number { color: #f85149; }
  .summary-card.high .number { color: #ea580c; }
  .summary-card.medium .number { color: #d97706; }
  .summary-card.low .number { color: #8b949e; }
  .summary-card.total .number { color: #e6edf3; }
  table { width: 100%; border-collapse: collapse; font-size: 13px; }
  thead { position: sticky; top: 0; }
  th { padding: 12px 14px; text-align: left; font-size: 11px; font-weight: 600; text-transform: uppercase; letter-spacing: 0.5px; color: #8b949e; background: #161b22; border-bottom: 1px solid #21262d; }
  td { padding: 10px 14px; border-bottom: 1px solid rgba(255,255,255,0.04); vertical-align: top; }
  tr:hover td { background: rgba(255,255,255,0.02); }
  .badge { display: inline-block; padding: 2px 10px; border-radius: 12px; font-size: 11px; font-weight: 600; letter-spacing: 0.3px; }
  .mono { font-family: 'JetBrains Mono', monospace; font-size: 12px; }
  .fixed { color: #3fb950; }
  .no-fix { color: #484f58; }
  .desc { color: #8b949e; max-width: 320px; }
  a { color: #58a6ff; text-decoration: none; }
  a:hover { text-decoration: underline; }
  .table-wrap { background: rgba(255,255,255,0.02); border: 1px solid rgba(255,255,255,0.06); border-radius: 12px; overflow: hidden; }
  .footer { margin-top: 40px; text-align: center; font-size: 11px; color: #484f58; padding: 20px; }
  .footer a { color: #58a6ff; }
  @media print { body { background: #fff; color: #1a1a1a; } th { background: #f0f0f0; color: #333; } td { border-color: #e0e0e0; } .badge { border: 1px solid currentColor; } .desc { color: #666; } .summary-card { border-color: #e0e0e0; } .footer { display: none; } }
</style>
</head>
<body>
<div class="container">
  <div class="header">
    <h1>Vulnerability Report — <span>${escapeHtml(imageName)}</span></h1>
    <div class="meta">
      <span>Scanned: ${escapeHtml(timestamp)}</span>
      <span>Scanner: Trivy (via Orca Desktop)</span>
      <span>${escapeHtml(String(vulns.length))} vulnerabilities found</span>
    </div>
  </div>
  <div class="summary">
    <div class="summary-card total"><div class="number">${escapeHtml(String(scan.total))}</div><div class="label">Total</div></div>
    <div class="summary-card critical"><div class="number">${escapeHtml(String(scan.critical))}</div><div class="label">Critical</div></div>
    <div class="summary-card high"><div class="number">${escapeHtml(String(scan.high))}</div><div class="label">High</div></div>
    <div class="summary-card medium"><div class="number">${escapeHtml(String(scan.medium))}</div><div class="label">Medium</div></div>
    <div class="summary-card low"><div class="number">${escapeHtml(String(scan.low))}</div><div class="label">Low</div></div>
  </div>
  <div class="table-wrap">
    <table>
      <thead><tr><th>Severity</th><th>CVE</th><th>Package</th><th>Installed</th><th>Fixed in</th><th>Title</th></tr></thead>
      <tbody>${vulnRows}</tbody>
    </table>
  </div>
  <div class="footer">Generated by <a href="https://orca-desktop.com">Orca Desktop</a> using Trivy</div>
</div>
</body>
</html>`;

    try {
      const safeName = imageName.replace(/[^a-zA-Z0-9_-]/g, "_");
      const fileName = `vulnerability-report-${safeName}.html`;
      // Trigger a browser download via an object-URL blob instead of
      // writing through the Tauri temp-file command. The Tauri command
      // deliberately refuses `.html` (opening HTML via a temp path
      // would run inline JS under the OS file handler), and the browser
      // save dialog gives the user explicit control over the
      // destination.
      const blob = new Blob([html], { type: "text/html;charset=utf-8" });
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = fileName;
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      URL.revokeObjectURL(url);
      setReportPath(fileName);
    } catch (e) {
      showToast(t("Failed to export report: {error}", { error: String(e) }), "error");
    }
  };

  const totalSize = () =>
    filtered().reduce((sum, img) => sum + img.size_bytes, 0);

  const toggleInspect = async (id: string) => {
    if (inspecting() === id) {
      setInspecting(null);
      setInspectData(null);
      setImageHistoryData([]);
      return;
    }
    setInspecting(id);
    setInspectData(null);
    setImageHistoryData([]);
    try {
      const [data, history] = await Promise.all([
        invoke("inspect_image", { id }),
        invoke("image_history", { id }).catch(() => []),
      ]);
      setInspectData(data);
      setImageHistoryData(Array.isArray(history) ? history : []);
    } catch (e) {
      logError(`Failed to inspect image: ${e}`, `Image ${id}`);
    }
  };

  return (
    <div>
      <div class="page-header">
        <h1 class="page-title">
          {t("Images")}
          <span style={{ "font-size": "13px", color: "#8b949e", "font-weight": "400", "margin-left": "8px" }}>
            {filtered().length} &middot; {formatBytes(totalSize())}
          </span>
          <LastUpdated timestamp={lastUpdated()} />
        </h1>
        <div class="page-actions">
          <input
            class="search-input"
            type="text"
            placeholder={t("Filter images...")}
            value={search()}
            onInput={(e) => setSearch(e.currentTarget.value)}
          />
          <button class="btn" onClick={() => setShowPull(true)}>
            {t("Pull")}
          </button>
          <button class="btn" onClick={() => setShowBuild(!showBuild())}>
            {t("Build")}
          </button>
          <button class="btn" onClick={() => setShowImport(!showImport())}>
            {t("Import")}
          </button>
          <button class="btn" onClick={() => setShowPruneConfirm(true)}>
            {t("Prune")}
          </button>
          <button class="btn" onClick={refresh}>
            {t("Refresh")}
          </button>
        </div>
      </div>


      {/* Build panel */}
      <Show when={showBuild()}>
        <div class="card" style={{ "margin-bottom": "16px" }}>
          <div style={{ "font-weight": "600", "margin-bottom": "12px" }}>{t("Build image")}</div>
          <div style={{ display: "flex", "flex-direction": "column", gap: "10px" }}>
            <div class="form-group">
              <label class="form-label">{t("Context path (directory with Dockerfile)")}</label>
              <input
                class="form-input"
                type="text"
                placeholder="/path/to/project"
                value={buildPath()}
                onInput={(e) => setBuildPath(e.currentTarget.value)}
              />
            </div>
            <div class="form-row">
              <div class="form-group" style={{ flex: 1 }}>
                <label class="form-label">{t("Dockerfile (optional)")}</label>
                <input
                  class="form-input"
                  type="text"
                  placeholder={DOCKERFILE}
                  value={buildDockerfile()}
                  onInput={(e) => setBuildDockerfile(e.currentTarget.value)}
                />
              </div>
              <div class="form-group" style={{ flex: 1 }}>
                <label class="form-label">{t("Tag (optional)")}</label>
                <input
                  class="form-input"
                  type="text"
                  placeholder="myapp:latest"
                  value={buildTag()}
                  onInput={(e) => setBuildTag(e.currentTarget.value)}
                />
              </div>
            </div>
            <div>
              <button
                class="btn"
                style={{ "font-size": "12px", padding: "4px 10px" }}
                onClick={() => setBuildArgs([...buildArgs(), { key: "", value: "" }])}
              >
                {t("+ Add build arg")}
              </button>
              <Show when={buildArgs().length > 0}>
                <div style={{ "margin-top": "8px" }}>
                  <Index each={buildArgs()}>
                    {(arg, i) => (
                      <div style={{ display: "flex", gap: "8px", "margin-bottom": "6px" }}>
                        <input
                          class="form-input"
                          placeholder="ARG_NAME"
                          value={arg().key}
                          onInput={(e) => {
                            const next = [...buildArgs()];
                            next[i] = { ...next[i], key: e.currentTarget.value };
                            setBuildArgs(next);
                          }}
                          style={{ flex: 1 }}
                        />
                        <input
                          class="form-input"
                          placeholder={t("value")}
                          value={arg().value}
                          onInput={(e) => {
                            const next = [...buildArgs()];
                            next[i] = { ...next[i], value: e.currentTarget.value };
                            setBuildArgs(next);
                          }}
                          style={{ flex: 1 }}
                        />
                        <button
                          class="action-icon"
                          onClick={() => setBuildArgs(buildArgs().filter((_, j) => j !== i))}
                          style={{ color: "#f85149" }}
                        >
                          {"\u00d7"}
                        </button>
                      </div>
                    )}
                  </Index>
                </div>
              </Show>
            </div>
            <div style={{ display: "flex", gap: "8px", "align-items": "center" }}>
              <button
                class="btn btn-primary"
                onClick={doBuild}
                disabled={building() || !buildPath().trim()}
              >
                {building() ? (<><Spinner size={12} />{" "}{t("Building...")}</>) : t("Build")}
              </button>
              <button class="btn" onClick={() => setShowBuild(false)}>
                {t("Cancel")}
              </button>
              <Show when={buildOutput().length > 0 && !building()}>
                <button class="btn" onClick={() => setBuildOutput([])}>
                  {t("Clear output")}
                </button>
              </Show>
            </div>
            <Show when={buildOutput().length > 0 || building()}>
              <div
                ref={buildOutputRef}
                style={{
                  background: "#0d1117",
                  border: "1px solid #21262d",
                  "border-radius": "6px",
                  padding: "12px",
                  "max-height": "400px",
                  overflow: "auto",
                  "font-family": "'JetBrains Mono NF', monospace",
                  "font-size": "12px",
                  color: "#c9d1d9",
                  "white-space": "pre-wrap",
                  "margin-top": "12px",
                }}
              >
                <For each={buildOutput()}>
                  {(line) => (
                    <div style={{
                      color: (line.includes("Error") || line.includes("error") || line.includes("ERROR"))
                        ? "#f85149"
                        : line.includes("Step ") || line.includes("Successfully")
                          ? "#58a6ff"
                          : "#c9d1d9",
                    }}>{line}</div>
                  )}
                </For>
                <Show when={building()}>
                  <div style={{ color: "#8b949e", "margin-top": "4px" }}>
                    <Spinner size={10} />{" "}{t("Building...")}
                  </div>
                </Show>
              </div>
            </Show>
          </div>
        </div>
      </Show>

      {/* Import panel */}
      <Show when={showImport()}>
        <div class="card" style={{ "margin-bottom": "16px" }}>
          <div style={{ "font-weight": "600", "margin-bottom": "12px" }}>{t("Import Image from Tar")}</div>
          <div style={{ display: "flex", "flex-direction": "column", gap: "10px" }}>
            <div class="form-group">
              <label class="form-label">{t("Path to tar file")}</label>
              <input
                class="form-input"
                type="text"
                placeholder="/path/to/image.tar"
                value={importPath()}
                onInput={(e) => setImportPath(e.currentTarget.value)}
                onKeyDown={(e) => { if (e.key === "Enter") doImport(); }}
              />
            </div>
            <div style={{ display: "flex", gap: "8px", "align-items": "center" }}>
              <button
                class="btn btn-primary"
                onClick={doImport}
                disabled={importing() || !importPath().trim()}
              >
                {importing() ? (<><Spinner size={12} />{" "}{t("Importing...")}</>) : t("Import")}
              </button>
              <button class="btn" onClick={() => setShowImport(false)}>
                {t("Cancel")}
              </button>
            </div>
          </div>
        </div>
      </Show>

      {/* Floating batch action bar */}
      <Show when={selected().size > 0 || batchDeleteProgress()}>
        <div style={{
          position: "fixed",
          bottom: "32px",
          left: "50%",
          transform: "translateX(-50%)",
          display: "flex",
          "align-items": "center",
          gap: "12px",
          padding: "10px 20px",
          background: "rgba(22, 27, 34, 0.95)",
          "backdrop-filter": "blur(12px)",
          "-webkit-backdrop-filter": "blur(12px)",
          border: "1px solid #30363d",
          "border-radius": "12px",
          "box-shadow": "0 8px 32px rgba(0, 0, 0, 0.4)",
          "z-index": "100",
          animation: "batch-bar-slide-in 0.25s ease-out",
        }}>
          <Show when={batchDeleteProgress()} fallback={
            <span style={{ "font-size": "13px", color: "#e6edf3" }}>
              {tn(selected().size, "{count} image selected", "{count} images selected")}
            </span>
          }>
            {(p) => (
              <span style={{ "font-size": "13px", color: "#e6edf3", display: "inline-flex", "align-items": "center", gap: "8px" }}>
                <Spinner size={12} /> {t("Deleting images... ({done}/{total})", { done: p().done, total: p().total })}
              </span>
            )}
          </Show>
          <button class="btn btn-sm btn-danger" onClick={batchDelete} disabled={!!batchDeleteProgress()} style={{ display: "inline-flex", "align-items": "center", gap: "6px" }}>
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"/></svg>
            {batchDeleteProgress() ? t("Deleting...") : t("Delete selected")}
          </button>
          <button class="btn btn-sm" onClick={() => setSelected(new Set())} disabled={!!batchDeleteProgress()}>
            {t("Clear")}
          </button>
        </div>
      </Show>

      <DockerUnreachable error={listError()} stale={lastUpdated() !== null} onNavigate={props.onNavigate} />

      <Show
        when={filtered().length > 0}
        fallback={
          <Show when={lastUpdated() !== null || !!listError()} fallback={
            <table class="table">
              <thead>
                <tr><th /><th>{t("Repository / Tag")}</th><th>{t("ID")}</th><th>{t("Size")}</th><th>{t("Created")}</th><th>{t("Actions")}</th></tr>
              </thead>
              <tbody>
                <SkeletonRow columns={6} />
                <SkeletonRow columns={6} />
                <SkeletonRow columns={6} />
                <SkeletonRow columns={6} />
                <SkeletonRow columns={6} />
              </tbody>
            </table>
          }>
            <div class="empty">
              <p class="empty-title">{t("No images found")}</p>
              <p>{t("Pull an image from Docker Hub using the Pull button above.")}</p>
              <div class="empty-actions">
                <button class="btn btn-primary" onClick={() => setShowPull(true)}>{t("Pull image")}</button>
              </div>
            </div>
          </Show>
        }
      >
        <table class="table">
          <thead>
            <tr>
              <th style={{ width: "36px" }}>
                <input
                  type="checkbox"
                  checked={selected().size === filtered().length && filtered().length > 0}
                  onChange={selectAll}
                  style={{ cursor: "pointer", "accent-color": "#58a6ff" }}
                />
              </th>
              <SortableHeader label={t("Repository / Tag")} field="tag" currentSort={sortField()} currentDirection={sortDir()} onSort={toggleSort} />
              <th>{t("ID")}</th>
              <SortableHeader label={t("Size")} field="size" currentSort={sortField()} currentDirection={sortDir()} onSort={toggleSort} style={{ "min-width": "90px" }} />
              <SortableHeader label={t("Created")} field="created" currentSort={sortField()} currentDirection={sortDir()} onSort={toggleSort} />
              <th style={{ "text-align": "right" }}>{t("Actions")}</th>
            </tr>
          </thead>
          <tbody>
            <For each={filtered()}>
              {(img) => (
                <>
                  <tr
                    onClick={() => toggleInspect(img.id)}
                    style={{
                      cursor: "pointer",
                      background: selected().has(img.id) ? "#1f6feb11" : undefined,
                    }}
                  >
                    <td>
                      <input
                        type="checkbox"
                        checked={selected().has(img.id)}
                        onChange={(e) => toggleSelect(img.id, e as any)}
                        onClick={(e) => e.stopPropagation()}
                        style={{ cursor: "pointer", "accent-color": "#58a6ff" }}
                      />
                    </td>
                    <td>
                      <Show
                        when={img.repo_tags.length > 0}
                        fallback={
                          <span style={{ color: "#8b949e" }}>{t("<untagged>")}</span>
                        }
                      >
                        <For each={img.repo_tags}>
                          {(tag) => (
                            <div class="mono" style={{ "line-height": "1.6", display: "flex", "align-items": "center", gap: "4px" }}>
                              {tag}
                              <CopyButton text={tag} label={t("Copy image tag")} />
                            </div>
                          )}
                        </For>
                      </Show>
                    </td>
                    <td class="mono" style={{ color: "#8b949e" }}>
                      <span style={{ display: "inline-flex", "align-items": "center", gap: "4px" }}>
                        {shortId(img.id)}
                        <CopyButton text={img.id} label={t("Copy image ID")} />
                      </span>
                    </td>
                    <td>{formatBytes(img.size_bytes)}</td>
                    <td style={{ color: "#8b949e" }}>
                      {formatTimestamp(img.created_at)}
                    </td>
                    <td style={{ "text-align": "right" }}>
                      <div class="action-icons" style={{ "justify-content": "flex-end" }}>
                        <Show when={img.repo_tags.length > 0}>
                          <button
                            class="action-icon action-icon-start"
                            title={t("Run container from this image")}
                            onClick={(e) => { e.stopPropagation(); setRunImage(img.repo_tags[0]); }}
                          >▶</button>
                        </Show>
                        <button
                          class="action-icon"
                          title={t("Tag image")}
                          onClick={(e) => {
                            e.stopPropagation();
                            setTagSource(img.id);
                            setTagSourceLabel(img.repo_tags[0] || img.id.slice(0, 12));
                            setTagRepo("");
                            setTagValue(LATEST);
                            setShowTagDialog(true);
                          }}
                        ><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20.59 13.41l-7.17 7.17a2 2 0 01-2.83 0L2 12V2h10l8.59 8.59a2 2 0 010 2.82z"/><line x1="7" y1="7" x2="7.01" y2="7"/></svg></button>
                        <button
                          class="action-icon"
                          title={t("Save to tar")}
                          onClick={(e) => {
                            e.stopPropagation();
                            setSaveTarImageId(img.id);
                            setSaveTarImageLabel(img.repo_tags[0] || img.id.slice(0, 12));
                            setSaveTarPath("");
                            setShowSaveTar(true);
                          }}
                        ><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 01-2 2H5a2 2 0 01-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg></button>
                        <Show
                          when={deletingImageId() === img.id}
                          fallback={
                            <button
                              class="action-icon action-icon-delete"
                              title={t("Remove image")}
                              disabled={deletingImageId() !== null}
                              onClick={(e) => removeImage(img.id, img.repo_tags[0] || img.id, e)}
                            ><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="3 6 5 6 21 6"/><path d="M19 6v14a2 2 0 01-2 2H7a2 2 0 01-2-2V6m3 0V4a2 2 0 012-2h4a2 2 0 012 2v2"/></svg></button>
                          }
                        >
                          <span title={t("Removing image...")} style={{ display: "inline-flex", "align-items": "center", "justify-content": "center", width: "28px", height: "28px" }}>
                            <Spinner size={12} />
                          </span>
                        </Show>
                      </div>
                    </td>
                  </tr>
                  <Show when={inspecting() === img.id}>
                    <tr>
                      <td colspan="6" style={{ padding: 0 }}>
                        <div class="detail-body" style={{ overflow: "hidden", "max-width": "100%", "word-break": "break-all" }}>
                          <Show
                            when={inspectData()}
                            fallback={
                              <span style={{ color: "#8b949e" }}><Spinner size={12} />{" "}{t("Loading image details...")}</span>
                            }
                          >
                            {(data) => {
                              const d = data();
                              const tags = d?.repo_tags || d?.RepoTags || img.repo_tags || [];
                              const imageId = d?.id || d?.Id || img.id;
                              const created = d?.created_at || d?.Created || img.created_at;
                              // Use the list API's Size — it matches the row
                              // header and `docker image ls`. The inspect
                              // endpoint's Size has different semantics
                              // (v1.44+: only bytes unique to this image),
                              // which confusingly differs from the row.
                              const size = img.size_bytes;
                              // Show the same layer count the "View Layers"
                              // dialog opens into (history length). RootFS
                              // diff count differs because history entries
                              // include zero-size steps like ENV / LABEL.
                              const layerCount = imageHistoryData().length;
                              return (<>
                                <div class="card-grid">
                                  <div class="card-label">{t("Image ID")}</div>
                                  <div class="card-value mono" style={{ "font-size": "11px", display: "flex", "align-items": "center", gap: "6px" }}>
                                    {imageId}
                                    <CopyButton text={imageId} label={t("Copy image ID")} />
                                  </div>

                                  <div class="card-label">{t("Tags")}</div>
                                  <div class="card-value">
                                    <Show when={tags.length > 0} fallback={<span style={{ color: "#8b949e" }}>{t("None")}</span>}>
                                      <For each={tags}>
                                        {(tag: string) => (
                                          <div class="mono" style={{ "line-height": "1.6", display: "flex", "align-items": "center", gap: "4px" }}>
                                            {tag}
                                            <CopyButton text={tag} label={t("Copy tag")} />
                                          </div>
                                        )}
                                      </For>
                                    </Show>
                                  </div>

                                  <div class="card-label">{t("Size")}</div>
                                  <div class="card-value">{formatBytes(typeof size === "number" ? size : 0)}</div>

                                  <div class="card-label">{t("Created")}</div>
                                  <div class="card-value">{formatTimestamp(created)}</div>

                                  <div class="card-label">{t("Layers")}</div>
                                  <div class="card-value" style={{ display: "flex", "align-items": "center", gap: "8px", "flex-wrap": "wrap" }}>
                                    <span>{tn(layerCount, "{count} layer", "{count} layers")}</span>
                                    <Show when={layerCount > 0}>
                                      <button class="btn btn-sm" style={{ "font-size": "11px", padding: "1px 8px" }}
                                        onClick={(e) => { e.stopPropagation(); setLayersDialogImage(img); }}>
                                        {t("View layers")}
                                      </button>
                                    </Show>
                                  </div>
                                </div>

                                <div style={{ "margin-top": "12px", display: "flex", gap: "8px", "align-items": "center", "flex-wrap": "wrap" }}>
                                  <button class="btn btn-sm" onClick={(e) => { e.stopPropagation(); openFileBrowser(img.id); }}>
                                    {t("Browse files")}
                                  </button>
                                  <button
                                    class="btn btn-sm"
                                    disabled={scanning() && scanImageId() === img.id}
                                    onClick={(e) => { e.stopPropagation(); doScanImage(img.id); }}
                                  >
                                    {scanning() && scanImageId() === img.id
                                      ? (<><Spinner size={12} />{" "}{t("Scanning...")}</>)
                                      : t("Scan for vulnerabilities")}
                                  </button>
                                </div>
                                <Show when={scanImageId() === img.id && scanResult()}>
                                  <div style={{ "margin-top": "12px" }}>
                                    {/* Scan error */}
                                    <Show when={scanResult()!.error}>
                                      <div style={{
                                        padding: "10px 14px",
                                        background: "rgba(248, 81, 73, 0.08)",
                                        border: "1px solid rgba(248, 81, 73, 0.2)",
                                        "border-radius": "8px",
                                        color: "#f85149",
                                        "font-size": "12px",
                                        "white-space": "pre-wrap",
                                        "word-break": "break-word",
                                        "line-height": "1.5",
                                        "max-height": "200px",
                                        overflow: "auto",
                                      }}>
                                        {scanResult()!.error}
                                      </div>
                                    </Show>
                                    <Show when={!scanResult()!.error}>
                                    <Show
                                      when={scanResult()!.total > 0}
                                      fallback={
                                        <div style={{
                                          padding: "8px 12px",
                                          background: "#0d1117",
                                          border: "1px solid #238636",
                                          "border-radius": "6px",
                                          color: "#3fb950",
                                          "font-size": "13px",
                                          "font-weight": "500",
                                        }}>
                                          {t("No vulnerabilities found")}
                                        </div>
                                      }
                                    >
                                      <div style={{
                                        display: "flex",
                                        gap: "8px",
                                        "align-items": "center",
                                        "flex-wrap": "wrap",
                                      }}>
                                        <span style={{ "font-size": "13px", color: "#8b949e", "margin-right": "4px" }}>
                                          {tn(scanResult()!.total, "{count} vulnerability:", "{count} vulnerabilities:")}
                                        </span>
                                        <Show when={scanResult()!.critical > 0}>
                                          <span style={{
                                            background: "#da3633",
                                            color: "#fff",
                                            padding: "2px 8px",
                                            "border-radius": "10px",
                                            "font-size": "12px",
                                            "font-weight": "600",
                                          }}>
                                            {tn(scanResult()!.critical, "{count} Critical", "{count} Critical")}
                                          </span>
                                        </Show>
                                        <Show when={scanResult()!.high > 0}>
                                          <span style={{
                                            background: "#ea580c",
                                            color: "#fff",
                                            padding: "2px 8px",
                                            "border-radius": "10px",
                                            "font-size": "12px",
                                            "font-weight": "600",
                                          }}>
                                            {tn(scanResult()!.high, "{count} High", "{count} High")}
                                          </span>
                                        </Show>
                                        <Show when={scanResult()!.medium > 0}>
                                          <span style={{
                                            background: "#ca8a04",
                                            color: "#fff",
                                            padding: "2px 8px",
                                            "border-radius": "10px",
                                            "font-size": "12px",
                                            "font-weight": "600",
                                          }}>
                                            {tn(scanResult()!.medium, "{count} Medium", "{count} Medium")}
                                          </span>
                                        </Show>
                                        <Show when={scanResult()!.low > 0}>
                                          <span style={{
                                            background: "#484f58",
                                            color: "#e6edf3",
                                            padding: "2px 8px",
                                            "border-radius": "10px",
                                            "font-size": "12px",
                                            "font-weight": "600",
                                          }}>
                                            {tn(scanResult()!.low, "{count} Low", "{count} Low")}
                                          </span>
                                        </Show>
                                        <button
                                          class="btn btn-sm"
                                          style={{ "margin-left": "auto" }}
                                          onClick={(e) => { e.stopPropagation(); exportScanReport(img, scanResult()!); }}
                                        >
                                          {t("Export report")}
                                        </button>
                                      </div>
                                      {/* Detailed vulnerability report */}
                                      <Show when={scanResult()!.results}>
                                        <div style={{
                                          "margin-top": "12px",
                                          "max-height": "400px",
                                          overflow: "auto",
                                          border: "1px solid rgba(255,255,255,0.06)",
                                          "border-radius": "8px",
                                        }}>
                                          <table class="table" style={{ "font-size": "12px", margin: 0 }}>
                                            <thead>
                                              <tr>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("Severity")}</th>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("CVE")}</th>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("Package")}</th>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("Installed")}</th>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("Fixed in")}</th>
                                                <th style={{ position: "sticky", top: 0, background: "#161b22", "z-index": 1 }}>{t("Title")}</th>
                                              </tr>
                                            </thead>
                                            <tbody>
                                              <For each={
                                                scanResult()!.results!
                                                  .flatMap((r) => (r.Vulnerabilities || []).map((v) => ({ ...v, _target: r.Target })))
                                                  .sort((a, b) => {
                                                    const order: Record<string, number> = { CRITICAL: 0, HIGH: 1, MEDIUM: 2, LOW: 3 };
                                                    return (order[a.Severity] ?? 4) - (order[b.Severity] ?? 4);
                                                  })
                                              }>
                                                {(vuln) => (
                                                  <tr>
                                                    <td>
                                                      <span style={{
                                                        display: "inline-block",
                                                        padding: "1px 6px",
                                                        "border-radius": "4px",
                                                        "font-size": "11px",
                                                        "font-weight": "600",
                                                        color: "#fff",
                                                        background: vuln.Severity === "CRITICAL" ? "#da3633"
                                                          : vuln.Severity === "HIGH" ? "#ea580c"
                                                          : vuln.Severity === "MEDIUM" ? "#ca8a04"
                                                          : "#484f58",
                                                      }}>
                                                        {vuln.Severity}
                                                      </span>
                                                    </td>
                                                    <td>
                                                      <Show when={safeHref(vuln.PrimaryURL)} fallback={
                                                        <span class="mono">{vuln.VulnerabilityID}</span>
                                                      }>
                                                        <a
                                                          href={safeHref(vuln.PrimaryURL)}
                                                          target="_blank"
                                                          rel="noopener noreferrer"
                                                          onClick={(e) => e.stopPropagation()}
                                                          style={{ color: "#58a6ff" }}
                                                        >
                                                          {vuln.VulnerabilityID}
                                                        </a>
                                                      </Show>
                                                    </td>
                                                    <td class="mono" style={{ color: "#e6edf3" }}>{vuln.PkgName}</td>
                                                    <td class="mono" style={{ color: "#8b949e" }}>{vuln.InstalledVersion}</td>
                                                    <td class="mono" style={{ color: vuln.FixedVersion ? "#3fb950" : "#484f58" }}>
                                                      {vuln.FixedVersion || "—"}
                                                    </td>
                                                    <td style={{ color: "#8b949e", "max-width": "300px", overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap" }}
                                                      title={vuln.Title || vuln.Description || ""}
                                                    >
                                                      {vuln.Title || "—"}
                                                    </td>
                                                  </tr>
                                                )}
                                              </For>
                                            </tbody>
                                          </table>
                                        </div>
                                      </Show>
                                    </Show>
                                    </Show>
                                  </div>
                                </Show>
                              </>);
                            }}
                          </Show>
                        </div>
                      </td>
                    </tr>
                  </Show>
                </>
              )}
            </For>
          </tbody>
        </table>
      </Show>

      <Show when={runImage()}>
        <RunContainerDialog
          initialImage={runImage()!}
          onClose={() => setRunImage(null)}
          onCreated={(id) => { refresh(); if (id) props.onNavigate?.(`container:${id}`); }}
        />
      </Show>

      {/* Tag Image Dialog */}
      <Show when={showTagDialog()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay") && !tagging()) setShowTagDialog(false); (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ "max-width": "500px" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Tag image")}</span>
              <button class="modal-close" onClick={() => { if (!tagging()) setShowTagDialog(false); }}>{"\u00d7"}</button>
            </div>
            <div class="modal-body">
              <div style={{ "margin-bottom": "14px", color: "#8b949e", "font-size": "13px" }}>
                <T text="Source: {image}" image={<span class="mono" style={{ color: "#e6edf3" }}>{tagSourceLabel()}</span>} />
              </div>
              <div class="form-group" style={{ "margin-bottom": "12px" }}>
                <label class="form-label">{t("Repository")}</label>
                <input
                  class="form-input"
                  type="text"
                  placeholder="myregistry.com/myapp"
                  value={tagRepo()}
                  onInput={(e) => setTagRepo(e.currentTarget.value)}
                />
              </div>
              <div class="form-group">
                <label class="form-label">{t("Tag")}</label>
                <input
                  class="form-input"
                  type="text"
                  placeholder={LATEST}
                  value={tagValue()}
                  onInput={(e) => setTagValue(e.currentTarget.value)}
                />
              </div>
            </div>
            <div class="modal-footer">
              <button class="btn" onClick={() => { if (!tagging()) setShowTagDialog(false); }} disabled={tagging()}>{t("Cancel")}</button>
              <button
                class="btn btn-primary"
                disabled={tagging() || !tagRepo().trim()}
                onClick={async () => {
                  setTagging(true);
                  try {
                    await invoke("tag_image", {
                      source: tagSource(),
                      repo: tagRepo().trim(),
                      tag: tagValue().trim() || LATEST,
                    });
                    showToast(t("Image tagged successfully"), "success");
                    setShowTagDialog(false);
                    await refresh();
                  } catch (e) {
                    showToast(t("Tag failed: {error}", { error: String(e) }), "error");
                  }
                  setTagging(false);
                }}
              >
                {tagging() ? (<><Spinner size={12} />{" "}{t("Tagging...")}</>) : t("Tag")}
              </button>
            </div>
          </div>
        </div>
      </Show>

      {/* Save Image to Tar Dialog */}
      <Show when={showSaveTar()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay") && !savingTar()) setShowSaveTar(false); (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ "max-width": "500px" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Save Image to Tar")}</span>
              <button class="modal-close" onClick={() => { if (!savingTar()) setShowSaveTar(false); }}>{"\u00d7"}</button>
            </div>
            <div class="modal-body">
              <div style={{ "margin-bottom": "14px", color: "#8b949e", "font-size": "13px" }}>
                <T text="Image: {image}" image={<span class="mono" style={{ color: "#e6edf3" }}>{saveTarImageLabel()}</span>} />
              </div>
              <div class="form-group">
                <label class="form-label">{t("Save path")}</label>
                <input
                  class="form-input"
                  type="text"
                  placeholder="/path/to/image.tar"
                  value={saveTarPath()}
                  onInput={(e) => setSaveTarPath(e.currentTarget.value)}
                  onKeyDown={(e) => { if (e.key === "Enter") doSaveTar(); }}
                  disabled={savingTar()}
                />
              </div>
            </div>
            <div class="modal-footer">
              <button class="btn" onClick={() => { if (!savingTar()) setShowSaveTar(false); }} disabled={savingTar()}>{t("Cancel")}</button>
              <button
                class="btn btn-primary"
                disabled={savingTar() || !saveTarPath().trim()}
                onClick={doSaveTar}
              >
                {savingTar() ? (<><Spinner size={12} />{" "}{t("Saving...")}</>) : t("Save")}
              </button>
            </div>
          </div>
        </div>
      </Show>

      {/* Prune Confirmation Dialog */}
      <Show when={showPruneConfirm()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay") && !pruning()) setShowPruneConfirm(false); (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ "max-width": "460px" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Prune unused images")}</span>
              <button class="modal-close" onClick={() => setShowPruneConfirm(false)}>{"\u00d7"}</button>
            </div>
            <div class="modal-body">
              <p style={{ "margin-bottom": "12px", "line-height": "1.5" }}>
                {t("This will remove all images that are not referenced by any container.")}
              </p>
              <p style={{ "font-size": "13px", color: "#8b949e", "line-height": "1.5" }}>
                {t("Dangling images (untagged layers) and unused images will be deleted. Images in use by running or stopped containers are kept. This action cannot be undone.")}
              </p>
            </div>
            <div class="modal-footer">
              <button class="btn" onClick={() => setShowPruneConfirm(false)} disabled={pruning()}>{t("Cancel")}</button>
              <button class="btn" style={{ background: "#da3633", color: "#fff" }} onClick={pruneUnused} disabled={pruning()}>
                {pruning() ? t("Pruning...") : t("Prune images")}
              </button>
            </div>
          </div>
        </div>
      </Show>

      {/* Pull Image Dialog */}
      <Show when={showPull()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay")) { setShowPull(false); setPulling(false); setPullStatus(""); } (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ width: "700px", "max-width": "90vw", "min-height": "500px", display: "flex", "flex-direction": "column" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Pull image")}</span>
              <button class="modal-close" onClick={() => { setShowPull(false); setPulling(false); setPullStatus(""); }}>{"\u00d7"}</button>
            </div>
            <div class="modal-body">
              <div style={{ position: "relative" }}>
                <div style={{ position: "relative" }}>
                  <svg
                    style={{
                      position: "absolute", left: "10px", top: "50%", transform: "translateY(-50%)",
                      width: "14px", height: "14px", color: "#8b949e", "pointer-events": "none",
                    }}
                    viewBox="0 0 16 16" fill="currentColor"
                  >
                    <path fill-rule="evenodd" d="M11.5 7a4.5 4.5 0 11-9 0 4.5 4.5 0 019 0zm-.82 4.74a6 6 0 111.06-1.06l3.04 3.04a.75.75 0 11-1.06 1.06l-3.04-3.04z" />
                  </svg>
                  <input
                    ref={(el) => { pullInputRef = el; setTimeout(() => el.focus(), 50); }}
                    class="pull-input"
                    type="text"
                    placeholder={t("Search Docker Hub and pull an image (e.g. nginx, postgres:16)")}
                    value={pullRef()}
                    onInput={(e) => onPullInput(e.currentTarget.value)}
                    onKeyDown={handlePullKeyDown}
                    onFocus={() => { if (searchResults().length > 0) setShowSearchDropdown(true); }}
                    disabled={pulling()}
                    style={{ "padding-left": "32px", width: "100%", "box-sizing": "border-box" }}
                  />
                </div>
                <Show when={showSearchDropdown()}>
                  <div style={{
                    background: "#161b22", border: "1px solid #30363d", "border-radius": "8px",
                    "max-height": "360px", "overflow-y": "auto", "margin-top": "8px",
                  }}>
                    <Show when={searching()}>
                      <div style={{ padding: "10px 14px", color: "#8b949e", "font-size": "13px" }}>
                        <Spinner size={12} />{" "}{t("Searching...")}
                      </div>
                    </Show>
                    <Show when={!searching() && searchResults().length === 0 && pullRef().trim().length >= 2}>
                      <div style={{ padding: "10px 14px", color: "#8b949e", "font-size": "13px" }}>
                        {t("No results found")}
                      </div>
                    </Show>
                    <For each={searchResults()}>
                      {(result, i) => (
                        <div
                          style={{
                            padding: "8px 14px", cursor: "pointer", "border-bottom": "1px solid #21262d",
                            display: "flex", "align-items": "center", gap: "8px",
                            background: i() === selectedResultIndex() ? "rgba(31, 111, 235, 0.12)" : "transparent",
                            "border-left": i() === selectedResultIndex() ? "2px solid #58a6ff" : "2px solid transparent",
                          }}
                          onMouseDown={() => { selectSearchResult(result.name); doPull(result.name); }}
                          onMouseEnter={() => setSelectedResultIndex(i())}
                        >
                          <div style={{ flex: 1, "min-width": 0 }}>
                            <div style={{ display: "flex", "align-items": "center", gap: "6px" }}>
                              <span class="mono" style={{ "font-weight": "600", "font-size": "13px", color: i() === selectedResultIndex() ? "#58a6ff" : "#e6edf3" }}>
                                {result.name}
                              </span>
                              <Show when={result.official}>
                                <span style={{
                                  background: "#1f6feb", color: "#fff", "font-size": "10px",
                                  padding: "1px 6px", "border-radius": "4px", "font-weight": "600",
                                }}>
                                  {t("OFFICIAL")}
                                </span>
                              </Show>
                            </div>
                            <div style={{
                              color: "#8b949e", "font-size": "12px",
                              "white-space": "nowrap", overflow: "hidden", "text-overflow": "ellipsis",
                            }}>
                              {result.description || t("No description")}
                            </div>
                          </div>
                          <div style={{ display: "flex", gap: "12px", "font-size": "11px", color: "#8b949e", "flex-shrink": 0 }}>
                            <Show when={result.pulls}>
                              <span title={t("Downloads")}>{result.pulls}</span>
                            </Show>
                            <span title={t("Stars")}>{"\u2605"} {result.stars}</span>
                          </div>
                        </div>
                      )}
                    </For>
                  </div>
                </Show>
              </div>
              <Show when={showAuth()}>
                <div style={{ display: "flex", gap: "8px", "margin-top": "12px" }}>
                  <input
                    class="form-input"
                    type="text"
                    placeholder={t("Username")}
                    value={authUsername()}
                    onInput={(e) => setAuthUsername(e.currentTarget.value)}
                    style={{ flex: 1 }}
                  />
                  <input
                    class="form-input"
                    type="password"
                    placeholder={t("Password")}
                    value={authPassword()}
                    onInput={(e) => setAuthPassword(e.currentTarget.value)}
                    style={{ flex: 1 }}
                  />
                </div>
              </Show>
              <Show when={pulling()}>
                <div style={{ "margin-top": "12px" }}>
                  <div style={{ display: "flex", "align-items": "center", gap: "8px", "margin-bottom": "8px" }}>
                    <Spinner size={12} />
                    <span style={{ "font-size": "13px", color: "#e6edf3" }}>{pullStatus()}</span>
                  </div>
                  <Show when={Object.keys(pullLayers()).length > 0}>
                    <div style={{
                      background: "#0d1117", "border-radius": "8px", padding: "10px 12px",
                      "max-height": "200px", "overflow-y": "auto", "font-size": "11px",
                    }}>
                      <For each={Object.entries(pullLayers()).filter(([id]) => id.length > 0)}>
                        {([layerId, info]) => {
                          const pct = () => (info as any).total > 0 ? Math.round(((info as any).current / (info as any).total) * 100) : 0;
                          const isDone = () => (info as any).status === "Pull complete" || (info as any).status === "Already exists";
                          return (
                            <div style={{ display: "flex", "align-items": "center", gap: "8px", "margin-bottom": "4px" }}>
                              <span class="mono" style={{ color: "#6e7681", width: "80px", "flex-shrink": "0" }}>{layerId.slice(0, 12)}</span>
                              <div style={{ flex: "1", height: "6px", background: "#21262d", "border-radius": "3px", overflow: "hidden" }}>
                                <div style={{
                                  height: "100%",
                                  width: isDone() ? "100%" : `${pct()}%`,
                                  background: isDone() ? "#3fb950" : "#58a6ff",
                                  "border-radius": "3px",
                                  transition: "width 0.3s ease",
                                }} />
                              </div>
                              <span style={{
                                "font-size": "10px", width: "70px", "text-align": "right", "flex-shrink": "0",
                                color: isDone() ? "#3fb950" : "#8b949e",
                              }}>
                                {isDone() ? (info as any).status : (info as any).total > 0 ? `${formatBytes((info as any).current)}/${formatBytes((info as any).total)}` : (info as any).status}
                              </span>
                            </div>
                          );
                        }}
                      </For>
                    </div>
                  </Show>
                </div>
              </Show>
            </div>
            <div class="modal-footer">
              <button
                class="btn"
                onClick={() => setShowAuth(!showAuth())}
                style={{ "margin-right": "auto" }}
              >
                {showAuth() ? `${t("Auth")} \u25B2` : `${t("Auth")} \u25BC`}
              </button>
              <button class="btn" onClick={() => { setShowPull(false); setPulling(false); setPullStatus(""); }}>{pulling() ? t("Close") : t("Cancel")}</button>
              <button
                class="btn btn-primary"
                onClick={() => doPull()}
                disabled={pulling() || !pullRef().trim()}
              >
                {pulling() ? (<><Spinner size={12} />{" "}{t("Pulling...")}</>) : t("Pull")}
              </button>
            </div>
          </div>
        </div>
      </Show>

      {/* Image File Browser Dialog */}
      <Show when={fileBrowserImage()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = (e.target as HTMLElement).classList.contains("modal-overlay"); }}
          onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && (e.target as HTMLElement).classList.contains("modal-overlay")) closeFileBrowser(); (e.currentTarget as any).__mdOverlay = false; }}
        >
          <div class="modal-dialog" style={{ width: "900px", "max-width": "90vw", height: "70vh", display: "flex", "flex-direction": "column" }}>
            <div class="modal-header">
              <span class="modal-title">
                {t("Files — {image}", { image: images().find((i) => i.id === fileBrowserImage())?.repo_tags?.[0] || fileBrowserImage()?.slice(0, 12) })}
              </span>
              <button class="modal-close" onClick={closeFileBrowser}>{"\u00d7"}</button>
            </div>

            {/* Breadcrumb */}
            <div style={{ padding: "8px 16px", background: "#161b22", "border-bottom": "1px solid #21262d", "font-size": "12px", display: "flex", "align-items": "center", gap: "2px", "flex-wrap": "wrap" }}>
              <button
                style={{ background: "none", border: "none", color: fileBrowserPath() === "/" || fileBrowserPath() === "" ? "#e6edf3" : "#58a6ff", cursor: "pointer", padding: "2px 6px", "font-size": "12px", "border-radius": "4px" }}
                onClick={() => { const id = fileBrowserImage(); if (id) fetchImageFiles(id, "/"); }}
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
                          onClick={() => f.is_dir ? navigateToDir(f.name) : readImageFile(f.name)}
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
        </div>
      </Show>

      {/* Report downloaded dialog */}
      <Show when={reportPath()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdTarget = e.target; }}
          onClick={(e) => { if ((e.currentTarget as any).__mdTarget === e.target && (e.target as HTMLElement).classList.contains("modal-overlay")) setReportPath(null); }}>
          <div class="modal-dialog" style={{ "max-width": "520px" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Report downloaded")}</span>
              <button class="modal-close" onClick={() => setReportPath(null)}>{"\u00d7"}</button>
            </div>
            <div class="modal-body" style={{ "text-align": "center", padding: "24px" }}>
              <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="#3fb950" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" style={{ "margin-bottom": "16px" }}>
                <path d="M22 11.08V12a10 10 0 1 1-5.93-9.14"/>
                <polyline points="22 4 12 14.01 9 11.01"/>
              </svg>
              <div style={{ "font-size": "15px", "font-weight": "600", "margin-bottom": "8px" }}>
                {t("Vulnerability report saved")}
              </div>
              <div class="mono" style={{
                "font-size": "11px", color: "#8b949e",
                background: "#161b22", padding: "8px 12px", "border-radius": "6px",
                "word-break": "break-all", "margin-bottom": "20px",
              }}>
                {reportPath()}
              </div>
              <div style={{ display: "flex", gap: "8px", "justify-content": "center" }}>
                <button class="btn btn-primary" onClick={() => setReportPath(null)}>{t("Close")}</button>
              </div>
            </div>
          </div>
        </div>
      </Show>
      {/* Layers Dialog */}
      <Show when={layersDialogImage()}>
        <div class="modal-overlay"
          onMouseDown={(e) => { (e.currentTarget as any).__mdTarget = e.target; }}
          onClick={(e) => { if ((e.currentTarget as any).__mdTarget === e.target && (e.target as HTMLElement).classList.contains("modal-overlay")) setLayersDialogImage(null); }}>
          <div class="modal-dialog" style={{ "max-width": "800px", "max-height": "80vh", display: "flex", "flex-direction": "column" }}>
            <div class="modal-header">
              <span class="modal-title">{t("Image Layers — {image}", { image: layersDialogImage()?.repo_tags?.[0] || shortId(layersDialogImage()?.id) })}</span>
              <button class="modal-close" onClick={() => setLayersDialogImage(null)}>&times;</button>
            </div>
            <div style={{ padding: "16px", overflow: "auto", flex: "1" }}>
              {(() => {
                const history = imageHistoryData();
                const historyItems = [...history].reverse();
                const maxSize = Math.max(...historyItems.map((h: any) => h.Size || h.size || 0), 1);
                const totalSize = historyItems.reduce((sum: number, h: any) => sum + (h.Size || h.size || 0), 0);

                const parseInstruction = (createdBy: string) => {
                  if (!createdBy) return t("unknown");
                  const nopMatch = createdBy.match(/#\(nop\)\s+(.+)/);
                  if (nopMatch) return nopMatch[1].trim();
                  const shMatch = createdBy.match(/\/bin\/sh\s+-c\s+(.+)/);
                  if (shMatch) return `RUN ${shMatch[1].trim()}`;
                  if (/^(RUN|COPY|ADD|CMD|ENTRYPOINT|ENV|EXPOSE|WORKDIR|LABEL|ARG|FROM)\s/.test(createdBy)) return createdBy;
                  return createdBy;
                };

                return (
                  <>
                    <div style={{ "font-size": "12px", color: "#8b949e", "margin-bottom": "12px" }}>
                      {tn(historyItems.length, "{count} layer — Total: {size}", "{count} layers — Total: {size}", { size: formatBytes(totalSize) })}
                    </div>
                    <Index each={historyItems}>
                      {(itemAccessor: () => any, index: number) => {
                        const item = untrack(itemAccessor);
                        const layerSize = item.Size || item.size || 0;
                        const createdBy = item.CreatedBy || item.created_by || "";
                        const instruction = parseInstruction(createdBy);
                        const isBaseLayer = index < Math.max(1, historyItems.length - 4) && layerSize > 0;
                        const barWidth = maxSize > 0 ? Math.max(2, (layerSize / maxSize) * 100) : 2;
                        const barColor = isBaseLayer ? "#30363d" : "#1f6feb";
                        const borderColor = isBaseLayer ? "#484f58" : "#58a6ff";

                        return (
                          <div style={{
                            position: "relative",
                            "margin-bottom": "4px",
                            "border-left": `4px solid ${borderColor}`,
                            "border-radius": "0 4px 4px 0",
                            overflow: "hidden",
                            "min-height": "28px",
                          }}>
                            <div style={{
                              position: "absolute", top: 0, left: 0, height: "100%",
                              width: `${barWidth}%`, background: barColor, opacity: "0.15",
                              "border-radius": "0 4px 4px 0",
                            }} />
                            <div style={{
                              position: "relative", display: "flex", "align-items": "center",
                              "justify-content": "space-between", padding: "4px 10px", gap: "12px",
                            }}>
                              <span style={{
                                "font-family": "'JetBrains Mono NF', monospace", "font-size": "11px",
                                color: isBaseLayer ? "#8b949e" : "#c9d1d9",
                                overflow: "hidden", "text-overflow": "ellipsis", "white-space": "nowrap",
                                flex: "1", "min-width": "0",
                              }} title={createdBy}>
                                {instruction}
                              </span>
                              <span style={{
                                "font-family": "'JetBrains Mono NF', monospace", "font-size": "11px",
                                color: layerSize > 0 ? (isBaseLayer ? "#8b949e" : "#58a6ff") : "#484f58",
                                "white-space": "nowrap",
                              }}>
                                {layerSize > 0 ? formatBytes(layerSize) : "0 B"}
                              </span>
                            </div>
                          </div>
                        );
                      }}
                    </Index>
                  </>
                );
              })()}
            </div>
          </div>
        </div>
      </Show>
    </div>
  );
}
