// The UI message catalog (CLAUDE.md "Language": matches the OS by default,
// English or Japanese can be pinned). `en` is the source of the keys; `ja` must have exactly the same
// keys (checked by the type of `ja` and by i18n.test.ts). Components call
// `t(key, params)` in their markup, which re-renders when the language changes.

import { en } from "./en";
import { ja } from "./ja";
import * as f from "../format";

export type Lang = f.Lang;
export type Key = keyof typeof en;
export type Params = Record<string, string | number>;

export const catalogs: Record<Lang, Record<Key, string>> = { en, ja };

const navLang = () => globalThis.navigator?.language ?? "en";

class I18n {
  lang = $state<Lang>(f.resolveLanguage("auto", navLang()));
  /** The stored setting, kept to re-resolve when the OS language arrives. */
  setting: "auto" | "en" | "ja" = "auto";
  /** The OS language reported by the backend (null: not known yet). */
  os = $state<Lang | null>(null);
  /** What `auto` resolves to now. */
  get autoLang(): Lang {
    return f.resolveLanguage("auto", navLang(), this.os);
  }
}

export const i18n = new I18n();

function apply() {
  i18n.lang = f.resolveLanguage(i18n.setting, navLang(), i18n.os);
  if (typeof document !== "undefined") document.documentElement.lang = i18n.lang;
}

/** Applies the app setting (`auto` follows the OS language). */
export function setLanguage(setting: "auto" | "en" | "ja") {
  i18n.setting = setting;
  apply();
}

/** The OS language the backend resolved; `auto` uses it over the webview's. */
export function setOsLanguage(os: Lang | null) {
  i18n.os = os;
  apply();
}

export function t(key: Key, params?: Params): string {
  const s = catalogs[i18n.lang][key] ?? en[key] ?? key;
  return f.interpolate(s, params);
}

/** `key_one` for 1, `key_other` otherwise (English plural; Japanese uses the same text). */
export function tn(base: string, n: number, params?: Params): string {
  const key = (n === 1 ? `${base}_one` : `${base}_other`) as Key;
  return t(key, { n: f.formatNumber(n, i18n.lang), ...params });
}

/** A key built from a code, with a fallback when the catalog has no entry. */
export function tCode(prefix: string, code: string, fallback?: string, params?: Params): string {
  const key = `${prefix}.${code}` as Key;
  if (key in en) return t(key, params);
  return fallback ?? code;
}

export const num = (n: number) => f.formatNumber(n, i18n.lang);
export const delta = (n: number) => f.formatDelta(n, i18n.lang);
export const bytes = (n: number) => f.formatBytes(n, i18n.lang);
export const dateTime = (v: string | Date, seconds = false) =>
  f.formatDateTime(v, i18n.lang, seconds);
export const date = (v: string | Date) => f.formatDate(v, i18n.lang);
export const day = (v: string) => f.formatDay(v, i18n.lang);
export const relative = (v: string | Date) => f.formatRelative(v, i18n.lang);
export const duration = (ms: number) => f.formatDuration(ms, i18n.lang);
export const percent = (r: number) => f.formatPercent(r, i18n.lang);
export const localStamp = (s: string) => f.formatLocalStamp(s, i18n.lang);
