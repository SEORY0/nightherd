// A bot's conversation as the daemon's timeline has it, and what the events
// that follow it change about it: texts as they are written, tools, what waits
// to be allowed, and how each turn ended. No UI and no calls here.

import { handoverOf } from "./browser.js";
import { tr } from "./i18n.js";
import { fromAnswer, fromChannel, fromRoutine, fromTask } from "./transcript.js";

/** The run and the number of a cursor: events of the same run are told apart by the number. */
function placeOf(cursor) {
  const text = String(cursor ?? ""), cut = text.lastIndexOf("-");
  return cut < 0 ? { run: "", n: 0 } : { run: text.slice(0, cut), n: Number(text.slice(cut + 1)) || 0 };
}

/** Whether an entry is something said to the person, which they may not have seen yet. As the daemon counts it. */
export function said(conv, entry) {
  const { body } = entry, own = entry.author === conv && body?.to === undefined;
  // In a bot's chat also what is shown there for somebody else: what a subagent or another bot asks, and what came of a job that was handed over.
  const asked = entry.author !== "user" && ["choice", "approval"].includes(entry.kind), handed = body?.source === "handoff" || (body?.hand_off === true && body?.source === "answer");
  const theirs = conv.startsWith("room:") ? entry.author !== "user" : own || asked || handed;
  return theirs && ["text", "attachment", "card", "choice", "approval", "draft"].includes(entry.kind);
}

/** Which turn can be gone on with after this entry: one that failed or was cut off, until something else is said, by the person or by the bot in a later turn. */
function goesOn(line, entry) {
  if (entry.kind === "system" && entry.body?.type === "turn") {
    const { outcome, continued } = entry.body;
    line.goesOn = ["failed", "disconnected"].includes(outcome) && !continued ? { turn: entry.id, outcome } : null;
  } else if (entry.author === "user") line.goesOn = null;
  else if (line.goesOn) {
    // A message to the bot only waits for a turn. An answer that names no turn is not this one's.
    const of = line.ids.get(line.goesOn.turn)?.turn ?? null, turn = entry.turn ?? null, waits = entry.body?.delivery !== undefined;
    const answer = entry.kind === "text" && entry.author !== "system" && entry.body?.to === undefined;
    if (turn !== of && !waits && (turn !== null || answer)) line.goesOn = null;
  }
}

function put(line, entry) {
  const at = line.ids.get(entry.id);
  if (at) Object.assign(at, entry);
  else {
    line.ids.set(entry.id, entry);
    // Events come in order; a page of older ones goes before.
    let place = line.entries.length;
    while (place > 0 && line.entries[place - 1].seq > entry.seq) place--;
    line.entries.splice(place, 0, entry);
  }
  // A text that is written to its end is no longer being written.
  const part = entry.body?.part;
  if (part !== undefined) line.live.parts = line.live.parts.filter((one) => one.part !== part);
}

/** What `timeline <conv>` answers, to be followed from its cursor. */
export function opened(answer) {
  const line = {
    conv: answer.conv, entries: [], ids: new Map(), more: Boolean(answer.more), cursor: answer.cursor ?? null,
    live: { status: null, turn: null, started_at: null, stopping: false, ...answer.live, parts: [...(answer.live?.parts ?? [])] },
    seen: answer.seen ?? 0, last: answer.last ?? 0, goesOn: answer.continue ?? null,
  };
  for (const entry of answer.entries ?? []) put(line, entry);
  return line;
}

/** Puts a page of older entries before what is there. */
export function earlier(line, answer) {
  for (const entry of answer.entries ?? []) if (!line.ids.has(entry.id)) put(line, entry);
  line.more = Boolean(answer.more);
}

