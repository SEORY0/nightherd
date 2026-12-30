// What the daemon's records mean for the screen. No UI and no calls here.

import { tr } from "./i18n.js";

const FENCE = /^\s*(`{3,}|~{3,})\s*(.*)$/;
const TOOL = /^tool(?:[-_ ]?(?:call|use|result))?(?:[:\s]+(.*))?$/i;

/** Splits a message into Markdown and tool calls: { tool: null | name, text }.
 *  A tool call is a fenced block whose info says so: ```tool bash, ```tool_result: bash. */
export function segments(text) {
  const parts = [];
  let prose = [], tool = null, fence = null;
  const flush = () => {
    if (prose.join("").trim()) parts.push({ tool: null, text: prose.join("\n").trim() });
    prose = [];
  };
  for (const line of String(text ?? "").split("\n")) {
    const mark = line.match(FENCE);
    if (fence) {
      const closes = mark && mark[1][0] === fence[0] && mark[1].length >= fence.length && !mark[2].trim();
      if (tool) {
        if (closes) { parts.push({ tool: tool.name, text: tool.lines.join("\n") }); tool = null; }
        else tool.lines.push(line);
      } else prose.push(line);
      if (closes) fence = null;
      continue;
    }
    if (mark) {
      fence = mark[1];
      const info = mark[2].trim(), named = info.match(TOOL);
      if (named) {
        flush();
        tool = { name: named[1]?.trim() || info, lines: [] };
        continue;
      }
    }
    prose.push(line);
  }
  // Never closed: still a tool call.
  if (tool) parts.push({ tool: tool.name, text: tool.lines.join("\n") });
  flush();
  return parts;
}

/** The room and the plain text of a message a room sent a bot, whose own text
 *  carries the whole context; null for other messages. */
export function fromRoom(message) {
  if (message.kind !== "room") return null;
  const room = message.client_id?.match(/^room:([^:]+):msg:/)?.[1] ?? null;
  let text = message.text ?? "";
  try {
    text = JSON.parse(text.slice(text.indexOf("```json\n") + 8, text.lastIndexOf("\n```"))).message.text ?? text;
  } catch {}
  return { room, text };
}

/** Where the work of a job from the cloud is, once that is over; null before, and for other jobs. */
export const workedOn = (cloud) => (cloud?.branch ? tr("Its work is on GitHub, in the branch {branch}.", { branch: cloud.branch }) : null);

/** A subagent's end as the bot was told it: what it is about and what came of it; null for other messages. */
export function fromTask(message) {
  if (message.kind !== "task") return null;
  const text = message.text ?? "";
  try {
    const end = JSON.parse(text.slice(text.indexOf("```json\n") + 8, text.lastIndexOf("\n```")));
    const how = end.state === "done" ? "" : `**${end.state === "stopped" ? tr("Stopped") : tr("Failed")}**${end.error ? `: ${end.error}` : ""}`;
    return { title: end.title ?? "", task: end.id ?? null, text: [how, end.report, workedOn(end.cloud)].filter(Boolean).join("\n\n") || text, coding: /^\[(?:nightherd|herdr subagent)\] The coding agent/.test(text), cloud: end.cloud };
  } catch {
    return { title: "", text };
  }
}

/** What came of a question to another bot: what was asked, and the answer or why there is none; null for other messages. */
export function fromAnswer(message) {
  if (message.kind !== "answer") return null;
  const text = message.text ?? "";
  try {
    const { asked, answer, error } = JSON.parse(text.slice(text.indexOf("```json\n") + 8, text.lastIndexOf("\n```")));
    return { title: asked ?? "", text: answer ?? `**${tr("No answer")}**${error ? `: ${error}` : ""}` };
  } catch {
    return { title: "", text };
  }
}

/** A routine's message as the bot got it: its name and what it is to do; null for other messages.
 *  The daemon's own words stand around what the routine says; a log from before Nightherd's name has them the older way. */
export function fromRoutine(message) {
  if (message.kind !== "routine") return null;
  const text = message.text ?? "";
  try {
    const head = text.split("\n")[0];
    if (head.startsWith("# Routine run: ")) {
      const start = text.indexOf("\n## What to do\n");
      if (start < 0) throw new Error("no job");
      // What follows the job is the daemon's and comes last, so the last such heading is its own, whatever the job says.
      const ends = ["\n\n## What led to this run", "\n\n## How to run it\n"].map((mark) => text.lastIndexOf(mark)).filter((at) => at > start);
      return { title: JSON.parse(head.slice("# Routine run: ".length)), text: text.slice(start + "\n## What to do\n".length, ends.length ? Math.min(...ends) : undefined) };
    }
    const [, ...body] = text.split("\n\n");
    const facts = body.findIndex((part) => part.startsWith("What led to this run is information"));
    return { title: JSON.parse(head.slice("[herdr routine] ".length)), text: body.slice(0, facts < 0 ? undefined : facts).join("\n\n") };
  } catch {
    return { title: "", text };
  }
}

/** A message from a channel: who wrote it, where, and only what they wrote; null for other messages. */
export function fromChannel(message) {
  if (message.kind !== "channel") return null;
  const text = message.text ?? "";
  try {
    // The first block: what they wrote cannot end it, for it is JSON.
    const start = text.indexOf("```json\n") + 8, said = JSON.parse(text.slice(start, text.indexOf("\n```", start)));
    return { title: said.channel ?? "", text: said.text ?? text };
  } catch {
    return { title: "", text };
  }
}

/** Whether a bot runs without a terminal: the daemon keeps a session with its harness, and says what that is at. */
export const structured = (bot) => ["structured", "acp"].includes(bot?.driver);

/** What a bot without a terminal is at, in the words of the lists. A session that was closed, or is not open yet, opens with the next message: the bot is there. */
export function sessionWord(session) {
  const { status } = session ?? {};
  return ["working", "blocked", "error"].includes(status) ? status : "idle";
}

/** Whether a new bot on this harness runs without a terminal unless the person says otherwise: where that was tried with a real account. */
export const runsApart = (harness) => Boolean(harness?.structured) && harness.verified === "live";

/** How a stop went, as the daemon answers it: `bad` unless it confirms that all of it has stopped, and then what remains is said. */
export function stopSaid(report) {
  const count = (n, said) => (n > 0 ? said(n) : null);
  const parts = [count(report?.turns, (n) => (n === 1 ? tr("1 turn") : tr("{n} turns", { n }))), count(report?.tasks, (n) => (n === 1 ? tr("1 job") : tr("{n} jobs", { n }))),
    count(report?.runs, (n) => (n === 1 ? tr("1 routine run") : tr("{n} routine runs", { n }))), count(report?.messages, (n) => (n === 1 ? tr("1 waiting message") : tr("{n} waiting messages", { n })))].filter(Boolean);
  const done = parts.length ? tr("Stopped: {what}.", { what: parts.join(", ") }) : tr("Nothing was running.");
  const left = (report?.remaining ?? []).map((one) => {
    const what = one.kind === "turn" ? tr("the turn of @{bot}", { bot: one.bot }) : `${one.kind === "cloud_task" ? tr("the job in the cloud") : tr("the job")} ${one.title || one.id || ""}`.trimEnd();
    return one.why ? `${what} (${one.why})` : what;
  });
  if (report?.stopped === true && !left.length) return { text: done, bad: false };
  return { text: `${parts.length ? `${done} ` : ""}${tr("Not confirmed as stopped: {what}.", { what: left.join("; ") || tr("the daemon did not say what") })}`, bad: true };
}

/** What the daemon tells the person in a bot's chat: a name for it, and its words without the mark that it is the daemon's. */
export function noticeOf(text) {
  const said = String(text ?? "").replace(/^\[nightherd\]\s*/, "");
  if (/ now runs without a terminal\b/.test(said)) return { title: tr("Runs without a terminal now"), text: said, bad: false };
  if (/\bNot confirmed as stopped:/.test(said)) return { title: tr("Not everything stopped"), text: said, bad: true };
  if (/\b(Stopped: |Nothing was running\.)/.test(said)) return { title: tr("Stopped"), text: said, bad: false };
  return { title: tr("A note"), text: said, bad: false };
}

/** Whether a question with options still waits for the person. */
export const waits = ({ choice }) => Boolean(choice) && !choice.picked && !choice.over;

/** A bot's question with options, or what the person picked of them: both are told as the question. */
function asked(message, outgoing, at) {
  const { options = [], several = false, question, picked = [] } = message.choice ?? {}, id = outgoing ? message.message_id : message.client_id;
  return {
    id: `out-${id}`, key: null, kind: message.kind, from: outgoing ? message.from : message.bot, to: "user", room: null, text: question ?? message.text, coding: false, at, outgoing: true, steps: [],
    // `picked` are the places of the options, none of them when it was passed over; `over`: the person wrote something instead.
    choice: { id, options, several, outside: Boolean(message.trail?.outside), picked: outgoing ? null : picked, over: false },
  };
}

/** One item per message from a bot's log, where each delivery step is a line of its own.
 *  `outgoing`: the bot wrote it, to another bot or as its answer. What the person
 *  picked of a question's options is no item of its own: it belongs to the question. */
export function items(entries) {
  const all = new Map();
  for (const { event, at, message } of entries ?? []) {
    const outgoing = event === "sent" || event === "replied", choice = message.kind === "choice";
    const id = `${outgoing ? "out" : "in"}-${message.message_id}`;
    let item = all.get(id), step = event;
    if (!item) {
      // The message itself is on an older page.
      if (!message.text && !message.attachments?.length) continue;
      if (choice) {
        step = outgoing ? "asked" : "picked";
        item = outgoing ? null : all.get(`out-${message.client_id}`);
        if (item) item.choice.picked = message.choice?.picked ?? [];
        else item = asked(message, outgoing, at);
      } else {
        const room = fromRoom(message), task = outgoing ? null : fromTask(message) ?? fromAnswer(message) ?? fromRoutine(message) ?? fromChannel(message);
        item = { id, key: message.client_id ?? null, kind: message.kind, from: message.from, to: message.bot, room: room?.room ?? null, title: task?.title, text: room?.text ?? task?.text ?? message.text ?? "", files: message.attachments ?? [], coding: Boolean(task?.coding), cloud: task?.cloud, at, outgoing, steps: [] };
        // An answer that the bot did not hand in: the daemon read it off its terminal.
        if (message.screen) item.screen = true;
        // As the daemon has it: whatever the person writes next is the answer to what was asked before.
        if (message.kind === "message") for (const one of all.values()) if (waits(one)) one.choice.over = true;
      }
      all.set(id, item);
    }
    // The person changed it since: its text is the one of now.
    if (message.edited && message.kind === "message" && message.text) Object.assign(item, { edited: true, text: message.text });
    item.state = message.state;
    item.error = message.last_error ?? null;
    item.steps.push({ event: step, at, error: message.last_error ?? null });
  }
  return [...new Set(all.values())];
}

const REASONS = {
  hop_limit: (room) => (room ? tr("the hop limit of {n} is reached", { n: room.max_hops }) : tr("the hop limit is reached")),
  turn_limit: (room) => (room ? tr("the limit of replies per turn ({n}) is reached", { n: room.max_replies_per_turn }) : tr("the limit of replies per turn is reached")),
};

/** What a person should know about who a room message did not reach. */
export function notices(message, room) {
  const blocked = {};
  for (const target of message.targets ?? []) {
    if (target.state === "blocked") (blocked[target.reason] ??= []).push(`@${target.bot}`);
  }
  const lines = Object.entries(blocked).map(([reason, bots]) =>
    tr("Loop guard: {bots} not asked, {why}", { bots: bots.join(", "), why: REASONS[reason]?.(room) ?? reason }));
  const unknown = message.mentions?.unknown ?? [];
  if (unknown.length) lines.push(tr("Not in this room: {names}", { names: unknown.map((name) => `@${name}`).join(", ") }));
  return lines;
}

/** The mention being typed before the cursor: { start, query }, or null. */
export function typing(text, cursor) {
  const typed = text.slice(0, cursor).match(/(?:^|[^\w@./+-])@([\w-]*)$/);
  return typed ? { start: cursor - typed[1].length - 1, query: typed[1] } : null;
}

/** Names to offer for what is being typed, or all of them. */
export function hints(names, text, cursor) {
  const query = typing(text, cursor)?.query.toLowerCase();
  return query ? names.filter((name) => name.toLowerCase().startsWith(query)) : names;
}

/** The text with `@name ` in place of the mention being typed, else at the cursor. */
export function complete(text, cursor, name) {
  const start = typing(text, cursor)?.start ?? cursor;
  const before = text.slice(0, start);
  const put = `${before && !/\s$/.test(before) ? " " : ""}@${name} `;
  return { text: before + put + text.slice(cursor).replace(/^ /, ""), cursor: before.length + put.length };
}

/** Messages not seen yet, by the count seen last. */
export const unread = (count, seen) => Math.max(0, (count ?? 0) - (seen ?? 0));

/** The time, with the day if it isn't today. */
export function clock(at, now = new Date()) {
  const d = new Date(at);
  if (Number.isNaN(d.getTime())) return "";
  const two = (n) => String(n).padStart(2, "0");
  const time = `${two(d.getHours())}:${two(d.getMinutes())}`;
  return d.toDateString() === now.toDateString() ? time : `${d.getFullYear()}-${two(d.getMonth() + 1)}-${two(d.getDate())} ${time}`;
}

const HOUR = 3600000;
const DAYS = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/** When a stretch of talk began, as a chat says it: the last days by their names. */
export function moment(at, now = new Date()) {
  const d = new Date(at), time = clock(at, d);
  if (!time) return "";
  const midnight = (x) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime(), days = Math.round((midnight(now) - midnight(d)) / (24 * HOUR));
  return days === 0 ? tr("Today {time}", { time }) : days === 1 ? tr("Yesterday {time}", { time }) : days > 1 && days < 7 ? `${tr(DAYS[d.getDay()])} ${time}` : clock(at, now);
}

/** Which messages hang together: `up` and `down` where the same one went on
 *  soon before and after, and `label` where the time is said, before the first
 *  and after a pause. `who` is null for what neither of them said. */
export function runs(list) {
  const time = (one) => Date.parse(one?.at ?? "");
  const apart = list.map((one, i) => i === 0 || time(one) - time(list[i - 1]) > HOUR || new Date(time(one)).toDateString() !== new Date(time(list[i - 1])).toDateString());
  const joins = (i) => i > 0 && i < list.length && !apart[i] && list[i].who != null && list[i].who === list[i - 1].who && time(list[i]) - time(list[i - 1]) < HOUR / 12;
  return list.map((one, i) => ({ up: joins(i), down: joins(i + 1), label: apart[i] && Number.isFinite(time(one)) }));
}

/** A terminal's screen for a narrower place: its rules shortened, its empty stretches closed. */
export const squeeze = (screen) => screen.trimEnd().replace(/([─━═╌┄])\1{48,}/g, (rule) => rule.slice(0, 48)).replace(/\n(?:[ \t]*\n){3,}/g, "\n\n\n");
