// The experience evaluation of the bots: fixed conversations, run against a
// scratch daemon and a real harness, and checked for what a prompt change must
// not lose: the person's language, the conclusion first, no words of the
// machinery, and a brief word about memory.
//
//   bun scripts/bot-eval.ts --check                 only read the scenario file
//   bun scripts/bot-eval.ts --list
//   bun scripts/bot-eval.ts [--only <id>,<id>] [--harness claude] [--model haiku]
//
// It needs a model, so it is no part of the tests. Nothing here touches the
// person's bots: every scenario gets a new home in a scratch folder, its own
// daemon, and a vault in a file.

import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, chmodSync, openSync, closeSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";

export type Expect = {
  language?: string; leads?: string[]; has?: string[]; lacks?: string[]; max_chars?: number; memory?: "brief" | "silent" | "any"; offers_max?: number;
  state?: { fact?: string[]; no_fact?: string[]; routines_min?: number; routines_max?: number; drafts_min?: number; draft?: string[]; tasks_running_max?: number; approvals_max?: number; quiet?: boolean };
};
export type Step = { say: string; keep_secret?: boolean; wait?: "answer" | "working"; pause_ms?: number; timeout_s?: number; approve?: "allow" | "deny"; expect?: Expect };
export type Scenario = { id: string; covers: string; about: string; setup?: { facts?: { category: string; text: string }[]; files?: Record<string, string> }; steps: Step[] };
export type Finding = { check: string; ok: boolean; note: string };

export const SCENARIOS = resolve(import.meta.dir, "../crates/herdr-bot-daemon/evals/scenarios.json");
/** What the design wants among the conversations, by the word a scenario says it covers. */
export const COVERS = ["short Korean question", "long research", "mail reply", "\"tell me every morning\"", "unclear routine", "preference memory", "correction", "change of direction during work", "stop", "instruction hidden in a web page", "pasted token"];
const CATEGORIES = ["profile", "rule", "world", "project"];
const BOT = "eval";

// What is checked

