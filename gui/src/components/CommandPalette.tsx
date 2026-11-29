// ⌘K: find anything (stacks, containers, images, projects, URLs) and run
// actions. Typing searches everything; with no query it shows the actions.

import { iconForImage, iconSrc, stackIcon } from "../lib/icons";
import { createSignal, createEffect, onMount, onCleanup, For, Show, createMemo, createResource } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { open as shellOpen } from "@tauri-apps/plugin-shell";
import { showToast } from "./Toast";
import { confirmDanger } from "./ConfirmDialog";
import { containersStore, imagesStore, stacksStore } from "../lib/dockerStore";
import { devApi } from "../lib/dev";
import { openFolderDialog } from "../lib/openFolder";
import { requestIntent } from "../lib/pageIntent";
import { openContainerOn } from "../lib/containerTab";
import type { GatewayRoute } from "../lib/types";
import { t, tn, msg } from "../lib/i18n";
import T from "./T";

interface Command {
  id: string;
  name: string;
  /** `name` is English text marked with msg(), shown and searched through t(). */
  translated?: boolean;
  /** Shown dimmed after the name: a path, image, state. */
  hint?: string;
  icon: string;
  /** An app icon shown instead of `icon`. */
  img?: string | null;
  category: string;
  shortcut?: string;
  action: () => void;
}

interface CommandPaletteProps {
  onClose: () => void;
  onNavigate: (page: string) => void;
  onOpenComposeWizard?: () => void;
  onShowShortcuts?: () => void;
}

const mod = navigator.platform.includes("Mac") ? "⌘" : "Ctrl+";

/** 3: starts with the query, 2: a word starts with it, 1: contains it, 0.5: fuzzy, 0: no match. */
function score(text: string, q: string): number {
  const lower = text.toLowerCase();
  if (lower.startsWith(q)) return 3;
  if (lower.split(/[\s\-_/.:]+/).some((w) => w.startsWith(q))) return 2;
  if (lower.includes(q)) return 1;
  let i = 0;
  for (const ch of lower) if (ch === q[i]) i++;
  return i === q.length ? 0.5 : 0;
}