/** Takes one event into the conversation. False for one of another conversation, or from before the page was read. */
export function apply(line, event) {
  if (event.conv !== line.conv) return false;
  const [was, now] = [placeOf(line.cursor), placeOf(event.cursor)];
  if (was.run === now.run && now.n <= was.n) return false;
  const { live } = line;
  switch (event.type) {
    case "entry": {
      const { entry } = event;
      put(line, entry);
      if (said(line.conv, entry)) line.last = Math.max(line.last, entry.seq);
      goesOn(line, entry);
      return true;
    }
    case "update": {
      const entry = line.ids.get(event.id);
      if (!entry) return false;
      entry.body = { ...entry.body, ...event.body };
      entry.updated_at = event.at;
      if (event.body?.continued && line.goesOn?.turn === entry.id) line.goesOn = null;
      return true;
    }
    // What changes an entry that is there: the person edited or deleted a message, somebody reacted, a bot changed its card.
    case "edited":
    case "deleted":
    case "reaction_added":
    case "reaction_removed":
    case "card_updated": {
      const entry = line.ids.get(event.id);
      if (!entry) return false;
      entry.body = { ...entry.body, ...event.body };
      // What was deleted says nothing any more.
      if (entry.body.deleted) for (const name of GONE) delete entry.body[name];
      entry.updated_at = event.at;
      return true;
    }
    case "delta": {
      // What is an entry by now was written to its end.
      if (line.entries.some((one) => one.turn === event.turn && one.body?.part === event.part)) return false;
      if (live.turn !== event.turn) Object.assign(live, { turn: event.turn, started_at: event.at, parts: [] });
      const part = live.parts.find((one) => one.part === event.part);
      if (part) part.text += event.text;
      else live.parts.push({ part: event.part, text: event.text });
      return true;
    }
    case "status": {
      const { cursor: _c, conv: _v, type: _t, at: _a, ...status } = event;
      live.status = status;
      return true;
    }
    case "turn_started":
      Object.assign(live, { turn: event.turn, started_at: event.at, parts: [] });
      // The bot is at something else: the turn that broke is not gone on with.
      if (line.goesOn && line.ids.get(line.goesOn.turn)?.turn !== event.turn) line.goesOn = null;
      return true;
    case "turn_ended":
      Object.assign(live, { turn: null, started_at: null, parts: [] });
      return true;
    case "stopping":
      live.stopping = true;
      return true;
    case "stopped":
      live.stopping = false;
      return true;
    case "seen":
      line.seen = Math.max(line.seen, event.seq ?? 0);
      return true;
    default:
      return false;
  }
}

/** What a deleted entry no longer has. */
const GONE = ["text", "attachments", "card"];
/** The daemon's tools whose doing is in the chat itself: a line for one that went well would say it twice. */
const SHOWN = ["say", "attach", "card", "react"];

/** Whether a tool's line is left out: one of those above, of the daemon's and not a harness's own of that name, unless it failed. */
export const quiet = (body) => body?.status !== "failed" && (body?.via === "daemon" || /^mcp__(night)?herdr__/.test(body?.name ?? "")) && SHOWN.includes(toolName(body.name));

/**
 * What an entry carries beside its words: its files, who reacted with what, and whether the person changed it.
 * `entry` is what a reaction, an edit or a deletion names. Only what somebody said or showed takes a reaction.
 */
export function carried(entry) {
  const body = entry.body ?? {}, deleted = Boolean(body.deleted);
  return {
    entry: entry.id, files: deleted ? [] : body.attachments ?? [], reactions: deleted ? [] : body.reactions ?? [], edited: Boolean(body.edited) && !deleted, deleted,
    reacts: !deleted && ["text", "attachment", "card"].includes(entry.kind),
  };
}

/** A tool by its own name: one that comes over MCP is `mcp__<server>__<name>` to its harness. */
export const toolName = (name) => String(name || tr("A tool")).replace(/^mcp__.+?__(?=.)/, "");

/** What a message to the bot is in the chat: the same as an item of its log. */
function told(entry, bot, base) {
  const { body } = entry, kind = body.source ?? "message", from = body.from ?? "user";
  // A room's message has only what was said there. The others are read out of what the bot was told.
  // So does the result of a job that was handed over: it is the other bot's own words, whatever they look like.
  const handed = Boolean(body.hand_off) && kind === "answer";
  const message = { kind, text: body.text ?? "" }, inner = body.room || handed ? null : fromTask(message) ?? fromAnswer(message) ?? fromRoutine(message) ?? fromChannel(message);
  return {
    ...base, ...carried(entry),
    // The person changes and takes back only what they wrote themselves, to this bot.
    own: entry.author === "user" && kind === "message" && !body.deleted,
    kind, from, to: bot, room: body.room ?? null, title: inner?.title, task: inner?.task ?? null, text: inner?.text ?? body.text ?? "", coding: Boolean(inner?.coding), cloud: inner?.cloud, outgoing: false,
    // The result of a job the bot handed over is the person's to read: that the bot is not given it is no fault.
    handOff: Boolean(body.hand_off), failed: handed && Boolean(body.failed), state: handed ? null : body.delivery ?? null, error: handed ? null : body.error ?? null, steered: body.steered ?? null, continues: Boolean(body.continues),
  };
}

/** The subagent that asks, as an entry names it: `{ id, title }`, or null. */
const asker = (one) => (one && typeof one === "object" && one.id ? { id: String(one.id), title: String(one.title ?? "") } : null);

