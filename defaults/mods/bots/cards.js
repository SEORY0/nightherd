// The cards a bot shows in a chat: a link, a short list, how far something
// is, what was handed to whom, and a small table. Only these shapes, as the
// daemon keeps them, and only links of the web: nothing here is markup, and
// nothing a card says is run. `host` is the Bots view, `ui` is what gpui gives.

import { HANDOVER_WORDS, QUICK_KEYS, USUAL, handoverNow, shotFile } from "./browser.js";
import { fit } from "./composer.js";
import { tr } from "./i18n.js";
import { avatar, card as raised, edge, lit } from "./look.js";
import { STATE_WORDS, delivery, triggerSaid } from "./routines.js";
import { isOpen } from "./subagents.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
const STATUS = { todo: "To do", doing: "Under way", done: "Done", failed: "Failed", skipped: "Left out" };
const text = (value, most) => (typeof value === "string" ? value.trim().slice(0, most) : "");

/** A link that a click may open: of the web, with a host and without a name or a password in it. Null for anything else. */
export function webLink(url) {
  if (typeof url !== "string" || url.length > 2048 || /[\s\u0000-\u001f]/.test(url)) return null;
  const parts = url.match(/^(https?):\/\/([^/?#]*)(.*)$/i);
  if (!parts || !parts[2] || parts[2].includes("@") || parts[2].includes("\\")) return null;
  const host = parts[2].replace(/:\d*$/, "");
  if (!host || !/^(\[[0-9a-f:.]+\]|[^\s:[\]]+)$/i.test(host)) return null;
  return { url, host: host.toLowerCase() };
}

/** A card as the chat draws it, with nothing that its shape has not. Null for a shape this window does not know. */
export function cardOf(card) {
  if (!card || typeof card !== "object" || Array.isArray(card)) return null;
  const title = text(card.title, 200);
  switch (card.kind) {
    case "link": {
      const link = webLink(card.url);
      return { kind: "link", title: title || link?.host || tr("A link"), summary: text(card.summary, 1000), link };
    }
    case "items": {
      const items = (Array.isArray(card.items) ? card.items : []).slice(0, 20).filter((one) => one && typeof one === "object")
        .map((one) => ({ text: text(one.text, 300), link: webLink(one.url), status: one.status in STATUS ? one.status : null })).filter((one) => one.text);
      return { kind: "items", title, items };
    }
    case "progress": {
      const progress = Math.max(0, Math.min(100, Math.round(Number(card.progress)) || 0));
      return { kind: "progress", label: text(card.label, 200), progress, task: text(card.task, 120) || null };
    }
    case "handoff":
      return { kind: "handoff", to: text(card.to, 200), what: text(card.what, 1000) };
    case "table": {
      const columns = (Array.isArray(card.columns) ? card.columns : []).slice(0, 6).map((one) => text(one, 200));
      const rows = (Array.isArray(card.rows) ? card.rows : []).slice(0, 20).filter(Array.isArray).map((row) => columns.map((_, i) => text(row[i], 200)));
      return { kind: "table", title, columns, rows };
    }
    default:
      return null;
  }
}

/** What the person can do about a routine from its card, by the daemon's word for it. Nothing else on a card is done. */
export const ROUTINE_ACTIONS = { approve: "Turn on", pause: "Pause", resume: "Resume", delete: "Delete" };

/**
 * The card of a routine that a bot made in a chat, as the daemon keeps it there (`routine-<id>`): only what such a card has,
 * and only the actions this window knows. Null for what is none.
 */
export function routineOf(body) {
  if (!body || typeof body !== "object" || body.type !== "routine" || typeof body.routine !== "string" || !body.routine) return null;
  const count = (value) => (Number.isInteger(value) && value >= 0 ? value : null), trigger = body.trigger && typeof body.trigger === "object" && !Array.isArray(body.trigger) ? body.trigger : null;
  return {
    id: body.routine, bot: text(body.bot, 64), name: text(body.name, 200) || tr("A routine"), when: text(body.when, 300), state: text(body.state, 40) || "active",
    quiet: Boolean(body.quiet), fresh: Boolean(body.fresh), to: text(body.deliver_to, 80) || "dm", next: text(body.next_at, 40) || null, until: text(body.expires_at, 40) || null,
    most: count(body.max_runs), left: count(body.runs_left), follows: triggerSaid(trigger ? { kind: text(trigger.kind, 80), filter: trigger.filter && typeof trigger.filter === "object" ? trigger.filter : {} } : null).slice(0, 300),
    // That it runs a script of its own is said. The script is on its page, where it is read before it is accepted.
    check: Boolean(body.check), warning: text(body.warning, 500),
    actions: (Array.isArray(body.actions) ? body.actions : []).filter((action, i, all) => Object.hasOwn(ROUTINE_ACTIONS, action) && all.indexOf(action) === i),
  };
}

/** A routine's card in words: its state beside its name, what it is, and what the buttons say. `rooms` are those the window knows, for their names. */
export function routineSaid(one, rooms = []) {
  const state = one.state === "deleted" ? tr("Deleted") : tr(STATE_WORDS[one.state] ?? one.state), gone = one.state === "deleted", over = one.state === "completed";
  const runs = one.most === null ? "" : over || one.left === 0 ? (one.most === 1 ? tr("had its one run") : tr("had its {n} runs", { n: one.most })) : one.most === 1 ? tr("runs once") : tr("{left} of {most} runs left", { left: one.left ?? one.most, most: one.most });
  const lines = gone ? [] : [
    [one.when, one.follows && !one.when.includes(one.follows.split(" · ")[0]) ? tr("follows {what}", { what: one.follows }) : ""].filter(Boolean).join(" · "),
    [runs, one.until ? (over ? tr("ended {when}", { when: one.until }) : tr("until {when}", { when: one.until })) : "", !runs && !one.until ? tr("until you stop it") : "", one.fresh ? tr("new session each time") : tr("in the bot's own session"),
      one.quiet ? tr("quiet when nothing is new") : tr("reports every time"), delivery(one.to, rooms) || tr("reports in its bot's chat")].filter(Boolean).join(" · "),
  ].filter(Boolean);
  const buttons = one.actions.map((action) => ({
    action,
    // One with a script of its own is accepted where the script can be read.
    label: action === "approve" && one.check ? tr("Review") : action === "delete" && one.state === "proposed" ? tr("Decline") : tr(ROUTINE_ACTIONS[action]),
    review: action === "approve" && one.check, primary: action === "approve",
  }));
  const notes = gone ? [] : [one.state === "proposed" ? tr("It does nothing until you turn it on.") : "", one.check ? tr("It also runs a shell script on your machine: read it before you turn it on.") : "", one.warning ? tr("Look closely: {warning}", { warning: one.warning }) : ""].filter(Boolean);
  return { state, lines, notes, buttons, gone, bad: Boolean(one.warning) };
}

/** A card in one line, for where only words fit and for what is copied. */
export function cardSaid(card) {
  const one = cardOf(card);
  if (!one) return tr("A card");
  if (one.kind === "link") return [one.title, one.summary, one.link?.url].filter(Boolean).join("\n");
  if (one.kind === "items") return [one.title, ...one.items.map((item) => `${item.status === "done" ? "[x]" : "[ ]"} ${item.text}${item.link ? ` ${item.link.url}` : ""}`)].filter(Boolean).join("\n");
  if (one.kind === "progress") return `${one.label} · ${one.progress}%`;
  if (one.kind === "handoff") return tr("Handed to {to}: {what}", { to: one.to, what: one.what });
  return [one.title, one.columns.join("\t"), ...one.rows.map((row) => row.join("\t"))].filter(Boolean).join("\n");
}

/** The subagent a progress card names, while it is under way and this bot's own. */
export const running = (host, card, bot) => (card.task ? host.tasks.find((task) => task.id === card.task && task.bot === bot && isOpen(task)) ?? null : null);

/** Opens a link of the web with the system, and nothing else. */
function go(link) {
  return (_e, cx) => { if (webLink(link?.url)) cx.open_url(link.url); };
}

function linkCard(host, ui, t, id, one) {
  const { div, h_flex, v_flex, svg } = ui;
  return v_flex().px(13).py(11).gap(4)
    .when(Boolean(one.link), (el) => el.id(`bots-card-link-${id}`).rounded(16).cursor_pointer().hover((s) => s.bg(lit(t))).tooltip(one.link.url).on_click(go(one.link)))
    .child(h_flex().gap(8).items_center()
      .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(one.title))
      .children(one.link ? [svg(I("chevron-right")).size(13).flex_none().text_color(t.dim)] : []))
    .when(Boolean(one.summary), (el) => el.child(div().text_size(12.5).line_height("18px").text_color(t.muted).child(one.summary)))
    .child(div().truncate().text_size(11.5).text_color(t.dim).child(one.link ? one.link.host : tr("Its link is not one of the web, and is not opened")));
}

function itemsCard(host, ui, t, id, one) {
  const { div, h_flex, v_flex, svg } = ui;
  const mark = (status) => status === "done" ? svg(I("check")).size(13).flex_none().text_color(t.done ?? t.muted)
    : status === "failed" ? svg(I("x")).size(13).flex_none().text_color(t.blocked)
      : status === "skipped" ? svg(I("minus")).size(13).flex_none().text_color(t.dim)
        : div().flex_none().size(13).child(div().mt(3).ml(3).size(7).rounded(4).border_1().border_color(status === "doing" ? t.working ?? t.accent : t.dim).when(status === "doing", (el) => el.bg(t.working ?? t.accent)));
  const row = (item, i) => h_flex().id(`bots-card-item-${id}-${i}`).min_h(26).px(8).py(3).gap(8).items_start().rounded(8)
    .when(Boolean(item.status), (el) => el.tooltip(tr(STATUS[item.status])))
    .when(Boolean(item.link), (el) => el.cursor_pointer().hover((s) => s.bg(lit(t))).on_click(go(item.link)))
    .child(div().pt(3).child(mark(item.status)))
    .child(div().flex_1().min_w(0).text_size(12.5).line_height("19px").text_color(item.status === "skipped" ? t.dim : t.foreground).child(item.text))
    .children(item.link ? [div().flex_none().max_w(150).truncate().pt(1).text_size(11.5).text_color(t.dim).child(item.link.host)] : []);
  return v_flex().px(5).py(8)
    .when(Boolean(one.title), (el) => el.child(div().px(8).pb(4).truncate().text_size(13).font_medium().text_color(t.foreground).child(one.title)))
    .children(one.items.map(row));
}

function progressCard(host, ui, t, id, one, bot) {
  const { div, h_flex, v_flex } = ui, task = running(host, one, bot?.id), busy = task && host.doing.has(`stop:${task.id}`);
  return v_flex().px(13).py(11).gap(8)
    .child(h_flex().gap(10).items_center()
      .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(one.label || tr("Progress")))
      .child(div().flex_none().text_size(12).text_color(t.muted).child(`${one.progress}%`))
      .children(task ? [host.button(t, `bots-card-stop-${id}`, busy ? tr("Stopping…") : tr("Stop"), (_e, cx) => host.stop(bot, task, cx), { off: busy })] : []))
    .child(h_flex().w_full().h(6).rounded(3).bg(lit(t)).child(div().h(6).rounded(3).bg(t.accent ?? t.foreground).w(`${one.progress}%`)));
}

function handoffCard(host, ui, t, id, one) {
  const { div, h_flex, v_flex, svg } = ui, to = host.bots.find((bot) => bot.id === one.to.replace(/^@/, ""));
  return v_flex().px(13).py(11).gap(4)
    .child(h_flex().gap(8).items_center().child(svg(I("chevron-right")).size(13).flex_none().text_color(t.muted))
      .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(tr("Handed to {name}", { name: to?.name ?? one.to }))))
    .when(Boolean(one.what), (el) => el.child(div().text_size(12.5).line_height("18px").text_color(t.muted).child(one.what)));
}

