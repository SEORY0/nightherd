// What goes with a message: the files and images the person attaches before
// it is sent, and the files of a message as a chat shows them. The daemon
// keeps the bytes; a chat has only what the daemon says of them.
// `host` is the Bots view, `ui` is what gpui gives.

import { tr } from "./i18n.js";
import { card, edge, lit, round } from "./look.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
/** As many files as the daemon takes with one message. */
export const MOST_FILES = 10;
/** The kinds of image that the daemon copies to where a window can show them, and how large one may be. */
const SHOWN = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const SHOWN_BYTES = 16 * 1024 * 1024;
const BLOB = /^b-[0-9a-f]{64}$/;

/** The last part of a path: what a file is called. */
export const fileName = (path) => String(path ?? "").replace(/[\\/]+$/, "").split(/[\\/]/).pop() || "file";

/** How large a file is, in few letters. */
export function sized(bytes) {
  if (!Number.isFinite(bytes) || bytes < 0) return "";
  if (bytes < 1024) return `${bytes} B`;
  const units = ["KB", "MB", "GB"];
  let n = bytes / 1024, unit = 0;
  while (n >= 1024 && unit < units.length - 1) { n /= 1024; unit++; }
  return `${n < 10 && unit > 0 ? n.toFixed(1) : Math.round(n)} ${units[unit]}`;
}

/** Whether a chat shows a file as a picture: only a blob of the daemon's, of a kind and size that it copies for a window. */
export const pictured = (file) => BLOB.test(file?.id ?? "") && SHOWN.includes(file.mime) && !(file.bytes > SHOWN_BYTES);

/** Where the daemon put the copy of an image for the window, if that is such a place: in the app's folder, named by what it is. */
export function copyOf(path) {
  const place = String(path ?? "").replace(/\\/g, "/");
  return /^data\/bots-images\/[0-9a-f]{64}\.(png|jpe?g|gif|webp)$/.test(place) ? place : null;
}

/** How large an image is drawn: as it is, made smaller until it fits `wide` and `tall`. One that does not say how large it is gets a usual place. */
export function fit(file, wide, tall = 320) {
  const [w, h] = [Number(file?.width), Number(file?.height)];
  if (!(w > 0 && h > 0)) return { width: Math.min(wide, 240), height: Math.min(tall, 160) };
  const scale = Math.min(1, wide / w, tall / h);
  return { width: Math.max(16, Math.round(w * scale)), height: Math.max(16, Math.round(h * scale)) };
}

/** The endings of the kinds that a press opens, as the daemon has them: images, PDF, plain text, Markdown, CSV, JSON, sound and video. Nothing that runs. */
const OPENED = ["png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf", "txt", "text", "log", "md", "markdown", "csv", "json", "mp3", "wav", "m4a", "ogg", "oga", "flac", "aac", "mp4", "m4v", "mov", "webm", "mkv"];

/**
 * Where the daemon put the copy of this blob for the person to open, if that is such a place: in the app's folder, in
 * a folder named by what the file is, under one name. `data/bots-files/<sha256>/<name>`, and nothing else.
 */
export function copied(path, id) {
  const sha = BLOB.test(id ?? "") ? id.slice(2) : null, parts = String(path ?? "").split("/");
  if (!sha || parts.length !== 4 || parts.slice(0, 3).join("/") !== `data/bots-files/${sha}`) return null;
  const name = parts[3];
  return !name || name === "." || name === ".." || /[\\\u0000-\u001f]/.test(name) ? null : parts.join("/");
}

/** That copy as the system names it: below the app's home, with the system's own mark between the folders. */
export function wholePath(platform, home, place) {
  const mark = platform === "windows" ? "\\" : "/";
  return [String(home ?? "").replace(/[\\/]+$/, ""), ...place.split("/")].join(mark);
}

/**
 * The command that brings the copy of a file before the person, by the system's own opener. It is opened only when
 * the daemon says its kind is safe to open and its name ends as such a kind does. Everything else is shown in its
 * folder and never opened: what a bot attached is not run by a press.
 */
export function opener(platform, path, open) {
  const safe = open === true && OPENED.includes((/\.([^.\\/]+)$/.exec(path)?.[1] ?? "").toLowerCase());
  if (platform === "macos") return ["open", safe ? [path] : ["-R", path]];
  if (platform === "windows") return ["explorer", [safe ? path : `/select,${path}`]];
  return ["xdg-open", [safe ? path : path.replace(/[\\/][^\\/]+$/, "")]];
}

