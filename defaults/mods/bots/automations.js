// What all bots do by themselves, on one page: whether it goes on while nobody
// looks, what they suggest, each routine, and some to begin with. `host` is the
// Bots view, `ui` is what gpui gives.

import { WIDE, avatar, card, colorOf, entry, label, pill, plate, toggle, until } from "./look.js";
import { RoutinesPage, oneLine, outcome } from "./routines.js";
import { tIn, tr } from "./i18n.js";

/** Routines to begin with. Each says all it needs, and changes nothing by itself. */
export const TEMPLATES = [
  { icon: "file-text", name: "Morning summary", when: "weekdays 09:00", quiet: false, text: "Look at what changed since yesterday in the folder you work in: commits, branches and work that is not committed. Tell me in a few lines what matters today." },
  { icon: "git-compare", name: "A second look at my changes", when: "every 2h", quiet: true, text: "Look at the changes in the folder you work in that are not committed yet. Tell me about bugs and about what looks unintended, with file and line. Change nothing. If you found all of it before, say that there is nothing new." },
  { icon: "circle-check", name: "Do the tests pass?", when: "weekdays 18:00", quiet: true, text: "Run the tests of the project in the folder you work in. If one fails, find out why and tell me what it takes. Do not change files. If all pass, say that there is nothing new." },
  { icon: "terminal", name: "When an agent is done", when: "on done", quiet: true, text: "An agent in another terminal has just finished. Read the end of its screen, and tell me in two lines what it did and what is left for me." },
  { icon: "git-branch", name: "Branches to tidy up", when: "mon 10:00", quiet: true, text: "List the local branches of the repository you work in that are merged, or that nobody touched for a month. Say which I could delete and why. Delete none yourself." },
  { icon: "archive", name: "The week in short", when: "fri 17:00", quiet: false, text: "Tell me in a few lines what was finished this week in the folder you work in, what is still open, and what you would take up next." },
  // What comes from outside. It runs once the app it comes from is connected and turned on for the bot.
  { icon: "git-compare", name: "New pull requests", when: "on github.pr_opened repo=me/app", text: "A pull request was opened; what led to this run says which. Read what it changes, and tell me in a few lines what it does and what I should look at closely. Comment on nothing and change nothing yourself." },
  { icon: "file-text", name: "Mail that matters", when: "on mail.received from=@bank.com", text: "Mail has come; what led to this run says from whom and about what. Tell me in two lines what it wants from me and by when. Answer nothing and send nothing yourself." },
];
/** A template as the form takes it: its name and what it tells the bot in the language in use, and saved so. When it runs is the daemon's to read, and stays as it is. */
export const localized = (template) => (template ? { ...template, name: tr(template.name), text: tr(template.text) } : {});
/** Whether there is a routine of a template's name among `known`, in whichever language it was saved. */
export const added = (known, template) => known.has(template.name) || known.has(tIn("ko", template.name));
const AWAKE = { off: "Never", working: "While bots work", always: "Always" };
/** How the jobs that bots hand over run, unless a job says it: the name of each choice, and what it means. */
const SUBAGENTS = {
  auto: ["Automatic", "Without a terminal where that was tried for real, else in one"],
  adapter: ["Without a terminal", "Wherever its program can: it asks in the chat of its bot"],
  terminal: ["In a terminal", "In a terminal of its own, to watch and answer there"],
};
const I = (name) => `mods/workspace-chrome/${name}.svg`;

export class AutomationsPage extends RoutinesPage {
  constructor(host, ui) {
    super(host, ui, null);
    this.one = null; // the routine that is open, in place of all of them
  }

  async load() {
    const at = this.host.at();
    // Opened on one of them, or to make one.
    if (at.t !== this.came) {
      this.came = at.t;
      this.one = at.open ?? null;
      this.open = new Map(at.open ? [[at.open, null]] : []);
      if (at.make) {
        this.begin({ ...localized(TEMPLATES[at.template]), bot: at.make });
        await this.foresee();
        await this.sources();
      }
    }
    await super.load();
  }

