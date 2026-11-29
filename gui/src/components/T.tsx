import type { JSX } from "solid-js";
import { t } from "../lib/i18n";

/**
 * A translated sentence with markup inside it, kept whole so other languages
 * can order its words:
 *
 *     <T text="Run {command} to install it." command={<code>brew install docker</code>} />
 *
 * Each `{name}` in the text is replaced by the prop of that name, an element or
 * a string. Plain text with no markup uses t() instead.
 */
export default function T(props: { text: string } & Record<string, JSX.Element>) {
  return (
    <>
      {t(props.text)
        .split(/(\{\w+\})/)
        .map((part) => {
          const name = /^\{(\w+)\}$/.exec(part)?.[1];
          return name && name !== "text" && name in props ? props[name] : part;
        })}
    </>
  );
}
