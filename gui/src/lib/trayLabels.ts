import { invoke } from "@tauri-apps/api/core";
import { msg, onLanguageChange, t } from "./i18n";

/**
 * The tray menu is built in Rust, which has no dictionaries: the GUI sends it
 * the menu's text in the current language, at startup and on every switch.
 * Keys are the English text the tray uses; `{url}` is filled in by Rust.
 */
const TRAY_TEXT = [
  msg("Running instances"),
  msg("Open {url}"),
  msg("Show Orca"),
  msg("Hide Window"),
  msg("Quit Orca"),
  msg("Orca — Container Desktop"),
];

function send() {
  if (!("__TAURI_INTERNALS__" in window)) return;
  const labels = Object.fromEntries(TRAY_TEXT.map((k) => [k, t(k)]));
  invoke("set_tray_labels", { labels }).catch(() => {});
}

export function syncTrayLabels() {
  send();
  onLanguageChange(send);
}
