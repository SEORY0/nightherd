// What keeps bots safe, as far as the window shows it: why a request waits for
// the person and the rules made from it, drafts that only the person sends, the
// vault's names, and the record of what was decided. `host` is the Bots view,
// `ui` is what gpui gives. No value of a secret is ever an argument of a
// command: it goes through a file that only the person can read.

import { tr } from "./i18n.js";
import { WIDE, ago, avatar, card, dropdown, edge, entry, flip, label, line, link, plate, tilde, under } from "./look.js";
import { head, toolName } from "./timeline.js";

const I = (name) => `mods/workspace-chrome/${name}.svg`;

// Autonomy

/** Who looks at what a bot is about to do, in a sentence; "" where the daemon does not say. */
export function reviewNote(bot) {
  return {
    daemon: tr("Your review rules come before the review."),
    tools_only: tr("But it runs in a terminal: there its program asks you as it does by itself, and its own commands are not reviewed. Only what it does with Nightherd's tools is."),
    harness: tr("Nightherd's safety review does not look at what it does."),
  }[bot?.reviewed_by] ?? "";
}

// Approvals

const PASSED = { fixed: "Always waits for you", rule: "Your rule", reviewer: "Safety review", outside: "Began outside", autonomy: "Asks first", retry: "Refused before" };

/** Why a request was passed on to the person: who decided so, and the reason; "" from a daemon that does not say. */
export function reviewSaid(review) {
  if (!review) return "";
  const who = tr(PASSED[review.by] ?? ""), why = String(review.reason ?? "").trim();
  return who && why ? `${who}: ${why}` : who || why;
}

// As the review reads a request (review.rs: kind_of, command_of, paths_of), so that a rule made here is about what was asked and no more.
const COMMANDS = ["bash", "command", "shell", "execute", "exec", "powershell", "terminal", "run_terminal_cmd", "run_shell_command", "local_shell", "run_command"];
const EDITS = ["edit", "write", "multiedit", "notebookedit", "file_change", "apply_patch", "patch", "write_file", "edit_file", "create_file", "replace", "str_replace_editor", "str_replace", "insert"];
const READS = ["read", "glob", "grep", "ls", "search", "list", "read_file", "list_directory", "view", "notebookread", "websearch", "web_search", "bashoutput", "taskoutput", "toolsearch", "find"];
const SHELLS = ["sh", "bash", "zsh", "dash", "fish", "ksh"];
const PATHS = ["file_path", "path", "notebook_path", "filePath", "filepath", "abs_path", "absolute_path", "target_file", "file"];
const isText = (value) => typeof value === "string";
const isShell = (program) => SHELLS.includes(program.split(/[\\/]/).pop().toLowerCase().replace(/\.exe$/, ""));

/** The command a tool was given, as one line of a shell; "" where it has none. Codex gives a list of words. */
export function commandOf(args) {
  const given = args?.command;
  if (isText(given)) return given.trim();
  if (!Array.isArray(given)) return "";
  const words = given.filter(isText), [shell, option, script] = words;
  // A shell that is given a script.
  if (words.length === 3 && isShell(shell) && option.startsWith("-") && option.endsWith("c")) return script.trim();
  return words.map((word) => /\s/.test(word) ? `'${word}'` : word).join(" ").trim();
}

/** The files a tool was given, wherever it names them: also the changes of Codex, as a list or by their paths. */
export function pathsOf(args) {
  if (!args || typeof args !== "object") return [];
  const paths = PATHS.map((name) => args[name]).filter((path) => isText(path) && path), { changes } = args;
  if (Array.isArray(args.paths)) paths.push(...args.paths.filter(isText));
  if (Array.isArray(changes)) paths.push(...changes.map((change) => change?.path).filter(isText), ...changes.map((change) => change?.kind?.move_path).filter(isText));
  else if (changes && typeof changes === "object") paths.push(...Object.keys(changes));
  return paths;
}

/** The exact action a bot asks for: its command as it is, or else all that the tool was given. */
export function actionOf(args) {
  if (args === null || args === undefined) return "";
  if (typeof args === "string") return args;
  return commandOf(args) || JSON.stringify(args, null, 2);
}

/** A rule takes patterns of so many letters. */
const MOST = 500;
const whole = (path) => /^(\/|[A-Za-z]:[\\/])/.test(path);
const folder = (path) => path.replace(/[\\/][^\\/]*$/, "") || path.slice(0, 1);
/** Named as it is: no `..` that leads somewhere else. */
const plain = (path) => whole(path) && !path.split(/[\\/]/).some((part) => part === "." || part === "..");

/**
 * The rule that fits one request: what it says, and what `review add` takes. Null where none would fit it alone: one command
 * or one change to a file never makes a rule for every command or every file.
 */
