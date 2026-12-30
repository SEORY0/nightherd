// The apps and MCP servers that bots may use: Gmail, Calendar, Drive, Notion,
// GitHub and Slack, which come with Nightherd, and servers of the person's own.
// The page connects and disconnects them, says which bots have each, and what
// each tool may do by itself; a card in a chat leads here when a bot asks for
// one. All of it is the person's: the daemon refuses these commands to a bot.
// `host` is the Bots view, `ui` is what gpui gives. No token, client secret or
// other secret is ever an argument of a command: it goes to the vault through
// a file that only the person can read, and nothing here shows it again.

import { webLink } from "./cards.js";
import { WIDE, avatar, card, dropdown, edge, entry, flip, label, line, link, plate, toggle, under } from "./look.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;

/** The apps that come with Nightherd, in the order they show. */
export const APPS = ["gmail", "calendar", "drive", "notion", "github", "slack"];
/** Ids that no server of the person's own can have. */
const RESERVED = ["herdr", "nightherd", "nightherd-botd", "mcp"];
/** A sign-in waits for the browser ten minutes at most; so long it is asked about, a quarter of a minute at a time. */
const ROUNDS = 44, WAIT = 15000;

// What the daemon says, in the window's words

/**
 * All there is to connect, from `connector list`: the apps that come with Nightherd, touched or not, then the
 * person's own servers by name, and those whose files cannot be read.
 */
export function listed(answer) {
  const blank = { installed: false, connected: false, needs_signin: false, problem: null, tools: 0, unconfirmed: 0, bots: [], secrets: [], signin: null };
  const all = [...(answer?.plugins ?? []).map((one) => ({ ...blank, installed: true, ...one })), ...(answer?.available ?? []).map((one) => ({ ...blank, ...one, installed: false }))];
  const builtin = all.filter((one) => one.kind === "builtin"), rank = (one) => (APPS.indexOf(one.id) + 1 || APPS.length + 1);
  return {
    apps: builtin.sort((a, b) => rank(a) - rank(b) || a.id.localeCompare(b.id)),
    own: all.filter((one) => one.kind !== "builtin").sort((a, b) => String(a.name).localeCompare(String(b.name)) || a.id.localeCompare(b.id)),
    problems: answer?.problems ?? [],
  };
}

/**
 * How a connector stands: not connected, waiting for the sign-in in the browser, connected, to be signed in to again,
 * or in trouble. `run` is the sign-in that this window began or found: { state, url, problem }.
 */
export function stateOf(plugin, run = null) {
  if (run?.state === "pending") return { key: "waiting", word: "Waiting for sign-in", note: "", bad: false };
  if (plugin?.needs_signin) return { key: "again", word: "Needs sign-in again", note: plugin.problem ?? "", bad: true };
  if (plugin?.connected) return { key: "on", word: "Connected", note: "", bad: false };
  const problem = run?.state === "failed" ? run.problem : plugin?.problem;
  if (problem) return { key: "error", word: "Error", note: String(problem), bad: true };
  return { key: "off", word: "Not connected", note: "", bad: false };
}

/** What the person does to connect it: `signin` in the browser, a `client` of their own first, a `token`, or nothing (`plain`). */
export function wayOf(plugin) {
  if (plugin?.auth === "oauth") {
    const client = plugin.signin?.client;
    // What is not known yet is found out when the sign-in is tried.
    const missing = client?.kind === "own" && (!client.id_stored || (client.secret_needed && !client.secret_stored));
    return missing ? "client" : "signin";
  }
  return plugin?.auth === "bearer" ? "token" : "plain";
}

/** The secrets of a connector that are not in the vault yet, by the name of the variable or as `token`. */
export function missing(plugin) {
  const short = (name) => name.replace(`connector.${plugin.id}.`, "").replace(/^env\./, "");
  return (plugin?.secrets ?? []).filter((one) => !one.stored).map((one) => ({ name: one.name, short: short(one.name), token: one.name === `connector.${plugin.id}.token` }));
}

/** A connector in a line under its name: what it has and who may use it, or what it is. */
export function noteOf(plugin, state, bots = []) {
  if (state.key === "waiting") return "Finish signing in in your browser";
  if (state.key === "error") return state.note;
  if (state.key === "again") return "Its sign-in ran out or was taken back. Bots do not have it until you sign in again.";
  if (state.key === "off") return plugin.description || plugin.place || "";
  const names = (plugin.bots ?? []).map((id) => bots.find((bot) => bot.id === id)?.name ?? `@${id}`);
  const tools = `${plugin.tools} ${plugin.tools === 1 ? "tool" : "tools"}`, open = plugin.unconfirmed > 0 ? `${plugin.unconfirmed} not graded` : "";
  return [tools, open, names.length ? `for ${names.join(", ")}` : "no bot may use it yet"].filter(Boolean).join(" · ");
}

// Grades

