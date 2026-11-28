// Dev-only entry for the README screenshots: installs a mocked Tauri IPC with
// dummy data, then mounts the real app. Not part of the app build (the app
// build uses /index.html and src/main.ts only).

import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { mount } from "svelte";
import "../../src/app.css";
import App from "../../src/App.svelte";
import { router } from "../../src/lib/stores/router.svelte";
import { makeHandler } from "./mocks";

const lang = new URLSearchParams(location.search).get("lang") === "ja" ? "ja" : "en";

mockWindows("main");
mockIPC(makeHandler(lang), { shouldMockEvents: true });

mount(App, { target: document.getElementById("app")! });

// Lets the capture script switch screens without clicking through.
(window as unknown as { __router: typeof router }).__router = router;