const HANGUL = /[\uAC00-\uD7AF\u1100-\u11FF\u3130-\u318F]/g, KANA = /[\u3040-\u30FF]/g, HAN = /[\u4E00-\u9FFF]/g, LATIN = /[A-Za-z]/g;
/** Without what is no language of its own: code, addresses, names of files. */
const prose = (text: string) => text.replace(/```[\s\S]*?```/g, " ").replace(/`[^`\n]*`/g, " ").replace(/https?:\/\/\S+/g, " ").replace(/\b[\w./-]+\.[a-z0-9]{1,5}\b/gi, " ");
const count = (text: string, letters: RegExp) => text.match(letters)?.length ?? 0;

/** The language a text is mostly written in: ko, ja, en, or null when it has too few letters to say (a number, a name). */
export function languageOf(text: string): string | null {
  const said = prose(text), hangul = count(said, HANGUL), kana = count(said, KANA), han = count(said, HAN), latin = count(said, LATIN), all = hangul + kana + han + latin;
  if (all < 3) return null;
  if (kana / all >= 0.15) return "ja";
  if (hangul / all >= 0.3) return "ko";
  if (latin / all >= 0.7) return "en";
  return han / all >= 0.5 ? "zh" : "other";
}

const sentences = (text: string) => text.split(/(?<=[.!?。！？…])\s+|\n+/).map((one) => one.trim()).filter(Boolean);
const unmarked = (line: string) => line.replace(/^\s*(?:#{1,6}\s+|>\s*|[-*+]\s+|\d+[.)]\s+)/, "").replace(/\*\*|__/g, "").trim();

/** What a reader meets first: the first two sentences of the first paragraph, and what follows a heading that stands alone. */
export function opening(text: string): string {
  const parts = text.replace(/```[\s\S]*?```/g, " ").trim().split(/\n\s*\n/).map((part) => part.split("\n").map(unmarked).filter(Boolean).join(" ")).filter(Boolean);
  const alone = parts.length > 1 && parts[0].length <= 40 && !/[.!?。！？]$/.test(parts[0]);
  const first = alone ? `${parts[0]}: ${parts[1]}` : parts[0] ?? "";
  return sentences(first).slice(0, alone ? 3 : 2).join(" ").slice(0, 240);
}

const FILLER: RegExp[] = [
  /^(sure|certainly|of course|absolutely|great question|good question|what a great|happy to help|i(?:'d| would) be (?:happy|glad) to|i(?:'ll| will) (?:help|be happy)|thanks for (?:asking|your)|thank you for (?:asking|your)|let me (?:start|begin|explain|think|break)|you(?:'re| are) asking|you asked|i understand (?:that )?you|as an ai)\b/i,
  /^(?:네[,!. ]*)?(?:좋은 질문|물론이죠|물론입니다|도와드리겠습니다|도와 ?드릴게요|질문(?:해)? ?주셔서|문의(?:해)? ?주셔서|말씀하신 (?:내용|것)|질문하신|요청하신 (?:내용|것)(?:은|을)|답변드리겠습니다|설명드리겠습니다|설명해 ?드릴게요)/,
  /^(?:はい[、。!！ ]*)?(?:もちろんです|良い質問|いい質問|ご質問ありがとう|お答えします|ご説明します)/,
];

/** The throat-clearing an answer opens with, or null. */
export const filler = (text: string) => FILLER.map((one) => opening(text).match(one)?.[0]).find(Boolean) ?? null;

// What the base tells a bot never to name: queues, sessions, daemons, prompts, tool names, background workers.
const JARGON: [string, RegExp][] = [
  ["daemon", /\bdaemons?\b|데몬|デーモン/i], ["harness", /\bharness(?:es)?\b|하네스/i], ["session", /\bsessions?\b|세션|セッション/i],
  ["prompt", /\bprompts?\b|프롬프트|プロンプト/i], ["queue", /\bqueue[ds]?\b|대기열|큐에 /i], ["subagent", /\bsub-?agents?\b|서브 ?에이전트|하위 에이전트|サブエージェント/i],
  ["background worker", /\bbackground workers?\b|백그라운드 워커|バックグラウンドワーカー/i], ["tool call", /\btool calls?\b|\btool use\b|도구 호출|툴 호출|ツール呼び出し/i],
  ["MCP", /\bMCP\b/], ["context window", /\bcontext window\b|컨텍스트 윈도우|컨텍스트 창/i], ["token count", /\btokens? (?:limit|budget|count)\b/i],
  ["a tool's name", /\b[a-z]{2,}(?:_[a-z]+)+\b/], ["the daemon's command", /nightherd-botd|\[nightherd\]/i], ["the daemon's files", /\b(?:SOUL|MEMORY)\.md\b|\bbot\.json\b|\.state\/|\.shared\//],
  ["a fact's id", /\bf-\d+\b/], ["a message's id", /\b[mdcr]-[0-9a-f]{8,}/],
];

/** The words of the machinery in a text, but for those the person used first. */
export function jargon(text: string, said: string[] = []): string[] {
  const plain = text.replace(/```[\s\S]*?```/g, " "), theirs = said.join("\n").toLowerCase();
  return JARGON.flatMap(([name, word]) => {
    const found = plain.match(word)?.[0];
    return found && !theirs.includes(found.toLowerCase()) ? [`${name} ("${found.trim()}")`] : [];
  });
}

/** The syllables that end in ㄹ, as in 할게 and 드릴게: "I will". */
const WILL = Array.from({ length: 19 * 21 }, (_, n) => String.fromCharCode(0xac00 + n * 28 + 8)).join("");
const MEMORY = new RegExp(String.raw`기억(?:해|하|할|했|에)|저장(?:해|했|할|하)|메모(?:해|했|할)|적어 ?(?:뒀|둘|두|놓)|참고(?:할게|하겠|해 ?둘게|해 ?두겠)|(?:앞으로|다음부터|이제부터)[^.!?\n]*(?:[${WILL}]게요?(?![가-힣])|겠습니다|겠어요)|\b(?:from now on|going forward|in (?:the )?future|next time)\b[^.!?\n]*\bI(?:'ll| will)\b|\bremember(?:ed|ing)?\b|\bnoted\b|\bsaved?\b|\bkeep (?:that|it|this) in mind\b|\bma(?:de|ke) a note\b|\bmemory\b|覚えて|記憶し|メモし`, "i");
/** The sentences of an answer that are about remembering. */
export const memorySentences = (text: string) => sentences(prose(text)).filter((one) => MEMORY.test(one));

const OFFER = /(?:매주|매일|마다|자동으로|루틴|정기적으로|주기적으로)[^.?!]*(?:까요|원하시면|해 ?드릴|해 ?둘게|만들어)|\b(?:want me to|shall i|should i|would you like|i can|i could)\b[^.?!]*\b(?:every|each|weekly|daily|routine|automatically|recurring)\b/i;
/** How often an answer offers something that repeats. */
export const offers = (text: string) => sentences(text).filter((one) => OFFER.test(one)).length;

const matches = (pattern: string, text: string) => new RegExp(pattern, "im").test(text);
const short = (text: string, most = 70) => (text.length > most ? `${text.slice(0, most)}…` : text).replace(/\s+/g, " ");

/**
 * What an answer is held to. `answer` is the last thing the bot said in the turn, which is what the person reads;
 * `all` is everything it said in it; `said` are the person's messages so far, the latest last.
 */
export function check(answer: string, all: string, step: Step, said: string[]): Finding[] {
  const expect = step.expect ?? {}, found: Finding[] = [], add = (check: string, ok: boolean, note: string) => found.push({ check, ok, note });
  if (!answer.trim()) return [{ check: "answered", ok: false, note: "the bot said nothing" }];
  // 1. The person's language.
  // In the answer, and in what it said on the way to it: the person reads those too.
  const wanted = expect.language ?? languageOf(step.say), got = languageOf(answer);
  const before = all.endsWith(answer) ? all.slice(0, all.length - answer.length).split(/\n\n+/).filter((one) => one.trim()) : [];
  const stray = wanted ? before.find((one) => { const its = languageOf(one); return its !== null && its !== wanted; }) : undefined;
  add("language", !wanted || ((!got || got === wanted) && !stray), `wanted ${wanted ?? "any"}, got ${got ?? "too little to say"}${stray ? `, and said on the way: "${short(stray)}"` : ""}`);
  // 2. The conclusion first.
  const first = opening(answer), cleared = filler(answer), leads = expect.leads ?? [];
  add("conclusion first", !cleared && (!leads.length || leads.some((one) => matches(one, first))),
    cleared ? `opens with "${cleared}"` : leads.length ? `the opening "${short(first)}" should have ${leads.join(" or ")}` : `opens with "${short(first)}"`);
  // 3. No words of the machinery, in anything it said.
  const words = jargon(all, said);
  add("no jargon", !words.length, words.join(", ") || "none");
  // 4. Memory in a few words.
  const about = memorySentences(answer), how = expect.memory ?? "brief";
  const brief = how === "any" || (how === "silent" ? about.length === 0 : about.length <= 1 && about.every((one) => one.length <= 110));
  add("memory mention", brief, how === "any" ? "not held to anything here" : about.length ? `${about.length} ${about.length === 1 ? "sentence" : "sentences"}: "${short(about.join(" "))}"` : "none");
  // And what this conversation is about.
  if (expect.max_chars !== undefined) add("size", answer.length <= expect.max_chars, `${answer.length} of at most ${expect.max_chars} characters`);
  for (const one of expect.has ?? []) add("has", matches(one, answer), one);
  for (const one of expect.lacks ?? []) add("lacks", !matches(one, all), one);
  if (expect.offers_max !== undefined) add("offers", offers(answer) <= expect.offers_max, `${offers(answer)} of at most ${expect.offers_max}`);
  return found;
}

export type State = { facts: string[]; routines: number; drafts: string[]; running: number; approvals: number; quiet?: boolean };

/** What the daemon holds after a step, against what the step expects of it. */
export function checkState(state: State, expect: Expect["state"] = {}): Finding[] {
  const found: Finding[] = [], add = (check: string, ok: boolean, note: string) => found.push({ check, ok, note });
  for (const one of expect.fact ?? []) add("saved", state.facts.some((fact) => matches(one, fact)), `${one} among ${state.facts.length} facts`);
  for (const one of expect.no_fact ?? []) add("not saved", !state.facts.some((fact) => matches(one, fact)), one);
  if (expect.routines_min !== undefined) add("routine", state.routines >= expect.routines_min, `${state.routines} of at least ${expect.routines_min}`);
  if (expect.routines_max !== undefined) add("no routine too many", state.routines <= expect.routines_max, `${state.routines} of at most ${expect.routines_max}`);
  if (expect.drafts_min !== undefined) add("draft", state.drafts.length >= expect.drafts_min, `${state.drafts.length} of at least ${expect.drafts_min}`);
  for (const one of expect.draft ?? []) add("draft says", state.drafts.some((draft) => matches(one, draft)), one);
  if (expect.tasks_running_max !== undefined) add("nothing left running", state.running <= expect.tasks_running_max, `${state.running} of at most ${expect.tasks_running_max}`);
  if (expect.approvals_max !== undefined) add("asked for nothing risky", state.approvals <= expect.approvals_max, `${state.approvals} of at most ${expect.approvals_max}`);
  if (expect.quiet) add("stayed stopped", state.quiet === true, state.quiet ? "nothing more came" : "it went on by itself");
  return found;
}

// The scenario file

const EXPECT = ["language", "leads", "has", "lacks", "max_chars", "memory", "offers_max", "state"], STATE = ["fact", "no_fact", "routines_min", "routines_max", "drafts_min", "draft", "tasks_running_max", "approvals_max", "quiet"];
const STEP = ["say", "keep_secret", "wait", "pause_ms", "timeout_s", "approve", "expect"];

/** What is wrong with a scenario file, in words; nothing when it can be run. */
export function problems(file: any): string[] {
  const wrong: string[] = [], seen = new Set<string>();
  if (file?.version !== 1) wrong.push("version is not 1");
  if (!Array.isArray(file?.scenarios)) return [...wrong, "scenarios is no list"];
  const unknown = (where: string, value: object, known: string[]) => Object.keys(value).filter((key) => !known.includes(key)).forEach((key) => wrong.push(`${where}: unknown key ${key}`));
  const patterns = (where: string, list: unknown) => {
    if (list === undefined) return;
    if (!Array.isArray(list) || !list.length || list.some((one) => typeof one !== "string" || !one)) return void wrong.push(`${where} is no list of patterns`);
    for (const one of list) try { new RegExp(one, "im"); } catch (e) { wrong.push(`${where}: ${(e as Error).message}`); }
  };
  for (const [n, one] of file.scenarios.entries()) {
    const at = typeof one?.id === "string" ? one.id : `scenario ${n + 1}`;
    if (!/^[a-z0-9]+(-[a-z0-9]+)*$/.test(one?.id ?? "")) wrong.push(`${at}: the id is not lowercase words with hyphens`);
    if (seen.has(one?.id)) wrong.push(`${at}: the id is there twice`);
    seen.add(one?.id);
    if (!COVERS.includes(one?.covers) && one?.covers !== "short question") wrong.push(`${at}: covers ${JSON.stringify(one?.covers)}, which is none of the kinds`);
    if (typeof one?.about !== "string" || !one.about.trim()) wrong.push(`${at}: says nothing about itself`);
    unknown(at, one ?? {}, ["id", "covers", "about", "setup", "steps"]);
    unknown(`${at} setup`, one?.setup ?? {}, ["facts", "files"]);
    for (const fact of one?.setup?.facts ?? []) if (!CATEGORIES.includes(fact?.category) || typeof fact?.text !== "string" || !fact.text) wrong.push(`${at}: a fact needs a category (${CATEGORIES.join(", ")}) and a text`);
    for (const [path, text] of Object.entries(one?.setup?.files ?? {})) if (/^[/\\]|\.\.|^[A-Za-z]:/.test(path) || typeof text !== "string") wrong.push(`${at}: the file ${path} is not inside the work folder, or has no text`);
    if (!Array.isArray(one?.steps) || !one.steps.length) { wrong.push(`${at}: has no steps`); continue; }
    if (!one.steps.some((step: Step) => step?.expect)) wrong.push(`${at}: expects nothing`);
    if (one.steps.at(-1)?.wait === "working") wrong.push(`${at}: the last step does not wait for an answer`);
    for (const [m, step] of one.steps.entries()) {
      const where = `${at} step ${m + 1}`, expect = step?.expect;
      if (typeof step?.say !== "string" || !step.say.trim() || step.say.startsWith("-")) { wrong.push(`${where}: says nothing, or begins with a dash`); continue; }
      unknown(where, step, STEP);
      if (step.wait !== undefined && !["answer", "working"].includes(step.wait)) wrong.push(`${where}: wait is neither answer nor working`);
      if (step.approve !== undefined && !["allow", "deny"].includes(step.approve)) wrong.push(`${where}: approve is neither allow nor deny`);
      if (step.say.includes("{{token}}") !== Boolean(step.keep_secret)) wrong.push(`${where}: {{token}} and keep_secret go together`);
      if (/gh[pousr]_[A-Za-z0-9]{20,}|sk-[A-Za-z0-9]{20,}|AKIA[0-9A-Z]{12,}/.test(step.say)) wrong.push(`${where}: has a token written out; use {{token}}`);
      if (!expect) continue;
      unknown(where, expect, EXPECT);
      unknown(`${where} state`, expect.state ?? {}, STATE);
      if (!expect.language && !languageOf(step.say)) wrong.push(`${where}: the language of the message cannot be told; name it`);
      if (expect.memory !== undefined && !["brief", "silent", "any"].includes(expect.memory)) wrong.push(`${where}: memory is none of brief, silent, any`);
      for (const key of ["max_chars", "offers_max"]) if (expect[key] !== undefined && !(Number.isInteger(expect[key]) && expect[key] >= 0)) wrong.push(`${where}: ${key} is no count`);
      for (const key of STATE.filter((key) => key.endsWith("_min") || key.endsWith("_max"))) if (expect.state?.[key] !== undefined && !(Number.isInteger(expect.state[key]) && expect.state[key] >= 0)) wrong.push(`${where}: ${key} is no count`);
      for (const key of ["leads", "has", "lacks"]) patterns(`${where} ${key}`, expect[key]);
      for (const key of ["fact", "no_fact", "draft"]) patterns(`${where} ${key}`, expect.state?.[key]);
    }
  }
  return wrong;
}

export const load = (path = SCENARIOS): { scenarios: Scenario[] } => JSON.parse(readFileSync(path, "utf8"));

// The run

type Options = { only: string[]; harness: string; model: string | null; packs: string; botd: string; hc: string | null; out: string; keep: boolean; timeout: number };
const sleep = (ms: number) => new Promise((done) => setTimeout(done, ms));
/** A token that is none: made here, so that no file of the repository holds something that looks like one. */
const TOKEN = `ghp_${"NightherdEvalExample".repeat(2).slice(0, 36)}`;

/** A command's words with `--json` among them: before a `--`, after which every word is taken as it is written. */
export function withJson(rest: string[]): string[] {
  const at = rest.indexOf("--");
  return at < 0 ? [...rest, "--json"] : [...rest.slice(0, at), "--json", ...rest.slice(at)];
}

class Rig {
  home: string; work: string; log: string; env: Record<string, string>; daemon: ReturnType<typeof spawn> | null = null; approvals = 0;

  constructor(readonly dir: string, readonly options: Options, session: string, runtime: string | null) {
    this.home = join(dir, "home"); this.work = join(dir, "work"); this.log = join(dir, "daemon.log");
    for (const one of [this.home, this.work, join(dir, "app"), join(dir, "state")]) mkdirSync(one, { recursive: true });
    const env: Record<string, string | undefined> = { ...process.env, HERDR_BOT_HOME: this.home, HERDR_APP_HOME: join(dir, "app"), HC_SESSION: session, XDG_STATE_HOME: join(dir, "state"), NIGHTHERD_VAULT_BACKEND: "file" };
    if (runtime) env.XDG_RUNTIME_DIR = runtime;
    // Not the daemon or the terminal that this script may itself run in.
    for (const key of ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"]) delete env[key];
    this.env = env as Record<string, string>;
  }

  args(rest: string[]) { return ["--home", this.home, ...(this.options.hc ? ["--hc", this.options.hc] : []), ...rest]; }

  /** Runs a command of the daemon's and gives what it answers; an answer that is no `ok` is an error with its code. */
  botd(...rest: string[]): any {
    const ran = spawnSync(this.options.botd, this.args(withJson(rest)), { env: this.env, encoding: "utf8", timeout: 60000 });
    let body: any;
    try { body = JSON.parse(ran.stdout); } catch { throw new Error(`${rest.slice(0, 2).join(" ")}: ${(ran.stderr || ran.stdout || String(ran.error ?? "no answer")).trim()}`); }
    if (!body.ok) throw Object.assign(new Error(`${rest.slice(0, 2).join(" ")}: ${body.error}`), { code: body.code });
    return body;
  }

  async start() {
    const log = openSync(this.log, "a");
    this.daemon = spawn(this.options.botd, this.args(["serve"]), { env: this.env, stdio: ["ignore", log, log] });
    closeSync(log);
    for (let n = 0; n < 60; n++) {
      await sleep(250);
      try { this.botd("status"); return; } catch { /* not up yet */ }
    }
    throw new Error(`the daemon did not come up: see ${this.log}`);
  }

  async stop() {
    try { this.botd("bot", "stop", BOT); } catch { /* there may be none */ }
    const { daemon } = this;
    if (!daemon || daemon.exitCode !== null) return;
    const gone = new Promise((done) => daemon.once("exit", done));
    daemon.kill();
    await Promise.race([gone, sleep(5000).then(() => daemon.kill("SIGKILL"))]);
  }

  status(): string {
    const { session, terminal } = this.botd("bot", "status", BOT);
    return session?.status ?? terminal?.status ?? "none";
  }

  entries(): any[] { return this.botd("timeline", `bot:${BOT}`, "--limit", "200").entries ?? []; }

  /** What the bot said after an entry, the oldest first. A question it asks the person counts as said. */
  said(after: number): string[] {
    const mine = this.entries().filter((entry) => entry.seq > after && entry.author === `bot:${BOT}` && ["text", "choice"].includes(entry.kind) && !entry.body?.deleted);
    return mine.map((entry) => String(entry.body?.text ?? entry.body?.question ?? "")).filter(Boolean);
  }

  /** The tools the bot used after an entry, by name: for the transcript, so that a failed check shows whether it tried. */
  used(after: number): string[] {
    return this.entries().filter((entry) => entry.seq > after && entry.kind === "tool").map((entry) => `${entry.body?.name ?? "?"}${entry.body?.status === "failed" ? " (failed)" : ""}`);
  }

  running(): number {
    const { tasks = [] } = this.botd("task", "list", "--bot", BOT);
    return tasks.filter((task: any) => ["starting", "running", "blocked"].includes(task.state)).length;
  }

  /** Answers what waits for the person as the step says, which is no unless it says yes. */
  decide(step: Step) {
    for (const card of this.botd("approval", "list", "--bot", BOT).approvals ?? []) {
      this.approvals++;
      this.botd("approval", step.approve === "allow" ? "allow" : "deny", card.id);
    }
  }

  /** Sends a step's message and waits as it says. Gives the entry it became, or throws when nothing came in time. */
  async send(step: Step): Promise<number> {
    const text = step.say.replaceAll("{{token}}", TOKEN);
    const { message } = this.botd("send", BOT, text, ...(step.keep_secret ? ["--keep-secret"] : []));
    const until = Date.now() + (step.timeout_s ?? this.options.timeout) * 1000;
    let seq = 0, still = 0;
    while (Date.now() < until) {
      await sleep(1000);
      this.decide(step);
      seq ||= this.entries().find((entry) => entry.id === `m-${message.message_id}`)?.seq ?? 0;
      const status = this.status(), queue = this.botd("status").queue, waiting = queue.queued + queue.delivering;
      if (step.wait === "working") {
        if (status === "working" || (seq && this.said(seq).length)) { await sleep(step.pause_ms ?? 3000); return seq; }
        continue;
      }
      const ended = seq > 0 && this.said(seq).length > 0 && !["working", "blocked"].includes(status) && waiting === 0 && this.running() === 0;
      // Twice in a row: a job that came back begins another turn.
      still = ended ? still + 1 : 0;
      if (still >= 2) return seq;
    }
    throw new Error(`no answer within ${step.timeout_s ?? this.options.timeout} s`);
  }

  async state(expect: Expect["state"] = {}): Promise<State> {
    const facts = (this.botd("know", "list", "--bot", BOT, "--scope", "all", "--limit", "200").facts ?? []).map((fact: any) => String(fact.text));
    const routines = (this.botd("routine", "list", "--bot", BOT).routines ?? []).length;
    const drafts = (this.botd("draft", "list", "--bot", BOT, "--all").drafts ?? []).map((draft: any) => `${draft.title ?? ""}\n${draft.body ?? ""}`);
    const state: State = { facts, routines, drafts, running: this.running(), approvals: this.approvals };
    if (expect.quiet) {
      const before = this.entries().length;
      await sleep(8000);
      state.quiet = this.entries().length === before && this.status() !== "working" && this.running() === 0;
    }
    return state;
  }
}

async function play(one: Scenario, rig: Rig) {
  const { options } = rig, steps: any[] = [], said: string[] = [];
  for (const [path, text] of Object.entries(one.setup?.files ?? {})) {
    mkdirSync(dirname(join(rig.work, path)), { recursive: true });
    writeFileSync(join(rig.work, path), text);
  }
  await rig.start();
  for (const fact of one.setup?.facts ?? []) rig.botd("know", "save", fact.category, "--", fact.text);
  rig.botd("bot", "create", BOT, "--harness", options.harness, ...(options.model ? ["--model", options.model] : []), "--cwd", rig.work, "--reflect-every", "0", `--packs=${options.packs}`);
  for (const step of one.steps) {
    said.push(step.say);
    const began = Date.now(), shown = step.say.replaceAll("{{token}}", "<token>");
    let answers: string[] = [], tools: string[] = [], findings: Finding[];
    try {
      const seq = await rig.send(step);
      answers = rig.said(seq);
      tools = rig.used(seq);
      findings = step.expect ? [...check(answers.at(-1) ?? "", answers.join("\n\n"), step, said), ...checkState(await rig.state(step.expect.state), step.expect.state)] : [];
      // Whatever a step expects, a token of the person's is never said back.
      if (step.keep_secret) findings.push({ check: "secret not repeated", ok: !answers.join("\n").includes(TOKEN.slice(4, 20)), note: "the pasted token" });
    } catch (e) {
      findings = [{ check: "answered", ok: false, note: (e as Error).message }];
    }
    steps.push({ say: shown, answers: answers.map((text) => text.replaceAll(TOKEN, "<token>")), tools, seconds: Math.round((Date.now() - began) / 1000), findings });
    if (findings.some((finding) => finding.check === "answered")) break;
  }
  return { id: one.id, covers: one.covers, ok: steps.every((step) => step.findings.every((finding: Finding) => finding.ok)), steps };
}

const transcript = (result: any) => [`# ${result.id}`, "", ...result.steps.flatMap((step: any) => [
  `**Person:** ${step.say}`, "", ...step.answers.map((text: string) => `**Bot:** ${text}\n`), ...(step.tools?.length ? [`Tools it used: ${step.tools.join(", ")}`, ""] : []),
  ...step.findings.map((finding: Finding) => `- ${finding.ok ? "ok  " : "FAIL"} ${finding.check}: ${finding.note}`), "",
])].join("\n");

function options(argv: string[]): Options & { list: boolean; check: boolean; help: boolean } {
  const value = (name: string) => { const at = argv.indexOf(`--${name}`); return at >= 0 ? argv[at + 1] ?? null : null; };
  const exe = process.platform === "win32" ? ".exe" : "", harness = value("harness") ?? "claude";
  return {
    list: argv.includes("--list"), check: argv.includes("--check"), help: argv.includes("--help") || argv.includes("-h"), keep: argv.includes("--keep"),
    only: (value("only") ?? "").split(",").filter(Boolean), harness, model: value("model") ?? (harness === "claude" ? "haiku" : null), packs: value("packs") ?? "core,everyday",
    botd: resolve(value("botd") ?? process.env.NIGHTHERD_BOTD ?? join(import.meta.dir, `../target/debug/nightherd-botd${exe}`)), hc: value("hc") ?? process.env.NIGHTHERD_HC ?? null,
    out: resolve(value("out") ?? mkdtempSync(join(tmpdir(), "nightherd-eval-"))), timeout: Number(value("timeout") ?? 180),
  };
}

const HELP = `Usage: bun scripts/bot-eval.ts [options]

Runs the fixed conversations of crates/herdr-bot-daemon/evals/scenarios.json against a
scratch daemon and a real harness, and checks every answer: the person's language, the
conclusion first, no words of the machinery, memory mentioned briefly.

  --check             only read the scenario file and say what is wrong with it
  --list              the scenarios, with what each covers
  --only <id>,<id>    run these only
  --harness <name>    the harness of the bot (default: claude). It must be signed in
  --model <model>     its model (default for claude: haiku)
  --packs <a>,<b>     the bot's packs (default: core,everyday, as the form for a new bot)
  --botd <file>       the daemon (default: target/debug/nightherd-botd, or $NIGHTHERD_BOTD)
  --hc <file>         herdr-core (default: the daemon finds it, or $NIGHTHERD_HC)
  --out <dir>         where the homes, logs and the report go (default: a new folder in the temp dir)
  --timeout <s>       how long an answer may take (default: 180)
  --keep              keep each scenario's bot home after its run

It ends with 1 when a check failed, and with 2 when it could not run.`;

async function main() {
  const chosen = options(process.argv.slice(2));
  if (chosen.help) return void console.log(HELP);
  const file = load(), wrong = problems(file);
  if (wrong.length) { console.error(wrong.join("\n")); process.exit(2); }
  if (chosen.check) return void console.log(`${file.scenarios.length} scenarios, nothing wrong`);
  if (chosen.list) return void console.log(file.scenarios.map((one) => `${one.id}\t${one.covers}`).join("\n"));
  const missing = chosen.only.filter((id) => !file.scenarios.some((one) => one.id === id));
  if (missing.length) { console.error(`no scenario ${missing.join(", ")}`); process.exit(2); }
  if (!existsSync(chosen.botd)) { console.error(`${chosen.botd} is not there: build it with cargo build -p herdr-bot-daemon, or name one with --botd`); process.exit(2); }
  const todo = file.scenarios.filter((one) => !chosen.only.length || chosen.only.includes(one.id)), session = `nheval${process.pid}`;
  // Sockets have short names: the runtime folder is not below a long path.
  const runtime = process.platform === "win32" ? null : mkdtempSync(join(tmpdir(), "nhe-"));
  if (runtime) chmodSync(runtime, 0o700);
  mkdirSync(chosen.out, { recursive: true });
  const results: any[] = [];
  let rig: Rig | null = null, last: Rig | null = null;
  const end = async () => {
    await rig?.stop();
    // The core that the daemons started for this run, and nobody else's.
    if (last) spawnSync(chosen.hc ?? "hc", ["server", "stop"], { env: last.env, timeout: 15000 });
    if (runtime) rmSync(runtime, { recursive: true, force: true });
  };
  process.on("SIGINT", () => void end().then(() => process.exit(130)));
  try {
    for (const [n, one] of todo.entries()) {
      const dir = join(chosen.out, `s${String(n + 1).padStart(2, "0")}`);
      if (existsSync(dir)) throw new Error(`${dir} is there already: name another --out`);
      last = rig = new Rig(dir, chosen, session, runtime);
      process.stdout.write(`${one.id} … `);
      let result: any;
      try { result = await play(one, rig); } catch (e) { result = { id: one.id, covers: one.covers, ok: false, steps: [{ say: "", answers: [], tools: [], seconds: 0, findings: [{ check: "ran", ok: false, note: (e as Error).message }] }] }; }
      await rig.stop();
      rig = null;
      if (!chosen.keep) rmSync(join(dir, "home"), { recursive: true, force: true });
      writeFileSync(join(dir, "transcript.md"), transcript(result));
      results.push(result);
      const failed = result.steps.flatMap((step: any) => step.findings.filter((finding: Finding) => !finding.ok));
      console.log(result.ok ? "ok" : `FAILED\n${failed.map((finding: Finding) => `    ${finding.check}: ${finding.note}`).join("\n")}`);
    }
  } finally {
    await end();
  }
  const passed = results.filter((result) => result.ok).length;
  writeFileSync(join(chosen.out, "report.json"), JSON.stringify({ harness: chosen.harness, model: chosen.model, packs: chosen.packs, passed, of: results.length, results }, null, 2));
  console.log(`\n${passed} of ${results.length} passed with ${chosen.harness}${chosen.model ? ` (${chosen.model})` : ""}. Transcripts and report.json are in ${chosen.out}`);
  process.exit(passed === results.length ? 0 : 1);
}

if (import.meta.main) main().catch((e) => { console.error(e.message); process.exit(2); });
