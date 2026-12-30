// A bot's memory page: who it is, what it knows, its skills, what it wants
// to change about them, and what was changed. What it knows are single facts
// that the daemon keeps: those of the four categories that every bot shares,
// and this bot's own notes. A daemon from before has a page of notes instead
// (MEMORY.md), and that is what shows then. `host` is the Bots view, which
// owns the calls and the common elements; `ui` is what gpui gives.

import { diff } from "./diff.js";
import { entry, label, link, plate } from "./look.js";
import { clock } from "./transcript.js";
import { tr } from "./i18n.js";

const TITLES = { soul: "Persona", memory: "Memory" };
const FILES = { soul: "SOUL.md", memory: "MEMORY.md" };
const HINTS = {
  soul: "Who this bot is and how it should behave. Told to it whenever it starts.",
  memory: "What it should know in every conversation. It can suggest additions.",
};
const I = (name) => `mods/workspace-chrome/${name}.svg`;
const DONE = { applied: "Applied", undone: "Undone", rejected: "Rejected", shared: "Shared with all bots" };
const RULES = {
  ignore_instructions: "tells it to ignore instructions", new_identity: "gives it another identity", hide_from_person: "tells it to hide something from you",
  fake_role: "poses as a system message", send_secrets: "sends secrets somewhere", run_download: "runs something it downloads",
  skip_approval: "skips approvals", invisible_text: "has text you cannot see",
};
/** The categories of memory, in the order they are told to a bot: what each is called, and what belongs there. */
export const CATEGORIES = [
  ["profile", "About you", "What you like, how you work, what you are called"],
  ["rule", "Standing preferences", "How you always want something done. Every bot follows them, and only you set them"],
  ["world", "People, places and organizations", "Who and what is around you"],
  ["project", "Ongoing projects", "Goals, where things stand, what was decided"],
  ["bot", "Its own notes", "What only this bot needs. No other bot is told"],
];
/** A daemon from before there were facts, or a program from before: it says so with one of these. */
export const FROM_BEFORE = ["unknown_op", "usage"];
/** So many facts are asked for at once. */
const MOST_FACTS = 500;
const FACT_RULES = { ...RULES, read_outside_in_this_turn: "was saved in a turn that read from outside" };

/** What a category is called; a bot's notes by its name. */
export function categoryName(key, bot = null) {
  if (key === "bot") return bot?.name ? tr("{name}'s own notes", { name: bot.name }) : tr("A bot's own notes");
  return tr(CATEGORIES.find(([id]) => id === key)?.[1] ?? key);
}

/** The day of a time, as the daemon writes it. */
export const day = (at) => (typeof at === "string" && /^\d{4}-\d{2}-\d{2}/.test(at) ? at.slice(0, 10) : "");

/** Where a fact is from, in words. `name` gives a bot's name for its id. */
export function sourceSaid(fact, name = (id) => id) {
  const { kind, by, origin } = fact.source ?? {}, who = by ? name(by) : null;
  if (kind === "outside") return who ? tr("From {origin}, checked by {who}", { origin: origin || tr("outside"), who }) : tr("From {origin}, checked", { origin: origin || tr("outside") });
  if (kind === "file") return who ? tr("From {who}'s old MEMORY.md", { who }) : tr("From an old MEMORY.md");
  if (kind === "agent") return who ? tr("{who} concluded it", { who }) : tr("A bot concluded it");
  return who ? tr("You told {who}", { who }) : tr("You saved it");
}

/** What there is to say of a fact below its words: what it is about, where it is from, since when it holds. */
export function factNote(fact, name) {
  const about = fact.subject ? (fact.kind ? tr("about {subject} ({kind})", { subject: fact.subject, kind: fact.kind }) : tr("about {subject}", { subject: fact.subject })) : "";
  const since = day(fact.valid_from), until = day(fact.valid_to);
  return [fact.id, about, sourceSaid(fact, name), until ? tr("{since} to {until}", { since, until }) : since ? tr("since {since}", { since }) : ""].filter(Boolean).join(" · ");
}

/** Why a fact waits for the person, in words. */
export const factWarnings = (fact) => [...new Set((fact.findings ?? []).map((f) => tr("It {what}.", { what: tr(FACT_RULES[f.rule] ?? "reads like an instruction to a bot") })))];

