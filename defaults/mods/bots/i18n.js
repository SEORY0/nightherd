// The language of the pages: English, or Korean. It follows the system unless
// the person chose one (Settings, "Language"), and NIGHTHERD_LANG goes before both.
//
// The English text is the key: `t("Send")` is "Send" in English and "보내기" in
// Korean, and `t("{n} bots", { n })` fills in what is in braces. A key may end
// in `#word` where one English word needs two Korean ones ("Open#verb"); that
// end is never shown. A Korean text may choose a particle by the sound its
// value ends in: "{name:이/가}" is "철수가" and "민준이".
//
// This file asks nothing of the window, so that tests can load it: main.js
// gives it where the choice is kept (`bind`) and reads it before it draws (`sync`).

import { KO } from "./ko.js";

/** What can be chosen, as Settings shows it. Each language is named in itself. */
export const LANGUAGES = [{ id: "auto", label: "System" }, { id: "ko", label: "한국어" }, { id: "en", label: "English" }];
/** Where the choice and the system's language are kept for every copy of the mod. */
export const PREF_KEY = "bots.lang", SYSTEM_KEY = "bots.lang.system";

/** English where the key is not the text. */
export const EN = {};
export const DICT = { en: EN, ko: KO };

const known = (value) => (value === "ko" || value === "en" ? value : null);
/** "ko" for any Korean locale ("ko", "ko_KR.UTF-8", "ko-KR"), "en" for every other. */
const fromTag = (tag) => (/^ko([_.@-]|$)/i.test(String(tag ?? "").trim()) ? "ko" : "en");
const said = (value) => typeof value === "string" && value.trim() !== "" && !/^(c|posix)([.@]|$)/i.test(value.trim());

/**
 * The language to show. An explicit choice first (NIGHTHERD_LANG, then the saved
 * preference when it is "ko" or "en"), then the system: what the window found
 * (`system`), LC_ALL, LC_MESSAGES, LANG, and a browser's language.
 */
export function detectLocale({ env = globalThis.process?.env ?? {}, pref = null, system = null, navigator = globalThis.navigator } = {}) {
  const forced = known(String(env.NIGHTHERD_LANG ?? "").trim().toLowerCase().slice(0, 2));
  if (forced) return forced;
  if (known(pref)) return pref;
  for (const tag of [system, env.LC_ALL, env.LC_MESSAGES, env.LANG, navigator?.language]) if (said(tag)) return fromTag(tag);
  return "en";
}

let store = null; // { get(key), set(key, value) }: the window's shared values
let pref = "auto"; // "auto", "ko" or "en"
let system = null; // the system's locale as the window found it
let current = null; // what `t` speaks; null until asked

/** Gives the place where the choice is kept, and takes what is there. */
export function bind(next) {
  store = next;
  sync();
}

/** Takes the choice and the system's language from where they are kept. Cheap: main.js does it before each drawing. */
export function sync() {
  if (!store) return current ?? getLocale();
  const [nextPref, nextSystem] = [store.get(PREF_KEY), store.get(SYSTEM_KEY)];
  const chosen = known(nextPref) ?? "auto", found = typeof nextSystem === "string" ? nextSystem : null;
  if (chosen !== pref || found !== system || !current) {
    pref = chosen;
    system = found;
    current = detectLocale({ pref, system });
  }
  return current;
}

/** The language in use: "ko" or "en". */
export function getLocale() {
  current ??= detectLocale({ pref, system });
  return current;
}

/** What the person chose: "auto", "ko" or "en". */
export const getPreference = () => pref;

/** Chooses a language, or "auto" to follow the system, and keeps the choice. Returns the language in use. */
export function setLocale(next) {
  pref = known(next) ?? "auto";
  current = detectLocale({ pref, system });
  store?.set(PREF_KEY, pref);
  return current;
}