export function ruleOf({ raw, args, cut }, home = "") {
  // What was cut for the card is not all of it. In a rule, * and ? stand for anything.
  if (cut || !raw || /[*?]/.test(raw)) return null;
  const tool = raw.toLowerCase();
  if (COMMANDS.includes(tool)) {
    const command = commandOf(args);
    return !command || /[\r\n*?]/.test(command) || command.length > MOST ? null : { words: command, args: [`--command=${command}`] };
  }
  if (EDITS.includes(tool) || READS.includes(tool)) {
    // Only where all of it is known to be in one folder; what is named from where the bot works is not known here.
    const paths = pathsOf(args), folders = new Set(paths.map(folder));
    if (!paths.length || !paths.every(plain) || folders.size !== 1) return null;
    const [dir] = folders;
    return { words: tr("{tool} in {folder}", { tool: toolName(raw), folder: tilde(dir, home) }), args: [`--tool=${raw}`, `--path=${dir}`] };
  }
  return { words: toolName(raw), args: [`--tool=${raw}`] };
}

/**
 * The rules a card offers to add. None where a rule changes nothing: what always waits for the person (deleting, sending,
 * publishing, buying, sharing, Nightherd's own files) no rule allows, a rule of the person's that asks comes before one that
 * allows, and nothing is allowed by rule in a turn that began outside.
 */
export function quickRules(approval, bot, home = "") {
  const by = approval?.review?.by, rule = bot && ["reviewer", "autonomy"].includes(by) ? ruleOf(approval, home) : null;
  if (!rule) return [];
  const one = (action, says) => ({ action, label: `${says}: ${rule.words}`, args: ["review", "add", action, ...rule.args, `--bot=${bot}`] });
  // A bot that asks about everything asks about this already.
  return [one("allow", tr("Always allow")), ...(by === "reviewer" ? [one("ask", tr("Always ask"))] : [])];
}

/** The way to a rule from a card: nothing where there is none to offer. */
export function ruleMenu(host, ui, t, approval, bot) {
  const offers = quickRules(approval, bot?.id, host.app.home()), id = `bots-approval-rule-${approval.id}`;
  if (!offers.length) return [];
  const trigger = host.chip(t, id, tr("Always…"), (_e, cx) => flip(host.menus, id, cx), host.menus.open === id);
  return [dropdown(ui, t, host.menus, id, trigger, [
    { heading: tr("For {name}, from now on", { name: bot.name }) },
    ...offers.map((one) => ({ key: one.action, label: one.label, note: one.action === "allow" ? tr("And allow it now") : tr("Also when the review would let it through"), pick: (cx) => host.always(approval.id, one, cx) })),
  ], { width: 340 })];
}

// Drafts

const DRAFTS = { pending: "Waits for you", sending: "Sending…", sent: "Sent", discarded: "Discarded", failed: "Could not be sent", unsure: "May have been sent" };
/** Whether a draft is the person's to settle. */
export const draftWaits = (draft) => ["pending", "failed", "unsure"].includes(draft?.state);

/** A draft as the cards take it: from the daemon's list, from an entry of a timeline, or from what the overview says waits. */
export function draftOf(one, bot = null) {
  const kind = one.draft_kind ?? one.kind ?? "message", text = one.body ?? one.text ?? "";
  return {
    id: one.id, bot: one.bot ?? bot, kind, target: one.target ?? "", title: one.title ?? "", body: text, state: one.state ?? "pending",
    warning: one.warning ?? null, outcome: one.outcome ?? null,
    // The connected app that sends it when the person does, and what goes with it beside the text.
    via: one.via ?? one.connector?.plugin ?? null, more: one.with ?? one.connector?.args ?? null,
    // Not all of it: a timeline cuts a long one, and the overview has its first line.
    part: Boolean(one.text_clipped || one.partial),
  };
}

const VIA = { gmail: "Gmail", slack: "Slack" };
/** The app that sends a draft, as the person knows it. */
export const viaName = (via) => VIA[via] ?? via;

const listOf = (value) => (Array.isArray(value) ? value.join(", ") : typeof value === "object" && value !== null ? JSON.stringify(value) : String(value));
const yes = (value, on, off) => (value === true ? on : value === false ? off : null);
/** What goes with a draft, in the person's words; in this order. Anything else is shown under the app's own name for it. */
const WITH = {
  cc: (value) => tr("Cc: {who}", { who: listOf(value) }), bcc: (value) => tr("Bcc: {who}", { who: listOf(value) }),
  replyToMessageId: (value) => tr("As a reply to the message {id}, in its thread", { id: listOf(value) }),
  includeSignature: (value) => yes(value, tr("With your signature"), tr("Without your signature")),
  thread_ts: (value) => tr("In the thread of the message {id}", { id: listOf(value) }),
  reply_broadcast: (value) => yes(value, tr("Also shown in the channel"), tr("In the thread only, not in the channel besides")),
};