/** The conversation a fact was learnt in, as the page that shows it: null where none is known. */
export function placeOf(conv, entry) {
  const [kind, id] = String(conv ?? "").split(/:(.*)/s);
  return ["bot", "room"].includes(kind) && id ? { kind, id, ...(entry ? { found: entry } : {}) } : null;
}

/** The facts of each category that has some, in the order of the categories. */
export function byCategory(facts, only = "all") {
  return CATEGORIES.map(([key]) => [key, facts.filter((fact) => fact.category === key)]).filter(([key, list]) => (only === "all" ? list.length > 0 : key === only));
}

export const TEMPLATE = "---\nname: my-skill\ndescription: What it does, and when to use it\n---\n\nHow to do it, step by step.\n";

/** `soul`, `memory` or `skill:<name>` for a person. */
export const subjectName = (subject) => FILES[subject] ?? tr("the skill {name}", { name: subject.replace(/^skill:/, "") });

/** The name a SKILL.md gives itself, which is its folder's too. */
export const skillName = (text) => text.match(/^---\r?\n[\s\S]*?^name:[ \t]*["']?([^"'\s]+)["']?[ \t]*$/m)?.[1] ?? "";

/** Who wants or made a change. */
const whose = (change, bot) => change.from === "[user]" ? tr("You") : change.from === "[file]" ? tr("An edit outside Nightherd") : bot.name;

/** What a proposal looks like to the guard, in words. */
export const warnings = (change) => [...new Set((change.findings ?? []).map((f) =>
  tr("Line {line} {what}.", { line: f.line, what: tr(RULES[f.rule] ?? (f.risk === "secret" ? "looks like a secret" : "looks like a planted instruction")) })))];

export class MemoryPage {
  constructor(host, ui, bot) {
    this.host = host;
    this.ui = ui;
    this.id = bot;
    this.data = null; // { soul, memory, skills, held, problems, pending, past, facts }; facts is { list, more, waiting }, or null from a daemon without them
    this.error = null;
    // { subject, was, skill }: the skill that was opened, null for a new one. For a fact: { subject: "fact", how: "add" | "correct" | "change", id, category, was }
    this.editing = null;
    this.only = "all"; // the category that shows
    this.unfolded = new Set(); // facts that show where they are from and how they changed
    this.histories = new Map(); // by fact: its states, the oldest first
    this.sure = null; // the fact that one more press forgets
    this.forgot = null; // what was just forgotten: { ids, told }
    this.found = null; // the fact that a search led here for
    this.asked = 0;
    this.open = new Set();
    this.texts = new Map(); // unfolded skills
    this.area = ui.TextareaState.new({ rows: 14 });
    this.area.on("change", (_e, cx) => cx.notify());
  }

  async load() {
    const asked = ++this.asked, ask = (...args) => this.host.botd(args);
    try {
      const [soul, memory, skills, waiting, { changes = [] }, facts] = [
        await ask("soul", "show", this.id), await ask("memory", "show", this.id),
        await ask("skill", "list", this.id), await ask("change", "list", this.id, "--pending"), await ask("change", "list", this.id, "--limit", "60"),
        await this.facts(ask),
      ];
      const pending = [];
      for (const { id } of waiting.changes ?? []) pending.push((await ask("change", "show", this.id, id)).change);
      // An older look must not undo what a newer one shows.
      if (asked !== this.asked) return;
      this.data = {
        soul, memory, skills: skills.skills ?? [], held: skills.held ?? [], problems: skills.problems ?? [],
        // The names of the skills that all bots share. Null from a daemon that has none to share.
        shared: Array.isArray(skills.shared) ? [...skills.shared, ...(skills.shared_problems ?? []).map((one) => ({ name: one.id }))].map((one) => one.name) : null,
        pending, past: changes.filter((c) => c.state !== "pending"), facts,
      };
      this.error = null;
      this.sought();
    } catch (e) {
      if (asked === this.asked) this.error = e.message;
    }
  }

  /** The shared facts and this bot's notes that hold now, and those that wait for the person. Null from a daemon that keeps a page instead. */
  async facts(ask) {
    try {
      const now = await ask("know", "list", "--bot", this.id, "--limit", String(MOST_FACTS));
      const waiting = await ask("know", "list", "--bot", this.id, "--pending", "--limit", "50");
      return { list: now.facts ?? [], more: now.more ?? 0, waiting: waiting.facts ?? [] };
    } catch (e) {
      if (FROM_BEFORE.includes(e.code)) return null;
      throw e;
    }
  }

