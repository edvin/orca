import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { t } from "../lib/i18n";
import { showToast } from "./Toast";

interface VersionMismatch {
  daemon: string;
  app: string;
  holder: { pid: number; name: string } | null;
}

/**
 * Shown while the daemon on this computer isn't this app's version: one the
 * app couldn't stop at start (an older install's, another user's) keeps
 * answering, and pages would fail in ways that don't say why.
 */
export default function DaemonVersionBanner() {
  const [mismatch, setMismatch] = createSignal<VersionMismatch | null>(null);
  const [busy, setBusy] = createSignal(false);

  const check = async () => {
    try {
      setMismatch((await invoke("daemon_version_mismatch")) as VersionMismatch | null);
    } catch {
      setMismatch(null);
    }
  };

  const restart = async () => {
    const m = mismatch();
    if (!m) return;
    setBusy(true);
    try {
      if (m.holder) await invoke("quit_port_holder", { pid: m.holder.pid });
      await invoke("start_daemon");
    } catch (e) {
      showToast(t("Couldn't restart the daemon: {error}", { error: String(e) }), "error");
    }
    await check();
    setBusy(false);
  };

  onMount(() => {
    void check();
    const timer = setInterval(check, 60_000);
    onCleanup(() => clearInterval(timer));
  });

  return (
    <Show when={mismatch()}>
      {(m) => (
        <div style={{
          background: "rgba(248, 81, 73, 0.08)",
          border: "1px solid rgba(248, 81, 73, 0.3)",
          "border-radius": "8px",
          padding: "10px 16px",
          margin: "0 0 16px 0",
          display: "flex",
          "align-items": "center",
          gap: "12px",
          "font-size": "13px",
          color: "#e6edf3",
        }}>
          <div style={{ flex: "1" }}>
            <div style={{ color: "#f85149", "font-weight": "600", "margin-bottom": "2px" }}>
              {t("Orca's daemon is version {daemon}, but this app is version {app}", { daemon: m().daemon, app: m().app })}
            </div>
            <div style={{ color: "#8b949e" }}>
              {m().holder
                ? t("Orca couldn't stop it. Click Restart daemon; if it stays, quit Orca, end {name} (PID {pid}) in Activity Monitor or Task Manager, and open Orca again.", { name: m().holder!.name, pid: m().holder!.pid })
                : t("Orca couldn't stop it. Click Restart daemon; if it stays, quit Orca, end the orca-daemon process in Activity Monitor or Task Manager, and open Orca again.")}
            </div>
          </div>
          <button class="btn btn-sm" disabled={busy()} onClick={restart}>
            {busy() ? t("Restarting...") : t("Restart daemon")}
          </button>
        </div>
      )}
    </Show>
  );
}