/**
 * All that an app is given with a draft beside where it goes, its title and its text: who else gets a mail, what it answers,
 * the thread of a message. Each with the name the daemon has for it, by which the person takes it out. None is left out,
 * so that what the person sends is what the card says.
 */
export function draftWith(draft) {
  if (!draft?.via) return [];
  const order = Object.keys(WITH), place = (name) => (order.includes(name) ? order.indexOf(name) : order.length);
  const all = Object.entries(draft.more ?? {}).filter(([, value]) => value !== null && value !== undefined && value !== "" && !(Array.isArray(value) && value.length === 0));
  return all.sort(([a], [b]) => place(a) - place(b)).map(([name, value]) => ({ name, says: WITH[name]?.(value) ?? `${name}: ${listOf(value)}` }));
}

/** Where a draft goes when the person sends it with an app, in lines: through what, to whom, and all that goes with it. Nothing for a draft that no app sends. */
export function draftGoes(draft) {
  if (!draft?.via) return [];
  const app = viaName(draft.via), { target } = draft, posts = draft.via === "slack";
  const first = target ? (posts ? tr("Send posts it with {app}, as you to {target}", { app, target }) : tr("Send hands it to {app}, from your account to {target}", { app, target }))
    : posts ? tr("Send posts it with {app}, as you", { app }) : tr("Send hands it to {app}, from your account", { app });
  return [first, ...draftWith(draft).map((one) => one.says)];
}

/**
 * What to tell the person when an app did not send a draft, in the window's words; null for anything else that went wrong.
 * Nothing sends an unsure draft again by itself: the person looks, and says on the card what happened.
 */
export function sendSaid(error, via) {
  const app = viaName(via) || tr("The app");
  return {
    unsure: tr("{app} may or may not have sent it: no answer came back. Look in {app}, then say on the card whether it was sent.", { app }),
    not_connected: tr("{app} is not connected, so nothing was sent and the draft is kept. Connect it under Connectors, then send the draft again.", { app }),
    needs_signin: tr("{app} has to be signed in to again, so nothing was sent and the draft is kept. Sign in under Connectors, then send the draft again.", { app }),
    // The daemon's reason, without its words for a command line.
    send_failed: String(error?.message ?? "").replace(/\s*\((draft send|draft done|connector connect)[^)]*\)/g, "").trim() || tr("{app} did not send it. The draft is kept.", { app }),
  }[error?.code] ?? null;
}

/** What a draft is, in a line: whose, what kind, and where it would go. */
export function draftSaid(draft, name) {
  const who = name || (draft.bot ? `@${draft.bot}` : tr("You")), post = draft.kind === "channel", { target } = draft, kind = tr(String(draft.kind) + "#draft");
  const what = post ? (target ? tr("post to {target}", { target }) : tr("post")) : target ? tr("{kind} draft to {target}", { kind, target }) : tr("{kind} draft", { kind });
  return { title: `${who} · ${what}`, state: tr(DRAFTS[draft.state] ?? draft.state), bad: ["failed", "unsure"].includes(draft.state) };
}

/** So many lines of a draft show before it is opened. */
const LINES = 12;

/**
 * A draft: what would go out and where, why to look twice, and what the person can do about it. The same card in a chat,
 * over the place to write and on the first page; a post that waits in a channel's outbox is one too.
 */