  /** The fact a search led here for, once: it shows first, with all there is to it. */
  sought() {
    const asked = this.host.app.shared("bots.fact");
    if (!asked || asked.bot !== this.id || asked.t === this.soughtAt || Date.now() - asked.t > 15000) return;
    this.soughtAt = asked.t;
    this.found = asked.id;
    this.unfolded.add(asked.id);
    this.history(asked.id);
  }

  name(id) { return this.host.item({ kind: "bot", id })?.name ?? `@${id}`; }

  async history(id) {
    const shown = await this.host.botd(["know", "history", id]).catch(() => null);
    if (shown) this.histories.set(id, shown.history ?? []);
  }

  unfoldFact(id, cx) {
    this.sure = null;
    if (this.unfolded.delete(id)) return cx.notify();
    this.unfolded.add(id);
    cx.notify();
    cx.spawn(async (cx) => { await this.history(id); cx.notify(); });
  }

  /** Begins to write a fact: a new one, a correction of one that was wrong, or the newer state of one that changed. */
  write(how, fact, cx) {
    const category = fact?.category ?? (this.only === "all" ? "profile" : this.only);
    this.editing = { subject: "fact", how, id: fact?.id ?? null, category, first: category, was: how === "add" ? "" : fact.text };
    this.forgot = this.sure = null;
    this.area.set_value(how === "add" ? "" : fact.text);
    this.area.focus();
    cx.notify();
  }

  /** Saves what was written. The daemon says why not: a secret, an address, a rule that is not the person's to a bot. */
  keep(cx) {
    const { how, id, category, first } = this.editing, text = this.area.value().trim(), whose = category === "bot" ? ["--bot", this.id] : [];
    // After --, so that a text may begin with dashes; a lone "-" would mean standard input.
    const said = ["--", text === "-" ? "- " : text];
    const args = how === "correct" ? ["know", "correct", id, ...(category !== first ? ["--category", category] : []), ...said]
      : ["know", "save", category, ...whose, ...(how === "change" ? ["--replaces", id] : []), ...said];
    this.host.act(cx, "save:fact", async () => {
      let done;
      try { done = await this.host.botd(args); } finally { await this.load(); }
      this.editing = null;
      const { fact } = done;
      if (fact?.id) this.histories.delete(fact.id);
      if (id) this.histories.delete(id);
      await this.host.overview();
      if (done.known) this.host.notice = { text: tr("Known already, as {id}.", { id: fact.id }), bad: false };
      else if (fact?.pending) this.host.notice = { text: tr("It reads like an instruction to a bot, so it waits for you above."), bad: false };
    });
  }

  /** Lets a fact count that waited for the person. */
  accept(id, cx) { this.act(cx, `fact:${id}`, "know", "accept", id); }

  /** Removes a fact with all its earlier states, at the second press. Bots that run are told by the daemon. */
  forget(id, cx) {
    if (this.sure !== id) {
      this.sure = id;
      return cx.notify();
    }
    this.sure = null;
    this.host.act(cx, `fact:${id}`, async () => {
      let gone;
      try { gone = await this.host.botd(["know", "forget", id]); } finally { await this.load(); }
      this.unfolded.delete(id);
      this.histories.delete(id);
      if (this.found === id) this.found = null;
      this.forgot = { ids: gone.forgotten ?? [id], told: gone.told ?? [] };
      await this.host.overview();
    });
  }

  /**
   * New sessions for the bots that were told to forget, or for this one when none runs: what a harness
   * wrote down of a session is only gone with the session, and one that is taken up again later has it still.
   */
  anew(cx) {
    const told = this.forgot.told.length ? this.forgot.told : [this.id];
    this.host.act(cx, "fact:anew", async () => {
      for (const bot of told) await this.host.newer(["bot", "start", bot, "--new"], { timeout: 60000 });
      this.forgot = null;
      await this.host.overview();
      this.host.notice = { text: tr("{names} began anew.", { names: told.map((id) => this.name(id)).join(", ") }), bad: false };
    });
  }