/** What a tool may do by itself, in the order they are offered: its name, and what happens when a bot calls it. */
export const GRADES = {
  read: ["Read", "Runs at once"],
  draft: ["Draft", "Runs at once: it only prepares something"],
  write: ["Write", "The safety review looks at it"],
  ask: ["Ask", "Waits for you each time"],
  destroy: ["Destroy", "Waits for you each time, and no rule allows it"],
  send: ["Send", "Never a bot's: you send what it drafted"],
  blocked: ["Blocked", "Offered to nobody, you included"],
};

/** The grades the person may give a tool. What sends in their name with an app of Nightherd's stays a bot's never. */
export const gradesFor = (tool) => (tool?.sends ? ["send", "blocked"] : Object.keys(GRADES));

/** A tool's grade in words: one that nobody looked at yet says so, since a bot is asked about it each time until then. */
export function gradeSaid(tool) {
  const [word, note] = GRADES[tool?.grade] ?? [String(tool?.grade ?? ""), ""];
  const hint = { read: "The server says it only reads", destroy: "The server says it may delete" }[tool?.hint] ?? "";
  return { word: tool?.confirmed === false ? `${word} · not graded` : word, note, hint: hint ? `${hint}. That is a hint and decides nothing.` : "", open: tool?.confirmed === false };
}

// A server of the person's own

/** What was typed, in words as a shell takes them apart: quotes keep spaces together. Null for a quote that is not closed. */
export function wordsOf(text) {
  const words = [];
  let word = "", quote = null, any = false;
  for (const c of text) {
    if (quote) {
      if (c === quote) quote = null;
      else word += c;
    } else if (c === '"' || c === "'") {
      quote = c;
      any = true;
    } else if (/\s/.test(c)) {
      if (word || any) words.push(word);
      word = "";
      any = false;
    } else word += c;
  }
  if (quote) return null;
  if (word || any) words.push(word);
  return words;
}