export function draftCard(host, ui, t, draft, { width = null, where = "chat" } = {}) {
  const { div, h_flex, v_flex, svg, Textarea } = ui, { id } = draft, key = `${where}-${id}`;
  const bot = host.bots.find((one) => one.id === draft.bot), { title, state, bad } = draftSaid(draft, bot?.name);
  const busy = host.doing.has(`draft:${id}`), waits = draftWaits(draft), edit = host.edits.get(id), open = host.open.has(`draft-${key}`);
  const { text, left } = head(draft.body, open ? 400 : LINES), again = draft.state === "unsure";
  // What sends it: a channel, or the connected app the draft names. Anything else the person sends, as what a daemon says it cannot send.
  // An entry from a daemon before the card had it says nothing of what goes with the draft: the list of drafts does.
  const listed = draft.via && !draft.more ? host.prepared?.find((one) => one.id === id)?.connector?.args : null, whole = listed ? { ...draft, more: listed } : draft;
  const goes = draftGoes(whole), along = draftWith(whole);
  const unsent = (draft.kind !== "channel" && !draft.via) || host.unsent.has(id), app = draft.via && !unsent ? viaName(draft.via) : null;
  const button = (name, says, onClick, options = {}) => host.button(t, `bots-draft-${name}-${key}`, says, onClick, { off: busy, ...options });
  const note = (says, color = t.muted) => div().px(13).pt(4).text_size(12).line_height("17px").text_color(color).child(says);
  const connectors = (_e, cx) => host.go({ kind: "page", id: "connectors", plugin: draft.via }, cx);
  const actions = edit ? [
    button("cancel", tr("Cancel"), (_e, cx) => { host.edits.delete(id); cx.notify(); }),
    button("save", busy ? tr("Saving…") : tr("Save"), (_e, cx) => host.saveDraft(draft, cx), { primary: true, off: busy || !edit.value().trim() }),
  ] : [
    button("discard", tr("Discard"), (_e, cx) => host.settle(draft, "discard", cx)),
    ...(draft.state === "pending" ? [button("edit", tr("Edit"), (_e, cx) => host.editDraft(draft, cx))] : []),
    // An app that did not send it may have to be connected or signed in to again.
    ...(app && draft.state === "failed" ? [button("connectors", tr("Connectors"), connectors)] : []),
    // Whether it went out is for the person to say: they looked where it was to go.
    ...(app && again ? [button("done", tr("It was sent"), (_e, cx) => host.settle(draft, "done", cx))] : []),
    // Nothing here sends it: the person does, and says so.
    ...(unsent ? [button("copy", tr("Copy"), (_e, cx) => host.copyDraft(draft, cx)), button("done", tr("Mark as sent"), (_e, cx) => host.settle(draft, "done", cx), { primary: true })]
      : [button("send", busy ? tr("Sending…") : again || (app && draft.state === "failed") ? tr("Send again") : tr("Send"), (_e, cx) => host.settle(draft, "send", cx, again ? ["--again"] : []), { primary: true })]),
  ];
  return v_flex().id(`bots-draft-${key}`).flex_none().when(width !== null, (el) => el.w(width)).when(width === null, (el) => el.w_full())
    .rounded(16).bg(card(t)).border_1().border_color(waits ? (bad ? t.blocked : t.input) : edge(t))
    .child(h_flex().px(13).pt(11).gap(10).items_center()
      .child(bot ? avatar(ui, t, bot, waits ? "blocked" : "idle", 22, card(t)) : svg("mods/bots/send.svg").size(15).flex_none().text_color(t.muted))
      .child(div().flex_1().min_w(0).truncate().text_size(13).font_medium().text_color(t.foreground).child(title))
      .child(div().flex_none().max_w(220).truncate().text_size(12).text_color(bad ? t.blocked : t.muted).child(state)))
    .when(Boolean(draft.title), (el) => el.child(div().px(13).pt(6).text_size(13).font_medium().text_color(t.foreground).child(draft.title)))
    .child(edit ? div().mx(9).mt(8).rounded(9).border_1().border_color(t.accent).bg(t.background).child(Textarea.new(edit).w_full().px(8).py(6).text_size(13).line_height("19px").text_color(t.foreground))
      : v_flex().mx(9).mt(8).rounded(9).bg(t.hover).child(host.lines(t, text || tr("Nothing in it")).border_t(0))
        .when(left > 0 || open || draft.part, (el) => el.child(h_flex().px(10).pb(6).child(link(ui, t, `bots-draft-more-${key}`, open ? tr("Show less") : left > 0 ? (left === 1 ? tr("{n} more line", { n: left }) : tr("{n} more lines", { n: left })) : tr("The rest was cut: Edit shows all of it"), (_e, cx) => host.toggle(`draft-${key}`, cx))))))
    .when(Boolean(app) && goes.length > 0 && (waits || draft.state === "sending"), (el) => el.child(v_flex().id(`bots-draft-goes-${key}`).child(note(goes[0]))
      // Every one of them, and while the draft can still be changed, the way to send it without.
      .children(along.map((one) => h_flex().px(13).pt(4).gap(8).items_start()
        .child(div().flex_1().min_w(0).text_size(12).line_height("17px").text_color(t.muted).child(one.says))
        .when(draft.state === "pending" && !edit && !busy, (row) => row.child(link(ui, t, `bots-draft-without-${one.name}-${key}`, tr("Remove"), (_e, cx) => host.withoutDraft(draft, one.name, cx))))))))
    .when(Boolean(draft.warning) && waits, (el) => el.child(note(tr("Look twice: {warning}", { warning: draft.warning }), t.blocked)))
    .when(Boolean(draft.outcome) && draft.state !== "pending", (el) => el.child(note(draft.outcome, bad ? t.blocked : t.muted)))
    .when(Boolean(app) && again, (el) => el.child(note(tr("Nothing sends it again by itself. Look in {app} first: if it is there, say that it was sent; if not, send it again or discard it.", { app }))))
    .when(unsent && waits, (el) => el.child(note(tr("Nothing here can send this yet. Send it yourself, then mark it as sent."))))
    .child(waits ? h_flex().px(9).pt(8).pb(9).gap(6).items_center().justify_end().children(actions) : div().h(11));
}

