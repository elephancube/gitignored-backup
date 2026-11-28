import { describe, expect, it } from "vitest";
import { filterRuns, hasSecrets, secretCount } from "../history";

const run = (status: string | null, secret_files: number | null | undefined) =>
  ({ status, secret_files }) as { status: null; secret_files: number | null };

describe("history", () => {
  it("classifies secret counts, old logs as unknown", () => {
    expect(secretCount(run("success", null))).toEqual({ kind: "unknown" });
    expect(secretCount(run("success", undefined))).toEqual({ kind: "unknown" });
    expect(secretCount(run("success", 0))).toEqual({ kind: "none" });
    expect(secretCount(run("success", 3))).toEqual({ kind: "some", n: 3 });
    expect(hasSecrets(run("success", null))).toBe(false);
    expect(hasSecrets(run("success", 1))).toBe(true);
  });

  it("filters by result and by secret-looking files", () => {
    const runs = [run("success", 2), run("success", 0), run("failed", 1), run(null, null), run("skipped", 0)];
    expect(filterRuns(runs, "", false)).toHaveLength(5);
    expect(filterRuns(runs, "", true)).toEqual([runs[0], runs[2]]);
    expect(filterRuns(runs, "success", true)).toEqual([runs[0]]);
    expect(filterRuns(runs, "running", false)).toEqual([runs[3]]);
    expect(filterRuns(runs, "running", true)).toEqual([]);
  });
});