  /** Opens the conversation a fact was learnt in, at what was said there. */
  toSource(fact, cx) {
    const place = placeOf(fact.source?.conv, fact.source?.entry);
    if (place && this.host.item(place)) this.host.go(place, cx);
  }

  /** Runs a command, then shows what came of it. */
  act(cx, name, ...args) {
    this.host.act(cx, name, async () => {
      try { await this.host.botd(args); } finally { await this.load(); }
      this.editing = name.startsWith("save:") ? null : this.editing;
      await this.host.overview();
    });
  }

  edit(subject, text, cx, skill = null) {
    this.editing = { subject, was: text, skill };
    this.area.set_value(text);
    this.area.focus();
    cx.notify();
  }

  save(cx) {
    const { subject, skill } = this.editing, text = this.area.value();
    // A lone "-" would mean standard input.
    const said = ["--", text === "-" ? "- " : text];
    if (TITLES[subject]) this.act(cx, `save:${subject}`, subject, "write", this.id, ...said);
    // Under the name it was opened by: with another one in the text, the daemon says why not.
    else this.act(cx, "save:skill", "skill", "write", this.id, skill ?? (skillName(text) || "unnamed"), ...said);
  }

  unfold(name, cx) {
    if (this.open.delete(name)) return cx.notify();
    this.open.add(name);
    cx.notify();
    cx.spawn(async (cx) => {
      const shown = await this.host.botd(["skill", "show", this.id, name]).catch((e) => ({ text: e.message }));
      this.texts.set(name, shown.text);
      cx.notify();
    });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().gap(8).child(label(this.ui, t, title, end)).children(children); }