function tableCard(host, ui, t, id, one) {
  const { div, h_flex, v_flex } = ui;
  const line = (cells, head) => h_flex().w_full().px(8).py(5).gap(10).items_start().when(!head, (el) => el.border_t(1).border_color(edge(t)))
    .children(cells.map((cell) => div().flex_1().min_w(0).text_size(12).line_height("17px").text_color(head ? t.muted : t.foreground).when(head, (el) => el.font_medium()).child(cell)));
  return v_flex().px(5).py(8)
    .when(Boolean(one.title), (el) => el.child(div().px(8).pb(4).truncate().text_size(13).font_medium().text_color(t.foreground).child(one.title)))
    .child(line(one.columns, true)).children(one.rows.map((row) => line(row, false)));
}

const SHAPES = { link: linkCard, items: itemsCard, progress: progressCard, handoff: handoffCard, table: tableCard };

/** A card of a bot's in the chat, `most` wide. One of a shape this window does not know says so, and shows nothing of it. */
export function richCard(host, ui, t, id, card, most, bot) {
  const one = cardOf(card), frame = ui.v_flex().id(`bots-card-${id}`).w(most).rounded(16).bg(raised(t)).border_1().border_color(edge(t));
  if (!one) return frame.child(ui.div().px(13).py(11).text_size(12.5).text_color(t.dim).child(tr("A card that this window cannot show.")));
  return frame.child(SHAPES[one.kind](host, ui, t, id, one, bot));
}