// A secret in a message

/** The rules that held a message back, out of what the daemon said: `github_token (line 1), password (line 2)`. */
export function heldFor(error) {
  const found = /secret in it: (.+?)\. It was not sent/.exec(String(error ?? ""))?.[1] ?? "";
  return found.split(", ").map((one) => one.replace(/ \(line \d+\)$/, "")).filter(Boolean);
}

/** A name to keep it under, from the rule that found it. */
export const nameFor = (rules) => (rules[0] ?? "secret").replace(/_/g, ".");

const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$/;
/** Whether the vault takes this as a secret's name. */
export const named = (name) => NAME.test(name);
/** Whether the vault has a secret of this name: not all of the places it keeps them tell capitals from small letters. */
export const has = (names, name) => (names ?? []).some((one) => one.toLowerCase() === name.toLowerCase());

/**
 * Puts a value into the vault without passing it to a command: the daemon's program makes an empty file that only the person
 * can read, the value is written there, and the command that names the secret takes it from there and removes the file.
 * `message`: the text is a message, and what the vault gets is the secret in it; the answer's `rest` is the message without it.
 */
export async function handOver(host, name, text, message = false) {
  const { id, path } = await host.botd(["vault", "handoff"]);
  try {
    await host.app.writeTextFile(path, text, "");
    return await host.botd(["vault", "set", name, "--handoff", id, ...(message ? ["--from-message"] : [])]);
  } catch (e) {
    // What was written is not left there.
    await host.botd(["vault", "handoff", "--cancel", id]).catch(() => null);
    throw e;
  }
}

/** A message that was held back for a secret in it: into the vault with that, or out as it is. */
export function heldCard(host, ui, t, held, to) {
  const { div, h_flex, v_flex, svg, Input } = ui, busy = host.doing.has("held"), rules = held.rules.join(", ");
  const name = host.heldName.value().trim(), ok = named(name);
  const button = (id, says, onClick, options = {}) => host.button(t, `bots-held-${id}`, says, onClick, { off: busy, ...options });
  return v_flex().id("bots-held").flex_none().w_full().rounded(20).bg(card(t)).border_1().border_color(t.blocked).shadow_md()
    .child(h_flex().pl(15).pr(11).pt(11).gap(11).items_start()
      .child(svg(I("circle-check")).size(15).mt(2).flex_none().text_color(t.blocked))
      .child(v_flex().flex_1().min_w(0).gap(2)
        .child(div().text_size(13).font_medium().text_color(t.foreground).child(tr("Not sent: this looks like it has a secret in it")))
        .child(div().text_size(12).line_height("17px").text_color(t.muted).child(`${rules ? `${tr("Found: {rules}.", { rules })} ` : ""}${tr("A chat is kept as it is written, and {to} reads all of it. Keep the secret in the vault and the message names it instead, or send it as it is.", { to })}`))))
    .when(held.naming, (el) => el.child(h_flex().px(13).pt(9).gap(8).items_center()
      .child(div().flex_none().text_size(12.5).text_color(t.muted).child(tr("Keep it as")))
      .child(div().flex_1().min_w(0).rounded(9).border_1().border_color(ok || !name ? t.input : t.blocked).bg(t.background).child(Input.new(host.heldName).w_full().h(28).px(8).text_size(13).text_color(t.foreground)))))
    .child(h_flex().px(11).pt(9).pb(11).gap(6).items_center().justify_end()
      .child(button("drop", tr("Dismiss"), (_e, cx) => host.unhold(cx)))
      .child(button("send", tr("Send anyway"), (_e, cx) => host.send(cx, { keep: true })))
      .child(held.naming ? button("store", busy ? tr("Storing…") : tr("Store"), (_e, cx) => host.stash(cx), { primary: true, off: busy || !ok })
        : button("vault", tr("Store in vault…"), (_e, cx) => host.nameHeld(cx), { primary: true })));
}

// The page

const BACKENDS = {
  file: "an encrypted file in Nightherd's folder, with its key beside it",
  keychain: "the macOS keychain", "secret-service": "the desktop's Secret Service", "credential-manager": "the Windows Credential Manager",
  // As the daemon's first half named them.
  secret_service: "the desktop's Secret Service", credential_manager: "the Windows Credential Manager",
};
const ACTIONS = { allow: "Allow", ask: "Ask", deny: "Deny" };
const ACTORS = { person: "You", daemon: "Nightherd" };
const SHOWN = 30;

