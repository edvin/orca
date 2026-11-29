import { defineConfig } from "vite";
import solidPlugin from "vite-plugin-solid";
import fs from "node:fs";

/**
 * `locales/de.json?meta` is only the file's `$meta`, so the language picker can
 * list every language without bundling the dictionaries (src/lib/i18n.ts).
 */
const localeMeta = {
  name: "orca-locale-meta",
  enforce: "pre" as const,
  load(id: string) {
    if (!id.endsWith(".json?meta")) return null;
    const file = id.slice(0, -"?meta".length);
    this.addWatchFile(file);
    return JSON.stringify(JSON.parse(fs.readFileSync(file, "utf8")).$meta ?? {});
  },
};

export default defineConfig({
  plugins: [
    solidPlugin(),
    localeMeta,
  ],
  server: {
    port: 5173,
    strictPort: true,
    proxy: {
      "/api/v1": {
        // ORCA_DAEMON_URL points the dev server at another daemon (e.g. a test one).
        target: process.env.ORCA_DAEMON_URL ?? "http://127.0.0.1:9477",
        changeOrigin: true,
        ws: true,
      },
    },
  },
  build: {
    target: "esnext",
  },
});
