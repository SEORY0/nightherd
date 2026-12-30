// The sidebar of the bots: who there is and what was said last, as in a list of
// chats, and below them the one button that leads to the terminals where the
// work goes on. `host` is the Bots view, `ui` is what gpui gives.

import { WORDS } from "./about.js";
import { away, briefly, worker } from "./coding.js";
import { tr } from "./i18n.js";
import { avatar, herd, lit, round } from "./look.js";
import { oneLine } from "./routines.js";
import { seek } from "./search.js";
import { structured } from "./transcript.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
/** Narrower than this the sidebar is a rail of pictures. */
const RAIL = 160;

export function isRail(host) {
  const width = host.node("bots-sidebar")?.size?.px;
  return typeof width === "number" && width < RAIL;
}

const search = (host, ui, t) => round(ui, t, "bots-search", I("search"), tr("Search or run"), () => host.app.run("app.palette"));
/** In a rail: the way to the search over memory and earlier conversations. */
const find = (host, ui, t) => round(ui, t, "bots-find-open", I("archive"), tr("Search memory and chats"), (_e, cx) => seek(host, "", cx), { on: host.onTop() && host.at().kind === "page" && host.at().id === "search" });
const make = (host, ui, t) => round(ui, t, "bots-side-new", I("plus"), tr("New bot, room or messenger"), (_e, cx) => host.go({ kind: "page", id: "new-bot" }, cx), { on: host.onTop() && String(host.at().id).startsWith("new-") });
/** Out of the rail again, to the width that the sidebar had. */
function widen({ app }) {
  const last = app.shared(JSON.stringify(["sidebar.width", app.shared("layout")]));
  app.run("layout.resize", { id: "bots-sidebar", px: last >= RAIL ? last : 268 });
}
const setup = (host, ui, t, size) => round(ui, t, "bots-settings", I("settings"), tr("Settings"), () => host.app.run("app.settings"), { size });

/** The first page, with how many things wait there for the person. */
function first(host, ui, t, size) {
  const { div } = ui, waiting = host.needs().length, at = host.at();
  return round(ui, t, "bots-first", "mods/bots/home.svg", waiting ? waiting === 1 ? tr("Overview: {n} thing needs you", { n: waiting }) : tr("Overview: {n} things need you", { n: waiting }) : tr("Overview"), (_e, cx) => host.go({ kind: "page", id: "home" }, cx), { size, on: at.kind === "page" && ["home", "automations", "channels", "connectors", "safety", "remote", "search", "diagnostics"].includes(at.id) })
    .when(waiting > 0, (el) => el.child(div().absolute().top(1).right(1).size(8).rounded(4).bg(t.blocked)));
}

/** Beside the window's own buttons. */
export class SideTop {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
  }

  view(t) {
    const { host, ui } = this, frame = ui.h_flex().id("bots-top").size_full().px(12).gap(9).items_center().justify_end();
    // A rail has no room for them here: its list begins with them.
    return isRail(host) ? frame : frame.child(search(host, ui, t)).child(make(host, ui, t));
  }
}

