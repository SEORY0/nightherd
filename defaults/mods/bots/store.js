// What nightherd-botd says at one look. The sidebar, the page and the panel are
// copies of this mod that show together: they draw from the same look, so that
// the daemon is asked once and not by each of them.

import { browserOf, downloadsOf, nextEpoch, sameEpoch } from "./browser.js";
import { said } from "./timeline.js";

const NOTHING = { bots: [], rooms: [], routines: [], tasks: [], connections: [], waiting: [], outgoing: [], approvals: [], problems: [], settings: null, autostart: null, agents: [], library: null, harnesses: null, marks: null, drafts: null };
/** A look that takes longer than this belongs to a copy that is gone. */
const LOST = 15000;
/** How long the daemon is asked to wait for the next event. A command may take 30 seconds. */
const WAIT = 20000;
/** Following that has not come round for this long belongs to a copy that is gone. */
const GONE = WAIT + 20000;
/** Without a chat that shows, nobody follows. */
const UNWATCHED = 8000;
/** So many rounds of events are kept for a copy that is busy with something else. */
const KEPT = 64;
/** An answer that comes this fast with nothing in it was not waited for: no daemon runs. */
const AT_ONCE = 1000;
const PAUSES = [1000, 2000, 5000, 15000];

async function ask(botd) {
  let daemon = { state: "online" };
  try {
    await botd(["status"]);
  } catch (e) {
    // Without a daemon the commands still answer, from the files.
    daemon = e.code === "not_running" ? { state: "offline" } : e.code === "missing" ? { state: "missing" } : { state: "error", error: e.message };
  }
  if (daemon.state === "missing") return { daemon };
  try {
    const all = await botd(["overview"]);
    const waiting = all.waiting ?? [];
    // A post is decided on with all it says, and not by its first line.
    const outgoing = waiting.some((one) => one.kind === "outgoing") ? (await botd(["channel", "list"])).waiting ?? [] : [];
    // The daemon that runs does not know yet that there are skills for coding work, that such work can go to the cloud, or that bots ask with options to pick from.
    const { coding } = all.settings ?? {}, early = (all.settings && !(coding?.packs && "cloud" in coding)) || all.bots?.some((bot) => bot.open_choices === undefined);
    if (daemon.state === "online" && early) daemon = { state: "old" };
    // What a bot asks in its terminal can be answered from here only where the keys for yes and no are known: the daemon says which.
    const asks = (all.bots ?? []).some((bot) => bot.terminal?.status === "blocked");
    const approvals = asks ? ((await botd(["approval", "list"]).catch(() => null))?.approvals ?? []).filter((one) => one.terminal && one.keys === true) : [];
    // Up to where the person has seen each conversation, as the daemon keeps it for every window. One from before knows none.
    const marks = await botd(["timeline", "seen"]).then(({ seen, last }) => ({ seen: seen ?? {}, last: last ?? {} }), () => null);
    // What bots prepared for the person to send, the channels' posts among them. A daemon from before has no drafts, and neither a vault nor balanced bots.
    const drafts = await botd(["draft", "list"]).then((all) => all.drafts ?? [], () => null);
    return {
      daemon, waiting, outgoing, approvals, marks, drafts, bots: all.bots ?? [], rooms: all.rooms ?? [], routines: all.routines ?? [], tasks: all.tasks ?? [],
      connections: all.channels ?? [], problems: all.problems ?? [], settings: all.settings ?? null, autostart: all.autostart ?? null,
    };
  } catch (e) {
    // From before there was one look: the daemon that still runs, or the program itself.
    if (e.code === "unknown_op") return { daemon: { state: "old" } };
    if (e.code === "usage") return { daemon: { state: "outdated" } };
    return { daemon: daemon.state === "error" ? daemon : { state: "error", error: e.message } };
  }
}

/**
 * Follows what happens in the conversations: one loop of `nightherd-botd events` for all copies,
 * each of which waits here for the next round. A round is `{ n, reset, events }`: after `reset`
 * the events cannot be continued from, and what is shown is read again.
 * `heard` is told every event first.
 */