/** A job's card as the daemon keeps it in the chat of its bot (`job-<id>`). */
function jobOf(entry, body) {
  return {
    id: body.task ?? entry.replace(/^job-/, ""), title: body.title ?? "", harness: body.harness ?? "", driver: body.driver ?? "terminal", coding: Boolean(body.coding), cloud: Boolean(body.cloud),
    state: body.state ?? "starting", progress: body.progress ?? "", report: body.report ?? "", error: body.error ?? "", cut: Boolean(body.report_clipped), terminal: body.terminal ?? null,
    // Where the work it belongs to began, and the piece of work that it stops with.
    origin: body.origin_conv ?? null, tree: body.work_tree ?? null,
  };
}

/** One entry as the chat draws it; null for what it does not show. */
function itemOf(line, entry, bot) {
  const { id, at, kind } = entry, body = entry.body ?? {};
  const base = { id, key: body.client_id ?? null, at, room: null, coding: false, steps: [], state: null, error: null };
  if (kind === "tool" && quiet(body)) return null;
  if (kind === "tool") return { ...base, tool: { id, at, name: toolName(body.name), status: body.status ?? "running", input: body.input, output: body.output, ms: body.duration_ms, cut: { input: Boolean(body.input_clipped), output: Boolean(body.output_clipped) }, daemon: body.via === "daemon" } };
  // `raw` is the tool as its harness names it, which a rule is made of; `review` says why the daemon passed it on to the person.
  if (kind === "approval") return { ...base, approval: { id, tool: body.tool ? toolName(body.tool) : tr("a tool"), raw: body.tool ?? "", args: body.args, reason: body.reason ?? "", review: body.review ?? null, state: body.state ?? "pending", because: body.denied_because ?? "", cut: Boolean(body.args_clipped), subagent: asker(body.subagent) } };
  // What the bot prepared for the person to send: the entry follows the draft.
  if (kind === "draft") return { ...base, draft: { ...body, id } };
  if (kind === "choice") {
    const picked = body.state === "answered" ? body.picked ?? [] : body.state === "skipped" ? [] : null;
    return {
      ...base, kind: "choice", from: body.asker?.id ?? bot, to: "user", text: body.question ?? "", outgoing: true, state: body.delivery ?? null, error: body.error ?? null,
      // The id is the question's, which an answer names: its entry is `m-<id>`.
      choice: { id: id.replace(/^m-/, ""), options: body.options ?? [], several: Boolean(body.several), outside: Boolean(body.outside), picked, over: body.state === "closed",
        // Asked by another bot that works for this one, and where else the person sees it.
        asker: body.asker ?? null, shownIn: body.relayed_to ?? null,
        // Asked by a subagent of this bot, which gets the answer.
        subagent: asker(body.subagent) },
    };
  }
  if (kind === "system") {
    if (body.type === "turn") {
      // A turn that ended as it should says nothing more.
      if (body.outcome === "completed") return null;
      return { ...base, ended: { outcome: body.outcome, error: body.error ?? "", continued: Boolean(body.continued), goesOn: line.goesOn?.turn === id } };
    }
    // A job that the bot handed to a subagent or to the coding agent: one card that follows it from its start to its report.
    if (body.type === "job") return { ...base, job: jobOf(id, body) };
    // A routine that the bot made where the person asked for it: one card that follows it, with what can be done about it (`routine-<id>`).
    if (body.type === "routine" && typeof body.routine === "string") return { ...base, routine: body };
    if (body.type === "notice") return { ...base, kind: "notice", from: bot, to: "user", text: body.text ?? "", outgoing: true };
    return { ...told(entry, bot, base), from: "herdr" };
  }
  // A file the bot put into the chat, with a line below it, and a card: both are the bot's own, as what it says.
  if (kind === "attachment") return { ...base, ...carried(entry), kind: "reply", from: bot, to: "user", text: body.text ?? "", outgoing: true };
  // One that asks the person to connect an app says which, and whether that is done.
  // One that hands the bot's browser over to the person shows the page, and takes what they do there (`browser_handover`).
  if (kind === "card") return { ...base, ...carried(entry), kind: "reply", from: bot, to: "user", text: "", outgoing: true, rich: body.card ?? {}, ...(body.connect ? { connect: body.connect } : {}), ...(handoverOf(body.browser_handover) ? { handover: handoverOf(body.browser_handover) } : {}) };
  if (kind !== "text") return null;
  // What the bot said last in a room's turn is the room's, and shows there.
  if (body.in_room) return null;
  if ("delivery" in body) return told(entry, bot, base);
  // What came of a job that another bot handed on: it shows here, where the work began.
  if (body.source === "handoff") return { ...base, ...carried(entry), kind: "handoff", from: body.from ?? entry.author?.replace(/^bot:/, "") ?? bot, to: "user", text: body.text ?? "", outgoing: true, handed: { by: body.by ?? null, job: body.job ?? "", failed: Boolean(body.failed) } };
  if (body.to) return { ...base, kind: body.source ?? "dm", from: bot, to: body.to, text: body.text ?? "", outgoing: true, handOff: Boolean(body.hand_off) };
  // What the bot said to the person: a text of its session, or an answer that came another way.
  return { ...base, ...carried(entry), kind: "reply", from: bot, to: "user", text: body.text ?? "", outgoing: true, state: body.failed ? "failed" : null, screen: Boolean(body.screen), partial: Boolean(body.partial), via: body.via ?? null };
}

