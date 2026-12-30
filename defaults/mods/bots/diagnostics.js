// How the whole of it is doing, and what it used: the language of the pages,
// what `nightherd-botd doctor` found with what to do about each finding, the
// counts of `nightherd-botd metrics` for the last week, and the button that
// has the daemon compact its logs and remove files of chats that nothing
// names any more. Nothing here leaves the computer: the counts are read from
// the bots' own logs. `host` is the Bots view, `ui` is what gpui gives.
//
// The daemon writes its findings in English; the names of the checks and all
// that this page says itself follow the language.

import { sized } from "./composer.js";
import { LANGUAGES, getLocale, getPreference, setLocale, tr } from "./i18n.js";
import { WIDE, card, edge, label, lit, plate } from "./look.js";

/** So many days the counts go back. */
export const DAYS = 7;
/** The checks of `doctor` by id, as the page names them. One it does not know keeps the daemon's name. */
export const CHECKS = {
  daemon: "Daemon", home: "Home and permissions", core: "herdr-core", harnesses: "Programs for bots", browser: "Browser", vault: "Vault", storage: "Storage",
  background: "Autostart and keep-awake", remote: "Remote gateway", links: "Channels and connectors", bots: "Bots",
};
const STATUS = { ok: "OK", warn: "Warn", fail: "Fail" };

/** The word on a check's pill and the color it has. */
export function statusOf(t, status) {
  return { word: tr(STATUS[status] ?? STATUS.warn), color: status === "ok" ? t.done ?? t.accent : status === "fail" ? t.blocked : t.ansi3 ?? t.working ?? t.muted };
}

/** What a report says in a line: how many checks are fine, and how many are not. */
export function verdict(report) {
  const checks = report?.checks ?? [], count = (status) => checks.filter((one) => one.status === status).length;
  const [warn, fail] = [count("warn"), count("fail")];
  if (!checks.length) return "";
  if (!warn && !fail) return tr("All {n} checks passed", { n: checks.length });
  return [fail ? (fail === 1 ? tr("1 failed") : tr("{n} failed", { n: fail })) : "", warn ? (warn === 1 ? tr("1 warning") : tr("{n} warnings", { n: warn })) : "", tr("{n} OK", { n: count("ok") })].filter(Boolean).join(" · ");
}

const n = (value) => Number(value ?? 0).toLocaleString("en-US");
const bytes = (value) => sized(Number(value ?? 0)) || "0 B";

/** The week in numbers: each `{ key, title, value, note }`, the note with what the number is made of. */
export function tiles(summary) {
  const all = summary?.totals ?? {}, asked = all.approvals ?? {}, drafts = all.drafts ?? {};
  return [
    { key: "turns", title: tr("Turns"), value: n(all.turns), note: tr("{sent} messages in, {replied} answers", { sent: n(all.messages_sent), replied: n(all.messages_replied) }) },
    { key: "tools", title: tr("Tool calls"), value: n(all.tool_calls), note: tr("{n} subagent runs", { n: n(all.subagent_runs) }) },
    { key: "approvals", title: tr("Approvals"), value: n(asked.asked), note: tr("{approved} approved, {denied} denied, {timed} timed out", { approved: n(asked.approved), denied: n(asked.denied), timed: n(asked.timed_out) }) },
    { key: "drafts", title: tr("Drafts"), value: n(Number(drafts.sent ?? 0) + Number(drafts.discarded ?? 0)), note: tr("{sent} sent, {discarded} discarded, {pending} waiting", { sent: n(drafts.sent), discarded: n(drafts.discarded), pending: n(drafts.pending) }) },
    { key: "routines", title: tr("Routine runs"), value: n(all.routine_runs), note: Number(all.routine_failures ?? 0) ? tr("{n} failed", { n: n(all.routine_failures) }) : tr("none failed") },
    { key: "browser", title: tr("Browser visits"), value: n(all.browser_visits), note: tr("{shots} screenshots, {handovers} handovers", { shots: n(all.browser_screenshots), handovers: n(all.browser_handovers) }) },
  ];
}

