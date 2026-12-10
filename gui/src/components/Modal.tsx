import { createUniqueId, onCleanup, onMount, Show, type JSX } from "solid-js";
import { t } from "../lib/i18n";

/**
 * A dialog on a dimmed overlay, with the app's modal classes.
 *
 * - role="dialog", aria-modal and aria-labelledby (the title).
 * - Focus moves in on open (an [autofocus] or [data-autofocus] element, else
 *   the first field, else the dialog itself), Tab stays inside, and focus
 *   goes back where it was on close.
 * - Escape closes it, and so does a click on the overlay (pressed and
 *   released there, so a text selection dragged out of a field doesn't).
 *   Neither while `busy`; the close button is disabled then too. Escape
 *   and Tab that a code editor or terminal inside used are left to it.
 *
 * Render it inside <Show> to open and close it. The children go in a
 * .modal-body, with `footer` in a .modal-footer; with `raw`, the children go
 * in as they are (a <form> around body and footer, say).
 */
export interface ModalProps {
  onClose: () => void;
  /** The heading; it names the dialog. */
  title?: JSX.Element;
  /** A line under the title. */
  subtitle?: JSX.Element;
  /** An icon (an <svg>) before the title. */
  icon?: JSX.Element;
  /** More in the header, before the close button. */
  headerExtra?: JSX.Element;
  /** The name to announce when there is no title. */
  "aria-label"?: string;
  footer?: JSX.Element;
  /** Children are the dialog's content as they are: no .modal-body around them. */
  raw?: boolean;
  /** Working: Escape, the overlay and the close button don't close it. */
  busy?: boolean;
  /** Whether a click on the overlay closes it; true by default. */
  closeOnOverlayClick?: boolean;
  /** Whether Escape closes it; true by default. */
  closeOnEscape?: boolean;
  /** No close button in the header. */
  hideClose?: boolean;
  /** No header at all (the content has its own). */
  noHeader?: boolean;
  /** Classes added to .modal-dialog. */
  class?: string;
  style?: JSX.CSSProperties;
  /** "alertdialog" for a dialog that asks to confirm something. */
  role?: "dialog" | "alertdialog";
  /** The dialog element, for a caller that needs it. */
  ref?: (el: HTMLDivElement) => void;
  children?: JSX.Element;
}

const FOCUSABLE = [
  "a[href]",
  "button:not([disabled])",
  "input:not([disabled]):not([type=hidden])",
  "select:not([disabled])",
  "textarea:not([disabled])",
  "[tabindex]:not([tabindex='-1'])",
  "[contenteditable='true']",
].join(",");

const FIELDS = "input:not([disabled]):not([type=hidden]):not([type=checkbox]):not([type=radio]), textarea:not([disabled]), select:not([disabled])";

const visible = (el: HTMLElement) => el.getClientRects().length > 0;

/** The layer on top, as closeOnEscape sees it: the last visible overlay. */
function topLayer(): HTMLElement | null {
  const all = document.querySelectorAll<HTMLElement>(".modal-overlay, [data-own-escape]");
  for (let i = all.length - 1; i >= 0; i--) {
    if (visible(all[i])) return all[i];
  }
  return null;
}

