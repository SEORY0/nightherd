// Channels: people outside who may write to bots and rooms, and what waits to
// go out to them. `host` is the Bots view, `ui` is what gpui gives, as for the
// memory page. Tokens are never typed here: the command line takes them.

import { tr } from "./i18n.js";
import { WIDE, edge, entry, label, line, lit, plate, under } from "./look.js";
import { clock } from "./transcript.js";

const LINES = { connected: "done", connecting: "working", error: "blocked", offline: "idle" };
const WHY = { waiting: "Waits for you", failed: "Could not be sent", unsure: "May have been sent" };
/** The messengers, in the order they are offered. A name the window does not know is shown as it is. */
export const MESSENGERS = { slack: "Slack", telegram: "Telegram" };
/** What is typed in a terminal to connect one: the tokens are asked for there, and kept in the vault. */
export const SETUP = Object.fromEntries(Object.keys(MESSENGERS).map((messenger) => [messenger, `nightherd-botd channel connect ${messenger}`]));
/** What a messenger can do beyond plain text, in the order and the words it is said in. */
const CAN = [["threads", "threads"], ["attachments", "files"], ["reactions", "reactions"], ["edits", "edits"], ["backfill", "backfill"], ["cards", "cards"]];
/** How old a missed message may be to be answered still, unless the link says so. */
export const CATCH_UP_S = 3600;
const UNITS = { s: 1, m: 60, h: 3600, d: 86400 };
const ids = (text) => text.split(/[\s,]+/).filter(Boolean);
const readerOf = ({ reader }) => reader.room ? tr("room {name}", { name: reader.room }) : `@${reader.bot}`;
const same = (a, b) => a.length === b.length && a.every((id, i) => id === b[i]);

/** What a connection is doing, in a word, and the theme's color for it. */
export const lineWord = (connection) => tr(connection.state === "error" ? "cannot connect" : connection.state ?? "offline");
export const lineColor = (connection) => LINES[connection.state] ?? "unknown";

/** A messenger by its name: Slack, Telegram. */
export const messengerTitle = (messenger) => MESSENGERS[messenger] ?? String(messenger ?? "");

/** What a connection can do, in a few words. Nothing for a daemon from before, which does not say. */
export const can = (capabilities) => CAN.filter(([key]) => capabilities?.[key]).map(([, word]) => tr(word)).join(", ");

/** A time as `--catch-up` takes it: 30m, 1h, 2d. */
export function span(seconds) {
  const unit = seconds > 0 ? ["d", "h", "m"].find((one) => seconds % UNITS[one] === 0) ?? "s" : "";
  return unit ? `${seconds / UNITS[unit]}${unit}` : String(seconds);
}

/** The seconds of such a time, or null for what is none. */
export function secondsOf(text) {
  const [, n, unit = "s"] = /^(\d{1,9})([smhd])?$/.exec(String(text).trim()) ?? [];
  return n === undefined ? null : Number(n) * UNITS[unit];
}

/** Who may write to a link: the first few, and how many more. */
export function allowed(allow = []) {
  const more = allow.length - 3, who = allow.slice(0, 3).join(", ");
  return allow.length ? (more > 0 ? tr("only from {who} and {n} more", { who, n: more }) : tr("only from {who}", { who })) : tr("from nobody");
}

/** What a link does with what was written while the daemon was off, and how far it has read. `backfill`: whether its messenger has a history to ask. */
export function missed(link, backfill = true) {
  const within = link.catch_up_s ?? CATCH_UP_S;
  return [backfill ? (within ? tr("answers what it missed up to {span} old", { span: span(within) }) : tr("answers nothing it missed")) : "", link.cursor ? tr("read to {cursor}", { cursor: link.cursor }) : tr("nothing read yet")].filter(Boolean).join(" · ");
}

/** How the last look for missed messages went, link by link. Nothing where none was taken. */
export function caught(found) {
  if (!found) return "";
  const links = (found.links ?? []).map((one) => one.error ? tr("{link} could not be fetched: {error}", { link: one.link, error: one.error })
    : one.older ? tr("{link} {n} recovered, {older} too old to answer", { link: one.link, n: one.recovered, older: one.older }) : tr("{link} {n} recovered", { link: one.link, n: one.recovered }));
  return tr("Caught up {when}: {links}", { when: clock(found.at), links: links.join(" · ") || tr("no link has been read yet, so nothing was missed") });
}

