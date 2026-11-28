import { describe, expect, it } from "vitest";
import * as f from "../format";
import { buildTree, visibleRows, leaves } from "../tree";

describe("format", () => {
  it("formats sizes 1024-based", () => {
    expect(f.formatBytes(0, "en")).toBe("0 B");
    expect(f.formatBytes(512, "en")).toBe("512 B");
    expect(f.formatBytes(1229, "en")).toBe("1.2 KB");
    expect(f.formatBytes(3.4 * 1024 * 1024, "en")).toBe("3.4 MB");
    expect(f.formatBytes(150 * 1024 * 1024, "en")).toBe("150 MB");
    expect(f.formatBytes(-1, "en")).toBe("—");
  });

  it("formats numbers and changes per locale", () => {
    expect(f.formatNumber(1284, "en")).toBe("1,284");
    expect(f.formatNumber(1284, "ja")).toBe("1,284");
    expect(f.formatDelta(12, "en")).toBe("+12");
    expect(f.formatDelta(-3, "en")).toBe("−3");
    expect(f.formatDelta(0, "en")).toBe("±0");
  });

  it("formats durations", () => {
    expect(f.formatDuration(850, "en")).toBe("850 ms");
    expect(f.formatDuration(12000, "en")).toBe("12.0 s");
    expect(f.formatDuration(185000, "en")).toBe("3 min 5 s");
    expect(f.formatDuration(12000, "ja")).toBe("12.0 秒");
  });

  it("formats dates in the local time zone", () => {
    const d = new Date(2026, 10, 26, 8, 30, 5);
    expect(f.formatDateTime(d, "ja")).toContain("2026/11/26");
    expect(f.formatDateTime(d, "ja")).toContain("08:30");
    expect(f.formatDateTime(d, "en")).toContain("Nov");
    expect(f.formatLocalStamp("2026-11-26T08:30:05", "ja")).toContain("08:30:05");
    expect(f.formatDateTime("not a date", "en")).toBe("not a date");
  });

  it("formats relative times", () => {
    const now = new Date(2026, 10, 26, 12, 0, 0);
    expect(f.formatRelative(new Date(2026, 10, 26, 9, 0, 0), "en", now)).toBe("3 hours ago");
    expect(f.formatRelative(new Date(2026, 10, 26, 12, 10, 0), "en", now)).toBe("in 10 minutes");
  });

  it("interpolates placeholders", () => {
    expect(f.interpolate("{a} and {b}", { a: 1, b: "x" })).toBe("1 and x");
    expect(f.interpolate("{a} {missing}", { a: 1 })).toBe("1 {missing}");
    expect(f.interpolate("plain")).toBe("plain");
  });

  it("resolves the display language", () => {
    expect(f.resolveLanguage("ja", "en-US")).toBe("ja");
    expect(f.resolveLanguage("en", "ja-JP")).toBe("en");
    expect(f.resolveLanguage("auto", "ja-JP")).toBe("ja");
    expect(f.resolveLanguage("auto", "de-DE")).toBe("en");
    // The backend's OS language wins over the webview's.
    expect(f.resolveLanguage("auto", "en-US", "ja")).toBe("ja");
    expect(f.resolveLanguage("auto", "ja-JP", "en")).toBe("en");
    expect(f.resolveLanguage("ja", "en-US", "en")).toBe("ja");
  });

  it("maps language tags", () => {
    for (const [tag, want] of [["ja-JP", "ja"], ["ja", "ja"], ["JA_jp", "ja"], ["en-US", "en"], ["fr-FR", "en"], ["jv-ID", "en"], ["", "en"]] as const) {
      expect(f.langFromTag(tag), tag).toBe(want);
    }
    expect(f.langFromTag(undefined)).toBe("en");
  });
});

describe("tree", () => {
  const items = ["a/b/c.txt", "a/d.txt", ".env", "a/b/e.txt"].map((path, i) => ({ path, size: i + 1 }));
  const root = buildTree(items, (x) => x.path, (x) => x.size, (x) => x.path === ".env");

  it("aggregates files and sizes per folder", () => {
    expect(root.files).toBe(4);
    expect(root.size).toBe(10);
    expect(root.flagged).toBe(1);
    const a = root.children!.get("a")!;
    expect(a.files).toBe(3);
    expect(leaves(a).map((x) => x.path).sort()).toEqual(["a/b/c.txt", "a/b/e.txt", "a/d.txt"]);
  });

  it("lists folders first and only expanded contents", () => {
    expect(visibleRows(root, new Set()).map((r) => r.node.path)).toEqual(["a", ".env"]);
    expect(visibleRows(root, new Set(["a"])).map((r) => r.node.path)).toEqual(["a", "a/b", "a/d.txt", ".env"]);
    expect(visibleRows(root, new Set(["a", "a/b"])).map((r) => r.depth)).toEqual([0, 1, 2, 2, 1, 0]);
  });
});