export class SideList {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    // One search over memory and earlier conversations. What it finds shows on the page.
    this.query = ui.InputState.new({ placeholder: tr("Search memory and chats") });
    this.query.on("change", (_e, cx) => cx.notify());
    this.query.on("submit", (_e, cx) => seek(host, this.query.value(), cx));
  }

  /** The field over the list. Enter searches; empty, it opens the search with its filters. */
  field(t) {
    const { h_flex, svg, Input } = this.ui, { host } = this, on = host.onTop() && host.at().kind === "page" && host.at().id === "search";
    return h_flex().id("bots-find-side").flex_none().mx(8).mb(8).h(32).pl(10).pr(4).gap(7).items_center().rounded(16).bg(on ? lit(t) : t.hover).tooltip(tr("Search memory and earlier conversations"))
      .child(this.ui.div().id("bots-find-side-go").flex_none().cursor_pointer().on_click((_e, cx) => seek(host, this.query.value(), cx)).child(svg(I("search")).size(13).text_color(t.muted)))
      .child(Input.new(this.query).flex_1().min_w(0).h(26).text_size(12.5).text_color(t.foreground));
  }

  view(t) {
    const { h_flex, v_flex } = this.ui, { host } = this, rail = isRail(host);
    const main = host.bots.find((bot) => bot.primary);
    const rows = [...host.bots.filter((bot) => bot !== main).map((bot) => ({ kind: "bot", one: bot })), ...host.rooms.map((room) => ({ kind: "room", one: room }))];
    const list = v_flex().id("bots-side").flex_1().min_h(0).px(rail ? 0 : 8).pb(8).gap(4).overflow_y_scrollbar().mode("hover");
    if (rail) {
      const centred = (child) => h_flex().flex_none().justify_center().child(child);
      return v_flex().size_full().min_h(0).child(list.pt(4).gap(6)
        .children([search(host, this.ui, t), find(host, this.ui, t), make(host, this.ui, t), first(host, this.ui, t)].map(centred))
        .children([...(main ? [{ kind: "bot", one: main }] : []), ...rows].map((row) => centred(this.mark(t, row))))
        .child(centred(setup(host, this.ui, t)))
        .child(centred(round(this.ui, t, "bots-widen", I("chevron-right"), tr("Expand sidebar"), () => widen(host), { bare: true }))));
    }
    const strip = host.strip(t, "bots-side-trouble");
    return v_flex().size_full().min_h(0).text_size(13)
      .child(this.field(t))
      .child(list.children(main ? [this.hero(t, { kind: "bot", one: main })] : []).children(rows.map((row) => this.row(t, row))).children(main || rows.length ? [] : [this.none(t)]))
      .children(strip ? [strip.mx(10).mb(6)] : []);
  }

  /** What is chosen, when it is what the window shows. */
  on({ kind, one }) {
    const at = this.host.at();
    return this.host.onTop() && at.kind === kind && at.id === one.id;
  }

  fresh({ kind, one }) {
    return this.on({ kind, one }) ? 0 : this.host.fresh(`${kind}:${one.id}`, one);
  }

  face(t, { kind, one }, size, on) {
    const under = on ? lit(t) : t.canvas;
    if (kind === "bot") return avatar(this.ui, t, one, this.host.mood(one.id), size, under);
    return herd(this.ui, t, this.host.bots.filter((bot) => one.members.includes(bot.id)), size, under);
  }

  mark(t, row) {
    const { div, h_flex } = this.ui, { kind, one } = row, on = this.on(row);
    return h_flex().id(`bots-side-${kind}-${one.id}`).relative().size(48).rounded(13).items_center().justify_center().cursor_pointer().tooltip(one.name)
      .when(on, (el) => el.bg(lit(t))).when(!on, (el) => el.hover((s) => s.bg(t.hover)))
      .on_click((_e, cx) => this.host.go({ kind, id: one.id }, cx)).child(this.face(t, row, 32, on))
      .when(this.fresh(row) > 0, (el) => el.child(div().absolute().top(5).right(5).size(8).rounded(4).bg(t.accent)));
  }

  /** The bot that the person talks to first: over the others, and larger. */
  hero(t, row) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { one } = row, on = this.on(row), fresh = this.fresh(row), [text, color] = this.line(t, row);
    return v_flex().id(`bots-side-bot-${one.id}`).flex_none().mb(10).pt(14).pb(11).px(12).gap(1).items_center().rounded(16).cursor_pointer()
      .when(on, (el) => el.bg(lit(t))).when(!on, (el) => el.hover((s) => s.bg(t.hover)))
      .on_click((_e, cx) => host.go({ kind: "bot", id: one.id }, cx))
      .child(this.face(t, row, 54, on))
      .child(h_flex().mt(9).max_w_full().gap(5).items_center().child(div().id("bots-side-main").flex_none().tooltip(tr("Your main bot")).child(svg("mods/bots/main-bot.svg").size(11).text_color(t.ansi3)))
        .child(div().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(one.name))
        .when(fresh > 0, (el) => el.child(host.news(t, fresh))))
      .child(div().max_w_full().truncate().text_size(12).text_color(color).child(text));
  }

  /** What a bot is at, or else what was said last. */
  line(t, { kind, one }) {
    const { last } = one, word = kind === "bot" ? this.host.status(one.id) : "";
    const [allow] = kind === "bot" ? this.host.approvalsOf(one.id) : [];
    if (allow && !allow.terminal) return [tr("Wants to use {tool}", { tool: allow.title || tr("a tool") }), t.blocked];
    if (word === "blocked") return [structured(one) ? tr("Needs you") : tr("Needs you in its terminal"), t.blocked];
    if (word === "error") return [one.session?.error || tr("Could not start"), t.blocked];
    const asked = kind === "bot" ? this.host.asks(one.id) : null;
    if (asked) return [asked.text, t.blocked];
    const jobs = kind === "bot" ? this.host.jobs(one.id) : [], [job] = jobs, here = jobs.find((one) => !away(one));
    if (job?.state === "blocked") return [tr("{name} needs you", { name: worker(this.host, job) }), t.blocked];
    if (word === "working") return [here ? tr("Working · {title}", { title: here.title }) : tr("Working…"), t.muted];
    // It waits for what it handed over.
    if (job) return [`${briefly(this.host, job)} · ${job.title}`, t.muted];
    if (last?.text) return [`${last.from === "user" ? `${tr("You")}: ` : kind === "room" || last.from !== one.id ? `${this.name(last.from)}: ` : ""}${oneLine(last.text)}`, t.muted];
    return [kind === "room" ? one.members.map((id) => this.name(id)).join(", ") || tr("Nobody yet") : one.about || tr(WORDS[word]), t.muted];
  }

  name(id) { return this.host.bots.find((bot) => bot.id === id)?.name ?? `@${id}`; }

  row(t, row) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { kind, one } = row;
    const on = this.on(row), fresh = this.fresh(row), [text, color] = this.line(t, row);
    const review = (one.pending_changes ?? 0) + (one.pending_facts ?? 0) + (one.proposed_routines ?? 0);
    return h_flex().id(`bots-side-${kind}-${one.id}`).flex_none().h(50).px(8).gap(10).items_center().rounded(12).cursor_pointer()
      .when(on, (el) => el.bg(lit(t))).when(!on, (el) => el.hover((s) => s.bg(t.hover)))
      .on_click((_e, cx) => host.go({ kind, id: one.id }, cx))
      .child(this.face(t, row, 34, on))
      .child(v_flex().flex_1().min_w(0).gap(1)
        .child(div().truncate().text_size(13).text_color(t.foreground).when(fresh > 0, (el) => el.font_semibold()).child(one.name))
        .child(div().truncate().text_size(12).text_color(color).child(text)))
      .when(review > 0, (el) => el.child(div().flex_none().size(7).rounded(4).bg(t.accent).tooltip(tr("{n} to review", { n: review }))))
      .when(fresh > 0, (el) => el.child(host.news(t, fresh)));
  }

  none(t) {
    const { div, v_flex, h_flex } = this.ui, { host } = this;
    if (host.daemon.state === "loading") return div();
    return v_flex().flex_none().px(10).pt(12).gap(12).text_size(12.5).line_height("18px").text_color(t.muted)
      .child(tr("A bot is an agent that keeps working when this window is closed: it answers, does jobs and runs routines."))
      .child(h_flex().child(host.button(t, "bots-side-first", tr("New bot"), (_e, cx) => host.go({ kind: "page", id: "new-bot" }, cx))));
  }
}