/** A message that goes out only if the person says so. As it is written: drawn, a link would hide where it leads. */
export function outgoing(host, ui, t, out) {
  const { div, h_flex, v_flex } = ui, busy = host.doing.has(`channel:${out.id}`);
  const settle = (what) => (_e, cx) => host.act(cx, `channel:${out.id}`, async () => {
    try { await host.botd(["channel", what, out.id]); } finally { await host.overview(); }
  });
  const says = out.error ?? out.reason;
  return plate(ui, t).id(`bots-out-${out.id}`).p(13).gap(9).when(out.state !== "waiting", (el) => el.border_color(t.blocked))
    .child(v_flex().gap(2)
      .child(div().text_size(13).font_medium().text_color(t.foreground).child(`${tr("{who} to {link}", { who: out.bot ? `@${out.bot}` : tr("You"), link: out.link })} · ${tr(WHY[out.state] ?? out.state)}`))
      .when(Boolean(says), (el) => el.child(div().text_size(12).text_color(t.muted).child(says))))
    .child(host.lines(t, out.text).rounded(9).border_t(0).bg(t.hover))
    .child(h_flex().gap(8)
      .child(host.button(t, `bots-out-send-${out.id}`, out.state === "waiting" ? tr("Send") : tr("Send again"), settle("approve"), { primary: true, off: busy }))
      .child(host.button(t, `bots-out-drop-${out.id}`, tr("Don't send"), settle("reject"), { off: busy })));
}

