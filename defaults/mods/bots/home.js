// The first page: what should be done next, what waits for the person, what is
// under way, and what was done meanwhile. `host` is the Bots view, `ui` is what
// gpui gives.

import { logo, mainBot, setMain, worker } from "./coding.js";
import { WIDE, ago, avatar, card, desk, dropdown, entry, flip, folderName, label, link, lit, pill, plate, round, tilde, unbreak, until } from "./look.js";
import { oneLine, outcome } from "./routines.js";
import { draftCard, draftOf } from "./safety.js";
import { categoryName, subjectName } from "./memory.js";
import { taskColor, TASK_WORDS } from "./subagents.js";
import { structured } from "./transcript.js";
import { tr } from "./i18n.js";

const SHOWN = 12;
const I = (name) => `mods/workspace-chrome/${name}.svg`;

/** A branch for a job, from its first words. */
export function branchFor(text, salt = Math.random().toString(36).slice(2, 6)) {
  const words = text.normalize("NFC").toLowerCase().replace(/[^\p{L}\p{N}]+/gu, " ").trim().split(" ").filter(Boolean);
  const name = words.slice(0, 5).join("-").slice(0, 40).replace(/-+$/, "");
  return `${name || "job"}-${salt}`;
}

/**
 * What only the person can decide, bots and agents that wait in their terminal first.
 * A bot without a terminal asks through the daemon, which lists that under `waiting`.
 * `approvals` are the bots in a terminal whose question can be answered from here: `keys` says so.
 */
export function needs({ waiting = [], bots = [], agents = [], approvals = [], status }) {
  const asked = bots.filter((bot) => !structured(bot) && status(bot.id) === "blocked").map((bot) => {
    const keyed = approvals.find((one) => one.bot === bot.id && one.keys === true);
    return { kind: "terminal", bot: bot.id, id: `terminal:${bot.id}`, title: keyed?.reason || tr("Asks something in its terminal"), text: "", keys: Boolean(keyed) };
  });
  const others = agents.filter((agent) => agent.status === "blocked")
    .map((agent) => ({ kind: "agent", id: agent.address, title: agent.title, who: agent.program?.name ?? tr("An agent"), where: agent.space_name, text: "" }));
  // Each thing once, also if the daemon lists what a terminal asks.
  return [...asked, ...others, ...waiting.filter((one) => !asked.some((other) => other.id === one.id))];
}

/** What was done, in a line. */
export function deed(one) {
  if (one.kind === "change") return tr("Changed {what}", { what: subjectName(one.title ?? "") });
  if (one.kind === "outgoing") return tr("Posted in {where}", { where: one.title });
  if (one.kind === "fact") return `${tr("Remembered")} · ${categoryName(one.title ?? "")}`;
  const title = one.title ?? tr("A routine that is gone");
  return one.state === "failed" ? tr("{title} failed", { title }) : one.nothing_new ? tr("{title}: nothing new", { title }) : title;
}