/** How a handover's card begins: that the person is needed, or what became of it. */
export function handoverSaid(one, name = tr("The bot")) {
  const waits = one.state === "waiting";
  return {
    waits, state: tr(HANDOVER_WORDS[one.state] ?? one.state),
    title: waits ? tr("Browser needs you") : one.state === "done" ? tr("You gave {name} its browser back", { name }) : tr("The browser was closed"),
    page: [one.title, one.domain || one.url].filter(Boolean).join(" · "),
    note: waits ? tr("What you click and type here goes to the page alone: {name} sees nothing of it, and goes on when you say you are done.", { name }) : "",
  };
}

/** How large the page's picture is drawn in a card `wide`: as the page is, by what the daemon said last, else by the picture itself. */
export function shotSize(host, one, wide, tall = 440) {
  const viewport = host.store.browser(one.bot).viewport, size = viewport ? { width: viewport[0], height: viewport[1] } : host.sizes.get(one.shot) ?? USUAL;
  return fit(size, wide, tall);
}

/**
 * The card of a browser that a bot handed over to the person, in the bot's chat: why, the page, and its picture. While it
 * waits, a press on the picture is a click on the page there, what is typed below goes into the page (hidden as it is typed
 * unless the person says otherwise, and never through a command's arguments), and the person says when they are done or
 * closes the browser. The page's words are shown and nothing in them is done.
 */
