// A chat with a bot, or a room where several talk: what was said, what waits
// for the person, and the place to write. What neither of them said (a routine
// that began, a job that ended, another bot's question) is a card between the
// bubbles. `host` is the Bots view, `ui` is what gpui gives.

import { autonomies, setFolder } from "./about.js";
import { outgoing } from "./channels.js";
import { cardSaid, handoverCard, richCard, routineOf, routineSaid } from "./cards.js";
import { connectCard, connectOf } from "./connectors.js";
import { Choices } from "./choices.js";
import { agentOf, askedBy, away, logo, worker } from "./coding.js";
import { filesOf, pending } from "./composer.js";
import { slash } from "./library.js";
import { WIDE, avatar, card, chevron, desk, dropdown, edge, flip, lit, round, tilde } from "./look.js";
import { oneLine } from "./routines.js";
import { actionOf, draftCard, draftOf, draftWaits, heldCard, reviewSaid, ruleMenu } from "./safety.js";
import { TASK_WORDS, taskColor } from "./subagents.js";
import { endSaid, gist, head, jobSaid, pretty, progressSaid, reactors, steeredSaid, toolSays, toolsSay } from "./timeline.js";
import { clock, hints, moment, noticeOf, notices, runs, structured, typing } from "./transcript.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
const STATES = { queued: "Queued", delivering: "Delivering", delivered: "Delivered", failed: "Failed", cancelled: "Cancelled", blocked: "Not asked", pending: "Pending", lost: "Not queued", sending: "Sending…" };
const STEPS = { queued: "Queued", sent: "Sent", replied: "Answered", asked: "Asked", picked: "You answered", terminal_started: "Terminal started", delivering: "Typing it in", delivered: "Delivered", deferred: "Bot got busy, waiting", retrying: "Failed, trying again", failed: "Gave up", cancelled: "Cancelled", revoked: "Stopped while being typed in", recovered: "Queued again after a restart" };
/** The room between the chat and the edges of the page. */
const SIDE = 15;
/** What a routine asks and a job reports is folded from this many letters on. */
const LONG = 260;
/** So many jobs show over the place to write; the others are scrolled to. */
const JOBS = 3;
/** More tools than this in a row are folded into one line. */
const TOOLS = 3;
/** So many lines of what a bot asks to be allowed show on its card; the rest is in its details. */
const ACTION = 8;
/** What a message is reacted to with from here. Any other emoji is put on from the command line, or by a bot. */
export const EMOJI = ["👍", "👎", "❤️", "🎉", "😄", "👀", "🙏", "✅"];