/** A rule in a line: what it does, to what. */
export function ruleSaid(rule, home = "") {
  const what = [rule.tool, rule.command, rule.path ? tr("in {folder}", { folder: tilde(rule.path, home) }) : ""].filter(Boolean).join(" · ");
  return { title: `${tr(ACTIONS[rule.action] ?? rule.action)} · ${what}`, note: [rule.bot ? tr("Only for @{bot}", { bot: rule.bot }) : tr("For every bot"), rule.note].filter(Boolean).join(" · ") };
}

/** A line of the record: who did what, to whom. */
export function recordSaid(record) {
  const actor = ACTORS[record.actor] ? tr(ACTORS[record.actor]) : record.actor?.replace(/^bot:/, "@").replace(/^task:([^]*)$/, (_all, id) => tr("subagent {id}", { id })) ?? "";
  // The daemon's words for what it was and how it went: those that are known are said in the person's language.
  const kind = tr(String(record.kind) + "#record"), outcome = tr(String(record.outcome ?? "").replace(/_/g, " ") + "#record");
  return { title: record.summary ?? "", note: [actor, `${kind} ${outcome}`.trim(), record.bot ? `@${record.bot}` : ""].filter(Boolean).join(" · "), bad: ["denied", "refused"].includes(record.outcome) };
}

/** Rules for the safety review, the vault and the record: what belongs to no single bot. */
export class SafetyPage {
  constructor(host, ui) {
    this.host = host;
    this.ui = ui;
    this.rules = null; // { rules, path, problem }
    this.vault = null; // { names, backend }
    this.records = null;
    this.errors = {}; // why a part could not be read
    this.old = false; // the daemon that answers knows none of this
    this.limit = SHOWN;
    this.sure = null; // what the next click takes away
    this.form = null; // { action, bot } of a rule to add
    this.adding = false; // a secret
    const { InputState } = ui, field = (placeholder) => {
      const state = InputState.new({ placeholder });
      state.on("change", (_e, cx) => cx.notify());
      return state;
    };
    this.tool = field(tr("Bash, mcp__github__*, or command, edit, read"));
    this.command = field("cargo test*");
    this.path = field("/home/me/project");
    this.note = field(tr("Why (optional)"));
    this.name = field("github.token");
    this.value = field(tr("The secret itself"));
    // Drawn as a password where the toolkit can.
    this.value.set_masked?.(true);
    for (const state of [this.tool, this.command, this.path, this.note]) state.on("submit", (_e, cx) => this.addRule(cx));
    for (const state of [this.name, this.value]) state.on("submit", (_e, cx) => this.store(cx));
  }

  async load() {
    const { host } = this, ask = async (key, args) => {
      try {
        const answer = await host.botd(args);
        delete this.errors[key];
        return answer;
      } catch (e) {
        if (["unknown_op", "usage"].includes(e.code)) this.old = true;
        else if (e.code !== "missing") this.errors[key] = e.message;
        return null;
      }
    };
    this.old = false;
    const [rules, vault, record] = await Promise.all([ask("rules", ["review", "rules"]), ask("vault", ["vault", "list"]), ask("record", ["audit", "--limit", String(this.limit + 1)])]);
    this.rules = rules ?? this.rules;
    this.vault = vault ?? this.vault;
    this.records = record?.records ?? this.records;
  }

  /** Does one thing and reads the page again. */
  act(cx, name, work) {
    this.sure = null;
    this.host.act(cx, name, async (cx) => {
      try { await work(cx); } finally { await this.load(); }
    });
  }

  // Rules

  ready() {
    return Boolean(this.form) && [this.tool, this.command, this.path].some((state) => state.value().trim());
  }

  addRule(cx) {
    if (!this.ready()) return;
    const { action, bot } = this.form, [tool, command, path, note] = [this.tool, this.command, this.path, this.note].map((state) => state.value().trim());
    // Words of the person's own may begin with a dash.
    const args = ["review", "add", action, ...(tool ? [`--tool=${tool}`] : []), ...(command ? [`--command=${command}`] : []), ...(path ? [`--path=${path}`] : []), ...(bot ? [`--bot=${bot}`] : []), ...(note ? [`--note=${note}`] : [])];
    this.act(cx, "rule:add", async () => {
      await this.host.botd(args);
      this.form = null;
      for (const state of [this.tool, this.command, this.path, this.note]) state.set_value("");
    });
  }

  // The vault

