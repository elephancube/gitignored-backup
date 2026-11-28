// Renders the real frontend with a mocked backend (dummy data only) and saves
// README screenshots to docs/images/<screen>.<lang>.png. Uses the installed
// Microsoft Edge through playwright-core (no browser download).
//   pnpm screenshots
import { createServer } from "vite";
import { chromium } from "playwright-core";
import { fileURLToPath } from "node:url";
import { mkdirSync } from "node:fs";

const configFile = fileURLToPath(new URL("./vite.config.ts", import.meta.url));
const out = fileURLToPath(new URL("../../docs/images/", import.meta.url));
mkdirSync(out, { recursive: true });

const DEV = "11111111-1111-4111-8111-111111111111";

// Restore: open the folders of the file tree and scroll it into view.
async function showRestoreFiles(page) {
  for (let i = 0; i < 6; i++) {
    const closed = page.locator('button.twisty[aria-expanded="false"]');
    if ((await closed.count()) === 0) break;
    await closed.first().click();
    await page.waitForTimeout(100);
  }
  await page.evaluate(() => {
    // Start at the "Restore into" card (the second one).
    const main = document.querySelector("main");
    const card = document.querySelectorAll("main section.card")[1];
    main.scrollTop += card.getBoundingClientRect().top - main.getBoundingClientRect().top - 16;
  });
  await page.waitForTimeout(200);
}

const server = await createServer({ configFile });
await server.listen();
const base = server.resolvedUrls.local[0];

const browser = await chromium.launch({ channel: process.env.SCREENSHOT_CHANNEL ?? "msedge" });
const errors = [];
try {
  for (const lang of ["en", "ja"]) {
    const page = await browser.newPage({
      viewport: { width: 1100, height: 720 },
      deviceScaleFactor: 1,
      colorScheme: "light",
      locale: lang === "ja" ? "ja-JP" : "en-US",
      timezoneId: "Asia/Tokyo",
    });
    page.on("console", (m) => {
      if (m.type() !== "warning" && m.type() !== "error") return;
      if (m.text().startsWith("Failed to load resource")) return; // reported below
      errors.push(`[${lang}] ${m.text()}`);
    });
    page.on("response", (r) => {
      if (r.status() >= 400 && !r.url().endsWith("/favicon.ico")) errors.push(`[${lang}] ${r.status()} ${r.url()}`);
    });
    page.on("pageerror", (e) => errors.push(`[${lang}] ${e.message}`));
    await page.goto(`${base}?lang=${lang}`);
    await page.waitForSelector("main#main");

    const shots = [
      ["dashboard", { name: "dashboard" }],
      ["settings", { name: "settings" }],
      ["preview", { name: "preview", id: DEV }],
      ["history", { name: "history", settingId: null }],
      ["restore", { name: "restore", settingId: DEV }, showRestoreFiles],
    ];
    for (const [name, view, prepare] of shots) {
      await page.evaluate((v) => window.__router.go(v), view);
      await page.waitForTimeout(600);
      if (prepare) await prepare(page);
      await page.mouse.move(0, 0);
      await page.screenshot({ path: `${out}${name}.${lang}.png` });
      console.log(`saved docs/images/${name}.${lang}.png`);
    }
    await page.close();
  }
} finally {
  await browser.close();
  await server.close();
}
if (errors.length) {
  console.error("Console problems:\n" + errors.join("\n"));
  process.exitCode = 1;
}
