import { For, Show } from "solid-js";
import { type PortGroup, portText } from "../lib/ports";
import { t, tn } from "../lib/i18n";

const DOT: Record<PortGroup["kind"], string> = {
  web: "#58a6ff",
  other: "#6e7681",
  unknown: "transparent",
};

function describe(g: PortGroup): string {
  const count = g.to ? g.to - g.port + 1 : 0;
  const what = g.to
    ? g.label
      ? tn(count, "{count} port ({label})", "{count} ports ({label})", { label: t(g.label) })
      : tn(count, "{count} port", "{count} ports")
    : (g.label && t(g.label)) || t("Port {port}", { port: g.port });
  const kind =
    g.noAnswer ? t("Didn't answer when checked")
    : g.kind === "web" ? t("A web page: the gateway can serve it")
    : g.kind === "other"
      ? t("Not a web page: reach it at {address}", {
          address: g.hostPort ? `localhost:${g.hostPort}` : t("not published on this computer"),
        })
    : t("Not known: Check asks the port");
  const [first, second] = g.protocol.toUpperCase().split("+");
  const protocol = second ? t("{first} and {second}", { first, second }) : first;
  return t("{what}, {protocol}. {kind}.", { what, protocol, kind });
}

/** A container's ports as chips: what each one is, and whether it's a web page. */
export default function PortChips(props: { groups: PortGroup[]; max?: number }) {
  const shown = () => props.groups.slice(0, props.max ?? props.groups.length);
  const rest = () => props.groups.slice(shown().length);
  return (
    <div style={{ display: "flex", gap: "4px", "flex-wrap": "wrap", "justify-content": "flex-end", "min-width": "0" }}>
      <For each={shown()}>
        {(g) => (
          <span
            title={describe(g)}
            style={{
              display: "inline-flex",
              "align-items": "center",
              gap: "5px",
              color: "#8b949e",
              "font-size": "11px",
              background: "#161b22",
              padding: "1px 7px 1px 6px",
              "border-radius": "4px",
              border: `1px solid ${g.kind === "web" ? "rgba(88,166,255,0.35)" : "#30363d"}`,
              "white-space": "nowrap",
              opacity: g.noAnswer ? "0.55" : "1",
            }}
          >
            <Show when={g.kind !== "unknown"}>
              <span style={{
                width: "6px",
                height: "6px",
                "border-radius": "50%",
                background: g.kind === "web" ? DOT.web : "transparent",
                border: `1px solid ${DOT[g.kind]}`,
                "flex-shrink": "0",
              }} />
            </Show>
            <span class="mono" style={{ color: g.kind === "web" ? "#c9d1d9" : "#8b949e" }}>{portText(g)}</span>
            <Show when={g.protocol !== "tcp"}>
              <span style={{ color: "#6e7681", "font-size": "10px" }}>{g.protocol}</span>
            </Show>
            <Show when={g.label}>
              <span style={{ color: g.kind === "web" ? "#e6edf3" : "#8b949e", "max-width": "160px", overflow: "hidden", "text-overflow": "ellipsis" }}>
                {t(g.label!)}
              </span>
            </Show>
          </span>
        )}
      </For>
      <Show when={rest().length > 0}>
        <span
          title={rest().map((g) => `${portText(g)}${g.label ? ` ${t(g.label)}` : ""}`).join(", ")}
          style={{ color: "#8b949e", "font-size": "11px", padding: "1px 6px", border: "1px solid #30363d", "border-radius": "4px", "white-space": "nowrap" }}
        >
          {tn(rest().length, "+{count} more", "+{count} more")}
        </span>
      </Show>
    </div>
  );
}
