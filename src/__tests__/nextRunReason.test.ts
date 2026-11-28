import { beforeEach, describe, expect, it } from "vitest";
import { nextRunReason } from "../lib/labels";
import { setLanguage } from "../lib/i18n/index.svelte";

type Arg = Parameters<typeof nextRunReason>[0];

function summary(over: { setting?: Record<string, unknown>; next_run?: string | null; running?: boolean }): Arg {
  return {
    setting: {
      enabled: true,
      needs_review: false,
      first_run_done: true,
      schedule: { type: "daily", hour: 6, minute: 0 },
      ...over.setting,
    },
    next_run: over.next_run ?? null,
    running: over.running ?? false,
  } as unknown as Arg;
}

describe("nextRunReason", () => {
  beforeEach(() => setLanguage("en"));

  it("is null when there is a next run or the schedule is timed", () => {
    expect(nextRunReason(summary({ next_run: "2026-11-29T06:00:00Z" }))).toBeNull();
    expect(nextRunReason(summary({}))).toBeNull();
  });

  it("explains a pending first run with a hint", () => {
    const r = nextRunReason(summary({ setting: { first_run_done: false } }));
    expect(r?.kind).toBe("first_run");
    expect(r?.label).toBe("Waiting for manual run");
    expect(r?.hint).toContain("Run now");
  });

  it("orders running > disabled > needs_review > first run", () => {
    const base = { first_run_done: false, needs_review: true, enabled: false };
    expect(nextRunReason(summary({ setting: base, running: true }))?.kind).toBe("running");
    expect(nextRunReason(summary({ setting: base }))?.kind).toBe("disabled");
    expect(nextRunReason(summary({ setting: { ...base, enabled: true } }))?.kind).toBe("needs_review");
  });

  it("covers manual and on-startup schedules", () => {
    expect(nextRunReason(summary({ setting: { schedule: { type: "manual" } } }))?.label).toBe("Manual only");
    expect(nextRunReason(summary({ setting: { schedule: { type: "on_startup" } } }))?.kind).toBe("on_startup");
  });

  it("is localized", () => {
    setLanguage("ja");
    expect(nextRunReason(summary({ setting: { first_run_done: false } }))?.label).toBe("手動実行待ち");
    expect(nextRunReason(summary({ setting: { schedule: { type: "manual" } } }))?.label).toBe("手動のみ");
  });
});