/** Where a server is, from what was typed: `{ url }`, or `{ command }` in words, or `{ error }`; null for nothing. */
export function serverOf(text) {
  const said = String(text ?? "").trim();
  if (!said) return null;
  if (/^https?:\/\//i.test(said)) return /\s/.test(said) ? { error: "An address has no spaces in it." } : { url: said };
  if (/^[a-z][a-z0-9+.-]*:\/\//i.test(said)) return { error: "An address begins with https://, or http:// on this machine." };
  const command = wordsOf(said);
  return command === null ? { error: "A quote is not closed." } : command.length ? { command } : null;
}

/** An id for a server from its name, or from where it is: lower-case letters, digits and dashes, and none that is taken. */
export function idFor(name, server, taken = []) {
  const from = name?.trim() || (server?.url ? server.url.replace(/^https?:\/\//i, "").split(/[/?#:]/)[0] : (server?.command?.[0] ?? "").split(/[\\/]/).pop().replace(/\.(exe|cmd|bat|sh|js|py)$/i, ""));
  let id = from.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 28).replace(/-+$/, "") || "server";
  if (RESERVED.includes(id)) id = `${id}-server`;
  const used = new Set([...APPS, ...taken]);
  if (!used.has(id)) return id;
  for (let n = 2; ; n++) if (!used.has(`${id}-${n}`)) return `${id}-${n}`;
}

/** What `connector add` takes for a server. A token is never among it: it is asked for afterwards, and goes to the vault. */
export function addArgs(id, { name = "", server, token = false, variable = "" }) {
  const args = ["connector", "add", id, ...(name.trim() ? [`--name=${name.trim()}`] : [])];
  if (server.url) return [...args, `--url=${server.url}`, ...(token ? ["--auth", "bearer"] : [])];
  // Words of the person's own may begin with a dash: they come after the two dashes.
  return [...args, ...(token ? ["--auth", "bearer", `--token-env=${variable.trim()}`] : []), "--", ...server.command];
}

const VARIABLE = /^[A-Za-z_][A-Za-z0-9_]*$/;

/**
 * Hands a secret to a command without making it one of its arguments: the daemon's program makes an empty file that only
 * the person can read, the secret is written there, and the command takes it from there and removes the file.
 */
export async function handTo(host, text, args, options) {
  const { id, path } = await host.botd(["vault", "handoff"]);
  try {
    await host.app.writeTextFile(path, text, "");
    return await host.botd([...args, "--handoff", id], options);
  } catch (e) {
    // What was written is not left there.
    await host.botd(["vault", "handoff", "--cancel", id]).catch(() => null);
    throw e;
  }
}

// The card of a bot that asks for an app

/** What a card of `connect_app` asks for, as the daemon keeps it with the card; null for a card that asks for nothing. */
export function connectOf(connect) {
  if (!connect || typeof connect !== "object" || typeof connect.plugin !== "string" || !connect.plugin) return null;
  const needs = ["connect", "enable"].includes(connect.needs) ? connect.needs : null, done = connect.state === "done" || !needs;
  return { plugin: connect.plugin, name: String(connect.name || connect.plugin).slice(0, 80), bot: typeof connect.bot === "string" ? connect.bot : null, needs: done ? null : needs, done };
}

/** The card's title and what its button says. */
export function connectSaid(one, botName) {
  const who = botName || (one.bot ? `@${one.bot}` : "this bot");
  if (one.done) return { title: `${one.name} is connected and on for ${who}`, button: null };
  return one.needs === "enable" ? { title: `Turn ${one.name} on for ${who}`, button: `Turn on for ${who}` } : { title: `Connect ${one.name}`, button: "Connect" };
}

/**
 * A bot asks the person to connect an app, or to turn it on for it. The button leads to the Connectors page at that app,
 * where connecting is done; turning it on for the bot is done here. The card takes no secret and connects nothing by itself.
 */
export function connectCard(host, ui, t, id, connect, rich, most) {
  const { div, h_flex, v_flex, svg } = ui, one = connectOf(connect), bot = host.bots.find((other) => other.id === one.bot);
  const { title, button } = connectSaid(one, bot?.name), busy = host.doing.has(`connect:${id}`);
  const why = typeof rich?.what === "string" ? rich.what.trim().slice(0, 1000) : "";
  const open = (_e, cx) => host.go({ kind: "page", id: "connectors", plugin: one.plugin }, cx);
  const turnOn = (_e, cx) => host.act(cx, `connect:${id}`, async () => {
    await host.botd(["connector", "enable", one.plugin, "--bot", one.bot]);
    await host.overview();
    await host.converse();
  });
  return v_flex().id(`bots-connect-${id}`).w(most).rounded(16).bg(card(t)).border_1().border_color(one.done ? edge(t) : t.input)
    .child(h_flex().px(13).pt(11).gap(10).items_center()
      .child(one.done ? svg(I("check")).size(15).flex_none().text_color(t.muted) : bot ? avatar(ui, t, bot, "blocked", 22, card(t)) : svg(I("server")).size(15).flex_none().text_color(t.muted))
      .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(title)))
    .when(Boolean(why) && !one.done, (el) => el.child(div().px(13).pt(5).text_size(12.5).line_height("18px").text_color(t.muted).child(why)))
    .when(!one.done, (el) => el.child(div().px(13).pt(5).text_size(12).line_height("17px").text_color(t.dim)
      .child(one.needs === "enable" ? "It is connected. Only you say which bots may use it." : "Only you can connect it, under Connectors. Secrets go to the vault from there, never through this chat.")))
    .child(one.done ? div().h(11) : h_flex().px(9).pt(8).pb(9).gap(6).items_center().justify_end()
      .children(one.needs === "enable" && one.bot ? [host.button(t, `bots-connect-open-${id}`, "Connectors", open), host.button(t, `bots-connect-on-${id}`, busy ? "Turning on…" : button, turnOn, { primary: true, off: busy })]
        : [host.button(t, `bots-connect-open-${id}`, button ?? "Connectors", open, { primary: true })]));
}

// The page

/** The apps and servers there are, with what the person does about each. */
export class ConnectorsPage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.all = null; // what `connector list` says, as `listed` puts it
    this.error = null;
    this.old = false; // the daemon that answers knows no connectors
    this.at = null; // the connector whose details show
    this.shown = new Map(); // by id: the plugin as `connector show` says it, with how it signs in
    this.tools = new Map(); // by id: what `connector tools` says
    this.runs = new Map(); // by id: the sign-in under way or failed: { signin, state, url, problem }
    this.sure = null; // what the next click takes away
    this.clientFor = null; // the app whose client is being typed in
    this.adding = null; // a server of the person's own to add: { token }
    const { InputState } = ui, field = (placeholder, secret = false) => {
      const state = InputState.new({ placeholder });
      state.on("change", (_e, cx) => cx.notify());
      // Drawn as a password where the toolkit can.
      if (secret) state.set_masked?.(true);
      return state;
    };
    this.clientId = field("The client ID");
    this.clientSecret = field("The client secret", true);
    this.token = field("The token itself", true);
    this.secret = field("Its value", true);
    this.name = field("Notes");
    this.place = field("https://mcp.example.com/mcp, or npx -y some-mcp-server");
    this.variable = field("API_TOKEN");
    for (const state of [this.clientId, this.clientSecret]) state.on("submit", (_e, cx) => this.storeClient(cx));
    this.token.on("submit", (_e, cx) => this.storeToken(cx));
    for (const state of [this.name, this.place, this.variable]) state.on("submit", (_e, cx) => this.add(cx));
  }

  /** Every connector, as far as it is known: with what `connector show` said of it. */
  each() {
    const { apps = [], own = [] } = this.all ?? {};
    return [...apps, ...own].map((one) => ({ ...one, ...(this.shown.get(one.id) ?? {}) }));
  }

  find(id) { return this.each().find((one) => one.id === id) ?? null; }

  /** Opens the page at one connector, as a card in a chat asks for it. */
  show(id) {
    this.at = id;
    this.sure = this.clientFor = this.adding = null;
  }

  async load() {
    const { host } = this;
    try {
      this.all = listed(await host.botd(["connector", "list"]));
      this.error = null;
      this.old = false;
    } catch (e) {
      if (["unknown_op", "usage"].includes(e.code)) this.old = true;
      else if (e.code !== "missing") this.error = e.message;
      return;
    }
    const id = this.at;
    if (!id || !this.each().some((one) => one.id === id)) return;
    // How it signs in, its tools, and a sign-in that another window began.
    const [shown, tools, run] = await Promise.all([
      host.botd(["connector", "show", id]).then((answer) => answer.plugin ?? null, () => null),
      host.botd(["connector", "tools", id]).catch(() => null),
      host.botd(["connector", "signin", id, "--status"]).catch(() => null),
    ]);
    if (shown) this.shown.set(id, shown);
    if (tools) this.tools.set(id, tools);
    if (run?.state === "pending" && this.runs.get(id)?.signin !== run.signin) this.runs.set(id, { signin: run.signin, state: "pending", url: run.url ?? "" });
  }

  /** Does one thing and reads the page again. */
  act(cx, name, work) {
    this.sure = null;
    this.host.act(cx, name, async (cx) => {
      try { await work(cx); } finally { await this.load(); }
    });
  }

  toggle(id, cx) {
    this.show(this.at === id ? null : id);
    cx.notify();
    if (this.at) cx.spawn(async (cx) => { await this.load(); cx.notify(); });
  }

  // Connecting

  /** Begins what connects it: the sign-in in the browser, the form for a client or a token of the person's, or the connection itself. */
  connect(plugin, cx) {
    const way = wayOf(plugin);
    if (way === "client") {
      this.clientFor = plugin.id;
      this.clientId.focus();
      return cx.notify();
    }
    if (way === "signin") return this.signIn(plugin, cx);
    if (missing(plugin).length) {
      (missing(plugin)[0].token ? this.token : this.secret).focus();
      return cx.notify();
    }
    this.act(cx, `connector:${plugin.id}`, async (cx) => {
      await this.host.botd(["connector", "connect", plugin.id], { timeout: 60000 });
      this.connected(plugin, cx);
    });
  }

  connected(plugin, cx) {
    this.runs.delete(plugin.id);
    this.host.say(`${plugin.name} is connected.`, cx);
  }

  /** The sign-in in the person's browser: its address shows here and is opened, and the daemon waits for the browser to come back. */
  signIn(plugin, cx) {
    this.act(cx, `connector:${plugin.id}`, (cx) => this.begin(plugin, cx));
  }

  async begin(plugin, cx) {
    const { host } = this, { id } = plugin;
    let began;
    try {
      // The window opens the address: it is where the person is, and the daemon may run where no browser is.
      began = await host.botd(["connector", "signin", id, "--no-browser"], { timeout: 60000 });
    } catch (e) {
      // Its client is not in the vault after all: asked for first.
      if (e.code !== "missing_secret") throw e;
      this.clientFor = id;
      return;
    }
    this.runs.set(id, { signin: began.signin, state: "pending", url: began.url ?? "" });
    if (webLink(began.url)) cx.open_url(began.url);
    cx.spawn((cx) => this.follow(plugin, began.signin, cx));
  }

  /** Waits for a sign-in to end, as long as it is the one that this page shows. */
  async follow(plugin, signin, cx) {
    const { host } = this, { id } = plugin, mine = () => this.runs.get(id)?.signin === signin && this.runs.get(id).state === "pending";
    for (let round = 0; round < ROUNDS && mine(); round++) {
      let now;
      try {
        now = await host.botd(["connector", "signin", id, "--status", "--wait", String(WAIT)], { timeout: WAIT + 15000 });
      } catch (e) {
        now = { state: "failed", signin, problem: e.message };
      }
      if (!mine()) return;
      if (now.state === "pending" && now.signin === signin) continue;
      if (now.state === "done" && now.signin === signin) this.connected(plugin, cx);
      else if (now.state === "failed" && now.signin === signin) this.runs.set(id, { signin, state: "failed", url: "", problem: now.problem || "The sign-in did not go through." });
      // Another one took its place, or none is there any more.
      else this.runs.delete(id);
      await this.load();
      await host.overview();
      return void cx.notify();
    }
  }

  callOff(plugin, cx) {
    this.act(cx, `connector:${plugin.id}`, async () => {
      this.runs.delete(plugin.id);
      await this.host.botd(["connector", "signin", plugin.id, "--cancel"]);
    });
  }

  /** The client ID and secret of an app of the person's own go to the vault, and the sign-in begins. The fields are emptied whatever came of it. */
  storeClient(cx) {
    const plugin = this.find(this.clientFor), client = this.clientId.value().trim(), secret = this.clientSecret.value().trim();
    if (!plugin || !this.clientReady(plugin)) return;
    this.act(cx, `connector:${plugin.id}`, async (cx) => {
      try {
        await handTo(this.host, secret ? `${client}\n${secret}\n` : `${client}\n`, ["connector", "client", plugin.id]);
        this.clientFor = null;
      } finally {
        this.clientId.set_value("");
        this.clientSecret.set_value("");
      }
      this.shown.delete(plugin.id);
      await this.begin(plugin, cx);
    });
  }

  clientReady(plugin) {
    const client = this.clientId.value().trim(), secret = this.clientSecret.value().trim();
    return Boolean(client) && !/\s/.test(client) && !/\s/.test(secret) && (Boolean(secret) || !plugin.signin?.client?.secret_needed);
  }

  /** A token goes to the vault and the connector is reached with it. */
  storeToken(cx) {
    const plugin = this.find(this.at), value = this.token.value().trim();
    if (!plugin || !value) return;
    this.act(cx, `connector:${plugin.id}`, async (cx) => {
      try {
        await handTo(this.host, value, ["connector", "connect", plugin.id], { timeout: 60000 });
      } finally {
        this.token.set_value("");
      }
      this.connected(plugin, cx);
    });
  }

  /** The value of a variable that a program of the person's is started with. */
  storeSecret(plugin, name, cx) {
    const value = this.secret.value();
    if (!value) return;
    this.act(cx, `connector:${plugin.id}`, async () => {
      try {
        await handTo(this.host, value, ["connector", "secret", plugin.id, name]);
      } finally {
        this.secret.set_value("");
      }
    });
  }

  // A server of the person's own

  /** What the form would add, or why not yet: `{ id, args }` or `{ error }`; null while nothing is typed. */
  wanted() {
    const server = serverOf(this.place.value()), { token } = this.adding ?? {}, variable = this.variable.value().trim();
    if (!server) return null;
    if (server.error) return server;
    if (token && server.command && !VARIABLE.test(variable)) return { error: variable ? "A variable's name has letters, digits and _ in it." : "Say in which variable the program takes its token." };
    const id = idFor(this.name.value(), server, this.each().map((one) => one.id));
    return { id, args: addArgs(id, { name: this.name.value(), server, token, variable }) };
  }

  add(cx) {
    const wanted = this.wanted();
    if (!wanted?.args) return;
    this.act(cx, "connector:add", async () => {
      // It is there also when it could not be reached yet: what went wrong shows with it.
      const fields = [this.name, this.place, this.variable], done = () => {
        this.adding = null;
        this.show(wanted.id);
        for (const state of fields) state.set_value("");
      };
      try {
        await this.host.botd(wanted.args, { timeout: 60000 });
      } catch (e) {
        if (/^added /.test(e.message)) done();
        throw e;
      }
      done();
    });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title, end)).children(children); }

  quiet(t, text, bad = false) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(bad ? t.blocked : t.muted).child(text); }

  field(t, state) { return this.ui.Input.new(state).w_full().h(28).text_size(13).text_color(t.foreground); }

  /** A button that has to be pressed twice. */
  careful(t, id, says, work) {
    const { host } = this;
    return this.sure === id ? host.button(t, `bots-sure-${id}`, `Really ${says.toLowerCase()}?`, (_e, cx) => this.act(cx, id, work), { off: host.doing.has(id) })
      : host.button(t, `bots-${id}`, says, (_e, cx) => { this.sure = id; cx.notify(); });
  }

  row(t, plugin) {
    const { div } = this.ui, state = stateOf(plugin, this.runs.get(plugin.id)), open = this.at === plugin.id;
    const word = div().flex_none().max_w(200).truncate().text_size(12).text_color(state.bad ? t.blocked : state.key === "on" ? t.foreground : t.muted).child(state.word);
    return entry(this.ui, t, `bots-connector-${plugin.id}`, {
      icon: I(state.key === "on" ? "circle-check" : "server"), color: state.bad ? t.blocked : t.muted, title: plugin.name, note: noteOf(plugin, state, this.host.bots),
      noteColor: state.key === "error" ? t.blocked : t.muted, end: [word, this.ui.svg(I(open ? "chevron-down" : "chevron-right")).size(14).flex_none().text_color(t.dim)],
      onClick: (_e, cx) => this.toggle(plugin.id, cx),
    });
  }

  /** The form for a client of the person's own. What is typed goes to the vault and is never shown again. */
  clientForm(t, plugin) {
    const { h_flex } = this.ui, { host } = this, busy = host.doing.has(`connector:${plugin.id}`), needed = Boolean(plugin.signin?.client?.secret_needed);
    const row = (name, ...values) => line(this.ui, t, name, ...values), says = (text, bad = false) => under(this.ui, t, text, bad);
    return plate(this.ui, t).id(`bots-connector-client-${plugin.id}`)
      .children(plugin.setup ? [this.ui.div().px(14).pt(12).pb(4).text_size(12).line_height("18px").text_color(t.muted).child(plugin.setup)] : [])
      .child(row("Client ID", this.field(t, this.clientId)))
      .child(row("Secret", this.field(t, this.clientSecret)))
      .child(says(`${needed ? "The client secret that goes with it." : "Leave it empty if your app has none."} Both go straight to the vault, through a file that only you can read, never as part of a command. Nothing shows them again.`))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, `bots-connector-client-cancel-${plugin.id}`, "Cancel", (_e, cx) => { this.clientFor = null; this.clientId.set_value(""); this.clientSecret.set_value(""); cx.notify(); }))
        .child(host.button(t, `bots-connector-client-store-${plugin.id}`, busy ? "Storing…" : "Store and sign in", (_e, cx) => this.storeClient(cx), { primary: true, off: busy || !this.clientReady(plugin) })));
  }

  /** The field for a token, or for the value of a secret variable: into the vault, and never shown again. */
  secretForm(t, plugin, lacking) {
    const { h_flex } = this.ui, { host } = this, busy = host.doing.has(`connector:${plugin.id}`), state = lacking.token ? this.token : this.secret;
    const store = lacking.token ? (_e, cx) => this.storeToken(cx) : (_e, cx) => this.storeSecret(plugin, lacking.short, cx);
    const about = plugin.id === "github" && lacking.token ? "A personal access token from GitHub's settings, with the access the bots should have and no more." : lacking.token ? "The token that the server takes." : `The value of ${lacking.short}, which the program is started with.`;
    return plate(this.ui, t).id(`bots-connector-secret-${plugin.id}`)
      .child(line(this.ui, t, lacking.token ? "Token" : lacking.short, this.field(t, state)))
      .child(under(this.ui, t, `${about} It goes straight to the vault, through a file that only you can read, never as part of a command. Nothing shows it again.`))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, `bots-connector-secret-store-${plugin.id}`, busy ? "Storing…" : lacking.token ? "Store and connect" : "Store", store, { primary: true, off: busy || !state.value().trim() })));
  }

  /** A sign-in that waits for the browser: where to go, and the way out. */
  waiting(t, plugin, run) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, safe = webLink(run.url);
    return plate(this.ui, t).id(`bots-connector-signin-${plugin.id}`).child(v_flex().px(14).py(12).gap(8)
      .child(div().text_size(12.5).line_height("18px").text_color(t.foreground).child(`Sign in to ${plugin.name} in your browser. Nightherd waits here for it to come back, ten minutes at most.`))
      .child(div().id(`bots-connector-url-${plugin.id}`).px(9).py(6).rounded(9).bg(t.hover).text_size(11.5).line_height("16px").text_color(t.muted).child(run.url || "The address is not known here: begin again."))
      .child(h_flex().gap(6).justify_end()
        .child(host.button(t, `bots-connector-cancel-${plugin.id}`, "Cancel", (_e, cx) => this.callOff(plugin, cx)))
        .children(run.url ? [host.button(t, `bots-connector-copy-${plugin.id}`, "Copy address", (_e, cx) => { cx.write_to_clipboard(run.url); host.say("Copied.", cx); })] : [])
        .children(safe ? [host.button(t, `bots-connector-open-${plugin.id}`, "Open in browser", (_e, cx) => cx.open_url(run.url), { primary: true })] : [])));
  }

  /** Which bots may use it. */
  botsView(t, plugin) {
    const { host } = this, has = (bot) => (plugin.bots ?? []).includes(bot.id);
    const flipBot = (bot) => (_e, cx) => this.act(cx, `connector:${plugin.id}:${bot.id}`, async () => {
      await host.botd(["connector", has(bot) ? "disable" : "enable", plugin.id, "--bot", bot.id]);
      await host.overview();
    });
    return [line(this.ui, t, "Bots", ...host.bots.map((bot) => host.chip(t, `bots-connector-bot-${plugin.id}-${bot.id}`, bot.name, flipBot(bot), has(bot)))),
      under(this.ui, t, host.bots.length ? "Who may use it. The first time it connects, your main bot gets it; any other bot only when you say so. A bot has it from its next start on." : "There are no bots yet.")];
  }

  /** Its tools, each with what it may do by itself, and the way to say otherwise. */
  toolsView(t, plugin) {
    const { div, h_flex, v_flex } = this.ui, { host } = this, { id } = plugin, listed = this.tools.get(id), tools = listed?.tools ?? [], custom = plugin.kind !== "builtin";
    const grade = (tool, to) => (cx) => this.act(cx, `connector:${id}:${tool.name}`, () => host.botd(["connector", "grade", id, tool.name, to]));
    const row = (tool) => {
      const said = gradeSaid(tool), menu = `bots-grade-${id}-${tool.name}`, about = String(tool.description ?? "").split("\n")[0];
      const trigger = host.chip(t, menu, said.word, (_e, cx) => flip(host.menus, menu, cx), host.menus.open === menu || said.open);
      const choices = [{ heading: tool.sends ? "It sends in your name: never a bot's" : said.open ? "Nobody graded it yet: a bot is asked about it each time" : "When a bot calls it" },
        ...gradesFor(tool).map((key) => ({ key, label: GRADES[key][0], note: GRADES[key][1], on: tool.grade === key && !said.open, pick: grade(tool, key) }))];
      return h_flex().id(`bots-tool-${id}-${tool.name}`).flex_none().w_full().min_h(44).px(12).py(7).gap(11).items_center()
        .child(v_flex().flex_1().min_w(0).gap(1)
          .child(div().truncate().text_size(12.5).text_color(t.foreground).child(tool.name))
          .when(Boolean(about), (el) => el.child(div().truncate().text_size(11.5).text_color(t.muted).child(about)))
          .when(Boolean(said.hint), (el) => el.child(div().truncate().text_size(11.5).text_color(t.dim).child(said.hint))))
        .child(dropdown(this.ui, t, host.menus, menu, trigger, choices, { width: 300 }));
    };
    const fallback = (key) => host.chip(t, `bots-connector-default-${id}-${key}`, GRADES[key][0], (_e, cx) => this.act(cx, `connector:${id}:default`, () => host.botd(["connector", "grade", id, "--default", key])), plugin.default_grade === key);
    const outside = Boolean(listed?.outside_reads ?? plugin.outside_reads);
    const refresh = plugin.connected ? [link(this.ui, t, `bots-connector-refresh-${id}`, host.doing.has(`connector:${id}:refresh`) ? "Asking…" : "Ask the server again", (_e, cx) => this.act(cx, `connector:${id}:refresh`, async () => { this.tools.set(id, await host.botd(["connector", "tools", id, "--refresh"], { timeout: 60000 })); }))] : [];
    const open = tools.filter((tool) => tool.confirmed === false).length;
    return [
      label(this.ui, t, tools.length ? `Tools · ${tools.length}` : "Tools", refresh),
      ...(open ? [this.quiet(t, custom ? `${open} of them nobody graded yet. What a server of your own says about its tools decides nothing: until you choose a grade for a tool, a bot is asked about it each time.` : `${open} of them are new since Nightherd last knew this app. Until you choose a grade, a bot is asked about each of them each time.`)] : []),
      ...(tools.length ? [plate(this.ui, t).children(tools.map(row))] : [this.quiet(t, plugin.connected ? "It lists no tools." : "Its tools show once it is connected.")]),
      ...((listed?.skipped ?? []).length ? [this.quiet(t, `Not offered, since no bot's program takes such a name or there are too many: ${listed.skipped.join(", ")}`)] : []),
      plate(this.ui, t)
        .child(line(this.ui, t, "New tools", fallback("ask"), fallback("blocked")))
        .child(under(this.ui, t, "What a tool counts as that nobody graded: you are asked each time, or it is offered to nobody."))
        .child(line(this.ui, t, "From outside", toggle(this.ui, t, `bots-connector-outside-${id}`, outside, "Read in turns that began outside", (_e, cx) => this.act(cx, `connector:${id}:outside`, () => host.botd(["connector", "grade", id, "--outside-reads", outside ? "off" : "on"])))))
        .child(under(this.ui, t, "Whether its tools that only read also run in a turn that somebody outside began, in a channel or as a guest. Nothing that changes anything runs in such a turn.")),
    ];
  }

  /** All about the connector that is open: how to connect it, who has it, and its tools. */
  details(t, plugin) {
    const { h_flex, v_flex } = this.ui, { host } = this, { id } = plugin, run = this.runs.get(id), state = stateOf(plugin, run), busy = host.doing.has(`connector:${id}`);
    const way = wayOf(plugin), lacking = missing(plugin), on = plugin.connected && !plugin.needs_signin, client = plugin.signin?.client;
    const parts = [];
    if (state.key === "error") parts.push(this.quiet(t, state.note, true));
    if (state.key === "again") parts.push(this.quiet(t, `Its sign-in ran out or was taken back${state.note ? `: ${state.note}` : "."} Sign in again to give it back to your bots.`, true));
    if (state.key === "waiting") parts.push(this.waiting(t, plugin, run));
    else if (this.clientFor === id) parts.push(this.clientForm(t, plugin));
    else if (!on && way === "client" && plugin.setup) parts.push(this.quiet(t, plugin.setup));
    // A token, or the secrets a program is started with, where they are not in the vault yet.
    if (state.key !== "waiting" && way !== "client" && way !== "signin" && lacking.length) parts.push(this.secretForm(t, plugin, lacking[0]));
    const begin = on ? [] : state.key === "waiting" || this.clientFor === id || (lacking.length && way !== "signin" && way !== "client") ? []
      : [host.button(t, `bots-connector-connect-${id}`, busy ? "Connecting…" : state.key === "again" ? "Sign in again" : way === "client" ? "Set up and connect" : "Connect", (_e, cx) => this.connect(plugin, cx), { primary: true, off: busy })];
    const again = client?.kind === "own" && client.id_stored && this.clientFor !== id && state.key !== "waiting" ? [host.button(t, `bots-connector-client-${id}`, "Change client", (_e, cx) => { this.clientFor = id; this.clientId.focus(); cx.notify(); })] : [];
    const off = plugin.installed && (plugin.connected || plugin.needs_signin || (plugin.secrets ?? []).some((one) => one.stored) || client?.id_stored)
      ? [this.careful(t, `connector-disconnect-${id}`, "Disconnect", async () => { this.runs.delete(id); await host.botd(["connector", "disconnect", id]); this.shown.delete(id); await host.overview(); })] : [];
    const gone = plugin.kind !== "builtin" ? [this.careful(t, `connector-remove-${id}`, "Remove", async () => { this.runs.delete(id); await host.botd(["connector", "remove", id]); this.at = null; this.tools.delete(id); this.shown.delete(id); await host.overview(); })] : [];
    parts.push(h_flex().px(11).gap(6).items_center().flex_wrap()
      .child(this.ui.div().flex_1().min_w(120).text_size(12).line_height("17px").text_color(t.muted).child(on ? "Disconnecting signs out and deletes its tokens from the vault." : plugin.place ? `At ${plugin.place}` : ""))
      .children([...gone, ...off, ...again, ...begin]));
    if (plugin.installed) parts.push(plate(this.ui, t).children(this.botsView(t, plugin)));
    if (plugin.installed) parts.push(...this.toolsView(t, plugin));
    return v_flex().id(`bots-connector-details-${id}`).flex_none().w_full().gap(10).pt(2).pb(8).children(parts);
  }

  group(t, plugins) {
    return plugins.flatMap((plugin) => [plate(this.ui, t).child(this.row(t, plugin)), ...(this.at === plugin.id ? [this.details(t, plugin)] : [])]);
  }

  addForm(t) {
    const { h_flex } = this.ui, { host } = this, busy = host.doing.has("connector:add"), wanted = this.wanted(), server = serverOf(this.place.value());
    const row = (name, ...values) => line(this.ui, t, name, ...values), says = (text, bad = false) => under(this.ui, t, text, bad);
    return plate(this.ui, t).id("bots-connector-form")
      .child(row("Name", this.field(t, this.name)))
      .child(says(wanted?.id ? `What you call it. Bots know its tools as ${wanted.id}__<tool>.` : "What you call it."))
      .child(row("Server", this.field(t, this.place)))
      .child(says(wanted?.error && server?.error ? wanted.error : "The address of an MCP server (https, or http on this machine), or the command that starts one on this machine. A program gets only the environment it needs to run, never Nightherd's. Do not put a token or a password here.", Boolean(server?.error)))
      .child(row("Token", toggle(this.ui, t, "bots-connector-token", Boolean(this.adding?.token), "It needs a token", (_e, cx) => { this.adding.token = !this.adding.token; cx.notify(); })))
      .child(says("With a token it is asked for next, and goes to the vault. It is sent to the server with each request, or given to the program in a variable."))
      .when(Boolean(this.adding?.token && server?.command), (el) => el.child(row("Variable", this.field(t, this.variable))).child(says(wanted?.error && !server?.error ? wanted.error : "The variable in which the program takes its token.", Boolean(wanted?.error && !server?.error && this.variable.value().trim()))))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-connector-add-cancel", "Cancel", (_e, cx) => { this.adding = null; cx.notify(); }))
        .child(host.button(t, "bots-connector-add", busy ? "Adding…" : "Add server", (_e, cx) => this.add(cx), { primary: true, off: busy || !wanted?.args })));
  }

  view(t) {
    const { v_flex } = this.ui, { host } = this, strip = host.strip(t, "bots-connectors-trouble"), { apps = [], own = [], problems = [] } = this.all ?? {};
    const all = this.each(), by = (list) => list.map((one) => all.find((other) => other.id === one.id) ?? one);
    const column = v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18).children(strip ? [strip] : []);
    const make = this.adding ? [] : [link(this.ui, t, "bots-connector-new", "Add a server", (_e, cx) => { this.adding = { token: false }; this.name.focus(); cx.notify(); })];
    const body = this.old ? column.child(this.quiet(t, "The daemon that runs is from before there were connectors. Start it again to use them."))
      : !this.all ? column.child(this.quiet(t, this.error ? `Couldn't load the connectors: ${this.error}` : host.daemon.state === "missing" ? "nightherd-botd is not installed." : "Loading…", Boolean(this.error)))
        : column
          .child(this.section(t, "Apps", [],
            this.quiet(t, "What your bots can reach in your name. You connect an app and say which bots may use it; a bot can only ask you to, with a card in its chat. Tokens are kept in the vault, and no bot is given them."),
            this.quiet(t, "Reading runs at once, changes are looked at by the safety review, and what cannot be taken back waits for you. Nothing is sent by a bot: it drafts, and you send. What an app returns reaches a bot marked as data from that app."),
            ...(this.error ? [this.quiet(t, `Couldn't load the connectors: ${this.error}`, true)] : []),
            ...this.group(t, by(apps))))
          .child(this.section(t, "Your MCP servers", make,
            this.quiet(t, "A server of your own, by its address or as a program on this machine. Its tools go the same way as an app's. What it says of its own tools decides nothing: you grade them."),
            ...(this.adding ? [this.addForm(t)] : []),
            ...this.group(t, by(own)),
            ...problems.map((one) => this.quiet(t, `${one.id} cannot be read: ${one.error}`, true)),
            ...(!own.length && !this.adding ? [this.quiet(t, "None yet.")] : [])));
    return v_flex().id("bots-connectors").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).child(body);
  }
}
