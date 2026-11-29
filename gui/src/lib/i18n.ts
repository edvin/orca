/**
 * Orca's translations.
 *
 * The English text is the key: `t("Stack restarted")`, `t("Container {name} started", { name })`.
 * A language that lacks a string shows the English, so a half-translated
 * language never breaks a page.
 *
 * - `t(text, params?)`: translate, filling in `{placeholders}`.
 * - `tn(count, one, other, params?)`: a text that depends on a number.
 *   `{count}` is filled in. The key is the `other` form.
 * - `msg(text)`: marks text that is kept in data (a sidebar entry, a column
 *   title) and translated where it's shown, with `t(item.label)`. It returns the
 *   text unchanged; it's there so `npm run i18n:check` finds the string.
 *
 * A language is one file, `locales/<code>.json` (`de.json`, `zh-CN.json`):
 *
 *     {
 *       "$meta": { "name": "Deutsch", "english": "German", "reviewed": true, "match": ["de"] },
 *       "Stack restarted": "Stack neu gestartet",
 *       "{count} containers": { "one": "{count} Container", "other": "{count} Container" }
 *     }
 *
 * A plural entry has a form per category of the language's plural rules
 * (`Intl.PluralRules`): `one` and `other` for German, `other` only for Chinese.
 *
 * A language loads when it's chosen. "Automatic" follows the system's language,
 * but only to a language whose translation a speaker has reviewed
 * (`"reviewed": true`): a machine translation is something people choose.
 *
 * Rules for the text itself are in CLAUDE.md, under "Translations".
 */
import { createSignal } from "solid-js";

type PluralForms = Partial<Record<Intl.LDMLPluralRule, string>>;
type Entry = string | PluralForms;
type Dictionary = Record<string, Entry>;

export interface LanguageMeta {
  /** The language's name in itself, shown in the picker: "Deutsch". */
  name: string;
  /** Its name in English: "German". */
  english: string;
  /** A speaker has gone through the translation. */
  reviewed?: boolean;
  /** System language tags that pick this language under "Automatic", lower case. */
  match?: string[];
}

export interface Language extends LanguageMeta {
  code: string;
}

/** Only the `$meta` of each file is bundled; the dictionaries load on demand. */
const META = import.meta.glob<LanguageMeta>("./locales/*.json", { eager: true, query: "?meta", import: "default" });
const LOADERS = import.meta.glob<Dictionary>("./locales/*.json", { import: "default" });

const codeOf = (path: string) => path.slice(path.lastIndexOf("/") + 1, -".json".length);

export const ENGLISH: Language = { code: "en", name: "English", english: "English", reviewed: true, match: ["en"] };

/** Every language Orca ships, English first, then by name. */
export const LANGUAGES: Language[] = [
  ENGLISH,
  ...Object.entries(META)
    .map(([path, meta]) => ({ ...meta, code: codeOf(path) }))
    .sort((a, b) => a.english.localeCompare(b.english)),
];

/** "auto" or a language code. */
export type LanguageChoice = string;

const STORAGE_KEY = "orca.language";

const [current, setCurrent] = createSignal<string>("en");
const [dictionary, setDictionary] = createSignal<Dictionary>({});
const loaded = new Map<string, Dictionary>();
let plural = new Intl.PluralRules("en");
const englishPlural = new Intl.PluralRules("en");
const listeners = new Set<(code: string) => void>();

/** The language in use, as a code ("en", "de"). Reactive. */
export const language = current;

function readChoice(): LanguageChoice {
  try {
    return localStorage.getItem(STORAGE_KEY) || "auto";
  } catch {
    return "auto";
  }
}

const [choice, setChoiceSignal] = createSignal<LanguageChoice>(readChoice());

/** What the user picked in Settings: "auto" or a code. Reactive. */
export const languageChoice = choice;

/** The language "Automatic" picks on this system: a reviewed match, or English. */
export function systemLanguage(tags: readonly string[] = navigator.languages ?? [navigator.language]): string {
  for (const tag of tags) {
    const lower = tag.toLowerCase();
    for (const lang of LANGUAGES) {
      if (!lang.reviewed) continue;
      const match = lang.match ?? [lang.code.toLowerCase()];
      // A tag without a region matches any region ("de" takes "de-AT"); one with a
      // region only matches itself ("zh-cn" doesn't take "zh-tw").
      if (match.some((m) => lower === m || (!m.includes("-") && lower.split("-")[0] === m))) return lang.code;
    }
  }
  return "en";
}

function resolve(c: LanguageChoice): string {
  if (c === "auto") return systemLanguage();
  return LANGUAGES.some((l) => l.code === c) ? c : "en";
}

async function load(code: string): Promise<Dictionary> {
  if (code === "en") return {};
  const cached = loaded.get(code);
  if (cached) return cached;
  const loader = LOADERS[`./locales/${code}.json`];
  if (!loader) return {};
  const dict = await loader();
  const { $meta: _meta, ...entries } = dict as Dictionary & { $meta?: unknown };
  loaded.set(code, entries);
  return entries;
}

async function apply(code: string) {
  const dict = await load(code);
  setDictionary(dict);
  setCurrent(code);
  plural = new Intl.PluralRules(code);
  document.documentElement.lang = code;
  for (const fn of listeners) fn(code);
}

/** Load the chosen language. Called once before the app renders. */
export async function initLanguage(): Promise<void> {
  await apply(resolve(choice())).catch(() => apply("en"));
}

/** Switch language from Settings. */
export async function setLanguage(c: LanguageChoice): Promise<void> {
  setChoiceSignal(c);
  try {
    if (c === "auto") localStorage.removeItem(STORAGE_KEY);
    else localStorage.setItem(STORAGE_KEY, c);
  } catch {}
  await apply(resolve(c));
}

/** Run `fn` with the new language code after every switch (and not before). */
export function onLanguageChange(fn: (code: string) => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

function fill(text: string, params?: Record<string, unknown>): string {
  if (!params) return text;
  return text.replace(/\{(\w+)\}/g, (whole, name: string) =>
    Object.prototype.hasOwnProperty.call(params, name) ? String(params[name]) : whole,
  );
}

/** Translate `text` into the current language. Reactive in JSX. */
export function t(text: string, params?: Record<string, unknown>): string {
  const entry = dictionary()[text];
  const out = typeof entry === "string" && entry ? entry : typeof entry === "object" ? entry.other ?? text : text;
  return fill(out, params);
}

/**
 * Translate a text that depends on `count`: `tn(n, "{count} container", "{count} containers")`.
 * `{count}` is filled in with the number, along with any other `params`.
 */
export function tn(count: number, one: string, other: string, params?: Record<string, unknown>): string {
  const entry = dictionary()[other];
  const values = { count, ...params };
  if (entry !== undefined && entry !== "") {
    if (typeof entry === "string") return fill(entry, values);
    const form = entry[plural.select(count)] ?? entry.other;
    if (form) return fill(form, values);
  }
  return fill(englishPlural.select(count) === "one" ? one : other, values);
}

/** Marks `text` for translation where it's shown. Returns it unchanged. */
export function msg<T extends string>(text: T): T {
  return text;
}

/** The current language for `Intl` and `toLocaleString`: numbers, dates and sizes. */
export function intlLocale(): string {
  return current();
}
