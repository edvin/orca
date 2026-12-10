// A workspace update fetched from upstream, before it's applied: its
// commits and diff. Orca runs what the workspace says (shared services,
// setup and start commands, hooks, the gateway's certificate), so what a
// teammate pushed is only applied once the user has looked at it here.

import { createResource, For, Show } from "solid-js";
import Spinner from "./Spinner";
import T from "./T";
import { t, tn } from "../lib/i18n";
import { workspaceApi } from "../lib/workspace";

/** The command that shows the whole update in the workspace folder. */
const diffCommand = (sha: string) => `git diff HEAD...${sha.slice(0, 12)}`;

/** The class of a diff line, for its colour. */
const lineClass = (l: string) =>
  l.startsWith("diff --git") ? "file"
    : l.startsWith("+++") || l.startsWith("---") ? "meta"
    : l.startsWith("@@") ? "hunk"
    : l.startsWith("+") ? "add"
    : l.startsWith("-") ? "del"
    : "";

export default function WorkspaceUpdateDialog(props: {
  /** The workspace's folder, to review it in by hand. */
  path?: string;
  busy?: boolean;
  onApply: (sha: string, from: string) => void;
  onDismiss: (sha: string) => void;
  onClose: () => void;
}) {
  const [pending] = createResource(() => workspaceApi.pendingUpdate().then((r) => r.pending));
  const lines = () => (pending()?.diff ?? "").split("\n");

  return (
    <div class="modal-overlay" onMouseDown={(e) => { if (e.target === e.currentTarget && !props.busy) props.onClose(); }}>
      <div class="modal-dialog ws-review-dialog">
        <div class="modal-header">
          <h2 class="modal-title">{t("Review the workspace update")}</h2>
          <button class="modal-close" onClick={() => props.onClose()} aria-label={t("Close")}>×</button>
        </div>
        <div class="modal-body">
          <Show when={!pending.loading} fallback={<div class="ws-muted"><Spinner /> {t("Loading…")}</div>}>
            <Show when={pending()} fallback={<p class="ws-muted">{t("There's no update waiting: the workspace is up to date.")}</p>}>
              {(p) => (
                <>
                  <p class="ws-review-intro">
                    {t("Applying it can run commands and start containers on this computer: shared services, hooks, setup and start commands, and the gateway's certificate all come from the workspace. Apply it only if you expected these changes.")}
                  </p>
                  <Show when={p().diverged}>
                    <div class="ws-alert">
                      <T
                        text="Your copy of the workspace has commits of its own, so it can't be updated here. Rebase or reset them in {path} first."
                        path={<span class="mono">{props.path ?? ""}</span>}
                      />
                    </div>
                  </Show>
                  <div class="ws-section-title">{tn(p().commits.length + p().more, "{count} new commit", "{count} new commits")}</div>
                  <ul class="ws-review-commits mono">
                    <For each={p().commits}>{(c) => <li>{c}</li>}</For>
                    <Show when={p().more > 0}><li class="ws-muted">{tn(p().more, "and {count} more", "and {count} more")}</li></Show>
                  </ul>
                  <div class="ws-section-title">{tn(p().files.length, "{count} changed file", "{count} changed files")}</div>
                  <pre class="ws-review-stat mono">{p().stat}</pre>
                  <Show when={p().cut.length > 0}>
                    <div class="ws-alert">
                      <span>
                        <T
                          text="Some changes are too large to show here: {files}. Look at them in {path} with {command} before applying."
                          files={<span class="mono">{p().cut.join(", ")}</span>}
                          path={<span class="mono">{props.path ?? ""}</span>}
                          command={<code class="mono">{diffCommand(p().sha)}</code>}
                        />
                      </span>
                    </div>
                  </Show>
                  <pre class="ws-review-diff mono">
                    <For each={lines()}>{(l) => <div class={lineClass(l)}>{l || " "}</div>}</For>
                  </pre>
                </>
              )}
            </Show>
          </Show>
        </div>
        <div class="modal-footer">
          <Show when={pending()}>
            {(p) => (
              <>
                <Show when={!p().dismissed}>
                  <button class="btn" disabled={props.busy} onClick={() => props.onDismiss(p().sha)}
                    title={t("Keep the workspace as it is, and hide this until a newer update arrives")}>
                    {t("Skip this update")}
                  </button>
                </Show>
                <button class="btn" onClick={() => props.onClose()} disabled={props.busy}>{t("Not now")}</button>
                <button class="btn btn-primary" disabled={props.busy || p().diverged} onClick={() => props.onApply(p().sha, p().from)}>
                  {props.busy ? t("Applying…") : t("Apply update")}
                </button>
              </>
            )}
          </Show>
          <Show when={!pending.loading && !pending()}>
            <button class="btn" onClick={() => props.onClose()}>{t("Close")}</button>
          </Show>
        </div>
      </div>
    </div>
  );
}