  quiet(t, text) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(t.muted).child(text); }

  bad(t, text) { return this.quiet(t, text).text_color(t.blocked); }

  editor(t, title) {
    const { h_flex, v_flex, Textarea } = this.ui, { host } = this, changed = this.area.value() !== this.editing.was;
    const saving = [...host.doing].some((name) => name.startsWith("save:"));
    return v_flex().flex_none().gap(8)
      .child(plate(this.ui, t).child(Textarea.new(this.area).w_full().h(280).px(13).py(11).text_size(13).line_height("20px").text_color(t.foreground)))
      .child(this.quiet(t, title))
      .child(h_flex().gap(8).justify_end()
        .child(host.button(t, "bots-discard", tr("Cancel"), (_e, cx) => { this.editing = null; cx.notify(); }))
        .child(host.button(t, "bots-save", saving ? tr("Saving…") : tr("Save"), (_e, cx) => this.save(cx), { primary: true, off: saving || !changed })));
  }

  page(t, subject) {
    const { div, TextView } = this.ui, { text = "", limit_bytes, held } = this.data[subject], editing = this.editing?.subject === subject;
    const edit = link(this.ui, t, `bots-edit-${subject}`, tr("Edit"), (_e, cx) => this.edit(subject, text, cx));
    if (editing) return this.section(t, tr(TITLES[subject]), [], this.editor(t, tr("{file}, at most {n} bytes", { file: FILES[subject], n: limit_bytes })));
    return this.section(t, tr(TITLES[subject]), [edit],
      plate(this.ui, t).px(13).py(11).text_size(13).line_height("20px").child(text.trim()
        ? div().min_w(0).text_color(t.foreground).child(TextView.markdown(`bots-page-${subject}`, text).raw_html(false).selectable(true)) : div().text_color(t.muted).child(tr("Nothing yet."))),
      ...(held ? [this.bad(t, tr("The file was edited outside Nightherd. The bot is told this until you accept that above."))] : []),
      this.quiet(t, tr(HINTS[subject])));
  }

  /** A fact: what it says, and below that what it is about and where it is from. A press shows how it changed and what can be done with it. */
  fact(t, fact, { waits = false } = {}) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, { id } = fact, open = this.unfolded.has(id) || waits, busy = host.doing.has(`fact:${id}`);
    const wrong = waits ? factWarnings(fact) : [], sure = this.sure === id, place = placeOf(fact.source?.conv, fact.source?.entry);
    const earlier = (this.histories.get(id) ?? []).filter((one) => one.id !== id);
    const words = v_flex().id(`bots-fact-${id}`).flex_none().w_full().px(12).py(9).gap(2).rounded(13)
      .when(!waits, (el) => el.cursor_pointer().hover((s) => s.bg(t.hover)).on_click((_e, cx) => this.unfoldFact(id, cx)))
      .child(h_flex().gap(8).items_start()
        .child(div().flex_1().min_w(0).text_size(13).line_height("19px").text_color(t.foreground).child(fact.text))
        .when(!waits, (el) => el.child(svg(I(open ? "chevron-down" : "chevron-right")).size(14).mt(3).flex_none().text_color(t.dim))))
      .child(div().text_size(12).line_height("17px").text_color(t.muted).child(waits ? `${categoryName(fact.category, { name: this.name(this.id) })} · ${factNote(fact, (bot) => this.name(bot))}` : factNote(fact, (bot) => this.name(bot))));
    if (!open) return words;
    const buttons = waits ? [
      host.button(t, `bots-fact-accept-${id}`, tr("Accept"), (_e, cx) => this.accept(id, cx), { primary: true, off: busy }),
      host.button(t, `bots-fact-forget-${id}`, sure ? tr("Sure?") : tr("Reject"), (_e, cx) => this.forget(id, cx), { off: busy }),
    ] : [
      host.button(t, `bots-fact-correct-${id}`, tr("Correct"), (_e, cx) => this.write("correct", fact, cx), { off: busy }).tooltip(tr("It was wrong: the mistake is not kept")),
      host.button(t, `bots-fact-change-${id}`, tr("It changed"), (_e, cx) => this.write("change", fact, cx), { off: busy }).tooltip(tr("It is different now: what it was is kept with the day it ended")),
      host.button(t, `bots-fact-forget-${id}`, sure ? tr("Sure?") : tr("Forget"), (_e, cx) => this.forget(id, cx), { off: busy }).tooltip(tr("Removes it and its history everywhere")),
    ];
    return v_flex().flex_none().w_full().child(words)
      .child(v_flex().id(`bots-fact-more-${id}`).flex_none().mx(12).mb(10).px(11).py(9).gap(6).rounded(9).bg(t.hover).text_size(12).line_height("18px")
        .children(wrong.map((line) => div().text_color(t.blocked).child(line)))
        .children(earlier.length ? [div().text_color(t.dim).child(tr("Before")), ...earlier.map((one) => div().id(`bots-fact-was-${one.id}`).text_color(t.muted).child(`${[day(one.valid_from), day(one.valid_to)].filter(Boolean).join(` ${tr("to#range")} `)}: ${one.text}`))] : [])
        .when(Boolean(fact.corrected_at), (el) => el.child(div().text_color(t.dim).child(tr("Corrected {day}", { day: day(fact.corrected_at) }))))
        .when(Boolean(place && host.item(place)), (el) => el.child(h_flex().child(link(this.ui, t, `bots-fact-source-${id}`, tr("Open the conversation it is from"), (_e, cx) => this.toSource(fact, cx)))))
        .child(h_flex().flex_wrap().gap(6).pt(2).children(buttons)));
  }

  /** Where a fact is written: its category, and its words. */
  factEditor(t) {
    const { div, h_flex, v_flex, Textarea } = this.ui, { host } = this, { how, id, category, was } = this.editing, bot = { name: this.name(this.id) };
    const text = this.area.value().trim(), saving = host.doing.has("save:fact");
    // The newer state of a fact is of the same category as the fact.
    const choice = how === "change" ? [] : CATEGORIES.map(([key, , hint]) => host.chip(t, `bots-fact-category-${key}`, categoryName(key, bot), (_e, cx) => { this.editing.category = key; cx.notify(); }, category === key).tooltip(tr(hint)));
    const title = { add: tr("A new fact"), correct: tr("Correct {id}: the mistake is not kept", { id }), change: tr("What {id} is now: what it was stays as its history", { id }) }[how];
    return v_flex().id("bots-fact-editor").flex_none().gap(8)
      .child(this.quiet(t, title))
      .when(choice.length > 0, (el) => el.child(h_flex().flex_wrap().gap(5).px(4).children(choice)))
      .child(plate(this.ui, t).child(Textarea.new(this.area).w_full().h(96).px(13).py(11).text_size(13).line_height("20px").text_color(t.foreground)))
      .child(this.quiet(t, tr("{hint}. No secrets, email addresses, phone numbers or home addresses: those are not kept.", { hint: tr(CATEGORIES.find(([key]) => key === category)?.[2]) })))
      .child(h_flex().gap(8).justify_end()
        .child(host.button(t, "bots-discard", tr("Cancel"), (_e, cx) => { this.editing = null; cx.notify(); }))
        .child(host.button(t, "bots-save", saving ? tr("Saving…") : tr("Save"), (_e, cx) => this.keep(cx), { primary: true, off: saving || !text || text === was })));
  }

  /** That something was forgotten, and what a session may still remember of it. */
  forgotten(t) {
    const { div, h_flex } = this.ui, { host } = this, { ids, told } = this.forgot, busy = host.doing.has("fact:anew");
    const names = told.map((id) => this.name(id)).join(", ");
    const text = told.length === 1 ? tr("Forgot {ids}, with its history. {names} was told not to use it, but a session that runs may still remember it until it begins anew.", { ids: ids.join(", "), names })
      : told.length ? tr("Forgot {ids}, with its history. {names} were told not to use it, but a session that runs may still remember it until it begins anew.", { ids: ids.join(", "), names })
        : tr("Forgot {ids}, with its history. No bot runs now, but a session that is taken up again may still remember it: a new session of {name} begins without it.", { ids: ids.join(", "), name: this.name(this.id) });
    return plate(this.ui, t).id("bots-fact-forgotten").px(13).py(11).gap(9)
      .child(div().text_size(12.5).line_height("18px").text_color(t.foreground).child(text))
      .child(h_flex().gap(8)
        .child(host.button(t, "bots-fact-anew", busy ? tr("Starting…") : told.length > 1 ? tr("New sessions") : tr("New session"), (_e, cx) => this.anew(cx), { primary: told.length > 0, off: busy }))
        .child(host.button(t, "bots-fact-fine", tr("Leave it"), (_e, cx) => { this.forgot = null; cx.notify(); })));
  }

  /** What is known: the shared facts by category and this bot's notes, and the way to add, correct and forget. */
  known(t) {
    const { div, h_flex } = this.ui, { host } = this, { list, more } = this.data.facts, bot = { name: this.name(this.id) };
    const writing = this.editing?.subject === "fact", sought = this.found ? list.find((fact) => fact.id === this.found) : null;
    const add = link(this.ui, t, "bots-fact-add", tr("Add"), (_e, cx) => this.write("add", null, cx));
    const find = link(this.ui, t, "bots-fact-search", tr("Search"), (_e, cx) => host.go({ kind: "page", id: "search" }, cx));
    const count = (key) => list.filter((fact) => fact.category === key).length;
    const chips = h_flex().id("bots-fact-only").flex_none().flex_wrap().gap(5).px(4)
      .child(host.chip(t, "bots-fact-only-all", tr("All · {n}", { n: list.length }), (_e, cx) => { this.only = "all"; cx.notify(); }, this.only === "all"))
      .children(CATEGORIES.map(([key, , hint]) => host.chip(t, `bots-fact-only-${key}`, `${categoryName(key, bot)} · ${count(key)}`, (_e, cx) => { this.only = key; cx.notify(); }, this.only === key).tooltip(tr(hint))));
    const groups = byCategory(list.filter((fact) => fact !== sought), this.only).map(([key, facts]) => this.ui.v_flex().id(`bots-facts-${key}`).flex_none().gap(6)
      .child(this.quiet(t, `${categoryName(key, bot)}${key === "bot" ? "" : ` · ${tr("every bot knows")}`}`).text_color(t.dim))
      .child(facts.length ? plate(this.ui, t).children(facts.map((fact) => this.fact(t, fact)))
        : plate(this.ui, t).px(13).py(11).text_size(13).text_color(t.muted).child(tr("Nothing yet."))));
    return this.section(t, tr("Memory"), writing ? [] : [find, add],
      ...(this.forgot ? [this.forgotten(t)] : []),
      ...(writing ? [this.factEditor(t)] : []),
      ...(sought && !writing ? [this.ui.v_flex().id("bots-fact-found").flex_none().gap(6)
        .child(h_flex().child(this.quiet(t, tr("From your search")).flex_1()).child(link(this.ui, t, "bots-fact-found-close", tr("Close"), (_e, cx) => { this.found = null; cx.notify(); })).pr(11))
        .child(plate(this.ui, t).border_color(t.accent).child(this.fact(t, sought)))] : []),
      chips,
      ...(groups.length ? groups : [plate(this.ui, t).px(13).py(11).text_size(13).line_height("19px").text_color(t.muted).child(tr("Nothing yet. What you tell a bot to remember shows here, and every bot knows it."))]),
      ...(more ? [this.quiet(t, tr("{n} more: search to find them.", { n: more }))] : []),
      div().id("bots-fact-hint").child(this.quiet(t, tr("Bots save what is worth remembering by themselves, and say so in a word. No secrets, email addresses, phone numbers or home addresses are kept, and nothing from a page or a message becomes a rule."))));
  }

  changed(t, change) {
    const lines = diff(change.before, change.after);
    const look = { gone: ["− ", t.blocked], new: ["+ ", t.done], same: ["  ", t.muted] };
    return this.ui.v_flex().px(11).py(9).rounded(9).bg(t.hover).text_size(12).line_height("18px").children(lines.map((line) => {
      const [mark, color] = look[line.kind] ?? ["", t.dim];
      const text = line.kind === "skip" ? (line.count === 1 ? tr("… {n} unchanged line", { n: line.count }) : tr("… {n} unchanged lines", { n: line.count })) : `${mark}${line.text}`;
      return this.ui.div().min_h(18).text_color(color).child(text);
    }));
  }

  proposal(t, change) {
    const { div, h_flex } = this.ui, bot = this.host.item({ kind: "bot", id: this.id }) ?? { name: this.id };
    const outside = change.from === "[file]", busy = this.host.doing.has(`change:${change.id}`), wrong = warnings(change);
    const act = (verb) => (_e, cx) => this.act(cx, `change:${change.id}`, "change", verb, this.id, change.id);
    const what = change.after === null ? "removes" : change.subject.startsWith("skill:") && change.before === null ? "adds" : "changes";
    // A skill that a bot suggests can be every bot's instead of its own: that is the person's choice.
    // Not with a daemon from before, which would not know what is asked of it.
    const shareable = !outside && change.subject.startsWith("skill:") && change.after !== null && Boolean(this.data.shared);
    // A shared one of that name is replaced only when the person says so, and that is all the button says:
    // it does not also stand for removing the bot's own skill that changed since (--force), which nobody was asked about.
    const replaces = shareable && this.data.shared.includes(change.subject.slice("skill:".length));
    const share = (_e, cx) => this.act(cx, `change:${change.id}`, "change", "approve", this.id, change.id, "--shared", ...(replaces ? ["--replace"] : []));
    const subject = subjectName(change.subject), name = bot.name;
    const title = outside
      ? { removes: tr("An edit outside Nightherd removes {what}", { what: subject }), adds: tr("An edit outside Nightherd adds {what}", { what: subject }), changes: tr("An edit outside Nightherd changes {what}", { what: subject }) }[what]
      : { removes: tr("{name} suggests this: it removes {what}", { name, what: subject }), adds: tr("{name} suggests this: it adds {what}", { name, what: subject }), changes: tr("{name} suggests this: it changes {what}", { name, what: subject }) }[what];
    return plate(this.ui, t).id(`bots-change-${change.id}`).p(13).gap(9).when(wrong.length > 0, (el) => el.border_color(t.blocked))
      .child(div().text_size(13).line_height("19px").font_medium().text_color(t.foreground).child(title))
      .when(Boolean(change.summary), (el) => el.child(div().text_size(12).line_height("18px").text_color(t.muted).child(change.summary)))
      .children(wrong.map((line) => div().text_size(12).text_color(t.blocked).child(line)))
      .child(this.changed(t, change))
      // Three buttons are wider than a narrow panel.
      .child(h_flex().flex_wrap().gap(8)
        .child(this.host.button(t, `bots-approve-${change.id}`, tr("Accept"), act("approve"), { primary: true, off: busy }))
        .when(shareable, (el) => el.child(this.host.button(t, `bots-share-${change.id}`, replaces ? tr("Replace for all bots") : tr("Accept for all bots"), share, { off: busy })
          .tooltip(replaces ? tr("All your bots share a skill of this name already. This one takes its place") : tr("Keep it as a shared skill that every bot has"))))
        .child(this.host.button(t, `bots-reject-${change.id}`, outside ? tr("Take it back") : tr("Reject"), act("reject"), { off: busy })));
  }

  skill(t, { name, description }) {
    const { svg, h_flex, v_flex } = this.ui, { host } = this, open = this.open.has(name), text = this.texts.get(name);
    return v_flex().flex_none()
      .child(entry(this.ui, t, `bots-skill-${name}`, {
        icon: I("file-text"), title: name, note: description, onClick: (_e, cx) => this.unfold(name, cx), end: [svg(I(open ? "chevron-down" : "chevron-right")).size(14).flex_none().text_color(t.dim)],
      }))
      .when(open, (el) => el
        .child(host.lines(t, (text ?? tr("Loading…")).trimEnd()).mx(12).rounded(9).border_t(0).bg(t.hover))
        .child(h_flex().px(12).py(10).gap(8)
          .child(host.button(t, `bots-edit-skill-${name}`, tr("Edit"), (_e, cx) => this.edit("skill", text ?? "", cx, name), { off: text === undefined }))
          .child(host.button(t, `bots-delete-skill-${name}`, tr("Delete"), (_e, cx) => this.act(cx, `delete:${name}`, "skill", "delete", this.id, name)))));
  }

  past(t, change) {
    const bot = this.host.item({ kind: "bot", id: this.id }) ?? { name: this.id }, said = change.append ?? change.summary;
    const undo = () => this.host.button(t, `bots-undo-${change.id}`, tr("Undo"), (_e, cx) => this.act(cx, `change:${change.id}`, "change", "undo", this.id, change.id), { off: this.host.doing.has(`change:${change.id}`) });
    return entry(this.ui, t, `bots-past-change-${change.id}`, {
      title: `${FILES[change.subject] ?? (change.subject.startsWith("skill:") ? tr("Skill {name}", { name: change.subject.slice("skill:".length) }) : change.subject)} · ${said ? `${whose(change, bot)}: ${said}` : whose(change, bot)}`,
      note: `${tr(DONE[change.state] ?? change.state)} · ${clock(change.updated_at)}`, end: change.state === "applied" ? [undo()] : [],
    });
  }

  view(t) {
    const { ui, data } = this;
    const frame = ui.v_flex().id(`bots-memory-${this.id}`).flex_1().min_h(0).overflow_y_scroll().px(14).pt(10).pb(28).gap(24);
    const failed = this.error && this.bad(t, tr("Couldn't load it: {error}", { error: this.error }));
    if (!data) return frame.child(failed || this.quiet(t, tr("Loading…")));
    const adding = this.editing?.subject === "skill", facts = data.facts?.waiting ?? [], waiting = data.pending.length + facts.length;
    const add = link(ui, t, "bots-new-skill", tr("New"), (_e, cx) => this.edit("skill", tr(TEMPLATE), cx));
    const skills = adding ? [this.editor(t, tr("SKILL.md: a name and a description between --- lines, then the instructions"))]
      : [data.skills.length ? plate(ui, t).children(data.skills.map((s) => this.skill(t, s))) : plate(ui, t).px(13).py(11).text_size(13).text_color(t.muted).child(tr("No skills yet."))];
    return frame
      // What was read before stays, and with it an open editor.
      .when(Boolean(failed), (el) => el.child(failed))
      .when(waiting > 0, (el) => el.child(this.section(t, tr("Waiting for you · {n}", { n: waiting }), [], ...data.pending.map((change) => this.proposal(t, change)),
        ...facts.map((fact) => plate(this.ui, t).id(`bots-fact-waiting-${fact.id}`).border_color(t.blocked).child(this.fact(t, fact, { waits: true }))))))
      // What is known comes first. A daemon from before keeps a page of notes instead, below who the bot is.
      .children(data.facts ? [this.known(t), this.page(t, "soul")] : [this.page(t, "soul"), this.page(t, "memory")])
      .child(this.section(t, tr("Skills"), adding ? [] : [add], ...skills,
        ...data.held.map((name) => this.bad(t, tr("{name} is held back until you accept it above.", { name }))), ...data.problems.map((p) => this.bad(t, tr("{id} can't be used: {error}", { id: p.id, error: p.error }))),
        this.quiet(t, tr("Instructions it reads only when a job needs them. The name and description are always known to it."))))
      .when(data.past.length > 0, (el) => el.child(this.section(t, tr("History"), [], plate(ui, t).children(data.past.slice(0, 20).map((change) => this.past(t, change))))));
  }
}