  choose(id, cx) {
    this.one = id;
    this.sure = null;
    // The one that was being changed is left.
    if (this.form?.edit) this.form = null;
    this.open = new Map(id ? [[id, null]] : []);
    cx.notify();
    if (id) cx.spawn(async (cx) => { await super.load(); cx.notify(); });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title, end)).children(children); }

  /** Whether all of this goes on while nobody is at the machine. */
  background(t) {
    const { div, h_flex } = this.ui, { host } = this, { app, autostart, settings } = host, on = host.daemon.state === "online", along = app.shared("bots.autostart") !== false;
    const line = (key, title, note, end) => entry(this.ui, t, `bots-background-${key}`, { title, note, end: [end] });
    const tell = (args) => (_e, cx) => host.act(cx, "background", async () => { await host.botd(args, { timeout: 60000 }); await host.overview(); });
    const busy = host.doing.has("background"), starting = host.doing.has("daemon");
    return plate(this.ui, t).id("bots-background")
      .child(line("on", on ? tr("Bots work in the background") : tr("Bots are asleep"), on ? tr("Also when this window is closed") : tr("The daemon does not run, so nothing starts by itself"),
        on ? h_flex().flex_none().gap(7).items_center().child(host.dot(t, "done")).child(div().text_size(12).text_color(t.muted).child(tr("running")))
          : host.button(t, "bots-background-start", starting ? tr("Starting…") : tr("Start"), (_e, cx) => host.startDaemon(cx), { primary: true, off: starting })))
      .child(line("with", tr("Start with this window"), tr("Otherwise bots wait until you start them"), toggle(this.ui, t, "bots-background-along", along, tr("Start with this window"), () => app.setShared("bots.autostart", !along))))
      .when(Boolean(autostart?.supported), (el) => el.child(line("in", tr("Start when I log in"), tr("Bots come back by themselves after a restart of this computer"),
        toggle(this.ui, t, "bots-background-login", autostart.enabled, tr("Start when I log in"), tell(["autostart", autostart.enabled ? "off" : "on"]), { off: busy }))))
      .when(Boolean(settings?.keep_awake_supported), (el) => el.child(line("awake", tr("Keep this computer awake"), tr("Otherwise bots sleep with it, as they do when you close a laptop"),
        h_flex().flex_none().gap(5).children(Object.entries(AWAKE).map(([key, name]) => host.chip(t, `bots-background-awake-${key}`, tr(name), busy ? () => {} : tell(["settings", "set", "keep-awake", key]), settings.keep_awake === key))))))
      // A daemon from before does not say it.
      .when(Boolean(settings?.subagents), (el) => el.child(line("subagents", tr("Subagents run"), tr(SUBAGENTS[settings.subagents]?.[1] ?? ""),
        h_flex().flex_none().gap(5).children(Object.entries(SUBAGENTS).map(([key, [name]]) => host.chip(t, `bots-background-subagents-${key}`, tr(name), busy ? () => {} : tell(["settings", "set", "subagents", key]), settings.subagents === key))))));
  }

  /** The switch of one that can be on or off. One that is over has none: it says that it is. */
  flip(t, routine) {
    const { host } = this, { id, state, name } = routine, on = state !== "paused";
    if (state === "completed") return this.tag(t, tr("Over"), t.muted, `bots-routine-over-${id}`);
    return toggle(this.ui, t, `bots-routine-switch-${id}`, on, name, (_e, cx) => { cx.stop_propagation(); this.act(cx, `routine:${id}`, ["routine", on ? "pause" : "resume", id]); },
      { color: colorOf(this.bot(routine.bot)), off: host.doing.has(`routine:${id}`) });
  }

  /** One of all: whose it is, when it comes, and how it went last. */
  row(t, routine) {
    const { div } = this.ui, { host } = this, { id, last_run: last, state } = routine, bot = this.bot(routine.bot);
    const next = state === "paused" ? tr("off") : state === "completed" ? tr("over") : routine.next_at ? until(routine.next_at) : tr("waits for it"), failed = last?.state === "failed";
    // One that is over says so in place of its switch.
    const tags = this.tags(t, routine).slice(0, state === "completed" ? -1 : undefined);
    return entry(this.ui, t, `bots-card-${id}`, {
      mark: avatar(this.ui, t, bot, host.mood(bot.id), 28, card(t)), title: routine.name, note: `${bot.name} · ${routine.when} · ${next}`, onClick: (_e, cx) => this.choose(id, cx),
      end: [div().flex_none().max_w(300).truncate().text_size(12).text_color(failed ? t.blocked : t.muted).child([outcome(last), oneLine(last?.answer)].filter(Boolean).join(" · ")), ...tags, this.flip(t, routine)],
    });
  }

  detail(t, routine) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, bot = this.bot(routine.bot);
    const back = h_flex().child(pill(this.ui, t, "bots-routines-all", { icon: I("chevron-left"), label: tr("All automations"), onClick: (_e, cx) => this.choose(null, cx) }));
    // One that waits to be accepted is all there to read, and is not run or paused.
    if (routine.state === "proposed") return v_flex().flex_none().w_full().gap(12).child(back).child(this.proposal(t, routine));
    return v_flex().flex_none().w_full().gap(12)
      .child(back)
      .child(plate(this.ui, t).p(16).gap(12)
        .child(h_flex().gap(12).items_center().child(avatar(this.ui, t, bot, host.mood(bot.id), 36, card(t)))
          .child(v_flex().flex_1().min_w(0).gap(1).child(div().truncate().text_size(15).font_semibold().text_color(t.foreground).child(routine.name))
            .child(div().truncate().text_size(12).text_color(t.muted).child(`${bot.name} · ${routine.when}${routine.state === "paused" ? ` · ${tr("off")}` : routine.state === "completed" ? ` · ${tr("over")}` : routine.next_at ? ` · ${until(routine.next_at)}` : ""}`)))
          .child(this.flip(t, routine)))
        .children(this.inside(t, routine, this.open.get(routine.id))));
  }

  view(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this;
    const all = this.routines ?? [], proposed = all.filter((one) => one.state === "proposed"), own = all.filter((one) => one.state !== "proposed");
    const one = this.one && all.find((routine) => routine.id === this.one);
    const adding = Boolean(this.form) && !this.form.edit;
    const make = host.bots.length && !adding ? [host.button(t, "bots-routine-new", tr("New automation"), (_e, cx) => { this.begin({}, cx); cx.notify(); }, { primary: true })] : [];
    // Two beside each other.
    const half = (rest) => v_flex().flex_1().min_w(0).children(TEMPLATES.map((template, i) => [template, i]).filter(([, i]) => i % 2 === rest).map(([template, i]) => entry(this.ui, t, `bots-template-${i}`, {
      icon: I(template.icon), title: tr(template.name), note: template.when, onClick: (_e, cx) => { this.begin(localized(template), cx); cx.notify(); },
    })));
    const column = v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18), strip = host.strip(t, "bots-automations-trouble");
    const body = one ? column.child(this.detail(t, one)) : column.children(strip ? [strip] : [])
      .when(Boolean(this.error), (el) => el.child(div().px(11).text_size(12.5).text_color(t.blocked).child(tr("Couldn't load them: {error}", { error: this.error }))))
      .when(proposed.length > 0, (el) => el.child(this.section(t, tr("Your bots would like to"), [], ...proposed.map((routine) => this.proposal(t, routine)))))
      .child(this.section(t, tr("Automations"), make, ...(adding ? [this.formView(t)] : []),
        ...(!this.routines ? (this.error ? [] : [this.quiet(t, tr("Loading…"))]) : own.length ? [plate(this.ui, t).children(own.map((routine) => this.row(t, routine)))]
          : [this.quiet(t, host.bots.length ? tr("None yet. Begin with one of these, or write your own.") : tr("Make a bot first: it does the work."))])))
      .when(host.bots.length > 0 && !adding, (el) => el.child(this.section(t, tr("To begin with"), [], plate(this.ui, t).child(h_flex().items_start().child(half(0)).child(half(1))))))
      .when(!host.bots.length && host.daemon.state !== "loading", (el) => el.child(h_flex().px(11).child(host.button(t, "bots-routine-first", tr("New bot"), (_e, cx) => host.go({ kind: "page", id: "new-bot" }, cx), { primary: true }))))
      .child(this.section(t, tr("In the background"), [], this.background(t)));
    return v_flex().id("bots-automations").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).child(body);
  }
}