export class Chat {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.over = null; // the message under the pointer
    this.copied = null; // the one whose text was just taken
    this.sure = null; // the routine whose Delete was clicked once on its card
    this.away = false; // whether the end is out of sight
    this.choices = new Choices(host, ui);
  }

  name(id) { return this.host.bots.find((one) => one.id === id)?.name ?? `@${id}`; }

  /** How wide a chat is here, and how much of that a bubble may take. */
  room() {
    const { host } = this, width = (host.size?.width ?? 700) / (host.app.settings()?.zoom ?? 1);
    // Beside the list of the dialog and of a tab.
    const own = host.part || host.narrow() ? width : width - 250;
    return Math.max(220, Math.min(WIDE, own - 2 * SIDE));
  }

  // What was said, in the same words for a bot's log and for a room

  /** One of a bot's messages: a bubble of the two that talk, or a card about something else. */
  ofBot(m) {
    if (m.choice) return this.choices.of(m);
    // What only a timeline has: the tools it used, what it asked to be allowed, and how a turn ended.
    if (m.tools || m.approval || m.ended || m.draft || m.job) return m;
    // The card of a routine that the bot made here. One that this window cannot read is the line the daemon wrote for that.
    if (m.routine) return routineOf(m.routine) ? { ...m, routine: routineOf(m.routine) } : { ...m, routine: null, quiet: String(m.routine.text ?? "A routine") };
    // Of what the bot wrote only an answer has a state of its own: that its turn failed.
    const { host } = this, one = {
      id: m.id, at: m.at, text: m.text ?? "", steps: m.steps, state: m.outgoing && !(m.kind === "reply" && m.state === "failed") ? null : m.state, error: m.error,
      // What a timeline's entry carries: its files, the reactions to it, and what names it to react to, to edit and to delete.
      entry: m.entry ?? null, files: m.files ?? [], reactions: m.reactions ?? [], reacts: Boolean(m.reacts), own: Boolean(m.own), edited: Boolean(m.edited), rich: m.rich, connect: connectOf(m.connect), handover: m.handover ?? null,
    };
    // The person took it back: that there was one stays, and nothing of what it said.
    if (m.deleted) return { ...one, quiet: `${m.from === "user" ? "You" : this.name(m.from)} deleted a message` };
    // The bot handed in no answer, so this is what its terminal showed: it may hold more than the answer, or less.
    if (m.screen) one.notes = ["Read off its terminal's screen: it handed in no answer"];
    if (m.partial) one.notes = [...(one.notes ?? []), "Not finished: its turn ended while it wrote this"];
    if (m.steered) one.notes = [steeredSaid(m.steered)].filter(Boolean);
    if (m.edited) one.notes = [...(one.notes ?? []), "Edited"];
    // The person asked it to go on: the words are the daemon's.
    if (m.continues) return { ...one, quiet: `You asked it to go on${m.state && m.state !== "delivered" ? ` · ${(STATES[m.state] ?? m.state).toLowerCase()}` : ""}` };
    // What the daemon asks by itself is no part of the conversation.
    if (m.kind === "reflection") return { ...one, quiet: `Asked what is worth remembering · ${(STATES[m.state] ?? m.state).toLowerCase()}` };
    if (m.kind === "notice") {
      const { title, text, bad } = noticeOf(m.text);
      return { ...one, text, card: { icon: I(bad ? "x" : "terminal"), title, note: "Nightherd", bad } };
    }
    // What the tools returned that it called from its answer: the daemon tells the bot, not the person.
    if (m.kind === "tool") return { ...one, text: m.text.replace(/^\[nightherd\]\s*/, ""), card: { icon: I("terminal"), title: "What its tools returned", note: "Nightherd" } };
    const from = host.bots.find((bot) => bot.id === m.from), to = host.bots.find((bot) => bot.id === m.to);
    if (m.room) return { ...one, card: { icon: I("layers"), title: `${m.from === "user" ? "You" : this.name(m.from)} in ${host.rooms.find((room) => room.id === m.room)?.name ?? m.room}`, note: "A room" } };
    // The job's own card has what came of it: here it is only said that the bot knows.
    if (m.kind === "task" && m.carded) {
      const what = m.title ? `"${m.title}"` : "its job", told = !m.state || m.state === "delivered";
      return { ...one, quiet: told ? `${this.name(m.to)} was told how ${what} ended` : `Telling ${this.name(m.to)} how ${what} ended · ${(STATES[m.state] ?? m.state).toLowerCase()}${m.error ? `: ${m.error}` : ""}` };
    }
    if (m.kind === "task") return { ...one, card: { icon: I("terminal"), title: m.title || "A job", note: m.cloud ? "Claude in the cloud" : m.coding ? "Coding agent" : "Subagent" } };
    if (m.kind === "routine") return { ...one, card: { icon: I("clock"), title: m.title || "A routine", note: "Routine" } };
    if (m.kind === "channel") return { ...one, whole: true, card: { icon: "mods/bots/chat.svg", title: `${m.from} from outside`, note: `in ${m.title}` } };
    if (m.kind === "handoff") return { ...one, card: { bot: from, title: `${this.name(m.from)} ${m.handed?.failed ? "could not finish a job" : "finished a job"}`, note: [m.handed?.by ? `Handed over by ${this.name(m.handed.by)}` : "Handed over", m.handed?.job].filter(Boolean).join(": "), bad: Boolean(m.handed?.failed) } };
    if (m.kind === "answer" && m.handOff) return { ...one, card: { bot: from, title: `${this.name(m.from)} ${m.failed ? "could not finish the job" : "is done with the job"}`, note: "Handed over", bad: Boolean(m.failed) } };
    if (m.handOff) return { ...one, card: { bot: m.outgoing ? to : from, title: m.outgoing ? `Handed a job to ${this.name(m.to)}` : `${this.name(m.from)} hands over a job`, note: "" } };
    if (m.kind === "answer") return { ...one, card: { bot: from, title: `${this.name(m.from)} answered`, note: m.title } };
    if (m.outgoing && m.to !== "user") return { ...one, card: { bot: to, title: `${m.kind === "question" ? "Asked" : "Told"} ${this.name(m.to)}`, note: "" } };
    if (!m.outgoing && m.from !== "user") return { ...one, card: { bot: from, title: m.kind === "question" ? `${this.name(m.from)} asks` : `${this.name(m.from)}`, note: "" } };
    return { ...one, who: m.from, mine: m.from === "user" };
  }

  /** One of a room's: whom it reached is said only where it did not. */
  ofRoom(m, room) {
    // The card of a routine that a bot made in this room: the daemon's, as in the chat with a bot.
    if (m.routine) return routineOf(m.routine) ? { id: m.message_id, at: m.created_at, text: "", who: m.from, routine: routineOf(m.routine) } : { id: m.message_id, at: m.created_at, text: "", quiet: String(m.routine.text ?? "A routine") };
    const targets = m.targets ?? [], says = (x) => `@${x.bot} ${(STATES[x.state] ?? x.state).toLowerCase()}${x.last_error && x.state !== "delivered" ? `: ${x.last_error}` : ""}`;
    const late = targets.filter((x) => !["blocked", "delivered"].includes(x.state));
    const about = [m.hop > 0 ? `Passed on ${m.hop} ${m.hop === 1 ? "time" : "times"}` : "", m.to_default_host ? "To the host, for it mentions nobody" : "", ...targets.filter((x) => x.state !== "blocked").map(says)];
    return {
      id: m.message_id, at: m.created_at, text: m.text ?? "", who: m.via ? `${m.via.messenger}:${m.via.from}` : m.from, mine: m.from === "user" && !m.via,
      // With the room's timeline: who reacted, and what a bot showed there in its turn. Only the person's own are changed and taken back.
      entry: m.entry ?? null, files: m.deleted ? [] : m.attachments ?? [], reactions: m.reactions ?? [], reacts: Boolean(m.entry) && !m.deleted, own: Boolean(m.entry) && m.from === "user" && !m.via && !m.deleted, rich: m.card,
      notes: [m.edited && !m.deleted ? "Edited" : "", m.mentions_user && !m.deleted ? "Addressed to you" : ""].filter(Boolean), quiet: m.deleted ? `${m.from === "user" && !m.via ? "You" : this.name(m.from)} deleted a message` : null,
      // Somebody outside wrote it, and not the person whose room it is.
      label: m.via ? `${m.via.from} from outside, in ${m.via.link} on ${m.via.messenger}` : null,
      late: late.map(says), bad: late.some((x) => x.state === "failed" || x.state === "lost"), warns: notices(m, room), about: about.filter(Boolean),
    };
  }

  // Drawing what was said

  /** What can be done with a message, beside it while the pointer is there. */
  actions(t, one) {
    const { div, h_flex } = this.ui, { host } = this, has = Boolean(one.steps?.length || one.about?.length), steps = `steps-${one.id}`;
    const small = (id, icon, label, onClick, on = false) => round(this.ui, t, `${id}-${one.id}`, icon, label, onClick, { size: 26, glyph: 14, bare: true, on });
    const words = one.text || (one.rich ? cardSaid(one.rich) : ""), sure = Boolean(one.entry) && host.deleting === one.entry, menu = `bots-react-${one.id}`;
    // An emoji of the person's own on it is taken off by the same choice.
    const mine = (emoji) => (one.reactions ?? []).some((each) => each.emoji === emoji && each.by?.includes("user"));
    const react = () => dropdown(this.ui, t, host.menus, menu, small("bots-react", "mods/bots/react.svg", "React", (_e, cx) => flip(host.menus, menu, cx), host.menus.open === menu),
      EMOJI.map((emoji) => ({ key: emoji, label: emoji, on: mine(emoji), pick: (cx) => host.react(one, emoji, cx) })), { width: 96 });
    return h_flex().flex_none().gap(2).items_center()
      .children(one.reacts && one.entry ? [react()] : [])
      .children(one.own && one.entry ? [
        small("bots-edit", I("square-pen"), "Edit", (_e, cx) => host.beginEdit(one, cx)),
        small("bots-delete", sure ? I("check") : "mods/bots/trash.svg", sure ? "Delete it for good" : "Delete", (_e, cx) => host.remove(one, cx), sure),
      ] : [])
      .when(Boolean(words), (el) => el.child(small("bots-copy", this.copied === one.id ? I("check") : "mods/bots/copy.svg", this.copied === one.id ? "Copied" : "Copy", (_e, cx) => {
        cx.write_to_clipboard(words);
        this.copied = one.id;
        cx.notify();
        cx.timer.after(1500, (cx) => { if (this.copied === one.id) { this.copied = null; cx.notify(); } });
      })))
      .when(has, (el) => el.child(small("bots-steps", I("clock"), "How it got there", (_e, cx) => host.toggle(steps, cx), host.open.has(steps))))
      .child(div().flex_none().px(4).text_size(11.5).text_color(t.dim).child(clock(one.at)));
  }

  /** Below a message: that it did not arrive, whom it did not reach, and how it went when the person asks. */
  foot(t, one) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, steps = `steps-${one.id}`, open = host.open.has(steps);
    const lines = [], line = (text, color) => div().text_size(11.5).line_height("16px").text_color(color).child(text);
    if (one.state && one.state !== "delivered") {
      const bad = ["failed", "blocked", "lost"].includes(one.state);
      lines.push(h_flex().id(`bots-${steps}`).when(Boolean(one.steps), (el) => el.cursor_pointer().tooltip("How it got there").on_click((_e, cx) => host.toggle(steps, cx))).child(line(`${one.choice ? "Your answer: " : ""}${STATES[one.state] ?? one.state}${one.error ? `: ${one.error}` : ""}`, bad ? t.blocked : t.muted)));
    }
    lines.push(...(one.notes ?? []).map((text) => line(text, t.dim)), ...(one.late ?? []).map((text) => line(text, one.bad ? t.blocked : t.muted)), ...(one.warns ?? []).map((text) => line(text, t.blocked)));
    if (open) lines.push(...(one.steps ?? []).map((s) => line(`${clock(s.at)}  ${STEPS[s.event] ?? s.event}${s.error ? `: ${s.error}` : ""}`, t.dim)), ...(one.about ?? []).map((text) => line(text, t.dim)));
    return lines.length ? [v_flex().px(8).pt(3).gap(1).when(Boolean(one.mine), (el) => el.items_end()).children(lines)] : [];
  }

  bubble(t, one, { up, down, most }) {
    const { host } = this, { mine } = one, joined = 6, whole = 20;
    const [before, after] = [up ? joined : whole, down ? joined : whole];
    // Files alone lie closer to the edge of their bubble than words do.
    const files = one.files ?? [], bare = files.length > 0 && !one.text.trim();
    return this.ui.v_flex().min_w(0).max_w(most).px(bare ? 7 : 14).py(bare ? 7 : 9).gap(7).rounded(whole).bg(mine ? lit(t) : card(t)).border_1().border_color(mine ? lit(t) : edge(t))
      .when(Boolean(mine), (el) => el.rounded_tr(before).rounded_br(after)).when(!mine, (el) => el.rounded_tl(before).rounded_bl(after))
      .children(files.length ? [filesOf(host, this.ui, t, one.id, files, most - (bare ? 16 : 30))] : [])
      .children(host.body(t, one.id, one.text));
  }

  /** Who reacted to a message with what, below it. A press puts the person's own on it, or takes it off again. */
  reactions(t, one) {
    const { div, h_flex } = this.ui, { host } = this, all = (one.reactions ?? []).filter((each) => each?.emoji && each.by?.length);
    if (!all.length) return [];
    return [h_flex().id(`bots-reactions-${one.id}`).px(6).pt(4).gap(4).flex_wrap().children(all.map((each, i) => {
      const mine = each.by.includes("user");
      return h_flex().id(`bots-reaction-${one.id}-${i}`).flex_none().h(24).px(8).gap(5).items_center().rounded(12).bg(mine ? lit(t) : card(t)).border_1().border_color(mine ? t.input : edge(t))
        .tooltip(`${reactors(each.by, (id) => this.name(id))} reacted with ${each.emoji}`)
        .when(Boolean(one.reacts && one.entry), (el) => el.cursor_pointer().hover((s) => s.bg(lit(t))).on_click((_e, cx) => host.react(one, each.emoji, cx)))
        .child(div().text_size(13).child(each.emoji)).child(div().text_size(11.5).text_color(t.muted).child(String(each.by.length)));
    }))];
  }

  /** A message of the person's own while they change it: where it is written, and what becomes of it. One with a secret in it is held back as one that is sent. */
  editor(t, one, most) {
    const { div, h_flex, v_flex, Textarea } = this.ui, { host } = this, { state, held } = host.editing, busy = host.doing.has("edit"), text = state.value().trim();
    const off = busy || (!text && !one.files?.length) || text === host.editing.was;
    return v_flex().id(`bots-editing-${one.id}`).w(most).rounded(16).bg(card(t)).border_1().border_color(held ? t.blocked : t.input)
      // Its files stay as they are: only the words are changed.
      .children(one.files?.length ? [this.ui.div().px(9).pt(9).child(filesOf(host, this.ui, t, one.id, one.files, most - 20))] : [])
      .child(Textarea.new(state).w_full().px(12).py(9).text_size(14).line_height("20px").text_color(t.foreground))
      .when(Boolean(held), (el) => el.child(div().id("bots-editing-held").px(13).pb(4).text_size(12).line_height("17px").text_color(t.blocked)
        .child(`Not saved: this looks like it has a secret in it${held.length ? ` (${held.join(", ")})` : ""}. Take it out, or save it as it is.`)))
      .child(h_flex().px(9).pb(9).gap(6).items_center().justify_end()
        .child(host.button(t, "bots-edit-cancel", "Cancel", (_e, cx) => host.cancelEdit(cx), { off: busy }))
        .children(held ? [host.button(t, "bots-edit-anyway", "Save anyway", (_e, cx) => host.saveEdit(cx, true), { off })] : [])
        .child(host.button(t, "bots-edit-save", busy ? "Saving…" : "Save", (_e, cx) => host.saveEdit(cx), { primary: true, off })));
  }

  /** One tool that the bot used: its name, what it was called with, how it went and how long it took. Opened: all it was given, and the start of what it returned. */
  tool(t, one) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, key = `tool-${one.id}`, open = host.open.has(key), bad = one.status === "failed";
    const part = (name, text, cut) => {
      const { text: start, left } = head(text);
      return v_flex().min_w(0).child(div().px(10).pt(6).text_size(11).font_medium().text_color(t.dim).child(name))
        .child(host.lines(t, start || "Nothing").border_t(0).pt(3))
        .when(left > 0 || cut, (el) => el.child(div().px(10).pb(6).text_size(11).text_color(t.dim).child(left > 0 ? `${left} more ${left === 1 ? "line" : "lines"}` : "The rest was cut")));
    };
    return v_flex().min_w(0)
      .child(h_flex().id(`bots-${key}`).h(30).px(10).gap(7).items_center().rounded(9).cursor_pointer().hover((s) => s.bg(t.hover)).on_click((_e, cx) => host.toggle(key, cx))
        .child(div().flex_none().when(one.status === "running", (el) => el.loop("opacity", { from: 0.35, to: 1, period: 1100 }))
          .child(svg(I(bad ? "x" : one.status === "running" ? "terminal" : "check")).size(13).text_color(bad ? t.blocked : t.muted)))
        .child(div().flex_none().max_w(220).truncate().text_size(12.5).font_medium().text_color(t.foreground).child(one.name))
        .child(div().flex_1().min_w(0).truncate().text_size(12.5).text_color(t.muted).child(gist(one.input)))
        .child(div().flex_none().text_size(11.5).text_color(bad ? t.blocked : t.dim).child(toolSays(one)))
        .child(svg(I(open ? "chevron-down" : "chevron-right")).size(12).flex_none().text_color(t.dim)))
      .when(open, (el) => el.child(v_flex().mx(4).mb(4).rounded(9).bg(t.hover)
        .child(part(one.daemon ? "Given to Nightherd's tool" : "Given", pretty(one.input), one.cut.input))
        .when(one.status !== "running", (el) => el.child(part("Returned", one.output ?? "", one.cut.output)))));
  }

  /** The tools a bot used one after the other: a line for each, or one line for all where there are many. */
  tools(t, one, most) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, key = `card-${one.id}`, many = one.tools.length > TOOLS, open = !many || host.open.has(key);
    return v_flex().id(`bots-${one.id}`).w(most).p(3).rounded(13).bg(card(t)).border_1().border_color(edge(t))
      .when(many, (el) => el.child(h_flex().id(`bots-${key}`).h(30).px(10).gap(7).items_center().rounded(9).cursor_pointer().hover((s) => s.bg(t.hover)).on_click((_e, cx) => host.toggle(key, cx))
        .child(svg(I("terminal")).size(13).flex_none().text_color(t.muted))
        .child(div().flex_1().min_w(0).truncate().text_size(12.5).text_color(t.muted).child(toolsSay(one.tools)))
        .child(svg(I(open ? "chevron-down" : "chevron-right")).size(12).flex_none().text_color(t.dim))))
      .when(open, (el) => el.children(one.tools.map((tool) => this.tool(t, tool))));
  }

  /**
   * What the bot asked to be allowed: the exact action, why the safety review passed it on, a yes and a no while it waits, and what came of it after.
   * All of its arguments show when asked for. Where a rule would change what happens to it the next time, the card offers to add one.
   */
  allowing(t, one, most) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { id, tool, args, reason, review, state, because, cut, subagent } = one.approval;
    const key = `details-${id}`, open = host.open.has(key), waits = state === "pending", busy = host.doing.has(`need:${id}`), bot = host.item(host.selected);
    const came = { allowed: "Allowed", denied: because ? `Denied: ${because}` : "Denied", expired: "Expired: nobody waits for it any more" }[state] ?? state;
    const about = reason.length > LONG && !open ? `${reason.slice(0, LONG).trimEnd()}…` : reason, { text, left } = head(pretty(args), 60);
    // The action as it is: a command in full, of anything else its first lines. Details has all that the tool was given.
    const action = head(actionOf(args), ACTION), why = reviewSaid(review), whole = action.left === 0 && !cut && action.text === pretty(args);
    return v_flex().id(`bots-approval-${id}`).w(most).rounded(16).bg(card(t)).border_1().border_color(waits ? t.input : edge(t))
      .child(h_flex().px(13).pt(11).gap(10).items_center()
        .child(waits && bot ? avatar(this.ui, t, bot, "blocked", 22, card(t)) : svg(I(state === "allowed" ? "check" : "x")).size(15).flex_none().text_color(state === "allowed" ? t.muted : t.blocked))
        .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(waits ? `Wants to use ${tool}` : tool))
        .when(!waits, (el) => el.child(div().flex_none().max_w(300).truncate().text_size(12).text_color(state === "allowed" ? t.muted : t.blocked).child(came))))
      // One of a subagent's says whose it is: the bot itself asked for nothing.
      .when(Boolean(subagent), (el) => el.child(div().id(`bots-approval-whose-${id}`).px(13).pt(5).text_size(12.5).line_height("18px").text_color(t.muted).child(askedBy(host, subagent).text)))
      .when(Boolean(about), (el) => el.child(div().px(13).pt(5).text_size(12.5).line_height("18px").text_color(t.muted).child(about)))
      .when(!open && Boolean(action.text), (el) => el.child(v_flex().id(`bots-approval-action-${id}`).mx(9).mt(8).rounded(9).bg(t.hover).child(host.lines(t, action.text).border_t(0))
        .when(action.left > 0, (el) => el.child(div().px(10).pb(6).text_size(11).text_color(t.dim).child(`${action.left} more ${action.left === 1 ? "line" : "lines"} in Details`)))))
      .when(open, (el) => el.child(v_flex().mx(9).mt(8).rounded(9).bg(t.hover).child(host.lines(t, text || "It gave no arguments").border_t(0))
        .when(left > 0 || cut, (el) => el.child(div().px(10).pb(6).text_size(11).text_color(t.dim).child(left > 0 ? `${left} more lines` : "The rest was cut")))))
      .when(Boolean(why), (el) => el.child(div().id(`bots-approval-why-${id}`).px(13).pt(7).text_size(12).line_height("17px").text_color(t.muted).child(why)))
      .child(h_flex().px(9).pt(8).pb(9).gap(6).items_center()
        .children(whole ? [] : [host.chip(t, `bots-approval-details-${id}`, open ? "Hide details" : "Details", (_e, cx) => host.toggle(key, cx), open)])
        .children(waits ? ruleMenu(host, this.ui, t, one.approval, bot) : [])
        .child(div().flex_1())
        .when(waits, (el) => el.child(host.button(t, `bots-approval-deny-${id}`, "Deny", (_e, cx) => host.decide(id, false, cx), { off: busy }))
          .child(host.button(t, `bots-approval-allow-${id}`, "Allow", (_e, cx) => host.decide(id, true, cx), { primary: true, off: busy }))));
  }

  /**
   * A job that the bot handed over, from its start to its report: what it is, whose work it is and how that runs, where it stands,
   * and what came of it. One in a terminal is watched there; of the others the page of jobs has all there is.
   */
  job(t, one, most) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { job } = one, bot = host.selected.id, agent = agentOf(host, job.harness), said = jobSaid(job, agent.name);
    const key = `card-${one.id}`, long = job.report.length > LONG, open = !long || host.open.has(key), stopping = host.doing.has(`stop:${job.id}`);
    const terminal = host.taskTerminal(job.id), color = said.bad || said.waits ? t.blocked : t.muted;
    const line = (id, text, tone = t.muted) => div().id(`bots-jobcard-${id}-${job.id}`).px(13).pt(5).text_size(12.5).line_height("18px").text_color(tone).child(text);
    const look = terminal ? host.button(t, `bots-jobcard-open-${job.id}`, said.waits ? "Respond" : "Watch", () => host.watch(bot, job.id), { primary: said.waits })
      : host.chip(t, `bots-jobcard-open-${job.id}`, "Details", (_e, cx) => host.see(bot, "jobs", cx, job.id));
    return v_flex().id(`bots-jobcard-${job.id}`).w(most).rounded(16).bg(card(t)).border_1().border_color(said.waits ? t.input : edge(t))
      .child(h_flex().px(13).pt(11).gap(10).items_center()
        .child(agent.icon && !job.cloud ? logo(this.ui, agent, 15).text_color(t.muted) : svg(job.cloud ? "mods/bots/cloud.svg" : I("terminal")).size(15).flex_none().text_color(t.muted))
        .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(job.title || "A job"))
        .child(h_flex().flex_none().gap(6).items_center().child(host.dot(t, taskColor(job.state)).size(6)).child(div().text_size(12).text_color(color).child(said.state))))
      .child(line("who", [said.who, said.how].filter(Boolean).join(" · ")))
      .when(Boolean(said.line), (el) => el.child(line("progress", said.line, t.dim).truncate()))
      // What it asks is a card of its own here, below this one.
      .when(said.waits && !terminal, (el) => el.child(line("waits", "It waits for you: what it asks is in this chat.", t.blocked)))
      .when(Boolean(job.error), (el) => el.child(line("error", job.error, said.bad ? t.blocked : t.muted)))
      .when(Boolean(job.report), (el) => el.child(v_flex().id(`bots-jobcard-report-${job.id}`).mx(9).mt(8).px(10).py(8).gap(7).rounded(9).bg(t.hover)
        .when(long, (el) => el.cursor_pointer().on_click((_e, cx) => host.toggle(key, cx)))
        .children(open ? host.body(t, one.id, job.report) : [div().text_size(12.5).line_height("18px").text_color(t.muted).child(`${oneLine(job.report).slice(0, 190).trimEnd()}…`)])
        .when(job.cut && open, (el) => el.child(div().text_size(11).text_color(t.dim).child("The rest was cut: Details has all of it")))))
      .child(h_flex().px(9).pt(8).pb(9).gap(6).items_center()
        .child(look)
        .children(long ? [host.chip(t, `bots-jobcard-fold-${job.id}`, open ? "Fold the report" : "The whole report", (_e, cx) => host.toggle(key, cx), open)] : [])
        .child(div().flex_1())
        .children(said.open ? [host.button(t, `bots-jobcard-stop-${job.id}`, stopping ? "Stopping…" : "Stop", (_e, cx) => host.stop({ id: bot }, { id: job.id }, cx), { off: stopping })] : []));
  }

  /** What a button on a routine's card does: the daemon's command of that name, and then all that shows the routine is read again. */
  routineDo(one, action, cx) {
    const { host } = this;
    this.sure = null;
    host.act(cx, `routine:${one.id}`, async () => {
      try {
        await host.botd(["routine", action, one.id]);
      } finally {
        // The card follows the routine by itself where the chat is followed; a room's is read again.
        await host.overview();
        if (host.selected?.kind === "room") await host.converse();
      }
    });
  }

  /**
   * A routine that a bot made in this chat, where the person asked for it: what it is called, when it runs and where its reports go,
   * and what can be done about it here. Deleting takes two clicks. One with a script of its own is accepted on its page, where the script is.
   */
  routine(t, one, most) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { routine } = one, said = routineSaid(routine, host.rooms), busy = host.doing.has(`routine:${routine.id}`);
    const look = (_e, cx) => host.go({ kind: "page", id: "automations", open: routine.id }, cx), tone = routine.state === "active" ? "done" : routine.state === "proposed" ? "blocked" : "idle";
    const button = ({ action, label, review, primary }) => review ? host.button(t, `bots-routinecard-review-${routine.id}`, label, look, { primary: true })
      : action === "delete" && this.sure !== routine.id ? host.button(t, `bots-routinecard-delete-${routine.id}`, label, (_e, cx) => { this.sure = routine.id; cx.notify(); }, { off: busy })
        : host.button(t, `bots-routinecard-${action === "delete" ? "sure" : action}-${routine.id}`, action === "delete" ? "Really delete?" : label, (_e, cx) => this.routineDo(routine, action, cx), { primary, off: busy });
    const line = (text, tone = t.muted) => div().px(13).pt(5).text_size(12.5).line_height("18px").text_color(tone).child(text);
    return v_flex().id(`bots-routinecard-${routine.id}`).w(most).rounded(16).bg(card(t)).border_1().border_color(routine.state === "proposed" ? t.input : edge(t))
      .child(h_flex().px(13).pt(11).gap(10).items_center()
        .child(svg(I("clock")).size(15).flex_none().text_color(t.muted))
        .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(said.gone ? t.muted : t.foreground).child(routine.name))
        .child(h_flex().flex_none().gap(6).items_center().child(host.dot(t, tone).size(6)).child(div().text_size(12).text_color(t.muted).child(said.state))))
      .children(said.lines.map((text) => line(text)))
      .children(said.notes.map((text) => line(text, t.blocked)))
      .child(h_flex().px(9).pt(8).pb(9).gap(6).items_center().flex_wrap()
        .children(said.buttons.map(button))
        .child(div().flex_1())
        .children(said.gone ? [] : [host.chip(t, `bots-routinecard-open-${routine.id}`, "Details", look)]));
  }

  /** How a turn ended that did not end as it should, and the way on from one that failed or was cut off. Not from one that the person stopped. */
  ended(t, one, width) {
    const { div, h_flex } = this.ui, { host } = this, { text, bad } = endSaid(one.ended), bot = host.selected.id;
    return h_flex().id(`bots-msg-${one.id}`).w(width).gap(10).justify_center().items_center()
      .child(div().min_w(0).text_size(11.5).line_height("16px").text_color(bad ? t.blocked : t.dim).child(`${text} · ${clock(one.at)}`))
      .when(one.ended.goesOn, (el) => el.child(host.button(t, "bots-continue", host.doing.has(`continue:${bot}`) ? "Continuing…" : "Continue", (_e, cx) => host.goOn(bot, cx), { off: host.doing.has(`continue:${bot}`) })));
  }

  /** What is no part of the talk itself, folded where it is long. */
  aside(t, one, most) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { icon, bot, title, note } = one.card, key = `card-${one.id}`;
    const long = !one.whole && one.text.length > LONG, open = !long || host.open.has(key), bad = Boolean(one.card.bad) || /^\*\*(Failed|No answer)\*\*/.test(one.text);
    return v_flex().w(most).rounded(16).bg(card(t)).border_1().border_color(edge(t))
      .child(h_flex().id(`bots-${key}`).px(13).pt(11).pb(long && !open ? 0 : 8).gap(10).items_center().when(long, (el) => el.cursor_pointer().on_click((_e, cx) => host.toggle(key, cx)))
        .child(bot ? avatar(this.ui, t, bot, "idle", 22, card(t)) : svg(icon).size(15).flex_none().text_color(bad ? t.blocked : t.muted))
        .child(h_flex().flex_1().min_w(0).gap(7).items_center().child(div().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(title))
          .when(Boolean(note), (el) => el.child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(note))))
        .when(long, (el) => el.child(svg(I(open ? "chevron-down" : "chevron-right")).size(13).flex_none().text_color(t.dim))))
      .child(open ? v_flex().px(13).pb(12).gap(7).children(one.files?.length ? [filesOf(host, this.ui, t, one.id, one.files, most - 28)] : []).children(host.body(t, one.id, one.text))
        : div().px(13).pt(5).pb(12).text_size(12.5).line_height("18px").text_color(t.muted).child(`${oneLine(one.text).slice(0, 190).trimEnd()}…`));
  }

  message(t, one, { up, down, width, faces }) {
    const { div, h_flex, v_flex } = this.ui, { host } = this;
    if (one.quiet) return h_flex().id(`bots-msg-${one.id}`).w(width).justify_center().text_size(11.5).text_color(t.dim).child(`${one.quiet} · ${clock(one.at)}`);
    if (one.ended) return this.ended(t, one, width);
    const mine = Boolean(one.mine), most = Math.round((width - (faces ? 36 : 0)) * (width < 420 ? 0.86 : 0.78)), bot = host.bots.find((other) => other.id === one.who);
    const editing = Boolean(one.entry) && host.editing?.entry === one.entry && host.editing.key === `${host.selected.kind}:${host.selected.id}`;
    const said = v_flex().flex_initial().min_w(0).when(mine, (el) => el.items_end()).when(!mine, (el) => el.items_start())
      .when(Boolean(faces && !mine && !up), (el) => el.child(div().px(12).pb(3).max_w(most).truncate().text_size(11.5).text_color(t.muted).child(one.label ?? bot?.name ?? `@${one.who}`)))
      .child(editing ? this.editor(t, one, most) : one.handover ? handoverCard(host, this.ui, t, one.id, one.handover, most) : one.connect ? connectCard(host, this.ui, t, one.id, one.connect, one.rich, most) : one.rich ? richCard(host, this.ui, t, one.id, one.rich, most, bot ?? host.item(host.selected)) : one.tools ? this.tools(t, one, most) : one.job ? this.job(t, one, most) : one.routine ? this.routine(t, one, most) : one.approval ? this.allowing(t, one, most) : one.draft ? draftCard(host, this.ui, t, draftOf(one.draft, host.selected.id), { width: most }) : one.choice ? this.choices.card(t, one, most) : one.card ? this.aside(t, one, most) : this.bubble(t, one, { up, down, most })).children(this.reactions(t, one)).children(this.foot(t, one));
    // Nothing to copy from what is no text.
    const beside = !one.tools && !one.approval && !one.draft && !one.job && !one.routine && !editing && (this.over === one.id || host.open.has(`steps-${one.id}`) || host.menus.open === `bots-react-${one.id}` || (Boolean(one.entry) && host.deleting === one.entry)) ? [this.actions(t, one)] : [];
    const face = faces && !mine ? [div().flex_none().w(28).child(down ? div() : bot ? avatar(this.ui, t, bot, "idle", 28, t.background) : h_flex().size(28).rounded(14).bg(card(t)).items_center().justify_center().child(this.ui.svg("mods/bots/chat.svg").size(14).text_color(t.muted)))] : [];
    return h_flex().id(`bots-msg-${one.id}`).w(width).gap(8).when(mine, (el) => el.justify_end())
      // What a search led here for stands out.
      .when(host.isSought(one), (el) => el.py(4).rounded(14).bg(t.hover))
      .when(face.length > 0, (el) => el.items_end()).when(!face.length, (el) => el.items_center())
      .on_hover((over, cx) => { if (over ? this.over !== one.id : this.over === one.id) { this.over = over ? one.id : null; cx.notify(); } })
      .children(mine ? beside : face).child(said).children(mine ? [] : beside);
  }

  /**
   * That the bot is at it, and the way to where that can be seen. Without a terminal there is no such place: what it writes and does comes here
   * as it happens. One in a terminal says here what its program reports of its work. While all of it is being stopped, that is what it says.
   */
  working(t, bot) {
    const { div, h_flex } = this.ui, { host } = this, dot = (i) => div().size(6).rounded(3).bg(t.muted).loop("opacity", { from: 0.25, to: 1, period: 900 + i * 180 });
    const stopping = host.stopping(bot.id), about = stopping ? "" : progressSaid(host.live(bot.id)?.status);
    if (structured(bot)) return h_flex().id("bots-working").flex_none().h(38).px(14).gap(10).items_center().rounded(19).bg(card(t)).border_1().border_color(edge(t))
      .child(h_flex().gap(4).items_center().children([0, 1, 2].map(dot))).child(div().text_size(12.5).text_color(t.muted).child(stopping ? "Stopping…" : "Working"));
    return h_flex().id("bots-working").flex_none().max_w_full().h(38).px(14).gap(10).items_center().rounded(19).bg(card(t)).border_1().border_color(edge(t)).cursor_pointer().hover((s) => s.bg(lit(t)))
      .tooltip("Watch it in its terminal").on_click(() => host.watch(bot.id))
      .child(h_flex().flex_none().gap(4).items_center().children([0, 1, 2].map(dot))).child(div().flex_none().text_size(12.5).text_color(t.muted).child(stopping ? "Stopping…" : "Watch"))
      .when(Boolean(about), (el) => el.child(div().min_w(0).truncate().text_size(12.5).text_color(t.dim).child(about)))
      .child(chevron(this.ui, t));
  }

  /** What an empty chat says of its bot. */
  greeting(t, bot) {
    const { div, v_flex } = this.ui, { host } = this;
    return v_flex().flex_none().w_full().items_center().gap(6).pt(70)
      .child(avatar(this.ui, t, bot, host.mood(bot.id), 72, t.background))
      .child(div().pt(8).text_size(18).font_semibold().text_color(t.foreground).child(bot.name))
      .child(div().max_w(380).text_center().text_size(13).line_height("20px").text_color(t.muted).child(bot.about || (bot.primary ? "Your main bot. It answers what it can, asks your other bots, and hands coding work to the agent you chose."
        : structured(bot) ? "Write to it below. It works also while this window is closed, and asks here before it uses a tool."
          : "Write to it below. It works in a terminal of its own, also while this window is closed.")))
      .child(div().pt(6).text_size(12).text_color(t.dim).child("Nothing said yet."));
  }

  // Over the place to write

  /** Something that waits for the person: what it is, and what to do about it. */
  asks(t, id, { mark, title, text, button, buttons = [button] }) {
    const { div, h_flex, v_flex } = this.ui;
    return h_flex().id(id).flex_none().w_full().pl(15).pr(11).py(11).gap(13).items_center().rounded(20).bg(card(t)).border_1().border_color(edge(t)).shadow_md()
      .child(mark).child(v_flex().flex_1().min_w(0).gap(1).child(div().truncate().text_size(13).font_medium().text_color(t.foreground).child(title))
        .child(div().text_size(12).line_height("17px").text_color(t.muted).child(text))).child(h_flex().flex_none().gap(6).items_center().children(buttons));
  }

  /** What the bot waits to be allowed, each with its yes and its no. One that it asks in a terminal can be looked at there first. */
  approvals(t, item, shows) {
    const { host } = this;
    // What its timeline has is a card in the chat, where it was asked.
    return host.approvalsOf(item.id).filter((one) => !host.line?.ids.has(one.id)).map((one) => {
      const busy = host.doing.has(`need:${one.id}`), button = (key, label, onClick, primary = false) => host.button(t, `bots-approval-${key}-${one.id}`, label, onClick, { primary, off: busy });
      const about = one.text.length > LONG ? `${one.text.slice(0, LONG).trimEnd()}…` : one.text;
      return this.asks(t, `bots-approval-${one.id}`, {
        // One of a subagent's says whose it is.
        mark: avatar(this.ui, t, item, "blocked", 30, card(t)), title: one.terminal ? `${item.name} needs you` : `${one.subagent ? `${askedBy(host, one.subagent).who} of ${item.name}` : item.name} wants to use ${one.title || "a tool"}`,
        text: [one.subagent?.title ? `For "${one.subagent.title}"` : "", about].filter(Boolean).join(": ") || (one.terminal ? "It asks for permission in its terminal." : "It waits until you say yes or no."),
        buttons: [...(one.terminal ? [button("open", shows ? "Go there" : "Look", () => host.watch(item.id))] : []),
          button("deny", "Deny", (_e, cx) => host.decide(one.id, false, cx)), button("allow", "Allow", (_e, cx) => host.decide(one.id, true, cx), true)],
      });
    });
  }

  /** Its session could not be opened: why, and the way on. The daemon starts no terminal in its place by itself. */
  failed(t, item) {
    const { host } = this, busy = host.doing.has(`bot:${item.id}`);
    return this.asks(t, "bots-failed", {
      mark: avatar(this.ui, t, item, "blocked", 30, card(t)), title: `${item.name} could not start`, text: item.session?.error || "Its program could not be started without a terminal.",
      button: host.button(t, "bots-failed-terminal", "Run it in a terminal", (_e, cx) => host.act(cx, `bot:${item.id}`, async () => {
        await host.botd(["bot", "update", item.id, "--driver", "terminal"]);
        await host.overview();
      }), { off: busy }),
    });
  }

  /** The jobs of a bot that are under way. Each leads to the terminal where it is done, or to what is known of it. */
  jobs(t, bot) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, jobs = host.jobs(bot.id);
    if (!jobs.length) return [];
    const row = (task) => {
      // One without a terminal has no place to be watched: what it asks is in this chat, and the page of jobs has the rest.
      const agent = agentOf(host, task.harness), waits = task.state === "blocked", apart = structured(task), go = (_e, cx) => (apart ? host.see(bot.id, "jobs", cx, task.id) : host.watch(bot.id, task.id));
      return h_flex().id(`bots-job-${task.id}`).flex_none().h(46).pl(15).pr(9).gap(12).items_center().cursor_pointer().on_click(go)
        .child(agent.icon ? logo(this.ui, agent, 15).text_color(t.muted) : svg(I("terminal")).size(15).flex_none().text_color(t.muted))
        .child(v_flex().flex_1().min_w(0).child(div().truncate().text_size(13).text_color(t.foreground).child(task.title))
          .child(h_flex().gap(6).items_center().child(host.dot(t, taskColor(task.state)).size(6)).child(div().min_w(0).truncate().text_size(12).text_color(waits ? t.blocked : t.muted).child(`${worker(host, task)} · ${TASK_WORDS[task.state] ?? task.state}`))))
        .child(host.button(t, `bots-job-open-${task.id}`, apart ? "Details" : waits ? "Respond" : away(task) ? "Details" : "Watch", (e, cx) => { cx.stop_propagation(); go(e, cx); }, { primary: waits && !apart }));
    };
    return [v_flex().id("bots-jobs").flex_none().w_full().max_h(JOBS * 46 + 2).overflow_y_scroll().rounded(20).bg(card(t)).border_1().border_color(edge(t)).shadow_md().children(jobs.map(row))];
  }

  /** The way to pick files for the message being written. Files can be dropped on the chat as well. */
  attaching() {
    const { host } = this;
    return host.timely() ? [{ key: "attach", label: "Attach files…", note: "Or drop them on the chat", icon: I("files"), pick: (cx) => host.pickAttach(cx) }] : [];
  }

  /**
   * The bot had read what the person changed or took back. The chat has it as it is now and the bot is told so with its next turn,
   * but what its program already holds of the conversation is not ours to take out: only a new session begins without it.
   */
  remembers(t, note) {
    const { host } = this, names = note.bots.map((id) => this.name(id)).join(", "), busy = host.doing.has("anew"), many = note.bots.length > 1;
    const first = host.bots.find((bot) => bot.id === note.bots[0]);
    return this.asks(t, "bots-remembers", {
      mark: first ? avatar(this.ui, t, first, "idle", 30, card(t)) : this.ui.div(), title: `${names} had already read it`,
      text: `${note.what === "deleted" ? "It is gone from this chat" : "This chat shows the new text"}, and ${many ? "they are" : "it is"} told so at ${many ? "their" : "its"} next turn. ${many ? "Their sessions still remember" : "Its session still remembers"} what you wrote before. A new session starts without it, and ends what ${many ? "they are" : "it is"} at now.`,
      buttons: [host.button(t, "bots-remembers-keep", "Keep the session", (_e, cx) => host.settled(cx), { off: busy }),
        host.button(t, "bots-remembers-new", busy ? "Starting…" : many ? "Start new sessions" : "Start a new session", (_e, cx) => host.anew(cx), { primary: true, off: busy })],
    });
  }

  /** What can go with a message, or be done instead of one. */
  plus(t, item, room) {
    const { host, ui } = this, { menus } = host, id = "bots-plus";
    const open = round(ui, t, id, I("plus"), "More", (_e, cx) => flip(menus, id, cx), { size: 28, glyph: 15, bare: true, on: menus.open === id });
    if (room) {
      const names = [...room.members, "everyone"];
      return dropdown(ui, t, menus, id, open, [...this.attaching(), { heading: "Mention" }, ...names.map((name) => ({
        key: name, label: name === "everyone" ? "Everyone" : this.name(name), note: `@${name}`, ...(name === "everyone" ? { icon: I("layers") } : { mark: avatar(ui, t, host.bots.find((bot) => bot.id === name) ?? { id: name }, "idle", 22, t.popover) }), pick: (cx) => host.mention(name, cx),
      }))], { width: 240 });
    }
    const far = autonomies(host, item), user = host.app.home();
    return dropdown(ui, t, menus, id, open, [
      ...this.attaching(),
      ...(host.library.length ? [{ key: "skill", label: "Begin with a skill", note: "Or type / and its name", icon: I("layers"), pick: (cx) => host.offerSkills(cx) }] : []),
      { key: "job", label: "Hand over a job", note: "To an agent in a terminal of its own", icon: I("terminal"), pick: (cx) => host.see(item.id, "jobs", cx) },
      { key: "routine", label: "New routine", note: "What it does by itself, again and again", icon: I("clock"), pick: (cx) => host.go({ kind: "page", id: "automations", make: item.id }, cx) },
      { key: "folder", label: "Work in another folder…", note: item.working_directory ? tilde(item.working_directory, user) : "Now in a folder of its own", icon: I("folder"), pick: (cx) => setFolder(host, item, cx) },
      ...(far.length ? [{ heading: "Before it does something, it" }, ...far] : []),
    ], { width: 300 });
  }

  composer(t, item, room) {
    const { h_flex } = this.ui, { host } = this, { composer } = host, text = composer.value(), cursor = composer.selected_range().start;
    const offered = room && typing(text, cursor) ? hints([...room.members, "everyone", "user"], text, cursor) : [];
    const busy = !room && host.status(item.id) === "working", key = `${host.selected.kind}:${host.selected.id}`, files = host.attached.get(key) ?? [];
    return [
      ...pending(host, this.ui, t, key),
      ...(offered.length ? [h_flex().w_full().flex_wrap().gap(6).children(offered.map((name) => host.chip(t, `bots-hint-${name}`, `@${name}`, (_e, cx) => host.mention(name, cx))))] : []),
      ...(room ? [] : slash(host, this.ui, t, item)),
      desk(this.ui, t, {
        id: "bots-send", state: composer, before: this.plus(t, item, room), words: !room && this.choices.any(host.log?.items ?? []) ? "Or answer in your own words" : `Write to ${item.name}`, off: !text.trim() && !files.length, label: "Send", onSend: (_e, cx) => host.send(cx),
        stop: busy && !host.stopping(item.id) ? (_e, cx) => host.stop(item, null, cx) : null,
      }),
    ];
  }

  /** To the last message, and to stay there. */
  end(t, width) {
    const { host } = this;
    return this.ui.div().absolute().bottom(10).left(Math.round(width / 2) + SIDE - 15).child(round(this.ui, t, "bots-end", "mods/bots/down.svg", "To the latest", (_e, cx) => { this.away = false; host.latest(); cx.notify(); }, { size: 30, glyph: 14 }).border_1().border_color(edge(t)).shadow_md());
  }

  view(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { selected: at, log } = host, isRoom = at.kind === "room", item = host.item(at);
    if (!item) return host.nothing(t, host.daemon.state === "loading" ? "Looking…" : `There is no ${at.kind} ${at.id}.`);
    const room = isRoom ? log?.room ?? item : null, width = this.room(), full = width + 2 * SIDE;
    const leaving = host.leaving().map(({ id, at, text, files }) => ({ id, at, text, files: files ?? [], who: "user", mine: true, state: "sending" }));
    const said = [...(log?.items ?? []).map((m) => (isRoom ? this.ofRoom(m, room) : this.ofBot(m))), ...leaving], groups = runs(said);
    const hint = host.logError ? null : !log ? "Loading…" : said.length ? null : isRoom ? "Mention somebody to ask them something, or @everyone." : "";
    const older = h_flex().w(width).justify_center().pb(12).child(host.chip(t, "bots-older", "Show older", (_e, cx) => host.older(cx)));
    // What waits to go out. With a daemon that has drafts they are one kind of card, the channels' posts among them, each once:
    // one that the bot's timeline has is a card where it was made. Before, only the channels' posts waited here.
    const reads = (link) => host.linkOf({ link })?.reader.room === at.id;
    const drafts = (host.prepared ?? []).filter((one) => draftWaits(one) && (isRoom ? one.kind === "channel" && room.members.includes(one.bot) && reads(one.target) : one.bot === at.id && !host.line?.ids.has(one.id)));
    const waiting = host.prepared ? [] : host.channels.waiting.filter((out) => isRoom ? room.members.includes(out.bot) && reads(out.link) : out.bot === at.id);
    const held = host.caught.get(`${at.kind}:${at.id}`);
    const buried = isRoom ? null : this.choices.buried(at.id, said);
    const word = isRoom ? "" : host.status(at.id), address = isRoom ? null : host.terminal(at.id)?.address, shows = Boolean(address) && host.app.panes().some((pane) => pane.terminal === address);
    const allows = isRoom ? [] : this.approvals(t, item, shows);
    const messages = said.map((one, i) => {
      const { up, down, label } = groups[i];
      return v_flex().flex_none().w(width).pt(i === 0 ? 14 : up ? 4 : 11)
        .when(i === 0 && Boolean(log?.more), (el) => el.child(older))
        .when(Boolean(label), (el) => el.child(h_flex().w(width).justify_center().pt(i ? 12 : 0).pb(14).text_size(12).text_color(t.muted).child(moment(one.at))))
        .child(this.message(t, one, { up, down, width, faces: isRoom }));
    });
    const forgets = host.forgets.get(`${at.kind}:${at.id}`);
    // Files that are dropped anywhere on the chat go with the message being written.
    return v_flex().id("bots-chat").size_full().min_h(0).on_drop((e, cx) => host.attach(e.paths, cx))
      .child(div().relative().flex_1().min_h(0).w_full()
        .child(v_flex().id(`bots-log-${at.kind}:${at.id}`).size_full().min_h(0).overflow_y_scroll().track_scroll(host.scroll.handle).items_center()
          .on_scroll_wheel((_e, cx) => this.look(cx))
          .children(messages)
          .children(hint === null ? [] : [hint ? div().w(width).pt(16).text_center().text_size(12.5).text_color(t.dim).child(hint) : this.greeting(t, item)])
          // What following scrolls to: a last message taller than the chat has no one place of its own.
          .child(h_flex().flex_none().w(width).pt(11).pb(10).children(word === "working" || (!isRoom && host.stopping(at.id)) ? [this.working(t, item)] : [])))
        .children([host.fade(t, "top", 14), host.fade(t, "bottom", 22)])
        .children(this.away ? [this.end(t, width)] : []))
      .child(v_flex().flex_none().w_full().items_center().pb(12).child(v_flex().w(Math.min(full, WIDE + 2 * SIDE)).px(SIDE).gap(8)
        .when(Boolean(host.logError), (el) => el.child(div().px(8).text_size(12).text_color(t.blocked).child(`Couldn't load the messages: ${host.logError}`)))
        .children(isRoom ? [] : host.peeked(t))
        .when(waiting.length > 0, (el) => el.child(v_flex().id("bots-outgoing").flex_none().max_h(280).overflow_y_scroll().gap(8).children(waiting.map((out) => outgoing(host, this.ui, t, out)))))
        .when(drafts.length > 0, (el) => el.child(v_flex().id("bots-drafts").flex_none().max_h(340).overflow_y_scroll().gap(8).children(drafts.map((one) => draftCard(host, this.ui, t, draftOf(one), { where: "desk" })))))
        .when(Boolean(forgets), (el) => el.child(this.remembers(t, forgets)))
        .when(Boolean(held), (el) => el.child(heldCard(host, this.ui, t, held, isRoom ? "every bot it reaches" : item.name)))
        .children(allows)
        .when(word === "error", (el) => el.child(this.failed(t, item)))
        // What it asks in a terminal, where nobody knows the keys for yes and no, is answered there.
        .when(word === "blocked" && !allows.length && !structured(item), (el) => el.child(this.asks(t, "bots-approval", {
          mark: avatar(this.ui, t, item, "blocked", 30, card(t)), title: `${item.name} needs you`, text: "It asks something in its terminal. Messages wait until it has an answer.",
          button: host.button(t, "bots-respond", shows ? "Go there" : "Respond", () => host.watch(at.id), { primary: true }),
        })))
        .when(Boolean(buried), (el) => el.child(this.asks(t, "bots-unanswered", {
          mark: avatar(this.ui, t, item, "idle", 30, card(t)), title: `${item.name} still waits for your answer`, text: buried?.text,
          button: host.button(t, "bots-unanswered-show", "Show", (_e, cx) => host.reveal(buried.id, cx), { primary: true }),
        })))
        .children(isRoom ? [] : this.jobs(t, item))
        .child(host.noticeView(t))
        .children(this.composer(t, item, room))));
  }

  /** After the wheel: whether the end is still in sight. */
  look(cx) {
    this.looking ??= cx.timer.after(80, (cx) => {
      this.looking = null;
      const { handle } = this.host.scroll, away = handle.content_size().height - handle.viewport_size().height - handle.offset().y > 240;
      if (away === this.away) return;
      this.away = away;
      cx.notify();
    });
  }
}
