// Vite config for the screenshot harness only (`pnpm screenshots`).
// Root is this folder, so the app build (`pnpm build`, root config) never sees it.
import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { fileURLToPath } from "node:url";

const here = fileURLToPath(new URL(".", import.meta.url));
const repo = fileURLToPath(new URL("../../", import.meta.url));

export default defineConfig({
  root: here,
  plugins: [svelte({ configFile: `${repo}svelte.config.js` })],
  clearScreen: false,
  logLevel: "warn",
  server: { port: 1421, strictPort: true, host: "localhost", fs: { allow: [repo] } },
});