  /** A secret goes into the vault through a file of the person's own, and the field is emptied whatever came of it. */
  store(cx) {
    const name = this.name.value().trim(), value = this.value.value();
    if (!named(name) || !value) return;
    this.act(cx, "vault:set", async () => {
      try {
        await handOver(this.host, name, value);
        this.name.set_value("");
        this.adding = false;
      } finally {
        this.value.set_value("");
      }
    });
  }

  // Drawing

  section(t, title, end, ...children) { return this.ui.v_flex().flex_none().w_full().gap(8).child(label(this.ui, t, title, end)).children(children); }

  quiet(t, text, bad = false) { return this.ui.div().px(11).text_size(12).line_height("18px").text_color(bad ? t.blocked : t.muted).child(text); }

  /** A button that has to be pressed twice. `says` is in the person's language already. */
  careful(t, id, says, work) {
    const { host } = this;
    return this.sure === id ? host.button(t, `bots-sure-${id}`, tr("Really {what}?", { what: says.toLowerCase() }), (_e, cx) => this.act(cx, id, work), { off: host.doing.has(id) })
      : host.button(t, `bots-${id}`, says, (_e, cx) => { this.sure = id; cx.notify(); });
  }

  field(t, state) { return this.ui.Input.new(state).w_full().h(28).text_size(13).text_color(t.foreground); }

