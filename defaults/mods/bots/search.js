// One search over what is known and what was said: the facts of memory and
// the earlier conversations, the best match first. The sidebar's field leads
// here with what was typed there. A fact that is chosen opens in memory, and
// something said opens its chat at that message. At the end of the filters a
// small switch says whether search also goes by meaning, with a model on this
// machine, and turns that on or off: it stays in sight above any results. The
// card below says the same at length, with the models to choose from and what
// to install. `host` is the Bots view, `ui` is what gpui gives.

import { WIDE, avatar, card, dropdown, flip, label, lit, pill, plate, toggle } from "./look.js";
import { CATEGORIES, FROM_BEFORE, categoryName, factNote, placeOf } from "./memory.js";
import { oneLine } from "./routines.js";
import { tr } from "./i18n.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;
const DAY = 86400000;
/** How far back a search looks: what it is called, and how many days. */
export const SPANS = [["any", "Any time", 0], ["day", "Since yesterday", 1], ["week", "The last 7 days", 7], ["month", "The last 30 days", 30], ["year", "The last year", 365], ["between", "Between two days…", 0]];
const A_DAY = /^\d{4}-\d{2}-\d{2}$/;
/** What the status of the model is asked for again after. */
const STALE = 60000;

/** The day so many days before `now`, as the daemon's filters take it: in UTC. */
export const dayBefore = (days, now = Date.now()) => new Date(now - days * DAY).toISOString().slice(0, 10);

/** What a search is narrowed down by, as the command takes it. Days that are no days are left out. */
export function filterArgs({ scope = "all", bot = null, span = "any", since = "", until = "", literal = false } = {}, now = Date.now()) {
  const days = SPANS.find(([key]) => key === span)?.[2] ?? 0, from = span === "between" ? since.trim() : days ? dayBefore(days, now) : "", to = span === "between" ? until.trim() : "";
  return [
    ...(scope !== "all" ? ["--scope", scope] : []), ...(bot ? ["--bot", bot] : []),
    ...(A_DAY.test(from) ? ["--since", from] : []), ...(A_DAY.test(to) ? ["--until", to] : []), ...(literal ? ["--literal"] : []),
  ];
}

/** What a scope is called. */
export function scopeName(scope) {
  return { all: tr("Everything"), memory: tr("Memory"), chats: tr("Conversations") }[scope] ?? categoryName(scope);
}

/** Hands a query to the search page, from wherever it was typed, and shows that page. */
export function seek(host, query, cx) {
  host.app.setShared("bots.search", { query: String(query ?? "").trim(), t: Date.now() });
  host.go({ kind: "page", id: "search" }, cx);
}

/** The model that search by meaning runs on, in words. */
export function modelSaid(embedder) {
  if (embedder?.kind === "ollama") return tr("{model} in Ollama on this machine", { model: embedder.model });
  if (embedder?.kind === "command") return tr("your program {name}", { name: embedder.model ?? embedder.command?.[0] ?? "" }).trim();
  return "";
}

/** Whether search goes by meaning, in a line: `[text, bad]`. */
export function meaningSaid(status) {
  if (!status) return ["", false];
  const { on, ready, embedder, suggested, texts = 0, vectors = 0 } = status;
  if (!on) return [suggested ? tr("Off: search goes by words. {model} is here to turn it on with.", { model: suggested.model }) : tr("Off: search goes by words, which also finds Korean that is worded differently."), false];
  if (ready === false) return [status.problem ?? tr("On, but its model does not answer: search goes by words for now."), true];
  const made = texts > 0 && vectors < texts ? ` · ${tr("{vectors} of {texts} texts ready, the rest in the background", { vectors, texts })}` : "";
  return [`${tr("On")} · ${modelSaid(embedder)}${made}`, false];
}

/**
 * The same in a few words, for the switch among the filters: `[state, bad]`.
 * How far the vectors are is said while they are being made.
 */
export function meaningShort(status) {
  if (!status) return ["", false];
  const { on, ready, texts = 0, vectors = 0 } = status;
  if (!on) return [tr("off"), false];
  if (ready === false) return [tr("not ready"), true];
  return [texts > 0 && vectors < texts ? tr("on · {vectors} of {texts}", { vectors, texts }) : tr("on"), false];
}