export function handoverCard(host, ui, t, id, card, most) {
  // One whose handover the browser no longer has is closed, whatever the chat still keeps of it.
  const one = handoverNow(card, host.store.browser(card.bot));
  const { div, h_flex, v_flex, svg, image, Input } = ui, bot = host.bots.find((other) => other.id === one.bot);
  const said = handoverSaid(one, bot?.name), busy = host.doing.has(`browser:${one.bot}`), wide = most - 26;
  const frame = v_flex().id(`bots-handover-${id}`).w(most).rounded(16).bg(raised(t)).border_1().border_color(said.waits ? t.input : edge(t));
  const head = h_flex().px(13).pt(11).gap(10).items_center()
    .child(said.waits && bot ? avatar(ui, t, bot, "blocked", 22, raised(t)) : svg(I(one.state === "done" ? "check" : said.waits ? "monitor" : "x")).size(15).flex_none().text_color(t.muted))
    .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(said.title))
    .children(said.waits ? [h_flex().h(18).px(6).flex_none().items_center().rounded(5).bg(`${t.blocked}26`).text_color(t.blocked).text_size(10.5).font_semibold().child(said.state)] : []);
  const words = [
    ...(one.reason ? [div().px(13).pt(5).text_size(12.5).line_height("18px").text_color(said.waits ? t.foreground : t.muted).child(one.reason)] : []),
    ...(said.page ? [div().id(`bots-handover-page-${id}`).px(13).pt(3).truncate().text_size(12).text_color(t.dim).tooltip(one.url).child(said.page)] : []),
  ];
  if (!said.waits) return frame.child(head).children(words).child(div().h(11));
  const shown = shotSize(host, one, wide), path = one.shot ? host.pictures.get(one.shot) : null;
  const shot = div().id(`bots-handover-shot-${id}`).relative().flex_none().w(shown.width).h(shown.height).rounded(10).overflow_hidden().bg(lit(t)).border_1().border_color(edge(t))
    .cursor_pointer().tooltip(tr("Click where you would click on the page")).when(busy, (el) => el.opacity(0.7))
    // Where the press is within the picture is where the click is on the page.
    .on_mouse_down("left", (event, cx) => host.browserClick(one.bot, event.local_position, event.bounds?.width > 0 ? { width: event.bounds.width, height: event.bounds.height } : shown, cx))
    .children(path ? [image(path).w(shown.width).h(shown.height)] : [h_flex().size_full().items_center().justify_center().text_size(12).text_color(t.dim).child(one.shot ? tr("Loading the page…") : tr("No picture of the page yet. Press Refresh."))]);
  const hidden = host.browserMasked;
  const typing = h_flex().px(13).pt(9).gap(6).items_center()
    .child(h_flex().flex_1().min_w(0).h(30).px(9).items_center().rounded(9).border_1().border_color(t.input).bg(t.background)
      .child(Input.new(host.browserText).w_full().h(28).text_size(13).text_color(t.foreground)))
    .child(host.chip(t, `bots-handover-mask-${id}`, hidden ? tr("Hidden") : tr("Shown"), (_e, cx) => host.browserMask(!hidden, cx), hidden).tooltip(hidden ? tr("What you type is not shown. Press to show it.") : tr("What you type is shown. Press to hide it.")))
    .child(host.button(t, `bots-handover-type-${id}`, tr("Type"), (_e, cx) => host.browserType(one.bot, false, cx), { off: busy }));
  const keys = h_flex().px(13).pt(7).gap(6).items_center().flex_wrap()
    .children(QUICK_KEYS.map((key) => host.button(t, `bots-handover-key-${key.toLowerCase()}-${id}`, key, (_e, cx) => host.browserAct(one.bot, { kind: "key", key }, cx), { off: busy })))
    .child(host.button(t, `bots-handover-refresh-${id}`, busy ? tr("Working…") : tr("Refresh"), (_e, cx) => host.browserAct(one.bot, { kind: "refresh" }, cx), { off: busy }))
    .child(div().flex_1())
    .child(host.button(t, `bots-handover-close-${id}`, tr("Close browser"), (_e, cx) => host.browserClose(one.bot, cx), { off: busy }))
    .child(host.button(t, `bots-handover-done-${id}`, tr("I'm done"), (_e, cx) => host.browserDone(one.bot, cx), { primary: true, off: busy }));
  return frame.child(head).children(words)
    .child(div().px(13).pt(9).child(shot))
    .child(typing).child(keys)
    .child(div().px(13).pt(8).pb(11).text_size(11.5).line_height("16px").text_color(t.dim).child(said.note));
}

/** The picture of a page as the chat's files have it, for the window to load. */
export const handoverShot = (one) => (one?.state === "waiting" && one.shot ? shotFile(one.shot) : null);