export function follower(heard = () => {}) {
  return {
    cursor: null,
    state: "new", // "on": events come; "off": the daemon does not answer; "old": it knows no events
    running: false,
    beat: 0, // when the loop last came round
    wanted: 0, // when a copy last showed a chat
    round: 0, // which loop is the one that goes on
    n: 0,
    log: [],
    waiters: [],

    /** Whether events come as they happen. */
    live(now = Date.now()) { return this.running && this.state === "on" && now - this.beat < GONE; },

    /** Whether a copy that shows a chat should begin to follow: nobody does, or who did is gone. */
    idle(now = Date.now()) { return this.state !== "old" && (!this.running || now - this.beat > GONE); },

    tell(round) {
      this.log.push({ n: ++this.n, reset: false, events: [], ...round });
      if (this.log.length > KEPT) this.log.shift();
      for (const wake of this.waiters.splice(0)) wake();
    },

    /** The rounds after `after` as one, as soon as there is one. What was missed meanwhile is a reset. */
    next(after) {
      const news = this.log.filter((one) => one.n > after);
      if (!news.length) return new Promise((done) => this.waiters.push(() => done(this.next(after))));
      const from = news.map((one) => one.reset).lastIndexOf(true);
      return Promise.resolve({ n: news.at(-1).n, reset: from >= 0 || news[0].n > after + 1, events: news.slice(from + 1).flatMap((one) => one.events) });
    },

    /** The loop, until another one took over or no chat has shown for a while. `pause` waits so many milliseconds. */
    async run(botd, pause, now = Date.now) {
      const mine = ++this.round;
      this.running = true;
      let empty = 0;
      try {
        while (mine === this.round && now() - this.wanted <= UNWATCHED) {
          this.beat = now();
          const began = now(), first = !this.cursor;
          let answer;
          try {
            answer = await botd(["events", ...(first ? [] : ["--cursor", this.cursor, "--wait", String(WAIT)])], { timeout: WAIT + 10000 });
          } catch (e) {
            if (mine !== this.round) return;
            // A daemon from before there were events: the chats are read as they were.
            if (["unknown_op", "usage"].includes(e.code)) return void (this.state = "old");
            this.state = "off";
            await pause(PAUSES[Math.min(empty++, PAUSES.length - 1)]);
            continue;
          }
          if (mine !== this.round) return;
          const events = answer.events ?? [], reset = first || Boolean(answer.reset);
          this.cursor = answer.cursor ?? null;
          // Without a daemon the command answers at once, each time as another run: that is no reset to read anything again for.
          const idle = !first && !events.length && now() - began < AT_ONCE;
          if (idle && empty > 0) this.state = "off";
          else {
            this.state = "on";
            for (const event of events) heard(event);
            if (reset || events.length) this.tell({ reset, events });
          }
          if (idle) await pause(PAUSES[Math.min(empty++, PAUSES.length - 1)]);
          else empty = 0;
        }
      } finally {
        if (mine === this.round) this.running = false;
      }
    },
  };
}