/** What is on disk: each `{ key, title, value }`. */
export function disk(summary) {
  const all = summary?.totals ?? {};
  return [{ key: "logs", title: tr("Logs"), value: bytes(all.log_bytes) }, { key: "blobs", title: tr("Attachments"), value: bytes(all.blob_bytes) }, { key: "profiles", title: tr("Browser profiles"), value: bytes(all.browser_bytes) }];
}

/** What compacting did, in sentences. */
export function reclaimed(result) {
  const logs = result?.logs?.length ?? 0, files = Number(result?.reclaimed_files ?? 0), waiting = Number(result?.blobs?.waiting ?? 0);
  const lines = [tr("Reclaimed {size}: {logs} logs compacted, {files} attachments removed.", { size: bytes(result?.reclaimed_bytes), logs: n(logs), files: n(files) })];
  if (!logs && !files) lines[0] = tr("Nothing to clean up: the logs are short and every attachment is in use.");
  if (waiting) lines.push(tr("{n} unused attachments are too new to remove yet.", { n: n(waiting) }));
  return lines;
}

export class DiagnosticsPage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.report = null; // what doctor found: { status, checked_at, version, home, checks }
    this.summary = null; // what metrics counted: { days, since, until, bots, totals }
    this.cleaned = null; // what the last compacting did
    this.errors = {}; // by part: why it could not be read
    this.busy = new Set();
  }

  async ask(key, args, keep, timeout = 60000) {
    this.busy.add(key);
    try {
      keep(await this.host.botd(args, { timeout }));
      delete this.errors[key];
    } catch (e) {
      this.errors[key] = e.code === "missing" ? "" : e.message;
    }
    this.busy.delete(key);
  }

  examine() { return this.ask("doctor", ["doctor"], (report) => { this.report = report; }); }
  count() { return this.ask("metrics", ["metrics", "--days", String(DAYS)], (summary) => { this.summary = summary; }); }

  async load() { await Promise.all([this.examine(), this.count()]); }

  /** Does one thing while its button says so, then draws again. */
  run(cx, work) {
    cx.notify();
    cx.spawn(async (cx) => { await work(); cx.notify(); });
  }

  /** Compacts the logs and removes what no chat names, then counts again. */
  compact(cx) {
    if (this.busy.has("compact")) return;
    this.cleaned = null;
    this.busy.add("compact"); // at once: a second press must not start a second one
    this.run(cx, async () => {
      await this.ask("compact", ["compact"], (result) => { this.cleaned = result; }, 180000);
      await this.count();
    });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title, end)).children(children); }
  quiet(t, text, bad = false) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(bad ? t.blocked : t.muted).child(text); }

  pill(t, id, status) {
    const { word, color } = statusOf(t, status);
    return this.ui.h_flex().id(id).flex_none().h(20).min_w(44).px(8).gap(5).items_center().justify_center().rounded(10).bg(lit(t)).text_size(11).font_medium().text_color(color)
      .child(this.ui.div().flex_none().size(6).rounded(3).bg(color)).child(word);
  }

  /** The language of the pages: the system's, or one of the two. */
  language(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, chosen = getPreference();
    const name = { auto: tr("System (auto)"), ko: "한국어", en: "English" };
    const now = getLocale() === "ko" ? "한국어" : "English";
    return plate(this.ui, t).id("bots-language").child(h_flex().px(14).py(11).gap(12).items_center()
      .child(v_flex().flex_1().min_w(0).gap(1)
        .child(div().text_size(13).text_color(t.foreground).child(tr("Show Nightherd in")))
        .child(div().text_size(12).line_height("17px").text_color(t.muted).child(chosen === "auto" ? tr("Follows this computer's language: {language}", { language: now }) : tr("Hints inside open fields change the next time the window opens"))))
      .child(h_flex().flex_none().gap(5).children(LANGUAGES.map(({ id }) => host.chip(t, `bots-language-${id}`, name[id], (_e, cx) => { setLocale(id); cx.notify(); }, chosen === id)))));
  }

  check(t, one) {
    const { div, h_flex, v_flex } = this.ui;
    return h_flex().id(`bots-doctor-${one.id}`).flex_none().w_full().px(14).py(10).gap(12).items_start()
      .child(div().pt(1).child(this.pill(t, `bots-doctor-${one.id}-status`, one.status)))
      .child(v_flex().flex_1().min_w(0).gap(2)
        .child(h_flex().gap(8).items_baseline().flex_wrap()
          .child(div().flex_none().text_size(13).font_medium().text_color(t.foreground).child(CHECKS[one.id] ? tr(CHECKS[one.id]) : one.name ?? one.id))
          .child(div().min_w(0).text_size(12.5).line_height("18px").text_color(one.status === "fail" ? t.blocked : t.muted).child(one.summary ?? "")))
        // What stands behind the finding is only of interest where something is not fine.
        .when(Boolean(one.detail) && one.status !== "ok", (el) => el.children(String(one.detail).split("\n").map((text) => div().text_size(12).line_height("17px").text_color(t.dim).child(text))))
        .when(Boolean(one.fix) && one.status !== "ok", (el) => el.child(h_flex().id(`bots-doctor-${one.id}-fix`).mt(3).gap(6).items_start()
          .child(div().flex_none().text_size(12).line_height("18px").text_color(t.muted).child(tr("Fix:")))
          .child(div().min_w(0).px(6).rounded(6).bg(lit(t)).text_size(12).line_height("18px").text_color(t.foreground).child(one.fix)))));
  }

  doctor(t) {
    const { div } = this.ui, { host } = this, { report } = this, busy = this.busy.has("doctor"), error = this.errors.doctor;
    const again = host.button(t, "bots-doctor-run", busy ? tr("Checking…") : tr("Re-run checks"), (_e, cx) => this.run(cx, () => this.examine()), { off: busy });
    const said = report ? [div().id("bots-doctor-verdict").flex_none().text_size(12).text_color(report.status === "fail" ? t.blocked : t.muted).child(verdict(report))] : [];
    return this.section(t, tr("Health checks"), [...said, again],
      ...(error ? [this.quiet(t, tr("Couldn't run the checks: {error}", { error }), true)] : []),
      ...(report ? [plate(this.ui, t).id("bots-doctor").children(report.checks.map((one, i) => this.check(t, one).when(i > 0, (el) => el.border_t(1).border_color(edge(t)))))]
        : error === undefined ? [this.quiet(t, tr("Checking…"))] : error ? [] : [this.quiet(t, tr("nightherd-botd is not installed."))]));
  }

  tile(t, { key, title, value, note }) {
    const { div, v_flex } = this.ui;
    return v_flex().id(`bots-metrics-${key}`).flex_1().min_w(150).px(14).py(11).gap(1).rounded(13).bg(card(t)).border_1().border_color(edge(t))
      .child(div().text_size(12).text_color(t.muted).child(title))
      .child(div().text_size(20).font_semibold().text_color(t.foreground).child(value))
      .when(Boolean(note), (el) => el.child(div().text_size(11.5).line_height("16px").text_color(t.dim).child(note)));
  }

  /** One line for each bot that did something or keeps something. */
  table(t, bots) {
    const { div, h_flex } = this.ui, { host } = this;
    const cols = [[tr("Turns"), (one) => n(one.turns)], [tr("Tool calls"), (one) => n(one.tool_calls)], [tr("Routine runs"), (one) => n(one.routine_runs)], [tr("Browser visits"), (one) => n(one.browser_visits)], [tr("Logs"), (one) => bytes(one.log_bytes)], [tr("Browser profile"), (one) => bytes(one.profile_bytes)]];
    const cell = (text, color) => div().flex_none().w(92).truncate().text_right().text_size(12).text_color(color).child(text);
    const row = (id, first, rest, color) => h_flex().id(id).flex_none().w_full().min_h(34).px(14).gap(8).items_center().child(div().flex_1().min_w(80).truncate().text_size(12.5).text_color(color).child(first)).children(rest.map((text) => cell(text, color)));
    return plate(this.ui, t).id("bots-metrics-bots")
      .child(row("bots-metrics-head", tr("Bot"), cols.map(([title]) => title), t.muted))
      .children(bots.map((one) => row(`bots-metrics-bot-${one.bot}`, host.bots.find((bot) => bot.id === one.bot)?.name ?? one.bot, cols.map(([, value]) => value(one)), t.foreground).border_t(1).border_color(edge(t))));
  }

  metrics(t) {
    const { h_flex } = this.ui, { summary } = this, error = this.errors.metrics;
    const title = tr("Last {n} days", { n: summary?.days ?? DAYS });
    if (!summary) return this.section(t, title, [], error ? this.quiet(t, tr("Couldn't count: {error}", { error }), true) : error === undefined ? this.quiet(t, tr("Counting…")) : this.quiet(t, tr("nightherd-botd is not installed.")));
    return this.section(t, title, [this.ui.div().flex_none().text_size(12).text_color(t.dim).child(tr("Counted on this computer. Nothing is sent anywhere."))],
      h_flex().id("bots-metrics").w_full().flex_wrap().gap(8).children(tiles(summary).map((one) => this.tile(t, one))),
      ...(summary.bots?.length ? [this.table(t, summary.bots)] : [this.quiet(t, tr("No bot has done anything in this time."))]));
  }

  storage(t) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, busy = this.busy.has("compact"), error = this.errors.compact, { cleaned } = this;
    const sizes = this.summary ? h_flex().id("bots-storage-sizes").flex_1().min_w(0).flex_wrap().gap(18).children(disk(this.summary).map(({ key, title, value }) => v_flex().id(`bots-storage-${key}`).flex_none().gap(1)
      .child(div().text_size(12).text_color(t.muted).child(title)).child(div().text_size(14).font_medium().text_color(t.foreground).child(value)))) : div().flex_1();
    return this.section(t, tr("Storage"), [],
      plate(this.ui, t).id("bots-storage")
        .child(h_flex().px(14).py(12).gap(12).items_center().child(sizes)
          .child(host.button(t, "bots-compact", busy ? tr("Cleaning up…") : tr("Compact logs & clean attachments"), (_e, cx) => this.compact(cx), { off: busy })))
        .child(div().px(14).pb(12).text_size(12).line_height("17px").text_color(t.muted).child(tr("Long logs keep their recent entries, and files that no chat names any more are removed. The daemon also does this by itself from time to time.")))
        .when(Boolean(cleaned), (el) => el.child(v_flex().id("bots-compact-result").px(14).pb(12).gap(2).text_size(12.5).line_height("18px").text_color(t.foreground)
          .children(reclaimed(cleaned).map((text) => div().child(text)))
          .children((cleaned?.problems ?? []).map((text) => div().text_color(t.blocked).child(String(text))))))
        .when(Boolean(error), (el) => el.child(div().id("bots-compact-error").px(14).pb(12).text_size(12.5).text_color(t.blocked).child(tr("Couldn't clean up: {error}", { error })))));
  }

  view(t) {
    const { v_flex } = this.ui, { host } = this, strip = host.strip(t, "bots-diagnostics-trouble");
    const column = v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18).children(strip ? [strip] : []);
    const body = column.child(this.section(t, tr("Language"), [], this.language(t))).child(this.doctor(t)).child(this.metrics(t)).child(this.storage(t));
    return v_flex().id("bots-diagnostics").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).child(body);
  }
}