export default function Modal(props: ModalProps) {
  const titleId = createUniqueId();
  let overlayRef: HTMLDivElement | undefined;
  let dialogRef: HTMLDivElement | undefined;
  let pressedOnOverlay = false;
  const opener = document.activeElement as HTMLElement | null;

  const canClose = () => !props.busy;
  const close = () => {
    if (canClose()) props.onClose();
  };

  const focusables = () =>
    dialogRef ? [...dialogRef.querySelectorAll<HTMLElement>(FOCUSABLE)].filter(visible) : [];

  const onKeyDown = (e: KeyboardEvent) => {
    if (e.isComposing || topLayer() !== overlayRef) return;
    if (e.key === "Escape") {
      // Something closer to the key (a menu, the confirm dialog) took it.
      if (e.defaultPrevented) return;
      // In a code editor Escape dismisses autocomplete and the like; in a
      // terminal it belongs to the program running there (vi, less…).
      if ((e.target as HTMLElement | null)?.closest?.(".monaco-editor, .cm-editor, .xterm")) return;
      e.preventDefault();
      if (props.closeOnEscape !== false) close();
    } else if (e.key === "Tab" && dialogRef) {
      // A field used the key itself (a code editor indenting, an autocomplete).
      if (e.defaultPrevented) return;
      const list = focusables();
      if (list.length === 0) {
        e.preventDefault();
        dialogRef.focus();
        return;
      }
      const first = list[0];
      const last = list[list.length - 1];
      const at = document.activeElement as HTMLElement | null;
      const inside = !!at && dialogRef.contains(at);
      if (e.shiftKey && (!inside || at === first || at === dialogRef)) {
        e.preventDefault();
        last.focus();
      } else if (!e.shiftKey && (!inside || at === last)) {
        e.preventDefault();
        first.focus();
      }
    }
  };

  onMount(() => {
    document.addEventListener("keydown", onKeyDown);
    queueMicrotask(() => {
      if (!dialogRef || dialogRef.contains(document.activeElement)) return;
      const preferred =
        dialogRef.querySelector<HTMLElement>("[autofocus], [data-autofocus]") ??
        [...dialogRef.querySelectorAll<HTMLElement>(FIELDS)].find(visible) ??
        dialogRef;
      preferred.focus({ preventScroll: true });
    });
  });

  onCleanup(() => {
    document.removeEventListener("keydown", onKeyDown);
    const at = document.activeElement;
    if (
      opener?.isConnected &&
      (!at || at === document.body || (dialogRef?.contains(at) ?? false) || !at.isConnected)
    ) {
      opener.focus({ preventScroll: true });
    }
  });

  return (
    <div
      ref={overlayRef}
      class="modal-overlay"
      // Escape is handled here (and not by closeOnEscape's overlay click).
      data-own-escape
      onMouseDown={(e) => { pressedOnOverlay = e.target === e.currentTarget; }}
      onClick={(e) => {
        if (pressedOnOverlay && e.target === e.currentTarget && props.closeOnOverlayClick !== false) close();
        pressedOnOverlay = false;
      }}
    >
      <div
        ref={(el) => { dialogRef = el; props.ref?.(el); }}
        class={props.class ? `modal-dialog ${props.class}` : "modal-dialog"}
        style={props.style}
        role={props.role ?? "dialog"}
        aria-modal="true"
        aria-labelledby={props.title != null && !props.noHeader ? titleId : undefined}
        aria-label={props["aria-label"]}
        aria-busy={props.busy ? "true" : undefined}
        tabindex="-1"
      >
        <Show when={!props.noHeader}>
          <div class="modal-header">
            <Show
              when={props.icon || props.subtitle}
              fallback={<h2 class="modal-title" id={titleId}>{props.title}</h2>}
            >
              <div class="modal-head-main">
                <Show when={props.icon}><span class="modal-icon" aria-hidden="true">{props.icon}</span></Show>
                <div>
                  <h2 class="modal-title" id={titleId}>{props.title}</h2>
                  <Show when={props.subtitle}><div class="modal-subtitle">{props.subtitle}</div></Show>
                </div>
              </div>
            </Show>
            {props.headerExtra}
            <Show when={!props.hideClose}>
              <button type="button" class="modal-close" onClick={close} disabled={!canClose()} aria-label={t("Close")}>
                {"×"}
              </button>
            </Show>
          </div>
        </Show>
        <Show when={!props.raw} fallback={props.children}>
          <div class="modal-body">{props.children}</div>
          <Show when={props.footer}>
            <div class="modal-footer">{props.footer}</div>
          </Show>
        </Show>
      </div>
    </div>
  );
}