export class ChannelsPage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.form = null; // { on, edit, reader, mentions, notices, files }: a link to make, or with `edit` the name of one that is changed
    this.sure = null; // what the next click takes away
    const { InputState } = ui;
    this.channel = InputState.new({ placeholder: tr("C0123456789, or -100200300 in Telegram") });
    this.allow = InputState.new({ placeholder: "U0123456789, U0ABCDEFGHI" });
    this.owners = InputState.new({ placeholder: tr("Your own user ID(s) on this messenger") });
    this.name = InputState.new({ placeholder: tr("How you and the bots call it (optional)") });
    this.catchUp = InputState.new({ placeholder: span(CATCH_UP_S) });
    for (const field of [this.channel, this.allow, this.owners, this.name, this.catchUp]) {
      field.on("change", (_e, cx) => cx.notify());
      field.on("submit", (_e, cx) => this.link(cx));
    }
  }

  // The view has it all from its own look.
  async load() {}

  act(cx, name, args, then) {
    this.sure = null;
    this.host.act(cx, name, async () => {
      try { await this.host.botd(args); } finally { await this.host.overview(); }
      then?.();
    });
  }

  open(on, { channel = "", from = "" } = {}, cx) {
    this.form = { on, edit: null, reader: null, mentions: false, notices: false, files: true };
    for (const [field, value] of [[this.channel, channel], [this.allow, from], [this.owners, ""], [this.name, ""], [this.catchUp, ""]]) field.set_value(value);
    this.channel.focus();
    cx.notify();
  }

  /** The form with what a link has, to change it. Where it is and who reads it stay: for those it is unlinked. */
  edit(on, link, cx) {
    const reader = link.reader.room ? { kind: "room", id: link.reader.room } : { kind: "bot", id: link.reader.bot };
    this.form = { on, edit: link.name, reader, mentions: Boolean(link.mention_only), notices: Boolean(link.notices), files: link.allow_attachments !== false };
    this.sure = null;
    for (const [field, value] of [[this.allow, link.allow.join(", ")], [this.owners, (link.owners ?? []).join(", ")], [this.catchUp, span(link.catch_up_s ?? CATCH_UP_S)]]) field.set_value(value);
    this.allow.focus();
    cx.notify();
  }

  /** The link that is changed, as the daemon has it now. */
  edited() {
    const { form } = this;
    return form?.edit ? this.host.channels.connections.find((one) => one.id === form.on)?.links?.find((link) => link.name === form.edit) : null;
  }

  /** What is wrong with what is typed, for below its field. Nothing while it is fine. */
  wrong() {
    const allow = ids(this.allow.value()), stranger = this.form?.reader?.kind === "room" ? null : ids(this.owners.value()).find((id) => !allow.includes(id));
    return {
      owners: stranger ? tr("{id} is not among who writes. An owner is one of them.", { id: stranger }) : "",
      catchUp: this.catchUp.value().trim() && secondsOf(this.catchUp.value()) === null ? tr("A time such as 30m, 1h or 1d. 0 answers nothing that was missed.") : "",
    };
  }

  ready() {
    const { form } = this, wrong = this.wrong();
    if (!form || !ids(this.allow.value()).length || wrong.owners || wrong.catchUp) return false;
    // Two dashes would begin an option; one begins a group's id in Telegram.
    return form.edit ? Boolean(this.edited()) : Boolean(form.reader && /^(?!--)\S+$/.test(this.channel.value().trim()));
  }

  /** What was changed in the form, as `channel link-update` takes it: what stayed is left out. */
  changes(link) {
    const { mentions, notices, files, reader } = this.form, allow = ids(this.allow.value()), owners = ids(this.owners.value()), within = secondsOf(this.catchUp.value());
    const flip = (now, was, on, off) => now === Boolean(was) ? [] : [now ? `--${on}` : `--${off}`];
    return [
      ...(same(allow, link.allow) ? [] : [`--allow=${allow.join(",")}`]),
      // A room has no owner. Said empty, nobody is one any more.
      ...(reader.kind !== "bot" || same(owners, link.owners ?? []) ? [] : [`--owners=${owners.join(",")}`]),
      ...(within === null || within === (link.catch_up_s ?? CATCH_UP_S) ? [] : [`--catch-up=${span(within)}`]),
      ...flip(mentions, link.mention_only, "mention-only", "no-mention-only"),
      ...(reader.kind === "bot" ? flip(notices, link.notices, "notices", "no-notices") : []),
      ...flip(files, link.allow_attachments !== false, "allow-attachments", "no-attachments"),
    ];
  }

  link(cx) {
    if (!this.ready()) return;
    const { on, edit, reader, mentions, notices, files } = this.form, done = () => { this.form = null; };
    if (edit) {
      const changed = this.changes(this.edited());
      // Nothing to say to the daemon.
      if (!changed.length) return void (done(), cx.notify());
      return this.act(cx, "channel:link", ["channel", "link-update", edit, ...changed], done);
    }
    const name = this.name.value().trim(), owners = reader.kind === "bot" ? ids(this.owners.value()) : [], within = secondsOf(this.catchUp.value());
    // Files are taken and an hour is caught up by itself: only the other way is said.
    this.act(cx, "channel:link", ["channel", "link", this.channel.value().trim(), `--on=${on}`, `--${reader.kind}=${reader.id}`,
      `--allow=${ids(this.allow.value()).join(",")}`, ...(owners.length ? [`--owners=${owners.join(",")}`] : []), ...(name ? [`--as=${name}`] : []),
      ...(mentions ? ["--mention-only"] : []), ...(notices && reader.kind === "bot" ? ["--notices"] : []),
      ...(within === null || within === CATCH_UP_S ? [] : [`--catch-up=${span(within)}`]), ...(files ? [] : ["--no-attachments"])], done);
  }

  // Drawing

  /** A button that has to be pressed twice. `label` is in the person's language already. */
  careful(t, id, label, args) {
    const { host } = this;
    return this.sure === id
      ? host.button(t, `bots-sure-${id}`, tr("Really {what}?", { what: label.toLowerCase() }), (_e, cx) => this.act(cx, id, args), { off: host.doing.has(id) })
      : host.button(t, `bots-${id}`, label, (_e, cx) => { this.sure = id; cx.notify(); });
  }

  /** A few letters in a frame: what a link is set to. */
  tag(t, text, tone = t.muted) {
    return this.ui.h_flex().flex_none().h(19).px(7).items_center().rounded(10).bg(lit(t)).text_size(11).text_color(tone).child(text);
  }

  linkRow(t, connection, link) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, owners = link.owners ?? [], editing = this.form?.on === connection.id && this.form.edit === link.name;
    const place = link.thread ? tr("{channel}, thread {thread}", { channel: link.channel, thread: link.thread }) : link.channel;
    const pills = [
      ...(owners.length ? [this.tag(t, owners.length === 1 ? tr("Owner {who}", { who: owners.join(", ") }) : tr("Owners {who}", { who: owners.join(", ") }), t.foreground)] : []),
      this.tag(t, link.allow_attachments === false ? tr("No files") : tr("Files")),
      ...(link.mention_only ? [this.tag(t, tr("Mentions only"))] : []),
      ...(link.notices ? [this.tag(t, tr("Routines report"))] : []),
    ];
    return v_flex().flex_none()
      .child(entry(this.ui, t, `bots-link-${link.name}`, {
        icon: "mods/bots/chat.svg", title: `${link.name} → ${readerOf(link)}`, note: [place === link.name ? "" : place, allowed(link.allow), tr("{n} an hour at most", { n: link.per_hour })].filter(Boolean).join(" · "),
        end: [host.button(t, `bots-link-edit-${link.name}`, tr("Edit"), (_e, cx) => (editing ? (this.form = null, cx.notify()) : this.edit(connection.id, link, cx))),
          this.careful(t, `unlink-${link.name}`, tr("Unlink"), ["channel", "unlink", link.name])],
      }))
      .child(h_flex().id(`bots-link-set-${link.name}`).pl(38).pr(14).pb(10).gap(6).flex_wrap().items_center().children(pills)
        .child(div().text_size(12).text_color(t.muted).child(missed(link, connection.capabilities?.backfill !== false))))
      .when(editing, (el) => el.child(this.linkForm(t, connection)));
  }

  /** Who wrote and was not let in: ids only, what they wrote is nowhere. */
  turnedRow(t, connection, turned, i) {
    const { div, h_flex } = this.ui, { host } = this, { from, channel, why, at } = turned;
    const link = connection.links.find((l) => l.name === turned.link);
    const unknown = !link, stranger = link && !link.allow.includes(from), busy = host.doing.has("channel:allow");
    return h_flex().id(`bots-turned-${connection.id}-${i}`).min_h(28).gap(8).items_center()
      .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(`${tr("{from} in {where}: {why}", { from, where: link?.name ?? channel, why })} · ${clock(at)}`))
      .when(unknown, (el) => el.child(host.chip(t, `bots-turned-link-${connection.id}-${i}`, tr("Link it…"), (_e, cx) => this.open(connection.id, { channel, from }, cx))))
      .when(Boolean(stranger), (el) => el.child(host.chip(t, `bots-turned-allow-${connection.id}-${i}`, busy ? tr("Allowing…") : tr("Allow"),
        (_e, cx) => this.act(cx, "channel:allow", ["channel", "allow", link.name, [...link.allow, from].join(",")]))));
  }

  /** The form of a link: all of it for a new one, and what can be changed of one that is there. */
  linkForm(t, connection) {
    const { h_flex, v_flex, Input } = this.ui, { host, form } = this, editing = Boolean(form.edit), telegram = connection.messenger === "telegram", wrong = this.wrong();
    const row = (name, ...values) => line(this.ui, t, name, ...values), says = (text, bad) => under(this.ui, t, text, bad);
    const field = (state) => Input.new(state).w_full().h(28).text_size(13).text_color(t.foreground);
    const reader = (kind, id, text) => host.chip(t, `bots-reader-${kind}-${id}`, text, (_e, cx) => { form.reader = { kind, id }; cx.notify(); }, form.reader?.kind === kind && form.reader.id === id);
    const choose = (key, text) => host.chip(t, `bots-link-${key}`, text, (_e, cx) => { form[key] = !form[key]; cx.notify(); }, form[key]);
    const linking = host.doing.has("channel:link"), toBot = form.reader?.kind !== "room";
    return v_flex().id("bots-link-form").flex_none().border_t(1).border_color(edge(t))
      .when(!editing, (el) => el
        .child(row(tr("Channel"), field(this.channel)))
        .child(says(telegram ? tr("The chat's id: a number, with a dash before it for a group.") : tr("Its id. In Slack: the channel's name, then at the bottom of About.")))
        .child(row(tr("Who reads"), ...host.bots.map((bot) => reader("bot", bot.id, `@${bot.id}`)), ...host.rooms.map((room) => reader("room", room.id, tr("room {name}", { name: room.id }))))))
      .child(row(tr("Who writes"), field(this.allow)))
      .child(says(telegram ? tr("User ids, as numbers. Nobody else is answered.") : tr("Member ids. In Slack: a profile, then Copy member ID. Nobody else is answered.")))
      .when(toBot, (el) => el
        .child(row(tr("Owners"), field(this.owners)))
        .child(says(wrong.owners || tr("Who of them is you. Your plain word to stop, written there, stops the bot. What a turn from there wants to do still waits for you here."), Boolean(wrong.owners))))
      .when(!editing, (el) => el.child(row(tr("Name"), field(this.name))))
      .child(row(tr("Only"), choose("mentions", tr("When the app is mentioned")), ...(toBot ? [choose("notices", tr("Its routines report here"))] : [])))
      .child(row(tr("Files"), choose("files", tr("Allow attachments"))))
      .child(says(form.files ? tr("Files that come with a message are taken, and the bot may read them as something a guest sent.") : tr("Files that come with a message are left out. The bot is told that there were some.")))
      .when(connection.capabilities?.backfill !== false, (el) => el
        .child(row(tr("Catch-up"), field(this.catchUp)))
        .child(says(wrong.catchUp || tr("After the daemon was off, a missed message is answered if it is no older than this ({span} unless you say). You are told of older ones.", { span: span(CATCH_UP_S) }), Boolean(wrong.catchUp))))
      .when(!editing, (el) => el.child(says(tr("Answers go back to that thread by themselves, where everybody in the channel reads them."))))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-link-cancel", tr("Cancel"), (_e, cx) => { this.form = null; cx.notify(); }))
        .child(host.button(t, "bots-link-create", editing ? (linking ? tr("Saving…") : tr("Save")) : linking ? tr("Linking…") : tr("Link"), (_e, cx) => this.link(cx), { primary: true, off: linking || !this.ready() })));
  }

  connection(t, connection) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { id, links = [], error } = connection, turned = connection.turned_away ?? [], bad = connection.state === "error";
    const does = can(connection.capabilities), found = caught(connection.caught_up), fetching = host.doing.has(`catch-up-${id}`), making = this.form?.on === id && !this.form.edit;
    const note = [lineWord(connection), error ?? does].filter(Boolean).join(" · ");
    // Only a messenger with a history to ask is asked: the others hand over what was missed by themselves.
    const catchUp = connection.capabilities?.backfill ? [host.button(t, `bots-catch-up-${id}`, fetching ? tr("Catching up…") : tr("Catch up"),
      (_e, cx) => this.act(cx, `catch-up-${id}`, ["channel", "catch-up", id]), { off: fetching || connection.state !== "connected" })] : [];
    return plate(this.ui, t).id(`bots-connection-${id}`).when(bad, (el) => el.border_color(t.blocked))
      .child(entry(this.ui, t, `bots-connection-head-${id}`, {
        mark: h_flex().w(15).flex_none().justify_center().child(host.dot(t, lineColor(connection))), title: `${id === connection.messenger ? "" : `${id} · `}${messengerTitle(connection.messenger)}`, note, noteColor: bad ? t.blocked : t.muted,
        end: [...catchUp, host.button(t, `bots-link-new-${id}`, tr("Link a channel"), (_e, cx) => this.open(id, {}, cx)), this.careful(t, `disconnect-${id}`, tr("Disconnect"), ["channel", "disconnect", id])],
      }))
      .when(Boolean(found), (el) => el.child(div().id(`bots-caught-${id}`).pl(38).pr(14).pb(10).text_size(12).line_height("17px").text_color(t.muted).child(found)))
      .children(links.map((link) => this.linkRow(t, connection, link)))
      .when(!links.length && !making, (el) => el.child(under(this.ui, t, tr("No channel is linked yet, so nobody can write to a bot."), false, 38)))
      .when(making, (el) => el.child(this.linkForm(t, connection)))
      .when(turned.length > 0, (el) => el.child(v_flex().px(14).py(11).gap(5).border_t(1).border_color(edge(t))
        .child(div().text_size(12).text_color(t.muted).child(tr("Not let in"))).children(turned.map((one, i) => this.turnedRow(t, connection, one, i)))));
  }

  /** How to connect each messenger. With one of its kind there already, the next needs a name of its own. */
  setup(t) {
    const { connections } = this.host.channels;
    const command = (messenger) => `${SETUP[messenger]}${connections.some((one) => one.messenger === messenger) ? ` <${tr("a name for it")}>` : ""}`;
    return plate(this.ui, t).id("bots-channel-setup").child(this.host.lines(t, Object.keys(MESSENGERS).map(command).join("\n")).px(14).py(12).border_t(0).text_size(12.5).text_color(t.foreground));
  }

  view(t) {
    const { v_flex } = this.ui, { host } = this, { connections, waiting } = host.channels;
    const quiet = (text) => this.ui.div().px(11).text_size(12).line_height("18px").text_color(t.muted).child(text);
    const section = (title, ...children) => v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title)).children(children);
    return v_flex().id("bots-channels").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40)
      .child(v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18)
        .when(waiting.length > 0, (el) => el.child(section(tr("Goes out only if you say so"), ...waiting.map((out) => outgoing(host, this.ui, t, out)))))
        .when(connections.length > 0, (el) => el.child(section(tr("Connections"), ...connections.map((one) => this.connection(t, one)))))
        .child(section(connections.length ? tr("Another connection, or new tokens") : tr("Connect Slack or Telegram"),
          this.setup(t),
          quiet(tr("Slack: make a Slack app with Socket Mode, as docs/bot-architecture.md says, then run the first in a terminal. It asks for the app's two tokens there. This channel bot is separate from the Slack connector under Connectors, which acts in Slack as you and has its own sign-in.")),
          quiet(tr("Telegram: make a bot with @BotFather, then run the second. It asks for the bot's one token.")),
          quiet(tr("Tokens are typed in the terminal only. They are stored only in the vault: never here, in a file or in a log.")),
          quiet(tr("People you allow can then write to a bot or a room from there. Bots treat what they write as a guest's words, not as yours, and what such a turn wants to do waits for you in this window.")))));
  }
}