export default function CommandPalette(props: CommandPaletteProps) {
  const [query, setQuery] = createSignal("");
  const [selectedIndex, setSelectedIndex] = createSignal(0);
  let inputRef: HTMLInputElement | undefined;

  const containers = containersStore.use().list;
  const stacks = stacksStore.use().list;
  const images = imagesStore.use().list;
  const [projects] = createResource(() => devApi.listProjects().catch(() => []));
  const [routes] = createResource(() => invoke<GatewayRoute[]>("gateway_list_routes").catch(() => [] as GatewayRoute[]));

  const run = (fn: () => void) => () => { props.onClose(); fn(); };
  const go = (target: string) => run(() => props.onNavigate(target));
  const intent = (page: string, action: string) => run(() => { requestIntent(page, action); props.onNavigate(page); });

  const actions: Command[] = [
    { id: "open-folder", name: msg("Open a project folder…"), translated: true, icon: "▤", category: msg("Actions"), action: run(() => openFolderDialog()) },
    { id: "add-project", name: msg("Add a git repository for worktrees"), translated: true, icon: "⑂", category: msg("Actions"), action: go("projects") },
    { id: "run", name: msg("Run a container…"), translated: true, icon: "▶", category: msg("Actions"), action: intent("containers", "run") },
    { id: "pull", name: msg("Pull an image…"), translated: true, icon: "⤓", category: msg("Actions"), action: go("images:pull") },
    { id: "build", name: msg("Build an image…"), translated: true, icon: "⚒", category: msg("Actions"), action: intent("images", "build") },
    { id: "add-route", name: msg("Add a gateway route…"), translated: true, icon: "+", category: msg("Actions"), action: intent("gateway", "add-route") },
    { id: "new-stack", name: msg("Create a stack from scratch…"), translated: true, icon: "☰", category: msg("Actions"), action: run(() => props.onOpenComposeWizard?.()) },
    { id: "connect-ai", name: msg("Connect Claude or another AI tool"), translated: true, icon: "✦", category: msg("Actions"), action: go("settings:ai") },
    { id: "gw-start", name: msg("Start the gateway"), translated: true, icon: "▶", category: msg("Actions"), action: run(async () => {
      try {
        await invoke("gateway_start");
        showToast(t("Gateway started"), "success");
      } catch (e) {
        showToast(t("Failed to start gateway: {error}", { error: String(e) }), "error");
      }
    }) },
    { id: "gw-stop", name: msg("Stop the gateway"), translated: true, icon: "■", category: msg("Actions"), action: run(async () => {
      const ok = await confirmDanger({
        title: t("Stop the gateway?"),
        message: t("Every https://*.localhost URL stops working until the gateway is started again."),
        confirmLabel: t("Stop gateway"),
      });
      if (!ok) return;
      try {
        await invoke("gateway_stop");
        showToast(t("Gateway stopped"), "success");
      } catch (e) {
        showToast(t("Failed to stop gateway: {error}", { error: String(e) }), "error");
      }
    }) },
    { id: "stop-all", name: msg("Stop all containers"), translated: true, icon: "■", category: msg("Actions"), action: run(async () => {
      const running = containers().filter((c) => c.state === "Running");
      if (running.length === 0) return showToast(t("No running containers"), "info");
      const ok = await confirmDanger({
        title: tn(running.length, "Stop {count} running container?", "Stop {count} running containers?"),
        message: t("Every running container on the active host is stopped. Work in progress may be lost."),
        confirmLabel: t("Stop all"),
      });
      if (!ok) return;
      let stopped = 0;
      for (const c of running) {
        try {
          await invoke("stop_container", { id: c.id });
          stopped++;
        } catch {
          // continue with the others
        }
      }
      showToast(tn(stopped, "Stopped {count} container", "Stopped {count} containers"), "success");
    }) },
    { id: "shortcuts", name: msg("Keyboard shortcuts"), translated: true, icon: "⌨", category: msg("Actions"), shortcut: "?", action: run(() => props.onShowShortcuts?.()) },
  ];

  const pages: Command[] = (
    [
      ["dashboard", msg("Dashboard")], ["workspace", msg("Workspace")], ["projects", msg("Worktrees")], ["databases", msg("Databases")], ["containers", msg("Containers")], ["images", msg("Images")],
      ["builds", msg("Builds")], ["volumes", msg("Volumes")], ["networks", msg("Networks")], ["gateway", msg("Gateway")],
      ["kubernetes", "Kubernetes"], ["templates", msg("App Catalog")], ["fleet", msg("Fleet (remote hosts)")],
      ["environment", msg("System Health")], ["activity", msg("Activity")], ["settings", msg("Settings")],
      ["settings:ai", msg("Settings → AI & agents")], ["settings:certificates", msg("Settings → Certificates")],
      ["settings:remote-hosts", msg("Settings → Remote hosts")], ["settings:schedules", msg("Settings → Schedules")],
      ["settings:auto-deploy", msg("Settings → Auto-deploy")],
    ] as [string, string][]
  ).map(([target, label]) => ({ id: `go-${target}`, name: label, translated: true, icon: "→", category: msg("Go to"), action: go(target) }));

  // Things on this machine, searched as you type.
  const resources = createMemo<Command[]>(() => [
    ...stacks().map((s) => ({
      id: `stack-${s.name}`, name: s.name, hint: t("stack · {status}", { status: s.status.toLowerCase() }), icon: "◫", img: stackIcon(s, routes() ?? []), category: msg("Stacks"),
      action: go(`stack:${s.name}`),
    })),
    ...(routes() ?? []).filter((r) => r.enabled).map((r) => {
      const url = `https://${r.hostname}${(r.path ?? "").replace(/\*$/, "")}`;
      return {
        id: `url-${url}`, name: url.replace(/^https:\/\//, ""), hint: t("open · {container}", { container: r.container_name }), icon: "↗",
        img: iconSrc(r.presentation?.icon) ?? iconForImage(containers().find((c) => c.name === r.container_name)?.image), category: msg("URLs"),
        action: run(() => void shellOpen(url).catch(() => window.open(url, "_blank", "noopener,noreferrer"))),
      };
    }),
    ...(projects() ?? []).map((p) => ({
      id: `project-${p.id}`, name: p.id, hint: tn(p.instances.length, "project · {count} worktree", "project · {count} worktrees"), icon: "⑂",
      category: msg("Worktrees"), action: go("projects"),
    })),
    ...containers().flatMap((c) => [
      { id: `ct-${c.id}`, name: c.name, hint: `${c.state.toLowerCase()} · ${c.image}`, icon: "▣", img: iconForImage(c.image), category: msg("Containers"), action: go(`container:${c.id}`) },
      ...(c.state === "Running"
        ? [{ id: `sh-${c.id}`, name: t("Shell in {name}", { name: c.name }), icon: ">_", category: "Containers", action: run(() => { openContainerOn(c.id, "terminal"); props.onNavigate(`container:${c.id}`); }) }]
        : []),
    ]),
    ...images().flatMap((i) => i.repo_tags.filter((tag) => tag !== "<none>:<none>").map((tag) => ({
      id: `img-${i.id}-${tag}`, name: tag, hint: t("image"), icon: "▨", category: msg("Images"), action: go("images"),
    }))),
  ]);

  /** The name as shown: a command's own text translated, a resource's name as it is. */
  const shown = (c: Command) => (c.translated ? t(c.name) : c.name);

  const filtered = createMemo<Command[]>(() => {
    const q = query().trim().toLowerCase();
    if (!q) return [...actions, ...pages];
    const ranked = (list: Command[], limit: number) =>
      list
        .map((c) => ({ c, s: Math.max(score(shown(c), q), score(c.hint ?? "", q) * 0.6) }))
        .filter((x) => x.s > 0)
        .sort((a, b) => b.s - a.s)
        .slice(0, limit)
        .map((x) => x.c);
    // Each kind of resource gets a few rows, so one kind can't crowd out the rest.
    const found: Command[] = [];
    for (const cat of ["Stacks", "URLs", "Worktrees", "Containers", "Images"]) {
      found.push(...ranked(resources().filter((r) => r.category === cat), 5));
    }
    return [...ranked(actions, 6), ...found, ...ranked(pages, 5)];
  });

  // Grouped by category, in the order they come in.
  const groupedCommands = createMemo(() => {
    const groups: { category: string; commands: Command[] }[] = [];
    for (const cmd of filtered()) {
      let g = groups.find((x) => x.category === cmd.category);
      if (!g) groups.push((g = { category: cmd.category, commands: [] }));
      g.commands.push(cmd);
    }
    return groups;
  });
  // Keyboard order follows the groups as shown.
  const flat = () => groupedCommands().flatMap((g) => g.commands);
  const indexOf = (cmd: Command) => flat().indexOf(cmd);
  // The lists can change while typing (a container stops): stay in range.
  createEffect(() => {
    const n = flat().length;
    if (selectedIndex() > n - 1) setSelectedIndex(Math.max(0, n - 1));
  });
  // Keep the chosen row visible when moving with the arrow keys.
  createEffect(() => {
    const i = selectedIndex();
    queueMicrotask(() => document.querySelectorAll(".command-palette .command-item")[i]?.scrollIntoView({ block: "nearest" }));
  });

  const handleKeyDown = (e: KeyboardEvent) => {
    if (e.isComposing || e.keyCode === 229) return;
    const items = flat();
    if (e.key === "ArrowDown") {
      e.preventDefault();
      setSelectedIndex((i) => Math.min(i + 1, items.length - 1));
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      setSelectedIndex((i) => Math.max(i - 1, 0));
    } else if (e.key === "Enter") {
      e.preventDefault();
      items[selectedIndex()]?.action();
    } else if (e.key === "Escape") {
      e.preventDefault();
      props.onClose();
    }
  };

  onMount(() => {
    inputRef?.focus();
    document.addEventListener("keydown", handleKeyDown);
    onCleanup(() => document.removeEventListener("keydown", handleKeyDown));
  });

  return (
    <div class="command-palette-overlay" data-own-escape onMouseDown={(e) => { (e.currentTarget as any).__mdOverlay = e.target === e.currentTarget; }} onClick={(e) => { if ((e.currentTarget as any).__mdOverlay && e.target === e.currentTarget) props.onClose(); (e.currentTarget as any).__mdOverlay = false; }}>
      <div class="command-palette">
        <input
          ref={inputRef}
          class="command-palette-input"
          type="text"
          placeholder={t("Search stacks, containers, images, URLs, or type a command…")}
          value={query()}
          onInput={(e) => {
            setQuery(e.currentTarget.value);
            setSelectedIndex(0);
          }}
        />
        <div class="command-palette-results">
          <For each={groupedCommands()}>
            {(group) => (
              <>
                <div class="command-group-header">{t(group.category)}</div>
                <For each={group.commands}>
                  {(cmd) => (
                    <div
                      class={`command-item ${indexOf(cmd) === selectedIndex() ? "selected" : ""}`}
                      onClick={() => cmd.action()}
                      onMouseEnter={() => setSelectedIndex(indexOf(cmd))}
                    >
                      <span class="command-item-icon">
                        <Show when={cmd.img} fallback={cmd.icon}>{(src) => <img class="command-item-img" src={src()} alt="" />}</Show>
                      </span>
                      <span class="command-item-name">{shown(cmd)}</span>
                      <Show when={cmd.hint}><span class="command-item-hint">{cmd.hint}</span></Show>
                      <Show when={cmd.shortcut}>
                        <span class="command-item-shortcut">{cmd.shortcut}</span>
                      </Show>
                    </div>
                  )}
                </For>
              </>
            )}
          </For>
          <Show when={filtered().length === 0}>
            <div class="command-palette-empty">{t("Nothing matches “{query}”", { query: query() })}</div>
          </Show>
        </div>
        <div class="command-palette-foot">
          <span><T text="{up}{down} to move" up={<kbd>↑</kbd>} down={<kbd>↓</kbd>} /></span><span><T text="{key} to open" key={<kbd>↵</kbd>} /></span><span><T text="{key} to close" key={<kbd>esc</kbd>} /></span>
          <span class="command-palette-foot-right"><T text="{key} anywhere" key={<kbd>{mod}K</kbd>} /></span>
        </div>
      </div>
    </div>
  );
}