/**
 * Whether search also goes by meaning, kept for the pages that show it: the search page and a bot's settings.
 * Null from a daemon that cannot say.
 */
export class Meaning {
  constructor(host) {
    this.host = host;
    this.status = null;
    this.old = false;
    this.at = 0;
    this.asked = 0;
  }

  async load(force = false) {
    if (this.old || (!force && Date.now() - this.at < STALE)) return;
    const mine = ++this.asked;
    this.at = Date.now();
    try {
      const status = await this.host.botd(["settings", "embedder"]);
      if (mine === this.asked) this.status = status;
    } catch (e) {
      if (FROM_BEFORE.includes(e.code)) this.old = true;
      if (mine === this.asked) this.status = null;
    }
  }

  /** Turns it on with a model that is here, or off. */
  set(cx, model) {
    const { host } = this, url = this.status?.ollama?.url;
    host.act(cx, "meaning", async () => {
      try {
        await host.botd(model ? ["settings", "set", "embedder", "ollama", model, ...(url ? [url] : [])] : ["settings", "set", "embedder", "none"]);
      } finally {
        await this.load(true);
      }
      await host.overview();
    });
  }

  again(cx) {
    this.host.act(cx, "meaning:look", () => this.load(true));
  }

  /**
   * The small switch for a row of filters: "By meaning" with its state, lit when it is on and in the color of
   * what is wrong when its model does not answer. A press turns it on with the model that is here, or off; with
   * nothing to turn it on with it says so, and the card says what to install.
   */
  chip(ui, t, where) {
    const { div } = ui, { host, status } = this;
    if (!status) return null;
    const { on, suggested } = status, busy = host.doing.has("meaning"), can = on || Boolean(suggested);
    const [state, bad] = meaningShort(status), [said] = meaningSaid(status), id = `bots-meaning-${where}-chip`;
    const tip = can ? tr("Search by meaning. {said}", { said }) : tr("Search by meaning is off, and no model for it was found on this machine: see \"{label}\" below.", { label: tr("How it searches") });
    const press = (_e, cx) => {
      if (busy) return;
      if (can) return this.set(cx, on ? null : suggested.model);
      host.notice = { text: status.needs ?? tr("No model for search by meaning was found on this machine."), bad: false };
      cx.notify();
    };
    const dot = div().size(7).flex_none().rounded(4).bg(bad ? t.blocked : on ? t.accent : t.dim);
    return pill(ui, t, id, { mark: dot, label: tr("By meaning: {state}", { state: busy ? "…" : state }), tip, on: Boolean(on), onClick: press });
  }

  /**
   * The card: whether it is on, the switch, the models that are here to choose from, and what to install when there is none.
   * `where` tells the ids of two cards in one window apart.
   */
  view(ui, t, where) {
    const { div, h_flex, v_flex, svg } = ui, { host, status } = this;
    if (!status) return null;
    const { on, suggested, needs, get, ollama = {} } = status, busy = host.doing.has("meaning"), looking = host.doing.has("meaning:look");
    const [text, bad] = meaningSaid(status), id = `bots-meaning-${where}`;
    const can = on || Boolean(suggested), now = status.embedder?.kind === "ollama" ? status.embedder.model : null;
    const flipIt = (_e, cx) => this.set(cx, on ? null : suggested.model);
    // The models for many languages that are here, where there is one to choose.
    const here = ollama.multilingual ?? [], models = here.length > 1 || (now && here.length === 1 && here[0] !== now) ? here : [];
    const copy = (_e, cx) => { cx.write_to_clipboard(get); host.notice = { text: tr("Copied: {what}", { what: get }), bad: false }; cx.notify(); };
    return plate(ui, t).id(id)
      .child(h_flex().flex_none().min_h(48).px(12).py(8).gap(11).items_center()
        .child(svg(I("search")).size(15).flex_none().text_color(t.muted))
        .child(v_flex().flex_1().min_w(0).gap(1)
          .child(div().text_size(13).text_color(t.foreground).child(tr("Search by meaning")))
          .child(div().id(`${id}-state`).text_size(12).line_height("17px").text_color(bad ? t.blocked : t.muted).child(text)))
        .child(toggle(ui, t, `${id}-switch`, Boolean(on), tr("Search by meaning"), flipIt, { off: busy || !can })))
      .when(models.length > 0, (el) => el.child(h_flex().flex_none().flex_wrap().px(12).pb(10).gap(6).items_center()
        .child(div().text_size(12).text_color(t.dim).child(tr("Model")))
        .children(models.map((model) => host.chip(t, `${id}-model-${model}`, model, (_e, cx) => { if (!busy && model !== now) this.set(cx, model); }, model === now)))))
      .when(!on && Boolean(needs), (el) => el.child(v_flex().id(`${id}-needs`).flex_none().px(12).pb(11).gap(8)
        .child(div().text_size(12).line_height("18px").text_color(t.muted).child(needs))
        .child(h_flex().flex_wrap().gap(6)
          .child(host.button(t, `${id}-copy`, tr("Copy \"{what}\"", { what: get }), copy))
          .child(host.button(t, `${id}-again`, looking ? tr("Looking…") : tr("Look again"), (_e, cx) => this.again(cx), { off: looking })))))
      .when(!needs || on, (el) => el.child(div().flex_none().px(12).pb(10).text_size(12).line_height("17px").text_color(t.dim)
        .child(tr("A model for many languages on this machine finds what is worded differently. Nothing of your chats leaves this machine for it."))));
  }
}