/** The files of a list without those it has already, and no more than a message takes: `{ list, left }`, `left` being how many did not fit. */
export function gathered(list, more) {
  const all = [...list];
  let left = 0;
  for (const file of more) {
    if (all.some((one) => one.id === file.id)) continue;
    if (all.length >= MOST_FILES) left++;
    else all.push(file);
  }
  return { list: all, left };
}

/** A file as one line: its name and how large it is. A press opens it, or shows it in its folder, and `drop` takes it off again. */
export function fileChip(host, ui, t, id, file, { drop = null, width = 260 } = {}) {
  const { div, h_flex, v_flex, svg } = ui, busy = host.doing.has(`open:${file.id}`);
  return h_flex().id(id).flex_none().max_w(width).h(44).pl(10).pr(drop ? 6 : 12).gap(9).items_center().rounded(12).bg(t.background).border_1().border_color(edge(t))
    .when(!drop, (el) => el.cursor_pointer().hover((s) => s.bg(lit(t))).tooltip(tr("Open, or show in its folder")).on_click((_e, cx) => host.openFile(file, cx)))
    .when(busy, (el) => el.opacity(0.6))
    .child(svg(I("file-text")).size(16).flex_none().text_color(t.muted))
    .child(v_flex().min_w(0)
      .child(div().truncate().text_size(12.5).text_color(t.foreground).child(file.name || tr("file")))
      .child(div().truncate().text_size(11).text_color(t.dim).child([sized(file.bytes), file.gone ? tr("not kept any more") : ""].filter(Boolean).join(" · ") || file.mime || "")))
    .children(drop ? [round(ui, t, `${id}-drop`, I("x"), tr("Remove {name}", { name: file.name }), drop, { size: 22, glyph: 11, bare: true })] : []);
}

/** An image as the chat shows it: the copy the daemon made for the window, in the room its width and height ask for. Until that is there, the room is kept. */
export function picture(host, ui, t, id, file, { wide, tall = 320, drop = null, radius = 12 }) {
  const { div, image } = ui, { width, height } = fit(file, wide, tall), path = host.pictures.get(file.id);
  const frame = div().id(id).relative().flex_none().w(width).h(height).rounded(radius).overflow_hidden().bg(lit(t))
    .when(!drop, (el) => el.cursor_pointer().tooltip(file.name || tr("Image")).on_click((_e, cx) => host.openFile(file, cx)))
    .children(path ? [image(path).w(width).h(height).rounded(radius)] : []);
  if (!drop) return frame;
  return div().relative().flex_none().child(frame)
    .child(div().absolute().top(2).right(2).child(round(ui, t, `${id}-drop`, I("x"), tr("Remove {name}", { name: file.name }), drop, { size: 20, glyph: 10, solid: true })));
}

/** The files of a message, in a bubble at most `wide`: images as they are, the rest as lines. An image that the window has no copy of is a line as well. */
export function filesOf(host, ui, t, id, files, wide) {
  const { h_flex } = ui;
  return h_flex().id(`bots-files-${id}`).min_w(0).max_w(wide).flex_wrap().gap(6).children(files.map((file, i) => {
    const at = `bots-file-${id}-${i}`;
    return pictured(file) && host.pictures.get(file.id) !== false ? picture(host, ui, t, at, file, { wide: Math.min(wide, 420) }) : fileChip(host, ui, t, at, file, { width: Math.min(wide, 260) });
  }));
}

/** What is attached to the message being written, over the place to write: small pictures and lines, each with a way to take it off. */
export function pending(host, ui, t, key) {
  const { div, h_flex } = ui, files = host.attached.get(key) ?? [], adding = host.doing.has("attach");
  if (!files.length && !adding) return [];
  const drop = (file) => (_e, cx) => host.detach(key, file.id, cx);
  return [h_flex().id("bots-attached").flex_none().w_full().flex_wrap().gap(6).items_center().p(8).rounded(16).bg(card(t)).border_1().border_color(edge(t))
    .children(files.map((file, i) => {
      const at = `bots-attached-${i}`;
      return pictured(file) && host.pictures.get(file.id) ? picture(host, ui, t, at, file, { wide: 120, tall: 44, drop: drop(file), radius: 9 }) : fileChip(host, ui, t, at, file, { drop: drop(file), width: 220 });
    }))
    .when(adding, (el) => el.child(div().px(6).text_size(12).text_color(t.muted).child(tr("Adding…"))))];
}