export function lookout() {
  let asked = 0, told = 0, since = 0;
  const store = {
    ...NOTHING,
    daemon: { state: "loading" },
    version: 0, // grows with every look that says something else
    at: 0, // when the last one was over
    said: "",
    changed: new Set(), // bots whose terminal still runs with what they were before
    browsers: new Map(), // by bot: its browser as the daemon last told, what it downloaded, and how large its page is on its picture

    /** What is known of a bot's browser: nothing before the first look or event. */
    browser(bot) {
      if (!this.browsers.has(bot)) this.browsers.set(bot, { browser: browserOf(null), downloads: [], viewport: null, at: 0, known: false, epoch: 0 });
      return this.browsers.get(bot);
    },

    /**
     * Something happened to a bot's browser that an answer asked for earlier cannot know of: an event told of it, or the
     * person did something there. The count only grows. `browse` drops what `browser status` answers when the count is
     * no longer the one it began with, and what is known is asked for again.
     */
    moved(bot) {
      const one = this.browser(bot);
      one.epoch = nextEpoch(one.epoch);
      one.stale = true;
      return one.epoch;
    },

    /** What an event says of a bot's browser: where it is now, and whether it waits for the person. Others are nothing to it. */
    browsed(event) {
      if (event?.type !== "browser" || typeof event.bot !== "string" || !event.bot) return false;
      const one = this.browser(event.bot);
      // A look that is under way began before this, and must not undo it.
      this.moved(event.bot);
      Object.assign(one, { browser: browserOf(event.browser), known: true });
      // Another page may be of another size, and one that is closed has none.
      if (!one.browser.handover) one.viewport = null;
      this.version++;
      return true;
    },

    /** Asks how a bot's browser is and what it downloaded, unless that was just asked. True when it says something else than before. */
    async browse(botd, bot, { now = Date.now(), within = 2500 } = {}) {
      const one = this.browser(bot);
      // Another copy is asking just now: its answer is this one's too, unless something happened to the browser meanwhile.
      if (one.asking) {
        const said = await one.asking;
        return one.stale ? this.browse(botd, bot, { now, within }) : said;
      }
      if (!one.stale && now - one.at < within) return false;
      Object.assign(one, { at: now, stale: false });
      const was = JSON.stringify([one.browser, one.downloads]), began = one.epoch;
      const asking = (async () => {
        // A daemon from before there were browsers has none to tell of.
        const [status, files] = await Promise.all([botd(["browser", "status", bot]).catch(() => null), botd(["browser", "downloads", bot]).catch(() => null)]);
        // An event, or what the person did there, came while this was on its way: that is newer than this answer, which
        // would take a handover that began meanwhile off its card. It is dropped, and the next look asks again.
        if (status && sameEpoch(began, one.epoch)) Object.assign(one, { browser: browserOf(status.browser), known: true });
        if (files) one.downloads = downloadsOf(files.downloads);
        if (!one.browser.handover) one.viewport = null;
        if (JSON.stringify([one.browser, one.downloads]) === was) return false;
        this.version++;
        return true;
      })();
      one.asking = asking;
      try { return await asking; } finally { if (one.asking === asking) one.asking = null; }
    },

    /** Whether somebody should look: it has been a while, less so with work under way. */
    due(now = Date.now()) {
      if (since && now - since < LOST) return false;
      // A session at work may end its turn, or ask to be allowed something, at any moment.
      const busy = (bot) => (bot.queue?.queued ?? 0) + (bot.queue?.delivering ?? 0) > 0 || ["working", "blocked"].includes(bot.session?.status);
      return now - this.at >= (this.tasks.length > 0 || this.bots.some(busy) ? 2500 : 8500);
    },

    /** A look of the caller's own: never one that began before what the caller just did. `meet` finds the programs there are. */
    async look(botd, meet) {
      const mine = ++asked;
      since = Date.now();
      const [found, agents] = await Promise.all([ask(botd), meet?.().catch(() => null)]);
      found.agents = agents ?? this.agents;
      // It comes with the program, so once is enough.
      found.library = this.library ?? (found.settings?.coding?.packs ? (await botd(["library", "list"]).catch(() => null))?.packs ?? null : null);
      // The programs a bot can run on, and how. Asked for again when a bot is made: the person may have added one.
      found.harnesses = this.harnesses ?? (found.bots ? (await botd(["harness", "list"]).catch(() => null))?.harnesses ?? [] : null);
      if (mine === asked) since = 0;
      // One that began later has already told.
      if (mine < told) return;
      told = mine;
      this.at = Date.now();
      const said = JSON.stringify(found);
      if (said === this.said) return;
      // A daemon that began again may know what the one before did not.
      if (found.daemon?.state !== this.daemon.state && this.follow.state === "old") this.follow.state = "new";
      Object.assign(this, found, { said, version: this.version + 1 });
    },

    /** Whether something in a conversation is new to the person; null where the daemon keeps no marks. */
    unseen(conv) {
      return this.marks ? (this.marks.last[conv] ?? 0) > (this.marks.seen[conv] ?? 0) : null;
    },

    /** What an event changes about what was said and seen, before the next look says so. */
    mark(event) {
      const { marks } = this, { conv, type } = event;
      if (!marks) return;
      const [name, seq] = type === "entry" && said(conv, event.entry) ? ["last", event.entry.seq] : type === "seen" ? ["seen", event.seq] : [];
      if (!name || !(seq > (marks[name][conv] ?? 0))) return;
      this.marks = { ...marks, [name]: { ...marks[name], [conv]: seq } };
      this.version++;
    },
  };
  store.follow = follower((event) => { store.mark(event); store.browsed(event); });
  return store;
}

/** The one that all copies of this mod share. */
export const everyone = lookout();