/** The conversation as the chat draws it, oldest first: tools that follow each other are one item, and what is being written comes last. */
export function shown(line, bot) {
  const list = [];
  for (const entry of line.entries) {
    const item = itemOf(line, entry, bot);
    if (!item) continue;
    // How a job ended is on its card: that the bot was told is a line, and not the report once more.
    if (item.kind === "task" && item.task && line.ids.has(`job-${item.task}`)) item.carded = true;
    const before = list.at(-1);
    if (item.tool && before?.tools) before.tools.push(item.tool);
    else list.push(item.tool ? { id: `tools-${item.id}`, key: null, at: item.at, steps: [], tools: [item.tool] } : item);
  }
  const at = line.entries.at(-1)?.at ?? line.live.started_at;
  for (const { part, text } of line.live.turn ? line.live.parts : []) {
    if (text.trim()) list.push({ id: `w-${line.live.turn}-${part}`, key: null, at, room: null, coding: false, steps: [], kind: "reply", from: bot, to: "user", text, outgoing: true, state: null, error: null, writing: true });
  }
  return list;
}

/**
 * A room's messages with what only its timeline has: who reacted to each, and what a bot showed there in its turn
 * (a file, a card, a word in between), which is no message of the room. Without a timeline they are as they were.
 */
export function inRoom(messages, entries) {
  if (!entries) return messages;
  const byId = new Map(entries.map((entry) => [entry.id, entry]));
  const list = messages.map((message) => {
    const entry = byId.get(`m-${message.message_id}`);
    return entry ? { ...message, entry: entry.id, reactions: entry.body?.reactions ?? [], mentions_user: Boolean(entry.body?.mentions_user) } : message;
  });
  // Nothing from before the page of messages that is shown.
  const from = Date.parse(messages[0]?.created_at ?? ""), page = messages.length ? from : -Infinity;
  const shown = entries.filter((entry) => !entry.id.startsWith("m-") && ["text", "attachment", "card"].includes(entry.kind) && entry.author?.startsWith("bot:") && !(Date.parse(entry.at) < page))
    .map((entry) => ({
      message_id: entry.id, entry: entry.id, created_at: entry.at, from: entry.author.slice(4), text: entry.body?.text ?? "", attachments: entry.body?.attachments ?? [],
      card: entry.kind === "card" ? entry.body?.card ?? {} : undefined, reactions: entry.body?.reactions ?? [], targets: [], hop: 0, shown: true,
    }));
  // The card of a routine that a bot made there is the daemon's, and follows the routine.
  const routines = entries.filter((entry) => entry.kind === "system" && entry.body?.type === "routine" && typeof entry.body.routine === "string" && !(Date.parse(entry.at) < page))
    .map((entry) => ({ message_id: entry.id, created_at: entry.at, from: entry.body.bot ?? "", text: "", routine: entry.body, targets: [], hop: 0, shown: true }));
  shown.push(...routines);
  const time = (one) => Date.parse(one.created_at) || 0;
  return [...list, ...shown].map((one, i) => ({ one, i })).sort((a, b) => time(a.one) - time(b.one) || a.i - b.i).map(({ one }) => one);
}

/** Who reacted with an emoji, in words: the person first. */
export function reactors(by, name) {
  const you = tr("You"), who = (by ?? []).map((one) => (one === "user" ? you : name(String(one).replace(/^bot:/, ""))));
  return who.sort((a, b) => Number(b === you) - Number(a === you)).join(", ");
}

