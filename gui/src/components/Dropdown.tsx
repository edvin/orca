import { createSignal, createUniqueId, For, Show, onMount, onCleanup } from "solid-js";
import { closeOnEscape } from "../lib/closeOnEscape";
import { t } from "../lib/i18n";

interface DropdownOption {
  value: string;
  label: string;
}

interface DropdownProps {
  value: string;
  options: DropdownOption[];
  onChange: (value: string) => void;
  placeholder?: string;
  style?: Record<string, string>;
  /** The trigger's accessible name, when no visible label names it. */
  "aria-label"?: string;
  /** The id of the element that labels the dropdown. */
  "aria-labelledby"?: string;
  id?: string;
  disabled?: boolean;
}

// How long typed letters keep adding to one search ("de" finds "default").
const TYPEAHEAD_MS = 600;

/**
 * A select replacement, as a listbox: the trigger keeps focus and points at
 * the highlighted option (aria-activedescendant). Enter, Space and the arrow
 * keys open it; arrows, Home and End move; Enter or Space picks; Escape and
 * Tab close it; typing jumps to the option that starts with the letters.
 */
export default function Dropdown(props: DropdownProps) {
  const [open, setOpen] = createSignal(false);
  // The option the keyboard is on while the menu is open.
  const [active, setActive] = createSignal(-1);
  closeOnEscape(open, () => setOpen(false));
  let wrapperRef: HTMLDivElement | undefined;
  let menuRef: HTMLDivElement | undefined;
  const listId = createUniqueId();
  const optionId = (i: number) => `${listId}-opt-${i}`;

  const selectedIndex = () => props.options.findIndex((o) => o.value === props.value);
  const selectedLabel = () =>
    props.options.find((o) => o.value === props.value)?.label || props.value || props.placeholder || t("Select...");

  const scrollToActive = () => {
    queueMicrotask(() => {
      const el = menuRef?.querySelector<HTMLElement>(`#${CSS.escape(optionId(active()))}`);
      el?.scrollIntoView?.({ block: "nearest" });
    });
  };

  const openMenu = (at?: number) => {
    if (props.disabled || props.options.length === 0) return;
    setActive(at ?? Math.max(0, selectedIndex()));
    setOpen(true);
    scrollToActive();
  };

  const move = (to: number) => {
    const n = props.options.length;
    if (n === 0) return;
    setActive(Math.min(n - 1, Math.max(0, to)));
    scrollToActive();
  };

  const pick = (i: number) => {
    const opt = props.options[i];
    if (opt) props.onChange(opt.value);
    setOpen(false);
  };

  let typed = "";
  let typedAt = 0;
  const typeahead = (ch: string) => {
    const now = Date.now();
    typed = now - typedAt > TYPEAHEAD_MS ? ch : typed + ch;
    typedAt = now;
    const n = props.options.length;
    // A repeated single letter cycles through the options starting with it.
    const start = typed.length === 1 ? (open() ? active() : selectedIndex()) + 1 : Math.max(0, open() ? active() : selectedIndex());
    for (let k = 0; k < n; k++) {
      const i = (start + k + n) % n;
      if (props.options[i].label.toLowerCase().startsWith(typed.toLowerCase())) {
        if (open()) move(i);
        else openMenu(i);
        return;
      }
    }
  };

  const onKeyDown = (e: KeyboardEvent) => {
    if (props.disabled || e.isComposing) return;
    const n = props.options.length;
    if (!open()) {
      if (e.key === "ArrowDown" || e.key === "ArrowUp" || e.key === "Enter" || e.key === " ") {
        e.preventDefault();
        openMenu(e.key === "ArrowUp" && selectedIndex() < 0 ? n - 1 : undefined);
      } else if (e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) {
        typeahead(e.key);
      }
      return;
    }
    switch (e.key) {
      case "ArrowDown": e.preventDefault(); move(active() + 1); break;
      case "ArrowUp": e.preventDefault(); move(active() - 1); break;
      case "Home": case "PageUp": e.preventDefault(); move(0); break;
      case "End": case "PageDown": e.preventDefault(); move(n - 1); break;
      case "Enter": e.preventDefault(); pick(active()); break;
      case " ":
        e.preventDefault();
        // A space inside a type-ahead search is part of it.
        if (typed && Date.now() - typedAt < TYPEAHEAD_MS) typeahead(" ");
        else pick(active());
        break;
      case "Tab": setOpen(false); break;
      default:
        if (e.key.length === 1 && !e.ctrlKey && !e.metaKey && !e.altKey) typeahead(e.key);
    }
  };

  const handleClickOutside = (e: MouseEvent) => {
    if (open() && wrapperRef && !wrapperRef.contains(e.target as Node)) {
      setOpen(false);
    }
  };

  onMount(() => {
    document.addEventListener("mousedown", handleClickOutside);
    onCleanup(() => document.removeEventListener("mousedown", handleClickOutside));
  });

  return (
    <div ref={wrapperRef} class="custom-dropdown" style={props.style}>
      <button
        type="button"
        id={props.id}
        class="custom-dropdown-trigger form-input"
        role="combobox"
        aria-haspopup="listbox"
        aria-expanded={open()}
        aria-controls={listId}
        aria-activedescendant={open() && active() >= 0 ? optionId(active()) : undefined}
        aria-label={props["aria-label"]}
        aria-labelledby={props["aria-labelledby"]}
        disabled={props.disabled}
        onClick={() => (open() ? setOpen(false) : openMenu())}
        onKeyDown={onKeyDown}
        // Space activates a button on keyup; the keydown above already handled it.
        onKeyUp={(e) => { if (e.key === " ") e.preventDefault(); }}
        onBlur={(e) => {
          // Focus leaving the dropdown (not into its own menu) closes it.
          if (!wrapperRef?.contains(e.relatedTarget as Node | null)) setOpen(false);
        }}
      >
        <span class="custom-dropdown-value">{selectedLabel()}</span>
        <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" class="custom-dropdown-arrow" aria-hidden="true" style={{ transform: open() ? "rotate(180deg)" : "none" }}>
          <path d="m6 9 6 6 6-6" />
        </svg>
      </button>
      <Show when={open()}>
        <div ref={menuRef} class="custom-dropdown-menu" role="listbox" id={listId} tabindex="-1"
          aria-label={props["aria-label"]} aria-labelledby={props["aria-labelledby"]}
          // Keep focus on the trigger while clicking an option.
          onMouseDown={(e) => e.preventDefault()}>
          <For each={props.options}>
            {(opt, i) => (
              <div
                id={optionId(i())}
                role="option"
                aria-selected={opt.value === props.value}
                class={`custom-dropdown-item ${opt.value === props.value ? "active" : ""} ${active() === i() ? "highlighted" : ""}`}
                onMouseMove={() => { if (active() !== i()) setActive(i()); }}
                onClick={() => pick(i())}
              >
                {opt.label}
              </div>
            )}
          </For>
        </div>
      </Show>
    </div>
  );
}