/**
 * Asks the system for its language: mods see no environment of their own, a
 * program they start does. Gives a locale tag ("ko_KR.UTF-8", "ko-KR"), or
 * "NIGHTHERD_LANG=ko" style override as plain "ko"/"en", or null. `exec` is herdr's.
 * Windows asks PowerShell for the display language; that path is unverified on real Windows.
 */
export async function systemLocale(exec, platform) {
  const first = (text) => String(text ?? "").split(/\r?\n/).map((line) => line.trim()).find(said) ?? null;
  try {
    if (platform === "windows") {
      const { stdout } = await exec("powershell", ["-NoProfile", "-NonInteractive", "-Command", "$env:NIGHTHERD_LANG; (Get-UICulture).Name"], { timeout: 10000 });
      return first(stdout);
    }
    // A Mac app started from the Finder has no LANG: its language is in the defaults.
    const mac = platform === "macos" ? "; defaults read -g AppleLocale 2>/dev/null" : "";
    const { stdout } = await exec("sh", ["-c", `printf '%s\\n' "$NIGHTHERD_LANG" "$LC_ALL" "$LC_MESSAGES" "$LANG"${mac}`], { timeout: 10000 });
    return first(stdout);
  } catch {
    return null;
  }
}

/** Finds the system's language once and keeps it, so that every copy of the mod speaks it. */
export async function learn(exec, platform) {
  const found = await systemLocale(exec, platform);
  if (found && store && store.get(SYSTEM_KEY) !== found) store.set(SYSTEM_KEY, found);
  if (found) { system = found; current = detectLocale({ pref, system }); }
  return getLocale();
}

// Korean particles follow the sound before them.
const DIGITS = "1011011100"; // whether 영 일 이 삼 사 오 육 칠 팔 구 end in a consonant
/** 0: ends in a vowel, 1: in a consonant, 2: in ㄹ. Latin words are guessed from their last letters. */
function ending(word) {
  const text = String(word ?? "").replace(/[\s"'”’)\]}.,!?…]+$/u, ""), last = text.at(-1) ?? "";
  const code = last.charCodeAt(0);
  if (code >= 0xac00 && code <= 0xd7a3) { const tail = (code - 0xac00) % 28; return tail === 0 ? 0 : tail === 8 ? 2 : 1; }
  if (/\d/.test(last)) return last === "1" || last === "7" || last === "8" ? 2 : Number(DIGITS[Number(last)]);
  if (/[lL]$/.test(text)) return 2;
  return /([mnMN]|ng|NG|[bkptBKPT])$/.test(text) && !/[aeiouAEIOU][bkptBKPT]e$/.test(text) ? 1 : 0;
}
/** "이/가", "을/를", "은/는", "과/와", "으로/로", "이에요/예요": the first after a consonant. 로 also follows ㄹ. */
function particle(word, pair) {
  const [closed, open] = pair.split("/"), end = ending(word);
  if (end === 2 && closed === "으로") return open;
  return end ? closed : open;
}

function fill(text, vars) {
  if (!vars) return text;
  return text.replace(/\{(\w+)(?::([^{}/]*\/[^{}/]*))?\}/g, (whole, name, pair) => {
    if (!(name in vars)) return whole;
    const value = String(vars[name] ?? "");
    return pair ? value + particle(value, pair) : value;
  });
}

const plain = (key) => key.replace(/#[\w-]+$/, "");

/** The text for `key` in the language in use, with `{name}` filled from `vars`. English is the key itself. */
export function t(key, vars) {
  if (typeof key !== "string") return key;
  const locale = current ?? getLocale();
  const text = (locale === "ko" ? KO[key] : null) ?? EN[key] ?? plain(key);
  return fill(text, vars);
}

/** The same in a given language, whatever is in use. */
export function tIn(locale, key, vars) {
  return fill((locale === "ko" ? KO[key] : null) ?? EN[key] ?? plain(key), vars);
}

/** `t` under the name the pages use: there `t` is the theme. */
export const tr = t;