/** How long something took, in few letters. */
export function took(ms) {
  if (!Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return tr("{n} ms", { n: Math.round(ms) });
  const s = ms / 1000;
  if (s < 10) return tr("{n} s", { n: s.toFixed(1) });
  if (s < 60) return tr("{n} s", { n: Math.round(s) });
  return tr("{m} min {s} s", { m: Math.floor(s / 60), s: Math.round(s % 60) });
}

/** How a tool went, beside its name. */
export function toolSays({ status, ms }) {
  const time = took(ms);
  if (status === "running") return tr("Running…");
  if (status === "failed") return time ? `${tr("Failed")} · ${time}` : tr("Failed");
  return time || tr("Done");
}

const GIST = ["command", "cmd", "file_path", "path", "pattern", "query", "url", "prompt", "description", "question", "text"];

/** What a tool was called with, on one line: the argument that says most, else all of them. */
export function gist(input) {
  if (input === null || input === undefined) return "";
  const named = typeof input === "object" && !Array.isArray(input) ? GIST.map((name) => input[name]).find((value) => typeof value === "string" && value.trim()) : null;
  const text = typeof input === "string" ? input : named ?? JSON.stringify(input);
  const line = text.trim().split("\n")[0].trim();
  return line.length > 120 ? `${line.slice(0, 120).trimEnd()}…` : line;
}

/** A value to read: a text as it is, anything else as JSON over several lines. */
export const pretty = (value) => (value === null || value === undefined ? "" : typeof value === "string" ? value : JSON.stringify(value, null, 2));

/** The first lines of a text, and how many were left out. */
export function head(text, most = 40) {
  const lines = String(text ?? "").replace(/\s+$/, "").split("\n");
  return lines.length > most ? { text: lines.slice(0, most).join("\n"), left: lines.length - most } : { text: lines.join("\n"), left: 0 };
}

/** Several tools in few words: how many, and how they went. */
export function toolsSay(tools) {
  const running = tools.filter((one) => one.status === "running").length, failed = tools.filter((one) => one.status === "failed").length;
  const time = took(tools.reduce((sum, one) => sum + (one.ms ?? 0), 0));
  return [tr("{n} tools", { n: tools.length }), running ? tr("{n} running", { n: running }) : time, failed ? tr("{n} failed", { n: failed }) : ""].filter(Boolean).join(" · ");
}

const ENDED = {
  interrupted_by_user: "Stopped",
  redirected: "Stopped for your next message",
  failed: "The turn failed",
  disconnected: "Cut off: its program or the daemon ended before the turn was over",
};

/** How a turn ended that did not end as it should, in the chat's words; `bad` where it was not the person's doing. */
export function endSaid({ outcome, error, continued }) {
  const bad = ["failed", "disconnected"].includes(outcome);
  const text = `${ENDED[outcome] ? tr(ENDED[outcome]) : tr("Ended: {outcome}", { outcome })}${error ? `: ${error}` : ""}`;
  return { text: continued ? `${text} · ${tr("you asked it to go on")}` : text, bad };
}

/** How a message of the person's went into work that was under way. */
export const steeredSaid = (how) => (how === "steered" ? tr("Went into the work under way") : how === "redirected" ? tr("Redirected the work: what it was at was stopped for this") : null);

const JOB_STATES = { starting: "Starting", running: "Working", blocked: "Needs you", done: "Done", failed: "Failed", stopped: "Stopped" };
const DRIVERS = { structured: "without a terminal", acp: "without a terminal, over ACP", terminal: "in a terminal" };

/**
 * A job's card in words: whose work it is and how it runs, where it stands, and the line below that while it is under way.
 * `name` is what the window calls its program. `open`: it is not over; `bad`: it failed.
 */
export function jobSaid(job, name = job.harness) {
  const open = ["starting", "running", "blocked"].includes(job.state);
  const who = job.cloud ? tr("Claude in the cloud") : job.coding ? tr("Coding agent") : tr("Subagent");
  // What is done in the cloud runs on no program here.
  const how = job.cloud ? "" : [name, tr(DRIVERS[job.driver] ?? job.driver)].filter(Boolean).join(" ");
  return { who, how, state: tr(JOB_STATES[job.state] ?? job.state), open, bad: job.state === "failed", waits: job.state === "blocked", line: open ? job.progress : "" };
}

/** What a bot in a terminal says of its work, beside the way to watch it. */
export function progressSaid(status) {
  const { title, msg, progress } = status ?? {};
  return [title, msg, Number.isFinite(progress) ? `${progress}%` : null].filter(Boolean).join(" · ");
}