export class HomePage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.done = null; // { activity, done, failed, more }
    this.error = null;
    this.said = null; // what became of the last job: { text, bad }
    this.limit = SHOWN;
    this.open = new Set();
    this.job = ui.TextareaState.new({ placeholder: tr("What should be done?") });
    this.job.set_auto_grow(2, 14);
    this.job.on("change", (_e, cx) => cx.notify());
    // As in a chat: Enter hands it over, and with Shift it breaks the line.
    this.job.on("submit", (e, cx) => {
      if (e.shift) return;
      unbreak(this.job);
      this.start(cx);
    });
  }

  focus() { this.job.focus(); }

  /** The programs a job can be given to, besides bots. */
  get agents() { return this.host.agents.filter((agent) => agent.installed); }

  async load() {
    try {
      this.done = await this.host.botd(["activity", "--limit", String(this.limit)]);
      this.error = null;
    } catch (e) {
      this.error = e.code === "missing" ? null : e.message;
    }
  }

  // Who does it, and where

  /** The bot or program that gets the job: what was chosen last, as long as it is there, or the main bot. */
  who() {
    const { bots, app } = this.host, last = app.shared("bots.who") ?? {};
    const bot = bots.find((one) => one.id === last.bot), agent = this.agents.find((one) => one.key === last.agent);
    if (bot) return { bot };
    if (agent) return { agent };
    return bots[0] ? { bot: bots[0] } : this.agents[0] ? { agent: this.agents[0] } : {};
  }

  /** Where a program works: the shown space's folder until the person chose another. */
  where() {
    const { app } = this.host, chosen = app.shared("bots.where"), active = app.spaces().find((s) => s.active && !s.machine);
    return chosen || app.focused()?.cwd && !app.focused()?.terminal?.includes("/") && app.focused().cwd || active?.folder || app.home();
  }

  start(cx) {
    const text = this.job.value().trim(), { bot, agent } = this.who(), { host } = this, { app } = host;
    if (!text) return;
    this.said = null;
    if (bot) {
      const at = { kind: "bot", id: bot.id };
      this.job.set_value("");
      host.go(at, cx);
      return host.post(at, text, cx);
    }
    if (!agent) return;
    const folder = this.where();
    if (app.shared("bots.apart")) {
      app.openOverlay({ mod: "worktree", kind: "dialog", width: 440, height: 260,
        props: { action: "new", folder, machine: null, branch: branchFor(text), argv: agent.run, task: text, focus: false } });
    } else {
      // Beside what is there for that folder, or in a space of its own.
      const space = app.spaces().find((s) => !s.machine && s.folder === folder);
      app.run(space ? "tab.new" : "space.new", { ...(space ? { space: space.id } : {}), folder, argv: agent.run, task: text, focus: false });
      this.said = { text: tr("{agent} is on it in {folder}. You find it under Agents.", { agent: agent.name, folder: folderName(folder, app.home()) }) };
    }
    this.job.set_value("");
    cx.notify();
  }

  // Drawing

  mark(agent, size) { return logo(this.ui, agent, size); }

  pickers(t) {
    const { host, ui } = this, { app } = host, { bot, agent } = this.who(), user = app.home(), folder = this.where();
    const choose = (value) => () => app.setShared("bots.who", value);
    const people = [
      ...(host.bots.length ? [{ heading: tr("Bots, which keep at it") }] : []),
      ...host.bots.map((one) => ({ key: `bot-${one.id}`, label: one.name, note: one.about || (one.primary ? tr("Your main bot") : ""), on: bot?.id === one.id, mark: avatar(ui, t, one, host.mood(one.id), 22, t.popover), pick: choose({ bot: one.id }) })),
      ...(this.agents.length ? [{ heading: tr("Agents, for one job in a tab") }] : []),
      ...this.agents.map((one) => ({ key: `agent-${one.key}`, label: one.name, on: agent?.key === one.key, mark: this.mark(one), pick: choose({ agent: one.key }) })),
      { heading: "" },
      { key: "new", label: tr("New bot…"), icon: I("plus"), pick: (cx) => host.go({ kind: "page", id: "new-bot" }, cx) },
    ];
    const who = dropdown(ui, t, host.menus, "bots-who", pill(ui, t, "bots-who", {
      mark: bot ? avatar(ui, t, bot, "idle", 16) : agent ? this.mark(agent, 13) : null, label: bot?.name ?? agent?.name ?? tr("Nobody yet"), more: true,
      tip: tr("Who does it"), onClick: (_e, cx) => flip(host.menus, "bots-who", cx),
    }), people, { width: 270 });
    if (bot) {
      const place = bot.working_directory;
      return [who, ...(place ? [pill(ui, t, "bots-home-place", { icon: I("folder"), label: folderName(place, user), tip: tr("{name} works in {folder}", { name: bot.name, folder: tilde(place, user) }), onClick: (_e, cx) => host.see(bot.id, "about", cx) })] : [])];
    }
    const folders = [...new Set(app.spaces().filter((s) => !s.machine && s.folder).map((s) => s.folder))];
    const places = dropdown(ui, t, host.menus, "bots-where", pill(ui, t, "bots-where", {
      icon: I("folder"), label: folderName(folder, user), more: true, tip: tilde(folder, user), onClick: (_e, cx) => flip(host.menus, "bots-where", cx),
    }), [
      ...folders.map((path) => ({ key: path, label: folderName(path, user), note: folderName(path, user) === tilde(path, user) ? "" : tilde(path, user), on: path === folder, icon: I("folder"), pick: () => app.setShared("bots.where", path) })),
      { key: "other", label: tr("Another folder…"), icon: I("folder-plus"), pick: (cx) => cx.spawn(async () => {
        const path = await app.pickFolder({ prompt: tr("Work here") });
        if (path) app.setShared("bots.where", path);
      }) },
    ], { width: 300 });
    const apart = Boolean(app.shared("bots.apart"));
    return [who, places, pill(ui, t, "bots-apart", {
      icon: I("git-branch"), label: tr("Own worktree"), on: apart, tip: tr("Work on a branch in a checkout of its own, so that nothing gets in your way"), onClick: () => app.setShared("bots.apart", !apart),
    })];
  }

  section(t, title, n, ...children) {
    return this.ui.v_flex().flex_none().w_full().max_w(WIDE).gap(8).child(label(this.ui, t, n ? `${title} · ${n}` : title)).children(children);
  }

  face(t, id, size = 28) {
    const bot = this.host.bots.find((one) => one.id === id);
    return avatar(this.ui, t, bot ?? { id }, bot ? this.host.mood(id) : "off", size, card(t));
  }

  /** The mark of a program that is no bot, or of a terminal nothing is known of. */
  sign(t, program) {
    const { h_flex, svg } = this.ui;
    return h_flex().size(28).flex_none().items_center().justify_center().rounded(14).bg(lit(t)).child(program?.icon ? this.mark(program, 15) : svg(I("terminal")).size(14).text_color(t.muted));
  }

  /** What a line says at its end, in few letters. */
  aside(t, text) { return this.ui.div().flex_none().max_w(220).truncate().text_size(12).text_color(t.muted).child(text); }

  /** Something that waits: who wants what, and the answers there are. */
  need(t, one) {
    const { h_flex } = this.ui, { host } = this;
    const name = host.bots.find((bot) => bot.id === one.bot)?.name ?? one.who ?? one.bot ?? "", job = host.tasks.find((task) => task.id === one.id);
    // What a bot prepared: by its title, else by its kind as the daemon names it.
    const prepared = one.title || (one.draft_kind ? tr("a {kind}", { kind: one.draft_kind }) : tr("a draft"));
    const says = {
      change: [tr("{name} wants to change {what}", { name, what: subjectName(one.title ?? "") }), one.text],
      routine: [tr("{name} suggests a routine: {title}", { name, title: one.title }), `${one.when} · ${one.text}`],
      outgoing: [one.state === "waiting" ? tr("{name} wants to post in {where}", { name, where: one.title }) : tr("A post of {name} did not reach {where}", { name, where: one.title }), one.text],
      draft: [one.target ? tr("{name} prepared {what} for {target}", { name, what: prepared, target: one.target }) : tr("{name} prepared {what}", { name, what: prepared }), one.text],
      choice: [one.subagent ? tr("A subagent of {name} asks", { name }) : tr("{name} asks", { name }), one.text],
      fact: [one.bot ? `${tr("{name} wants to remember this", { name })} · ${categoryName(one.title ?? "", { name })}` : `${tr("A fact waits for you")} · ${categoryName(one.title ?? "")}`, one.text],
      approval: [tr("{who} wants to use {tool}", { who: one.subagent ? tr("A subagent of {name}", { name }) : name, tool: one.title || tr("a tool") }), [one.subagent?.title, one.text].filter(Boolean).join(" · ")],
      task: [job?.coding ? tr("{worker} needs you for {name}", { worker: worker(host, job), name }) : tr("A subagent of {name} needs you", { name }), one.title],
      // Its browser waits at a sign-in, a code, a puzzle or a payment: the page is in its chat.
      handover: [tr("{name} needs you in its browser", { name }), one.text],
      terminal: [tr("{name} needs you", { name }), one.title],
      agent: [tr("{name} needs you", { name }), [one.title, one.where].filter(Boolean).join(" · ")],
    }[one.kind] ?? [name, one.title];
    const id = one.id, busy = host.doing.has(`need:${id}`), keeper = one.bot ?? host.bots[0]?.id ?? null;
    const tell = (args) => (_e, cx) => host.act(cx, `need:${id}`, async () => { await host.botd(args); await host.overview(); });
    const button = (key, label, onClick, primary = false) => host.button(t, `bots-need-${key}-${id}`, label, onClick, { primary, off: busy });
    // A yes or a no that the daemon passes on: to the harness of a session, or as keys into a terminal.
    const decides = [button("deny", tr("Deny"), (_e, cx) => host.decide(id, false, cx)), button("allow", tr("Allow"), (_e, cx) => host.decide(id, true, cx), true)];
    const answers = {
      change: () => [button("look", tr("Look"), (_e, cx) => host.see(one.bot, "memory", cx)), button("yes", tr("Allow"), tell(["change", "approve", one.bot, id]), true)],
      routine: () => [button("look", tr("Look"), (_e, cx) => host.go({ kind: "page", id: "automations" }, cx)), button("yes", tr("Turn on"), tell(["routine", "approve", id]), true)],
      outgoing: () => [button("look", tr("Look"), (_e, cx) => host.go({ kind: "bot", id: one.bot }, cx))],
      draft: () => [button("look", tr("Look"), (_e, cx) => host.go({ kind: "bot", id: one.bot }, cx), true)],
      handover: () => [button("look", tr("Open#verb"), (_e, cx) => host.go({ kind: "bot", id: one.bot }, cx), true)],
      // It read like an instruction to a bot, or the bot saves only what the person agreed to.
      fact: () => [...(keeper ? [button("look", tr("Look"), (_e, cx) => host.see(keeper, "memory", cx))] : []), button("no", tr("Reject"), tell(["know", "forget", id])), button("yes", tr("Accept"), tell(["know", "accept", id]), true)],
      choice: () => [button("answer", tr("Answer"), (_e, cx) => host.go({ kind: "bot", id: one.bot, asked: id }, cx), true)],
      task: () => [button("open", tr("Open#verb"), () => host.openTerminal(one.terminal ?? host.taskTerminal(id)?.address), true)],
      approval: () => decides,
      terminal: () => [button("open", tr("Open#verb"), () => host.openTerminal(host.terminal(one.bot)?.address), !one.keys), ...(one.keys ? decides : [])],
      agent: () => [button("open", tr("Open#verb"), () => host.openTerminal(id), true)],
    }[one.kind]?.() ?? [];
    return entry(this.ui, t, `bots-need-${id}`, {
      mark: one.bot ? this.face(t, one.bot) : this.sign(t), title: says[0], note: says[1],
      end: [...(one.at ? [this.aside(t, ago(one.at))] : []), h_flex().flex_none().gap(6).children(answers)],
    });
  }

  /** Something that goes on by itself. What works in a terminal is watched there. */
  going(t) {
    const { host } = this;
    const row = (id, mark, title, note, onClick, end = []) => entry(this.ui, t, id, { mark, title, onClick, end: [this.aside(t, note), ...end] });
    const tasks = host.tasks.filter((task) => task.state !== "blocked"), runs = host.routines.filter((one) => ["due", "queued", "running"].includes(one.last_run?.state) && !tasks.some((task) => task.run && task.run === one.last_run?.id));
    const busy = host.bots.filter((bot) => host.status(bot.id) === "working" && !runs.some((one) => one.bot === bot.id));
    const waits = host.bots.filter((bot) => (bot.queue?.queued ?? 0) > 0 && !busy.includes(bot)), agents = host.others().filter((one) => one.status === "working");
    return [
      ...busy.map((bot) => row(`bots-going-${bot.id}`, this.face(t, bot.id), bot.last?.from === "user" ? bot.last.text : tr("{name} is working", { name: bot.name }), bot.name, (_e, cx) => host.go({ kind: "bot", id: bot.id }, cx))),
      ...waits.map((bot) => row(`bots-waits-${bot.id}`, this.face(t, bot.id), bot.queue.queued === 1 ? tr("{n} message waits for {name}", { n: bot.queue.queued, name: bot.name }) : tr("{n} messages wait for {name}", { n: bot.queue.queued, name: bot.name }), tr("waiting"), (_e, cx) => host.go({ kind: "bot", id: bot.id }, cx))),
      ...runs.map((one) => row(`bots-going-${one.id}`, this.face(t, one.bot), one.name, outcome(one.last_run), (_e, cx) => host.go({ kind: "page", id: "automations", open: one.id }, cx))),
      ...tasks.map((task) => row(`bots-going-${task.id}`, this.face(t, task.bot), task.title, [worker(host, task), tr(TASK_WORDS[task.state] ?? task.state)].join(" · "), () => host.watch(task.bot, task.id), [host.dot(t, taskColor(task.state))])),
      ...agents.map((one) => row(`bots-going-${one.address}`, this.sign(t, one.program), one.title || (one.program?.name ?? tr("An agent")), one.space_name, () => host.openTerminal(one.address), [host.dot(t, "working")])),
    ];
  }

  /** Something that was done. */
  past(t, one) {
    const { svg } = this.ui, { host } = this, bad = one.state === "failed";
    const open = (_e, cx) => {
      if (one.kind === "run") return host.go({ kind: "page", id: "automations", open: one.routine }, cx);
      if (one.kind === "outgoing") return host.go({ kind: "bot", id: one.bot }, cx);
      host.see(one.bot, one.kind === "task" ? "jobs" : "memory", cx);
    };
    return entry(this.ui, t, `bots-past-${one.id}`, {
      mark: this.face(t, one.bot), title: deed(one), note: oneLine(one.text), noteColor: bad ? t.blocked : t.muted, onClick: open,
      end: [this.aside(t, ago(one.at)), svg(I(bad ? "x" : "check")).size(14).flex_none().text_color(bad ? t.blocked : t.done)],
    });
  }

  /** Whom to talk to first, until the person said so or does not want one. */
  main(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { app } = host;
    if (!host.settings?.coding || mainBot(host) || app.shared("bots.nomain")) return [];
    const make = (_e, cx) => host.go({ kind: "page", id: "new-bot", main: true }, cx), busy = host.doing.has("main");
    return [plate(this.ui, t).id("bots-main").max_w(WIDE).p(14).gap(12)
      .child(h_flex().gap(14).items_start().child(avatar(this.ui, t, { id: "assistant" }, "idle", 44, card(t)))
        .child(v_flex().flex_1().min_w(0).gap(3).child(div().text_size(14).font_semibold().text_color(t.foreground).child(host.bots.length ? tr("Choose your main bot") : tr("Begin with a main bot")))
          .child(div().text_size(12.5).line_height("19px").text_color(t.muted).child(tr("The one you talk to first. It knows your other bots and asks them, hands coding work to the agent you choose, and puts together for you what comes back."))))
        .child(round(this.ui, t, "bots-main-later", I("x"), tr("Not now"), () => app.setShared("bots.nomain", true), { size: 24, glyph: 12, bare: true })))
      .child(h_flex().flex_wrap().gap(7).items_center()
        .children(host.bots.map((bot) => pill(this.ui, t, `bots-main-${bot.id}`, { mark: avatar(this.ui, t, bot, "idle", 16), label: bot.name, tip: bot.about || tr("Make {name} your main bot", { name: bot.name }), onClick: (_e, cx) => { if (!busy) setMain(host, bot.id, cx); } })))
        .child(host.button(t, "bots-main-new", host.bots.length ? tr("A new one") : tr("Create it"), make, { primary: !host.bots.length })))];
  }

  /**
   * What waits to go out, as the card it is in a chat: a bot's draft, or a post in a channel's outbox. All of it comes from the
   * daemon's list of drafts; of one that is not there yet, what the overview says. Null with a daemon from before, which lists neither.
   */
  draft(one) {
    const { host } = this;
    if (!host.prepared || !["draft", "outgoing"].includes(one.kind)) return null;
    const listed = host.prepared.find((draft) => draft.id === one.id);
    return listed ? draftOf(listed) : one.kind === "draft" ? draftOf({ ...one, partial: true }) : null;
  }

  view(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this;
    const { bot, agent } = this.who(), text = this.job.value().trim(), waiting = host.needs();
    // Drafts are cards with all that would go out, below the lines of what else waits.
    const cards = waiting.map((one) => this.draft(one)).filter(Boolean), lines = waiting.filter((one) => !this.draft(one));
    const going = this.going(t), past = this.done?.activity ?? [], calm = !past.length && !waiting.length;
    const next = host.routines.filter((one) => one.state !== "paused" && one.state !== "proposed" && one.next_at).sort((a, b) => a.next_at.localeCompare(b.next_at)).slice(0, 3);
    const strip = host.strip(t, "bots-home-trouble"), wrong = ["missing", "outdated", "error"].includes(host.daemon.state);
    const quiet = (words) => div().px(11).text_size(12).text_color(t.muted).child(words), list = (rows) => plate(this.ui, t).children(rows);
    const older = (_e, cx) => { this.limit += 30; cx.spawn(async (cx) => { await this.load(); cx.notify(); }); };
    return v_flex().id("bots-home").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).gap(26)
      .child(div().flex_none().h(calm ? 96 : 18))
      .child(v_flex().flex_none().w_full().max_w(WIDE).gap(14)
        .child(div().px(11).text_size(22).font_semibold().text_color(t.foreground).child(this.greeting(waiting.length)))
        .child(desk(this.ui, t, { id: "bots-job", state: this.job, off: !text || (!bot && !agent), label: tr("Start"), left: this.pickers(t), onSend: (_e, cx) => this.start(cx) }))
        .when(Boolean(this.said), (el) => el.child(quiet(this.said?.text ?? ""))))
      .children(strip ? [strip.w_full().max_w(WIDE)] : [])
      .children(this.main(t))
      .children(waiting.length ? [this.section(t, tr("Needs you"), waiting.length, ...(lines.length ? [list(lines.map((one) => this.need(t, one)))] : []),
        ...cards.map((draft) => draftCard(host, this.ui, t, draft, { where: "home" })))] : [])
      .children(going.length ? [this.section(t, tr("Under way"), going.length, list(going))] : [])
      .children(next.length ? [this.section(t, tr("Next"), 0, list(next.map((one) => entry(this.ui, t, `bots-next-${one.id}`, {
        mark: this.face(t, one.bot), title: one.name, end: [this.aside(t, until(one.next_at))], onClick: (_e, cx) => host.go({ kind: "page", id: "automations", open: one.id }, cx),
      }))))] : [])
      .children(past.length ? [this.section(t, tr("Done"), 0, list(past.map((one) => this.past(t, one))), ...(this.done.more ? [h_flex().justify_center().child(link(this.ui, t, "bots-past-more", tr("Show older"), older))] : []))] : [])
      .children(this.error && !wrong ? [quiet(tr("Couldn't load what was done: {error}", { error: this.error }))] : []);
  }

  greeting(waiting) {
    if (waiting) return waiting === 1 ? tr("One thing needs you") : tr("{n} things need you", { n: waiting });
    const hour = new Date().getHours();
    return hour < 5 || hour >= 22 ? tr("The herd keeps watch") : hour < 12 ? tr("Good morning") : hour < 18 ? tr("Good afternoon") : tr("Good evening");
  }
}
