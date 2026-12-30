// A bot's routines: what it does by itself, and what it would like to. `host`
// is the Bots view, `ui` is what gpui gives, as for the memory page. Without a
// bot, those of all of them.

import { avatar, card, edge, entry, label, line, lit, plate, under } from "./look.js";
import { clock } from "./transcript.js";
import { tr } from "./i18n.js";

export const RUN_WORDS = { due: "starting", queued: "waits for the bot", running: "working", done: "done", failed: "failed", skipped: "skipped" };
/** A routine's state as a few letters beside its name. One that is on needs none. */
export const STATE_WORDS = { active: "On", paused: "Paused", proposed: "Suggested", completed: "Over" };
/** What began a run. */
export const CAUSES = { schedule: "schedule", event: "event", person: "manual" };
/** After so many runs that failed one after the other the daemon pauses a routine. */
export const FAILURES = 3;
const EXAMPLES = ["@every 30m", "weekdays 09:00", "in 20m", "on github.pr_opened repo=me/app", "on mail.received from=@bank.com", "on slack.message in #releases", "on done of <bot>"];
const I = (name) => `mods/workspace-chrome/${name}.svg`;

/** An answer where there is room for one line: without its line breaks and marks of Markdown. */
export const oneLine = (text) => String(text ?? "").replace(/^#+ /gm, "").replace(/\*\*|`/g, "").replace(/\s+/g, " ").trim();

/** How a run went, in a few words. */
export function outcome(run) {
  if (!run) return tr("never ran");
  if (run.state === "due" && run.attempt > 1) return tr("trying again: {error}", { error: run.error });
  const often = run.count > 1 ? ` ${tr("{n} times", { n: run.count })}` : "";
  const why = run.error ? `: ${run.error}` : "";
  return run.state === "done" && run.nothing_new ? tr("nothing new") : `${tr(RUN_WORDS[run.state] ?? run.state)}${often}${why}`;
}

/** What a routine follows from outside: the kind of event, and which of them. Nothing for one that goes by the clock or a terminal. */
export function triggerSaid(trigger) {
  if (!trigger || typeof trigger !== "object" || !trigger.kind) return "";
  const only = Object.entries(trigger.filter ?? {}).map(([key, value]) => `${key}=${value}`).join(" ");
  return [String(trigger.kind), only].filter(Boolean).join(" · ");
}

/** Whether a routine ends by itself, and how much of it is left or why it is over. */
export function lifetime(routine) {
  const { max_runs: most, total_runs: ran = 0, expires_at: until } = routine;
  if (routine.state === "completed") return most && ran >= most ? (most === 1 ? tr("over: it had its one run") : tr("over: it had its {n} runs", { n: most })) : until ? tr("over: it ended {when}", { when: until }) : tr("over");
  const runs = most === 1 && !ran ? tr("runs once") : most ? tr("{ran} of {most} runs", { ran, most }) : "";
  return [runs, until ? tr("until {when}", { when: until }) : ""].filter(Boolean).join(", ") || tr("until you stop it");
}

/** The linked channel of a messenger that a target names by its link (`channel:<link-name>`), or nothing for another target. */
export const channelOf = (to) => (/^channel:(.+)$/.exec(String(to ?? "")) ?? [])[1] ?? "";

/** Where reports go, when that is not the chat with the bot. `rooms` are those the window knows, for their names. `short` leaves out that it reports. */
export function delivery(to, rooms = [], short = false) {
  if (!to || to === "dm") return "";
  if (to === "origin") return short ? tr("where it was asked for") : tr("reports where it was asked for");
  if (channelOf(to)) return short ? tr("to the channel {name}", { name: channelOf(to) }) : tr("reports to the channel {name}", { name: channelOf(to) });
  const room = String(to).replace(/^room:/, ""), name = rooms.find((one) => one.id === room)?.name ?? to;
  return short ? tr("to {name}", { name }) : tr("reports to {name}", { name });
}

/** What is wrong with a routine whose last runs failed, and what follows from it. Nothing for one that is well. */
export function failing(routine) {
  const failed = routine.consecutive_failures ?? 0;
  if (!failed) return "";
  if (routine.state === "paused" && failed >= FAILURES) return tr("Paused by itself: it failed {n} times in a row. Resume it once that is fixed.", { n: failed });
  return failed === 1 ? tr("Failed {n} time in a row. After {most} it is paused.", { n: failed, most: FAILURES }) : tr("Failed {n} times in a row. After {most} it is paused.", { n: failed, most: FAILURES });
}

/** What sets a routine apart from a plain one. */
export function traits(routine, rooms = []) {
  const time = (s) => (s % 3600 === 0 ? tr("{n} h", { n: s / 3600 }) : s % 60 === 0 ? tr("{n} min", { n: s / 60 }) : tr("{n} s", { n: s }));
  return [
    routine.time_zone,
    lifetime(routine),
    routine.fresh ? tr("new session each time") : tr("in the bot's own session"),
    routine.quiet ? tr("quiet when nothing is new") : tr("reports every time"),
    delivery(routine.deliver_to, rooms),
    routine.notify === false ? tr("no notifications") : "",
    routine.trigger?.debounce_s ? tr("gathers events for {time}", { time: time(routine.trigger.debounce_s) }) : "",
    routine.cooldown_s ? tr("at least {time} apart", { time: time(routine.cooldown_s) }) : "",
    tr("up to {most} a day ({today} today)", { most: routine.max_per_day, today: routine.runs_today ?? 0 }),
    routine.retries ? (routine.retries === 1 ? tr("{n} retry", { n: routine.retries }) : tr("{n} retries", { n: routine.retries })) : tr("no retries"),
  ].filter(Boolean).join(" · ");
}

/** One run in the history of its routine: what began it, how it went, how many events it stands for, where its report went, and what it said. */
export function ran(run, rooms = []) {
  const events = run.events?.length ?? 0, to = delivery(run.delivered_to, rooms, true);
  return [tr(CAUSES[run.cause] ?? run.cause), outcome(run), events > 0 ? (events === 1 ? tr("{n} event", { n: events }) : tr("{n} events", { n: events })) : "", to, oneLine(run.answer)].filter(Boolean).join(" · ");
}

/** What a notification of the daemon's says here. */
export function notification(notice) {
  const { kind, bot, name, text } = notice;
  const short = oneLine(text).slice(0, 240);
  if (kind === "outgoing") return { title: notice.state === "waiting" ? tr("A message to {name} waits for you", { name }) : tr("A message to {name} was not sent", { name }), body: short, level: notice.state === "waiting" ? "info" : "error" };
  if (kind === "asks") return { title: notice.choice ? tr("{name} asks (@{bot})", { name, bot }) : tr("{name} needs you (@{bot})", { name, bot }), body: short, level: "info" };
  // A bot wrote @user: in a room, or where the person does not look by themselves.
  if (kind === "mention") return { title: notice.room ? tr("{name} addresses you in {room} (@{bot})", { name, room: notice.room_name ?? notice.room, bot }) : tr("{name} addresses you (@{bot})", { name, bot }), body: short, level: "info" };
  if (kind === "draft") return { title: tr("@{bot} prepared a draft for you to send", { bot }), body: [name, short].filter(Boolean).join(": "), level: "info" };
  if (kind === "proposed") return { title: tr("@{bot} suggests a routine", { bot }), body: `${name} (${short})`, level: "info" };
  // The failure after which the daemon turned it off.
  if (kind === "paused") return { title: tr("{name} failed {n} times in a row and is paused (@{bot})", { name, n: FAILURES, bot }), body: short, level: "error" };
  return { title: kind === "failed" ? tr("{name} failed (@{bot})", { name, bot }) : tr("{name} is done (@{bot})", { name, bot }), body: short, level: kind === "failed" ? "error" : "success" };
}

export class RoutinesPage {
  constructor(host, ui, bot) {
    this.host = host;
    this.ui = ui;
    this.id = bot;
    this.routines = null;
    this.error = null;
    this.open = new Map(); // unfolded ones: their runs
    this.sure = null; // the one whose Delete was clicked once
    this.form = null; // { bot, fresh, quiet, more, to, edit }: `edit` is the routine that is changed, in place of a new one
    this.next = null; // { text, bad } for the time being typed
    this.triggers = null; // what a routine can follow from outside, as the daemon says it for the bot of the form
    this.asked = 0;
    this.looks = 0;
    this.name = ui.InputState.new({ placeholder: tr("Morning summary") });
    this.prompt = ui.TextareaState.new({ placeholder: tr("What it does each time. Say all it needs."), rows: 3 });
    this.when = ui.InputState.new({ placeholder: "weekdays 09:00" });
    this.check = ui.TextareaState.new({ placeholder: tr("A shell script that is asked first: exit code 0 goes on, 1 means nothing to do"), rows: 2 });
    this.most = ui.InputState.new({ placeholder: tr("No limit") });
    this.until = ui.InputState.new({ placeholder: "2026-12-31 or 2026-12-31 18:00" });
    for (const field of [this.name, this.prompt, this.check, this.most, this.until]) field.on("change", (_e, cx) => cx.notify());
    this.when.on("change", (_e, cx) => this.preview(cx));
  }

  async load() {
    const look = ++this.looks;
    try {
      const { routines = [] } = await this.host.botd(["routine", "list", ...(this.id ? ["--bot", this.id] : [])]);
      const shown = new Map();
      for (const id of this.open.keys()) {
        if (routines.some((r) => r.id === id)) shown.set(id, (await this.host.botd(["routine", "show", id])).runs ?? []);
      }
      // An older look must not undo what a newer one shows.
      if (look !== this.looks) return;
      for (const id of this.open.keys()) {
        if (shown.has(id)) this.open.set(id, shown.get(id));
        else if (!routines.some((r) => r.id === id)) this.open.delete(id);
      }
      // The one that was being changed is gone.
      if (this.form?.edit && !routines.some((r) => r.id === this.form.edit)) this.form = null;
      Object.assign(this, { routines, error: null });
    } catch (e) {
      if (look === this.looks) this.error = e.message;
    }
  }

  unfold(id, cx) {
    // Folded away, it is no longer being changed.
    if (this.form?.edit === id) this.form = null;
    if (this.open.delete(id)) return cx.notify();
    this.open.set(id, null);
    cx.notify();
    cx.spawn(async (cx) => { await this.load(); cx.notify(); });
  }

  act(cx, name, args, then) {
    this.sure = null;
    this.host.act(cx, name, async () => {
      try { await this.host.botd(args); } finally { await this.load(); }
      then?.();
      await this.host.overview();
    });
  }

  /** The next times of what is being typed, from the daemon: it knows the rules. */
  preview(cx) {
    this.next = null;
    cx.notify();
    cx.spawn(async (cx) => { await this.foresee(); cx.notify(); });
  }

  async foresee() {
    const when = this.when.value().trim(), mine = ++this.asked;
    let next = null;
    if (when) try {
      const { local = [], event, external, once, time_zone } = await this.host.botd(["routine", "preview", when]);
      next = {
        text: external ? tr("Each time that happens outside. What comes together is one run, at most one a minute.")
          : event ? tr("Each time that happens. It starts at most every 5 minutes.")
            : once ? (local.length ? tr("Once: {time} ({zone})", { time: local[0], zone: time_zone }) : tr("Once. That time has passed.")) : tr("Next: {times} ({zone})", { times: local.join(", "), zone: time_zone }),
      };
    } catch (e) {
      next = { text: e.message, bad: true };
    }
    if (mine === this.asked) this.next = next;
  }

  /** What can be followed from outside, for the choices of the form. A daemon from before has none. */
  async sources() {
    const bot = this.id ?? this.form?.bot;
    try {
      const { triggers = [] } = await this.host.botd(["trigger", "list", ...(bot ? ["--bot", bot] : [])]);
      this.triggers = triggers.filter((one) => one.kind === "external");
    } catch {
      this.triggers = [];
    }
  }

  /** Opens the form: empty, with what a template or a routine that is changed has. */
  begin({ bot, name = "", when = "", text = "", check = "", quiet = true, fresh = true, most = "", until = "", to = "dm", edit = null } = {}, cx) {
    const last = this.form?.bot ?? this.host.app.shared("bots.who")?.bot, { bots } = this.host;
    this.form = { bot: bot ?? this.id ?? (bots.some((one) => one.id === last) ? last : bots[0]?.id), quiet, fresh, to, edit, more: Boolean(check || most || until || to !== "dm") };
    this.sure = null;
    this.next = null;
    this.triggers = null;
    for (const [field, value] of [[this.name, name], [this.when, when], [this.prompt, text], [this.check, check], [this.most, String(most)], [this.until, until]]) field.set_value(value);
    this.prompt.focus();
    if (cx) {
      this.preview(cx);
      cx.spawn(async (cx) => { await this.sources(); cx.notify(); });
    }
  }

  /** The form with what a routine has, to change it. */
  edit(routine, cx) {
    this.begin({
      bot: routine.bot, name: routine.name, when: routine.when, text: routine.prompt, check: routine.check ?? "", quiet: Boolean(routine.quiet), fresh: Boolean(routine.fresh),
      most: routine.max_runs ?? "", until: routine.expires_at ?? "", to: routine.deliver_to ?? "dm", edit: routine.id,
    }, cx);
    cx.notify();
  }

  /** How many runs it has at most, as typed: a number, nothing for no limit, or null for what is neither. */
  runs() {
    const text = this.most.value().trim();
    return !text ? 0 : /^\d{1,6}$/.test(text) && Number(text) > 0 ? Number(text) : null;
  }

  ready() {
    const { form } = this;
    if (!form || !this.prompt.value().trim() || !this.when.value().trim() || this.runs() === null || this.next?.bad) return false;
    // A new one starts only at a time the daemon could read.
    return form.edit ? true : Boolean((this.id ?? form.bot) && this.next);
  }

  /** What was changed in the form, as `routine change` takes it: what stayed is left out. */
  changes(routine) {
    const { quiet, fresh, to } = this.form, value = (field) => field.value().trim(), name = value(this.name);
    const said = [["when", value(this.when), routine.when], ["name", name || routine.name, routine.name], ["prompt", value(this.prompt), routine.prompt], ["check", value(this.check), routine.check ?? ""],
      // Saying these empty takes them away.
      ["max-runs", String(this.runs() ?? 0), String(routine.max_runs ?? 0)], ["expires-at", value(this.until), routine.expires_at ?? ""], ["deliver-to", to, routine.deliver_to ?? "dm"]];
    return [...said.filter(([, now, was]) => now !== was).map(([key, now]) => `--${key}=${now}`),
      ...(quiet !== Boolean(routine.quiet) ? [quiet ? "--quiet" : "--no-quiet"] : []), ...(fresh !== Boolean(routine.fresh) ? [fresh ? "--fresh" : "--no-fresh"] : [])];
  }

  create(cx) {
    if (!this.ready()) return;
    const { fresh, quiet, to, edit } = this.form, name = this.name.value().trim(), check = this.check.value().trim(), until = this.until.value().trim(), most = this.runs();
    const done = () => {
      this.form = null;
      for (const field of [this.name, this.prompt, this.when, this.check, this.most, this.until]) field.set_value("");
    };
    if (edit) {
      const routine = this.routines?.find((one) => one.id === edit), changed = routine ? this.changes(routine) : [];
      // Nothing to say to the daemon.
      if (!changed.length) return void (done(), cx.notify());
      return this.act(cx, `routine:${edit}`, ["routine", "change", edit, ...changed], done);
    }
    // Quiet and fresh are what the daemon does by itself: only the other way is said.
    const args = ["routine", "create", this.id ?? this.form.bot, this.prompt.value().trim(), `--when=${this.when.value().trim()}`,
      ...(name ? [`--name=${name}`] : []), ...(check ? [`--check=${check}`] : []), ...(fresh ? [] : ["--no-fresh"]), ...(quiet ? [] : ["--no-quiet"]),
      ...(most ? [`--max-runs=${most}`] : []), ...(until ? [`--expires-at=${until}`] : []), ...(to && to !== "dm" ? [`--deliver-to=${to}`] : [])];
    // A prompt that begins with dashes is no option.
    if (args[3].startsWith("-")) args[3] = ` ${args[3]}`;
    this.act(cx, "routine:create", args, done);
  }

  // Drawing

  bot(id) { return this.host.bots.find((one) => one.id === id) ?? { id, name: id }; }

  quiet(t, text) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(t.muted).child(text); }

  /** A few letters in a frame, beside a name: a state, or what is followed. */
  tag(t, text, tone = t.muted, id = null) {
    return (id ? this.ui.h_flex().id(id) : this.ui.h_flex()).flex_none().h(19).px(7).items_center().rounded(10).bg(lit(t)).text_size(11).text_color(tone).child(text);
  }

  /** What stands beside a routine's name: what it follows from outside, that it is not on, and that it keeps failing. */
  tags(t, routine) {
    const { state, trigger } = routine, failed = routine.consecutive_failures ?? 0;
    return [
      ...(trigger?.kind ? [this.tag(t, triggerSaid(trigger))] : []),
      ...(state !== "active" && STATE_WORDS[state] ? [this.tag(t, state === "paused" && failed >= FAILURES ? tr("Paused after failures") : tr(STATE_WORDS[state]), state === "paused" && failed >= FAILURES ? t.blocked : t.muted)] : []),
      ...(failed > 0 && state === "active" ? [this.tag(t, failed === 1 ? tr("Failed {n} time", { n: failed }) : tr("Failed {n} times", { n: failed }), t.blocked)] : []),
    ];
  }

  /** Something a bot would like to do by itself: it begins only if the person says so. */
  proposal(t, routine) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, bot = this.bot(routine.bot);
    const busy = host.doing.has(`routine:${routine.id}`), tell = (verb) => (_e, cx) => this.act(cx, `routine:${routine.id}`, ["routine", verb, routine.id]);
    return plate(this.ui, t).id(`bots-proposal-${routine.id}`).p(14).gap(10)
      .child(h_flex().gap(11).items_center().child(avatar(this.ui, t, bot, host.mood(bot.id), 28, card(t)))
        .child(v_flex().flex_1().min_w(0).gap(1).child(div().truncate().text_size(13).font_medium().text_color(t.foreground).child(routine.name))
          .child(div().truncate().text_size(12).text_color(t.muted).child(`${bot.name} · ${routine.when}`)))
        .children(this.tags(t, routine)))
      .when(Boolean(routine.warning), (el) => el.child(div().text_size(12.5).text_color(t.blocked).child(tr("Look closely: {warning}", { warning: routine.warning }))))
      .children(host.body(t, `${routine.id}-prompt`, routine.prompt))
      .when(Boolean(routine.check), (el) => el
        .child(div().text_size(12).text_color(t.blocked).child(tr("It also runs this script on your machine, without asking again:")))
        .child(this.script(t, routine.check)))
      .child(div().text_size(12).line_height("18px").text_color(t.muted).child(traits(routine, host.rooms)))
      .child(h_flex().gap(8)
        .child(host.button(t, `bots-routine-accept-${routine.id}`, tr("Accept"), tell("approve"), { primary: true, off: busy }))
        .child(host.button(t, `bots-routine-decline-${routine.id}`, tr("Decline"), tell("delete"), { off: busy })));
  }

  script(t, text) { return this.ui.v_flex().rounded(9).bg(t.hover).child(this.host.lines(t, text ?? "").border_t(0)); }

  row(t, routine) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { id, last_run: last, state } = routine, unfolded = this.open.has(id);
    const going = ["due", "queued", "running"].includes(last?.state), failed = last?.state === "failed", off = state === "paused" || state === "completed";
    const next = state === "paused" ? tr("paused") : state === "completed" ? tr("over") : routine.next_at ? tr("next {time}", { time: clock(routine.next_at) }) : tr("waits for it");
    return v_flex().flex_none()
      .child(entry(this.ui, t, `bots-routine-${id}`, {
        mark: h_flex().w(15).flex_none().justify_center().child(host.dot(t, going ? "working" : off ? "idle" : failed ? "blocked" : "done")), title: routine.name, note: `${routine.when} · ${outcome(last)}`, noteColor: failed ? t.blocked : t.muted,
        end: [...this.tags(t, routine), div().flex_none().text_size(12).text_color(t.muted).child(next), svg(I(unfolded ? "chevron-down" : "chevron-right")).size(14).flex_none().text_color(t.dim)], onClick: (_e, cx) => this.unfold(id, cx),
      }))
      .when(unfolded, (el) => el.child(v_flex().px(14).pb(14).gap(10).children(this.inside(t, routine, this.open.get(id)))));
  }

  /** What a routine that is open shows: what it does, what can be done with it, and how it went. */
  inside(t, routine, runs) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { id, state, last_run: last } = routine;
    // While it is changed, the form is all there is of it.
    if (this.form?.edit === id) return [this.formView(t)];
    const going = ["due", "queued", "running"].includes(last?.state), busy = host.doing.has(`routine:${id}`), over = state === "completed", wrong = failing(routine);
    const quiet = (text, tone = t.muted, name = null) => (name ? div().id(`bots-routine-${name}-${id}`) : div()).text_size(12).line_height("18px").text_color(tone).child(text);
    const button = (name, text, args, options) => host.button(t, `bots-routine-${name}-${id}`, text, (_e, cx) => this.act(cx, `routine:${id}`, args), { off: busy, ...options });
    const run = (one) => h_flex().id(`bots-run-${one.id}`).gap(8).text_size(12)
      .child(div().flex_none().w(110).text_color(t.dim).child(clock(one.started_at ?? one.due_at)))
      .child(div().flex_1().min_w(0).truncate().text_color(one.state === "failed" ? t.blocked : t.muted).child(ran(one, host.rooms)));
    const waiting = routine.events_waiting > 0 ? ` · ${tr("{n} gathered for its next run", { n: routine.events_waiting })}` : "";
    return [
      ...host.body(t, `${id}-prompt`, routine.prompt),
      ...(routine.check ? [quiet(tr("Asked first:")), this.script(t, routine.check)] : []),
      ...(routine.trigger?.kind ? [quiet(`${tr("Follows {what}", { what: triggerSaid(routine.trigger) })}${waiting}`, t.muted, "follows")] : []),
      ...(wrong ? [quiet(wrong, t.blocked, "failing")] : []),
      ...(over ? [quiet(tr("It is over, and starts nothing more. More runs or a later end under Edit turn it on again."))] : []),
      quiet(traits(routine, host.rooms)),
      // One that is over is neither paused nor resumed, and starts no run.
      h_flex().gap(6).flex_wrap()
        .children(over ? [] : [going ? button("stop", tr("Stop"), ["routine", "stop", id]) : button("run", tr("Run now"), ["routine", "run", id]),
          state === "paused" ? button("resume", tr("Resume"), ["routine", "resume", id]) : button("pause", tr("Pause"), ["routine", "pause", id])])
        .child(host.button(t, `bots-routine-edit-${id}`, tr("Edit"), (_e, cx) => this.edit(routine, cx), { off: busy }))
        .child(this.sure === id ? button("sure", tr("Really delete?"), ["routine", "delete", id])
          : host.button(t, `bots-routine-delete-${id}`, tr("Delete"), (_e, cx) => { this.sure = id; cx.notify(); })),
      v_flex().gap(4).pt(10).border_t(1).border_color(edge(t)).children(!runs ? [quiet(tr("Loading…"))] : runs.length ? runs.map(run) : [quiet(tr("It has not run yet."))]),
    ];
  }

  /** The channels of a messenger that are linked to the bot of the form: only its own take its reports. */
  links() {
    const bot = this.id ?? this.form?.bot;
    return (this.host.channels?.connections ?? []).flatMap((one) => (one.links ?? []).filter((link) => link.reader?.bot === bot).map((link) => ({ ...link, messenger: one.messenger })));
  }

  /** Where the reports of the routine in the form can go: the chat with its bot, where it was asked for, a room the bot is in, or a channel linked to it. */
  targets() {
    const { form, host } = this, bot = this.id ?? form.bot, was = form.edit ? this.routines?.find((one) => one.id === form.edit) : null;
    const rooms = host.rooms.filter((room) => room.members?.includes(bot) || form.to === `room:${room.id}`);
    const links = this.links().map((link) => link.name), gone = channelOf(form.to);
    // One that is set and no longer linked stays a choice, so that it is seen and can be left.
    const channels = [...links, ...(gone && !links.includes(gone) ? [gone] : [])];
    return [["dm", tr("Its chat")], ...(was?.origin || form.to === "origin" ? [["origin", tr("Where it was asked for")]] : []), ...rooms.map((room) => [`room:${room.id}`, room.name ?? room.id]),
      ...channels.map((name) => [`channel:${name}`, tr("Channel {name}", { name })])];
  }

  /** What is to know about a report that goes to a channel: whether it goes out by itself. Nothing for another target. */
  reportSaid() {
    const name = channelOf(this.form.to);
    if (!name) return "";
    const link = this.links().find((one) => one.name === name);
    if (!link) return tr("No channel named {name} is linked to this bot: its reports stay in its chat, with a line that says why.", { name });
    return link.notices ? tr("People in that channel read each report: it goes out by itself.")
      : tr("Each report waits for your word before it goes out. Turn on \"{label}\" for that link under Channels to let them go by themselves.", { label: tr("Its routines report here") });
  }

  /** What is said below the choices of what to follow: that the app it comes from is not there for this bot. */
  missing() {
    const when = this.when.value().trim().toLowerCase(), one = (this.triggers ?? []).find((trigger) => when.startsWith(`on ${trigger.name}`));
    if (!one?.app || (one.connected && one.enabled !== false)) return "";
    return one.connected ? tr("{app} is connected, but not turned on for this bot: nothing comes from it yet.", { app: one.app }) : tr("{app} is not connected: nothing comes from it yet. Connect it under Connectors.", { app: one.app });
  }

  formView(t) {
    const { h_flex, Input, Textarea } = this.ui, { host, form } = this, editing = Boolean(form.edit);
    const text = (el) => el.w_full().text_size(13).text_color(t.foreground), field = (state) => text(Input.new(state).h(28));
    const row = (name, ...values) => line(this.ui, t, name, ...values), says = (words, bad) => under(this.ui, t, words, bad);
    const choose = (key, words) => host.chip(t, `bots-routine-${key}`, words, (_e, cx) => { form[key] = !form[key]; cx.notify(); }, form[key]);
    const busy = host.doing.has(editing ? `routine:${form.edit}` : "routine:create"), missing = this.missing();
    const fill = (id, words, when) => host.chip(t, id, words, (_e, cx) => {
      this.when.set_value(when);
      this.preview(cx);
    });
    const examples = EXAMPLES.map((when, i) => fill(`bots-routine-example-${i}`, when, when));
    const sources = (this.triggers ?? []).map((one) => fill(`bots-routine-source-${one.name}`, one.name, one.example));
    return plate(this.ui, t).id("bots-routine-form")
      .when(!this.id && !editing, (el) => el.child(row(tr("Who does it"), ...host.bots.map((bot) => host.chip(t, `bots-routine-by-${bot.id}`, bot.name, (_e, cx) => {
        form.bot = bot.id;
        cx.notify();
        cx.spawn(async (cx) => { await this.sources(); cx.notify(); });
      }, form.bot === bot.id)))))
      .child(row(tr("What it does"), text(Textarea.new(this.prompt).h(72).line_height("20px"))).items_start().py(12))
      .child(row(tr("When"), field(this.when)))
      .child(this.next ? says(this.next.text, this.next.bad) : h_flex().pl(114).pr(14).pb(12).gap(6).flex_wrap().children(examples))
      .when(Boolean(missing), (el) => el.child(says(missing, true)))
      .child(row(tr("Name"), field(this.name)))
      .child(row(tr("Runs#options"), choose("quiet", tr("Quiet when nothing is new")), choose("fresh", tr("New session each time")), choose("more", tr("More options"))))
      .when(Boolean(form.more), (el) => el
        .when(sources.length > 0, (el) => el.child(row(tr("Follows"), h_flex().flex_1().min_w(0).py(6).gap(6).flex_wrap().children(sources)))
          .child(says(tr("An event from outside, with what narrows it down after it: repo=me/app, from=@bank.com, in #releases."))))
        .child(row(tr("Runs at most"), field(this.most)))
        .child(says(this.runs() === null ? tr("A number of runs, or nothing for no limit.") : tr("After so many runs it is over. Nothing here: it goes on until you stop it."), this.runs() === null))
        .child(row(tr("Ends"), field(this.until)))
        .child(says(tr("From then on it starts nothing more. Nothing here: it has no end.")))
        .child(row(tr("Reports to"), ...this.targets().map(([to, name]) => host.chip(t, `bots-routine-to-${to}`, name, (_e, cx) => { form.to = to; cx.notify(); }, form.to === to))))
        .when(Boolean(channelOf(form.to)), (el) => el.child(says(this.reportSaid(), !this.links().some((one) => one.name === channelOf(form.to)))))
        .child(row(tr("Check first"), text(Textarea.new(this.check).h(60).line_height("20px"))).items_start().py(12)))
      .child(h_flex().px(14).pt(4).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-routine-cancel", tr("Cancel"), (_e, cx) => { this.form = null; cx.notify(); }))
        .child(host.button(t, "bots-routine-create", editing ? (busy ? tr("Saving…") : tr("Save")) : busy ? tr("Turning on…") : tr("Turn on"), (_e, cx) => this.create(cx), { primary: true, off: busy || !this.ready() })));
  }

  view(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this;
    const proposed = (this.routines ?? []).filter((r) => r.state === "proposed"), own = (this.routines ?? []).filter((r) => r.state !== "proposed");
    const make = host.button(t, "bots-routine-new", tr("New routine"), (_e, cx) => { this.begin({}, cx); cx.notify(); });
    return v_flex().id(`bots-routines-${this.id}`).flex_1().min_h(0).overflow_y_scroll().px(14).pt(12).pb(28).gap(22)
      .when(Boolean(this.error), (el) => el.child(div().px(11).text_size(12.5).text_color(t.blocked).child(tr("Couldn't load them: {error}", { error: this.error }))))
      .when(proposed.length > 0, (el) => el.child(v_flex().flex_none().gap(8).child(label(this.ui, t, tr("The bot would like to"))).children(proposed.map((r) => this.proposal(t, r)))))
      .child(v_flex().flex_none().gap(8).child(label(this.ui, t, tr("Routines")))
        .children(!this.routines ? (this.error ? [] : [this.quiet(t, tr("Loading…"))]) : own.length ? [plate(this.ui, t).children(own.map((r) => this.row(t, r)))] : [this.quiet(t, tr("None yet."))])
        .child(this.quiet(t, tr("What this bot does by itself, at a time or when something happens. It goes on while this window is closed."))))
      // One that is changed has the form where it is.
      .child(this.form && !this.form.edit ? this.formView(t) : h_flex().flex_none().px(11).child(make));
  }
}