/** The way to the terminals, and what does not belong to one bot. */
export class SideFoot {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
  }

  /** What the button shows: the work of the bot whose chat is open, or else what goes on there. */
  says(t) {
    const { host } = this, next = host.next(), { n, asks } = host.going();
    if (next) {
      const { bot, job, word } = next;
      if (word === "blocked") return [tr("{name} needs you", { name: job ? worker(host, job) : bot.name }), t.blocked];
      return [job ? job.title : word === "done" ? tr("What {name} did", { name: bot.name }) : tr("{name} at work", { name: bot.name }), t.muted];
    }
    if (asks) return [asks === 1 ? tr("{n} needs you", { n: asks }) : tr("{n} need you", { n: asks }), t.blocked];
    return [n ? tr("{n} at work", { n }) : tr("Terminals and files"), t.muted];
  }

  view(t) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, rail = isRail(host), [text, color] = this.says(t), { n, asks } = host.going();
    const mark = h_flex().relative().size(34).flex_none().rounded(17).items_center().justify_center().bg(lit(t)).text_color(t.foreground).child(svg(I("terminal")).size(16))
      .when(n + asks > 0, (el) => el.child(div().absolute().top(-1).right(-1).size(10).rounded(5).p(2).bg(t.canvas).child(div().size(6).rounded(3).bg(asks ? t.blocked : t.working)
        .when(!asks, (dot) => dot.loop("opacity", { from: 0.4, to: 1, period: 1200 })))));
    const across = h_flex().id("bots-switch").items_center().rounded(22).cursor_pointer().role("button").accessibility_label(tr("Go to herdr: {text}", { text })).hover((s) => s.bg(t.hover)).on_click((_e, cx) => host.across(cx));
    if (rail) return h_flex().size_full().items_center().justify_center().child(across.p(5).tooltip(`herdr · ${text}`).child(mark));
    return h_flex().id("bots-foot").size_full().pl(9).pr(12).gap(8).items_center()
      .child(across.flex_1().min_w(0).h(44).pl(5).pr(12).gap(10).tooltip(tr("See the work in its terminals")).child(mark)
        .child(v_flex().flex_1().min_w(0).child(div().truncate().text_size(13).font_medium().text_color(t.foreground).child("herdr"))
          .child(div().truncate().text_size(11.5).text_color(color).child(text))))
      .child(first(host, this.ui, t, 32)).child(setup(host, this.ui, t, 32));
  }
}