  ruleForm(t) {
    const { h_flex } = this.ui, { host, form } = this, adding = host.doing.has("rule:add");
    const row = (name, ...values) => line(this.ui, t, name, ...values), says = (text) => under(this.ui, t, text);
    const pick = (key, value, text) => host.chip(t, `bots-rule-${key}-${value ?? "any"}`, text, (_e, cx) => { form[key] = value; cx.notify(); }, form[key] === value);
    return plate(this.ui, t).id("bots-rule-form")
      .child(row(tr("It should"), ...Object.entries(ACTIONS).map(([key, name]) => pick("action", key, tr(name)))))
      .child(says({ allow: tr("Let it through without a question. Not what always waits for you: deleting, sending, publishing, buying, sharing, Nightherd's own files."), ask: tr("Always ask you, also when the review would let it through."), deny: tr("Refuse it, and tell the bot not to try another way.") }[form.action]))
      .child(row(tr("Tool"), this.field(t, this.tool)))
      .child(row(tr("Command"), this.field(t, this.command)))
      .child(says(tr("* stands for anything. To allow, every part of a command line has to fit.")))
      .child(row(tr("Folder"), this.field(t, this.path)))
      .child(says(tr("Where the command runs, or where the files are. A rule needs a tool, a command or a folder.")))
      .child(row(tr("For"), pick("bot", null, tr("Every bot")), ...host.bots.map((bot) => pick("bot", bot.id, bot.name))))
      .child(row(tr("Note"), this.field(t, this.note)))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-rule-cancel", tr("Cancel"), (_e, cx) => { this.form = null; cx.notify(); }))
        .child(host.button(t, "bots-rule-add", adding ? tr("Adding…") : tr("Add rule"), (_e, cx) => this.addRule(cx), { primary: true, off: adding || !this.ready() })));
  }

  rulesView(t) {
    const { host } = this, { rules = [], problem } = this.rules ?? {}, user = host.app.home();
    const make = this.form ? [] : [link(this.ui, t, "bots-rule-new", tr("New rule"), (_e, cx) => { this.form = { action: "ask", bot: null }; this.tool.focus(); cx.notify(); })];
    const row = (rule) => {
      const { title, note } = ruleSaid(rule, user);
      return entry(this.ui, t, `bots-rule-${rule.id}`, {
        icon: I(rule.action === "allow" ? "check" : rule.action === "deny" ? "x" : "circle-check"), color: rule.action === "deny" ? t.blocked : t.muted, title, note,
        end: [this.careful(t, `rule-remove-${rule.id}`, tr("Remove"), () => host.botd(["review", "remove", rule.id]))],
      });
    };
    return this.section(t, tr("Review rules"), make,
      this.quiet(t, tr("What a bot is about to do is looked at by a safety review. Your rules come before it: first those that refuse, then those that ask, then those that allow.")),
      ...(problem ? [this.quiet(t, `${problem} ${tr("Until that is mended, everything a bot is about to do waits for you.")}`, true)] : []),
      ...(this.errors.rules ? [this.quiet(t, tr("Couldn't load the rules: {error}", { error: this.errors.rules }), true)] : []),
      ...(this.form ? [this.ruleForm(t)] : []),
      ...(rules.length ? [plate(this.ui, t).children(rules.map(row))] : this.rules && !this.form ? [this.quiet(t, tr("No rules yet: the review decides by itself."))] : []));
  }

  vaultView(t) {
    const { h_flex } = this.ui, { host } = this, { names = [], backend } = this.vault ?? {}, storing = host.doing.has("vault:set");
    const name = this.name.value().trim(), ok = named(name), taken = ok && has(names, name), row = (title, ...values) => line(this.ui, t, title, ...values);
    const make = this.adding ? [] : [link(this.ui, t, "bots-vault-new", tr("Add a secret"), (_e, cx) => { this.adding = true; this.name.focus(); cx.notify(); })];
    const form = plate(this.ui, t).id("bots-vault-form")
      .child(row(tr("Name"), this.field(t, this.name)))
      .child(under(this.ui, t, name && !ok ? tr("Letters, digits, '.', '-' and '_', beginning with a letter or digit.") : taken ? tr("There is a secret called {name} already. Storing this replaces it.", { name }) : tr("What it is called, such as github.token. Bots and the record know it by this name."), Boolean(name) && !ok))
      .child(row(tr("Value"), this.field(t, this.value)))
      .child(under(this.ui, t, tr("It goes to the vault through a file that only you can read, never as part of a command. Nothing shows it again.")))
      .child(h_flex().px(14).pb(13).gap(8).justify_end()
        .child(host.button(t, "bots-vault-cancel", tr("Cancel"), (_e, cx) => { this.adding = false; this.value.set_value(""); cx.notify(); }))
        .child(host.button(t, "bots-vault-store", storing ? tr("Storing…") : taken ? tr("Replace") : tr("Store"), (_e, cx) => this.store(cx), { primary: true, off: storing || !ok || !this.value.value() })));
    const one = (secret) => entry(this.ui, t, `bots-secret-${secret}`, {
      icon: I("pin"), title: secret, end: [this.careful(t, `vault-delete-${secret}`, tr("Delete"), () => host.botd(["vault", "delete", secret]))],
    });
    return this.section(t, tr("Vault"), make,
      ...(backend ? [this.quiet(t, tr("Secrets are kept in {where}. Only their names show here.", { where: tr(BACKENDS[backend] ?? backend) }))] : []),
      this.quiet(t, tr("Bots are started without them and are kept from reading them with their file tools. That is no wall: bots run as you, and a program that runs as you can read what you can.")),
      ...(this.errors.vault ? [this.quiet(t, tr("Couldn't open the vault: {error}", { error: this.errors.vault }), true)] : []),
      ...(this.adding ? [form] : []),
      ...(names.length ? [plate(this.ui, t).children(names.map(one))] : this.vault && !this.adding ? [this.quiet(t, tr("No secrets yet."))] : []));
  }

  recordView(t) {
    const { div, h_flex } = this.ui, all = this.records ?? [], shown = all.slice(0, this.limit);
    const older = (_e, cx) => { this.limit += 50; cx.spawn(async (cx) => { await this.load(); cx.notify(); }); };
    const row = (record, i) => {
      const { title, note, bad } = recordSaid(record);
      return entry(this.ui, t, `bots-record-${i}`, { icon: I(bad ? "x" : "file-text"), color: bad ? t.blocked : t.muted, title, note, tip: title, end: [div().flex_none().text_size(12).text_color(t.muted).child(ago(record.at))] });
    };
    return this.section(t, tr("Record"), [],
      this.quiet(t, tr("What was decided, changed and refused, the latest first: approvals, what the review said, permissions, routines, secrets by name, drafts. Never a secret's value.")),
      ...(this.errors.record ? [this.quiet(t, tr("Couldn't load the record: {error}", { error: this.errors.record }), true)] : []),
      ...(shown.length ? [plate(this.ui, t).children(shown.map(row))] : this.records ? [this.quiet(t, tr("Nothing on record yet."))] : []),
      ...(all.length > this.limit ? [h_flex().justify_center().child(link(this.ui, t, "bots-record-more", tr("Show older"), older))] : []));
  }

  view(t) {
    const { v_flex } = this.ui, { host } = this, strip = host.strip(t, "bots-safety-trouble");
    const column = v_flex().flex_none().w_full().max_w(WIDE).gap(26).pt(18).children(strip ? [strip] : []);
    const loading = !this.rules && !this.vault && !this.records && !Object.keys(this.errors).length;
    const body = this.old ? column.child(this.quiet(t, tr("The daemon that runs is from before there were review rules, a vault and a record. Start it again to use them.")))
      : loading ? column.child(this.quiet(t, host.daemon.state === "missing" ? tr("nightherd-botd is not installed.") : tr("Loading…")))
        : column.child(this.rulesView(t)).child(this.vaultView(t)).child(this.recordView(t));
    return v_flex().id("bots-safety").flex_1().min_h(0).overflow_y_scroll().items_center().px(24).pb(40).child(body);
  }
}
