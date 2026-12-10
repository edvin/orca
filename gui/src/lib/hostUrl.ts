import { msg } from "./i18n";

/** Shown wherever a remote host's URL is plain HTTP to another machine. */
export const UNENCRYPTED_HOST_WARNING = msg(
  "This connection isn't encrypted: the token and everything you do travels in plain text. Use an SSH tunnel or HTTPS.",
);

/**
 * Whether a daemon URL sends the token in clear text over the network:
 * `http://` to anything but this machine. An SSH tunnel's
 * `http://localhost:19477` is fine, and so is `https://`.
 */
export function isUnencryptedRemote(url: string): boolean {
  const trimmed = url.trim();
  if (!/^http:\/\//i.test(trimmed)) return false;
  let host: string;
  try {
    host = new URL(trimmed).hostname.toLowerCase();
  } catch {
    // Not a URL yet (still being typed): judge by what follows the scheme.
    const rest = trimmed.slice(7);
    host = (rest.startsWith("[") ? rest.slice(1).split("]")[0] : rest.split(/[/:?#]/)[0]).toLowerCase();
  }
  host = host.replace(/^\[|\]$/g, "");
  if (!host) return false;
  return !(
    host === "localhost" ||
    host.endsWith(".localhost") ||
    /^127\.\d{1,3}\.\d{1,3}\.\d{1,3}$/.test(host) ||
    host === "::1" ||
    host === "0:0:0:0:0:0:0:1"
  );
}
