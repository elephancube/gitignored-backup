// History screen logic (spec ch.8) that does not need the DOM.

import type { LogStatus, RunEntry } from "./api";

/** "" = all results, "running" = no end line yet. */
export type StatusFilter = "" | LogStatus | "running";

/** How a run's secret-looking file count is shown: `unknown` for logs
 *  written before the count was recorded (and runs without an end line). */
export type SecretCount = { kind: "unknown" } | { kind: "none" } | { kind: "some"; n: number };

export function secretCount(r: Pick<RunEntry, "secret_files">): SecretCount {
  const n = r.secret_files;
  if (n === null || n === undefined) return { kind: "unknown" };
  return n > 0 ? { kind: "some", n } : { kind: "none" };
}

/** The run had at least one secret-looking file (unknown counts as no). */
export const hasSecrets = (r: Pick<RunEntry, "secret_files">) => (r.secret_files ?? 0) > 0;

export function filterRuns<R extends Pick<RunEntry, "status" | "secret_files">>(
  runs: R[],
  status: StatusFilter,
  secretsOnly: boolean,
): R[] {
  return runs.filter(
    (r) =>
      (!status || (status === "running" ? r.status === null : r.status === status)) &&
      (!secretsOnly || hasSecrets(r)),
  );
}