export class SearchPage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.query = ui.InputState.new({ placeholder: tr("Search memory and earlier conversations") });
    this.query.on("change", (_e, cx) => cx.notify());
    this.query.on("submit", (_e, cx) => this.run(cx));
    this.since = ui.InputState.new({ placeholder: "2026-12-01" });
    this.until = ui.InputState.new({ placeholder: "2026-12-31" });
    for (const input of [this.since, this.until]) {
      input.on("change", (_e, cx) => cx.notify());
      input.on("submit", (_e, cx) => this.run(cx));
    }
    this.filters = { scope: "all", bot: null, span: "any", literal: false };
    this.found = null; // { query, results, more, semantic }
    this.error = null;
    this.old = false; // the daemon knows no search
    this.asked = 0;
    this.taken = 0; // when the query was typed that was taken from the sidebar
    this.meaning = new Meaning(host);
  }

  focus() { this.query.focus(); }

  /** What the sidebar handed over, once; and whether search goes by meaning. */
  async load() {
    const handed = this.host.app.shared("bots.search");
    if (handed && handed.t !== this.taken) {
      this.taken = handed.t;
      // Without words it only opened the page: what was looked for last stays.
      if (handed.query) {
        this.query.set_value(handed.query);
        await this.search();
      }
    }
    await this.meaning.load();
  }

  narrowed() {
    return filterArgs({ ...this.filters, since: this.since.value(), until: this.until.value() });
  }

  async search() {
    const query = this.query.value().trim(), mine = ++this.asked;
    if (!query) {
      this.found = this.error = null;
      return;
    }
    try {
      // After --, so that a query may begin with dashes.
      const found = await this.host.botd(["search", ...this.narrowed(), "--limit", "40", "--", query]);
      if (mine !== this.asked) return;
      this.found = { query, results: found.results ?? [], more: found.more ?? 0, semantic: Boolean(found.semantic) };
      this.error = null;
    } catch (e) {
      if (mine !== this.asked) return;
      if (FROM_BEFORE.includes(e.code)) this.old = true;
      else this.error = e.message;
    }
  }

  run(cx) {
    cx.spawn(async (cx) => {
      this.searching = true;
      cx.notify();
      try { await this.search(); } finally { this.searching = false; }
      cx.notify();
    });
  }

  /** Changes a filter, and looks again with it. */
  narrow(change, cx) {
    Object.assign(this.filters, change);
    cx.notify();
    if (this.query.value().trim()) this.run(cx);
  }

  name(id) { return this.host.bots.find((bot) => bot.id === id)?.name ?? `@${id}`; }

  /** The bot whose memory page shows a fact: whose note it is, else the one whose chat is open, the main bot, or any. */
  keeper(fact) {
    const { host } = this, own = String(fact.scope ?? "").startsWith("bot:") ? fact.scope.slice(4) : null;
    const open = host.selected?.kind === "bot" ? host.selected.id : null;
    return [own, open, host.bots.find((bot) => bot.primary)?.id, host.bots[0]?.id].find((id) => id && host.bots.some((bot) => bot.id === id)) ?? null;
  }

  /** Opens what was found: a fact in memory, something said in its chat at that message. */
  open(result, cx) {
    const { host } = this;
    if (result.kind === "fact") {
      const bot = this.keeper(result.fact);
      if (!bot) return;
      host.app.setShared("bots.fact", { bot, id: result.fact.id, t: Date.now() });
      return host.see(bot, "memory", cx);
    }
    const place = placeOf(result.open?.conv ?? result.conv, result.open?.entry ?? result.entry);
    if (place && host.item(place)) host.go(place, cx);
  }

  // Drawing

  result(t, result, i) {
    const { div, h_flex, v_flex, svg } = this.ui, { host } = this, fact = result.kind === "fact" ? result.fact : null;
    const place = fact ? null : placeOf(result.conv, result.entry), room = place?.kind === "room" ? host.rooms.find((one) => one.id === place.id) : null;
    const author = fact ? null : result.author === "user" ? tr("You") : this.name(String(result.author ?? "").replace(/^bot:/, ""));
    const where = fact ? `${tr("Memory")} · ${categoryName(fact.category, fact.category === "bot" ? { name: this.name(String(fact.scope).slice(4)) } : null)}`
      : place?.kind === "room" ? `${room?.name ?? place.id} · ${author}` : `${tr("Chat with {name}", { name: this.name(place?.id) })} · ${author}`;
    const note = fact ? factNote(fact, (id) => this.name(id)) : `${String(result.at ?? "").slice(0, 10)}${result.outside ? ` · ${tr("from outside")}` : ""}`;
    const how = result.exact ? tr("word for word") : (result.by ?? []).join() === "meaning" ? tr("by meaning") : "";
    const can = fact ? Boolean(this.keeper(fact)) : Boolean(place && host.item(place));
    const bot = fact ? null : host.bots.find((one) => `bot:${one.id}` === result.author);
    const mark = bot ? avatar(this.ui, t, bot, "idle", 26, card(t))
      : h_flex().size(26).flex_none().items_center().justify_center().rounded(13).bg(lit(t)).child(svg(fact ? I("archive") : "mods/bots/chat.svg").size(13).text_color(t.muted));
    return h_flex().id(`bots-found-${i}`).flex_none().w_full().px(12).py(9).gap(11).items_start().rounded(13)
      .when(can, (el) => el.cursor_pointer().hover((s) => s.bg(t.hover)).on_click((_e, cx) => this.open(result, cx)))
      .child(mark)
      .child(v_flex().flex_1().min_w(0).gap(2)
        .child(h_flex().gap(8).items_center()
          .child(div().flex_1().min_w(0).truncate().text_size(12).text_color(t.muted).child(where))
          .when(Boolean(how), (el) => el.child(div().flex_none().text_size(11.5).text_color(result.exact ? t.accent : t.dim).child(how))))
        .child(div().text_size(13).line_height("19px").text_color(t.foreground).child(fact ? fact.text : oneLine(result.text ?? "")))
        .child(div().truncate().text_size(12).text_color(t.dim).child(note)));
  }

  filtersView(t) {
    const { h_flex, Input } = this.ui, { host } = this, { scope, bot, span, literal } = this.filters;
    const menu = (id, text, tip, choices, width = 250) => dropdown(this.ui, t, host.menus, id, pill(this.ui, t, id, { label: text, tip, more: true, on: false, onClick: (_e, cx) => flip(host.menus, id, cx) }), choices, { width });
    const scopes = [
      ...["all", "memory", "chats"].map((key) => ({ key, label: scopeName(key), on: scope === key, pick: (cx) => this.narrow({ scope: key }, cx) })),
      { heading: tr("One category of memory") },
      ...CATEGORIES.map(([key, , hint]) => ({ key, label: scopeName(key), note: tr(hint), on: scope === key, pick: (cx) => this.narrow({ scope: key }, cx) })),
    ];
    const bots = [{ key: "any", label: tr("Any bot"), on: !bot, pick: (cx) => this.narrow({ bot: null }, cx) },
      ...host.bots.map((one) => ({ key: one.id, label: one.name, note: tr("What it saved, said or was told"), mark: avatar(this.ui, t, one, "idle", 18), on: bot === one.id, pick: (cx) => this.narrow({ bot: one.id }, cx) }))];
    const spans = SPANS.map(([key, name]) => ({ key, label: tr(name), on: span === key, pick: (cx) => this.narrow({ span: key }, cx) }));
    const day = (state) => Input.new(state).w(112).h(26).px(8).rounded(13).border_1().border_color(A_DAY.test(state.value().trim()) || !state.value().trim() ? t.border : t.blocked).text_size(12).text_color(t.foreground);
    return h_flex().id("bots-find-filters").flex_none().flex_wrap().gap(6).items_center()
      .child(menu("bots-find-scope", scopeName(scope), tr("Where to look: memory, conversations, or one category"), scopes, 300))
      .child(menu("bots-find-bot", bot ? this.name(bot) : tr("Any bot"), tr("Only what one bot saved, said or was told"), bots))
      .child(menu("bots-find-when", tr(SPANS.find(([key]) => key === span)?.[1] ?? "Any time"), tr("When it was said or saved"), spans, 220))
      .when(span === "between", (el) => el.child(day(this.since)).child(this.ui.div().text_size(12).text_color(t.dim).child(tr("to#range"))).child(day(this.until)))
      .child(pill(this.ui, t, "bots-find-literal", { label: tr("Word for word"), tip: tr("Only what has these words exactly as typed"), on: literal, onClick: (_e, cx) => this.narrow({ literal: !literal }, cx) }))
      // Not a filter, but how it searches: at the end of the row, in sight above the results.
      .children([this.meaning.chip(this.ui, t, "search")].filter(Boolean));
  }

  view(t) {
    const { div, h_flex, v_flex, svg, Input } = this.ui, { host, found } = this, text = this.query.value().trim();
    const quiet = (words, bad = false) => div().px(11).text_size(12).line_height("18px").text_color(bad ? t.blocked : t.muted).child(words);
    const field = h_flex().id("bots-find-field").flex_none().h(40).pl(13).pr(6).gap(9).items_center().rounded(20).bg(card(t)).border_1().border_color(t.border)
      .child(svg(I("search")).size(15).flex_none().text_color(t.muted))
      .child(Input.new(this.query).flex_1().min_w(0).h(30).text_size(13.5).text_color(t.foreground))
      .child(host.button(t, "bots-find-go", this.searching ? tr("Searching…") : tr("Search"), (_e, cx) => this.run(cx), { primary: true, off: !text || Boolean(this.searching) }));
    const meaning = this.meaning.view(this.ui, t, "search");
    const frame = v_flex().id("bots-find").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pt(18).pb(40).gap(18);
    const inner = v_flex().flex_none().w_full().max_w(WIDE).gap(12);
    if (this.old) {
      return frame.child(inner.child(plate(this.ui, t).id("bots-find-old").px(13).py(11).text_size(13).line_height("19px").text_color(t.muted)
        .child(tr("The nightherd-botd that runs is from before there was a search. Update it and start it again to search memory and earlier conversations."))));
    }
    const results = found?.results ?? [];
    const counted = !found ? "" : !results.length ? tr("Nothing found for “{query}”", { query: found.query })
      : found.more ? tr("{n} of {total} found for “{query}”", { n: results.length, total: results.length + found.more, query: found.query }) : tr("{n} found for “{query}”", { n: results.length, query: found.query });
    const head = found ? `${counted} · ${found.semantic ? tr("by words and by meaning") : tr("by words")}` : "";
    return frame.child(inner
      .child(field)
      .child(this.filtersView(t))
      .when(Boolean(this.error), (el) => el.child(quiet(tr("Couldn't search: {error}", { error: this.error }), true)))
      .when(Boolean(found), (el) => el.child(v_flex().flex_none().gap(8).child(label(this.ui, t, head))
        .children(results.length ? [plate(this.ui, t).id("bots-find-results").children(results.map((one, i) => this.result(t, one, i)))] : [quiet(tr("Try other words, fewer filters, or an id or a name as it was written. What was forgotten or deleted is not found."))])
        .when(found?.more > 0, (el) => el.child(quiet(tr("{n} more: narrow it down with the filters.", { n: found.more }))))))
      .when(!found, (el) => el.child(quiet(tr("Finds what you told your bots to remember and what was said in their chats and rooms, also when you word it differently. An id, a name or a phrase in \"quotes\" is found as written and comes first."))))
      .when(Boolean(meaning), (el) => el.child(v_flex().flex_none().gap(8).pt(8).child(label(this.ui, t, tr("How it searches"))).child(meaning))));
  }
}
