// What a bot can read when a job needs it: its own skills, and the packs that
// come with the app, which the person switches on. `host` is the Bots view,
// `ui` is what gpui gives.

import { card, colorOf, edge, entry, label, lit, plate, toggle } from "./look.js";
import { tr } from "./i18n.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;

/** What a skill says, without the lines that name it: its head, and a title at its start. */
export const told = (text) => text.replace(/^\uFEFF?---\r?\n[\s\S]*?\r?\n---[ \t]*(?:\r?\n|$)/, "").trim().replace(/^#[ \t][^\n]*(?:\n\s*|$)/, "");

/** The name being typed after a slash that begins a message, also when it is still empty; else null. */
export const naming = (text, cursor) => text.slice(0, cursor).match(/^\s*\/([\w-]*)$/)?.[1] ?? null;

/** The text with a skill at its start, in place of the one there or of what was typed of it, up to `end`. */
export const beginWith = (text, name, end = text.match(/^\s*\/[\w-]+(?=\s|$)/)?.[0].length ?? 0) => `/${name} ${text.slice(end).trimStart()}`;

/** The skills whose names fit what is typed: those that begin like it first, those that others lead to last. */
export function offers(skills, typed) {
  const query = typed.toLowerCase(), rank = ({ name, quiet }) => (name.toLowerCase().startsWith(query) ? 0 : 1) + (quiet ? 2 : 0);
  return skills.filter((one) => (query ? one.name.toLowerCase().includes(query) : !one.quiet)).sort((a, b) => rank(a) - rank(b));
}

/** All that a message to a bot can begin with: its own skills, the shared ones, those of the apps it has, then those of its packs. */
export async function repertoire(host, bot) {
  const { skills = [], shared = [], plugin = [], packs = [] } = await host.botd(["skill", "list", bot]);
  return [...skills, ...shared, ...plugin, ...packs.flatMap(({ id, skills }) => skills.map((one) => ({ ...one, quiet: isQuiet(host.library.find((pack) => pack.id === id), one.name) })))];
}

/** Whether a skill of a pack is one that its other skills lead to, and that nobody needs to look for. */
const isQuiet = (pack, name) => Boolean(pack?.quiet) && name.startsWith(pack.quiet);

const MOST = 6;

/** What is typed of a skill's name in a message to this bot, and the skills that fit it; null where none is being named. */
function named(host, bot) {
  const typed = bot ? naming(host.composer.value(), host.composer.selected_range().start) : null;
  return typed === null || !host.skills?.all ? null : { typed, all: offers(host.skills.all, typed) };
}

/** The skill that Enter takes instead of sending: the first one offered, unless a whole name is there already. */
export function chosen(host, bot) {
  const { typed, all = [] } = named(host, bot) ?? {};
  return all.some((one) => one.name === typed) ? null : all[0]?.name ?? null;
}

/** Puts a skill in place of what is typed of its name. */
export const insert = (host, name, cx) => host.write(beginWith(host.composer.value(), name, host.composer.selected_range().start), cx, name.length + 2);

/** What a message to a bot can begin with, over the place where it is written; nothing without a slash there. */
export function slash(host, ui, t, bot) {
  const { typed, all } = named(host, bot) ?? {};
  if (!all || (typed && !all.length)) return [];
  const { div, h_flex, v_flex, svg } = ui, enter = chosen(host, bot);
  const row = (id, onClick) => h_flex().id(id).flex_none().h(34).px(11).gap(10).items_center().rounded(15).cursor_pointer().role("list_box_option").hover((s) => s.bg(lit(t))).on_click(onClick);
  const quiet = (text) => div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(text);
  return [v_flex().id("bots-slash").flex_none().w_full().p(5).rounded(20).bg(card(t)).border_1().border_color(edge(t)).shadow_md().role("list_box")
    .children(all.slice(0, MOST).map(({ name, description }) => row(`bots-slash-${name}`, (_e, cx) => insert(host, name, cx)).when(name === enter, (el) => el.bg(lit(t)))
      .child(div().flex_none().text_size(13).text_color(t.foreground).child(`/${name}`)).child(quiet(description))
      .when(name === enter, (el) => el.child(div().flex_none().text_size(11).text_color(t.dim).child("Enter")))))
    .child(row("bots-slash-library", (_e, cx) => host.see(bot.id, "library", cx)).child(svg(I("layers")).size(14).flex_none().text_color(t.muted))
      .child(quiet(all.length > MOST ? tr("{n} more: type on, or look in the library", { n: all.length - MOST }) : all.length ? tr("Its library") : tr("It has no skills yet. Look at those that come with the app"))))];
}

export class LibraryPage {
  constructor(host, ui, bot) {
    this.host = host;
    this.ui = ui;
    this.id = bot;
    this.own = null; // { skills, held, problems, shared, shared_problems, plugin, plugin_problems }; `shared` is null from a daemon that has no shared skills
    this.sure = null; // the shared skill that one more press removes
    this.error = null;
    this.asked = 0;
    this.open = new Set(); // unfolded packs, what is folded in them, and skills
    this.texts = new Map(); // of the unfolded skills
  }

  bot() { return this.host.bots.find((one) => one.id === this.id) ?? null; }

  async load() {
    const asked = ++this.asked;
    try {
      const { skills = [], held = [], problems = [], shared = null, shared_problems = [], plugin = [], plugin_problems = [] } = await this.host.botd(["skill", "list", this.id]);
      if (asked === this.asked) Object.assign(this, { own: { skills, held, problems, shared, shared_problems, plugin, plugin_problems }, error: null });
    } catch (e) {
      if (asked === this.asked) this.error = e.message;
    }
  }

  /** Switches a pack on or off, and leaves the others as they are, also one that only a newer app knows. */
  choose(id, cx) {
    const { host } = this, now = this.bot()?.packs ?? [], next = now.includes(id) ? now.filter((one) => one !== id) : [...now, id];
    host.act(cx, `packs:${this.id}`, async () => {
      await host.botd(["bot", "update", this.id, `--packs=${next.join(",")}`]);
      await host.overview();
    });
  }

  /** Does something with a skill that only the person does, and reads the lists again, also when it did not work. */
  change(cx, name, ...args) {
    const { host } = this;
    this.sure = null;
    host.act(cx, name, async () => {
      try { await host.botd(args); } finally { await this.load(); }
      await host.overview();
    });
  }

  /** `args` reads the skill's text, once it is unfolded. */
  unfold(key, cx, args) {
    this.sure = null;
    if (this.open.delete(key)) return cx.notify();
    this.open.add(key);
    cx.notify();
    if (!args) return;
    cx.spawn(async (cx) => {
      const shown = await this.host.botd(args).catch((e) => ({ text: tr("Couldn't read it: {error}", { error: e.message }) }));
      this.texts.set(key, told(shown.text));
      cx.notify();
    });
  }

  // Drawing

  section(t, title, ...children) { return this.ui.v_flex().flex_none().gap(8).child(label(this.ui, t, title)).children(children); }

  quiet(t, text) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(t.muted).child(text); }

  bad(t, text) { return this.quiet(t, text).text_color(t.blocked); }

  arrow(t, open) { return this.ui.svg(I(open ? "chevron-down" : "chevron-right")).size(14).flex_none().text_color(t.dim); }

  /** A skill, and below it all it says. `buttons` are what can be done with it, `note` what else there is to know. */
  skill(t, where, { name, description }, args, buttons, note = "") {
    const { div, h_flex, v_flex, TextView } = this.ui, key = `${where}/${name}`, open = this.open.has(key), text = this.texts.get(key);
    return v_flex().flex_none()
      .child(entry(this.ui, t, `bots-library-${where}-${name}`, {
        icon: I("file-text"), title: name, note: open ? "" : description, onClick: (_e, cx) => this.unfold(key, cx, args),
        end: [...(note ? [this.host.badge(t, note)] : []), this.arrow(t, open)],
      }))
      // As far to the right as its name is.
      .when(open, (el) => el.child(v_flex().mt(-10).pl(38).pr(14).pb(14).gap(10)
        .child(div().text_size(12).line_height("18px").text_color(t.muted).child(description))
        .when(buttons.length > 0, (inner) => inner.child(h_flex().flex_wrap().gap(8).children(buttons)))
        .child(text === undefined ? div().text_size(12).text_color(t.dim).child(tr("Loading…")) : div().min_w(0).text_size(13).line_height("20px").text_color(t.foreground)
          .child(TextView.markdown(`bots-library-text-${where}-${name}`, text || tr("It says nothing.")).raw_html(false).selectable(true)))));
  }

  use(t, name) {
    return this.host.button(t, `bots-library-use-${name}`, tr("Use"), (_e, cx) => this.host.begin(this.id, name, cx), { primary: true }).tooltip(tr("Begin a message with /{name}", { name }));
  }

  /** What a pack says of itself, its switch, and its skills once somebody wants to see them. */
  pack(t, pack, own, apps = new Set()) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, bot = this.bot(), { id, title, about, by, license, source, start, cost } = pack;
    const on = Boolean(bot?.packs?.includes(id)), open = this.open.has(id), folded = `${id}/more`;
    const skills = [...pack.skills].sort((a, b) => Number(b.name === start?.skill) - Number(a.name === start?.skill));
    const shown = skills.filter((one) => !isQuiet(pack, one.name)), more = skills.filter((one) => isQuiet(pack, one.name));
    const row = (one) => this.skill(t, id, one, ["library", "show", id, one.name], on && !own.has(one.name) && !apps.has(one.name) ? [this.use(t, one.name)] : [], own.has(one.name) ? tr("its own or a shared one is used") : apps.has(one.name) ? tr("a connected app's is used") : "");
    const fold = (key, text) => h_flex().id(`bots-library-fold-${key}`).flex_none().h(40).px(12).gap(11).items_center().rounded(13).cursor_pointer().hover((s) => s.bg(t.hover)).on_click((_e, cx) => this.unfold(key, cx))
      .child(svg(I("layers")).size(15).flex_none().text_color(t.muted)).child(div().flex_1().min_w(0).truncate().text_size(13).text_color(t.foreground).child(text)).child(this.arrow(t, this.open.has(key)));
    const says = (text) => div().text_size(12).line_height("18px").text_color(t.muted).child(text);
    return plate(this.ui, t).id(`bots-library-pack-${id}`)
      .child(v_flex().px(14).pt(12).pb(9).gap(6)
        .child(h_flex().gap(10).items_center()
          .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(title))
          .child(toggle(this.ui, t, `bots-library-switch-${id}`, on, title, (_e, cx) => this.choose(id, cx), { color: colorOf(bot), off: !bot || host.doing.has(`packs:${this.id}`) })))
        .child(says(about))
        .when(Boolean(start), (el) => el.child(says(tr("For {when} it begins with {skill}. The others are yours to begin, or that one leads to them.", { when: start?.when, skill: start?.skill }))))
        .when(Boolean(cost), (el) => el.child(says(cost)))
        .child(h_flex().child(div().id(`bots-library-by-${id}`).min_w(0).text_size(11.5).text_color(t.dim).child(tr("By {by} · {license}", { by, license }))
          .when(Boolean(source), (el) => el.cursor_pointer().role("link").tooltip(source).hover((s) => s.text_color(t.foreground)).on_click((_e, cx) => cx.open_url(source))))))
      .child(fold(id, skills.length === 1 ? tr("{n} skill", { n: skills.length }) : tr("{n} skills", { n: skills.length })))
      .when(open, (el) => el.children(shown.map(row))
        .when(more.length > 0, (inner) => inner.child(fold(folded, tr("{n} more that these lead to", { n: more.length }))).children(this.open.has(folded) ? more.map(row) : [])));
  }

  view(t) {
    const { v_flex } = this.ui, { host, own } = this, packs = host.library;
    const shared = own?.shared ?? [], unusable = own?.shared_problems ?? [], sharing = Boolean(own?.shared);
    const taken = new Set([...shared.map((one) => one.name), ...unusable.map((one) => one.id)]);
    // What a connected app brings that is turned on for this bot: after its own and the shared ones.
    const brought = own?.plugin ?? [], unread = own?.plugin_problems ?? [];
    // What comes before a pack's skill of the same name: its own, then a shared one, then an app's.
    const names = new Set([...(own?.skills ?? []).map((one) => one.name), ...(own?.held ?? []), ...(own?.problems ?? []).map((one) => one.id), ...shared.map((one) => one.name), ...unusable.map((one) => one.id)]);
    const apps = new Set(brought.map((one) => one.name));
    const edit = (name) => host.button(t, `bots-library-edit-${name}`, tr("Edit"), (_e, cx) => host.see(this.id, "memory", cx)).tooltip(tr("Its skills are written beside its memory"));
    // One of the bot's own becomes every bot's, unless there is a shared one of that name already.
    const share = (name) => host.button(t, `bots-library-share-${name}`, tr("Share with all bots"), (_e, cx) => this.change(cx, `share:${name}`, "skill", "share", this.id, name), { off: host.doing.has(`share:${name}`) })
      .tooltip(tr("Make it a shared skill that every bot has, in place of its own"));
    // A shared one is gone for every bot, and nothing brings it back: so it takes a second press.
    const remove = (name) => this.sure === name
      ? host.button(t, `bots-library-remove-${name}`, tr("Remove for all bots"), (_e, cx) => this.change(cx, `unshare:${name}`, "skill", "shared", "delete", name), { off: host.doing.has(`unshare:${name}`) }).tooltip(tr("This cannot be undone"))
      : host.button(t, `bots-library-remove-${name}`, tr("Remove"), (_e, cx) => { this.sure = name; cx.notify(); });
    const mine = !own ? (this.error ? [] : [this.quiet(t, tr("Loading…"))])
      : [plate(this.ui, t).when(!own.skills.length, (el) => el.px(13).py(11).text_size(13).line_height("20px").text_color(t.muted).child(tr("None yet. Ask it to save what went well as a skill: it writes down how, and you decide whether it keeps that.")))
        .children(own.skills.map((one) => this.skill(t, "own", one, ["skill", "show", this.id, one.name], [this.use(t, one.name), edit(one.name), ...(sharing && !taken.has(one.name) ? [share(one.name)] : [])])))];
    return v_flex().id(`bots-library-${this.id}`).flex_1().min_h(0).overflow_y_scroll().px(14).pt(10).pb(28).gap(24)
      .when(Boolean(this.error), (el) => el.child(this.bad(t, tr("Couldn't load its own: {error}", { error: this.error }))))
      .child(this.section(t, tr("Its own skills"), ...mine,
        ...(own?.held ?? []).map((name) => this.bad(t, tr("{name} is held back until you accept it under Memory.", { name }))),
        ...(own?.problems ?? []).map((one) => this.bad(t, tr("{id} can't be used: {error}", { id: one.id, error: one.error }))),
        this.quiet(t, tr("What it reads when a job needs it. It chooses by itself, or you begin a message with / and a name."))))
      // A daemon from before has no shared skills, and says nothing of them.
      .when(sharing || unusable.length > 0, (el) => el.child(this.section(t, tr("Shared with all your bots"),
        ...(shared.length ? [plate(this.ui, t).children(shared.map((one) => this.skill(t, "shared", one, ["skill", "shared", "show", one.name], [this.use(t, one.name), remove(one.name)])))]
          : unusable.length ? [] : [plate(this.ui, t).px(13).py(11).text_size(13).line_height("20px").text_color(t.muted).child(tr("None yet. When a bot suggests a skill, accept it for all bots under Memory, or share one of its own from the list above."))]),
        ...unusable.map((one) => this.bad(t, tr("{id} can't be used: {error}", { id: one.id, error: one.error }))),
        this.quiet(t, tr("Yours, for every bot. A bot's own skill of the same name comes first; these come before the app's.")))))
      .when(brought.length > 0 || unread.length > 0, (el) => el.child(this.section(t, tr("From its connected apps"),
        ...(brought.length ? [plate(this.ui, t).children(brought.map((one) => this.skill(t, `plugin-${one.plugin}`, one, ["skill", "show", this.id, one.name], [this.use(t, one.name)])))] : []),
        ...unread.map((one) => this.bad(t, tr("{id} can't be used: {error}", { id: one.id, error: one.error }))),
        this.quiet(t, tr("What an app brings that is turned on for this bot under Connectors. Its own and the shared ones come first; these come before the app's packs.")))))
      .when(packs.length > 0, (el) => el.child(this.section(t, tr("From the app"), ...packs.map((pack) => this.pack(t, pack, names, apps)))));
  }
}
