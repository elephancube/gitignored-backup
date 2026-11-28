import { describe, expect, it } from "vitest";
import { en } from "../i18n/en";
import { ja } from "../i18n/ja";
import { ERROR_CODES } from "../errorCodes";

const placeholders = (s: string) => [...s.matchAll(/\{(\w+)\}/g)].map((m) => m[1]).sort();

describe("message catalog", () => {
  it("has the same keys in English and Japanese", () => {
    expect(Object.keys(ja).sort()).toEqual(Object.keys(en).sort());
  });

  it("uses the same placeholders in both languages", () => {
    // An English singular may spell the number out ("1 file"); {n} is optional there.
    const strip = (k: string, l: string[]) => (k.endsWith("_one") ? l.filter((x) => x !== "n") : l);
    for (const key of Object.keys(en) as (keyof typeof en)[]) {
      expect(strip(key, placeholders(ja[key])), key).toEqual(strip(key, placeholders(en[key])));
    }
  });

  it("has both plural forms", () => {
    for (const key of Object.keys(en)) {
      if (key.endsWith("_one")) expect(Object.keys(en), key).toContain(key.replace(/_one$/, "_other"));
    }
  });

  it("has no empty texts", () => {
    for (const [k, v] of [...Object.entries(en), ...Object.entries(ja)]) {
      expect(v.trim().length, k).toBeGreaterThan(0);
    }
  });

  it("has a text for every error code with its own message", () => {
    for (const code of ERROR_CODES) {
      expect(Object.keys(en)).toContain(`errorCode.${code}`);
    }
  });

  it("has texts for the codes the backend sends", () => {
    const need = [
      ...["success", "partial_failure", "failed", "cancelled", "skipped"].map((s) => `status.${s}`),
      ...["manual", "schedule", "startup", "watch"].map((s) => `trigger.${s}`),
      ...["config_unavailable", "not_found", "invalid", "invalid_input", "io", "busy", "cancelled", "shutting_down", "failed"].map((s) => `error.${s}`),
      ...["first_run", "too_many_deletions", "new_secrets", "sync_deletions"].flatMap((r) => [
        `prompt.review.reason.${r}`,
        `prompt.review.reasonBody.${r}`,
      ]),
      ...["google_drive", "dropbox", "one_drive", "i_cloud_drive", "other"].map((c) => `cloud.${c}`),
      ...["mon", "tue", "wed", "thu", "fri", "sat", "sun"].map((d) => `weekday.${d}`),
    ];
    for (const k of need) expect(Object.keys(en), k).toContain(k);
  });
});

describe("language resolution", () => {
  it("renders Japanese for auto on a Japanese OS and English otherwise", async () => {
    const m = await import("../i18n/index.svelte");
    m.setLanguage("auto");
    m.setOsLanguage("ja");
    expect(m.i18n.lang).toBe("ja");
    expect(m.t("app.languageAuto", { lang: "日本語" })).toBe(ja["app.languageAuto"].replace("{lang}", "日本語"));
    m.setOsLanguage("en");
    expect(m.i18n.lang).toBe("en");
    expect(m.t("app.languageAuto", { lang: "English" })).toBe("Match OS (English)");
    m.setLanguage("ja");
    expect(m.i18n.lang).toBe("ja");
    m.setLanguage("auto");
    m.setOsLanguage(null);
  });
});
