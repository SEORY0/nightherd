// A bot's browser as the window knows it: how the daemon says it is, the
// card of a handover as the chat keeps it, and what the person does there
// in the daemon's words. No UI and no calls here.

import { tr } from "./i18n.js";

const text = (value, most) => (typeof value === "string" ? value.trim().slice(0, most) : "");
const BLOB = /^b-[0-9a-f]{64}$/;
const blob = (value) => (typeof value === "string" && BLOB.test(value) ? value : null);

/** How a handover stands, on its card and beside it. */
export const HANDOVER_WORDS = { waiting: "Waiting for you", done: "Done", closed: "Closed" };
/** How a browser stands, in the Work view. */
export const BROWSER_WORDS = { waiting: "Waiting for you", active: "Active", closed: "Closed" };
/** The keys a person presses there without typing them. */
export const QUICK_KEYS = ["Enter", "Tab"];
/** A page of this size is assumed until the daemon says how large it is. */
export const USUAL = { width: 1280, height: 820 };

/**
 * The card of a handover as the daemon keeps it in the bot's chat (`body.browser_handover`): only what such a card has.
 * Null for what is none. The page's title and address are the page's own words: they are shown, and nothing in them is done.
 */
export function handoverOf(value) {
  if (!value || typeof value !== "object" || Array.isArray(value) || typeof value.handover_id !== "string" || !value.handover_id) return null;
  const state = Object.hasOwn(HANDOVER_WORDS, value.state) ? value.state : "waiting";
  return {
    id: value.handover_id, bot: text(value.bot, 64), reason: text(value.reason, 500), url: text(value.url, 2000), title: text(value.title, 300),
    domain: text(value.domain, 255), shot: blob(value.screenshot_blob), at: text(value.started_at, 40) || null, state,
  };
}

/**
 * A handover's card as it stands now. `known` is what the store knows of the bot's browser. A card that still says it waits,
 * while the browser is known not to be in that handover (it was closed, it ended, or the daemon started anew), is closed:
 * there is nothing left to finish. Before the daemon said how the browser is, the card is as the chat keeps it.
 */
export function handoverNow(one, known) {
  if (!one || one.state !== "waiting" || !known?.known || known.browser?.handover?.id === one.id) return one;
  return { ...one, state: "closed" };
}

/**
 * The count of what happened to a bot's browser, after one thing more. It only grows: an answer to `browser status` is
 * kept only when the count is still the one it was asked with (`sameEpoch`). Otherwise a look that began before a handover
 * started, and came back after it, would say that the browser is not handed over, and take the card's buttons away while
 * the person still has the browser.
 */
export function nextEpoch(epoch) {
  return (Number.isSafeInteger(epoch) && epoch >= 0 ? epoch : 0) + 1;
}

/** Whether nothing happened to the browser between asking (`began`) and the answer (`now`). */
export function sameEpoch(began, now) {
  return (began ?? 0) === (now ?? 0);
}

/** A browser as `browser status` and the `browser` events tell it. One that does not run has only that to say. */
export function browserOf(value) {
  const one = value && typeof value === "object" && !Array.isArray(value) ? value : {};
  const running = one.running === true, handover = running ? handoverOf(one.handover) : null;
  return {
    running, headed: Boolean(one.headed), url: text(one.url, 2000), title: text(one.title, 300), domain: text(one.domain, 255),
    shot: blob(one.last_screenshot), handover, key: handover ? "waiting" : running ? "active" : "closed",
  };
}

/** The files a browser downloaded, as `browser downloads` lists them, the newest first. */
export function downloadsOf(list) {
  return (Array.isArray(list) ? list : []).filter((one) => one && typeof one === "object" && typeof one.name === "string" && one.name)
    .map((one) => ({ name: one.name.slice(0, 200), size: Number(one.size) || 0, path: text(one.path, 4000), at: text(one.modified_at, 40) || null }));
}

/**
 * The browser of a bot in words, for the Work view: whether there is anything to show at all, its badge, the page, and what
 * it downloaded. A browser that is closed and downloaded nothing shows nothing.
 */
export function browserSaid(browser, downloads = []) {
  const one = browser ?? browserOf(null), files = downloads ?? [];
  const names = files.slice(0, 3).map((file) => file.name).join(", "), more = files.length - Math.min(files.length, 3);
  return {
    key: one.key, badge: tr(BROWSER_WORDS[one.key]), shows: one.running || files.length > 0, waits: one.key === "waiting",
    title: one.running ? one.title || one.domain || tr("A page") : "", domain: one.running ? one.domain : "", reason: one.handover?.reason ?? "",
    files: files.length ? `${files.length === 1 ? tr("1 download") : tr("{n} downloads", { n: files.length })}: ${more > 0 ? tr("{names} and {n} more", { names, n: more }) : names}` : "",
  };
}

/** The picture of a page as a file of the chat: the window loads it as any other image. */
export const shotFile = (id, size = null) => ({ id, name: "page.png", mime: "image/png", ...(size?.width > 0 && size?.height > 0 ? { width: size.width, height: size.height } : {}) });

/**
 * Where on the page a press on its picture is: `local` is the press within the picture as it is drawn, `shown` how large it
 * is drawn, and `viewport` how large the page is in its own pixels, which a click is in. Null for a press that is not on it.
 */
export function pointAt(local, shown, viewport) {
  const [w, h] = Array.isArray(viewport) ? viewport : [viewport?.width, viewport?.height];
  if (!local || !(shown?.width > 0 && shown?.height > 0) || !(w > 0 && h > 0)) return null;
  const [fx, fy] = [local.x / shown.width, local.y / shown.height];
  if (!(fx >= 0 && fx <= 1 && fy >= 0 && fy <= 1)) return null;
  return { x: Math.min(w - 1, Math.max(0, Math.round(fx * w))), y: Math.min(h - 1, Math.max(0, Math.round(fy * h))) };
}

/**
 * One thing the person does in a browser that was handed over to them, as a command of nightherd-botd. What they type is
 * never part of it: it goes through a handoff (`handoff` is its id), since other programs can read a command's arguments.
 */
export function actArgs(bot, action, handoff = null) {
  const head = ["browser", "act", bot];
  switch (action?.kind) {
    case "click": return [...head, "click", String(action.x), String(action.y)];
    case "key": return [...head, "key", String(action.key)];
    case "scroll": return [...head, "scroll", String(action.dy)];
    case "refresh": return [...head, "refresh"];
    case "type": return handoff ? [...head, "type", "--handoff", handoff, ...(action.submit ? ["--submit"] : [])] : null;
    default: return null;
  }
}

/** What the daemon answered to such a thing: the card as it is now, and how large the page is on its picture. */
export function viewOf(answer) {
  const [w, h] = Array.isArray(answer?.viewport) ? answer.viewport.map(Number) : [];
  return { handover: handoverOf(answer?.handover), raw: answer?.handover ?? null, viewport: w > 0 && h > 0 ? [w, h] : null };
}
