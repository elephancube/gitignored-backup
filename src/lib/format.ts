// Locale-aware formatting of numbers, sizes, dates and durations. Pure
// functions of the display language (tested in format.test.ts); components
// use the wrappers in i18n/index.svelte.ts that pass the current language.

export type Lang = "en" | "ja";

const locale = (lang: Lang) => (lang === "ja" ? "ja-JP" : "en-US");

export function formatNumber(n: number, lang: Lang): string {
  return new Intl.NumberFormat(locale(lang)).format(n);
}

/** Signed change: "+12", "−3", "±0". */
export function formatDelta(n: number, lang: Lang): string {
  if (n === 0) return "±0";
  const abs = formatNumber(Math.abs(n), lang);
  return n > 0 ? `+${abs}` : `−${abs}`;
}

const UNITS = ["B", "KB", "MB", "GB", "TB"];

/** 1024-based sizes as in the logs (spec ch.6): "512 B", "1.2 KB", "3.4 MB". */
export function formatBytes(bytes: number, lang: Lang): string {
  if (!Number.isFinite(bytes) || bytes < 0) return "—";
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < UNITS.length - 1) {
    v /= 1024;
    i++;
  }
  const digits = i === 0 || v >= 100 ? 0 : 1;
  const num = new Intl.NumberFormat(locale(lang), {
    maximumFractionDigits: digits,
    minimumFractionDigits: digits,
  }).format(v);
  return `${num} ${UNITS[i]}`;
}

function toDate(v: string | Date): Date | null {
  const d = typeof v === "string" ? new Date(v) : v;
  return Number.isNaN(d.getTime()) ? null : d;
}

/** Date and time, short: "Nov 26, 2026, 08:30" / "2026/11/26 08:30". */
export function formatDateTime(v: string | Date, lang: Lang, seconds = false): string {
  const d = toDate(v);
  if (!d) return String(v);
  return new Intl.DateTimeFormat(locale(lang), {
    year: "numeric",
    month: lang === "ja" ? "2-digit" : "short",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    second: seconds ? "2-digit" : undefined,
    hourCycle: "h23",
  }).format(d);
}

/** Date only. */
export function formatDate(v: string | Date, lang: Lang): string {
  const d = toDate(v);
  if (!d) return String(v);
  return new Intl.DateTimeFormat(locale(lang), {
    year: "numeric",
    month: lang === "ja" ? "2-digit" : "short",
    day: "2-digit",
  }).format(d);
}

/** Short day label for chart axes: "11/26". */
export function formatDay(isoDate: string, lang: Lang): string {
  const [y, m, d] = isoDate.split("-").map(Number);
  if (!y || !m || !d) return isoDate;
  return new Intl.DateTimeFormat(locale(lang), { month: "numeric", day: "numeric" }).format(
    new Date(y, m - 1, d),
  );
}

/** A local `YYYY-MM-DDTHH:MM:SS` stamp (no offset) as date and time. */
export function formatLocalStamp(stamp: string, lang: Lang): string {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2}):(\d{2})/.exec(stamp);
  if (!m) return stamp;
  const d = new Date(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +m[6]);
  return formatDateTime(d, lang, true);
}

/** Relative time: "in 5 minutes", "3 hours ago". */
export function formatRelative(v: string | Date, lang: Lang, now: Date = new Date()): string {
  const d = toDate(v);
  if (!d) return String(v);
  const diff = (d.getTime() - now.getTime()) / 1000;
  const abs = Math.abs(diff);
  const rtf = new Intl.RelativeTimeFormat(locale(lang), { numeric: "auto" });
  if (abs < 45) return rtf.format(Math.round(diff), "second");
  if (abs < 45 * 60) return rtf.format(Math.round(diff / 60), "minute");
  if (abs < 22 * 3600) return rtf.format(Math.round(diff / 3600), "hour");
  if (abs < 26 * 86400) return rtf.format(Math.round(diff / 86400), "day");
  return formatDate(d, lang);
}

/** Durations: "850 ms", "12.0 s", "3 min 5 s". */
export function formatDuration(ms: number, lang: Lang): string {
  if (!Number.isFinite(ms) || ms < 0) return "—";
  const num = (n: number, digits = 0) =>
    new Intl.NumberFormat(locale(lang), {
      maximumFractionDigits: digits,
      minimumFractionDigits: digits,
    }).format(n);
  if (ms < 1000) return lang === "ja" ? `${num(ms)} ミリ秒` : `${num(ms)} ms`;
  const s = ms / 1000;
  if (s < 60) return lang === "ja" ? `${num(s, 1)} 秒` : `${num(s, 1)} s`;
  const min = Math.floor(s / 60);
  const rest = Math.round(s % 60);
  if (min < 60) return lang === "ja" ? `${min} 分 ${rest} 秒` : `${min} min ${rest} s`;
  const h = Math.floor(min / 60);
  return lang === "ja" ? `${h} 時間 ${min % 60} 分` : `${h} h ${min % 60} min`;
}

/** Percentage 0..1 → "42%". */
export function formatPercent(ratio: number, lang: Lang): string {
  return new Intl.NumberFormat(locale(lang), { style: "percent", maximumFractionDigits: 0 }).format(
    Math.max(0, Math.min(1, ratio)),
  );
}

/** Replaces `{name}` placeholders. Unknown placeholders stay as they are. */
export function interpolate(s: string, params?: Record<string, string | number>): string {
  if (!params) return s;
  return s.replace(/\{(\w+)\}/g, (m, k: string) =>
    Object.prototype.hasOwnProperty.call(params, k) ? String(params[k]) : m,
  );
}

/** `ja`, `ja-JP`, ... -> "ja"; anything else (or empty) -> "en". */
export function langFromTag(tag: string | null | undefined): Lang {
  return (tag ?? "").trim().toLowerCase().match(/^ja(?:[-_.]|$)/) ? "ja" : "en";
}

/**
 * The display language for a setting value. `auto` uses the OS language the
 * backend reports (`osLanguage`); until it is known, the webview language
 * (which may not reflect the OS UI language) is only a fallback.
 */
export function resolveLanguage(
  setting: "auto" | "en" | "ja",
  navigatorLanguage: string,
  osLanguage?: Lang | null,
): Lang {
  if (setting === "en" || setting === "ja") return setting;
  return osLanguage ?? langFromTag(navigatorLanguage);
}
