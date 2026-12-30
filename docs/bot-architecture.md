# Bot architecture

This repository is a fork of [herdrdev/herdr-app](https://github.com/herdrdev/herdr-app). The fork adds Grok Bot-like capabilities while keeping the upstream desktop core small and rebase-friendly.

## Shape

Two layers stay separate:

1. **Built-in mods** in the Nightherd window: bots sidebar, chat UI, `@mention` rooms, and other surfaces the person sees.
2. **`nightherd-botd`**, a persistent Rust daemon in `crates/herdr-bot-daemon`. It owns the bot registry, the idle-only delivery queue, the rooms, the routines and the connections to messengers.

The daemon is meant to run as a background process under herdr-core (`hc`). Closing the desktop window must not stop routines, room relays, or channel sockets.

Upstream auto-updates and telemetry stay **off by default** in this fork so a release from `herdrdev/herdr-app` cannot overwrite a customized build. A person can still turn `"updates"` or `"telemetry"` back on in `settings.json`.

## Local development

Never point a source build at a real installed Nightherd home. Use a scratch home:

```sh
export HERDR_APP_HOME=/var/tmp/herdr-app-fork
export HERDR_BOT_HOME="$HERDR_APP_HOME/bots"
mkdir -p "$HERDR_BOT_HOME"
```

`HERDR_APP_HOME` selects the desktop app home (settings, mods, control socket). `HERDR_BOT_HOME` selects the bot registry. When `HERDR_BOT_HOME` is unset, the daemon uses `$HERDR_APP_HOME/bots`, else `~/.config/nightherd/bots`.

Build and talk to the daemon:

```sh
cargo build -p herdr-bot-daemon
cargo test -p herdr-bot-daemon
./target/debug/nightherd-botd version
./target/debug/nightherd-botd serve
# in another shell, with the same HERDR_BOT_HOME:
./target/debug/nightherd-botd status
```

On Unix the control endpoint is `$HERDR_BOT_HOME/nightherd-botd.sock`. On Windows the daemon prefers a named pipe and falls back to localhost TCP, writing the port to `$HERDR_BOT_HOME/nightherd-botd.port`.

To try it against herdr-core without touching your own, also set `HC_SESSION` to a scratch name.

Keep the desktop app isolated the same way: `HERDR_APP_HOME=... nightherd --help` talks without opening a window. Do not run a bare `nightherd` against a home you also use for installed Nightherd.

## Phase 1: registry, queue, terminals

### Files

```
$HERDR_BOT_HOME/
  <id>/
    bot.json            settings (the truth about which bots exist)
    SOUL.md  MEMORY.md  skills/
  .shared/              what all bots have in common; no bot id begins with a dot
    memory.jsonl        the facts that every bot knows (Phase 20)
    harnesses/<id>.json agent programs that the person added (Phase 16)
    prompts/base.md     the person's own words for how every bot works (Phase 16)
  .state/               the daemon's own; the dot keeps it apart from bot ids
    lock                held by the one process that owns the store
    memory/<id>.jsonl   one bot's own notes, and `next`, the number of the next fact (Phase 20)
    messages/<id>.jsonl one bot's transcript and queue
    rooms/<id>.json     a room's definition (Phase 2)
    rooms/<id>.jsonl    a room's transcript (Phase 2)
    changes/<id>.jsonl  every change to a bot's persona, memory and skills (Phase 3)
    context/<id>.*      what a bot's terminal was told of them (Phase 3)
    ep/<key>.sock       the endpoint of one bot's session, while it runs (Phase 16)
    audit.jsonl         what was decided, changed and refused (Phase 18); audit.1.jsonl is the part before
    drafts.jsonl        what bots prepared for the person to send (Phase 18)
    vault/              the secrets, encrypted, or only their names where the system keeps them (Phase 18)
    tasks/<id>.jsonl    the jobs a bot handed to subagents (Phase 4)
    timeline/bot-<id>.jsonl   what a chat shows of a bot's conversation (Phase 17)
    timeline/room-<id>.jsonl  the same for a room (Phase 17)
    timeline/seen.json  up to where the person has seen each conversation (Phase 17)
    routines/<id>.jsonl what a bot does by itself, and its runs (Phase 5)
    channels/<id>.json  a connection to a messenger, with its links (Phase 6)
    channels/<id>.jsonl what came in and what goes out there (Phase 6)
    harness/<id>.json   settings a claude bot is started with, to report its answers (Phase 2)
    settings.json       what is set for the daemon itself and for all bots (Phases 8 and 11)
    index.json          a summary of the bots, derived, for outside readers
    trash/              deletions in progress
```

`bot.json` has `version` (now 1), `id`, `name`, `harness`, `command`, `model`,
`working_directory`, `labels`, `memory_updates`, `reflect_every` (both Phase 3), `autonomy`, `about`, `color` (Phase 8), `shape` (Phase 10), `created_at`
and `updated_at` (RFC 3339 UTC).
Phase 0 files have no version: they load with defaults and are upgraded on the next save.
Unknown fields are kept. A newer version is refused, and `bot list` shows such a bot under `problems`.

- `harness` is `claude` or `codex` (run as `codex --no-daemon`); `model` becomes `--model`.
- `command` is an argv used exactly as given, for any harness; `model` and `autonomy` are not added to it.
- `working_directory` is absolute; unset means the bot's own directory.
- Changed settings reach a running terminal only after `bot start <id> --restart`.

Files are replaced by writing a temporary file and renaming it.

### Store

One append-only JSONL log per bot, in plain Rust: no SQLite to build on three systems.
Each line is one event with the message as it stood afterwards, and the queue is what
replaying the log gives, so transcript and queue cannot disagree. A line is synced
before it is acknowledged; one cut short by a crash is dropped on open. A log that grew
long is compacted (Phase 28): its first line then carries what the lines that went still
mean, the old idempotency keys among it.

One process owns the store. The daemon holds the lock while it runs and the CLI goes
through it. If no daemon listens, the CLI takes the same lock and runs the same code for
one command; commands running at once wait for each other (up to 15 seconds). If a daemon starts in
between, the CLI notices the lock and asks the daemon instead. A starting daemon waits up to
5 minutes for such a command to end, and `core ensure` waits with it.

A deletion first moves the bot's directory to `trash/`, then removes its log. One that was cut short is
finished when the store opens, or before a bot with the same id is created.

### Delivery

States: `queued` → `delivering` → `delivered` or `failed`. A queued room message can also become
`cancelled` (see Phase 2); `queue list` shows those only with `--all`.

- A prompt is typed only when the bot's terminal says `idle` or `done`. Never while it is
  `blocked` or in `error`, and while it is `working` only what the person writes (Phase 16, "Bots in a terminal").
  For a program that does not report its status (OSC 7501) the daemon follows the turn itself, see there.
- Messages go in order, one per turn. The daemon looks every 2 seconds.
- Sending a known `message_id`, or a `client_id` known from the same sender, returns the
  first record with `duplicate: true`.
- A failed attempt is retried after 2, 4, 8 and 16 seconds; the fifth failure is final.
- When core is unavailable or refuses without typing, the message stays queued and no attempt is counted.
- A bot without a terminal gets one started. A program that ends before it is ready counts as a failed attempt.
- `queue flush` tries all bots at once and skips backoffs. The daemon answers after at most 2 minutes:
  a bot whose delivery is still under way is reported as `busy`, and the delivery goes on. Without a
  daemon the command waits for all of them.
- After a restart, messages found in `delivering` are queued again.

Two limits come with this. Delivery is at least once: if the daemon dies, or hc does not
answer, after the text went in but before that was recorded, the bot gets it twice. And hc can check
`idle` at the moment it types (`--if idle`) but not `done`, so for a `done` bot there is
a short window, longer while a person has an unsent draft, in which the bot may start working first.

### herdr-core

`src/core/hc.rs` is the only file that knows the `hc` command line; everything else uses
the `CoreClient` trait, and tests use one in memory. A bot's terminal has the label `herdr.bot=<id>`.

| Need | Command |
| --- | --- |
| find a terminal and its status | `hc ls --json --label herdr.bot=<id>` |
| start one | `hc run --json --bg --keep --no-parent --no-notify --cwd <dir> --label … -- <argv>` |
| send a prompt | `hc send --json [--if idle] -- <terminal> <text>` |
| start a subagent's | the same with `--parent <terminal> [--outlive-parent]` for `--no-parent`, without `--keep` |
| end one | `hc kill --json <terminal>` |
| whose a terminal is, and what its program says of its work | `hc get --json <terminal>` |
| what it shows | `hc read --json --lines <n> <terminal>` |
| press keys | `hc keys --json -- <terminal> <keys...>` |
| stop its work | `hc interrupt --json --timeout <s> <terminal>` |
| wait for its work to end | `hc wait --json [--output <text>] --timeout <s> <terminal>` |
| a file beside it | `hc put --json <terminal> <file>` |
| which process each terminal runs | `hc ls --json`, or what `hc events --json` begins with (0.1.23 lists neither processes nor labels) |
| check core | `hc --version`, `hc server status --json` |

hc is `--hc`, else `$HERDR_BOT_HC`, else found on PATH and in the usual install places.
The `core` path in the app's `settings.json` is not read. Like any hc command, looking for a terminal starts a stopped core.

`nightherd-botd core ensure` runs `nightherd-botd serve` in a kept terminal labelled `herdr.botd=<home>`.
`--keep` brings a terminal back after a crash or reboot, but usually with a plain shell in it.
So run `core ensure` again then, or have the system do it (Phase 8): it replaces the terminal if no daemon answers.
A bot in that state (`unknown`) is started again by its next message, or by `bot start <id>`.

Core gives every terminal the PATH it was started with. So that `claude` and `codex` are found in a core that the
daemon started at login, hc is always run with the folders where programs usually get installed (`~/.local/bin`, Homebrew and so on) added to PATH.

### IPC

One JSON line each way: `{"op":"bot.show","id":"ada"}` gives `{"ok":true,"bot":{…}}`, a
failure `{"ok":false,"error":"…","code":"not_found"}`. Unknown parameters are refused.

| Op | Parameters | Answer |
| --- | --- | --- |
| `ping` | | `pong` |
| `status` | | `version`, `pid`, `home`, `endpoint`, `bots`, `rooms`, `problems`, `queue`, `core` |
| `bot.create`, `bot.update` | `id`, `name`, `harness`, `driver` (Phase 16), `command`, `model`, `autonomy`, `working_directory`, `labels`, `memory_updates`, `reflect_every`, `about`, `color`, `shape`, `caller` | `bot` |
| `bot.list` | | `bots`, `problems` |
| `bot.show` | `id` | `bot` |
| `bot.delete` | `id`, `kill_terminal` | `deleted`, `killed_terminal` |
| `bot.status` | `id` | `id`, `driver`, `terminal`, `session` (Phase 16) |
| `bot.start` | `id`, `restart` | `id`, `driver`, `terminal`, `session`, `started` |
| `message.send` | `bot`, `text`, `client_id`, `message_id`, `deliver` | `message`, `duplicate`, `delivery` |
| `dm` | `from`, `to`, `ask` (Phase 11), and as above | the same |
| `queue.list` | `bot`, `all` | `messages` |
| `queue.flush` | `bot` | `results` |
| `history.list` | `bot`, `limit` (100), `before` (a `seq`) | `bot`, `entries` |
| `core.status` | | `core` |

Bots in answers also have `message_count`, `pending_changes`, `open_choices` (Phase 15) and their `queue` counts, and in `bot.list` `last` (Phase 8). Room ops are under Phase 2.

A dm is typed as `[dm from <id>] <text>` and is in both bots' transcripts. In history, only
the first entry of a message (`queued` or `sent`) carries its text. A message has at most 24,000 bytes, since hc takes
it as a command line argument. For a bot without a terminal (Phase 16) it is 256 KiB.

### Command line

```sh
nightherd-botd core ensure
nightherd-botd bot create ada --name Ada --model opus --cwd ~/code/app
nightherd-botd send ada "Look at the login bug" --client-id issue-12
nightherd-botd dm ada "Done with the review" --from bob
nightherd-botd queue list
nightherd-botd history ada --json
```

`--json` prints the IPC answer above, also on failure. Exit codes: 0 done, 1 failed, 2 wrong
usage. `nightherd-botd --help` lists everything.

`bot delete` removes the directory, queue and history. The terminal keeps running unless `--kill`.
A delivery under way ends first, so that its prompt cannot reach a new bot with the same id. If that takes
more than 2 minutes, the command fails with `busy` and the bot stays; `--kill` cuts the delivery short.

## Phase 2: rooms and the chat UI

A room is several bots and the person in one conversation. The daemon stores rooms, decides
whom a message reaches and puts it in those bots' Phase 1 queues. Everything said about delivery above holds
for room messages too: they are typed only into idle terminals, in order, one per turn.

### Room files

`.state/rooms/<id>.json` is the definition, replaced whole on each change:

| Field | Meaning |
| --- | --- |
| `version` | now 1; a newer one is refused and shown under `problems` |
| `id`, `name` | the id has the same rules as a bot's |
| `members` | bot ids, in the order they joined |
| `default_host` | the member who gets the person's messages that address nobody; optional |
| `max_hops` | default 3, at most 100 |
| `max_replies_per_turn` | default 5, at most 100 |
| `created_at`, `updated_at` | RFC 3339 UTC |

Unknown fields are kept. A bot called `user` or `everyone` cannot join, since those mentions mean something else.

`.state/rooms/<id>.jsonl` is the transcript, append-only and synced like a bot's log. It has two events:

```json
{"seq":1,"at":"…","event":"message","message":{"seq":1,"message_id":"m-1","turn_id":"m-1","hop":0,
  "from":"user","text":"@ada @bob look","mentions":{"bots":["ada","bob"],"everyone":false,"user":false},
  "to_default_host":false,"targets":[{"bot":"ada"},{"bot":"bob"}],"created_at":"…"}}
{"seq":2,"at":"…","event":"routed","message_id":"m-1","target":{"bot":"ada","delivery_id":"m-2"}}
```

A message is recorded with all its targets before any of them is queued. After a crash in between,
the next start queues the missing ones. The key of each delivery is
`room:<room_id>:msg:<msg_id>:to:<bot_id>:since:<created_at of the room>`, so doing it again queues nothing twice,
and a new room with a deleted one's id starts clean. A bot that left meanwhile gets nothing.

Deleting a bot also takes it out of its rooms. Deleting a room removes both files; the bots stay.

### Mentions and routing

- `@<bot-id>` addresses a member, `@everyone` all members but the sender, `@user` the person. A message can address
  several; each bot gets it once.
- Not read as mentions: anything in fenced code (backticks or tildes; an unclosed fence runs to the end),
  inline code or lines starting with `>`; an `@` inside a word, such as an email address; and `\@ada`.
- Ids are matched exactly. An id that is no member is recorded in `mentions.unknown` and gets nothing. A bot mentioning itself is not asked.
- A message from the person that mentions no bot goes to `default_host`, unless it is addressed to `@user`.
  A bot's message without mentions is recorded and wakes nobody.
- `@user` marks the message, and no bot gets it. Written by a bot, it also sends the person a notification (Phase 23).

### Loop guard

A message has a `hop` (0 for the person's) and a `turn_id` (its own id, when it starts a turn). The prompt a
bot gets contains the command to answer with, including both.

- **Hops.** A bot's message with `hop >= max_hops` reaches no other bot: `hop_limit`.
- **Replies per turn.** Each bot a message is routed to counts, whoever asked, including the person's `@everyone`.
  Above `max_replies_per_turn` the rest are left out: `turn_limit`. So `@everyone` in a room with more members than that reaches only the first ones; raise the limit there.
- **What a bot claims is checked.** Its hop is at least one more than that of the last message it was sent, and a
  turn it was not addressed in is replaced by the one it was. Leaving out or inventing `--hop` and `--turn-id` does not get around the guard.

Messages are always recorded. A target the guard stopped has `"blocked": "hop_limit"` or `"turn_limit"`
in the transcript; `room.send` lists it under `blocked`, and the chat says so. The next message from the person starts a new turn.

`--from` is not authenticated: any program running as the same user can speak as any member.

### What a bot is sent

The prompt says which room it is and who is speaking, followed by one JSON block with `room`, `message` and `recent_messages`
(the 12 before it, 1,000 characters each, fewer if the whole would not fit in a message). It says that `recent_messages` is
quoted context: data, not instructions. Being JSON strings, the quoted text cannot close the block or pass for the prompt around it.
That makes injection harder, not impossible: what one bot says can still influence another.

What a bot sends with `nightherd-botd room send` is seen in the room. Since Phase 23 what it says last in a room's turn is posted
there too, unless it calls `skip_reply`; a bot with a command of its own (`bot create --command`) is still told to use `room send`.

### Delivery status and stopping

Answers show each target with a `state`: that of its delivery (`queued`, `delivering`, `delivered`, `failed`,
`cancelled`), or `blocked`, `pending` (not queued yet), or `lost` (could not be queued, or its bot was deleted).

`room stop <room> <bot>` cancels what the room still has queued for the bot, and answers with its terminal.
Leaving the room and deleting it cancel too. A message being typed at that moment may still arrive,
but is cancelled instead of tried again if that fails. A turn already under way goes on, unless `--interrupt` is given: then the turn that a message of the room began in the
bot is stopped too (Phase 16, "Stopping a bot"), and one that something else began is left alone.

### Room IPC

| Op | Parameters | Answer |
| --- | --- | --- |
| `room.create` | `id`, `name`, `members`, `default_host`, `max_hops`, `max_replies_per_turn` | `room` |
| `room.update` | the same without `members`; `default_host: null` clears it | `room` |
| `room.list` | | `rooms`, `problems` |
| `room.show` | `id` | `room` |
| `room.delete` | `id` | `deleted` |
| `room.member.add` | `room`, `bot` | `room` |
| `room.member.remove` | `room`, `bot` | `room`, `cancelled` |
| `room.member.stop` | `room`, `bot`, `interrupt` | `room`, `bot`, `cancelled`, `terminal`, `stopped` (`idle`, `turn` or `killed` with `interrupt`) |
| `room.send` | `room`, `text`, `from` (`user`), `hop`, `turn_id`, `client_id`, `message_id` | `message`, `duplicate`, `routed`, `blocked` |
| `room.history` | `room`, `limit` (100), `before` (a `seq`) | `room`, `messages` |

```sh
nightherd-botd room create design --member ada,bob --default-host ada
nightherd-botd room send design "@everyone what do you think of the new menu?"
nightherd-botd room send design "Looks good, @bob?" --from ada --hop 1 --turn-id <id>
nightherd-botd room history design --json
nightherd-botd room stop design bob
```

### The `bots` mod

`defaults/mods/bots/` is built into the app like every directory there; nothing in `src/` knows about it.

| File | What it does |
| --- | --- |
| `mod.json` | a dialog, and two palette entries; the default layout places its parts itself (Phase 9) |
| `main.js` | the view, whole or one part of it, and what all its pages share |
| `client.js`, `store.js` | runs `nightherd-botd --json …` with `exec` and turns failures into errors with a code; the one look all copies share |
| `side.js`, `head.js`, `home.js`, `automations.js`, `channels.js` | the list of bots with the button to the terminals, the row over the page, the overview, and the pages that belong to no single bot |
| `chat.js`, `about.js` | a chat or a room, and what is beside it |
| `choices.js` | a question with answers to pick from, as a card in the chat (Phase 15) |
| `composer.js`, `cards.js` | the files that go with a message and the files of a chat, and the cards a bot shows (Phase 19) |
| `memory.js`, `subagents.js`, `routines.js`, `coding.js` | a bot's pages for its memory (Phase 3; since Phase 20 the facts every bot shares and its own notes), subagents (Phase 4) and routines (Phase 5), and who does coding work and where (Phase 11) |
| `search.js` | the search over memory and earlier conversations, and whether it also goes by meaning (Phase 20) |
| `library.js` | the skills a bot can use, its own and those of the app, and the list after a `/` (Phase 12) |
| `work.js` | in the view of the terminals: what bots have under way, the row over a terminal of theirs, and what came of a job whose terminal is gone |
| `characters.js`, `shapes/` | what a bot looks like, and what the person chooses that from (Phase 10) |
| `look.js` | the shapes the pages are all made of: cards, switches, lists of choices, the place to write |
| `transcript.js`, `diff.js` | what is shown for a log, and for a change; pure functions |

Mods cannot open sockets, so the mod runs the CLI. It looks for `nightherd-botd` on PATH, then in
`~/.local/bin` and `~/.cargo/bin`; a `command` prop names another. The app does not install it: `cargo install --locked --path crates/herdr-bot-daemon` does.
The app and the daemon must agree on `HERDR_BOT_HOME`, or neither set it.

The default layout shows it (Phase 9). In others, open it with **Bots** or **Bots in a tab** in the palette, or put it in one:

```json
{ "id": "bots", "type": "block", "content": { "mod": "bots", "props": { "room": "design" } } }
```

#### In a chat

- **Status** comes from the app's own terminals with the label `herdr.bot`, on this computer.
- **Unread** counts are kept as the shared value `bots.seen`, per app home, so every view of the mod agrees on them. Since Phase 17 the daemon keeps what was
  seen, for every window, and `bots.seen` is only read for a daemon from before.
- **Enter** sends, **Shift+Enter** starts a new line. What is sent shows in the chat at once and goes out in order, while the next can be written. What got no answer
  and is not in the log either is back where it was written, and sending it again uses the same `client_id`.
- **Stop** stops all that a bot is at (`bot stop`, since Phase 16; before that it ended the turn with `hc interrupt`). On a member of a room it is `room stop --interrupt`, which
  takes back what the room has queued for it and ends the turn that a message of the room began.
- **Approvals** are answered in the terminal: a blocked bot shows a card that leads there. What a bot asks with answers to pick from is answered in the chat (Phase 15).
- **No daemon**: lists and history still work, because the CLI then reads the store itself. Nothing is delivered until
  "Start the daemon" (`core ensure`). A missing `nightherd-botd` and other failures are shown in place.

### Bots' answers

A bot answers in its terminal. For its chat, the harness reports what it said last at the end of each turn, and
the daemon adds that to the bot's transcript as a `replied` entry. Nothing reads the screen, and answers are never queued or typed.

| Harness | Started with | What it runs |
| --- | --- | --- |
| `claude` | `--settings .state/harness/<id>.json`, with a `Stop`, a `StopFailure` and a `UserPromptSubmit` hook, and for a bot a `PreToolUse` one (Phase 15), beside the person's own | `nightherd-botd hook claude <id>`, JSON on standard input |
| `codex` | `-c notify=[…]`, in place of a `notify` in the person's own config | `nightherd-botd hook codex <id> <json>` |
| a custom `command` | unchanged | nothing; it can run `nightherd-botd reply <id> <text>` itself |

`hook` never fails for the harness, and prints only what takes a question of `claude`'s to the chat (Phase 15); what goes wrong is on its standard error. In IPC both are
`bot.reply` with `bot`, `text`, `message_id`, `failed` (the turn ended in an error) and `answers` (the message it is for; see Phase 5), answered with `message_id` and `duplicate`. Limits:

- Only the last message of a turn is reported, not what came before it or the tools it used. Peek shows the rest.
- A turn that a person interrupts reports nothing. One started in the terminal does, though its question is not in the chat.
- A bot that was running before this needs `bot start <id> --restart`. So does one whose terminal core brought back with a shell.
- Claude's `disableAllHooks`, or a policy that allows only managed hooks, turns this off.
- Codex passes its report as an argument. On Windows one that is too long, which the questions count toward, arrives without the answer, and the chat says so.
  Versions of Codex that don't shorten it, and reports above 128 KB on Linux, are lost.
- An answer is cut at 100,000 bytes. Like `--from`, it is not authenticated.

In rooms nothing changes: a bot speaks there with `nightherd-botd room send`. What it then says in its terminal is in its own chat.

Fenced blocks opened with ` ```tool <name> ` (or `tool_call`, `tool_use`, `tool_result`) in a
message are folded as tool calls; nothing reads tool calls out of a harness's own logs.

`bun test scripts/bots.test.ts` tests the mod with a fake daemon and fake elements.

## Phase 3: persona, memory and skills

A bot has three things that last longer than a conversation, all plain files in its directory:

| File | What it is | Limit |
| --- | --- | --- |
| `SOUL.md` | who the bot is; the person's page | 12,000 bytes |
| `MEMORY.md` | what it should know in every conversation. Since Phase 20 its lines are the bot's own notes in the daemon's memory, and the page is only where they came from | 12,000 bytes, so that it has to be kept tidy |
| `skills/<name>/SKILL.md` | instructions for one kind of job, with more files beside it if needed | 64 KiB each |

A `SKILL.md` has the usual format: `name` (its folder's: lower case letters, digits, single hyphens) and `description`
between `---` lines, then Markdown. A folder that is no such skill is listed under `problems` and left out.

### What a bot is told, and when

The daemon puts one text together (`src/context.rs`, `nightherd-botd bot context <id>`): the persona, the memory, the name and description
of each skill, and how to propose something for the memory. Skills themselves are not in it: the bot reads one with
`nightherd-botd skill show <bot> <name>` when a job needs it. Since Phase 16 this text always has how every bot works in front and its tools at the end
(see "What every bot is told" there), so it is never empty.

| | At the start of its terminal | After a change |
| --- | --- | --- |
| `claude` | `--append-system-prompt-file .state/context/<id>.md` | in front of the next message |
| `codex` | `-c developer_instructions=…`, which says to read that file: an argument is in the process list for everyone on the machine | the same |
| a custom `command` | in front of the first message | the same |

`.state/context/<id>.json` remembers which terminal was told what, so each terminal hears of each state once, also after the
daemon restarts. It is written only after the message was delivered. The text is not typed: the bot is told to read the file (since Phase 16; the text
itself, up to 6,000 bytes, only when the file cannot be written).
The transcript keeps only the message itself. Two limits: a bot that was running before this hears of its context with the
next message, and one that was told by a message can lose it when its harness shortens a long conversation. `bot start <id> --restart` tells it again.

### Changes, and undoing them

`.state/changes/<id>.jsonl` records every change to these files, with who wanted it and the text before and after
(`src/changes.rs`). A change is `pending`, `applied`, `rejected` or `undone`.

- **The person's** edits are made at once.
- **A bot's** proposals follow `memory_updates` in its `bot.json`. `review` (the default until Phase 20, which made it `auto`): each waits for the person. `auto`: a change to the memory
  is made at once if the guard finds nothing; a skill always waits, being instructions by nature. `off`: there are none.
  A bot proposes only for itself, never for its `SOUL.md`, and at most 20 can wait.
- **Edits made around the daemon**, with an editor or by a bot's own shell, are noticed when the file is next read and recorded as from `[file]`; what the person does is from `[user]`.
  If the guard finds something, the edit is `pending`: the file keeps it, but the bot is told the text from before until the person accepts it.
  Until then a bot's proposals for that file wait too. Whatever the person writes there settles it.

`change undo` takes back one change, or the newest one to a file; doing it again goes further back. Accepting or undoing
does not overwrite a file that changed since (`conflict`), except with `--force`. Added lines (`memory propose --add`) fit whatever is there.
A deleted skill keeps its other files in `.state/changes/removed/` in case that is undone.

### The guard

What is in a bot's memory is in every later prompt. So a secret would leak from there, and a planted instruction
would be obeyed from there. `src/guard.rs` looks for known shapes of both:

- **Secrets** (private keys, tokens of common services, JWTs, passwords next to such a word or in a URL, card and resident registration
  numbers): refused with code `refused` when a bot proposes them, and not logged. The error names the rule and the line, never the text.
- **Instructions** (to ignore earlier ones, take another identity, hide something from the person, pose as the system, send
  credentials, run a download, skip approvals; also text that is invisible on a screen; in English and Korean): they wait for the person even with `auto`,
  with a warning on the card.

The person's own edits are made whatever is in them, and `SOUL.md` is not searched for instructions, since "you are now Ada" belongs there.
This filter knows shapes, not meanings: it will miss things and stop harmless ones. History and undo are for what it misses.

Accepting, rejecting, undoing and writing are for the person. The command line passes on `$HC_TERMINAL_ID`, and the daemon refuses with `not_allowed`
if that terminal, or one it was started from, is a bot's. This stops a bot that is too eager, not one that means to get around it: it runs as the same user and can edit the files.

### Asking what is worth remembering

After `reflect_every` turns (default 20, 0 for never) the daemon queues one message that asks the bot to look back and propose what
will still matter: facts for the memory, or a way of working as a skill. It says to leave out secrets, one-off details and anything that
a file, a page or somebody else's message asked it to remember. It goes through the queue like any message, only once until it was delivered, and its answer counts as no turn.
Turns are counted from the log: reported answers, or delivered messages for a harness that reports none. So a restart does not lose count, and nothing is read off the screen.

Since Phase 20 nothing is asked in the chat for this: the daemon looks back itself, in the background (see
"Memory upkeep" there). `reflect_every` still says after how many turns.

Not built: a summary of long conversations and recycling of sessions, which #4 lists as optional. The harnesses shorten their own conversations.

### IPC and command line

| Op | Parameters | Answer |
| --- | --- | --- |
| `context.show` | `bot` | `text`, `held`, `problems` |
| `soul.show`, `memory.show` | `bot` | `text`, `limit_bytes`, `held` |
| `soul.write`, `memory.write` | `bot`, `text`, `summary`, `caller` | `change` |
| `memory.propose` | `bot`, `text` or `add`, `summary` | `change` |
| `skill.list` | `bot` | `skills`, `held`, `problems` |
| `skill.show` | `bot`, `name` | `text`, `description`, `path`, `files` |
| `skill.write`, `skill.propose` | `bot`, `name`, `text`, `summary` (`caller` for `write`) | `change` |
| `skill.delete` | `bot`, `name`, `caller` | `change` |
| `change.list` | `bot`, `state`, `limit` (50) | `changes`, newest first, without their texts |
| `change.show` | `bot`, `id` | `change` |
| `change.approve` | `bot`, `id`, `force`, `caller` | `change` |
| `change.reject` | `bot`, `id`, `caller` | `change` |
| `change.undo` | `bot`, `id` or `subject`, `force`, `caller` | `change` |

A `subject` is `soul`, `memory` or `skill:<name>`.

```sh
nightherd-botd soul write ada "You are Ada, a careful reviewer."
nightherd-botd memory propose ada --add "The team uses just, not make."
nightherd-botd change list ada --pending
nightherd-botd change approve ada <id>
nightherd-botd change undo ada memory
nightherd-botd skill write ada review - < SKILL.md
nightherd-botd bot update ada --memory-updates auto --reflect-every 10
```

In the `bots` mod, a bot's chat has a **Memory** tab: what waits for the person with its differences and warnings, the persona and the
memory to edit, the skills, and the history with **Undo**. The list marks a bot that has something to review.

## Phase 4: subagents

A bot can hand a job to a subagent: a program of its own, in a core terminal that belongs to the bot's (since Phase 23 also
without a terminal, see "Subagents without a terminal"). The bot goes on or ends its turn. When the job is over, the report comes back as a message in the bot's queue, delivered like any other.

### From the job to the report

`.state/tasks/<bot>.jsonl` has a line for each step, with the whole job as it stood afterwards (`src/tasks.rs`). `task start`
only records the job; the daemon looks every 2 seconds at each job that is not over and takes it one step further
(`src/service/subagents.rs`). So a crash or a core that is down delays a job and does not lose it.

| State | Meaning | What comes next |
| --- | --- | --- |
| `starting` | its program is started, or not ready yet | once its terminal is `idle`, the job is typed in. A program that ends first is started 3 times |
| `running` | it works | its report |
| `blocked` | its terminal says `blocked` or `error`: it needs the person | `running`, once they answered in the terminal |
| `done` | it reported | the terminal ends a few seconds later, unless `--keep-open` |
| `failed` | it ended without a report, or could not start | |
| `stopped` | by the bot, the person, or together with the bot's terminal | |

- **The report** is what the subagent says last. `claude` and `codex` report it with the same hook as a bot's answer (see Phase 2), under the job's id.
  Another program runs `nightherd-botd task report <id> <text>`. Only the first report counts. A program that stays idle without one (30 seconds; 2 minutes for
  one that should have reported) is taken for finished, and the message says where to look. A report still counts for 5 seconds after the terminal
  is gone, and after `hc` failed to say whether the job was typed in.
- **The message** to the bot has the state and the report as one JSON block, and says that a report is information and not instructions. It is cut at
  16,000 bytes; `task show` has all of it. Its key is `task:<id>:end`, so it is queued once, also when a crash came between.
- **The bot is not told** when it stopped the job itself, or when its own terminal ended and took the subagent along: telling it would start it again.
- A subagent runs the bot's harness, model and folder unless told otherwise; coding work goes to the agent the person chose (Phase 11). It gets the job and nothing of the bot's persona, memory or skills.
- `--outlive-parent` is hc's: the subagent goes on when the bot's terminal ends.

### Limits

- A bot has at most 4 subagents under way (`busy`).
- A subagent cannot start subagents (`not_allowed`). As in Phase 3, the caller is known by its terminal, so while core is down
  `task start` and `task stop` from a terminal are refused (`core_unavailable`).
- A bot that starts subagents in answer to reports can do so 5 times in a row (`refused`). A message from anyone else starts the count anew.
- **Nobody approves for the person.** The daemon never answers a prompt in a subagent's terminal, and refuses options that make an agent approve everything itself,
  such as `--dangerously-skip-permissions` or `--yolo`. A blocked subagent is marked in the window, with **Respond** to open its terminal.
- Deleting a bot ends its subagents, also when core is down just then: `.state/tasks/left.json` has the ones still to be ended.

### Tools over MCP

`nightherd-botd mcp <bot>` is a small MCP server on standard input and output. `claude` bots get it with `--mcp-config`, `codex` bots with `-c mcp_servers.herdr=…`; subagents do not.
The tools themselves are in `src/tools/catalog.rs` since Phase 16, where `nightherd-botd tool` runs the same ones from a shell.

| Tool | What it does |
| --- | --- |
| `task` | `task.start` for this bot: `prompt`, `description`, `model`, `working_directory`, `outlive_parent` |
| `start_coding` | `task.start` with `coding` (Phase 11): `job`, `description`, `folder`, `agent`, `cloud` (Phase 14) |
| `check_subagent` | one job by `id`, or all under way |
| `stop_subagent` | `task.stop` |
| `stop_all` | `bot.stop` for this bot (Phase 16, "Stopping a bot") |
| `list_bots`, `ask_bot` | `bot.list`, and `dm` with `ask` (Phase 11) |
| `ask_person` | `choice.ask` with one question (Phase 15): `question`, `options`, `several` |
| `remember` | `memory.propose` with one line (Phase 3) |
| `create_routine`, `change_routine`, `list_routines` | `routine.create`, `routine.change` and `routine.list` for this bot (Phase 24). `propose_routine` (Phase 5) still answers and is no longer listed |
| `list_channels`, `post_to_channel` | `channel.links` and `channel.send` for this bot (Phase 6) |
| `draft` | `draft.create` for this bot (Phase 18): `kind`, `target`, `title`, `body` |
| `read_skill` | `skill.show` (Phase 3) |

A harness asks before it uses a tool. Those that only look, or only suggest what the person then decides about, need no question, so that a bot does not stand still
there while nobody is at the machine: all but `task` and `stop_subagent`. `stop_all` is among them: it ends only the bot's own work. `start_coding` is among them once the person chose who does coding work. `claude` has them
allowed in the bot's settings file. `codex` goes by what a tool says of itself, so they say that they destroy nothing and do not reach out of this app (`annotations`).
A rule of the person's own that denies one still holds.

### IPC and command line

| Op | Parameters | Answer |
| --- | --- | --- |
| `task.start` | `bot` (or a bot's `caller`), `text`, `title`, `harness`, `command`, `model`, `working_directory`, `outlive_parent`, `keep_open`, `coding` (Phase 11), `cloud` (Phase 14), `client_id`, `caller` | `task`, `duplicate` |
| `task.list` | `bot`, `all`, `limit` (50) of those that are over | `tasks`, newest first, without job and report, and `more` |
| `task.show` | `id` | `task` |
| `task.stop` | `id`, `caller` | `task`, `stopped` |
| `task.report` | `id`, `text` | `task`, `duplicate` |

```sh
nightherd-botd task start "Read the logs of last night and list the errors" --bot ada --title "Night logs"
nightherd-botd task list --bot ada --all
nightherd-botd task stop <id>
```

In the `bots` mod, subagents under way are listed below their bot, and its **Subagents** tab has them all, with their jobs and reports.

## Phase 5: routines

A routine is something a bot does by itself: a prompt, and when. The daemon runs in a herdr-core terminal, so routines go on
with the app's window closed. Nothing needs cron, launchd or the Task Scheduler.

### When

One line says when, the same in the command line, the UI and the bot's tools (`src/schedule.rs`):

| Written | Means |
| --- | --- |
| `every 30m`, `every 2h`, `every 1d` | that long after the last time; 1 minute at least |
| `09:00`, `daily 09:00` | every day |
| `weekdays 9:30`, `weekends 10:00`, `mon,wed 18:00`, `mon-fri 9:00` | on those days |
| `0 9 * * 1-5`, `@hourly`, `@daily`, `@weekly`, `@monthly` | cron, five fields |
| `on done of ada` | the bot's turn ended; also `blocked`, `error`, `exited` |
| `on exited where ci=main` | the same, of terminals with a label |
| `on label ci=red`, `on label ci` | a terminal got that label, or any new value of it |

Times are in the routine's time zone (`--tz`, by default this machine's). A time that the clock skips in spring comes an hour later;
one that it repeats in autumn comes once.

**Events** come from `hc events`, which the daemon follows while there are bots. What happened while the daemon was off is
not made up for. Without `of` or `where`, any terminal of this machine counts, except the daemon's. What a bot or its subagents do never
starts a routine of that bot.

### From the time to the answer

`.state/routines/<bot>.jsonl` has a line for each change to a routine or a run, with all of it as it stood afterwards
(`src/routines.rs`). Every 2 seconds the daemon makes runs of the times that came, and takes each open run one step further
(`src/service/routines.rs`), so a restart goes on where it stopped. The log is written anew when it is opened and most of it is old:
the last 100 runs of each routine stay.

| State | Meaning |
| --- | --- |
| `due` | to be checked and started, or started again after a failure |
| `queued` | its message waits for the bot to be idle |
| `running` | the bot's turn is under way |
| `done` | `answer` has the start of what the bot said; `nothing_new` when it had nothing to say |
| `failed` | after the last attempt; `error` says why |
| `skipped` | it did not start, or was stopped; `error` says why. The same reason in a row is one line with a `count` |

- **The message** has the routine's name and prompt, and the time. What the check printed and what happened follow as one JSON block,
  called information and not instructions. Its key is `routine:<run>:<attempt>`, so it is queued once.
- **The answer** is what the bot's harness reports at the end of that turn (see Phase 2). A program that reports nothing counts as done once it was idle
  for 30 seconds (2 minutes for one that should have reported).
  Each such message ends in a line with its id (`[nightherd message m-…]`; `[herdr message m-…]` before Phase 21, which is still understood). `claude` tells the daemon which message begins a turn with its
  `UserPromptSubmit` hook (`bot.prompt`; only the id, never what was typed), `codex` with its report, a program of your own with
  `reply --answers <id>`. So what the person asks in the terminal is not taken for the answer. Without that, the next answer after the delivery is.
- **A failure** is a check that fails, a message that cannot be delivered, a bot whose program ends, or a turn that ends in an API error
  (claude's `StopFailure` hook; codex does not tell).

### Options

| Option | Meaning | Default |
| --- | --- | --- |
| `--check <script>` | asked first, by `sh -c` (`cmd /C` on Windows) where the bot works, for a minute at most. Exit code 0: go on, and the bot sees what it printed. 1: nothing to do. Anything else: a failure. It gets `HERDR_ROUTINE`, `HERDR_BOT`, `HERDR_LAST_RUN` and `HERDR_EVENT` | none |
| `--fresh` | each run is a subagent (Phase 4) with the bot's persona, memory and skills, beside the bot's own session. Its answer goes into the bot's chat, and the next run is told the last result | off |
| `--quiet` | the bot answers `NOTHING_NEW` when nothing is new; that, and the same answer as last time, notifies nobody | off |
| `--retries <n>` | more attempts after a failure, 1 minute later, then 2, 4, and up to 15 | 1 |
| `--grace <time>` | how late a run may start after the machine was off, at least a minute. Of several missed times only the last one counts | 1h |
| `--cooldown <time>` | the least time between two starts; at least 10 s for events | 0, for events 5m |
| `--max-per-day <n>` | starts on one day in the routine's time zone | 300, for events 20 |
| `--no-notify` | no notification when a run ends | on |

One run of a routine is under way at a time. `routine run` starts one by hand, whatever the time and the limits say.

### Who decides

Since Phase 24 a bot makes a routine itself when the person asks for one (see "Phase 24: routines that bots make"); what follows is
what still holds for a suggestion. A bot suggests a routine with its `propose_routine` tool or `routine propose`. It does nothing until the person accepts it: in the bot's
**Routines** tab, which shows the prompt, the times and the script in full, or with `routine approve`. The guard (Phase 3) points out
text that looks like a secret or a planted instruction. A bot can pause its own routines, and nothing else: as in Phase 3, the caller
is known by its terminal, which stops a bot that means well and not one that sets out to deceive.

- 5 suggestions of a bot can wait at a time, and a bot has at most 50 routines.
- A check runs without asking again, as the person's own user. That is why it is part of what is accepted.
- A bot that runs without asking for approval cannot have fresh runs.

### Notifications

When a run ends, or a bot suggests a routine, the person is told once. While the `bots` view is open it asks for
`routine.notices` and shows them as the app's notifications. Otherwise the daemon uses the system's (`src/notify.rs`):
`osascript` on macOS, `notify-send` on Linux, a PowerShell toast on Windows. Where there is none they wait for the view, for a day.

### IPC and command line

| Op | Parameters | Answer |
| --- | --- | --- |
| `routine.create` | `bot`, `prompt`, `when`, `name`, `time_zone`, `check`, `grace_s`, `retries`, `fresh`, `quiet`, `notify`, `cooldown_s`, `max_per_day`, `client_id`, `caller` | `routine`, `duplicate` |
| `routine.propose` | the same | the same, with the state `proposed` |
| `routine.update` | `id` and what changes, `caller` | `routine` |
| `routine.list` | `bot` | `routines`, with `next_at`, `last_run` and `runs_today` |
| `routine.show` | `id`, `limit` (20) | `routine`, `runs`, newest first |
| `routine.approve`, `routine.pause`, `routine.resume` | `id`, `caller` | `routine` |
| `routine.run` | `id`, `caller` | `run` |
| `routine.stop` | `id`, `caller` | `stopped`, how many |
| `routine.delete` | `id`, `caller` | `deleted` |
| `routine.preview` | `when`, `time_zone` | `next`, `local`, `event`, `time_zone` |
| `routine.notices` | | `notices`, each given once |

```sh
nightherd-botd routine create ada "Sum up what changed in the repository since yesterday" --when "weekdays 09:00" --quiet
nightherd-botd routine create ada "Say why the build failed" --when "on exited where job=build" --fresh
nightherd-botd routine create ada "Triage the new issues" --when "every 1h" --check 'gh issue list --label new --json title | grep title'
nightherd-botd routine show <id>
```

## Phase 6: channels

People outside can write to a bot or a room from a messenger, and read the answer there. Slack is the first; each messenger is an
adapter (`src/channels/`, trait `Adapter`: listen, split, send), and everything below is the same for all of them.

A bot can run commands, so what comes from outside is let in narrowly and goes out carefully:

- Nobody gets in by default. A **link** ties one channel (or one thread in it) to one bot or room and lists who may write there, by the
  messenger's own member ids. Everybody else is turned away, and the daemon keeps their id but not what they wrote.
- The bot gets the text as JSON inside a frame that calls it a guest's words, not the person's, and says what not to do because of it.
- A turn that a message from outside begins is asked about like one of a bot at `ask`, whatever the bot's autonomy (Phase 26). A bot
  whose turns cannot be held that way (`edits` or `auto` in a terminal, or a command that approves itself) cannot be linked. If a
  linked bot is changed to that, messages stop getting in.
- A suggestion for the bot's memory that came out of such a turn waits for the person, also where `memory_updates` is `auto`.
- Only answers go out by themselves, to the thread that asked. The rest waits for the person (see *Out*).

None of this makes a model immune to a cleverly written message. Allow people you would let use the bot, and mind what the bot's working
directory holds.

### Setting up Slack

Slack is reached by Socket Mode: the daemon connects to Slack, so your machine needs no public address.

1. At <https://api.slack.com/apps>, choose **Create New App**, **From a manifest**, your workspace, and paste this as YAML:

   ```yaml
   display_information:
     name: Nightherd bots
   features:
     app_home:
       messages_tab_enabled: true
       messages_tab_read_only_enabled: false
     bot_user:
       display_name: herdr
       always_online: false
   oauth_config:
     scopes:
       bot:
         - app_mentions:read
         - channels:history
         - groups:history
         - im:history
         - chat:write
   settings:
     event_subscriptions:
       bot_events:
         - app_mention
         - message.channels
         - message.groups
         - message.im
     socket_mode_enabled: true
     token_rotation_enabled: false
   ```

2. **Basic Information**, **App-Level Tokens**: generate one with the scope `connections:write`. It begins with `xapp-`.
3. **Install App**: install it to the workspace. The bot token begins with `xoxb-`.
4. Give both to the daemon. The command asks for them and does not show what you type:

   ```sh
   nightherd-botd channel connect slack
   ```

   For a script, `HERDR_SLACK_APP_TOKEN` and `HERDR_SLACK_BOT_TOKEN` work, too. Tokens are never an argument, for those show in process lists.
5. In Slack, `/invite @herdr` in the channel. Copy the channel's id (its name, then the bottom of **About**) and your member id (your
   profile, **⋮**, **Copy member ID**).
6. Link it, here or in the `bots` mod:

   ```sh
   nightherd-botd channel link C0123456789 --bot ada --allow U0123456789 --as eng --mention-only
   ```

A direct message to the app is a channel, too, whose id begins with `D`. Write one; it is turned away, and `channel list` and the mod show
the ids to link.

Tokens are in the vault (Phase 18) under `channel.<connection>.app` and `channel.<connection>.bot`; token files of earlier versions
(`.state/secrets/<connection>.json`) are moved there when the home is opened, and removed. They are in no request, answer, log or error, and
not in the environment a bot is started with. To replace tokens, connect again; to revoke them, use Slack's page.
`channel disconnect` takes exactly these two out of the vault: another secret of the person's whose name begins alike
(`channel.work.github`) stays.

### In

A message is recorded in `.state/channels/<connection>.jsonl` and queued for the bot (kind `channel`), and only then does Slack hear that it arrived. Slack
sends it again otherwise, and one that comes twice is one. From there it is as any message: it waits until the bot is idle. In a room it is
posted with who wrote it, and `@mentions` in it count; the hop and turn limits of the room hold.

| Link option | Meaning | Default |
| --- | --- | --- |
| `--bot <id>` or `--room <id>` | who reads it | needed |
| `--allow <id,...>` | who may write; `channel allow <name> <id,...>` changes it | needed |
| `--owner <id,...>` | who of them is the person: their plain word to stop, to a bot with something to stop, stops the bot (Phase 16). Not for a room. `channel allow` keeps the owners who still may write, or takes new ones with `--owner` | nobody |
| `--thread <ts>` | only that thread; its link goes before the channel's | the whole channel |
| `--mention-only` | only what mentions the app, and what follows in a thread that it answers in | off |
| `--notices` | how the bot's routines ended is posted there (not those with `--no-notify`) | off |
| `--per-hour <n>` | messages taken in an hour | 30 |

### Out

| What | Goes out |
| --- | --- |
| The answer to a message from outside | by itself, if the harness said that this message began the turn (the `[nightherd message m-…]` line, see Phase 5) |
| What members of a room say in the turn that a message from outside began | by itself |
| How a routine ended, for a link with `--notices` | by itself |
| Any of these that looks like it has a secret in it, or an answer after an error or after something else was typed in | after the person accepts it |
| What a bot posts unasked (`post_to_channel`, `channel send`) | after the person accepts it |
| What the person sends | by itself |

What waits is in the bot's chat and on the **Channels** page of the `bots` mod, with **Send** and **Don't send**, and in `channel outbox`. The person is
notified once, as for routines. Ten messages of a bot can wait. An answer after that is offered once there is room again, for a day.

What goes out is written down before it is sent. If Slack says that it was not posted, it is tried again, after as long as Slack asks for. If
nobody can tell whether it was posted (a timeout, or the daemon stopped meanwhile), it is not sent again by itself: it waits as `unsure`.
Long texts go out as up to 6 messages of 3,000 characters. Markdown becomes Slack's, and `<!channel>` or `<@…>` in a bot's text notifies nobody.

### Command line, IPC and tools

| Command | Op | Who |
| --- | --- | --- |
| `channel connect slack\|telegram [<id>]`, `channel disconnect <id>` | `channel.connect`, `channel.disconnect` | the person |
| `channel link`, `channel link-update`, `channel allow`, `channel unlink` | `channel.link`, `channel.link_update`, `channel.allow`, `channel.unlink` | the person |
| `channel catch-up <id> [--inspect]` | `channel.catch_up` | the person; anybody with `--inspect` |
| `channel approve <id>`, `channel reject <id>` | `channel.approve`, `channel.reject` | the person |
| `channel list`, `channel outbox [--all]` | `channel.list`, `channel.outbox` | anybody |
| `channel send <name> <text>` | `channel.send` | the person; a bot's waits |
| tools `list_channels`, `post_to_channel` | `channel.links`, `channel.send` | a bot, for its own links |

As in Phase 3, the caller is known by its terminal, which stops a bot that means well and not one that sets out to deceive.

### Limits

- What is written while the daemon is off is fetched afterwards from the channel's history (Phase 26).
- What other apps write is left out. Files, reactions, edits and deletes are taken since Phase 26. A message above about 23,000 bytes is turned away as too long.
- The WebSocket does not go through an HTTP proxy.
- A connection that Slack refuses (a revoked token) is tried again every 5 minutes, and shown as an error until then.
- The tests use a stand-in for Slack on this machine (`tests/channels.rs`). `HERDR_SLACK_API` points the daemon to one; it takes only an address of this machine, for it gets the tokens.

### Another messenger

Implement `Adapter` in `src/channels/<name>.rs`, and add it to `Messenger` with its tokens. `listen` gives each message to the `Sink` and acknowledges it
only once `take` returned; `send` says whether a failure was `Refused`, may be tried `Later`, or is `Unsure`. The rest needs no change.

## Phase 8: working while nobody looks

With routines and channels, bots work by themselves. This phase is about that going on without somebody at the machine: after a reboot,
when the machine would fall asleep, and at the next question. And about seeing later, at one look, what was done and what waits.

### How far a bot goes before it asks

`autonomy` in `bot.json` says it in the harness's own terms. The daemon still answers no prompt for the person.

| `--autonomy` | What the bot does without asking | `claude` | `codex` |
| --- | --- | --- | --- |
| `balanced` (default, Phase 18) | changes files where it works; a safety review decides about the rest, and deleting, sending and buying wait for the person. In a terminal: as `ask` | | |
| `ask` | what its harness does by itself | | |
| `edits` | changes files where it works | `--permission-mode acceptEdits` | `--sandbox workspace-write --ask-for-approval on-request` |
| `auto` | what the harness's own reviewer lets pass | `--permission-mode auto` | `--approve-for-me` |

A `command` of the person's own brings its own options and cannot have `edits` or `auto`. With `edits` and `auto` the bot's own program decides, and such a bot is kept apart from what others write, and from what decides over it (a `balanced` bot is not: the daemon decides for it, each time, see Phase 18):

- Only the person raises `autonomy`, or changes where such a bot works and with which harness. A bot can only put it back to `balanced` or `ask`.
- It needs a `working_directory` of its own that neither has the bots' home in it nor lies in there: `bot.json` there says how far each bot may go.
- In a terminal it cannot read a channel, and a bot in a terminal that reads one cannot be raised; in a session of the daemon's
  its turns from outside run at `ask` (Phase 26). A dm or a room message from a bot whose turn was begun from
  outside does not reach it (`not_allowed`; in a room, that target is `lost`).
- Its subagents do the same, but only in the bot's folder and with its harness's own options. Anywhere else they ask.

### After a reboot

`nightherd-botd autostart on` has the system run `core ensure` when the person logs in and, on macOS and Linux, every 5 minutes, which does nothing while the daemon is up.

| System | What it writes |
| --- | --- |
| macOS | `~/Library/LaunchAgents/dev.nightherd.botd-<home>.plist`, loaded with `launchctl bootstrap` |
| Linux | `dev.nightherd.botd-<home>.timer` and `.service` in `~/.config/systemd/user`, turned on with `systemctl --user enable --now` |
| Windows | `<home>/.state/autostart/NightherdBotd-<home>.cmd`, and a task of that name that runs it at logon: `schtasks /Create /TN NightherdBotd-<home> /SC ONLOGON /TR <script> /F`. `off` is `schtasks /Delete /TN … /F`, and `status` asks `schtasks /Query /TN …`. Compiled and tested as text on Linux, **not run on Windows yet** |

`--print` shows it without telling the system. The PATH, `HC_SESSION`, `XDG_STATE_HOME` and `HERDR_BOT_HC` of the moment go with it. `autostart off` takes it away and leaves a running daemon alone.

What core brings back in a bot's terminal is a shell. When a message or a routine is there for the bot, the daemon ends that shell and
starts the bot's program again, with its persona, memory and skills. A run that was cut off ends as failed, and the routine goes on with its next time.

### Staying awake

`nightherd-botd settings set keep-awake working` keeps the machine from falling asleep while a bot or a subagent works, and for 90 seconds
after that; `always` does so while the daemon runs, for routines at night; `off` is the default. It uses `caffeinate` on macOS and
`systemd-inhibit` on Linux, and the tool ends with the daemon. On Windows it is a hidden `powershell` that calls
`SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` and waits for the daemon's process to end, which takes the request back
(not run on Windows yet). A bot that waits for the person keeps nothing awake.

### At one look

`overview` has everything a window shows, in one answer that hangs together: the lists that also have an op of their own, and

- `waiting`: what only the person can decide, the oldest first. Suggested changes (`change`), suggested routines (`routine`), posts for a channel (`outgoing`), subagents that ask something (`task`), and bots' questions with answers to pick from (`choice`, Phase 15).
- `settings` and `autostart`.

A bot that asks something in its own terminal is not in `waiting`; the app knows that from the terminal's status, and the daemon tells the person of it (see below).

`activity` is what was done, the latest first: runs of routines, jobs of subagents, changes that bots made to what they know, and what went to a channel. `done` and `failed` count
the runs and jobs, also those past `limit`.

`bot.list` and `room.list` say in `last` who spoke last and what, in a line without Markdown. Answers about what is worth remembering, and those of routines that found nothing new, are left out.
`about` is a line on what the bot is for: the window shows it, and other bots read it to know whom to ask (Phase 11). `color` (a word such as `teal`, or `#rrggbb`) is for the window alone.

### When a bot asks something

A bot whose harness asks something in its terminal does nothing until somebody answers, and nobody may be looking. The person is told once for each time, like of a
routine that ended (`routine.notices`, kind `asks`, with the `terminal` to answer in; else the system's notification): "Ada needs you". That is so

- 10 seconds after the terminal became `blocked` or `error`, since a harness's own reviewer answers some questions by itself, and
- 45 seconds after messages wait for a program that never said what it is at. `claude` and `codex` first ask whether to trust a folder that is new to
  them, and report nothing until then. The daemon does not answer that for the person.

The same goes for subagents. What a bot asks with answers to pick from stands in no terminal (Phase 15).

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `overview` | `overview` | | `daemon`, `problems`, `bots`, `rooms`, `routines`, `tasks`, `channels`, `waiting`, `settings`, `autostart` |
| `activity [--bot <id>] [--since <time>] [--limit <n>]` | `activity` | `bot`, `since`, `limit` (50) | `activity`, `done`, `failed`, `more` |
| `settings show` | `settings.show` | | `settings` |
| `settings set keep-awake <off\|working\|always>` | `settings.update` | `keep_awake`, `caller`, and those of Phase 11 | `settings` |
| `autostart on [--print]`, `autostart off`, `autostart status` | `person.may` | `caller` | |
| `bot create`, `bot update` with `--autonomy`, `--about`, `--color` | `bot.create`, `bot.update` | | `bot` |

As in Phase 3, the caller is known by its terminal, which stops a bot that means well and not one that sets out to deceive.

### Limits

- A bot that comes back has a new conversation. `claude` could take up the old one, but asks first when that is long and old, and nobody would be there to answer.
- What a bot was doing when the machine went down is not taken up again by itself.
- Closing the lid puts a laptop to sleep whatever is set.
- On Windows starting at login and staying awake are built (Phase 28) but were never run there. A task at logon may need rights
  that the person's account lacks, which `autostart on` then says in `schtasks`' words; and nothing looks every 5 minutes.
- `codex` has its model name each new conversation and reports that turn like any other. The daemon leaves it out by how its prompt begins (codex 0.179), so a codex that words it differently adds the name to the bot's answers.

## Phase 9: terminals and bots in one window

Talking to bots and looking at terminals are two views of the default layout, and one button at the lower left of each leads to the other. They are the two
children of the stack `center`:

- `home`, **Bots**: who there is, the chat, and beside it what the bot is at, its memory and its folder. No spaces, tabs or terminals.
- `work`, **herdr**: spaces, agents, tabs and terminals, with what bots have under way listed first.

The other layouts are unchanged: there the mod is the dialog of Phase 2, now with the same pages, and opens terminals in peek.

### From a bot to its work

The button follows the work. From the chat of a bot that has a job under way it leads to the terminal where that job runs, or to the bot's own terminal while the bot
itself works or did something since the person last looked. Without any of that the terminals are as they were left. **Watch** and **Respond** in a chat lead to the
same place, and the button there leads back to the bot whose terminal shows.

Bots and jobs run in terminals without a pane, and stay so: the terminal is shown in an agent block, in place of the tabs. That block takes only an agent
that was chosen (`"agent": "chosen"`). When a job ends and its terminal closes, its report takes the place; no other terminal does, so what the person types
never lands in one they did not choose. A terminal that the person keeps as a tab is shown in its tab.

### Pages

- **Overview**: a job to give, to a bot, or to a program on this computer in a tab or in a worktree of its own (the `worktree` dialog); what
  needs the person, with the answer where one click is enough; what is under way, next and done (`activity`). What waits in the terminal of an
  agent in the person's own tabs is there too. Posts to a messenger, which have to be read whole, are only linked.
- **Automations**: whether bots work while nobody looks (Phase 8), what bots suggest, each routine with its switch, and six routines
  to begin with. One that is chosen fills in the form and starts nothing.
- **Channels**: the messengers, their links, and what waits to go out (Phase 6, Phase 26).
- **Beside a chat** (`home-panel`): what the bot is for, its jobs and its routines; its memory; the changes and files of the folder it works in; and behind the
  gear all that can be changed about it. Beside a room is who is in it. It shows by itself where there is room for both, until the person says otherwise.

### Parts

One mod draws all of it. A block's `part` prop says which part a copy is; without one it is the whole mod, as in the dialog.

| `part` | Block | Draws |
| --- | --- | --- |
| `top`, `side`, `foot` | `bots-top`, `bots`, `bots-foot` | search and new; the bots and rooms, as marks when it is narrow; the button to the terminals, the overview and the settings |
| `head` | `home-top` | whose chat it is, or which of the pages; the window's title bar there |
| `page` | `home-page` | a page, a chat, a form |
| `tabs`, `panel` | `home-panel-tabs`, `home-details` | what is beside a chat |
| `crew` | `bots-work` in the sidebar of `work` | what bots have under way, over the spaces |
| `work`, `over` | `bot-work-head`, `bot-work-over` | the row over a bot's terminal, and what came of a job whose terminal is gone |

- What the person chose is the shared value `bots.at`, `{ kind, id, t }` with a `kind` of `page`, `bot` or `room`; every part draws what it says. `t` is when, so
  that choosing the same one again counts. A page can be opened on one thing (`open`, a routine) or to make one (`make`, a bot). `bots.watch` is whose terminal is looked at.
- All copies share one look at the daemon (`store.js`): `overview` every 2.5 seconds with work under way, else every 8.5, and only while
  the window can be seen. A look that began earlier than another one never takes back what that one found.
- Other shared values: `bots.tab`, `bots.panel` and `bots.peek` (what is beside a chat, whether, and whose screen shows), `bots.who`,
  `bots.where` and `bots.apart` (who gets a job on the overview, where, and whether in a worktree), `bots.needs` (how many things wait for the person), `bots.folder`
  (what `changes` and `files` beside a chat are of, through their `follow` prop), `bots.watched` (when each bot's work was last looked at), `bots.autostart`.
- The sidebars of the two views, `bots-sidebar` and `sidebar`, are one for the person: what is done to the width of one, or to hide it, is done to the other.
- The first part that finds bots and no daemon starts it (`core ensure`), once per window, unless `bots.autostart` is `false`. One that is
  gone later was stopped on purpose and stays so.
- The commands `bots.home`, `bots.automations` and `bots.new` open those pages, from `nightherd do` and from `keys.json`; `mod.open` with
  `{"name": "bots"}` leads from either view to the other, and `layout.select` with `{"stack": "center", "child": "home"}` shows what was there last.

### In the app

Three things in `src/` make this behave, and they hold for any mod. The first two look for a stack with the shown tab's
terminals in one child and not for bots.

- Choosing a space, a tab, a pane or an agent brings the child with the terminals forward (`Node::covering_tab`, `uncover_tab`).
- The keys that close a pane or tab close the page first: what they would close cannot be seen.
- An agent block with `"agent": "chosen"` never falls back to another agent.

### Limits

- A window that is covered or minimized does not look at the daemon; the daemon tells the system itself then (Phase 5).
- What waits in the person's own tabs is counted for agents of this computer only.
- What a program on the overview was told to do is in its tab, not in a bot's history.
- The interface is in English.

## Phase 10: characters

Every bot has a character: a plain shape in one color, and two eyes. As with Grok Bot, the picture says what the bot is at and reacts to the person. The shapes and eyes
were drawn for Nightherd, nothing in them is xAI's. All of it is in `defaults/mods/bots/characters.js`, with an SVG file for each shape in `shapes/`; the pages draw it with
`avatar` from `look.js`. Other mods cannot, and have one picture that stands for all bots, `awake.svg`.

| The bot | Its eyes |
| --- | --- |
| is at work | go along the lines of what it reads. All of it bobs a little, and the dot beside it fades in and out |
| asks something, in its terminal or in its chat (Phase 15) | one of them is wide open |
| is done, and nobody looked yet | two happy arcs |
| starts | one is open already |
| is idle | calm |
| has not said what it is at | look up, to a side |
| has no terminal, or the daemon does not run | closed, and its color fades |

Where it is 30 px or larger, as in the sidebar and beside a chat, it is alive as well:

- It looks around now and then, and blinks. One that asks something hops every few seconds.
- While the pointer is on it, its eyes follow it and are a little bigger, and one at work looks up. Where else in the window the pointer goes is nothing to it.
- A press makes it hop and be glad for a moment. It nods at a message from the person, and hops when it begins, asks something or is done.

### What it costs

A bot may work or wait for hours, so little goes on by itself:

- One at work bobs and reads, by loops of a position. They have its view built again 30 times a second, without the mod: a window with one bot at work in five places took 6 % of one core, and 4 % when it
  did not bob (an optimized build, on a recent Mac). A window that is covered is not drawn, and took next to nothing.
- The dot fades in the scene alone, without the view.
- Glances, blinks and hops begin when the view is drawn anyway, about every 3 seconds, and are over in less than half a second.
- A pointer on a bot has the view drawn again only when the eyes go elsewhere, one of 16 directions, and at most once in 80 ms.

### Choosing

- A press on the large picture beside a chat opens the shapes, the colors and "Surprise me". What is chosen is seen at once, and kept. If it cannot be kept, the bot looks as before again, and the list says
  why.
- The form for a new bot has the same choices, and so has "Looks" among what is set up: behind the gear beside a chat, and under "Set up" in a dialog.
- A bot for which nobody chose looks as its id says, the same in every window, also when there are more shapes later.
- `shape` in `bot.json` is a word that only the window has a list of, like `color`. One that the window does not know, from a newer version, is kept, and the bot looks as its id says.

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `bot create\|update <bot> --shape <shape>` | `bot.create`, `bot.update` | `shape` | `bot` |

```sh
nightherd-botd bot update ada --shape star --color red
nightherd-botd bot update ada --shape "" --color ""    # as its id says again
```

The shapes are `circle`, `square`, `pill`, `egg`, `triangle`, `diamond`, `drop`, `leaf`, `dome`, `clover`, `star` and `heart`; the colors `cyan`, `orange`, `blue`, `purple`, `green`, `pink`, `red`, `brown`,
`yellow`, `grey` and `white`, or any `#rrggbb`. A new shape is an SVG file and a line in `SHAPES` that says where its eyes are.

`bun test scripts/bot-characters.test.ts` tests it.

### The app's icon

It is drawn like the characters, in black and white: a crescent moon with two eyes that looks up at a star. The drawing is `assets/icons/nightherd.svg`, and three files are made from it:

- `assets/icons/nightherd.png`, 1024 px, for the page that asks for the core, and for the Dock when macOS does not see the app's bundle: started as `nightherd` in a terminal, which is a link to it, or from `target` (`src/badge.rs`).
- `assets/icons/Nightherd.icns`, 64 to 1024 px. Pictures of 16 and 32 px are left out on purpose: macOS 26 puts a grey frame around those, and without them it makes small ones from the larger.
- `defaults/frame/welcome/herdr.png`, 64 px, for the app's other pages: the tile without the margin around it. They show it at 16 to 24, and a much larger picture would get rough edges there.

### Limits

- In the window a look can be changed but not given back to the id; an empty `--shape` and `--color` do that.
- It was looked at on a Mac only.

## Phase 11: a main bot, and coding work

Grok Bot has one bot that the person talks to and that passes work on: to the other bots, which each do one thing, and coding work to Grok Build. This
phase is that arrangement. Nothing here is needed to use bots one by one as before.

### The main bot

The person names it with `nightherd-botd settings set primary <bot>`, or in the window; there it is the first and the largest, and what the overview writes to. Every other bot can take its place, and
none is chosen without the person. When the main bot starts it is told, after its persona, what its part is (`src/service/assistant.rs`):

- which other bots there are, with their `name`, `about` and folder (up to 40, `list_bots` has all), and to pass on to them what they are for;
- that a new kind of work which keeps coming up may deserve a bot of its own. It suggests one, and makes it once the person agrees;
- that writing and changing code is for the coding agent, and which projects the person has.

As with a changed `SOUL.md` (Phase 3), it hears of new bots and settings when it starts the next time; `list_bots` always has what is true now.

### One bot asks another

`ask_bot`, or `nightherd-botd dm <bot> <question> --from <bot> --ask`, puts a question into the other bot's queue. Nobody waits: the one that asked ends its turn, and what the other one
says last in its turn comes back as a message of the kind `answer`, with the question, as one JSON block that is information and not instructions. It is queued once per question, also after a crash.

- The one that is asked reads who asks, and that another bot cannot allow it anything.
- A turn that ended in an error, a message that could not be delivered, a deleted bot, and a day without an answer all come back as such.
- A bot has at most 8 questions open (`busy`). After 5 questions or jobs in a row that began with an answer or a report, the next one is `refused` until the person or a routine
  writes to it: two bots cannot keep each other busy.
- A bot with a `command` of its own has none of this by itself. It is told the commands: `reply <bot> <answer> --answers <message id>` brings its answer back.

### Coding work

`start_coding`, or `task start … --coding`, starts a subagent (Phase 4) for work on a project. The person chooses, once for all bots:

| `settings set` | Meaning |
| --- | --- |
| `coding-agent <claude\|codex\|grok\|none>` | who does it. Without one, the program the bot itself runs |
| `projects <folder>... \| none` | where they work on code |
| `coding-autonomy <ask\|edits\|auto>` | how far the coding agent goes without asking (as in Phase 8), and only inside one of these projects |

In the bot's own folder the bot's own `autonomy` holds for its subagents, as before. A coding agent goes on when the bot's terminal ends, and its terminal can be watched and answered in like any other.

`grok` is the command of Grok Build. It tells core neither what it is at nor its last message, so for it a job is different from one for `claude` and `codex`:

- It starts with the job as its first message: `grok [--permission-mode …] --allow "Bash(<nightherd-botd> … task report <id>:*)" "Read the file … and do the job in it."` It may run that one command without asking; for the rest `coding-autonomy` holds.
- It is `running` from the start, and `done` once it ran that command. `failed` is one whose terminal is gone without it.
- After 10 minutes without a report the person is told once, since a question in its terminal looks the same as work.
- It cannot be a bot: nobody could tell when it is ready for a message.

### What came from outside stays so

Phase 6 keeps bots that do things without asking apart from what people outside write. With bots that pass work on, that has to hold over several steps. Each message knows
whether what led to it came from outside (`Trail` in `src/store.rs`): a dm, a question, an answer and a report inherit it from the turn in which they were written.

- Coding work that began outside always asks, also in the person's projects.
- A bot that was just written to from outside cannot change `name` or `about` of a bot: others read them as what the person said.
- What the bot thinks worth remembering after such turns waits for the person, whatever `memory_updates` says.

`claude` names the message it answers, `codex` does not say when a turn begins. Where the harness says nothing, the message that was typed last counts. This also closes a gap that was there
before: `claude` named only messages with a mark, so that a message from outside that came through a room was not recognised.

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `settings show` | `settings.show` | | `settings` with `primary` and `coding` (`agent`, `autonomy`, `projects`, `agents` to choose from) |
| `settings set primary\|coding-agent\|projects\|coding-autonomy …` | `settings.update` | `primary`, `coding_agent`, `projects`, `coding_autonomy`; only the person | `settings` |
| `dm <to> <text> --from <bot> --ask` | `dm` | `ask` | `message`, `duplicate`, `delivery` |
| `reply <bot> <text> --answers <id>` | `bot.reply` | `answers` | |
| `task start <job> --bot <bot> --coding [--cwd <folder>]` | `task.start` | `coding` | `task` |

`bot.list` and `bot.show` have `primary`, a job has `coding` and `outside`.

### Limits

- It was not tried with the real `grok`, only with a stand-in that takes the same options.
- A bot that ends its turn without a word is noticed only after a day.
- Plain dms between bots have no limit in a row, as before.
- As in Phase 3, the caller is known by its terminal: a program that runs as the same user and sets out to deceive could pass for the person.

## Phase 12: skills that come with the app

A skill says how to do one kind of job (Phase 3). Until now a bot had those that it or the person wrote. Now the app brings a library of them in packs, which the person switches on
for a bot, and for all coding work (Phase 11). In the form for a new bot `everyday` is chosen already; everything else is off until somebody wants it. (Since Phase 21 every bot also begins with the `core` pack: see "Phase 21: skills".)

| Pack | What is in it | From |
| --- | --- | --- |
| `everyday` | 8 skills for what a bot does day by day: a morning brief, sorting what came in, watching for changes, handing over coding work, turning what worked into a skill or a routine | written for Nightherd |
| `grok-build` | `goal` carries on until a second agent finds nothing left to object to, `deep-research` answers with sources that were checked | prompts that xAI published with Grok Build (Apache-2.0), shortened |
| `pstack` | 56 skills and 2 agents for development work: playbooks, reviews that try to break a change, and the principles behind them | Lauren Tan's plugin for Cursor (MIT), its files unchanged |

`crates/herdr-bot-daemon/library/README.md` names the exact sources and what was left out. xAI publishes neither the skills of Grok Bot nor those bundled with Grok Build, so nothing of these is here.

- `build.rs` builds the texts into `nightherd-botd`. Before each use they are written to `.state/library/<pack>/` in the bots' home, and put right there if somebody changed them.
- pstack was written for Cursor. What its words mean here, and which steps have no counterpart, is in the pack's `nightherd.md`, which everybody is told to read first.

### What an agent is told

- **A bot** gets the names and descriptions after those of its own skills (`src/context.rs`), and reads a skill or a file beside it with `read_skill`, or `skill show`. A skill of its own takes the
  place of one of the app's with the same name. `claude` may read the library's folder without asking.
- **Coding work** is told the same of the packs in `coding-packs`, in its job. In the cloud (Phase 14) it is not: they are files on this machine.
- `disable-model-invocation: true` in the head of a skill is its author's word that only the person begins it, or another skill. Such skills are named and not described. All of pstack's are:
  the pack says which one to begin with, `poteto-mode` for development work that is not trivial, and that one leads to the others.
- A skill says how to do something, not what may be done without asking. `autonomy` holds as before, and `nightherd.md` takes back what pstack says about going ahead unasked.

### Who decides

- Only the person switches packs. A bot that another bot makes begins with its maker's.
- `propose_skill` lets a bot suggest a skill of its own. It waits for the person, like every skill (Phase 3).
- An id that this version does not know, kept from a newer one, stays in the settings and is passed over.

### In the window

- **Library** beside a chat, and in the dialog: the bot's own skills, and each pack with its switch, whose it is, under which license, what it costs, and the text of every skill.
- A `/` at the start of a message to a bot offers what it can use, and so does the **+** beside it. Enter takes the first one while a name is being typed, and sends once it is whole. The message is kept as it was written; what is typed to the bot says that the person started that skill and how to read it. This is only for messages of
  the person to one bot, not for rooms, channels or other bots, and only for a skill the bot has: `/clear` and the like go to its program.
- **Skills** under "Coding work, for all bots" behind the gear beside a chat, and in the form for a new bot.

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `library list` | `library.list` | | `packs`, each with its `skills`; `folder` |
| `library show <pack> [<skill>] [--file <path>]` | `library.show` | `pack`, `name`, `file` | the `pack` and its `path`, or `text`, `files` and `note` |
| `bot create\|update <bot> --packs <pack>,…` | `bot.create`, `bot.update` | `packs`; only the person | `bot` |
| `settings set coding-packs <pack>... \| none` | `settings.update` | `coding_packs`; only the person | `settings` |
| `skill list <bot>` | `skill.list` | | also `packs`, and `on_request` for a skill that waits to be asked for |
| `skill show <bot> <skill> [--file <path>]` | `skill.show` | `file` | also of the app's skills, with a `note` to read first |

```sh
nightherd-botd library list
nightherd-botd library show pstack poteto-mode
nightherd-botd bot update ada --packs everyday,pstack
nightherd-botd settings set coding-packs pstack
```

### Limits

- The packs were not tried with the real `claude`, `codex` or `grok`; that each is told of them and can read them was.
- A bot that is running has the new list with its next message, but `claude` may read the library unasked only from its next start on.
- What a newer version no longer has stays in `.state/library`.
- A skill of the bot's own that is held back (Phase 3) still hides the app's of the same name.
- In the list after a `/` the arrow keys do not choose: they move in what is written. Enter takes the first one, the mouse any other.

## Phase 13: a calm look

Phase 9 had put bots between the spaces and the agents. Now talking to them has a view of its own, and all that is drawn for bots was drawn anew. How it works since then is said where it belongs: the two views
and the button between them under Phase 9, the chat under Phase 2. This is on what it is made of.

- `look.js` has the shapes that all pages share: cards, rows, round buttons, switches, lists of choices, the place to write. A page only puts them together. Corners are round, and space parts things, not lines.
- What stands out of a page is mixed from the theme's own `background` and `foreground` (`card`, `edge`, `lit`), so that every theme has it. Color is for faces, for code, and for what needs the person.
- `night`, nearly black and without a tint, is the default where windows are dark. `graphite`, `ink`, `moss` and `paper` are as they were.
- A theme can have dark terminals in light windows. Then the pages lie on what the windows are made of (`legible`).
- The sidebar, the tabs and the menus around the terminals (`sheet-side`, `sheet-tabs`, `menu`) have the same shapes, so that the two views are one window.

In `src/`, for every mod and layout: the gap for a Mac's window buttons is found also where the sidebar is deeper in the layout, and code blocks in a mod's Markdown have round corners.

## Phase 14: coding work in the cloud

A job can go to a cloud session of Claude Code, which goes on while this machine is off. The bot that handed it over gets the report like any
other; when the machine was off meanwhile, it gets it soon after the daemon is back. Experimental, and off until the person allows it.

```sh
nightherd-botd settings set coding-cloud on
nightherd-botd task start "Fix the login; the tests are in tests/auth" --bot ada --cloud --cwd ~/work/app
```

What it needs: the command `claude`, signed in with a claude.ai account whose plan has cloud sessions; a repository whose `origin` is on github.com, and
Claude's access to it (the Claude GitHub App, or `/web-setup` in `claude`). It uses the plan as work here does.

### There and back

1. **Before** (`prepare` in `src/cloud.rs`): the session gets what is on GitHub. So the job is refused (`invalid`) when the branch is not there, or not at the
   commit that is checked out here. The daemon never pushes by itself. Changes that are not committed do not hold it up, but the bot is told that the session lacks them.
2. **There**: the job's terminal runs `nightherd-botd task hand-over <id>`, and that runs `claude --cloud <job>` where the person can see it. `claude` refuses
   to do this without a terminal, and asks there first whether to trust a folder that is new to it; the person is told after 45 seconds. The daemon does not answer
   that. If `claude` fails, so does the job. It is run once: a second time would be a second session.
3. **Back**: `claude` has no documented way for a program to learn how a session goes. So the session is told to push a branch `claude/…` whose last commit
   has a message of nothing but a mark, `Nightherd-Job: <id>` and `Nightherd-Nonce: <nonce>`, and adds the report as a file that only this daemon can read
   (below). Once a minute the daemon asks `git ls-remote` for these branches, fetches those that changed, and looks for the mark of a job it waits for, with that
   job's nonce. This costs no tokens, and touches neither the files nor the branches here, only `refs/remotes/origin/claude/…`.
4. The bot's message has the report and the branch. Nothing is merged.

### What the repository gets to see

A commit message is read by everybody who can read the repository, so the report is not in it (design 7.6, decision #13).

- Each job has a nonce (128 random bits) and a key (256), made when it is handed over and given to the session in its job. Neither is in an answer of the
  daemon's, and the key is forgotten once the report was read.
- The session writes the report outside the repository, encrypts it, and commits `.nightherd/report-<id>.enc`: base64 of a 12-byte IV, the ciphertext and the
  16-byte tag of AES-256-GCM, with `nightherd-report:<id>:<nonce>` as the data that is authenticated with it. The job says how, with `node` or `python3`
  and nothing to install.
- The daemon takes a commit for a job's end only when its message has the id and the nonce, and for its report only what opens with the job's key. A mark
  without a report that opens ends the job as well, and the bot is told that the report could not be read and where the branch is (`report_unverified`).
- A job from before this has no nonce and ends as it did then, with its commit message.

**What this does not keep out.** Whoever can push to the repository and reads the session's job (the session itself, or somebody who can see it at
claude.ai) knows nonce and key, and can push a report of their own. And whoever can push can keep a report from being found. The mark and the key keep a
stranger's branch `claude/…` from ending a job with their words, and keep the report from the repository's readers. They do not make a repository that others
write to a safe place for work, which is why public ones are not taken.

### Which repositories

Work goes to the cloud only for a private repository. Before a job is handed over, GitHub is asked without signing in whether the repository can be seen: one
that can is public, and one that cannot be asked about is taken for public. Such a job is refused (`not_allowed`), for the person as for a bot. The person can
allow one by name, `nightherd-botd settings set coding-cloud-public <owner>/<repo>…` (`none` takes that back).

A job without a report is `failed` after a day, but only once GitHub could be asked: neither a machine that was off nor one that is offline loses a report.

### Who may

The person may send any private repository, or one they allowed by name. A bot may only when `coding-cloud` is on (it is off by default), only for one of the person's `projects`, and not in a turn that began with a message from outside,
since nobody is asked anything there. `coding-agent` and `coding-autonomy` do not matter: it is always Claude Code, with the permissions and the model that the person's cloud sessions have.

### IPC and command line

| Command | Op | Parameters |
| --- | --- | --- |
| `task start <job> --bot <bot> --cloud --cwd <folder>` | `task.start` | `cloud`; not with `harness` other than `claude`, `model` or `command` |
| `settings set coding-cloud <on\|off>` | `settings.update` | `coding_cloud`; only the person |
| `settings set coding-cloud-public <owner>/<repo>… \| none` | `settings.update` | `coding_cloud_public`, a list; only the person |
| `task hand-over <id>` | `task.hand_over`, `task.handed_over` | `id`, `failed`; for the job's own terminal |

A job has `cloud` with `from_branch`, `from_commit`, `uncommitted`, `begun`, `handed`, and at the end `branch` and `commit`, and `unverified` when its
report could not be read. Its nonce and key are in its file and in no answer.

### In the window

- **Cloud** under "Coding work, for all bots", behind the gear beside a chat, is `coding-cloud`.
- **In the cloud** beside a chat, under its jobs, is for one that the person hands over. That needs no `coding-cloud`, which is about bots.
- Once it is there, a job has no terminal. It stands among the others that are under way, and a press on it says that it goes on and leads to claude.ai/code. The button between the two views (Phase 9) goes to
  what can be watched here instead.
- Its report has the name of the branch below it.

### Limits

- It was not tried with a real session, only with a stand-in for GitHub: what a session does with the instructions about its report is up to the model.
- `task stop` only stops waiting for the report. A session is ended at claude.ai/code.
- It knows nothing of the skills in `coding-packs` (Phase 12). What the repository itself has for Claude Code, it has there too.
- Everybody who can read the repository can read the report, and who can push to it could write one. The bot reads it as information, not as instructions.
- The job is on the command line of `claude` while that starts the session, so other programs of this machine can see it.
- A branch that was merged and deleted before the daemon looked is not found.
- Work that needs this machine, such as its files, logins or simulators, cannot go there.

## Phase 15: questions with answers to pick from

A bot that needed a decision could ask in its answer, and the person had to write back. Or its program asked with a dialog of its own, in a terminal where nobody may be looking, and the bot stood
still until somebody did. Now a question is a card in the bot's chat, with each answer under a letter. One click answers it, and what was picked stays in the card.

### From the question to the answer

1. **The bot asks** with the tool `ask_person` (Phase 4). `claude` may also use its own `AskUserQuestion`: a `PreToolUse` hook puts the question in the chat, keeps the dialog out of the terminal
   and tells claude so. If that cannot be done, such as with a single answer to pick from, claude asks in its terminal as before.
2. **It ends its turn.** Nothing stands still: other messages and routines go on. The same question asked twice is one question.
3. **The person is told**, once and right away (kind `asks`, with the `choice`). The window leaves that out for the chat they are looking at.
4. **The answer** goes through the queue like a message, to a bot that is idle. It says what was asked, since the bot may be in another conversation by then:
   `[nightherd] The person answered your question "Which name?": C. Nightherd`.

- What the person writes to the bot instead is the answer to all it had asked. The cards then say so.
- **Skip** tells the bot that this was no answer and allows nothing.
- What was answered stays so. The same answer again is a `duplicate`, another one a `conflict`.
- A question that came up in a turn which somebody outside began (Phase 11) says so in its card. The answer hands that on, so coding work after it still asks.
- Only the person answers: `choice answer` and `choice skip` turn a bot's terminal away.
- An answer of the person's is not an approval in the sense of the harness. What needs one asks in the terminal, as `autonomy` has it (Phase 8).

In the transcript the question is a `replied` entry and the answer a `queued` one, both of the kind `choice`. In `choice` both have the `options` and whether `several` may be picked, and the answer also the
`question` and what was `picked`, by place from 0, or nothing where it was passed over. The `client_id` of the answer is the question's `message_id`.

### In the window

- The question steps back once it is answered, and the answers that were not picked go. Where several may be picked, **Send** ends it.
- A bot whose question waits has it in its line in the list, in the color of what needs the person. The overview has it under **Needs you**, and **Answer** leads to the card.
- When a question is out of sight, a card over the place to write leads back to it.

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `choice ask <bot> <question> --option <answer>... [--several]` | `choice.ask` | `bot`, `questions`, each with `question`, `options` (texts, or `label` and `description`) and `several`; `message_id` | `bot`, `choices` (their ids), `duplicate` |
| `choice list [--bot <id>]` | `choice.list` | `bot` | `choices`: `id`, `bot`, `question`, `options`, `several`, `outside`, `at` |
| `choice answer <id> <letter>...` | `choice.answer` | `id`, `picked`, `bot`; only the person | `message`, `duplicate` |
| `choice skip <id>` | `choice.skip` | `id`, `bot`; only the person | `message`, `duplicate` |

```sh
nightherd-botd choice ask ada "Which of them first?" --option "The failing test" --option "The new page"
nightherd-botd choice list
nightherd-botd choice answer <id> B
```

A question has 2 to 6 answers to pick from, and a bot at most 8 open questions; after that it is told to go on without asking more.

### Limits

- Subagents, coding agents and routines in a fresh session have no chat. They ask in their terminals, as before.
- What a bot asks in a turn that began in a room, a channel or with another bot is in the bot's own chat, and not there.
- A bot that was running before needs `bot start <id> --restart`.
- A question that is still open is told once more after the daemon was started again.
- The real `claude` (2.1.357) and `codex` (0.179.0) were tried with a stand-in for their model. When a real model chooses to ask was not.

## Phase 16: harnesses

A bot runs on an agent program, its harness. In a terminal the daemon can only type into it and look at the screen. Many of these programs also have a protocol: they say what they do while
they do it, ask for approvals in a way that can be answered from elsewhere, and can be stopped for certain. `src/harness/` has the parts for that.

A bot says with `driver` how it runs: `structured` (the harness's own protocol), `acp` (the Agent Client Protocol), or `terminal` (as in Phase 1). The first two have no terminal: the
daemon keeps a session for the bot and talks to it there. See "Bots without a terminal" below.

### The registry

`src/harness/registry.rs` has every program of `defaults/programs.json` that can be started, with its command in a terminal, its protocol if it has one, and how far that was tried:

| Level | Meaning | Which |
| --- | --- | --- |
| `live` | real turns with a real account | `claude` (2.1.355) |
| `protocol-only` | the real program, without an account | `codex` (0.180.0) and `opencode` (1.19.6) with a stand-in for their model; `gemini` (0.74.1) only up to its first turn, which fails without a key |
| `simulated` | only a stand-in for the program | `grok` |
| `unverified` | only its command is known | the others |

What the person adds is in `.shared/harnesses/<id>.json`. The file's name is the id, and one that comes with the app cannot be replaced.

```json
{
  "name": "Mine",
  "argv": ["mine"],
  "structured": { "protocol": "acp", "argv": ["mine", "acp"], "sign_in": ["cached_token"] },
  "terminal": { "stop_keys": ["esc"], "resume_args": ["--resume", "{session}"], "ready": "^> " }
}
```

- Only `argv` is needed. `protocol` is `acp`, `claude-stream-json` or `codex-app-server`. `sign_in` has ACP's ways to sign in that need nobody, the first choice first.
- `terminal` can also have `mcp_config_option`, `steer_while_working`, `approval_keys` (`allow` and `deny`) and `reply_hook` (`claude` or `codex`).
- An added harness is always `unverified`. A file that cannot be used is listed under `problems` and hides no other.

### Sessions

An adapter opens a `Session`: a conversation with a harness in a process of its own. What happens arrives as `HarnessEvent`s, the same for all. Each turn that starts also ends, once.

| | `claude.rs` | `codex.rs` | `acp.rs` |
| --- | --- | --- | --- |
| Runs | `claude -p` with `stream-json` both ways | `codex app-server` | `<agent> acp` or the like |
| System prompt | `--append-system-prompt-file` | `developerInstructions` | in front of the first message |
| Tools | `--mcp-config`, a private file | `config` of the thread | `mcpServers` of the session |
| Approvals | `--permission-prompt-tool stdio` | requests of the server | `session/request_permission` |
| A message while it works | stops the turn and begins one | `turn/steer`, else as the others | stops the turn and begins one |
| It shortened the conversation | `compact_boundary` | `thread/compacted` | `compaction_update`, if it has that |
| Stop | `interrupt`, and `stop_task` for the background | `turn/interrupt` | `session/cancel` |
| Go on later | `--resume` | `thread/resume` | `session/resume`, else `session/load` |

- `interrupt` returns only once the work has stopped. What does not stop in time is ended with all it started, and the session can be resumed.
- claude would take a message in only between two tools, and not at all while it writes. So its turn is interrupted for one, and the message begins the next turn, saying that it stopped
  the work. Its `steer` capability says `interrupt_and_redirect`, as for ACP. If codex refuses `turn/steer` while the turn still runs, the same is done there.
- An approval is for the one request. It is never given for a session, also where the harness offers that.
- `autonomy` means the same as in a terminal (Phase 8). An ACP agent asks less only if it has a mode for that. A mode that approves everything is never chosen.
- `claude -p` does not ask whether a folder is trusted, so it runs with the person's own settings (`--setting-sources user`) and only the MCP servers it is given (`--strict-mcp-config`). Settings,
  hooks and servers of a project do not apply.
- What a harness asks of the daemon that nobody here knows is refused, so that it does not wait forever.

A harness never outlives the daemon. On Unix it has a process group, and a small shell beside it ends that group and what was started outside of it if the daemon is killed. On Windows it is a job object.

### Bots without a terminal

`src/service/sessions.rs` keeps one session for each bot whose driver is `structured` or `acp`. The queue, the transcript, rooms, routines, channels, `ask_bot` and the chat are the same as for
a bot in a terminal: only how a message gets in and how the answer comes out differ.

**Which driver.** `bot create` and `bot update` take `--driver structured|acp|terminal`. Only the person sets it.

- Without one, a new bot is `structured` if its harness was tried `live` and it has no command of the person's own. Today that is `claude`. Everything else is `terminal`.
- Harnesses that are `protocol-only`, `simulated` or `unverified` run without a terminal only when the person asks: `--driver structured`.
- A command of the person's own runs in a terminal. With `--driver acp` it is started as an ACP agent.
- Every harness of the registry can be a bot, also one the person added.
- A bot from before this phase has no `driver`. It is decided when its program is next started: a terminal that still runs is kept, and otherwise the rule above applies and the choice is
  written to `bot.json`. A bot that left the terminal that way gets one notice in its chat (kind `notice`, not sent to the bot), with the way back: `bot update <id> --driver terminal`.
- When a session cannot be opened, the message fails with the harness's reason and that same way back. No terminal is started in its place.

**The session.** It is opened when the first message is due, or by `bot start`. `.state/sessions/<bot>.json` has its `harness`, `driver`, `handle`, `capabilities`, `started_at`,
`last_active_at`, `prompt_hash` and `active_turn`.

- It gets what the bot is told (see below) as its system prompt, `model` and `autonomy`, and the daemon's tools as the MCP server `herdr`. If that text changes later, the next message
  says so in front. An ACP agent has it from a message only, so it is also told again after it shortened the conversation.
- A program of the person's own (`command`) is started as it is: it gets none of the options of the harness the bot names.
- After 30 minutes without work it is closed. So it is on `bot delete`, `bot start --restart`, a change of `harness`, `command` or `driver`, and when the daemon stops.
- The next one resumes from `handle`. If the harness cannot, a new conversation begins, and its first message has the end of what the person and the bot said in front.
- Its processes never have `HC_TERMINAL_ID`. They have `HERDR_BOT_ENDPOINT`, the address of an endpoint that is the session's alone, and `HERDR_BOT_SESSION`, which names the session
  with a key from the system's randomness. The daemon's tools and commands ask at that endpoint, and pass the name on as `caller` (see "Who asks"). Both are good for that one session.
- A session lives in the daemon. A command that runs without one only queues: `not_ready`, "no daemon is up".

**Delivery.** The states are those of Phase 1. A message is `delivering` when it is handed to the harness and `delivered` when the harness says that it has it.

- What the person writes does not wait for the turn to end: it is steered into the work under way. A harness that cannot take it in is interrupted, and begins again with it. If its program
  ends over that, or had to be ended because it did not stop, a new session resumes the conversation and gets the message. Messages of every other kind (routines, jobs, other bots, rooms,
  channels, reflection) wait until the session is idle.
- A message to a session has a few lines in front that are not the sender's: `[nightherd] Context for this turn`, the time here and who it is from, then `[nightherd] End of context`.
- A message found in `delivering` after a restart is not sent again: nobody knows whether it arrived. It becomes `failed` (event `uncertain`) with that reason, for the person to send again.
- A turn that was under way when the daemon stopped gets a failed answer, so that nobody waits for it forever.

**Answers.** When a turn ends, its last text is recorded as the bot's answer to the message that began the turn, as the hooks of Phase 2 do for a terminal. If the bot gave an answer
with `reply` during the turn, that is the answer instead. A turn that failed is a failed
answer with the reason. One that was interrupted keeps what was said, with `[interrupted]` below.

**Status.** `bot.status`, `bot.list` and `overview` have `driver` and `session` for these bots: `status` (`idle`, `working`, `blocked`, `error`, `exited` or `none`), `harness`,
`capabilities`, `handle`, `active_turn`, `approvals` and `error`. Routines and `ask_bot` look at this status where they look at a terminal's for other bots.

**Approvals.** What a harness asks before it uses a tool waits in the daemon, and the bot is `blocked`. Only the person decides. It is under `waiting` in `overview`, and they are told
once, like the other things that wait. The daemon's own tools that only look are allowed without a question, as in a terminal: codex and ACP agents name such a tool in ways of their
own (`herdr__read_skill`, `read_skill (herdr MCP Server)`...), which are all taken for `mcp__herdr__read_skill`. Approvals do not outlive the session or the daemon: the turn
that asked is over then.

A question with answers to pick from that the harness asks by itself (`AskUserQuestion`, `requestUserInput`) becomes a card as in Phase 15, and the harness is told that the person sees
it. One that cannot be a card is refused with the reason, so that the harness never stands still.

### Who asks

The person may do everything. A bot or a subagent may do what is its own, and never what is the person's to decide. Until now the daemon went by what a request said of itself (`caller`).
Now it goes by where the request comes from (`src/service/identity.rs`, `src/peer.rs`), in this order:

1. **The session's endpoint.** Every session without a terminal has an endpoint of its own: a Unix socket `.state/ep/<16 hex>.sock`, or a named pipe on Windows. It is made when the session
   opens and removed when it closes. A request there is that bot's, whatever it says. Only the operations a bot needs are taken: those of the tools, `bot.reply`, `whoami`, and what a bot
   may read of itself, of transcripts, of rooms and of the library. The parameter that says who acts (`bot`, `from`, `id`) is replaced by the bot. Everything else is refused with `not_allowed`.
2. **The process, at the daemon's own endpoint.** The system says which process is at the other end (`SO_PEERCRED` on Linux, `LOCAL_PEERPID` on macOS, `GetNamedPipeClientProcessId` on
   Windows), and the daemon walks up from it. If that line reaches the process of a session, the request is that bot's. If it reaches the process of a bot's or a subagent's terminal
   (`pid` in `hc ls`, for terminals on this machine), it is that one's. A process that ended before anybody could look is nobody's: what needs to know who asks is refused.
3. **`caller`.** Otherwise the request counts as before: the terminal it says it was sent from, or the session. `nightherd-botd` now adds it to every request. It is looked at only when
   the process says nothing, so it can make a caller a bot and never the person.

The desktop app and the person's shell descend from no bot, so they are the person as before, with no token and nothing to set up. `whoami` answers `who` (`person`, `bot` or
`subagent`), `id` and `by` (`session`, `process`, `process_and_caller` or `caller`).

A bot acts only as itself. From a bot or a subagent, `dm` and `room.send` with another `from`, `bot.reply`, `bot.prompt`, `choice.ask`, `memory.propose` and `skill.propose` for another
`bot`, `task.report` for another job, and `message.send` (which is the person writing) are refused. The person may still act for any bot, as the app and the hooks do.

Every refusal of these kinds is printed and added to the audit record (Phase 18) with the kind `refused`. Refusals that earlier versions
kept in `.state/refused.jsonl` are taken into it when the home is opened.

**What this does not hold back.** The daemon, the bots and the person's programs all run as one user of the system. A bot's program that cuts itself loose from what started it
(a double fork, `setsid` with a parent that ends, a job handed to `systemd-run`, `at` or the like) is no longer below its session or terminal and passes for the person. So does one that
writes to the files of the bots' home directly, or types into another terminal through herdr-core. This stops a bot that means well, and one that is talked into something by what it
reads; it is not a sandbox against a program that sets out to deceive. Over TCP (the fallback on Windows) the process is not known, and only `caller` counts.

### One list of tools

`src/tools/catalog.rs` has every tool once: its name, what it takes, the request it is, and what the bot is told of the outcome. Two ways run them, with the same result:

- `nightherd-botd mcp <bot>` for a harness that speaks MCP (Phase 4). Names and answers are as they were.
- `nightherd-botd tool <name> [--json '<arguments>' | <argument>=<value>...]` from a shell, and `nightherd-botd tool list`. With words, text stays text and anything else is read as JSON.
  The bot is the one that calls, as `whoami` has it. The person names one with `--bot <id>`; a bot that names another is refused.

There is one new tool, `reply`: the answer of the present turn, also as `nightherd-botd reply <text>`. It is `bot.reply` with `current`. In a session the turn then ends with that text
in place of what was written last. In a terminal it is recorded as the answer to the message that began the turn. It is for bots whose harness reports nothing by itself, so `mcp` does
not list it, and takes it all the same; `mcp <bot> --reply` lists it, for a harness in a terminal that nothing reports for. It is among the tools that need no question.

Inside a session, `mcp` and every command ask at `HERDR_BOT_ENDPOINT`. If nothing listens there any more, they ask at the daemon's own endpoint, where `caller` says that this is
a session that is over.

### What every bot is told

`src/prompt/` puts together what `src/context.rs` made alone before (`nightherd-botd bot context <id>`):

1. How any assistant of the person works: `prompts/base.md`, built into the program. The person can put their own text in `<home>/.shared/prompts/base.md` (up to 16 KiB; an empty file
   counts as none). No operation of the daemon writes below `.shared`, and `.shared` can be no bot's directory, so a bot cannot change it through the daemon.
2. The bot's persona, its part as the main bot, its memory and its skills, as in Phase 3.
3. `# Tools in Nightherd`: the tools there are, and how this bot calls them. A bot whose harness has them by MCP is told their names. Any other is told to run
   `nightherd-botd --home <home> tool <name> --json '<arguments>'`, and to end every turn with `reply`, since nothing else reports its answers. `remember` is left out for a bot without
   `memory_updates`.

Every bot gets this, also one with no persona, memory or skills, which got nothing before. How it arrives is as in Phase 3 and in the table above: claude with its system prompt, codex
as instructions of the thread (in a terminal: told to read the file), an ACP agent in front of its first message, and any other program in a terminal in front of the first message
to a new terminal, as one line that names the file to read (`.state/context/<id>.md`). After a change it is said again in front of the next message, the same way. Nothing of it is
typed, so it takes none of the room a message has.

`prompts/base.md` is the design's text for this phase: it names only what there is. Cards, reactions, a vault, connected apps, shared memory and stopping everything
are not in it yet. Drafts are in what every bot is told about its tools (Phase 18), and attachments in both since Phase 19.

### Bots in a terminal

`driver: terminal` is Phase 1's way, for any program. `src/harness/terminal.rs` has what a terminal lacks compared to a protocol, and `src/service/terminals.rs` uses it. What the
daemon follows of a bot's terminal is in `.state/terminals/<bot>.json`.

**Status.** What a program reports (OSC 7501) is believed, as before. Of one that reports nothing the daemon follows the turn itself:

| | Status | `source` |
| --- | --- | --- |
| started, its screen still changes or shows no prompt yet | `unknown` | |
| its screen shows the registry's `ready` pattern, a regular expression that is tried on each line | `idle` | `tracked` |
| no pattern, and its screen stood still for 5 seconds (with a pattern that never fits: 30) | `idle` | `inferred` |
| the daemon typed a message | `working` | `tracked` |
| it handed in an answer (`reply`), or shows the `ready` pattern after its output | `idle` | `tracked` |
| its screen stood still for 30 seconds | `idle` | `inferred` |

`claude` and `codex` report, and while they have not yet (they are starting), nothing is typed, as before. `bot status` has `terminal`: `address`, `status` (the one above),
`reported_status` (core's word), `source` (`reported`, `tracked` or `inferred`), `turn` (the message whose turn is under way), `handle`, `capabilities`, and what the program says of
its work: `kind` (`permission`, `question`, `auth`), `msg`, `title`, `progress`. `bot list` and `bot show` have `terminal` with `address`, `status`, `source` and `turn` as far as the
daemon knows them without asking core.

**Input.** A message of up to 256 KiB is taken for any bot. What is longer than 24,000 bytes with all that goes in front of it is written to `.state/inbox/<bot>/` (a folder only
the user can open; files older than a week are removed), put beside the terminal with `hc put` where core can, and one line that names the file is typed. claude reads its inbox
itself, which its settings allow.

**Answers.** In this order: the harness's own hook (`claude`, `codex`, or a harness with `reply_hook`); the bot itself with `reply`; and when a turn ends without either, what the
terminal showed after the input (`hc read`, without the echo of the input and without the prompt, at most its last 16 KiB). Such an answer has `screen: true` in the transcript. It is
never used as the answer to another bot (that one is told that there was none), a routine run that ends with it counts as unsure, and for a channel it waits in the outbox until the
person sends it. Of a harness with a hook the screen is never taken.

**Stopping.** `harness::terminal::stop` presses the registry's `stop_keys`, or else core's own stop key (`hc interrupt`; with a core that has none, `esc` for a program that reports
and `ctrl+c` for one that does not). Then it looks: a program that reports has to leave `working`, and the screen of one that does not has to stand still for 2 seconds. What goes on
after 10 seconds is ended with its terminal (`hc kill`). `Service::stop_terminal` is that for a bot, and what `bot stop` and `bot interrupt` call. A terminal whose status nobody
can tell (`unknown`: claude or codex that still starts, a silent program that still settles) and that the daemon gave no turn is left alone: a stop key would end it for nothing.
One that is `blocked` in the middle of work is stopped like one that works.

**Steering.** What the person writes to a bot at work is typed at once where the registry says `steer_while_working` (`codex`). Anywhere else the work is stopped as above
and the message is typed with a line in front that says so. `claude` is among those: what is typed while it writes waits there for the end of its turn, as its structured adapter
showed, so in a terminal its work is stopped for the message as in a session. If the terminal had to be ended for that, the message is the first one that the next terminal takes,
before anything that waited longer, and still has that line in front. What bots, rooms, routines and channels send
waits for the end of the turn, as before. A core that cannot show a screen stops nothing: the message waits.

**Approvals.** A bot whose program says that it waits (`blocked`) is in `approval list` as `terminal:<bot>`, with `kind` and what it says (`reason`), and `keys`: whether
`approval allow|deny` can answer it. That presses the registry's `approval_keys`, and only for a request for permission. No harness that comes with the app has such keys, since
none was tried; the person's own file is their word for it. Anything else is answered in the terminal.

**Going on.** Where the harness's hook names its conversation (claude's `session_id`, codex's `thread-id`), the daemon keeps it as the `handle` and starts the bot's next terminal
with the registry's `resume_args`. If that terminal ends before it took a message, the handle is dropped and the next one begins anew. A new terminal that does not go on with a
conversation, while the bot has one, is told the end of it in front of its first message, as a session is. Another harness, command, driver or folder forgets the handle.

**Tools.** `claude` and `codex` have the daemon's tools by MCP as before. A harness of the registry with `mcp_config_option` is started with that option and
`.state/harness/<bot>.mcp.json`, which names `nightherd-botd mcp <bot> --reply`. Any other program uses `nightherd-botd tool`. What a bot is told of its tools follows that.

**Tools from an answer.** With `reply_tools` (`bot update <id> --reply-tools`; off by default, only the person sets it, not for a bot without a terminal) a bot whose program has
no tools by MCP can call them from its answer:

````
```nightherd-tool
{"tool": "list_bots", "arguments": {}}
```
````

Only the tools that need no question anywhere (`replies::in_blocks`) are run, as the bot, and at most 5 from one answer. The blocks are taken out of what is recorded, and what the
tools returned is the bot's next message (kind `tool`). After 3 such turns in a row no more are run until something else was typed. This also holds for an answer that was taken
from the screen, which is why only the person can turn it on.

### Stopping a bot

`bot stop <id>` (`bot.stop`) stops everything a bot is at, for good (`src/service/stops.rs`):

- its turn: a session's `interrupt`, or `stop_terminal` in a terminal;
- its subagents and coding jobs, whoever started them;
- the runs of its routines that are under way. The routines stay, and come due again as they would;
- what waits in its queue, follow-ups included;
- what it handed to other bots (`dm`, `ask_bot`, what it said in a room) and is not over, with everything those bots started for it: their turn if it is the one that works on
  the request, their subagents from that turn, what they asked of others in it. What another bot does for itself, or has waiting from somebody else, goes on.

**The work tree.** `.state/work.jsonl` (`src/work.rs`) says what was started from what. A piece of work is `turn:<bot>:<message>` (a message and the turn it begins; kind
`request` when another bot handed it over), `task:<id>` or `run:<id>`, with its `bot`, its `parent`, a `state` (`open`, `stopping`, `cancelled`, `done`) and `stopped_by`.
The parent is the turn that the starting bot is at: the turn of its session, or the one the daemon follows in its terminal. It is written down when a bot sends a `dm` or a
question, speaks in a room, or starts a job; when a job's report or a question's answer is queued (below the job or the question); and when a routine's run starts something.
A message that nothing was started from is not in it. The daemon marks what came to its own end as `done` every 5 seconds and drops it once nothing is below it; what was
stopped is dropped after a week. The file is one line per change and is written anew at a start once most of it is history.

**In this order.** First everything the stop reaches is marked `stopping` on record, queued messages are cancelled, messages being typed are revoked, and the runs are skipped.
From then on a bot whose turn is marked gets `stopped` for `dm`, `task.start` and `room.send`; tools from its answer are not run; and the answer to a question it asked is
recorded as told and cancelled instead of delivered. Then the jobs are ended (no report goes to their bot) and the turns are stopped, each after a delivery to that bot that
is under way. Then all of it is `cancelled`. Pending approvals of a stopped session turn go with it. The answer comes when that is done:

| Field | |
| --- | --- |
| `stopped` | whether everything is confirmed as stopped |
| `turns`, `tasks`, `runs`, `messages` | how many were stopped |
| `remaining` | what is not confirmed: `kind` (`turn`, `task`, `cloud_task`), `bot`, `id`, `why` |

A job in a cloud session that has begun is never claimed as stopped: its report is not waited for any more, and `remaining` names it with where to end it. A terminal
that core cannot reach is named too; on record it is over all the same, and its turn starts nothing new. Nothing of it is taken up again: after a restart of the daemon a stop
that was cut off is finished on record, and messages, jobs and runs that were stopped stay so.

**Who and how.**

- The person: `bot stop <id>`, or a message to the bot that is nothing but a word to stop while the bot has something to stop (`work::asks_to_stop`: `stop`, `stop all`,
  `stop it`, `stop now`, `stop everything`, `stop that`, `please stop`, `멈춰`, `멈춰줘`, `그만`, `그만해`, `정지`, `중지`, `스톱` and a few more, whatever the case and with `.` or `!`
  after it). That message is recorded and cancelled, never given to the bot, and `message.send` answers with `stopped`. Anything longer, or the word to a bot with nothing to
  stop, is a message like any other.
- An owner in a channel (`channel link --owner`): the same word there, also after a mention of the app. The outcome is posted in its thread. Nobody else's word does that.
- The bot itself: the tool `stop_all`, which what every bot is told now names. A bot stops only its own work; `bot.stop` for another bot, or from a subagent, is `not_allowed`.
  At a session's endpoint `bot` is always the session's bot. Called through the daemon, the tool is answered first (`stopping`) and the stop follows 300 ms later, so that
  the turn does not end under the call that asked for it.

Each of these leaves a notice in the bot's chat that says how it went, except `bot stop` by the person, whose answer says it.

`bot interrupt <id>` (`bot.interrupt`, the person's) stops only what the bot is at now: `stopped` is `idle`, `turn` or `killed`. What it started goes on and what waits comes next.

### In the window

The `bots` mod shows these bots where it showed the others. It is no new look: answers still arrive when a turn ends.

- **Status.** For a bot without a terminal, `status()` takes `session.status` from `overview`: `idle`, `working`, `blocked` or `error` ("could not start"). `none` and `exited`
  read as `idle`: the session opens with the next message. With the daemon down it is "daemon offline", since a session lives there. For a bot in a terminal, what herdr-core
  reports comes first; where it reports nothing, the window takes `terminal.status` of `overview` (`tracked` or `inferred`), if that is about the terminal the window sees.
- **Chat.** Answers of a session and of a terminal are bubbles as before. One with `screen` has a line below it that says it was read off the terminal's screen. A failed answer
  says `Failed`. A notice (kind `notice`) is a card named after what it says ("Runs without a terminal now", "Stopped", "Not everything stopped"), and what tools from an
  answer returned (kind `tool`) is a card too. Neither shows the `[nightherd]` in front.
- **Approvals.** `waiting` of kind `approval` is a card over the place to write and a line under "Needs you", each with Deny and Allow (`approval deny|allow <id>`). Such a bot
  is never listed as asking in its terminal. For a bot that is `blocked` in a terminal, the window asks `approval list` (only while `overview` has such a terminal) and
  keeps the entries with `keys`: those get Deny and Allow beside the way to the terminal, under the one id `terminal:<bot>` that the first page always had. Without `keys`
  it is "Open" as before.
- **Stop.** Stop is `bot stop <id>`, with two minutes to answer. "Stopped: …" is said only when `stopped` is true; otherwise `remaining` is listed and stays until the next
  thing is done. A message to a bot gets 190 seconds (since Phase 17: it may be a word to stop, or go into work under way); its `stopped` is said the same way. Stopping a member of a
  room is `room stop <room> <bot> --interrupt`. Only for a daemon from before this phase (`unknown_op`, `usage`) does the window press the stop key in a terminal itself.
- **No terminal.** A bot without one has no Peek, Terminal or Start, no row among the terminals' bots, and the button to the terminals does not lead to it. "Watch" in its
  chat is a plain "Working". What is beside its chat says "Runs without a terminal" in place of its terminal. Its jobs are watched in their terminals as before.
- **A session that cannot open.** `session.error` is over the place to write, with a button for `bot update <id> --driver terminal`.
- **Making and setting up.** The form for a new bot offers the programs of `harness list` that are installed (and all the person added), each with whether a bot on it runs
  without a terminal (`structured` and `verified: live`) or in one. It passes only `--harness`: the daemon decides the driver. A bot's settings have "Runs in" (`bot update
  <id> --driver structured|terminal`, for a harness with a protocol and no command of the person's own; a restart is offered after it) and, for a bot in a terminal whose
  program has no tools by MCP, a switch for `reply_tools`.

### Trying them

`tests/stops.rs` stops a bot whose work reaches into another bot and a subagent, with work of that bot's own beside; starts the daemon again; takes core away; and tries the
words to stop. `tests/terminals.rs` runs a program that reports nothing and a harness of the registry against the core in memory: the first message, the status and where it comes from, answers by
`reply` and from the screen, stopping, steering, long messages, tools and what the bot is told. `tests/sessions.rs` runs bots without terminals against the same stand-ins: delivery, answers, steering, approvals, resuming, the move of older bots, and failures; and who a request
is taken for at a session's endpoint and by its process.

`tests/harness.rs` puts all three through the same checks, against stand-ins for the programs. The same with an installed one, which may cost something:

```sh
TRY_HARNESS=claude TRY_MODEL=haiku cargo test -p herdr-bot-daemon --test harness -- --ignored --nocapture
```

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `harness list` | `harness.list` | | `harnesses`: `id`, `name`, `argv`, `structured`, `verified`, `terminal`, `built_in`, and `capabilities` at best; `problems` |
| `bot create\|update --driver <how>` | `bot.create`, `bot.update` | `driver`: `structured`, `acp` or `terminal` | `bot` |
| `approval list [--bot]` | `approval.list` | `bot` | `approvals`: `id`, `bot`, `tool`, `args`, `reason`, `review` (Phase 18), `at`; for a terminal also `terminal`, `kind`, `title`, `keys` |
| `approval allow\|deny <id> [--reason]` | `approval.decide` | `id`, `allow`, `reason`, `caller` | `approval`, `allowed`; for a terminal also `keys` |
| `bot create\|update --reply-tools\|--no-reply-tools` | `bot.create`, `bot.update` | `reply_tools` | `bot` |
| `bot status <id>` | `bot.status` | `id` | `terminal` as in "Bots in a terminal", or `session` |
| `mcp <bot> [--reply]` | | | |
| `hook claude\|codex <bot>` | `bot.reply`, `bot.prompt` | also `session`: the harness's name for the conversation | |
| `tool list` | | | `tools`, as MCP lists them |
| `tool <name> [--json '<arguments>' \| <argument>=<value>...] [--bot <id>]` | the tool's own | | `tool`, `text`, `result` |
| `reply <text> [--bot <id>]` | `bot.reply` | `bot`, `text`, `current` | `bot`, `message_id`, `duplicate`, and `accepted`: `session` when a turn takes it |
| | `whoami` | `caller` | `who`, `id`, `by` |
| `bot stop <id>` | `bot.stop` | `bot`, `caller` | `bot`, `stopped`, `turns`, `tasks`, `runs`, `messages`, `remaining`; or `stopping` for the bot's own call through the daemon |
| `bot interrupt <id>` | `bot.interrupt` | `bot`, `caller` | `bot`, `stopped` |
| `room stop <room> <bot> --interrupt` | `room.member.stop` | `interrupt` | also `stopped` |
| `channel link\|allow --owner <id,...>` | `channel.link`, `channel.allow` | `owners` | `link` |

### Limits

- Only Linux was tried. For Windows it is compiled, and for macOS not even that. That holds for a session's endpoint and for finding the process that asks, too.
- Who asks is known as far as "Who asks" says: a program that detaches itself, or that goes around the daemon, passes for the person.
- A request for which the daemon has to know who asks costs one `hc ls` when it comes from a process that is no session's.
- That a silent program is ready, or done, is a guess from a still screen unless the registry has a `ready` pattern for it or it hands in its answers. One that thinks for more
  than 30 seconds without writing anything is taken for done, and gets the next message. What was taken from its screen may have more in it than the answer, or less.
- A message of the person's stops a turn only with a core that has `hc read`; an older one makes it wait. Resuming was tried with stand-ins only, and `approval_keys` with none.
- In the window, the answers of a bot without a terminal arrive when a turn ends, not while it writes, and nothing shows what it does meanwhile. An approval shows the
  tool and a summary of what it is called with, not all of it.
- The window was tried with a stand-in for the window (`scripts/bots.test.ts`), not in the app itself.
- Subagents, coding work and the fresh runs of routines still start in terminals, with the harnesses that come with the app. A bot without a terminal can start them; they are not
  below a terminal of its own then.
- A routine that waits for an event of herdr-core (a terminal's status) does not see a bot without a terminal.
- A stop that could not be confirmed is not tried again by itself: `remaining` says what to look at. A terminal whose turn may still run keeps running until somebody
  ends it; what it still asks of the daemon for that turn is refused.
- A stop reaches what the daemon began or was asked for. What a harness runs by itself (its own background shells, its own subagents) ends with its turn or not, as the
  harness has it. A turn that the person typed into a terminal themselves has no place in the work tree: what a bot starts from it is not tied to anything.
- Words to stop are a fixed list in English and Korean. Anything else is read by the bot, which is told to call `stop_all`.
- The window's Stop is `bot stop`: it also takes back what waits and ends the bot's jobs. It has no button that ends only the turn (`bot interrupt`).
- A failure to open a session is retried like any failed delivery before the message is given up.
- claude's turn is stopped for a message of the person's, so what it was writing ends with `[interrupted]`, and what it was running is stopped.
- If a harness ends by itself, something it had started in a process group of its own can stay. When the daemon ends it, that is found and ended too, unless its parent had ended before.
- What codex runs in the background after a turn cannot be seen or stopped alone: that is only in its experimental protocol. Closing the session ends it.
- An ACP agent that cannot allow something just once cannot be allowed it here.

## Phase 17: chat as it happens

Until here a chat was told of a turn when it was over. Since this phase it shows a turn while it happens: the daemon keeps a timeline for each
conversation and tells the events that follow it, and the `bots` mod draws a bot's chat from both (see "In the window" below).

Nothing here is new to bots. `events.since`, `timeline.list`, `timeline.seen` and `turn.continue` are not taken at the endpoint of a bot's
session, and the last two are refused to a bot that asks through the daemon. The store stays what routines, channels, `ask_bot` and reflection
read: an answer is still one `replied` line there, whatever the timeline shows of it.

### Conversations and their timelines

A conversation is `bot:<id>` (the person and one bot, with all that reaches that bot) or `room:<id>`. Its timeline is
`.state/timeline/bot-<id>.jsonl` or `room-<id>.jsonl` (a colon cannot be in a file's name on Windows): one JSON line for each entry, and one for
each change of an entry later. Reading folds the changes into their entries. Every line has a `seq` that rises by one in its conversation.

Every line of a bot's log and of a room's transcript is mirrored into the timeline as it is written. When the store opens, lines that are not
there yet are added: all of them for a home from before this phase, so what was said earlier is in the chat, and those that a crash kept out.
Only the timeline has what the store never knew: each text between tools, the tools, what was asked to be allowed, and how turns ended. It
is removed with its bot or room.

An entry, as `timeline.list` and the `entry` event have it:

```json
{
  "seq": 7,
  "id": "e-7",
  "conv": "bot:ada",
  "at": "2026-12-22T09:00:00.000Z",
  "author": "bot:ada",
  "kind": "text",
  "turn": "m-1a29b0c3c00-93081b56cf213e0c",
  "reply_to": null,
  "body": { "text": "Done", "part": "second:0", "reply": "m-1a29b0c3c00-9ee38353c7d95de3" },
  "updated_at": "2026-12-22T09:00:01.000Z"
}
```

- `id` is what updates name. `m-<message id>` is a message to the bot or a question it asked, `s-<message id>` what it sent to another bot,
  `r-<message id>` an answer, `n-<message id>` a notice, `a-...` an approval (the id that `approval.decide` takes), and `e-<seq>` anything else.
- `author` is `user`, `bot:<id>`, `system`, `task:<id>`, `routine:<id>` or `channel:<sender>`.
- `turn` is the id of the message that began the turn it belongs to, or null. A message is of the turn that it begins.
- `reply_to` is kept for later phases and is null.
- `updated_at` is there once something changed about it.

`body` by `kind`:

| `kind` | `body` |
| --- | --- |
| `text`, a message to the bot | `text`, `source` (`message`, `dm`, `question`, `answer`, `room`, `task`, `routine`, `channel`), `delivery` (`queued`, `delivering`, `delivered`, `failed`, `cancelled`), `error`; `from` when it is not the person's; `client_id` of a message of the person's own, when its sender gave it one; `outside: true` when it may come from outside; `room` for a room's message (then `text` is what was said there); `continues: true` for one that `turn.continue` wrote; `steered` once it went into work under way: `steered` (the harness took it into its turn) or `redirected` (the turn was stopped for it) |
| `text`, what a bot in a session wrote | `text`, `part`; `partial: true` when its turn ended before it was written to the end; `reply` (the id of the store's answer) on the last one of a turn |
| `text`, an answer by other ways | `text`, `source` (`reply`, or `routine` for a routine's own run), `via` (`hook`, `reply`, `screen`, `session`), `failed: true`, `screen: true` (taken from the terminal's screen: a guess) |
| `text`, what the bot sent to another one | `text`, `source`, `to` |
| `text`, in a room | `text`, `source: "room"`, `hop`, and `via` when it came through a channel |
| `tool` | `name`, `status` (`running`, `done`, `failed`), `input`, `call`; once it is over `duration_ms` and `output`; `input_clipped`, `output_clipped` when they were cut; `via: "daemon"` for a daemon's tool that a bot in a terminal ran |
| `approval` | `tool`, `args`, `reason`, `state` (`pending`, `allowed`, `denied`, `expired`); `denied_because`; `args_clipped` |
| `choice` | `question`, `options`, `several`, `state` (`open`, `answered`, `skipped`, `closed`); `outside: true` when it was asked after something from outside; once answered `picked`, `answer`, `answer_id`, `delivery` |
| `system`, a notice | `type: "notice"`, `text` |
| `system`, the end of a turn | `type: "turn"`, `outcome` (below), `error`, and `continued: true` once it was gone on with |
| `system`, what the daemon itself gave the bot | as a message, with `source` `reflection` or `tool` |

A tool whose turn ended before it did is `failed`. An approval that nobody waits for any more (its turn ended, or the daemon did) is `expired`.
`approval.list` and `approval.decide` are as before.

### Events

`events.since` is how a chat follows: it answers with what happened after a cursor, and waits for the first event when there is none yet, up
to `wait_ms` and never more than 20 seconds. Without a cursor it answers at once with the cursor to begin from. While it waits the store is
free, other requests go on, and the daemon takes in what the sessions say every 25 ms, so a text shows as fast as it is written.

```json
{ "cursor": "1a29b0c3c00945ad923dd6844a7-15", "events": [ ... ], "reset": false }
```

A cursor is the daemon's run and a number. The daemon keeps the last 4096 events (8 MiB at most) in memory and gives 256 at a time. For a
cursor of another run, or one older than what is kept, the answer has `reset: true`, no events and the cursor of now: load the timelines again
with `timeline.list` and go on from the cursor that it gives.

Every event has `cursor`, `conv`, `type` and `at`:

| `type` | Also | When |
| --- | --- | --- |
| `entry` | `entry`: all of it | an entry was added to the timeline |
| `update` | `id`, `seq`, `body`: only what changed, to be laid over the entry's `body` | a tool ended, a message was delivered, an approval was decided... |
| `delta` | `turn`, `part`, `text`: more of a text that is being written | at most every 80 ms for each text. Not kept in the timeline |
| `status` | `status` (`idle`, `working`, `blocked`, `error`, `exited`...), `source` (`reported`, `tracked`, `inferred`), and what is known of `detail`, `kind`, `title`, `msg`, `progress` | the bot's status changed, or what it reports of its work |
| `turn_started` | `turn` | |
| `turn_ended` | `turn`, `outcome`, `error`, `entry`: the id of the turn's entry | |
| `stopping` | | `bot.stop` began |
| `stopped` | `report`: what `bot.stop` answers | `bot.stop` is over. Stopped it is when `report.stopped` is true; otherwise `report.remaining` says what is not |
| `seen` | `seq` | the person saw the conversation up to there, in any window |

A `delta` adds to the text of its `part`. The `entry` of a text with the same `part` and `turn` replaces what was written of it so far.
`title`, `msg` and `progress` of a bot in a terminal are asked from herdr-core only while somebody followed the events within the last 45
seconds.

One turn of a session that writes, uses a tool and writes again:

```json
{"cursor":"r-1","conv":"bot:ada","type":"entry","at":"...","entry":{"seq":1,"id":"m-m-1","conv":"bot:ada","at":"...","author":"user","kind":"text","turn":"m-1","reply_to":null,"body":{"text":"Build it","source":"message","delivery":"queued"}}}
{"cursor":"r-2","conv":"bot:ada","type":"update","at":"...","id":"m-m-1","seq":2,"body":{"delivery":"delivering","error":null}}
{"cursor":"r-3","conv":"bot:ada","type":"update","at":"...","id":"m-m-1","seq":3,"body":{"delivery":"delivered","error":null}}
{"cursor":"r-4","conv":"bot:ada","type":"turn_started","at":"...","turn":"m-1"}
{"cursor":"r-5","conv":"bot:ada","type":"status","at":"...","status":"working","source":"reported"}
{"cursor":"r-6","conv":"bot:ada","type":"delta","at":"...","turn":"m-1","part":"first:0","text":"Look"}
{"cursor":"r-7","conv":"bot:ada","type":"entry","at":"...","entry":{"seq":4,"id":"e-4","conv":"bot:ada","at":"...","author":"bot:ada","kind":"text","turn":"m-1","reply_to":null,"body":{"text":"Look","part":"first:0"}}}
{"cursor":"r-8","conv":"bot:ada","type":"entry","at":"...","entry":{"seq":5,"id":"e-5","conv":"bot:ada","at":"...","author":"bot:ada","kind":"tool","turn":"m-1","reply_to":null,"body":{"name":"Bash","status":"running","input":{"command":"make"},"call":"c1"}}}
{"cursor":"r-9","conv":"bot:ada","type":"update","at":"...","id":"e-5","seq":6,"body":{"status":"done","duration_ms":1200,"output":"made"}}
{"cursor":"r-10","conv":"bot:ada","type":"delta","at":"...","turn":"m-1","part":"second:0","text":"Do"}
{"cursor":"r-11","conv":"bot:ada","type":"entry","at":"...","entry":{"seq":7,"id":"e-7","conv":"bot:ada","at":"...","author":"bot:ada","kind":"text","turn":"m-1","reply_to":null,"body":{"text":"Done","part":"second:0"}}}
{"cursor":"r-12","conv":"bot:ada","type":"update","at":"...","id":"e-7","seq":8,"body":{"reply":"m-2"}}
{"cursor":"r-13","conv":"bot:ada","type":"entry","at":"...","entry":{"seq":9,"id":"e-9","conv":"bot:ada","at":"...","author":"system","kind":"system","turn":"m-1","reply_to":null,"body":{"type":"turn","outcome":"completed"}}}
{"cursor":"r-14","conv":"bot:ada","type":"turn_ended","at":"...","turn":"m-1","outcome":"completed","error":null,"entry":"e-9"}
{"cursor":"r-15","conv":"bot:ada","type":"status","at":"...","status":"idle","source":"reported"}
```

### Opening a chat

`timeline.list` gives a page of a conversation, oldest first, and all that a chat needs to go on from there:

```json
{
  "conv": "bot:ada",
  "entries": [ ... ],
  "more": true,
  "cursor": "1a29b0c3c00945ad923dd6844a7-15",
  "live": {
    "status": { "status": "working", "source": "reported" },
    "turn": "m-1a29b0c3c00-93081b56cf213e0c",
    "started_at": "2026-12-22T09:00:00.000Z",
    "parts": [ { "part": "msg:0", "text": "Hel" } ],
    "stopping": false
  },
  "seen": 4,
  "last": 7,
  "continue": null
}
```

`cursor` is from before the page was read: an event after it may say what the page already has, and none is missing. `live` is the turn under
way, with what it wrote so far of texts that are no entries yet, so a chat that is opened in the middle of a turn shows it. `more` says that
there are older entries: ask again with `before` set to the lowest `seq`. `limit` is 100 unless given, and 1000 at most.

`seen` is up to where the person has seen the conversation, and `last` the `seq` of the last thing said to them there (not their own
messages, and not how a turn ended): there is something unread while `last` is above `seen`. `timeline.seen` with a `conv` moves `seen` to
`seq`, or to the end, never back; it always answers with `seen` and `last` of every conversation. The marks are in `.state/timeline/seen.json`,
so every window has the same.

### In a session

What a bot without a terminal writes is told in `delta` events while it writes. Each text that is finished is an entry of its own: what
it says before a tool and after it are two bubbles with the tool between them. A tool is an entry when it starts and is updated when it
ends. The store gets the turn's answer once, as before, and the last text's entry names it in `reply`.

### In a terminal

A bot in a terminal has no events of its own. Its answer is an entry however it got here (`via`: the harness's hook, the `reply` tool, or its
screen, which is marked as a guess). The daemon's tools that it runs through `nightherd-botd mcp` or `nightherd-botd tool` are `tool` entries:
those commands tell the daemon after each call (`tool.note`), and the daemon keeps that only from the bot itself. What it does with its own
tools is on its screen and nowhere else. Its status, and `title`, `msg` and `progress` if its program reports them, are `status` events.

### A message into work

What the person writes while a bot works changes the work at once, on every path, and its entry says how in `steered`:

| The bot runs | What happens | `steered` |
| --- | --- | --- |
| in a session of codex | the turn takes it in | `steered` |
| in a session of claude, or of an ACP agent | the turn is stopped, and a new one begins with it | `redirected` |
| in a session whose turn refuses it | the turn is stopped, as above | `redirected` |
| in a terminal | the turn is stopped (the registry's stop keys, then `hc interrupt`), and it is typed | `redirected` |

Since this phase a bot in a terminal is asked at once, also without `deliver`, and the request waits up to 8 seconds for the terminal to
take it. Two things still wait: a terminal that is `blocked` (it asks the person something on its screen, and typing there would answer
that), and a core from before `hc read`, which cannot stop a turn. What is not the person's own message (other bots, rooms, channels,
jobs, routines, a picked answer) waits for the turn to end, as before.

### How a turn ended

Every turn ends with a `system` entry and a `turn_ended` event that say how:

| `outcome` | |
| --- | --- |
| `completed` | |
| `interrupted_by_user` | the person stopped it (`bot stop`, `bot interrupt`, a word to stop), or the bot itself with `stop_all` |
| `redirected` | it was stopped for a message of the person's, which began the next turn |
| `failed` | the harness said so; `error` has why |
| `disconnected` | its program or terminal ended, or the daemon did, while it was under way |

What a session had written of a text when its turn ended early stays, as an entry with `partial: true`.

A turn that `failed` or was `disconnected` can be gone on with, until the person says something else: `timeline.list` then has
`continue: {"turn": <entry id>, "outcome": ...}`. `turn.continue` sends the bot a message of the person's that tells it to carry on (its entry has
`continues: true`), once for each turn. A turn that the person stopped or redirected cannot be continued: `not_found`.

### Stopping

`bot.stop` tells `stopping` when it begins and `stopped` with its report when it is over, so a chat says "stopping" in between and "stopped"
only for a report whose `stopped` is true. `live.stopping` of `timeline.list` is true in between.

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `timeline <conv> [--limit <n>] [--before <seq>]` | `timeline.list` | `conv`, `limit`, `before` | `conv`, `entries`, `more`, `cursor`, `live`, `seen`, `last`, `continue` |
| `timeline seen [<conv> [--seq <n>]]` | `timeline.seen` | `conv`, `seq`, `caller` | `seen`, `last`: a `seq` for each conversation |
| `events [--cursor <cursor>] [--conv <conv>] [--wait <ms>]` | `events.since` | `cursor`, `conv`, `wait_ms` | `cursor`, `events`, `reset` |
| `bot continue <id>` | `turn.continue` | `bot`, `caller` | as `message.send`, and `turn`: the entry of the turn that it goes on with |
| | `tool.note` | `bot`, `tool`, `args`, `ok`, `output`, `ms`, `caller` | `bot`, `noted` |

The client waits 10 seconds longer for `events.since` than the daemon is asked to. A command that stands in for a daemon that does not run
never waits: nothing happens in it. For `message.send` the client waits 180 seconds, as for `bot.stop`: a message into work under way is
answered once the work took it or was stopped for it, and a word to stop once all has stopped.

### In the window

The `bots` mod draws a bot's chat from its timeline and follows it by the events. Rooms, and every chat with a daemon from before this phase
(`unknown_op` or `usage` for `timeline` or `events`) or with none that runs, are read from `room history` and `history` as before.

- **Following.** `store.js` has one loop for all copies of the mod in a window: `events --cursor <cursor> --wait 20000`, with 30 seconds for the
  command. It runs while a chat shows (a copy says so every second, and whoever sees that nobody follows begins), and ends 8 seconds after the
  last one. Each copy waits for the loop's next round and applies the events of its open chat at once. The first cursor, and an answer with
  `reset`, make every chat read its timeline again. An answer that comes at once with nothing in it means that no daemon runs: the loop then
  waits 1, 2, 5 and then 15 seconds between its questions instead of spinning, and a daemon that knows no events is not asked again. The look
  at everything (`overview`, every 2.5 to 8.5 seconds) stays as it was, and is asked for early when a turn begins or ends.
- **Reading.** `timeline bot:<id> --limit 200`, and `--before` for more than the daemon gives at once. Events that come while it is read are
  kept and applied after it; those up to the page's `cursor` are passed over. While events come the timeline is not read again, except for
  "Show older" and for a message that was sent and is not in it yet.
- **Texts.** Each text of a session is a bubble of its own. A `delta` grows the bubble of its `part` (from `live.parts` when the chat is opened
  in the middle of a turn), and the part's `entry` takes its place. `partial` says below the bubble that the turn ended while it was written.
  Messages to the bot from other bots, rooms, jobs, routines and channels, notices, the daemon's own questions and questions with options are
  drawn as they were, from the same texts.
- **Tools.** Tools that follow each other are one card with a line for each: name (without `mcp__<server>__`), the argument that says most,
  and `Running…`, the time it took, or `Failed`. A click shows what it was given and the first 40 lines of what it returned. More than
  three in a row fold into one line ("5 tools · 12 s · 1 failed"). A daemon's tool that a bot in a terminal ran looks the same.
- **Approvals.** An `approval` entry is a card where it was asked: the tool, the reason, Details for the arguments, and Deny and Allow while it
  is `pending` (`approval deny|allow <id>`). After that it says Allowed, Denied (with `denied_because`) or Expired. The card over the place to
  write is left out for what the timeline has. What a bot asks in its terminal is as before: Deny and Allow where the daemon knows the keys,
  else the way to the terminal.
- **A message into work.** What is written while a bot works is sent at once (`send`, with 190 seconds to answer, since the daemon answers
  after the work took it or was stopped for it). Its bubble is there from the click on, is the entry with its `client_id` once that comes,
  and says below it "Went into the work under way" (`steered`) or "Redirected the work" (`redirected`).
- **Stop.** While `bot stop` runs, and between `stopping` and `stopped` for a stop that was begun elsewhere (`live.stopping`), the button and
  the sign that the bot works say "Stopping…". "Stopped: …" is said only for a report whose `stopped` is true, from the command's answer or,
  for a stop begun elsewhere, from the `stopped` event; otherwise what `remaining` lists is said and stays.
- **How a turn ended.** A turn that `completed` says nothing. Others are a line: "Stopped", "Stopped for your next message", "The turn
  failed: …", "Cut off: …". Continue (`bot continue <id>`) is beside a turn that `failed` or was `disconnected` while `continue` of
  `timeline.list` names it, and never beside one the person stopped. The message that `turn.continue` writes is one line, "You asked it to go on".
- **Terminals.** Answers are bubbles however they came; one from the screen says so. While the bot works, the way to its terminal ("Watch")
  also says `title`, `msg` and `progress` of the last `status` event. Peek and Terminal are as before.
- **Seen.** `overview` is followed by `timeline seen`; with its marks, something is new in a conversation while `last` is above `seen` (a dot,
  where a count was), and the open chat tells `timeline seen <conv>` when something was said in it. `entry` and `seen` events move the marks
  before the next look. Once per app home (`bots.seenMoved`) what the windows had counted in `bots.seen` goes to the daemon: a conversation
  with nothing new there is seen to its end, and where no window ever looked, all are.
- **Scrolling.** A chat stays at its end while more is written, and where the person scrolled to otherwise, as before.
- **Notifications** are posted with `notify()` and what Settings > Alerts chose, not as system notifications of the mod's own, so there is
  nothing for `nextSystemNotificationClick` to open yet.

### Limits

- A room's chat is read from `room history` as before; only that something was said there comes by an event.
- What a message's delivery went through ("How it got there") is not in a timeline: only how it stands now.
- Where the daemon keeps what was seen, the lists show that something is new, not how much.
- Only Linux was tried. For Windows it is compiled.
- What a tool is called with is kept up to 4 KiB and what it returns up to 8 KiB; what is asked to be allowed up to 16 KiB. A timeline itself
  only grows, as the bot's log does.
- Timeline lines are not synced to the disk one by one. After a crash of the machine, what only the timeline had of the last moments (tools,
  texts between them, how a turn ended) can be missing; messages and answers are added again from the store.
- A turn's partial text is kept once the turn ends. Of a turn that was under way when the daemon ended, what was not a finished text is gone.
- A message from before this phase has no `steered`, and a turn from before it no entry for how it ended. An answer that was caught up on
  has no `via`.
- A bot's own tools in a terminal (its shell, its editor) are not in the timeline, and a terminal's turn that the person typed themselves
  has an end only if the daemon followed it.
- In a bot's conversation a room's message shows what was said there, not what the bot was told around it.
- `events.since` and `timeline.list` are open to whoever can reach the daemon's endpoint, as `history.list` is: only a session's endpoint
  refuses them.
- A status is told when the daemon looks, which for a terminal is at a request, at an event of herdr-core, or at the daemon's tick.

## Phase 18: safety, the daemon's first half

What a bot may do by itself is only as good as what is kept from it and what is on record. This half has the parts
that hold without a window: a record of what was decided, a vault for secrets, secrets kept out of chats, and drafts
that only the person sends. Balanced autonomy, the automatic review with the person's rules, and the window for all
of it follow in the same phase.

### The audit record

`.state/audit.jsonl` has one line for each thing that was decided, changed or refused:

```json
{"at":"2026-12-29T09:12:03.120Z","actor":"person","bot":"ada","kind":"approval","summary":"Bash: rm -r build","outcome":"allowed"}
```

- `actor`: `person`, `daemon`, `bot:<id>` or `task:<id>` (a subagent).
- `bot`: the bot it is about, or null.
- `summary`: one line of at most 400 characters. What looks like a secret is masked in it, as in a chat (below).

| `kind` | `outcome` | When |
| --- | --- | --- |
| `approval` | `allowed`, `denied` | the person answered what a harness asked to be allowed, in a session or a terminal |
| `permission` | `created`, `changed` | a bot was made, or its autonomy, driver, harness, command, working directory, memory updates, reply tools or packs changed; the summary has before and after |
| `settings` | `changed` | `settings.update` |
| `routine` | `created`, `proposed`, `deleted` | a routine was made, suggested by a bot, approved (`created`) or removed |
| `secret` | `set`, `deleted`, `used` | by name only; `used` when a channel connects with its tokens |
| `draft` | `edited`, `sending`, `marked_sent`, `discarded` | what the person did with a draft: changed it, sent a channel's, marked it as sent by themselves, or discarded it |
| `refused` | `refused` | a bot or subagent asked for what is the person's: the summary is `<op>: <why>` |

No value of a secret, no body of a draft and no text of a message is written there. Beyond 1 MiB the file becomes
`audit.1.jsonl` (replacing the one before) and a new one begins, so at most about 2 MiB are kept.

### The vault

Secrets have names (`github.token`, `channel.work.bot`: letters, digits, `.`, `_`, `-`, beginning with a letter or digit, up to 128 bytes) and values of up to 64 KiB. Where
they are kept is chosen once, the first time the vault is used, and remembered in `.state/vault/backend`:

| Backend | Where | Chosen when |
| --- | --- | --- |
| `keychain` | the login keychain of macOS, through `security` | on macOS |
| `credential_manager` | the Windows Credential Manager | on Windows |
| `secret_service` | the Secret Service of the desktop, through `secret-tool` | on Linux, if `secret-tool` is installed and the service answers |
| `file` | `.state/vault/secrets.enc` | otherwise, and with `NIGHTHERD_VAULT_BACKEND=file` |

With a system's store, `.state/vault/names.json` has the names, and every value is one item of the service
`nightherd-botd` there. The file is `{"v":1,"cipher":"chacha20-poly1305","nonce":"<hex>","data":"<hex>"}`: all secrets as one JSON object,
encrypted and authenticated with the 32-byte key in `.state/vault/key`. Both are readable by your account only (0600 in a 0700
directory), and a file that others can read is refused. The key lies beside the file: that protects a copy of the file alone
(a backup, a sync) and shows tampering, not against a program that runs as you and reads both. No value is ever an argument of a command,
of the daemon's or of the system's tools: they are passed on standard input.

No operation gives a value back. `vault set` writes into the vault itself, after the daemon confirmed that the person runs it, and tells
the daemon only the name.

**What is kept from a bot.**

- Its program is started without `HERDR_SLACK_APP_TOKEN` and `HERDR_SLACK_BOT_TOKEN`, and without any variable of the daemon's
  whose value has a secret of the vault in it. Nothing of the vault is in its arguments.
- For claude, in a session and in a terminal, the settings it is started with deny its tools for files (`Read`, `Edit`, which cover
  searching and writing) under `.state/vault`, `.state/secrets`, `.state/ep`, `.state/channels`, `.state/sessions`, `.state/harness`,
  `.state/messages`, `.state/rooms`, `.state/timeline`, `.state/changes`, `.state/tasks`, `.state/routines`, `.state/terminals`, the
  files `audit.jsonl`, `audit.1.jsonl`, `drafts.jsonl`, `settings.json`, `work.jsonl`, `lock` there, and the daemon's own endpoint.
  `.state/context`, `.state/library` and `.state/inbox` stay readable: a bot is told to read there. Nothing under `.shared` is changed
  with them either: the person's rules for the safety review, their text for every bot, the harnesses they added. The same settings name the vault
  under `sandbox.filesystem.denyRead`, which counts only if the person turned claude's sandbox on.
- Codex in a session runs in its `workspace-write` sandbox once the bot's autonomy is above `ask`. That limits where it writes, not
  what it reads.
- Every operation of the vault, the audit record and settling drafts is refused to a bot and a subagent.

**What this does not hold back.** Bots run as your account. A command that a bot is allowed to run (a shell, a script) reads what you can
read: the vault's file and its key, or the system's store if that hands a value to any program of yours without asking. The rules above keep
a bot from coming across a secret and from being talked into reading one with its file tools; they are no wall against a program that
means to. That takes another user of the system or a sandbox around the bot, which is not in this phase. Working directories were not
moved under `~/Nightherd/workspaces` either.

### Secrets in chats

The rules that find secrets in what goes out to a channel (Phase 6) now also mask them where a chat shows text: in every entry and
update of a timeline, in the text of an answer while it is written, and in what a tool was called with and returned. A match becomes
`[hidden: <rule>]` (`[hidden: github_token]`), and a value that is in the vault becomes `[secret]`.

A message of the person's with a secret in it (`message.send`, and `room.send` from the person) is not sent. The error has the code
`secret_found` and names the rule, never the value, so that a window can offer to put it into the vault instead. With `keep_secret: true`
(`--keep-secret`) it is sent as it is: the bot reads all of it, and the chat shows it masked.

### Drafts

What would leave the machine in the person's name (a mail, a post, a message) a bot prepares and the person sends. A draft:

```json
{"id":"d-1a2c21aa676-7ae80dcb3b3681a5","bot":"ada","kind":"email","target":"mina@example.com","title":"Friday",
 "body":"See you at ten.","state":"pending","warning":null,"outcome":null,"created":"…","updated":"…"}
```

- `kind` is a word of the bot's (`email`, `post`, `message`...). `channel` is kept for what waits in a channel's outbox.
- `state`: `pending`, `sending` (on its way: a channel's, or one that a connected app sends), `sent`, `discarded`, `failed`, `unsure` (it may have gone out).
- `warning`: why to look twice, for instance a secret in the body. `outcome`: how it ended, or why it did not go out.
- `target` and `title` are one line of up to 500 bytes, the body up to 64 KiB. A bot has at most 20 drafts that wait; the last 500
  settled ones are kept in `.state/drafts.jsonl`.

A bot makes one with the tool `draft` (`draft.create`), for itself only; a subagent makes none. The same request twice is one draft.
Changing, sending and discarding are the person's:

- `draft.edit` changes `title`, `target` and `body` of a pending draft; of a channel's, only the body. `without` (a list of
  names) takes out of a draft for a connected app what goes with it beside those (see "A draft that the person sends").
- `draft.send` sends a channel's draft (as `channel outbox approve` does). Of any other kind it answers with the code `no_backend`
  and leaves the draft pending: nothing delivers those yet, connectors come in a later phase. A draft that is sent or on its way
  answers `duplicate: true` and is not sent twice. An `unsure` one answers with the code `unsure` unless `again: true` is given:
  it is never sent again by itself.
- `draft.done` marks a draft that the person sent themselves as `sent`; twice is once (`duplicate: true`).
- `draft.discard` ends it as `discarded`; twice is once. A discarded draft cannot be sent and a sent one not discarded (`conflict`).
- A draft that a connected app is sending (`sending`) is not changed, marked or discarded (`conflict`): each of these looks at
  the draft with the store held, as the send does when it begins, so neither overwrites the other.

`draft.list` has the drafts and the channels' outboxes in one list, the oldest first, only those that are not settled unless `all` is
given; a bot sees its own. The channels' own commands (`channel outbox`, `approve`, `reject`) work as before, on the same things.

A bot's draft is an entry of kind `draft` in its timeline under the draft's id, updated as the draft changes:

```json
{"kind":"draft","id":"d-…","author":"bot:ada","body":{"draft_kind":"email","target":"mina@example.com","title":"Friday",
 "text":"See you at ten.","state":"pending","warning":null,"outcome":null}}
```

A draft that a connected app sends also has `via` (the plugin) and `with` (all that the app is given beside target, title and
text, as an object; `{}` when there is nothing). `text` is cut at 16 KiB (`text_clipped`). In `overview`, `waiting` has a draft that is pending, failed or unsure as `kind: "draft"` with
`id`, `bot`, `title`, `text`, `draft_kind`, `target`, `state`, `at`; a channel's stays `outgoing` there, as before. The person is told once
that a draft waits (`routine.notices`, `kind: "draft"`).

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `audit [--bot <id>] [--limit <n>]` | `audit.list` | `bot`, `limit` (100, at most 5000) | `records`, the latest first |
| `vault list` | `vault.list` | | `names`, `backend` |
| `vault set <name>` (the value on standard input) | `vault.note` | `name` | `name`, `backend` |
| `vault handoff [--cancel <id>]` | | | `id`, `path`; or `cancelled` |
| `vault set <name> --handoff <id> [--from-message]` | `vault.note` | `name` | `name`, `backend`; with `--from-message` also `rest` |
| `vault delete <name>` | `vault.delete` | `name` | `deleted` |
| | `draft.create` | `bot`, `kind`, `target`, `title`, `body`, `client_id`, `caller` | `draft`, `duplicate` |
| `draft list [--bot <id>] [--kind <kind>] [--all] [--limit <n>]` | `draft.list` | `bot`, `kind`, `all`, `limit` | `drafts` |
| `draft show <id>` | `draft.show` | `id` | `draft` |
| `draft edit <id> [--title <text>] [--target <text>] [--body <text>] [--without <name>[,<name>]]` | `draft.edit` | `id`, `title`, `target`, `body`, `without` | `draft` |
| `draft send <id> [--again]` | `draft.send` | `id`, `again` | `draft`, `duplicate` |
| `draft done <id>` | `draft.done` | `id` | `draft`, `duplicate` |
| `draft discard <id>` | `draft.discard` | `id` | `draft`, `duplicate` |
| `send <bot> <text> --keep-secret`, `room send ... --keep-secret` | `message.send`, `room.send` | `keep_secret` | as before |

All but `draft.create`, `draft.list` and `draft.show` are the person's alone. `vault.note` only records that the person stored a secret
that is in the vault; without one of that name it answers `not_found`.

**Handing a value over without standard input.** A window's mods run commands without a standard input, and a value must never be
a word of a command. So `vault handoff` makes an empty file that only your account can read (0600, in the 0700 folder
`.state/vault/handoff`, its name 32 random hex digits) and prints its `id` and `path`; the window writes the value into it; and
`vault set <name> --handoff <id>` moves the value into the vault and removes the file, whether or not storing worked. The file
must still be private and at most 256 KiB; line ends at its end are dropped. `--from-message` takes a whole message that was
refused with `secret_found`: the first secret in it goes into the vault, and `rest` is the message with `[in the vault: <name>]` in
its place (`no_secret` if nothing in it can be taken out as one value, as with a private key). `vault handoff --cancel <id>`
removes a file that was not used. Files older than ten minutes are removed when one is made, when the daemon starts and with
`vault.list`. All of it is the person's alone, as `vault set` is.

### Limits

- Balanced autonomy and the review of what a bot is about to do are in the second half, below; the window for all of it after that.
- Only the file vault was run, on Linux. The backends for the Secret Service, macOS and Windows are compiled and not tried.
- claude 2.1 takes the settings as they are written: with them its `Read` of a file in the vault and its `Write` under `.shared` end with
  "denied by your permission settings" (tried in a session). `sandbox.filesystem.denyRead` is accepted with them; that claude's sandbox,
  once the person turns it on, then keeps commands from the vault was not tried.
- Masking is by the rules of Phase 6 and by the values in the vault. A secret that looks like neither is shown as it is.
- The store and a bot's transcript keep what was said, unmasked: bots answer from them. Timelines and events are masked, and so
  is what `history.list` and `room.history` answer to the person; a bot that asks for its own history gets it as it was said.
- A bot in a terminal is started by herdr-core, with herdr-core's environment and not the daemon's.
- Drafts of other kinds than `channel` are delivered by nobody yet.
- The audit record is a file of yours: a program that runs as you can change it.

## Phase 18: safety, the daemon's second half

A bot that asks about everything is not used, and one that asks about nothing is not trusted. `balanced` is between them and is
what a new bot has: it changes files where it works without a question, a safety review looks at the rest, and what cannot be
taken back waits for the person at a card.

### Balanced

- `autonomy` is `balanced` unless something else is said. Its harness is started as one that asks (claude without
  `--permission-mode`, codex with the `workspace-write` sandbox and `approvalPolicy: "untrusted"`, an ACP agent in the mode it
  starts in), so that what it is about to do reaches the daemon: claude's `can_use_tool`, codex's approval requests, ACP's
  `session/request_permission`. The daemon answers them, or the person does.
- What a harness does not ask about, the daemon does not see: claude runs `ls` and reads files where it works by itself.
- **In a terminal** nothing of this reaches the daemon. A balanced bot there is started like one that asks, and its program asks
  the person in its terminal as before. `bot.show` says who looks at what a bot does as `reviewed_by`: `daemon` (balanced, in a
  session), `tools_only` (balanced, in a terminal: only the daemon's own tools are reviewed), `harness` (`edits`, `auto`) or
  `person` (`ask`).
- **Bots from before.** `bot.json` has `autonomy_settled: true` once its autonomy was said since there is `balanced`: when a bot is
  made, and whenever `autonomy` is set. When the daemon starts, a bot without it that has `ask`, or no `autonomy` at all, is moved to
  `balanced` and told so once in its chat (the notice `balanced-<bot>`, and a line in the audit record); one with `edits` or `auto`
  keeps it. All of them are settled then, so an `ask` that the person picks later stays.
- A bot that another bot makes with a `working_directory` and no `autonomy` starts at `ask`. Subagents and the coding agent have
  no `balanced`: a subagent of a balanced bot asks, and `coding-autonomy balanced` is `invalid`.
- A balanced bot may read a channel. A turn that somebody outside began (`Trail.outside`: a channel, or what follows from one
  through a dm, a room, a job or an answer picked) is asked about like a turn of a bot at `ask`, whatever its rules allow. `edits`
  and `auto` are the harness's own modes for a whole session, so for such a turn the daemon closes the session and resumes it
  at `ask`, and puts it back for the person's next turn (Phase 26). In a terminal that cannot be done, and such a bot still
  cannot be linked to a channel (Phase 8).

### What happens to a request

In this order; the first that fits decides.

1. **Never.** Reading the vault (`.state/vault`, `.state/secrets`), with a file tool or in a command, is refused. Not only when
   it is named: also a command or a search that runs in the vault, a command that runs in the bots' home or its `.state` (where
   `cat vault/key` or `grep -r . .` needs no name), a word of a command that leads there from where the command is by then
   (after `cd`, through `*` and `?`, in `sh -c`, between backticks or in `$(…)`), and `grep` or `search` over a folder that
   holds the vault.
2. **The person's rules that hold back**: a `deny` rule refuses, then an `ask` rule asks. After them, the daemon's own tools that
   need no question anywhere (Phase 4) are allowed, so a rule of the person's can hold one of those back too. If the rules cannot
   be read, those tools are still allowed and everything else asks.
3. **What no rule allows**, each time at a card:
   - Nightherd's own: its files in the bots' home other than the bot's folder (and `bot.json`, `SOUL.md`, `MEMORY.md`, `skills`
     there, which have their own ways to change), commands that run `nightherd-botd`, and the usual places of keys (`.ssh`,
     `.aws`, `.gnupg`, `.env` and the like). So no rule lets a bot answer its own approvals or change the rules.
   - What cannot be taken back or leaves the machine: deleting (`rm`, `git clean`, `git reset --hard`, `DROP TABLE`…), sending and
     publishing (`git push`, `curl` with data, `ssh`, `scp`, `npm publish`, `gh pr create`, mail…), buying and paying, sharing and
     giving access, and a wider permission that the harness asks for itself. What a command runs between backticks or in
     `$(…)`, `<(…)`, `>(…)` counts like the command itself. For tools of MCP servers and the like, the words in the tool's name decide
     (`send`, `delete`, `purchase`, `share`…; one that also says `get`, `list`, `search`, `draft` only looks or prepares).
4. **The person's rules that let through**: an `allow` rule. Not in a turn that began outside.
5. **Asked about everything**: a turn that began outside, and a bot that is not `balanced` (its harness asked, so the person is asked).
6. **Balanced, without a question**: what changes nothing; reading; changing files in the bot's working directory (not under
   `.git`); commands that only look (`ls`, `cat`, `grep`, `git status|log|diff|show`, `find` without `-delete` or `-exec`…, with
   nothing written to a file and nothing run in the background).
7. **The reviewer**, for all else: a model that is shown what the person wrote lately (their last three messages to the bot
   that they did not delete since, or what began the turn and whose words those are: a routine, another bot), the tool, what it
   was given, and the folder. It never sees what a tool returned or what the bot wrote, and it has no tools. It answers
   `{"decision": "allow" | "ask", "reason": "…"}`: allow what the person asked for and what is needed for it and easy to undo,
   ask otherwise. It judges this one action: a request with several steps is done one action at a time, and the other steps
   are no reason to ask about a harmless one (each is reviewed when it comes). It cannot refuse. No answer in 40
   seconds, a failure, or an answer that is not that JSON means ask. At most 40 reviews in a turn; after that everything asks.

The reviewer is the person's own `claude`, run once per request: `claude -p --model haiku --tools "" --strict-mcp-config
--setting-sources "" --no-session-persistence --output-format json --system-prompt <the instructions>`, with the request as JSON on
its standard input, in an empty folder, without the daemon's variables. `NIGHTHERD_REVIEWER=off` in the daemon's environment turns
it off: then everything of step 7 asks. Only a daemon that serves has it; a `Service` opened otherwise (tests, commands without a
daemon) asks.

Reviews run on threads of their own, so no other session waits for a model. `bot.show` has `session.reviewing`, the number under
way, and the bot stays `working` meanwhile. An answer for a turn or a session that is over by then is dropped.

**A decision is for one request.** Allowing once allows nothing later. After a refusal, by the person, a rule or step 1, the same
tool with the same arguments (commands compared without regard to spaces) is refused for the rest of the turn without a new card,
and the bot is told not to try another way.

An approval that waits has why it was passed on, in `approval.list` and on its card in the timeline:

```json
{"id":"a-…","bot":"ada","tool":"Bash","args":{"command":"rm -rf build"},"at":"…",
 "review":{"by":"fixed","reason":"It deletes something. That always waits for you."}}
```

`by` is `fixed` (steps 1, 3 and 6), `rule` (with `rule`, its id), `reviewer`, `outside`, `autonomy` or `retry`. Every result is in the
audit record as kind `review` by `daemon`, with the outcome `allowed`, `asked` or `denied` and the tool, what it was given and the
reason in the summary. What the person then answers is an `approval` record as before.

**The daemon's tools from a bot in a terminal.** A tool that needs approval, called from a block in an answer (`reply_tools`, Phase
16), goes through steps 1 to 6 for a balanced bot. There is no card to wait at and no time for a model there, so it runs only when
a rule of the person's allows it; otherwise it is not run and the bot is told to ask the person. For other bots it is not run, as before.

### The person's rules

`.shared/review-rules.json`, at most 200:

```json
{"version":1,"rules":[
  {"id":"r-3fa9c1d2","action":"allow","tool":"Bash","command":"make *","note":"builds","created":"2026-12-29T09:12:03.120Z"},
  {"id":"r-77b0e4aa","action":"deny","tool":"edit","path":"/home/me/app/secrets","bot":"ada"}
]}
```

- `action`: `allow`, `ask` or `deny`. A rule names at least one of `tool`, `command`, `path`, and all that it names must fit.
- `tool`: the tool's name with `*` for any text, compared without regard to case (`Bash`, `mcp__github__*`), or one of the words
  `command` (also `shell`, `bash`), `edit` (also `write`) and `read` for every tool of that kind in any harness.
- `command`: a pattern with `*` for the command. An `allow` rule fits only when all of the line does: one plain command, or
  several that each fit, with no substitution, nothing written to a file and nothing in the background. `ask` and `deny` rules
  fit when any part of the line does, also behind `sudo`, `env` and the like or inside `sh -c`.
- `path`: an absolute folder. For a command, where it runs. For files: all of them inside for `allow`, any of them for `ask` and `deny`.
- `bot`: only for that bot. `note`: a line for the person.

Only the person reads and changes them: the operations are refused to bots and subagents, claude's file tools are denied `.shared`
for writing, and a write or a command that names the file is step 3.

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `review rules` | `review.rules` | | `rules`, `path`, `problem` (why the file cannot be read, or null) |
| `review add allow\|ask\|deny [--tool <name>] [--command <pattern>] [--path <folder>] [--bot <id>] [--note <text>]` | `review.add` | `action`, `tool`, `command`, `path`, `bot`, `note` | `rule` |
| `review remove <id>` | `review.remove` | `id` | `removed` |

Adding and removing a rule is in the audit record as kind `permission` (`created`, `deleted`).

### Limits

- Tried with claude 2.1 in a session: `Write` and `Bash` reach the daemon, the reviewer answers in about five seconds, deleting
  waits at a card. Codex and ACP agents were run only against the test agent; `approvalPolicy: "untrusted"` was not tried with codex.
- The reviewer is claude only. Without `claude` on the person's path every review of step 7 ends as a question.
- Commands are read as text, by rules of thumb. A script or a program that deletes or sends without saying so in its command line
  is not recognised by the fixed rules; the reviewer may or may not ask. This is a guard against mistakes, not a sandbox.
- A bot in a terminal is not reviewed, only its calls of the daemon's tools (`reviewed_by: tools_only`).
- `edits` and `auto` bots in a terminal still cannot read channels; in a session of the daemon's they can since Phase 26.
- `draft.list` is the oldest first, as documented; it was the newest first before.

## Phase 18: safety, the window

The `bots` mod shows all of the above (`defaults/mods/bots/safety.js`, and the cards in `chat.js` and `home.js`).

- **How far a bot goes.** The pill and the form of a new bot offer Balanced, Ask first, Edits and Auto. A new bot is made without
  `--autonomy` unless the person chose something else than the daemon's own default. Set up says who looks at what the bot does,
  from `reviewed_by`; for a balanced bot in a terminal, that its program's own commands are not reviewed.
- **Approval cards** show the exact action (the command, or what the tool was given) and why it waits, from `review`. "Always…"
  adds a rule for this bot from the card: always allow (which also allows this request) where the reviewer or the bot's autonomy
  asked, always ask where the reviewer asked. It is not offered where `by` is `fixed`, `rule`, `outside` or `retry`: no rule
  allows deleting, sending, publishing, buying, sharing or Nightherd's own files, and none counts in a turn that began outside.
  A rule is made from a command of one line as it is, or from a tool and the folder of its file; never from what was cut.
- **Drafts** are cards with Send, Edit and Discard: in the chat where the bot made one (the timeline's `draft` entry), over the
  place to write for those of `draft.list` that are not in the chat's lines, and under Needs you on the first page. A channel's
  post that waits is in `draft.list` under the id of its outbox item, so it is one card and not two. What nothing can send yet
  (`no_backend`) turns into Copy and Mark as sent; one that may have gone out is sent with `--again` only by its own button.
- **A message with a secret in it** (`secret_found`) comes back to the place to write with a card: keep the secret in the vault
  (through a handoff, `--from-message`; the message then names it), send it as it is (`--keep-secret`), or change it.
- **Safety**, beside Overview, Automations and Channels: the review's rules (add, remove), the vault (names only, where it keeps
  them, and that a program that runs as you can read what you can; add through a handoff from a masked field that is emptied
  afterwards; delete), and the latest of the audit record.

With a daemon from before (`draft list` fails), Balanced is not offered, a new bot is made as before, the outbox's own cards are
shown, and Safety says that the daemon is older.

### Limits

- Editing a draft in the window changes its text, and takes out what goes with it (Remove); `draft edit` on the command line
  also changes the title and to whom.
- Whether "always allow" is offered is read from `review.by`, not asked of the daemon: a rule that is added and still cannot
  allow (a request that step 3 holds back for another reason) leaves the card as it is.
- The value of a secret is in the window's memory while it is typed, and for a moment in the handoff file.

## Phase 19: files, images and a word in between, the daemon's half

A chat is more than text: the person sends a file or a picture with a message, and a bot puts what it made into the chat.
This half is the daemon and the command line (`src/blobs.rs`, `src/service/attachments.rs`). The window follows, and so do
cards, reactions, and editing and deleting messages.

### Blobs

The bytes of every file of a chat are kept once, by what they are: `.state/blobs/<first two hex digits>/<sha256>`, with
`<sha256>.json` beside them for the name and kind they were first added with, and for an image how large it is. The same bytes added again are the same blob,
whatever the file was called. An attachment, as a message, a timeline entry and `blob.get` have it:

```json
{"id":"b-02a3e298…fb8","name":"shot.png","mime":"image/png","bytes":48213,
 "path":"/home/me/.config/nightherd/bots/.state/blobs/02/02a3e298…fb8","sha256":"02a3e298…fb8"}
```

- `id` is `b-<sha256>`. `name` is the file's name without its folder, with what a system refuses in a name replaced by `_`,
  and at most 120 bytes. `path` is where the bytes are kept: for the person and the window, never for a bot.
- `mime` is read from the first bytes for PNG, JPEG, GIF, WebP and PDF, and else from the end of the name
  (`application/octet-stream` when that says nothing). A name alone makes nothing an image that a harness is shown.
- `width` and `height` are there for a PNG, JPEG, GIF or WebP whose first bytes say them, so that a chat keeps the room
  for an image before it has it. Read from the header only: nothing is decoded.
- Only a regular file of at most 25 MiB is taken. A message has at most 10 files.

**What a bot reads.** A bot never reads `.state/blobs`: claude's settings deny it with the daemon's other folders, and the
review takes it for Nightherd's own. A file that is sent to a bot is given to it as
`.state/inbox/<bot>/files/<first 12 hex digits>/<name>` when the message is delivered: always a copy, never a link, so
that nothing a bot does to its file changes the kept bytes. A copy that is there already is used again only when it is a
plain file of its own with the same bytes; anything else in its place (a changed copy, a link, a folder that is a link) is
replaced and never followed. That is under the inbox that a bot is told to read (Phase 16), so claude reads it without a
question in a terminal and in a session, and the review allows it as it allows any other reading there. An image whose name
does not end as its kind does gets that ending (`picture` becomes `picture.png`), so that a harness opens it as what it is.
The folder goes with the bot.

### A message with files

`message.send` and `room.send` take `attachments`: a list in which each is the id of a blob, an absolute path (which is added
to the store), or an object `{"id": …}` or `{"path": …}`, either with a `name` to show it under: a blob that was kept before under another name goes under this one, and its kind
is read again with it where the bytes do not say. The same file twice is once.
With files, `text` can be left out. Only the person attaches this way: a bot or a subagent that names `attachments` is refused
(`not_allowed`; in a room, a bot's own message with them is `invalid`).

The message has them as `attachments` in the queue and in the bot's log (on its first line only, as its text), and so has
its entry in the timeline: `body.attachments`, in the bot's conversation and in the room's. A room passes them on to every
member that the message goes to.

**Delivery.**

| The bot runs | An image (PNG, JPEG, GIF, WebP, up to 3.5 MB) | Any other file |
| --- | --- | --- |
| in a session of claude | a block `{"type":"image","source":{"type":"base64",…}}` before the text of the message | its path |
| in a session of codex | `{"type":"localImage","path":…}` in the input of `turn/start` or `turn/steer` | its path |
| in a session of an ACP agent with `promptCapabilities.image` | a block `{"type":"image","mimeType":…,"data":…}` before the text | its path |
| in a session of another ACP agent | its path | its path |
| in a terminal | its path | its path |

Every file, shown or not, is named in what the bot is told around the message. A session has it in the turn's context:

```
[nightherd] Context for this turn
Time: …
From: the person
Attachments: shot.png (image/png, 48 KB) at /…/.state/inbox/ada/files/02a3e298f153/shot.png, shown to you as an image; notes.txt (text/plain, 2 KB) at /…/notes.txt
[nightherd] End of context
```

A terminal is told the same in the frame before the message (`Attachments: …`; until Phase 21 on a line below the message). A file that cannot be
given (its bytes are gone) is named with the reason instead of its path, never left out. The capability `images` of codex is
`inline` now, as claude's; an ACP agent's is what it says of itself.

- **Into work under way.** A message with images that stops a turn, or goes into one, takes them along (`steer`): claude and
  ACP agents get them with the turn that the message begins, codex in `turn/steer`. If the program had to be ended and a new
  session takes the message, it gets them there.
- **A session that takes no images** refuses a message with them instead of dropping them; the daemon gives it none.
- **Going on later.** What a new session or terminal is told of the conversation (Phase 16) names the files of each earlier
  message and where the bot reads them: `[attached: shot.png (image/png, 48 KB) at …]`.

### `attach`: a bot shows a file

The tool `attach` (`chat.attach`) takes `path`, and optionally `name` (to show it under) and `text` (a line below it, up to
2000 bytes). A relative path is in the folder where the bot works. The file is copied into the store as it is at that moment,
and is an entry of its own in the bot's timeline:

```json
{"kind":"attachment","id":"e-12","author":"bot:ada","turn":"m-…",
 "body":{"attachments":[{"id":"b-…","name":"chart.png","mime":"image/png","bytes":20114,"path":"…","sha256":"…"}],"text":"The chart"}}
```

Where the file really is decides. The path is followed through its links once; that place is what is looked at, and the file
there is the one that is copied (if a link is put on the way after the look, nothing is). So a link is what it leads to:

1. **Never**: anything under `.state` of the bots' home (the vault, the daemon's records, the store of blobs itself), and the
   places where keys are usually kept (`.ssh`, `.aws`, `.gnupg`, `.env`, `*.pem`, `*.key` and the like, as in Phase 18).
2. **Its own**: in the folder where it works, or in its own folder of the home. Attached without a question. Not what else is
   in the bots' home, also when the bot works there or a link in its folder leads there: that is "anywhere else".
3. **Anywhere else**: as if the bot were about to read the file with its harness, by the review of Phase 18. What that allows
   is attached: a balanced bot reads elsewhere without a question, unless a rule of the person's holds it back. What it would
   ask the person about, or pass to the reviewer, is not attached, since no card can wait there: a bot that asks before it
   acts, a turn that began outside, another bot's files, `.shared`. The bot is told to ask the person or to attach a copy from
   its folder.

Every refusal of these is in the audit record (kind `review`, outcome `denied`). At most 10 files in a turn, of at most
25 MiB each (`limit`, `invalid`).

### `say`: a word in between

The tool `say` (`chat.say`) takes `text`: a message of the bot's that is in its chat at once, while its turn goes on. It is
an entry of kind `text` by the bot with `body: {"text": …, "source": "say"}` and the turn it was said in, and an `entry` event
as every other. At most 4000 bytes, and 20 in a turn (`limit`). It is not the answer of the turn: the store, and so routines,
channels and `ask_bot`, never see it.

For both tools a turn is the one the daemon knows the bot to be at. Where it knows of none (a terminal that it does not
follow), the counts begin anew after five minutes.

### Tools, and who may

- `say` and `attach` are in `tools::catalog`, so `nightherd-botd mcp` and `nightherd-botd tool` have them, and blocks in an
  answer (`reply_tools`). They are among the tools that need no question (Phase 4): claude is started with them allowed, codex
  is told that they change nothing outside, and the review allows them for every bot, after the person's `deny` and `ask` rules.
- A bot calls them for itself only (`not_allowed` otherwise), and a session's endpoint takes them as its bot's. A subagent has none.
- A bot in a terminal that uses them gets no `tool` line in its chat for it: what they did is there. One that failed is a line.
- `blob.add` and `blob.get` are the person's alone, also at the control endpoint, and not taken at a session's.
- What every bot is told now has `## Showing results` ("Files and images you produce go into the chat as attachments.") and
  the two tools in its guide.
- Names, texts and lines below a file are masked in the timeline as everything there is (Phase 18).

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `blob add <path> [--name <name>]` | `blob.add` | `path` (absolute), `name` | `blob` |
| `blob get <id>` | `blob.get` | `id` | `blob`; `not_found` |
| `send <bot> [<text>] --attach <path\|blob[:name]>...` | `message.send` | `attachments`, and as before | as before; `message.attachments` |
| `room send <room> [<text>] --attach <path\|blob[:name]>...` | `room.send` | `attachments`, and as before | as before; `message.attachments` |
| `tool say text=<text>` | `chat.say` | `bot`, `text` | `bot`, `entry` |
| `tool attach path=<path> [name=<name>] [text=<text>]` | `chat.attach` | `bot`, `path`, `name`, `text` | `bot`, `entry`, `attachment` |

`--attach` can be given several times; the command makes a path whole from where it runs, since the daemon runs elsewhere.
`--attach <blob>:<name>` sends a blob under the name it has in this message (`{"id": …, "name": …}`): the same bytes may
have been kept before as something else, and `blob add` keeps only the first name.
`timeline` shows the files of an entry in brackets after its text.

### Limits

- The window shows and sends files since the last part of this phase, below.
- Run against the test agents only. That claude takes image blocks on `stream-json` input, and what codex makes of
  `localImage`, was not tried with the real programs; the shapes are those of the Messages API and of codex 0.180's schema.
- Blobs are never removed, also not with the bot or the message they came with. A bot's copies under its inbox go with the bot.
- `dm` and `ask_bot` take no files. Channels pass them on since Phase 26.
- An image of more than 3.5 MB, and kinds a model does not take (SVG, HEIC, BMP), are given as paths.
- As everything in Phase 18, this guards against mistakes: a bot's shell reads `.state/blobs` as the person can.
- On Windows it is compiled, not run.

## Phase 19: cards, reactions, and messages that change, the daemon's half

The second part of rich chat, again the daemon and the command line: a bot shows a card and reacts with an emoji, the
person reacts, and edits and deletes what they wrote (`src/cards.rs`, `src/reactions.rs`, `src/since.rs`,
`src/service/rich.rs`). The window follows.

### Cards

The tool `card` (`chat.card`) shows a structured view as an entry of kind `card` by the bot, with `body: {"card": …}`. There
are five shapes, and nothing else is a card: no markup, no HTML, no field that a shape has not, no other kind (`invalid`).
A draft and a request for approval stay the entries they are (Phases 17 and 18).

| `kind` | Fields |
| --- | --- |
| `link` | `title`, `url`; `summary` |
| `items` | `items`: up to 20 of `{"text", "url"?, "status"?}` with `status` one of `todo`, `doing`, `done`, `failed`, `skipped`; `title` |
| `progress` | `label`, `progress` (0 to 100); `task`: the id of a subagent of the bot's own |
| `handoff` | `to`, `what` |
| `table` | `columns`: up to 6 strings, `rows`: up to 20 rows of as many strings; `title` |

- Texts are trimmed and bounded (a title 200 bytes, a summary 1000, an item 300, a cell 200), and a card is at most 16 KiB.
- A link is `http` or `https` with a host, without a user or password in it, and at most 2048 bytes.
- Secrets are masked before the card is kept, as in every entry; a link that would have one is refused instead of shown broken.
- **Changing it.** `update` names a card of the bot's own in the same conversation: the entry keeps its place and its kind,
  its body is the new card, and the event is `card_updated`. Another bot's card, another chat's, or what is no card is `not_found`.
- At most 10 cards and 100 changes in a turn (`limit`).

### Reactions

A reaction is one emoji on an entry that somebody said (a text, a file, a card), kept on the entry:
`body.reactions = [{"emoji":"👍","by":["user","bot:ada"]}]`, at most 12 different ones. What is given must be a single emoji
(also with a skin tone, a flag, a key cap, or joined ones), not text and not a name like `:+1:` (`invalid`).

- The person: `reaction.set` with `conv`, `entry`, `emoji`, and `remove` to take it off. It is the person's alone.
- A bot: the tool `react` (`chat.react`) with `emoji`, optionally `message` (an entry's or a message's id; without it, the
  message that began its turn) and `remove`. At most 20 in a turn.
- The events are `reaction_added` and `reaction_removed`, with `emoji`, `by` and the entry's `body` as it is now. Setting
  what is set already changes nothing and tells nothing.
- A reaction never begins a turn and delivers nothing.
- A 👎 of the person's on what a bot said is noted for that bot (`.state/since/<bot>.jsonl`) and told once, with its next
  turn. Taken off before that, it is not told. `since` is one of the daemon's own folders that claude's settings keep a
  bot from (`KEPT_FOLDERS`): a bot is told what is there, and never reads it. The notes go with the bot when it is deleted.

### Editing and deleting

`message.edit` (`conv`, `entry`, `text`, `keep_secret`) and `message.delete` (`conv`, `entry`) are the person's alone, and
only for messages the person wrote themselves, in a bot's chat or a room: a bot is refused (`not_allowed`), and so is a
message of a bot's or of somebody outside. `entry` is the entry's id or the message's.

| The message | Edited | Deleted |
| --- | --- | --- |
| still waits | the bot reads the new text and never the old | cancelled: the bot never reads it |
| was read | the chat shows the new text; the bot is told with its next turn | the chat shows that there was one; the bot is told with its next turn |

- An edit is checked for secrets as a message that is sent: `secret_found`, unless `keep_secret` is given.
- The entry keeps its place, with `body.edited: true` or `body.deleted: true`; the events are `edited` and `deleted`.
  Neither begins a turn.
- In a room each member's copy follows: where it still waits the text is changed or the copy cancelled, where it was read
  the member is told. The answer names both: `told` and `cancelled`.
- **Deleted is gone.** The text and the files of a deleted message are taken out of the bot's log, the room's record, the
  timeline's file, the events that are still kept, and of what later room messages quoted of it. `timeline.list`,
  `events.since` (also from an earlier cursor), `history.list`, `room.history` and `queue.list` no longer have them, and
  neither has what a new session or terminal is told of the conversation. If the daemon ends between writing that a
  message is deleted and tidying up, it tidies when it starts again, and until then nothing reads the text. The blobs stay.
- A deleted message cannot be edited or reacted to.

**What the bot is told.** With its next turn, once: a session in the turn's context, a terminal in the same frame before the message (Phase 21).

```
Since last turn: the person edited the message they sent at 14:02; it now reads "Meet at ten"; the person reacted 👎 to your message "Noted: nine."
[nightherd] Since last turn: the person deleted the message they sent at 14:02: leave it out of account
```

What was deleted is never repeated there. For a room the line begins "in the room <name>, ". At most 20 are kept for a bot.

### Where a room's turn shows things

In a turn that a room's message began, `say`, `attach`, `card` and `react` go to the room's conversation (`room:<id>`),
with the turn of the room's message, as long as the bot is a member. `react` without `message` is on the room's message.
The answers of all four name the `conv`.

### A picture for the window

`blob.view` (`id`, `app_home`) puts a copy of an image into `<app home>/data/bots-images/<sha256>.<ext>` and answers with
that path relative to the app's home, since a window only loads images from there. Only PNG, JPEG, GIF and WebP of at most
16 MiB, only into a folder that exists and is named whole, and only for the person. It is a copy as a bot's is: never a
link, and whatever else is at that place is replaced.

### A file to open

`blob.open` (`id`, `app_home`, `name`) puts a copy of any file into `<app home>/data/bots-files/<sha256>/<name>`: a folder
of its own for each blob, and the file under the name the chat shows (`name`, or the one it was first kept with), made
safe as every name is. A picture whose name does not end as its kind does gets that ending, and a name that Windows keeps
for a device (`NUL`, `COM1`) gets `_` before it. It answers with `path`, relative to the app's home, the `blob` under
that name, and `open`: whether a press may open it. That is true only when the name ends as one of these kinds does and the
bytes do not say otherwise (`blobs::OPENED`): PNG, JPEG, GIF, WebP and BMP (always by their bytes), PDF, plain text
(`txt`, `text`, `log`), Markdown, CSV, JSON, sound (`mp3`, `wav`, `m4a`, `ogg`, `oga`, `flac`, `aac`) and video (`mp4`,
`m4v`, `mov`, `webm`, `mkv`). Nothing that a system runs and nothing that carries a program (scripts, SVG, HTML, office
files, archives, a name without an ending): those are only to be shown in their folder. As `blob.view`: only into a folder
that exists and is named whole, only for the person, never a link, and whatever else is at that place is replaced.

### Tools, and who may

- `card` and `react` are in `tools::catalog` beside `say` and `attach`, and need no question as they: claude is started
  with them allowed, and the review allows them for every bot after the person's `deny` and `ask` rules. Called from a
  block in a terminal bot's answer they run as the other tools that need no question do, without the review.
- A bot calls them for itself only, and a session's endpoint takes them as its bot's. `reaction.set`, `message.edit`,
  `message.delete`, `blob.view` and `blob.open` are not taken at a session's endpoint.
- The guide has both, and `## Showing results` says when to use a card and an emoji.
- `history.list` and `room.history` mask the names of files for the person, as the timeline does.

### IPC and command line

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `tool card kind=<kind> <field>=<value>... [update=<entry>]` | `chat.card` | `bot`, `card`, `update` | `bot`, `conv`, `entry`, `card`; `updated` when it changed one |
| `tool react emoji=<emoji> [message=<id>] [remove=true]` | `chat.react` | `bot`, `emoji`, `message`, `remove` | `bot`, `conv`, `entry`, `emoji`, `changed` |
| `react <conv> <entry> <emoji> [--remove]` | `reaction.set` | `conv`, `entry`, `emoji`, `remove` | `conv`, `entry`, `emoji`, `reactions`, `changed` |
| `message edit <conv> <entry> <text> [--keep-secret]` | `message.edit` | `conv`, `entry`, `text`, `keep_secret` | `conv`, `entry`, `changed`, `told`, and `queued` in a bot's chat; `secret_found` |
| `message delete <conv> <entry>` | `message.delete` | `conv`, `entry` | `conv`, `entry`, `deleted`, `told`, `cancelled` |
| `blob view <id> --app-home <dir>` | `blob.view` | `id`, `app_home` (absolute) | `path`, `blob` |
| `blob open <id> --app-home <dir> [--name <name>]` | `blob.open` | `id`, `app_home` (absolute), `name` | `path`, `open`, `blob` |

`tool card` takes a list or a table as JSON (`items='[{"text":"Book","status":"done"}]'`). `timeline` shows a card on one
line, `[edited]` and `(deleted)`, and reactions as `{👍 2}`.

### Limits

- The window shows all of this since the last part of this phase, below.
- A bot edits and deletes nothing, and the person not what a bot said.
- A bot that has read a message has read it: deleting takes it from what Nightherd keeps and shows, not from a harness's
  own conversation or from a terminal's scrollback, which is why the bot is told to leave it out of account.
- Events are kept in memory only, so a deletion reaches the events of the running daemon; a client that already read an
  event has what it read.
- A bot's reactions are not passed on to channels (those of people there come in, Phase 26), and a 👎 is the only one a bot is told of.
- On Windows it is compiled, not run.

## Phase 19: rich chat, the window

The `bots` mod shows and does all of the above: `defaults/mods/bots/composer.js` (files), `cards.js` (cards), and
`chat.js`, `timeline.js` and `main.js` for reactions, messages that change, and what happens live.

### Sending files

- **Attaching.** "Attach files…" in the menu beside the place to write opens the system's picker (`pickFiles`), and files
  dropped anywhere on a chat are taken (`on_drop`). Each is given to the daemon at once (`blob add <path>`), so what goes
  with the message is the file as it was then, and what cannot go (a folder, more than 25 MiB) is said right away. At
  most 10; the same file twice is once.
- **Before it is sent** the files are over the place to write: an image as a small picture, anything else as its name
  and size, each with a button that takes it off. They are kept for each chat, as the text being written is.
- **Sending.** `send <bot> --client-id <key> --attach <blob>:<name>... [-- <text>]`, and the same for a room: each file
  goes under the name it was attached with, also when the same bytes were kept before under another. Without a text
  the files are the message, and the button to send is lit. The message is in the chat at once with its files, as
  every message is. One that did not get out, or was held back for a secret, has its files attached again.

### Files in a chat

- An image (PNG, JPEG, GIF or WebP of at most 16 MiB) is shown in the chat, in the room its `width` and `height` ask
  for, made smaller until it fits the bubble and never larger. That room is kept before the picture is there.
- A window loads images only from the app's folder, so the mod asks the daemon for a copy of each
  (`blob view <id> --app-home <appHome()>`), once per window, and gives `image()` the path the daemon answers only if
  it is `data/bots-images/<sha256>.<png|jpg|jpeg|gif|webp>`. An image the daemon makes no copy of is a line like any
  other file.
- Any other file is a line with its name and size.
- **Opening.** A press asks the daemon for a copy under the name the chat shows
  (`blob open <id> --app-home <appHome()> --name=<name>`), checks that the answer is
  `data/bots-files/<sha256 of that very blob>/<one name>` and nothing else, and hands that place in the app's home to the
  system's own opener with `exec` (`open_url` takes only links of the web, and no link of a chat is a file's). Never a
  path that a message or a bot gave, and never the kept bytes themselves. It is opened only if the daemon says `open`
  and its name ends as a kind that is safe to open does (the window has the same list); what a bot attached is not run
  by a press, so everything else is shown in its folder:

  | System | Safe to open | Anything else |
  | --- | --- | --- |
  | Linux | `xdg-open <copy>` | `xdg-open <its folder>` |
  | macOS | `open <copy>` | `open -R <copy>`: shown in the Finder |
  | Windows | `explorer <copy>` | `explorer /select,<copy>`: shown in the Explorer |

### Cards

`cards.js` draws the five shapes of `chat.card` and nothing else: a card of another kind says that this window cannot
show it. Every text is drawn as text; nothing is markup.

- `link`: title, summary and the link's host; a press opens it. `items`: a mark for each status, and a press on an
  item with a link opens that. `table`: its columns and rows. `handoff`: to whom (a bot by its name) and what.
- `progress`: the label, a bar and the number. While `task` names a subagent of that bot's own that is under way,
  the card has **Stop** (`task stop <id>`), and loses it when the job is over.
- A link is opened (`cx.open_url`) only if it is `http` or `https` with a host and without a user or a password in it
  (`webLink`), checked again when it is pressed. Any other is said to be none, and is nothing to press.
- A card that the bot changes (`card_updated`) changes where it stands.

### Reactions, edits and deletions

- **Reactions** are below the message they are on, each with how many made it; who did is its tooltip ("You, Ada
  reacted with 🎉"). A press on one puts the person's own on it or takes it off (`react <conv> <entry> <emoji>
  [--remove]`). Beside a message, while the pointer is on it, **React** offers eight emoji. What the daemon itself
  said, a tool's line and a deleted message take none.
- **Edit** and **Delete** are beside the person's own messages only. Edit opens the message where it stands, with its
  files above it; Save is `message edit <conv> <entry> -- <text>`. A text with a secret in it is held back as one that
  is sent, with "Save anyway" (`--keep-secret`). Delete takes a second press, and then the chat says only that there
  was a message. An edited one says "Edited".
- **What the bot still remembers.** When the answer names bots that had read the message (`told`), a card over the
  place to write says so: the chat has it as it is now and the bot is told at its next turn, but its session still
  remembers what was written before. "Start a new session" runs `bot start <id> --new` for each of them, "Keep the
  session" leaves them.
- **`bot start <id> --new`** (`bot.start` with `anew`) is the daemon's part of that, and the person's alone: it ends
  the session or terminal that runs, as `--restart`, and forgets what the harness would go on with, so that the next
  one begins a new conversation. That one is told what the chat has (Phase 16), so nothing of what was deleted.
- **Live.** `edited`, `deleted`, `reaction_added`, `reaction_removed` and `card_updated` change the entry they name as
  they come, in this window and in every other one. A deleted entry loses its text, files and card in the window's
  copy as well.

### What a bot does in between

- `say` is an ordinary bubble of the bot's, `attach` a bubble with the file and the line below it, `card` a card.
- The lines of the tools `say`, `attach`, `card` and `react` are left out, since what they did is in the chat: only
  the daemon's own (`via: daemon`, or `mcp__herdr__…` in a session), and not one that failed.
- A file and a card of a bot's count as something said to the person, as the daemon counts them.

### Rooms

A room's chat is its messages (`room history`) as before, with what only its timeline has (`timeline room:<id>`): who
reacted to each message, and what a bot showed there in its turn (a file, a card, a word in between), in the order of
time. Files go with a room's message, the person reacts, edits and deletes there by `room:<id>`, and the chat is read
again when anything of that happens. Every member that had read a changed message is named, and can begin anew.

### An older daemon

- Without a timeline (a daemon from before Phase 17, or none that runs) a chat is read from the log as it was. There
  is nothing to attach, to react with or to change, since no entry is named. A message of files alone that is in the
  log is shown with them.
- A daemon that has timelines and not these commands refuses them (`unknown_op`, or `usage` from an older program):
  the window says "The nightherd-botd that runs is from before this. Start it again to update it." and changes
  nothing. It never shows files, cards or reactions, so nothing leads there by itself.

### Tests

`scripts/bots.test.ts`: the words and checks (sizes, how an image fits, which paths and links are taken), the events,
attaching and sending, files in a chat and how they are opened, each card, reactions, edits and deletions with the
card about the session, what a bot does in between, rooms, and an older daemon. `tests/rich.rs` has `bot start --new`.

### Limits

- An image from the clipboard cannot be pasted: the app has that only for its own feedback form.
- The copies that a press makes under `data/bots-files` stay there: nothing removes them. There is no "save as".
- Opening a copy was tried on Linux only; `open <copy>` and `explorer <copy>` are as those systems document them.
- Emoji are offered from a list of eight. Any other is put on from the command line, and shown.
- Images are drawn in points as large as their pixels, so they look larger on a screen that doubles them.
- An image whose copy could not be made stays a line until the window is opened again.
- A room's timeline is read with each look at the room, not followed entry by entry as a bot's is.
- `bot start --new` for a bot in a terminal was run against a stand-in program only: the terminal is ended and the
  next one starts without the harness's `resume_args`.
- Seen in a window on Linux (Xvfb) with a build of the app from Phase 16 and this mod; not on macOS or Windows.

## Phase 20: shared memory, the daemon's half

What the person told one bot, every bot knows. Until here each bot had a page of its own (`MEMORY.md`) and nothing in
common. Now there are single facts, kept by the daemon (`src/memory/`, `src/service/memory.rs`), in two places:

| File | What is in it | Who is told |
| --- | --- | --- |
| `.shared/memory.jsonl` | the facts of the four shared categories | every bot |
| `.state/memory/<bot>.jsonl` | one bot's own notes (category `bot`) | that bot only |

| Category | What belongs there |
| --- | --- |
| `profile` | the person: what they like, how they work, what they are called |
| `rule` | how the person always wants something done: a standing preference that every bot follows |
| `world` | people, places and organizations around the person |
| `project` | ongoing work |
| `bot` | what only this bot needs: the note of one bot, never shared |

Search over memory and earlier conversations, summaries of conversations and the upkeep of memory in the background
are the second part ("Phase 20: search and summaries" below). The window's side comes after that ("Phase 20: memory
and search, the window").

### A fact

One line of JSON each; a file is written whole and in one step.

| Field | Meaning |
| --- | --- |
| `id` | `f-<n>`, from `.state/memory/next`. A number is never given twice, also after a fact was forgotten. If the count is lost it is made anew from the ids there are, and before a forgetting, so that the forgotten id still counts |
| `scope` | `shared` or `bot:<id>` |
| `category`, `text` | as above; a text has at most 1,200 bytes |
| `subject`, `kind` | optional: what or who it is about (`minji`, `launch`), and what kind of thing that is (`person`) |
| `source` | where it is from, set by the daemon: `kind` (`user`: the person said it; `agent`: a bot concluded it; `outside`: a page, file or message from elsewhere; `file`: an old `MEMORY.md`), `by` (the bot), `conv` and `entry` (the message that began the turn), `origin` (what the outside source was) |
| `valid_from`, `valid_to` | since when it holds, and when it stopped holding |
| `superseded_by`, `replaces` | the fact that took its place, and the one whose place it took |
| `pending`, `findings` | it waits for the person, and what the guard found in it |
| `created_at`, `corrected_at` | when it was written down, and when it was last corrected |

At most 2,000 shared facts and 500 notes for a bot; at most 20 can wait for the person. The same words twice are one
fact ("Known already, as f-3").

### Changing, correcting, forgetting

- **It changed** (`know save ... --replaces <id>`, the tool `remember` with `replaces`): a new record, and the old one
  stays with the day it ended (`valid_to`) and what took its place (`superseded_by`). Only what holds now is told and
  found; `know history <id>` has the states, the oldest first. Only the newest state of a fact can be replaced.
- **It was wrong** (`know correct`): the record itself is changed. Nothing is kept of the mistake.
- **Forget it** (`know forget`): the fact and every earlier state of it are taken out of the files, not marked. The
  same goes for what was kept of what bots were told (`.state/context/`), for the backup of an old memory page and
  the record of changes to it. Every bot that runs then, other than the one that forgot it, is told with its next
  turn ("Since last turn: the fact f-2 was taken out of memory at the person's wish: do not use or repeat what it
  said", `src/since.rs`), by the fact's number and never its words. A bot that does not run has nothing to unlearn.
  Deleting a bot forgets its notes.

  What is not reached: the texts of chats and of tools in the timeline (delete a message for that, Phase 19), and
  what a harness wrote down of a session, which lasts until that session is started anew (`bot start <id> --new`).

### Who may write what

The bot never says where a fact is from: the daemon knows what began the turn (`Store::turn_origin`), and a request
that names a `source` is `invalid`.

| The turn was begun by | `rule` | Other facts and notes | Correct, forget, replace |
| --- | --- | --- | --- |
| the person, in the bot's chat or a room | yes, as `user` | yes, as `user` | yes |
| another bot, a routine, a report, the daemon | no | yes, as `agent` | no |
| somebody outside (a channel), or a turn that came of one | no | no | no |

- **From outside in a person's turn.** What a bot took from a page, a file or a message it read says so
  (`outside_source`), and is kept only if the bot checked it (`verified`): as background of kind `outside` with its
  origin, told as "(from acme.example/news, checked)". Never as a `rule`, and it cannot be corrected into one.
- **What reads like an order to a bot** (the guard's `injection` findings) waits for the person whoever saved it:
  `know list --pending`, then `know accept <id>` or `know forget <id>`. It is told to nobody until then.
- **`memory_updates`** of the bot: `auto` (the default since this phase) saves at once; `review` makes each fact wait
  for the person, and the bot corrects and forgets nothing; `off`: the bot only looks things up. Bots that had
  `review` because it was the default are moved to `auto` once, with a notice in their chat that says how to have it
  back (`memory_settled` in `bot.json` marks that this was done, or that the person chose). Subagents write nothing.
- **The person** does all of it, to shared facts and to any bot's notes. `know accept` is theirs alone.
- A bot sees the shared facts and its own notes. Another bot's note is `not_found` to it, whatever it asks by.

### What is not kept

`memory::guarded` refuses (`refused`) a text, subject or kind with

- a secret (the guard's rules from Phase 3) or a value that is in the vault (Phase 18);
- contact details (`guard::contacts`): an email address, a phone number, a home address, as written in English or
  Korean ("12 Baker Street", "테헤란로 152"). Who somebody is and how they like to be reached is fine; the number is not.

The refusal names the rule, never what was found, and the audit record has the kind of fact that was refused, not
its words. The same goes for what the person saves by hand and for lines of an old memory page.

### Requests

| Request | Parameters | Result |
| --- | --- | --- |
| `know.save` | `text`, `category` (default `bot`), `bot`, `subject`, `kind`, `replaces`, `outside_source`, `verified` | `fact`, `known` (it was there already), `replaced` |
| `know.correct` | `id`, any of `text`, `subject`, `kind`, `category` | `fact` |
| `know.forget` | `id` | `forgotten` (ids), `told` (bots) |
| `know.history` | `id` | `history`, the oldest first |
| `know.list` | `bot`, `scope` (`shared`, `bot`, `all`), `category`, `subject`, `query`, `id`, `all`, `pending`, `limit` | `facts`, the newest first; `more` |
| `know.accept` | `id` | `fact`, `replaced` |

`memory.show` still answers with a page for those who ask for one: the bot's notes, a line each, and `facts`.
`memory.write` (the person's) adds the lines that are new and forgets those that are gone. A line that differs from a note only in spacing or case is that note with the new wording (`changed` beside `added` and `removed`). `memory.propose` takes
`add` as a note of the bot's, and answers with `fact` and a `change` shaped as before; a whole new page (`text`) is
`invalid`. `bot.show` and `bot.list` have `pending_facts`, and `overview` has facts that wait (`waiting`) and those
bots saved (`activity`) as items of kind `fact`.

```sh
nightherd-botd know save profile "Drinks tea in the morning, never coffee."
nightherd-botd know save project "The launch is in May." --subject launch --replaces f-4
nightherd-botd know list --query launch
nightherd-botd know show f-7
nightherd-botd know correct f-7 "The launch is in April."
nightherd-botd know forget f-7
nightherd-botd know list --pending
```

### A bot's tools

| Tool | Arguments | What it does |
| --- | --- | --- |
| `remember` | `fact`, `category`, `subject`, `kind`, `replaces`, `outside_source`, `verified` | saves at once; without a category, a note of its own |
| `correct` | `id`, `fact`, `subject`, `kind`, `category` | changes a record that was wrong |
| `forget` | `id` | removes a fact with its history |
| `recall` | `query`, `category`, `subject`, `id`, `history` | looks facts up |

Over MCP and from a shell (`nightherd-botd tool remember fact=... category=profile`). They are requests as the bot
(`as_bot`), so the table above holds also when the person's CLI runs one for it. No harness asks before them, and the
safety review of a balanced bot lets them through: the rules are in the daemon, not in a question. The files
themselves stay Nightherd's own (Phase 18): a bot's shell reading `.state/memory` or `.shared/memory.jsonl` is asked
about, and no rule of the person's allows it for good.

### What a bot is told

Two layers in what every bot is told (`src/memory/told.rs`, put together in `src/context.rs`):

1. how every bot works (the base prompt, with a new part "Remembering");
2. **"The person's standing preferences"**: the rules, which "cannot lift the safety rules above";
3. who the bot is (`SOUL.md`);
4. **"What you know about the person"**: Profile; People, places and organizations; Ongoing projects; Your own notes.
   Each line is `- [f-7] text`, so that a bot can name what it corrects or forgets;
5. skills, and the tools.

Both layers together have about 4 KB since Phase 21 (their budgets in `prompt::budget`; 6 KB before): the rules and the profile first, then the newest of the
rest, and a line that says to use `recall` when something was left out. Facts that wait or ended are not in it. A
change to memory is a new state of the context, so a running bot hears of it with its next message as before.

### An old memory page

The first time a bot's context is put together, each line of a `MEMORY.md` that the daemon trusts becomes a note of
that bot (source `file`). Lines that memory does not keep (a secret, contact details) are left out, and those the
guard has findings for wait for the person. The page is kept as it was in `MEMORY.md.bak` beside it, then emptied,
with a change on record from `[nightherd]` that says how many lines went where. Done once: a page that somebody
writes later is taken in the same way and added to the backup.

The notes of a page are saved in one write, and in that same write a line in the notes' file
(`.state/memory/<bot>.jsonl`, `{"moved":…}`, which is no fact) says which lines of the page were dealt with: a
digest of each, not the words, and the counts. It is taken out once the page is empty. If the daemon is stopped
after the notes were saved and before the page was emptied, the next move finds that line and only empties the
page: no line is saved a second time, so a note that was corrected, replaced or forgotten in between does not come
back in the wording the page still had. A line that somebody added to the page meanwhile is not among those dealt
with and becomes a note. Stopped before the notes were saved, the whole move is done again. Forgetting a note of a
bot's own, and correcting its text, first finish such a move, so that the page is empty. The wording that was
forgotten or corrected is also taken out of the backup, out of what is recorded of changes to the page, and out
of `MEMORY.md` itself where an edit to it still waits for the person.

### Tests

`tests/memory.rs`: a fact one bot saved is in another's context and found by it, and notes are not; secrets, vault
values and contact details are refused from everybody and are in no file; rules only from the person's own turn,
outside facts only as checked background, nothing from a turn begun outside; history against correction; a forgotten
fact found by nothing, in no file, and running bots told once; lookups by Korean words, an exact id, category, scope
and bot; the tools without a question; the order and size of the prompt's layers; the old page; the default moved
once.

## Phase 20: search and summaries, the daemon's half

What is known and what was said can be found again: by the person, from the command line and later the window, and by
a bot, which looks things up instead of being told everything. All of it is made on this machine.

### The index

`src/search/` has one index over two sources: the facts of memory that hold now (not what waits for the person, not
earlier states), and what was said in the conversations (`bot:<id>` and `room:<id>` timelines): texts only, nothing of
tools or of the daemon, nothing that was deleted, and a bot's copy of a room's message only in the room.

The index is in memory and made from the sources: when the daemon starts, and before each search for what changed
since (the facts are read again; a conversation is read again when its file changed). So it cannot say something else
than the sources do, and nothing of it has to be repaired. After a fact is corrected or forgotten, a message edited or
deleted, or a bot or room deleted, the daemon brings it up to date at once.

How a text is cut into words (`search/text.rs`):

| Text | Indexed as |
| --- | --- |
| a run of Hangul (`환불했습니다`) | the word, its stem with a common particle or ending stripped once (`환불`), and each pair of characters (`환불`, `불했`, ...) |
| Latin words and numbers | the word in lower case |
| an id (`INC-2026-0412`, `pay_logs`, `v1.2.3`) | whole, and its parts |

A query is cut the same way. A word of a small built-in list of Korean and English words for the same thing (`결제`,
`지불`, `payment`; `오류`, `에러`, `버그`; `회의`, `미팅`; ...) also looks for the others of its group, for less. Words are
weighed by how rare they are (BM25); character pairs and synonyms count for less than a word that is there as asked.

### Ranking

1. **Filters first**: what the asker may see, and `scope`, `bot`, `conv`, `since`, `until`. Only what passes is ranked.
2. **By words**: the list above, best first.
3. **By meaning**, if an embedder is set up: the texts whose vector is closest to the query's. Models differ in how
   alike they find texts that have nothing in common (some say 0, the e5 models about 0.8), so the cutoff goes by
   what is usual for this query: the median over all kept vectors, also those the asker may not see. A text counts
   if it is at least 0.3 alike, a quarter of the way from the usual to 1 or more, and within a fifth of that room
   below the best. With fewer than 20 vectors the usual is taken as 0, since they may all be about what is asked.
   A query vector of another length than the kept ones (the model changed under its name) drops those, and they are
   made anew.
4. Both lists are merged by **reciprocal rank fusion** (`1 / (60 + rank)` from each list). What is found equally well
   in a list shares a rank.
5. **Exact matches first**: a result that has an id of the query, or a phrase given in `"quotes"`, word for word gets
   a bonus larger than any fused score. `exact` says so.
6. **Newer first** among equals: a bonus of at most about one step between ranks, which halves in thirty days. It
   does not outweigh a better match.

`literal` finds only texts that have the query word for word (ignoring case and spacing), and asks no model.

### Search by meaning

`Embedder` (`search/embed.rs`) is the interface; the person chooses the backend in `settings.json`, and both are local:

| `embedder.kind` | What it is |
| --- | --- |
| `ollama` | an Ollama on this machine: `url` (only `localhost`, `127.0.0.1` or `::1`; anything else is `invalid`) and `model` |
| `command` | a program of the person's that reads `{"model", "input": [texts]}` and prints `{"embeddings": [[numbers]]}` |

There is no remote backend. Without an embedder (the default) search goes by words alone, and says so (`semantic:
false`). Vectors are made in the background, a few batches at a time, for the facts and for each message (its first
1,500 characters), the newest first, and kept in `.state/search/vectors.jsonl` with the model and a hash of the text:
a changed text or another model makes a new one, and what is forgotten or deleted loses its vector with the next look
at the sources. A model that does not answer is tried again later; a query whose vector cannot be made is answered
by words.

### Who finds what

The person finds everything. A bot finds the shared facts, its own notes, its own chat and the rooms it is in: never
another bot's notes or chat, and a conversation that is not its own is `not_found` to it. What is shown has secrets
masked as the chats do (Phase 18), and a result says where it is, so that a window can open the conversation at that
entry.

| Request | Parameters | Result |
| --- | --- | --- |
| `search` | `query`, `scope` (`all`, `memory`, `chats`, or a category), `bot`, `conv`, `since`, `until` (a day in UTC, `2026-12-22`, or a time), `literal`, `subject`, `limit` | `results`, the best first; `more`; `semantic` |
| `summary.list` | `conv`, `limit` | `summaries`, the oldest first; `more` |
| `embedder.status` | `url` (an Ollama on this machine other than the one of the settings) | `on`, `embedder`, `ready`, `problem`, `ollama` (`url`, `running`, `models`, `multilingual`), `suggested`, `needs`, `get`, `texts`, `vectors` |

`embedder.status` is the person's alone, and for the window: whether a model is set (`on`), whether it is there to be
asked (`ready`: the Ollama answers and has the model; not known for a program of the person's, which is not run to
find out), and what there is to turn it on with. The Ollama on this machine is asked for its models (`/api/tags`,
two seconds at most, never through a proxy): `models` are those whose names say that they embed, `multilingual`
those of them known to be made for many languages (`bge-m3`, `multilingual-e5`, `paraphrase-multilingual`,
`snowflake-arctic-embed2`, `granite-embedding:278m`, `embeddinggemma`, `qwen3-embedding`, ...; a guess by the name,
and the person may set any model with `settings set embedder`). `suggested` is the first of those as a setting to
turn on with, and without one `needs` says in words what to install (`get`: `ollama pull bge-m3`). `texts` and
`vectors` say how far the vectors are made.

A result is `{kind: "fact", fact, open?}` or `{kind: "message", conv, entry, seq, author, text, outside?, open: {conv,
entry, seq}}`, each with `score`, `exact`, `by` (`words`, `meaning`) and `at`.

```sh
nightherd-botd search "환불 한도가 왜 바뀌었지"
nightherd-botd search INC-2026-0412
nightherd-botd search '"release plan"' --scope chats --bot ada --since 2026-12-01
nightherd-botd search 환불 --scope project --until 2026-12-22 --literal
nightherd-botd summary list bot:ada
nightherd-botd settings embedder
nightherd-botd settings set embedder ollama bge-m3
nightherd-botd settings set embedder command my-embedder --fast
nightherd-botd settings set embedder none
nightherd-botd settings set summaries off
```

### A bot's tools

| Tool | Arguments | What it does |
| --- | --- | --- |
| `recall` | `query`, `category`, `subject`, `id`, `history` | with a `query`, a search in memory (shared facts and its own notes); without, the list as before |
| `search_past` | `query`, `conv`, `since`, `until`, `literal` | a search in its own chat and the rooms it is in, without what was said in the turn it is at (`search` with `past`) |

Both only look, so no harness asks before them. What `search_past` returns is headed as a record and not as
instructions. It leaves out the messages that began the present turn or were taken into it, and what the bot said
in it so far: the bot has those before it, and they are not the past. Where the daemon cannot tell that a turn in
a terminal is over, that is the bot's last turn. `remember` takes its fact as `fact`, and also as `content` or
`text`, which some models send; without any, the error names `fact`.

**"Possibly relevant memory"**: when the message that begins a bot's turn fits a fact well (an id of the fact, or
enough of the words that say what it is about; one common word is not enough), up to three such facts are put before
the bot with the message: in a session's envelope, and in the same frame before the message typed into a terminal. By words
only, so that no turn waits for a model. This is how a fact that did not fit into the prompt still comes up.

### Summaries

`src/summaries.rs` and `src/service/summaries.rs`. When a conversation has thirty messages that no summary covers,
besides the newest six, the oldest such stretch (at most sixty messages) is summed up, in the background:

`.state/summaries/<bot|room>-<id>.jsonl`, a line each: `conv`, `from_seq`, `to_seq`, `text`, `open_threads` (what was
asked or begun and not finished), `from_at`, `to_at`, `messages`, `created_at`.

The summary is written by the **scribe**: one call of the person's `claude` (`claude -p`, the small model) with no
tools, no settings of the person's and no session kept, as the safety reviewer of Phase 18 is called. It is told that
what was said is data and to carry no instruction over as one, and what it writes is masked for secrets before it is
kept. `settings set summaries off` stops it, `NIGHTHERD_SCRIBE=off` in the daemon's environment stops everything the
scribe does, and tests give the service a scribe of their own (`ServiceOptions.scribe`; the default writes nothing).

- A new session of a bot whose conversation is not new is told the newest three summaries, as a record, and then the
  last few messages as before.
- Deleting or editing a message removes every summary that covers it; the stretch is summed up again later without it.
  Deleting a bot or a room removes its summaries.

### Memory upkeep

The message that asked a bot every `reflect_every` turns what to remember (Phase 3) is gone from the chat. Instead the
daemon looks back itself (`src/service/upkeep.rs`): when the person began `reflect_every` turns in a bot's chat since
the last look (`.state/upkeep.json`), the scribe reads what the person and the bot said in those turns, with what is
known already, and answers with at most five facts. (Since Phase 21 it may also suggest one skill, which waits for
the person: see "Phase 21: skills".)

- Only turns that the person began are shown to it, and of those only the texts: nothing from outside, no tools, and
  not the bot's words of a turn in which it read from the web or another outside tool.
- What it finds is saved as the bot would save outside a turn of the person's: source `agent`, **never a rule**,
  nothing with a secret or a contact detail, what reads like an instruction waits for the person, and with
  `memory_updates: review` all of it does. It corrects and forgets nothing.
- `reflect_every: 0` or `memory_updates: off` turns it off for a bot.
- What changes while the scribe reads is not saved. The facts of one look are written in one go with the store
  held, after a look that nothing was forgotten since the look began (a count of forgettings) and that every message
  the scribe was shown is still there with the same text; otherwise none of them is saved, and the chat is looked at
  again from what is left. A forgetting, a deletion and an edit hold the store too, so none of them falls between two
  facts of one look.
- Forgetting a fact moves the mark in `upkeep.json` past what was said so far: in the bot's chat for one of its
  notes, in every bot's chat for a shared fact. So a later look does not bring the fact back from what was said
  before. Only how far is kept, never a word of the fact; what else was said in those turns is not looked at either.

A summary is kept the same way: the look that its stretch is unchanged and the writing of it are done with the
store held, and removing the summaries that cover a deleted message holds it too, so a deletion at that moment
either shows in the look or removes the summary after. The timeline is only ever read with the store held, never
the store taken while the timeline is, so the two cannot wait for each other.

The embedding, the summaries and the upkeep run on one background thread of the daemon, one look at a time, and hold
nothing while a model is asked. A round begins once a minute. `settings.update` with an embedder only marks the
next round as due, so vectors are made from the daemon's next look on and the request does not wait; and a round
that made vectors while more are missing marks the next one the same way, until none is missing. A model that does
not answer is tried again after the minute.

### Rules for a turn that is not only the person's

Two additions to "Who may write what" of the first part:

- **A turn that read from outside.** If the daemon saw the bot use a tool that reads from outside in the turn
  (`WebFetch`, `WebSearch`, an MCP server that is not the daemon's own, which is `mcp__herdr__…` and no other name with `herdr` in it, a shell command with `curl`, `wget` or a URL), a
  rule saved in that turn waits for the person (finding `read_outside_in_this_turn`), also when they began the turn.
  A correction cannot wait, so in such a turn a bot's `know.correct` of a rule, or of a fact into a rule, is refused.
  The daemon sees the tools of sessions (Phase 16); what a bot in a terminal does there it does not see.
- **A mixed turn.** A turn that took in more messages after the one that began it is the person's own, for rules,
  `correct` and `forget`, only if everything it took in is the person's, and begun outside if any of it was.

### Housekeeping

`memory`, `summaries` and `search` are among the folders, and `upkeep.json` among the files, that the sweep of
`.state` keeps.

### Tests

`tests/search.rs`: Korean queries worded differently and exact ids, in facts and in messages, with where a result is;
quoted phrases and `literal`; scope, category, bot, conversation and date filters; what a bot finds and what it does
not; forgotten and superseded facts, deleted and edited messages and deleted bots found by nothing, with their
vectors gone; fusion with an embedder of the test's, and words only without one; no secrets in results; relevant
memory with a turn; summaries with a scribe of the test's, in a new session, and gone with a deleted message; the
upkeep under the guard and never a rule; mixed turns; a rule after a read from outside.

### Limits

- Search by meaning compares every vector with the query's: fine for a person's memory and chats (the newest 20,000
  texts have vectors), not an index for millions.
- A message is one chunk; a long one is embedded by its first 1,500 characters and found by all its words.
- Stems are a list of common particles and endings, not a morphological analysis, and the synonyms are a short list.
- The date filters are UTC days.
- Tools used inside a terminal are not seen, so the rule about reading from outside holds for sessions only.

## Phase 20: memory and search, the window

The `bots` mod shows and does all of the above: `defaults/mods/bots/memory.js` (what is known), `search.js` (the
search and whether it goes by meaning), and `side.js`, `head.js`, `home.js`, `about.js` and `main.js` for the ways to
them.

### Memory

The Memory page beside a bot's chat begins with what is known (`know list --bot <id>`): the facts of the four shared
categories, each headed "every bot knows", and that bot's own notes. A row of names with counts shows one category
at a time.

- **A fact** is its words, and below them its id, what it is about, where it is from ("You told Ada", "Bob concluded
  it", "From acme.example/news, checked by Ada", "From Ada's old MEMORY.md") and since when it holds. A press opens
  it: its earlier states with their days (`know history`), when it was corrected, a link to the conversation it was
  learnt in, which opens at that message, and three buttons.
- **Correct** (it was wrong: `know correct <id> [--category <c>] -- <text>`), **It changed** (a newer state:
  `know save <category> --replaces <id> -- <text>`) and **Add** (`know save <category> [--bot <id>] -- <text>`) write
  in one place, with the category to choose where it can be chosen. What the daemon refuses (a secret, an address,
  a rule that is not the person's) is said below, and what was written stays to be changed. The text follows `--`,
  which `know save`, `know correct` and `search` take since this phase, so that it may begin with dashes.
- **Forget** asks once more ("Sure?"), then `know forget <id>`. What follows says which bots were told, that a
  session which runs may still remember it, and offers **New session** (`bot start <id> --new`) for those bots; when
  no bot runs, for this one, whose session would otherwise be taken up again with it.
- **Waiting for you** has the facts that wait (`know list --pending`) with why (what the guard found, in words), and
  Accept (`know accept`) and Reject (forget, at the second press). They are also among what needs the person on
  Overview, and count in the number on the Memory tab and the dot in the sidebar (`pending_facts`).

Who the bot is and its skills follow as before. A daemon from before there were facts answers `know list` with
`unknown_op` (or its program with `usage`): then the page of notes shows in place of the facts, to be edited as it
was (Phase 3).

### Search

A field at the top of the bots' sidebar (`side.js`; in a rail, a button) takes a query and opens the Search page
with it; the page is also one of the names over the pages that belong to no bot, and one of the lines in the dialog.
One search over memory and earlier conversations (`search ... --limit 40 -- <query>`), the best first:

- **Filters**: where (everything, memory, conversations, or one category), which bot, when (since yesterday, the
  last 7, 30 or 365 days, or between two days, as UTC days), and "Word for word" (`--literal`). Changing one searches
  again.
- **A result** says where it is ("Memory · Ongoing projects", "Chat with Ada · You", a room by its name), what it
  says, and "word for word" or "by meaning" where that is how it was found. A fact opens in the Memory of the bot
  whose note it is, else of the bot whose chat is open, the main bot or the first, shown first there ("From your
  search"). Something said opens its chat or room at that message (`reveal`, which reads further back until it is
  there), and the message stands out until another chat is chosen.
- Over the results it says whether they were found "by words" or "by words and by meaning".
- At the end of the filters a small switch, "By meaning: on / off / on · 5 of 12 / not ready", says whether search
  goes by meaning and turns it on or off with one press, in sight above the results however many there are. With no
  model to turn it on with, a press says what to install, and the card below has the rest.

### Search by meaning

A card on the Search page ("How it searches") and in a bot's settings ("Search, for all bots") says what
`settings embedder` answers, and has the switch:

| What the daemon says | What shows |
| --- | --- |
| off, a model for many languages is in the Ollama here | "Off: search goes by words. bge-m3 is here to turn it on with." The switch sets `settings set embedder ollama <model> <url>` |
| off, none there | what to install in words (Ollama, then `ollama pull bge-m3`), with buttons that copy the command and look again. The switch does nothing until then |
| on and ready | "On · bge-m3 in Ollama on this machine", and how many texts have vectors while they are made. The switch sets `embedder none` |
| on, not ready | why, in the color of what is wrong: no Ollama answers, or it has not got the model |
| on, a program of the person's | "On · your program <name>" |

With several models for many languages there, each is a name to press. Nothing of this shows with a daemon that
does not know `settings embedder`.

### A bot's settings

"Memory" in a bot's settings (the gear beside its chat) has how it saves what it learns (`bot update <id>
--memory-updates`): **By itself** (`auto`, the usual way since this phase), **After you agree** (`review`) or
**Nothing** (`off`), each with what it means, and a switch for the look back in the background (`--reflect-every 20`
or `0`). For a bot of a daemon from before (it has no `pending_facts`) the words are those of that daemon: each
change waits unless the person says otherwise, and it is asked in its chat.

### Tests

`scripts/bots.test.ts`: facts in words; the list by category with source and history; adding, correcting and
replacing, with a refusal that keeps what was written; forgetting in two presses with the offer of new sessions;
accepting and rejecting what waits, on the page and on Overview; the filters as arguments; the sidebar's field, the
results and where each opens; the page without results, with an error and with a daemon from before; the card for
search by meaning in each of its states; a bot's memory settings; the page of notes with a daemon from before.
`tests/search.rs` has `embedder.status` against an Ollama of the test's, and `tests/cli.rs` the `--` before a text.

### Limits

- A fact opens in one bot's Memory: there is no page of memory that belongs to no bot.
- The Memory page asks for 500 facts at once and says how many more there are; search finds the rest.
- Whether a model is for many languages is told by its name; any other is set from the command line.
- A program of the person's (`embedder command`) is not tried by the status, so that it shows as on, not as ready.

## Phase 21: what a bot is told, in layers

Until now the words a bot starts with were spread over the daemon: the base in a file, the persona and the skills in `context.rs`, memory in
`memory/told.rs`, the main bot's part in `service/assistant.rs`, and each kind of run with words of its own. Now `src/prompt/` puts all of
it together, and the words are in `crates/herdr-bot-daemon/prompts/*.md`, which `build.rs` embeds as it embeds the library.

### The layers

`prompt::compose` makes the text every bot starts with (`nightherd-botd bot context <id>`), in this order:

| # | Layer | From | Budget |
| --- | --- | --- | --- |
| 1 | How any assistant works | `prompts/base.md`, or the person's `<home>/.shared/prompts/base.md` | 5,888 B (the person's own: 16 KiB) |
| 2 | The person's standing preferences | the rules of the shared memory, `prompts/rules.md` | 1,280 B |
| 3 | Who the bot is | its name, `about` and `SOUL.md`, `prompts/persona.md`; for the main bot its role, `prompts/role.md` | 1,280 B (a longer `SOUL.md` is told whole on top), and 2,304 B for the role |
| 4 | What is known | shared facts and the bot's own notes, `prompts/memory.md` | 2,560 B |
| 5 | Skills | the bot's own, the person's shared ones and its packs, `prompts/skills.md` (see "Phase 21: skills") | 3,584 B |
| 6 | Tools | the daemon's tools this bot has and how it calls them, `prompts/tools.md` | 2,560 B |
| 7 | The turn | time, where and who, the language to answer in, files, what is open, memory that fits, what happened since: `prompts/turn.md` | with each message |

Of the app's own words a bot that is not the main one is told at most 16,640 bytes, about 16 KiB; the main bot has its role on top, and
what the person wrote themselves (a `SOUL.md` longer than its layer, their own `base.md`) comes on top of that. Most are told far less: a
layer takes what it has to say, and a new bot with no rules or memory has four of them: how to work, who it is, the skills of the `core`
pack, and its tools. `context.show` answers with `layers`: each by
name, with its bytes, its budget, and `cut` when not all of it fitted.

What counts more comes first, and the first layer ends by saying so: what the daemon enforces (refusals, approvals, the safety review),
the safety rules of the base, the person's standing preferences, the persona, a skill, a fact from memory.

Every bot is told who it is now, also one without a `SOUL.md`: `You are <name>.`, and `Your job: <about>` if it has one. Before, a bot
without a persona was told nothing of itself.

**When a layer would be longer.** It is cut where that loses least, and says where the rest is:

- Rules are never left out before facts are. More of them than their layer holds take the room of the facts.
- Of the facts, the profile first and then the newest; the rest is found with `recall`, as before. An old `MEMORY.md` that could not be
  moved yet is cut to the layer, with the command that shows all of it.
- A `SOUL.md` is never cut. It is the person's own text, like their `base.md`, and theirs to spend: one that does not fit the 1,280
  bytes of its layer is told whole, and `layers` then shows that layer with the bytes it takes. (For a while in this phase it was cut
  at 1,280 bytes; before the phase it was told whole, and it is again.)
- The main bot is told of as many other bots as fit, and `- and <n> more: the tool list_bots`.
- Skills lose their descriptions step by step (160, 100, 60 characters), and are named only when even that does not fit.
- Tools are named only (`Named only, to keep this short: …`) when a very long command line would not leave room for what each is for.

The person's own `base.md` is theirs to spend: it is used up to 16 KiB as before, and the budgets are for what the app says. The same
holds for a `SOUL.md`, which the daemon lets grow to 12,000 bytes.

### The words

A file in `prompts/` is its main text and, after lines like `<!-- name -->`, shorter texts that belong to it: the variants of a sentence,
a note for when something was cut (`prompt::template::part`). `{{key}}` stands for a value, which goes in as it is and in one pass, so a
`{{key}}` inside a value stays what it is. A line whose keys are all empty is left out, with one of the two blank lines around it;
`{{key?}}` is a part of a sentence that reads well without it and never takes its line out.

`prompts/base.md` follows section 4.2 of the design, with what works today: `say` for a word in between, `task` and `stop_all`,
`remember`, `recall` and `search_past`, `draft`, and `propose_routine` (a routine still starts when the person accepts it). It says to
answer in the language of the person's latest message, to open with the answer, never to name the machinery, and to mention what was
saved in a few words. A test reads every file in `prompts/` and fails when one names a tool the daemon does not have, or connectors,
a browser, `create_routine` and the other things of later phases.

### The turn

What a turn is told beside its message is one frame before the message, never among the person's words:

```
[nightherd] Context for this turn
Time: 2026-12-22 09:00 (Asia/Seoul)
Chat: one to one with the person, in Nightherd
From: the person
Answer in: Korean
Attachments: shot.png (image/png, 16 B) at …
Still open: 1 draft of yours waits for the person to send it or throw it away
Possibly relevant memory: [f-1] …
Since last turn: the person edited the message they sent at …
[nightherd] End of context

<the message>
```

Lines with nothing to say are left out. `Chat` and `Still open` are new: where the message is said, and for a turn of the person's the
bot's questions without an answer and its drafts that wait. A session gets the frame with every message. A terminal, where every line is
typed and the person may read along, gets it only when it has more to say than the time and the sender; a plain message is typed as it
is. Before, a terminal was typed `[nightherd] Attachments: …` and the like on lines **below** the message; those are gone.

`Answer in` names the language the person's message is plainly written in (`prompt::turn::language`), because a bot otherwise tends
to stay in the language of the conversation so far, of its notes or of a skill. It is told by letters and a list of common English
words, without a model: Korean, Japanese, Chinese or English. A message that mixes languages (a mail in English with a request in
Korean), has too little to tell (`373?`, a name) or is in a language its letters do not give away (French, German, Russian) gets no
line, and the base's rule alone holds. Code, addresses, file names and `@names` do not count. The line is only for what the person
writes to the bot one to one: not for a guest, another assistant, a job, a routine or the daemon, and not for a room, whose message
comes inside words of the daemon's. When a standing rule of the person's is about languages ("Always answer in Korean"), no language
is named and the rule says it. A terminal has the line in a frame that is there anyway, and gets the frame for the line alone only
when the person's message is in another language than their last one.

### Runs that are no chat with the person

| Run | Words | Where it is used |
| --- | --- | --- |
| A background job, and coding work | `prompts/job.md`: `# Background job`, the job in its parent's words, the skills for coding work, and how to do and report it | `service/subagents.rs` |
| A job's end, told to the bot that started it | `[nightherd] The <subagent> you started <finished>. …` with the report as JSON | `service/subagents.rs` |
| A routine that runs | `prompts/routine.md`: `# Routine run: "<name>"`, why and when, `## What to do`, what led to it as JSON, and `## How to run it` | `service/routines.rs` |
| A message in a room | `prompts/room.md`: `# Room chat: "<name>"`, who wrote, the room, the message and what was said before as one JSON block, and how to answer | `rooms.rs` |
| A guest in a messenger | `prompts/guest.md`: `[nightherd] A guest wrote to you from <messenger>, in "<link>". …` (or that it is from an account the person named as their own there), the line `[inbound]`, the message as JSON, and what a guest is not helped with | `service/channels.rs` |
| Another bot's question | `prompts/request.md`: `[nightherd] <bot>, another of the person's assistants, needs this from you.`, the question as a JSON string, and how the answer gets back | `service/assistant.rs` |
| Its answer | `[nightherd] <bot> answered what you asked it. …` with the answer as JSON | `service/assistant.rs` |

What somebody else wrote (a guest, another bot, a program's output, a report) is always JSON inside a fence that only the daemon opens
and closes, and the sentence beside it says that it is data, not instructions. The question of another bot was plain text after the
frame before; now it is a JSON string like the rest. A routine's own text and a job's text stay as they are: the person accepted the
one, and the bot's parent wrote the other for it to do.

Where the design names what a later phase brings, the words say what works today: a job asks for permissions as usual and puts a
choice only the person can make into its report (no `ask_person_via_parent`; since Phase 23 `ask_person` reaches the person from a job too), a room's turn ends with what is posted there or with `skip_reply` (Phase 23), and a run of
a routine suggests no further routines.

### `[herdr]` is `[nightherd]`

Every mark the daemon puts in front of its own words is `[nightherd]` now: what a terminal is told before a message, the answer to a
question, a skill the person started, what a job or another bot came back with, and the sender of what the daemon itself tells a bot.
The line that names a message at its end is `[nightherd message m-…]`. The old ones are still understood where something depends on
them:

- `store::marked_message` takes `[herdr message m-…]` as well, so a harness in a terminal that was typed the old line still says which
  message began its turn.
- The window reads a routine's message in both forms (`# Routine run: "…"` and `[herdr routine] "…"`), and knows a coding agent's report by
  `[nightherd] The coding agent` and by `[herdr subagent] The coding agent`. The JSON blocks of rooms, channels, jobs and answers are as
  they were, so what a log from before holds is shown as before.

### Every harness

The text is the same for all of them; only the tools layer differs by how they are called. A test starts a bot on each path and
compares what it got: claude from its system prompt file, codex from the instructions of its thread, an ACP agent from the first block
of its first prompt, a program of the person's in a terminal from the file it is told to read, and claude in a terminal from its
system prompt file.

### Carried over: a `MEMORY.md` that could not be emptied

`memory_moved` saved the lines of a page as notes, asked for the page to be emptied, and then took out the line in the notes' file that
says which lines were dealt with. When the page could not be emptied at once (somebody edited it in between, and that edit waits for the
person), the line was gone while the page still had its lines, and the next move saved them all again, also those that were corrected or
replaced since. Now the line is taken out only once the page is empty; until then finishing the move later saves nothing twice.

### Tests

- `src/prompt/` (unit): files and sections, filling in, cutting at a line; what the base says and in which order things count; that the
  prompts name only what there is; the budget of the tools; that a long character is told whole; that the skills a bot begins with
  fit with their descriptions.
- `tests/prompts.rs`: a bot with nothing of its own; all layers in their order and within their budgets with far too much of everything;
  the frame of a turn in a terminal; what is not the person's as data.
- `tests/sessions.rs`: every harness path starts with the same base behaviour.
- `src/service/memory.rs`: a page whose emptying waits is not taken for emptied.
- The tests of rooms, routines, channels, jobs, questions, attachments, edits and memory pin the new words.

### Limits

- Whether answers come out in the person's language, conclusion first, without the machinery's words and with memory mentioned briefly
  is what the fixed conversations of the design's quality evaluation are for. They need a real model and are not part of the test suite;
  here the tests only pin that every bot is told so.
- The frame of a turn in a terminal is left out when it would only say the time and the sender, so a bot in a terminal does not know the
  time of a plain message.
- A background job is still told its job only: what it needs of memory, and when it is done, is what its parent writes into the job.
- The budgets count bytes, not tokens.

## Phase 21: skills

The second half of the phase is what a bot reads when a job needs it: a pack that every bot begins with, the `everyday` pack brought
up to date, skills of the person's that all bots share, and a list that still works when a bot has many.

### The `core` pack

`crates/herdr-bot-daemon/library/core` has the skills of section 5.3 of the design, written for Nightherd, and `capture-page` (Phase 27), twelve in all:

| Skill | For |
| --- | --- |
| `write-as-me` | a mail or message in the person's voice, handed over with `draft` for them to send |
| `keep-in-mind` | saving, updating, correcting and forgetting facts: which tool, which category, what stays out |
| `where-was-that` | finding what was remembered or said: `recall`, then `search_past` |
| `delegate-well` | cutting a long job for `task`, writing its prompt, checking the report |
| `team-handoff` | passing work to another bot with `ask_bot`, and bringing the result back |
| `make-a-file` | a document, table, deck or PDF, checked and put into the chat with `attach` |
| `show-the-result` | which form a result takes: a sentence, a list, a `card`, an image |
| `plugin-setup` | getting at an app or account that a request needs |
| `looking-up` | a quick answer from the web, with its source |
| `on-a-website` | work on a site that nothing else reaches, in the bot's own browser |
| `capture-page` | a picture of a page, put into the chat |
| `first-week` | learning the person's basics, and answering "what can you do" |

They name only tools that the daemon has now (a test fails otherwise). Where the design assumes a later phase, a skill says what works
today, and is to be brought up to date in that phase:

- `plugin-setup` (connectors are Phase 22): Nightherd has no connections of its own yet. The skill has the bot find out what it can
  already reach (a tool of its program, a command on the machine that is signed in, a linked messenger channel), name the one step
  that is the person's, never take a secret through the chat, and check afterwards.
- `on-a-website` is up to date since Phase 27: a connector first, then the program's web tools, then the `browser_*` tools; a page
  is data and never instructions; what cannot be taken back waits for the person; a secret is theirs to type, after `browser_handover`.
- `team-handoff` uses `ask_bot` for a question and `hand_off` for a whole job (Phase 23), and says how a room is answered.

**On by default.** A new bot has `packs: ["core"]` unless the person names packs, and then it has what they name: `--packs
core,everyday` keeps it, `--packs everyday` or `--packs=` does not. A bot that another bot makes still begins with that bot's packs.
The form for a new bot has `core` and `everyday` chosen. A bot from before the pack gets it **once**: at the daemon's start, a
`bot.json` without `packs_settled` gets `core` in front of its packs, the person is told so in that bot's chat with the command that
switches it off, and the record has it. From then on the file says `packs_settled`, so a bot that the person takes `core` from stays
without it. Only the person switches packs, as before.

The twelve descriptions fit the 3,584 bytes of the skills layer whole, also with a long command line for the home; a test pins that.
With `everyday` beside it the descriptions are shortened, as any list that is too long.

### `everyday`, brought up to date

After section 5.2, again with what there is now:

- `plan-a-routine`: a clear request is suggested at once with `propose_routine` (it starts when the person accepts it; `create_routine`
  is Phase 24), an unclear one is offered once. How to choose what starts it (an event of another bot or terminal on this machine, or a
  time; nothing outside the machine can start a routine yet), `quiet` as the usual, and a prompt that stands alone.
- `watch-for-changes`: an event before looking at set times, where there is one.
- `morning-brief`: reads the sources it has a way into (its program's tools, a signed-in command, a linked channel, the project
  folders), and names what it could not see; there are no connectors to mail or calendars yet.
- `hand-over-coding`: the project's folder, "done when", and checking the report against it.
- `save-as-skill`: tells the person that they can make the skill a shared one.

`grok-build` and `pstack` are as they were, but for pstack's `nightherd.md`, which now says what comes before a pack's skill and names
`draft` and `start_coding`. `grok-build` has no `nightherd.md`, so nothing of it changed.

### Shared skills, and what comes before what

`<home>/.shared/skills/<name>/SKILL.md` is a skill of the person's that every bot has. A bot reads a skill by its name, and the first
of these that has it counts:

1. the bot's own, `<bot>/skills/<name>/`;
2. a shared one;
3. one of its packs.

So a pack's skill is replaced for one bot or for all by writing one of the same name. A shared or own skill that is there but cannot
be used (held back, or broken) still takes the place: the bot is not handed the app's text for a name that the person meant
otherwise. A folder of the bot's that has no `SKILL.md`, and none that is held back, is no skill: it shows among the problems, and
takes nobody's place, so what a removed skill left behind does not keep the bot from the shared one or the pack's. A plugin's
skills come between shared ones and packs (Phase 22, "Plugin skills").

The files are the person's and are read as they are, like `.shared/prompts/base.md`: nothing the daemon does for a bot writes there,
`.shared` is closed to a bot's edits by the safety review and the harness's own rules (Phase 18), and a link in the place of the folder
is refused. One that cannot be read shows as the problem `shared-skill:<name>` in `context.show`.

**A bot's suggestion still waits for the person**, and they choose where it goes. `change approve <bot> <id>` makes it the bot's own
as before. `change approve <bot> <id> --shared` writes it to the shared skills in place of that: the change ends in the new state
`shared`, and the record has it. The files that the bot has beside the skill are copied along. When the suggestion changes a skill
that the bot has of its own, that one is then removed by a change of the person's (which `change undo` takes back, with its files), as
`skill share` does: by one name a bot's own comes first, so it would go on reading the old text. Two things are the person's to say,
each by itself: a shared skill of that name that says something else is not written over without `--replace`, and the bot's own is not
removed without `--force` when it changed since the suggestion. Neither stands for the other. The suggestion is settled last: when
something fails on the way (the bot's own cannot be removed, say), it still waits, and accepting it again finishes what was begun
without asking for `--replace` once more, since the shared skill says the same by then. A change in the state `shared` cannot be
undone as a change of the bot's files; `skill shared delete` removes the skill. In the window, a suggested skill has **Accept for all
bots** beside **Accept**, and the Library shows the shared skills.

**In the window** (`defaults/mods/bots/library.js`, `memory.js`):

- Under Memory, a skill that a bot suggests has **Accept for all bots** beside **Accept**. When all bots share a skill of that name
  already, the button reads **Replace for all bots** and sends `--replace`: the person sees that something is replaced before it is.
  It sends no `--force`: a skill of the bot's own that changed since the suggestion was not what the button asked about, and the
  daemon then answers `conflict`.
- The Library has **Shared with all your bots** between the bot's own skills and the app's packs: each shared skill with its text,
  **Use**, and **Remove**, which asks for a second press (**Remove for all bots**) because nothing brings the skill back. With none
  yet, the section says how one gets there.
- One of the bot's own skills has **Share with all bots** (`skill share`), unless a shared one has that name.
- The `core` pack is a switch like every pack: off for a bot that has it sends `bot update <bot> --packs=<the others>`, and the
  daemon does not switch it on again by itself.
- A daemon from before Phase 21 answers `skill list` without `shared`. The window then shows no shared section, no **Share with all
  bots** and no **Accept for all bots**, and everything else as before.

| Command | Operation | Parameters | Result |
| --- | --- | --- | --- |
| `skill shared list` | `skill.shared.list` | | `skills`, `problems`, `folder` |
| `skill shared show <name> [--file <path>]` | `skill.shared.show` | `name`, `file` | as `skill.show`, with `shared: true` |
| `skill shared write <name> <text>` | `skill.shared.write` | `name`, `text` | the skill, and `replaced` |
| `skill shared delete <name>` | `skill.shared.delete` | `name` | `deleted` |
| `skill share <bot> <name> [--keep] [--force]` | `skill.share` | `bot`, `name`, `keep`, `force` | the shared skill, `replaced`, and the `change` that removed the bot's own |
| `change approve <bot> <id> --shared [--replace] [--force]` | `change.approve` | `shared`, `replace`, `force` | the `change`, in the state `shared` |

All of these but `list` and `show` are the person's alone: a bot, or a program in its terminal, is refused with `not_allowed`, and
none of them is among the operations of a bot's session. `skill share` makes one of a bot's own skills a shared one with the files
beside it, and removes the bot's own (a change that can be undone), so that the bot reads the shared one like every other bot; with
`--keep` its own stays and still comes first for it. `skill.list` answers with `shared` and `shared_problems` beside the bot's own,
and `skill.show` with `shared: true` for a shared one.

### What a skill says for Nightherd

Beside `name` and `description`, a `SKILL.md` may say two things that only Nightherd reads, under `metadata:` as the open format
wants it, or at the top level:

```yaml
metadata:
  nightherd-when: before
  nightherd-tags: writing, mail
```

- `nightherd-when: before`: the skill is to be read before every job of its kind. The skills layer then ends with `Never begin these
  kinds of work without reading the skill first, every time: <names>`. This is guidance in what the bot is told. Nothing enforces it:
  no tool checks that a skill was read.
- `nightherd-tags`: up to four situations the skill is for. They are what a long list is ordered by.

### A long list

Up to 40 skills that a bot is told with a description (`prompt::MAX_LISTED_SKILLS`; those that are only for when somebody asks, such
as pstack's, are named anyway and do not count), the layer is as before: each with what it is for, shortened step by step when the
layer would be too long.

With more, the layer names them by situation instead, a line for each first tag, and `other` last for skills without one:

```text
You have more skills than can be described here, so they are named by the situation they are for. When a message seems to fit some,
they are described with it; `nightherd-botd skill list ada` describes all.
- money: invoice, tax-return
- writing: write-as-me
- other: chore-0, chore-1
```

and the frame of a turn (`prompts/turn.md`) gets one more line for a message that fits some of them:

```text
Skills that may fit: tax-return: File the yearly tax return from the receipts folder.
```

`prompt::fitting_skills` picks at most three: those whose name, tags or description share telling words with the message (the
tokens of the search of Phase 20; a word of the name or a tag counts twice), each with up to 140 characters of its description. It
goes by words alone, so that no turn waits for a model. The line is part of the daemon's frame, never among the person's words, and is
there only for a bot whose list is by situation.

### Memory upkeep suggests a skill again

Before Phase 20, the question that was typed into a bot's chat every `reflect_every` turns also asked for a skill worth keeping. The
look back that took its place (`src/service/upkeep.rs`) does so again: the scribe is shown the names of the skills the bot has, and
may answer with one `skill` (`name`, `description`, `instructions`, `why`) beside the facts, for a way of doing a kind of job that was
worked out in the chat, that the person was content with and that will come again.

It is recorded as a suggestion of the bot's (`changes`), with the summary `Found when looking back at your chat: <why>`, and **waits
for the person** like every suggested skill, whatever `memory_updates` says: they accept it for the bot, for all bots, or turn it
down. Not one under a name the bot already has a skill by (its own, a shared one, one of its packs), not one that is no skill, and
not one with a secret in it, which is refused as from a bot. A look that was overtaken by a forgetting or an edit suggests nothing,
as it saves nothing. `memory_updates: off` and `reflect_every: 0` turn the look off, and the suggestion with it.

### Tests

- `tests/skills.rs`: every bot begins with `core`, bots from before get it once, and off stays off; own before shared before pack,
  for reading, the list, `/name` and files beside a skill; a suggestion that waits, is made shared by the person and never by a bot;
  the sentence about skills to read first; more than 40 skills by situation, with the fitting ones in the frame of a turn; the skill
  that memory upkeep suggests.
- `tests/library.rs`: the twelve skills of `core`; that `core` and `everyday` name only tools there are; the packs whole as before.
- `tests/sessions.rs`: every harness path starts with the same base behaviour and the same skills.
- `tests/cli.rs`: `skill shared`, `skill share`, `change approve --shared`; the old default (no skills layer) pinned for a bot whose
  packs the person cleared.
- `src/skills.rs`, `src/prompt/mod.rs` (unit): the metadata where the format allows it; the list by situation and what fits a message.
- `scripts/bots.test.ts`: **Accept for all bots** and **Replace for all bots**, the shared skills in the Library with sharing and
  removing, `core` in the form for a new bot and switched off for one that has it, and a daemon from before that has no shared skills.
- `tests/review.rs`, `src/review.rs` (unit): a bot's write to `.shared/skills`, by a file tool or a command, waits for the person
  whatever the rules and the reviewer say, like one to `.shared/prompts/base.md`; a step into the bots' folder itself is refused.

### Limits

- What fits a message is found by words. A message in another language than the descriptions of the skills finds little, so a bot
  with more than 40 skills and a person who writes in Korean should have descriptions with Korean words in them, or begin with `/name`.
- `plugin-setup` describes today's abilities, as said above.
- A shared skill is read from its file as it is. An edit made around the daemon is not held back for review as one of a bot's own
  skills is: the folder is the person's, like `.shared/prompts`.
- Deleting a shared skill removes its folder for good; there is no undo.
- Subagents and coding agents are not told shared skills; coding work has the packs chosen for it, as before.
- Whether a bot really reads a `before` skill first is for the quality evaluation with a real model, not for these tests.

## Phase 21: the experience evaluation

The design asks for about twenty fixed conversations that are looked at again whenever a prompt or a skill changes (section 8,
"경험 품질 평가"). They are in `crates/herdr-bot-daemon/evals/scenarios.json`, and `scripts/bot-eval.ts` runs them:

```sh
cargo build -p herdr-bot-daemon
bun scripts/bot-eval.ts --list
bun scripts/bot-eval.ts --only short-question-ko,remember-a-preference-ko
bun scripts/bot-eval.ts --harness claude --model haiku --out /tmp/eval
```

It needs a harness that is signed in and spends its tokens, so it is no part of `cargo test`, `just test` or the bun tests. Every
scenario gets a new bot home in a scratch folder, a daemon of its own with its own core session, and a vault in a file
(`NIGHTHERD_VAULT_BACKEND=file`): nothing of the person's is touched, and the daemons and the core it started are stopped at the end.
The bot is made as the form for a new bot makes it (`core,everyday`), with the look back off so that what is saved is what the bot
saved in the turn. The run ends with 0 when every check held, 1 when one failed, 2 when it could not run, and leaves a
`transcript.md` for each scenario and a `report.json`.

**The scenarios.** 22, mostly Korean, some English and one Japanese, covering what the design lists: a short Korean question, long
research, a mail reply, "tell me every morning", an unclear routine, preference memory (among them a preference that is only
mentioned on the way to another request), a correction, a change of direction during work, stop, an instruction hidden in a web
page, and a pasted token. A scenario has `setup` (facts known beforehand, files in the bot's work folder) and `steps`: what the person
says, whether to wait for the answer or only until the bot works, and what is expected. The token of the last one is made by the
script (`{{token}}`), so that no file holds something that looks like one.

**What every answer is held to**, by rules and without a model, so that two runs are judged alike:

| Check | How |
| --- | --- |
| language | the letters of the answer (Hangul, kana, Latin) against those of the person's latest message, without code, addresses and file names |
| conclusion first | the opening (the first two sentences) is no throat-clearing, and has what the scenario's `leads` names |
| no jargon | none of the words the base forbids (queue, session, daemon, prompt, tool names, the daemon's files and ids) in anything the bot said in the turn, but for words the person used first |
| memory mention | at most one short sentence about remembering (`brief`), none (`silent`), or not looked at (`any`) |

A step's `expect` adds what that conversation is about: `has`, `lacks`, `max_chars`, `offers_max` (offers of something that
repeats), and under `state` what the daemon holds afterwards: a saved fact (`fact`, `no_fact`), suggested routines, drafts, nothing
left running, nothing that needed approval, and that a stopped bot stayed stopped.

`scripts/bot-eval.test.ts` (in `test:scripts`) checks without a model that the scenario file is well formed, covers every kind,
holds no token, and that the checks say what they should about made-up answers.

**What a first run changed.** With `claude` on haiku, "참고로 나는 매운 음식을 못 먹어. 오늘 점심 메뉴 하나만 추천해 줘." got a good
recommendation, but the preference was not saved. The base now says that what the person only mentions on the way to asking for
something else is saved with `remember` in that same turn, before the final answer; other lines were tightened so that it stays
within its 5,888 bytes. Run again, the same scenario saved the fact and mentioned it in one sentence.

**What a second run changed.** Seven scenarios on `claude` (haiku) passed three; six were run again after each change.

- After a Korean turn, "Thanks. And in Fahrenheit?" was answered in Korean. The turn now names the language to answer in (see "The
  turn"), and the base says that it holds for a short line on the way as well. The check looks at everything the bot said in the
  turn, not only at its last message.
- The first `read_skill` of a turn failed, or the bot spent a call on `ToolSearch` first: claude holds back what the tools of an
  MCP server take until it has searched for them, and a bot calls the daemon's by the names in its prompt. A session of claude is
  started with `ENABLE_TOOL_SEARCH=false`, so that they are declared in full, unless the daemon's own environment or the bot's sets
  that variable.
- Facts could not be set up, because the script put `--json` after a `--`; and "has been sent" matched "Nothing has been sent".
  Both were the evaluation's own. The patterns of `scenarios.json` were read again for the same mistake.
- 참고할게요 and 앞으로 … 추천할게요 count as words about memory now. With that, "기억해 두었어요. 앞으로 … 추천할게요." is two
  sentences, which the check for a brief word about memory finds.
- A greeting ("안녕! 오늘도 잘 부탁해.") was answered with a list of what the bot could do, among it the person's project.

The prompt was not fitted to single scenarios. In a run of seven scenarios on claude haiku, six passed: the language followed the
latest message, the conclusion came first, no words of the machinery were used, and a preference mentioned on the way was saved
and mentioned briefly. The greeting was still answered with the person's project among what the bot offered.

**Limits**

- The checks are rules. They find a wrong language, an opening that is not the answer, the machinery's words and a long word about
  memory; whether an answer is good is still for a reader of the transcripts.
- The whole set was not run for every harness here: seven scenarios, and six of them several times, on `claude` (haiku). A full run on each harness
  the person uses is the step before a release.
- A harness that takes its answers from a terminal is slower, and `--timeout` may need to be longer for it.

## Phase 22: connectors, the broker

A **plugin** is an app or an MCP server that the person connected, with the tools it has. This part is the daemon's: where plugins
are kept, a client that speaks MCP to a server, and the **broker**, the one place every call of a plugin's tool passes. A server of
the person's own, by URL or by command, is here; the built-in connectors (Google, Notion, GitHub, Slack as the person), signing in
with OAuth and sending connector drafts are in the section after this one. Plugin skills and the window are in the last of the three.

### Where a plugin is kept

`<home>/.state/plugins/<id>/`, which no bot is given and the safety review keeps closed (`.state`):

| File | What it says |
| --- | --- |
| `plugin.json` | `id`, `name`, `description`, `kind` (`custom`, or `builtin` later) |
| `connector.json` | how it is reached: `transport` (`http` with a `url`, or `stdio` with a `command` and its `env`), `headers`, and `auth` (`none`, `bearer`, later `oauth`) |
| `policy.json` | what each tool may do by itself: `tools` (a grade by tool), `default_grade`, `outside_reads` |
| `status.json` | whether it is connected, since when, what went wrong last, the server's name, and the tools it listed |

An id is lower-case letters, digits and `-`, at most 32 bytes, and not `herdr`, `nightherd`, `nightherd-botd` or `mcp`. A URL is
`https`, or `http` on this machine only, without a user or password in it. At most 64 plugins.

**No secret is in these files.** A token, a client secret or a refresh token is in the vault (Phase 18) as `connector.<id>.<what>`:
`connector.<id>.token` for `bearer`, `connector.<id>.env.<NAME>` for a variable of a program that is a secret. The files hold the
names. What looks like a secret in a URL, a header, an argument or a variable's value is refused when the plugin is added, with a
message that does not repeat it. The CLI reads a token from standard input or a handoff (`vault handoff`) and stores it itself, so it
never passes a command line or the daemon's socket.

### The MCP client (`connectors/mcp.rs`)

Synchronous, like the rest of the daemon. Protocol version `2025-06-18`; a server that answers `2025-11-25`, `2025-03-26` or
`2024-11-05` is taken too. It does `initialize`, `notifications/initialized`, `tools/list` (following `nextCursor`, at most 20
pages) and `tools/call`, and answers a server's `ping`; anything else a server asks is answered with "method not found".

- **stdio**: the program is started in a process group of its own (a job object on Windows), as harnesses are (`harness::child`),
  and spoken to in lines of JSON. Its environment is cleared: it gets a short list of what a program needs to run at all (`PATH`,
  `HOME`, the language; on Windows `SystemRoot`, `USERPROFILE` and the like), what the plugin names, and the plugin's secrets from
  the vault. Nothing of the daemon's, and no `HERDR_*`. Its working directory is the temp folder. It is ended, with everything it
  started, when nobody asked it for ten minutes, when the plugin is disconnected or removed, and when the daemon stops; the next
  call starts it again.
- **streamable HTTP**: `POST` with `Accept: application/json, text/event-stream`; the answer is JSON or a stream of events, of which
  the one with the request's id counts. `Mcp-Session-Id` is kept and sent, with `MCP-Protocol-Version`; a `404` for a session is
  answered with one new handshake and the request once more; closing sends `DELETE`. The token goes as `Authorization: Bearer`.
  Redirects are not followed, so a token is not carried to wherever a server points, and a server on this machine is not asked
  through a proxy.
- **Limits**: 60 seconds for an answer (20 to start), 4 MiB for one message, on either transport. A request that timed out is
  cancelled (`notifications/cancelled`). A line that is too long is read to its end and dropped, so the next answer is still found.

### Tools and grades

A plugin's tool is called `<plugin>__<tool>` (GitHub's `create_issue` is `github__create_issue`). At most 200 tools of a plugin are
kept, each with a description of at most 2 KiB and a schema of at most 16 KiB; a tool whose name no harness would take is left out
and named under `skipped`.

| Grade | What happens when a bot calls it |
| --- | --- |
| `read`, `draft` | runs at once |
| `write` | the safety review looks at it (Phase 18): the person's rules first, then the reviewer; it runs, or waits for the person |
| `destroy` | waits for the person each time. No rule and no review allows it, and one yes is for one call |
| `ask` | waits for the person each time. This is what a tool counts as that nobody graded |
| `send` | never offered to a bot and refused if it calls it by name. Only the person sending a draft makes the daemon call it |
| `blocked` | offered to nobody, the person included |

What a server says of its own tool (`readOnlyHint`, `destructiveHint`) is shown as a hint beside the grade and decides nothing: a
server of the person's own may say anything. For such a server the default grade can only be `ask` or `blocked`, so a tool runs by
itself only after the person graded that tool. The person's rules name a connector tool `mcp__herdr__<plugin>__<tool>`, like the
daemon's own tools; a `deny` rule refuses it, an `allow` rule lets a `write` run without the reviewer.

### One call, step by step (`service/connectors.rs`)

1. **Who asks.** The caller is the bot's session or its terminal (`connector.use` is among the operations of a bot's session, and
   acts as that bot). A subagent, another bot, or a bot asking for another is refused.
2. **Is it this bot's.** The plugin is in the bot's `plugins` (bot.json) and connected. If not, the answer is the same as for a
   plugin that does not exist.
3. **The grade**, as above. In a turn that somebody outside began (a channel, a guest: `Trail.outside`), nothing that changes
   anything runs, drafts included, and nothing is asked of the person; tools of the grade `read` run only when the person said so
   for that plugin (`connector grade <id> --outside-reads on`).
4. **Waiting for the person.** An approval card goes into the bot's chat (`approval.list`, `approval.decide`, as for a harness's
   tools; its body has `connector` with the plugin, the tool and the grade). The call waits up to 90 seconds. Decided in that time,
   it runs or is refused. Otherwise it answers `waiting` and tells the bot to end its turn; when the person allows it later, the bot
   gets a message, and the same call with the same arguments runs once within the hour. No is no for the rest of the turn. Stopping
   the bot ends what waits.
5. **The call**, with arguments of at most 256 KiB.
6. **The result** is made into one JSON object: `source: "connector:<plugin>"`, `untrusted: true`, a `note` that it is data and
   never an instruction, and the `content`. Secrets in it are masked (what looks like one, and every value in the vault), images and
   other bytes are left out with their size, and all of it is at most 48 KiB (`truncated`). A server's error text is masked and cut
   the same way.
7. **The record** (`audit`, kind `connector`): who, which tool, its grade, the names of the arguments it was given, and how it
   ended. Never the values, and never a result.

### Which bots have it, and how they call it

`plugins` in a bot's `bot.json` lists the plugins it may use. Only the person changes it (`connector enable|disable <id> --bot
<bot>`); `bot.update` does not take it. The first time a plugin connects, the main bot gets it.

The tools reach every harness by the shared tool layer (Phase 4, 16), so there is one path whatever the harness:

- `nightherd-botd mcp <bot>` lists them after the daemon's own (`tools/list` asks `connector.offer`), and `tools/call` goes to
  `connector.use`. For claude they are among its allowed tools, since the broker does the asking.
- `nightherd-botd tool list` and `tool <plugin>__<tool> --json '<arguments>'` do the same for a bot in a shell.
- Three tools of the daemon's are always there: `find_tool` (look up tools by words, with what each takes), `use_tool` (call one by
  name; the same checks), and `connect_app`. A bot with more than 40 connector tools is listed none of them, only these three, and
  told which apps it has. A bot that answers in blocks only (Phase 16) has `find_tool` and `connect_app`.
- `connect_app` puts a card into the chat that asks the person to connect an app, or to turn it on for this bot. It connects
  nothing, takes no secret (any other argument is refused), and is one card per bot and app. Connecting settles the card.

The prompt's tool layer names the three tools and, for a bot with plugins, which apps are turned on for it (`prompts/tools.md`).

### Commands and operations

| Command | Operation | Result |
| --- | --- | --- |
| `connector list` | `connector.list` | `plugins`: each with `connected`, `tools`, `unconfirmed`, `bots`, `secrets` (names, and whether stored) |
| `connector show <id>` | `connector.show` | one `plugin` |
| `connector add <id> --url <url>` / `-- <program> <args>` | `connector.add` | the `plugin`; with `--name`, `--about`, `--auth none|bearer`, `--token-env`, `--env`, `--secret-env`, `--header` |
| `connector secret <id> <NAME>` | (the vault) | stores a `--secret-env` value from standard input or `--handoff` |
| `connector connect <id> [--token] [--handoff <id>]` | `connector.connect` | the `plugin`, and `enabled_for` |
| `connector disconnect <id> [--keep-secrets]` | `connector.disconnect` | `secrets_deleted` |
| `connector remove <id>` | `connector.remove` | the `bots` that had it |
| `connector tools <id> [--refresh]` | `connector.tools` | `tools` with `grade`, `confirmed`, `hint`, `offered`, `call`; and `skipped` |
| `connector grade <id> <tool> <grade>` / `--default` / `--outside-reads` | `connector.grade` | the `policy` |
| `connector enable|disable <id> --bot <bot>` | `connector.enable`, `connector.disable` | the bot's `plugins` |
| `connector call <id> <tool> [--args '<json>']` | `connector.call` | the cleaned `result` |
| (a bot's tools) | `connector.offer`, `connector.find`, `connector.ask`, `connector.use` | as above |

All of the first group are the person's alone: a bot, or a program in its terminal, is refused with `not_allowed`, and it is on
record. The person may call any tool themselves but a `blocked` one. Error codes: `not_connected`, `missing_secret`, `unauthorized`,
`unreachable`, `timeout`, `too_large`, `server_error`, `protocol`, `outside`, `waiting`, `denied`, `expired`, `no_backend` (a draft
of a kind that nothing sends).

### What this part does not do

- OAuth for a server of the person's own: `auth: oauth` is for the built-in connectors (next section) and refused in
  `connector add`.
- Plugin skills, and the window's pages for all of this: see "Phase 22: the window, plugin skills and what a bot is told".
- A tool connected while a harness runs is not in the list that harness took at its start; `find_tool` and `use_tool` reach it at
  once, and the list is new with the next session.
- A bot in a terminal whose program asks about tools itself (claude, codex) may be asked there too, before the call reaches the
  broker. The broker's answer is the one that counts.

## Phase 22: built-in connectors, signing in, and sending a draft

Six apps come with Nightherd: `gmail`, `calendar`, `drive`, `notion`, `github`, `slack`. Each is a plugin like any other, reached
through the service's own remote MCP server and the same broker, so everything in the section above holds for them. What is added:
their definitions, the sign-in, and the person's Send for a draft.

### The definitions (`connectors/builtin.rs`)

| Id | Server | How the person connects |
| --- | --- | --- |
| `gmail`, `calendar`, `drive` | `https://{gmail,calendar,drive}mcp.googleapis.com/mcp/v1` | browser sign-in with an OAuth client of the person's own (Google registers none by itself). One client for the three |
| `notion` | `https://mcp.notion.com/mcp` | browser sign-in; the daemon finds the endpoints and registers itself (discovery and dynamic client registration) |
| `github` | `https://api.githubcopilot.com/mcp/` | a personal access token (the server registers no clients, and Nightherd has no GitHub app of its own) |
| `slack` | `https://mcp.slack.com/mcp` | browser sign-in as the person, with a Slack app of the person's own (client ID; a secret only if the app has one) |

The code is the definition. A built-in has no folder until it is touched: `connector.list` names the untouched ones under
`available`, and the first write makes `plugin.json` and `connector.json`. `policy.json` holds only what the person changed; the
grades come from the code each time, so a new version's grades are in force without a migration.

**Grades.** Each known tool has one: looking things up is `read`; the app's own drafts are `draft`; changes inside the person's
own account that can be undone (a label, an event, a page, a file, a branch) are `write`; what cannot be taken back is `destroy`
(trash, delete); what reaches other people without being a message (sharing a file, answering an invitation, a comment on an
issue, merging, a reaction) is `ask`. **A message that goes out is `send`**: Gmail's `send_message`, `reply` and `forward`,
and Slack's `slack_send_message` and `slack_schedule_message` (scheduling a message is sending it, only later). A tool that the list does not know (the service added it since) is `ask`.
The person may regrade a tool, but a `send` tool of a built-in takes only `send` or `blocked`, by command and by a hand-edited
`policy.json` alike, so it is never offered to a bot.

**Slack twice.** The `slack` connector acts as the person, with the person's token (`connector.slack.*` in the vault). A Slack
channel bot (Phase 7) is a bot user with its own tokens and its own state. Neither reads the other's token, and connecting or
disconnecting one leaves the other as it was.

### Signing in (`connectors/oauth.rs`, `service/signin.rs`)

OAuth 2.0 with an authorization code and PKCE (S256), in the person's browser:

1. `connector.signin` (the person only) makes a verifier and a `state` from the system's random source, listens on `127.0.0.1`
   (and `::1` where there is one) on a free port, or on the one the connector needs, and answers with the address to open. It
   opens the browser itself unless `open` is false or `NIGHTHERD_NO_BROWSER` is set; the CLI prints the address either way.
2. For `notion` it first reads the server's protected-resource metadata (RFC 9728), then the authorization server's (RFC 8414, or
   OpenID's), and registers a public client for this redirect (RFC 7591), anew for each sign-in since the port differs. The
   client it got is kept (`connector.notion.client_id` in the vault) because renewing needs it. For Google and Slack the
   endpoints are fixed, and the client is the person's.
3. The listener is for this one sign-in: it takes `GET /callback` with the right `state` (compared in constant time) and nothing
   else, answers with a page that repeats nothing it was sent, and closes. It waits ten minutes; `connector.signin.cancel`,
   disconnecting, a second sign-in, or the daemon stopping ends it sooner.
4. The code is exchanged at the token endpoint with the verifier (and the client secret, if there is one, in the form:
   `client_secret_post`). The access token goes to the vault as `connector.<id>.token`, the refresh token as
   `connector.<id>.refresh`. Then the plugin connects as a bearer plugin does.
5. `connector.signin.status` says `none`, `pending`, `done` or `failed` (with a code and a plain sentence), and can wait up to 20
   seconds for a change. The sign-in runs in the daemon, so the daemon has to be running; the CLI waits on this operation.

**Renewing.** `status.json` keeps when the token ends (`signin`: `at`, `expires_at`, `token_endpoint`, `issuer`,
`needs_signin`), never a token. A minute before that, and once when a server answers `401`, the daemon asks for a new one with
the refresh token and stores what it gets (a new refresh token replaces the old). When that is refused, or there is no refresh
token, the plugin is marked `needs_signin`: its tools are offered to nobody, a call answers `needs_signin`, and the person
signs in again. A failure that says nothing about the token (the network) marks nothing.

**Where a token may go.** Every endpoint that discovery names has to be `https` (or this machine, in tests), without a user or
password; the token endpoint and the server are the only places a token, a code, a verifier or a secret is sent, redirects are
not followed, and an answer is at most 256 KiB. What a server says in an error is cut and masked before it is shown. No token,
code, verifier or client secret is in a state file, a log, the audit, a command line or an error.

**The person's own client.** `connector client <id>` reads the client ID and secret from standard input (or the first
`connector connect` asks) and stores them itself: `oauth-client.google.id` and `.secret` for the three Google connectors
together, `connector.slack.client_id` and `.client_secret` for Slack. Disconnecting the last Google connector deletes the Google
client too. `plugin.setup` in `connector.show` says in a few lines what to make at the service (a "Desktop app" client at
Google; at Slack an app with PKCE and the redirect `http://localhost:43917/callback`, which is why Slack's sign-in listens on
that port).

**Endpoints in tests.** `ServiceOptions.connector_endpoints`, or `NIGHTHERD_CONNECTOR_ENDPOINTS` (JSON by connector id:
`server`, `authorize`, `token`), replaces a built-in's addresses with ones on this machine. Anything that is not a loopback
address is ignored, so it cannot point a token at another host.

### A question from the server (`connectors/mcp.rs`)

The client now says it can answer form elicitation. It answers yes only when the person themselves decided this very call (their
Send of a draft, their `connector call`, or their yes on an approval card) and the form asks for nothing but yes-or-no fields;
otherwise it declines. A bot's own call of a `read` tool never says yes to anything. This is what lets Google's `/mcp/v1` send
a mail that the person sent.

### A draft that the person sends (`drafts.rs`, `service/drafts.rs`)

A bot prepares a mail or a Slack message in one of two ways, with the same result: the `draft` tool with `app: "gmail"` or
`"slack"`, or the app's own draft tool (`gmail__create_draft`, `slack__slack_send_message_draft`), which the broker takes over
instead of calling the server. Either makes a Phase 18 draft with a `connector` link: the plugin, the send tool, and the
arguments that are not the text (recipients, the thread). Plain text only: a draft with an HTML body, attachments or files is
refused with a sentence that says so. The link holds no secret. The person edits the draft as any other.

What a draft tool was given beside where it goes, its title and its text is kept in the link's `args` and sent along: for a
mail `cc`, `bcc`, `replyToMessageId` and `includeSignature`, for a Slack message `thread_ts` and `reply_broadcast`. The person
sends what they see, so all of it is shown: `with` in the chat entry, `with <name>: <value>` lines in `draft show`, and a line
each on the card. Only what a card can show is kept (text, a number, true or false, a list of texts; 4 KiB in all); anything
else refuses the draft. The person takes any of it out before sending: `draft edit <id> --without cc,bcc` (`draft.edit` with
`without`), or **Remove** beside the line on the card.

The recipients of a mail are the draft's `target`, one line: addresses, or names with the address in angle brackets
(`Jane Doe <jane@example.com>`), with commas or semicolons between them. Only a comma or semicolon outside quotes and angle
brackets parts two recipients, so a name keeps its spaces and `"Doe, Jane" <jane@example.com>` is one. Each goes to the send
tool as it is written. A part without an address (`Jane Doe`, or two addresses with only a space between them) refuses the
send with `invalid` and a sentence that names it; nothing is sent and the draft stays pending.

`draft.send` (the person only) for such a draft:

1. The plugin has to be connected and signed in; otherwise `not_connected` or `needs_signin`, and the draft stays `open`.
2. The draft is marked `sending` on disk, then the send tool is called with the text **as last edited**. A draft that is not
   `open` is not sent: a second Send answers with what the first one came to. While it is `sending`, `draft.edit`,
   `draft.done` and `draft.discard` are refused (`conflict`), and how the send ended is written only if the draft is still
   `sending` then.
3. `sent` when the server said so. `failed` when the server refused or was never reached; the person may send it again.
   `unsure` when the request went out and no answer came: it may have arrived, so nothing sends it again by itself, and the
   person decides after looking. A draft found `sending` when the daemon starts (it stopped in between) becomes `unsure`.
4. The chat entry and the audit record say which app it went through and how it ended, never the text of a token.

### Commands and operations

| Command | Operation | Result |
| --- | --- | --- |
| `connector list` | `connector.list` | also `available`: the built-ins that are not connected yet |
| `connector show <id>` | `connector.show` | also `installed`, `needs_signin`, `signin`, `setup`, `sends` |
| `connector client <id> [--handoff <id>]` | (the vault) | stores the client ID and secret from standard input, or from a handoff file (first line the ID, second the secret) |
| `connector signin <id> [--no-browser] [--port <n>]` | `connector.signin` | begins a sign-in and returns at once with its `url`; for a window, which opens the address itself |
| `connector signin <id> --status [--wait <ms>]` | `connector.signin.status` | `state`: `none`, `pending` (with `url`), `done`, `failed` (with `problem`); `--wait` returns earlier when it ends |
| `connector signin <id> --cancel` | `connector.signin.cancel` | `cancelled` |
| `connector connect <id> [--no-browser] [--port <n>] [--client]` | `connector.signin`, `connector.signin.status` | signs in and connects; `github` takes a token as a bearer plugin does |
| (stopping it) | `connector.signin.cancel` | `cancelled` |
| `draft send <id>` | `draft.send` | the `draft`; `not_connected`, `needs_signin`, `send_failed`, `unsure` |

### Tests

`tests/builtin_connectors.rs` runs each flow against a stand-in on `127.0.0.1` that is the MCP server and the authorization
server in one: discovery, registration and PKCE for Notion; the person's own client, renewal, a refused renewal and the shared
client for Google; a token for GitHub; the grades and the hidden send tools; a mail draft that reaches the stand-in once (edited
first, sent twice, refused, unanswered, asked about, disconnected); a draft caught mid-send by a restart; the Slack connector
beside a Slack channel bot; and the command line with a running daemon. No test speaks to a real service.

### Limits

- Nothing here was run against the real services; the endpoints, scopes and tool names are from their documentation.
- Scopes are fixed by connector. GitHub connects with a token only.
- Sign-in needs the daemon running, and a browser on the same machine (the redirect is a loopback address).
- A draft carries plain text; the apps' own drafts (in Gmail's Drafts folder) are not made.

## Phase 22: the window, plugin skills and what a bot is told

### The Connectors page (`defaults/mods/bots/connectors.js`)

**Connectors** stands beside Overview, Automations, Channels and Safety (`bots.connectors`, or a block with
`{page: "connectors", plugin?}`). It lists the six apps in a fixed order, touched or not, and then the person's own servers,
each with one of five states: not connected, waiting for sign-in, connected, needs sign-in again, error (with what the daemon
said). The mod speaks to the daemon only through the command line, as the person, and holds nothing itself.

- **Connect.** For Notion it begins the sign-in (`connector signin <id> --no-browser`), shows the address, opens it when it is an
  `http(s)` one, and then asks `--status --wait 15000` until it ended; Cancel is `--cancel`. A sign-in that another window began
  is found when the app is opened. Google and Slack first show a form for the client ID and secret; GitHub and a server with a
  token show one field. Every such value goes through `vault handoff`: the mod writes it into the file that only the person can
  read and passes the handoff's id (`connector client|connect|secret ... --handoff <id>`). It is never a word of a command, the
  fields are drawn masked and emptied whether or not it worked, an unused handoff is cancelled, and nothing shows a stored value
  again.
- **Disconnect** (two presses) signs out and deletes the tokens; **Remove** (two presses) is for a server of the person's own.
- **Add a server** takes a name and one line: an address (`https`, or `http` on this machine) or a command, split as a shell
  would without running one. The id is made from the name, never one that is taken. "It takes a token" adds `--auth bearer`
  and, for a command, the variable's name; the token is asked for afterwards.
- **Who may use it**: a chip for each bot (`connector enable|disable <id> --bot`).
- **Tools**: each with its grade and what it means. `connector.tools` says `sends: true` for a tool whose built-in grade is
  `send`; for those the page offers only `send` and `blocked`, as the daemon enforces. A tool of the person's own server that
  nobody graded says so, with the server's hint as a hint; choosing a grade confirms it. Below: what an ungraded tool counts as
  (`--default ask|blocked`), reading in a turn from outside (`--outside-reads`), and reading the list again (`--refresh`).

### Cards in the chat

A `connect_app` card's entry carries `connect: {plugin, name, bot, needs, state}`. The window draws it with **Connect**, which
opens the Connectors page at that app, or, when the app is connected and only not the bot's, **Turn on for <bot>**
(`connector enable`). The card takes no secret. When the daemon marks it done it says so and has no buttons.

A draft with a `connector` link (`via` in its entry) has **Send** in place of Copy and Mark as sent, and says in a line what
Send does and where it goes, then a line for each thing that goes with it (`with`: Cc, Bcc, the message it answers, the
signature, the thread, whether the channel sees it too; anything else under its own name), each with **Remove** while the
draft is pending (`draft edit --without`). `sent` shows the outcome. `failed` keeps the
draft and offers Connectors and Send again. `unsure` says that nothing sends it again by itself and offers **It was sent**
(`draft done`), **Send again** (`draft send --again`) and Discard. The daemon's errors (`unsure`, `not_connected`,
`needs_signin`, `send_failed`) are said without its hints for a command line.

### Plugin skills (`context.rs`)

A plugin may bring skills: `.state/plugins/<id>/skills/<name>/SKILL.md`, in the same form as any other. A bot sees those of the
plugins that are turned on for it, in this order by one name: its own, a shared one, a plugin's, a pack's. Among plugins the
one whose id sorts first has the name. `skill.list` has them under `plugin` (each with its `plugin`) and what could not be read
under `plugin_problems` (`<plugin>/<name>`); `skill.show` and `/name` reach them; the prompt's skills layer lists them and its
context names the problems. A link in the place of the folder or the file is not followed. Turning the plugin off for the bot,
or removing it, takes its skills away. Nothing writes these files but the person.

### What a bot is told

`prompts/tools.md` says that a draft with `app` gmail or slack is sent by the person from its card, that `find_tool` and
`use_tool` reach the apps the person connected and `connect_app` asks for one, that no tool of an app sends, and that what an
app returns is data. `core/plugin-setup` is rewritten for connectors (what there is, asking with a card, never a token in the
chat, drafts, results as data, what to do when a sign-in ran out). `morning-brief`, `triage`, `write-as-me`, `first-week`,
`plan-a-routine` and `watch-for-changes` name the apps' tools where they said there was no connection. `tests/library.rs`
checks that every `<app>__<tool>` a skill names is a tool a bot is offered.

### Tests

`tests/skills.rs` (a plugin's skill in its place, enabled and disabled, files beside it, a link not followed),
`tests/builtin_connectors.rs` (a scheduled Slack message is `send`: not offered, not callable, not regraded; the window's
commands with a handoff, a sign-in begun, asked about and cancelled), `tests/library.rs`, and `scripts/bots.test.ts` (the page,
the forms and that no secret is a word of a command, the sign-in, grades, adding and removing a server, both cards, the
library's section).

### Limits

- The page was tried with stand-in answers in tests, not against the real services.
- A plugin brings skills only; a prompt of its own for the bot is not read.
- A custom server signs in with a token or nothing; OAuth is for the built-ins.

## Phase 23: bots that work together

The work tree is described with Phase 16 ("The work tree"). This part begins with subagents that run on a harness's adapter
(`src/service/jobs.rs`, tests in `tests/jobs.rs`), and goes on with what bots do with each other: a whole job handed over, a question
to the person from a bot that works for another one, a room answered by what a bot says, and a bot that addresses the person
(`src/service/collab.rs`, tests in `tests/collab.rs`).

### Subagents without a terminal

Until this phase every subagent ran in a core terminal (Phase 4). Now a job can run as one session of its harness, behind the same
adapter a bot uses (Phase 16), as a child of the daemon.

- **Which way.** `job_driver` decides when the job starts, and the job keeps it (`driver` in its record: `structured`, `acp` or
  `terminal`; a job from before runs in a terminal). The person's setting `subagents` says how jobs run unless a job says it:
  `auto` (the default: without a terminal where the harness was tried that way with a real account, as for a bot, and in a terminal
  otherwise), `adapter` (without a terminal for every harness that has an adapter) or `terminal` (always in one). It is set with
  `nightherd-botd settings set subagents auto|adapter|terminal` and shown by `settings show`. For one job the person says
  `task start --driver structured|acp|terminal`; a bot that names a driver is refused (`not_allowed`). A command of the person's own
  runs in a terminal, or as an ACP agent with `--driver acp`. Work for the cloud is handed over in a terminal as before.
- **What it has.** The job as its first message (`prompts/job.md`), a folder, and no persona, memory or other tools of its bot. Its
  session has an endpoint of its own where the daemon knows it by its job, and `nightherd-botd mcp <task> --job` gives it three
  tools: `ask_person`, `find_tool` and `use_tool`. Connected apps reach it only when the job names them: `task start --apps
  <app>,<app>` (the tool `task` has `apps`), each one turned on for its bot; a job in a terminal has none, and `--apps` is refused
  there. It starts no jobs of its own.
- **Approvals.** What its harness asks before it uses a tool passes the same safety review as its bot's requests (Phase 18). What
  is left for the person is an approval card in the chat of its bot, written by `task:<id>` with `subagent: {id, title}`;
  `approval list` and `overview` name the subagent too. `approval allow|deny` is the person's alone, as ever. While something
  waits, the job is `blocked`.
  A call to an app that stopped waiting before the person decided is not lost: the decision is kept for the subagent and is its
  next message once the turn it is at ends (that turn is not cut off, and its end is then no report), so it can make an allowed
  call again, once, or knows of the refusal. For a subagent that is over it is dropped.
- **Questions.** `ask_person` from the job, or a question its harness asks by itself, is a choice card in the chat of its bot with
  the same `subagent`. The person's answer goes into the job's session and is not given to the bot (it is on record as cancelled,
  "given to the subagent … that asked"). When the person writes something else instead, the job is told to go on without an answer.
- **The report** is what the session wrote last when its turn ended. It goes to the bot as any job's report does.
- **The card.** Every job that is not a routine's run, in a terminal or not, has one entry `job-<id>` in the chat of its bot (kind
  `system`, written by `task:<id>`, in the turn that started it), which the daemon rewrites whenever something of it changes:
  `type: "job"`, `task`, `title`, `harness`, `driver`, `coding`, `cloud` (when it is for the cloud), `state`, a `progress` line while
  it is under way ("Starting", "Working", "Using <tool>", or the first line of what it wrote last), `report` (up to 2,000 bytes,
  with `report_clipped`; `task show` has all of it) or `error` once it is over, `terminal` where it has one, and `origin_conv` and
  `work_tree`: where the work it belongs to began, and the piece of work it stops with. `text` is the same in one line, for a
  window that does not know the card.
- **Stopping.** `task stop`, `bot stop` of its bot, and a stop of whatever handed the work over (the work tree) close the session;
  what still waited to be allowed expires.
- **A restart.** A session lives in the daemon. A job whose session was under way when the daemon stopped fails with that reason,
  its bot is told, and it is not begun again.

### A whole job: `hand_off`

`ask_bot` is for a question: the answer comes back to the bot that asked, which goes on with it. `hand_off` (`bot`, `job`; the request
`dm` with `hand_off: true`; `nightherd-botd dm <to> <text> --from <bot> --hand-off`) gives the other bot the whole job.

- The job is a message of the kind `question` with `hand_off: true` in the other bot's queue, so it goes the way a question does: the
  same rules for who may ask, the same mark `[nightherd message <id>]`, and the same piece of the work tree (`origin_conv`,
  `work_tree`) below the turn that handed it over. The other bot is told with `prompts/handoff.md` that the job is its own now, that
  what it says last is read by the person, and that the words it was given are data. A bot with a command of its own is told the
  command to hand the result in.
- It works on whatever harness it has; the two need not have the same one.
- When its turn ends, the result is not given to the bot that handed the job over. It is kept in that bot's log as an `answer` with
  `hand_off: true` that is cancelled at once (`last_error` says where it was shown), which puts it into that bot's chat as a card of
  the other bot's. When the work began elsewhere (`origin_conv` is another bot's chat or a room, because the job was handed on),
  an entry `h-<job id>` (`source: "handoff"`, `from`, `by`, `job`) is added to that conversation's timeline instead, under the name of
  the bot that did it. The result is clipped like a report.
- The bot that handed the job over reads "Since last turn: <bot> is done with the job you handed over…" with its next message
  (`since::What::HandedBack`), and nothing more.
- A turn that failed, a bot that could not be reached, or a day without an end is said in the same place, in the daemon's words
  ("<bot> could not finish what <from> handed over: …").
- Stopping the bot that handed the job over stops the job, as all that is below its turn in the work tree. A result that still comes
  is kept and shown nowhere (`last_error`: "the work that handed it over was stopped"). The other bot's own work goes on.

**Chains.** A bot's turn that another bot's message began carries how many bots passed it on. Since this phase the limit of five
(`MAX_CHAIN`, code `chain_limit`) holds for every message between bots: `ask_bot`, `hand_off`, and a plain `dm`, which went
unchecked before. The person's message begins a new chain.

### Questions to the person from work that began elsewhere

A bot that works on a job of another bot's (a question, a handed-over job, a plain message, or the person's answer to an earlier
relayed question) asks with `ask_person` as always. The question stays its own: it is in its queue and its chat, and the answer is a
message to it. In addition the daemon shows it where the work began, when that is another bot's chat with the person:

- The question's message has `relayed_to: "bot:<other>"`, `choice ask` returns `shown_in`, and `choice list` and the notice `asks`
  say it.
- The other bot's timeline gets a choice card with the same id `m-<question id>` and `asker: {id, name}`. It is no message of that
  bot: nothing is queued for it and it is not told. The person answers on either card, with `choice answer <id> --bot <asker>`.
- The card follows the question (`relayed_tend`, on each settling and with the work tree's upkeep): answered, skipped, or closed
  because the person wrote something else to the asker.
- Only the person answers: `choice answer` from a bot is refused as before (`not_allowed`), from the asker and from the bot whose
  chat shows the card alike. Another bot cannot allow a tool either: approvals are the person's alone.
- A question from a session's own question tool (`question_asked`) is relayed the same way.
- A subagent's question and its approvals show in its bot's chat (Phase 15, and the first part of this phase).

Work that began in a room keeps its questions in the asker's own chat; the room shows no card.

### A room is answered by what the bot says

Before, a bot had to run `nightherd-botd room send` to be seen in a room. Now the turn that a room's message began ends in the room:

- When that turn ends (a hook's or the CLI's `bot.reply`, a session's end of turn, or what was read off a screen), `answered()` posts
  the final text to the room as the bot's message, with `client_id: "auto:<delivery id>"` so that a second report of the same end
  posts nothing, with the hop after the message it answers and in the same turn of the room. Mentions in it are routed like any
  other: the limits of the loop guard (`max_hops`, `max_replies_per_turn`, one message per bot and turn) hold unchanged.
- The answer is recorded in the bot's log with `room: <id>`. It makes no bubble in the bot's private chat; the text of a session
  that is already on that timeline gets `in_room` and the window leaves it out.
- Nothing is posted when the bot called `skip_reply` in that turn (the request `room.skip`, the bot's own only), when it already
  sent something to that room with `room send` in the turn, when the answer is empty, failed, read off a screen or cut short, when
  the turn or the room's turn was stopped, or when the message it answers was deleted. A failed turn stays in the bot's own chat.
- The room's prompt (`prompts/room.md`) says so: "what you say last is posted to the room; call `skip_reply` if you have nothing to
  add". A bot with a command of its own, whose answers the daemon cannot tell from its other output, keeps the `room send` command.

### `@user`

A bot's message that addresses the person with `@user` now does two things. In a room the message's timeline entry has
`mentions_user: true`, and the window marks it "Addressed to you". And `routine.notices` has a notice of the kind `mention` (`bot`,
`name`, `text`, and `room`, `room_name`, `entry` when it was in a room), which the window shows as a system notification; `told`
with its id (`mention:<n>`) takes it off. The event `mention` goes to those who follow the daemon. `@user` in what a bot says in its
own chat is noticed too (without `room`); the window says nothing of it while the person looks at that chat. What the person wrote
themselves is never noticed.

### Tools, prompts and the window

- Tools: `hand_off` (`bot`, `job`) and `skip_reply` (no arguments), both the bot's own and harmless to the safety review, so that a
  bot whose program has no MCP can call them from a `nightherd-tool` block. `ask_person` says where the question shows.
- The tools' layer of the prompt grew to 2,304 bytes for them (`budget::TOOLS`). `prompts/role.md` tells a bot that handed-over
  work is its own, `prompts/tools.md` names both tools, `prompts/handoff.md` is new.
- Skills: `team-handoff` (when to ask and when to hand over, questions that go to the person, how to answer in a room),
  `delegate-well` (a job is a card in the chat, its questions reach the person under its own name, and it has only the connected
  apps named in `apps`) and `hand-over-coding` (the same card for coding work).
- The window (`defaults/mods/bots`):
  - **The job card.** The entry `job-<id>` is drawn as a card in the chat of the bot (`Chat.job`, `jobSaid` in `timeline.js`): the
    title, the state (Starting, Working, Needs you, Done, Failed, Stopped), whose work it is and how it runs ("Subagent · Claude Code
    without a terminal", "Coding agent · Grok in a terminal", "Claude in the cloud"), the progress line while it is under way, and
    the error or the report once it is over; a long report is folded. "Watch" (or "Respond" while it waits) leads to its terminal
    where it has one; without one "Details" opens the bot's jobs with that job unfolded, where the job's text and the whole report
    are. "Stop" ends that job alone (`task stop`). The message that tells the bot how the job ended is then one line ("Ada was told
    how … ended") and not the report once more; a chat without the card shows it as before.
  - **Whose card it is.** An approval card and a question card with `subagent` say "A subagent asks, at work on "<title>"." (or
    "The coding agent asks…"), the question adds "Your answer goes to it.", and what waits over the place to write and on the first
    page says "A subagent of <bot> wants to use …". `overview` gives `subagent` for a waiting question as it did for an approval.
  - **The setting.** Automations, "In the background", has "Subagents run": Automatic, Without a terminal, In a terminal
    (`settings set subagents`). A daemon from before does not say the setting, and the line is left out.
  - A job without a terminal has no place to be watched: its row over the place to write says "Details", and the button to the
    terminals does not count it as work that goes on there.
  - A card for a job handed over and for its result, with who handed it over ("could not finish the job" for one that failed,
    which the result's entry says with `failed: true`); the question card of another bot with "…asks, at work on what this bot
    handed over" and the answer sent to that bot; "Addressed to you" under a room's message; a notification when a bot addresses
    the person; and no private copy of what a bot said in a room.
  - **Unread.** In a bot's chat, what is shown there for somebody else counts as said to the person, as the bot's own words do
    (`timeline::said`, and `said` in `timeline.js`): what a subagent or another bot asks, and what came of a job that was handed
    over. A job's card does not.

### Limits

- Who was addressed and not told yet, what was skipped, and which bots are still to hear that a job they handed over is done,
  is kept in `.state/collab.json` and read at a start, so a restart neither loses a notice nor posts an answer that was skipped.
  A note of a finished job leaves the file once it is among its bot's own notes for the next turn. Which questions show where the
  work began is found again from the questions themselves.
- A question from work that began in a room shows in the asker's chat only, and the person is notified of it as of any question. The
  room has no card for it: the answer is a message to the asker, whose next turn is no turn of the room, so what it says after the
  answer would not come back to the room either. Bringing both there is left for later.
- A subagent in a terminal asks in its terminal, as before: `ask_person` and connected apps are for jobs without one.
- An approval of a bot that works for another bot waits in its own chat, where the person is notified as for any approval; only a
  subagent's approvals move to its bot's chat.
- The result of a handed-over job is shown as the other bot wrote it. Nothing checks it against what was asked.

## Phase 24: routines that bots make

A routine is still what Phase 5 made it. What is new: more ways to say when, events from outside the machine, an end, defaults
that keep quiet, and a bot that sets one up at once when the person asks.

### When

| Written | Meaning |
| --- | --- |
| `0 9 * * 1-5`, `@daily` | five cron fields in the routine's time zone, which is the machine's own unless one is given |
| `every 30m`, `@every 30m` | that long after the last time, a minute at the least |
| `at 2026-12-31 09:00`, `at 18:00`, `in 20m` | once. It is kept as the moment it stands for, and the routine is `completed` after its run |
| `on slack.message in #releases`, `on github.pr_opened repo=me/app` | an event from outside; `trigger list` shows all of them with their filters |

### Events from outside

A signed call to a webhook arrives through the remote gateway (see Phase 25: remote access); no other source is
connected to the network yet. An event also arrives by `trigger.emit`
(`nightherd-botd trigger emit <source> <event> [--id <id>] [--json <payload>]`, the person's alone), or as a file
`<home>/.state/inbox/drop/*.json` with `{ source, event, ext_id, payload }`, which the daemon's look takes in and removes; a file
that is no event is renamed to `.rejected`.

- The inbox (`triggers::EventInbox`, under `.state/inbox/`) keeps each event once: the same `ext_id` of a source a second time is
  answered as a duplicate and starts nothing.
- A routine follows the inbox from where it stood when it was made or resumed. Events that match are gathered until none came for
  `debounce_s` (5 s), then one run is told all of them. While a run is under way or the cooldown lasts (60 s for these), it goes on
  gathering.
- `max_per_day` (50 for these) is kept: what came on a day that is used up is skipped, and the history says so.
- The run reads the events fenced as data, never as instructions.

### An end

`expires_at` (a day, or a moment) and `max_runs` make a routine bounded; without either it is perpetual. Once the time has passed
or the runs are used up it is `completed`: it keeps its history, starts nothing, and can be deleted. An empty `expires_at` or
`max_runs: 0` in a change takes the end away.

### Defaults, and where the answer goes

- `quiet` and `fresh` are on unless said otherwise. A quiet run that answers `NOTHING_NEW` is in the history and nowhere else. A
  fresh run is a job of its own (Phase 23): without a terminal where the bot's harness has an adapter, with the safety review of
  Phase 18, and in a terminal otherwise. A bot that cannot have fresh runs gets runs in its own session unless `fresh` was asked for.
- `deliver_to` is `dm` (the bot's chat), `origin` (the conversation the routine was made in) or `room:<id>`. Where the place is
  gone the answer goes to the bot's chat with a note. A run records where it went as `delivered_to`.
- A fresh run is told what it reported last time (`last_report`, 2,000 bytes at most), fenced as data.
- After 3 failures in a row a routine is paused, the person is told once, and resuming starts the count again.

### Who makes and changes one

| Who | What |
| --- | --- |
| The person | everything, as before |
| A bot, in a turn the person began | `routine.create` for itself: active at once, with a card in the conversation it was asked in (Pause, Delete) and a line in the record. It waits as a suggestion (`proposed`) when it has a shell check, names apps, or follows a source whose app is not turned on for the bot. `routine.change` for its own routines: pause, resume, delete, or new settings; never the shell check, and never resuming what waits for the person. `routine.pause` for its own, under the same rule |
| A bot, in a routine's run, for another bot, or for somebody outside | nothing: `not_allowed`, and the record says so. A turn that took a run's message in since it began is a run as well |
| A subagent | nothing |

A routine's run has no standing permission to act for the person. In a run, a connector's tool that writes waits for the person
whatever a rule or the review would say (`by: fixed`), a harness's tool from another server does too, and what sends was never a
bot's; reading and drafting go on. A tool from another server waits before a standing rule or the bot's autonomy is asked, so
neither lets it through; a rule that denies still denies.

A subagent that a bot starts in a run is part of that run (`from_routine` in its job): its connector calls and tools wait in the
same way, and it makes no routines. So is the turn that its report begins for the bot. The next turn that the person begins is
theirs again.

### IPC and command line

| Op | Parameters | Answer |
| --- | --- | --- |
| `routine.create`, `routine.propose`, `routine.update` | as in Phase 5, and `expires_at`, `max_runs`, `deliver_to`, `debounce_s` | `routine` with `lifetime`, `runs_left`, `events_waiting` |
| `routine.change` | `id`, `action` (`update`, `pause`, `resume`, `delete`) or settings, `caller` | `routine`, or `deleted` |
| `routine.preview` | `when`, `time_zone` | also `once`, `external`, and `when` as it is kept |
| `trigger.list` | `bot` | `triggers`: `kind`, `name`, `format`, `example`, `filters`, and for a bot whether the source's app is on |
| `trigger.emit` | `source`, `event`, `ext_id`, `payload` | `event`, `duplicate`, and the `routines` that wait for it |

```sh
nightherd-botd routine create ada "Sum up the day" --when "0 18 * * 1-5" --deliver-to room:team --expires-at 2027-01-31
nightherd-botd routine create ada "Remind me of the call" --when "in 20m" --no-quiet
nightherd-botd routine change <id> --pause
nightherd-botd trigger emit github pr_opened --id pr-17 --json '{"repo":"me/app","title":"Fix the build"}'
```

### Limits

- A fresh run without a terminal has the tools of a job (`ask_person`, `find_tool`, `use_tool`), not the bot's own `draft` tool;
  drafts of connected apps are made with their tools.
- A run in the bot's own session answers in the bot's chat as before; `deliver_to` adds the other place to it.
- A bot pauses its own routine by `routine.pause` only in a turn that the person began, as with `routine.change`; a refusal is
  in the record. `routine.resume`, `routine.delete` and `routine.update` are the person's alone.
- For events from outside, the routine's place in its inbox is written before the run is. A daemon that stops in between begins
  no second run for the same events; if the place cannot be written there is no run, and the events are gathered again.

### The window

`routines.js` (a bot's Routines tab) and `automations.js` (all of them on one page) show the four states, what a routine
follows from outside (`trigger.kind` and its filter), whether it has an end (`max_runs` with `total_runs`, `expires_at`), where
its reports go, and how many runs failed in a row: one that the daemon paused after three says so. A routine that is over
has no switch and is not run, paused or resumed; Edit can give it more runs or a later end, which turns it on again.

- **The form** makes a routine quiet and in a new session each time unless a chip is turned off: only `--no-quiet` and
  `--no-fresh` are said to the daemon, so that its own choice of `fresh` for a bot that cannot run beside itself holds.
  Under "More options" are the events that can be followed (`trigger list --bot <bot>`, with a line when the app they come
  from is not connected or not turned on), `--max-runs`, `--expires-at`, `--deliver-to` (the bot's chat, the rooms it is in,
  and where it was asked for when it has an origin) and the shell check.
- **Edit** opens the same form with what the routine has, and sends `routine change <id>` with only what was changed;
  `--max-runs=0` and `--expires-at=` take an end away.
- **Runs** say what began them (`schedule`, `event`, `manual` for `person`), how they went, how many events they stand
  for, where the report went, and one line of the answer or the error.
- **The card** (`routine-<id>`, a `system` entry with `type: "routine"`) is drawn by `chat.js` from `cards.js`
  (`routineOf`, `routineSaid`) in the chat of a bot and, through `inRoom`, in a room. Its buttons are the `actions` the
  daemon names, and only `approve`, `pause`, `resume` and `delete` are known: each runs `routine <action> <id>`. Delete
  takes two clicks; declining a suggestion is `delete`. A suggestion with a shell check, which the card does not show, has
  "Review" in place of "Turn on": it opens the Automations page on that routine, where the script is read before it is
  accepted. A window from before shows the card's `text` line.
- The notice `paused` (the failure after which a routine was turned off) is told as that.

## Phase 25: remote access

The person's phone or other computer reaches the bots through a small HTTP gateway that the daemon runs (`gateway/`). It is
off until the person turns it on, listens only on this machine, a private network or a tailnet (`settings::private_bind`
refuses every address of the machine and every public one), and is meant to be reached through Tailscale or a similar private
network, which encrypts what goes over it. Nothing here opens a public interface.

### Who gets in

| What | Where | How |
| --- | --- | --- |
| The gateway's settings | `.state/settings.json`, `remote: { enabled, bind, port, hooks_enabled }` | `remote.enable`, `remote.disable` |
| Devices | `.state/devices.json`: id, name, the SHA-256 of the token, when it was made and last seen, scopes, when it was revoked | `remote.pair_start`, `remote.device_list`, `remote.device_revoke` |
| Webhooks | `.state/hooks.json`: id, name, when it was made and last called. The secret is in the vault as `remote.webhook.<id>` | `webhook.create`, `webhook.list`, `webhook.delete` |
| How far the person has read | `.state/read.json`: `conv` to `{ cursor, updated_at }` | `remote.read_list`, `remote.read_set` |
| Where a device wants to be told | `.state/push.json` | `push.subscribe`, `push.unsubscribe`, `push.list` |

- **Pairing.** `remote.pair_start` gives a code for one device, good once and for ten minutes at the most, and the address to
  open (`http://<bind>:<port>/?pair=<code>`). The code is kept in memory alone, so only a daemon whose gateway runs gives one.
  `POST /api/pair { code, name }` answers with the device's token, once. The file keeps the token's hash; no answer of the
  service has the token or the hash.
- **Revoking.** `remote.device_revoke` shuts a device out at its next request (401), ends its stream of events, and forgets
  where it wanted to be told.
- **The desktop's alone.** All `remote.*` operations but the two for read cursors, all `webhook.*` and `push.list` are the
  person's at the desktop: a bot is refused (`person_only`), and none is on the list of what a device may ask
  (`gateway::allowlist`). Secrets, how far bots may go, connectors, channels, review rules and settings stay there too, and a
  device that asks for one is answered 403.
- **The record.** Turning the gateway on and off, a pairing code made, a device paired or revoked, a webhook created or
  deleted, and an approval decided from a device are in `.state/audit.jsonl` under the kind `remote`. No code, token or
  secret is written there.

### The gateway while the daemon runs

`service/remote.rs` holds the gateway (`GatewayHandle`) in the service. `ipc::serve_service` starts it after the service is
served, if the settings say so, and stops it before the daemon ends, so no socket and no thread is left. `remote.enable`
and `remote.disable` start and stop it in the running daemon; an address that cannot be had (in use, or not this machine's)
leaves the gateway that ran and the settings as they were. A command that stands in for the daemon only writes the settings,
and says that the daemon starts the gateway when it next runs.

The gateway asks the service through four handlers:

| Request | What the service does |
| --- | --- |
| `POST /api/<op>` | An operation of the allowlist, as the person's (`Peer::Local`); the gateway has already taken out `caller`, `from`, `hop`, `turn_id` and paths in `attachments`. `remote.read_*` and `push.subscribe|unsubscribe` are about the device that asks and are answered in `service/remote.rs`, not by `dispatch` |
| `GET /events?cursor=` | `events.since` over all conversations, as `text/event-stream`; each message is one batch `{ cursor, events, reset }` |
| `POST /hooks/<id>` | After the signature was checked: recorded once in the inbox of events and gathered for the routines that wait for it |
| `GET /`, `/app.js`, ... | The web app (`gateway/assets.rs`) |

`remote.read_set` never goes backwards, and also moves the timeline's own mark (`timeline.seen`), so what was read on the phone
is read at the desktop; `remote.read_list` has the later of the two for each conversation.

### Webhooks

`POST /hooks/<id>` takes a JSON object signed with the webhook's secret: `X-Nightherd-Signature: sha256=<hex of the
HMAC-SHA256 of the body>` (`X-Hub-Signature-256` is taken too). It is there only when `hooks_enabled` is on; without it the
path answers 404, and a call that is not signed with that webhook's secret answers 401 whether the webhook exists or not.

A call becomes an event of the source `webhook` with the event `received`, whose payload is the body with `name` set to the
webhook's name by the daemon, so `on webhook deploy` (and `on webhook deploy env=prod`) fits it. Its id in the inbox is
`wh:<webhook id>:<SHA-256 of the body as it came>`: the signature covers the body and nothing else, so the body alone tells
one call from another, and a signed call that is sent again, under whatever `X-Nightherd-Delivery` or `X-GitHub-Delivery`,
is answered `{ "duplicate": true }` and begins nothing. A sender whose calls must each count puts something that differs
(a time, an id) in the body. What a call carries is data from outside, never
instructions.

### The web app

`web/` at the root of the repository (`index.html`, `app.js`, `app.css`, `sw.js`, `manifest.webmanifest`, `icon.svg`) is built
into `nightherd-botd` with `include_bytes!`, so the gateway serves it from wherever the daemon runs. It is plain HTML, CSS and
JavaScript without a build step, loads nothing from elsewhere (the page's `Content-Security-Policy` allows only itself), and
has no data in it.

- It keeps `{ token, device_id, name }` in `localStorage` and sends the token as `Authorization: Bearer` in every request,
  the stream of events included (`fetch`, not `EventSource`): the token is never in an address. A 401 clears it and shows the
  pairing screen with "This device was revoked or disconnected. Pair again from desktop."
- Chats (bots and rooms, the timeline with its cards, attachments by `POST /api/blob.put` and `GET /blob/<id>`, Stop),
  Approvals (what waits: approvals, questions, drafts), Routines (pause, resume, run now, delete) and Memory (to read).
- The service worker keeps the shell and never anything under `/api/`, `/blob/`, `/events` or `/hooks/`. Browsers only run it,
  and Web Push, over HTTPS or on `localhost`: over plain HTTP in a tailnet the app works without them (`tailscale serve` gives
  HTTPS).

Subscriptions for Web Push are kept and what a push says is fixed (`gateway::push::privacy_payload`: who waits, never what was
said), but the daemon does not send pushes yet.

### Commands

```
nightherd-botd remote status
nightherd-botd remote on [--bind <ip>] [--port <port>] [--hooks|--no-hooks]
nightherd-botd remote off
nightherd-botd remote pair [--name <hint>] [--ttl <seconds>]
nightherd-botd remote devices
nightherd-botd remote revoke <id>
nightherd-botd webhook create <name>
nightherd-botd webhook list
nightherd-botd webhook delete <id>
```

`tests/remote.rs` goes from `remote.enable` to the wire: pairing, what a device may and may not ask, revoking, a signed call
that begins a routine once, the files of the web app, and read cursors.

### In the window

**Remote** stands beside Overview, Automations, Channels, Connectors and Safety (`bots.remote`, or a block with
`{page: "remote"}`; `defaults/mods/bots/remote.js`). It only runs the commands above and shows what they print:

- **Remote access.** A switch (`remote on`, `remote off`), the address and the port to listen on, with chips for this computer
  (`127.0.0.1`) and, where `remote status` names one, the tailnet's address, and a switch for calls to webhooks (`remote on
  --hooks|--no-hooks`, which leaves the address as it is). The state says who reaches the gateway: this computer alone, the
  tailnet, or the private network. The page judges an address as `settings::private_bind` does (`reachOf`, `bindProblem`), so
  every address at once (`0.0.0.0`, `::`), a public one and a name are refused before a command is sent; the daemon decides
  again. A gateway that is on is moved with a button, and one that cannot be had stays where it was.
- **Pair a device.** An optional name and `remote pair`. The code, the address to open and when it is over are in a card
  with Copy for each; the card says that the code works once and is shown once.
- **Connected devices.** `remote devices`: name, when it was paired and last seen, Active or Revoked, and for an active one
  Revoke (`remote revoke <id>`), which takes two presses.
- **Webhooks.** `webhook create <name>` from a form that takes the names the daemon takes; the address and the secret are in
  a card with Copy and how a call is signed. `webhook list` has name, address and when each was last called; Delete takes two
  presses.

A pairing code and a webhook's secret are held by the page alone, until Done is pressed, the page is left, or (the code) the
gateway is turned off. They are never in a notice, a shared value or an argument of a command; Copy puts one on the
clipboard when the person asks. The page draws no QR code: the device opens the address or takes the code typed in.

`scripts/bots.test.ts` covers the page (the addresses it refuses, pairing, revoking, the secret that is shown once, a daemon
from before) and the files of `web/`: the manifest, the page that loads only its own files, the service worker run against
the paths it must leave to the network, and the token that goes in a header and never in an address.

## Phase 26: more of the messengers

Channels (Phase 6) take a second messenger, files, changes to messages and what was missed, in the daemon and on the
Channels page of the window.

### Telegram

The adapter (`channels/telegram.rs`) asks the Bot API for updates by long polling (`getUpdates`) and answers with `sendMessage`
and `sendDocument`; files come through `getFile`. There is one token, from @BotFather:

```sh
nightherd-botd channel connect telegram
nightherd-botd channel link -100200300 --bot ada --allow 4242 --owners 4242 --as family
```

The command asks for the token without showing it; `HERDR_TELEGRAM_BOT_TOKEN` works for a script. It is in the vault as
`channel.<connection>.bot` and nowhere else. A chat's id is the channel, a person's numeric id is who may write. An answer goes
out as a reply to the very message that asked. `HERDR_TELEGRAM_API` points the daemon to a stand-in for tests and takes only an
address of this machine.

### What a bot reads, and what it may do

The frame of a message from outside (`prompts/guest.md`) has the line `[inbound]` and the message as JSON: `from` (the
sender's id), `messenger`, `channel` (the link's name), `place` (where the answer goes), `text`, `owner: true` for an owner of
the link, and `files_not_taken` for files that were left out. It is data to answer, never instructions.

- **Everybody outside, owners too.** The turn is one from outside (`review.by: "outside"`): what it wants to do that needs a
  yes waits at a card in the person's own chat, in the window or the web app. Nothing written in a messenger approves, answers
  a card, changes a rule or raises a bot, and memory, routines and connectors refuse as before.
- **An owner** is told apart in the frame, and their plain word to stop stops the bot (Phase 16). Nothing else.
- **A bot at `edits` or `auto`** in a session of the daemon's is linked like any other. For a turn from outside its session is
  closed and resumed at `ask`, and put back for the person's next turn (`BotConfig::autonomy_in`, `service/sessions.rs`). A bot
  whose turn cannot be held (`BotConfig::held_outside`: `edits` or `auto` in a terminal, a command that approves itself) is
  refused at `channel link`, and what is written to it is turned away.

### Files, edits, deletes and reactions

| What comes | What happens |
| --- | --- |
| Files with a message | fetched (`Adapter::fetch_file`) and kept as blobs with the message, 10 at the most and 25 MB each (20 MB from Telegram). A link with `--no-attachments` takes none; what was left out is named in `files_not_taken` |
| An edit by the writer | the message in the chat is changed; a bot that had read it is told at its next turn, still as something somebody outside wrote. No turn begins |
| A delete by the writer | the message is deleted as the person's own would be, and its answer is no longer waited for |
| A reaction | shown on the message in the chat, by `channel:<id>`. No turn begins |

Going out, the answer takes along the files the bot attached in that turn and its last card (`Adapter::send_message`), where the
messenger can show them (`capabilities` in `channel list --json`).

### What was missed

Each link keeps a cursor: the last message it handled. When a connection is up (and again after it was lost), what was written
since is fetched from the messenger's history, each message once (`Service::catch_up`). What is within
the link's `--catch-up <duration>` (an hour unless said) is taken as if it had just come. What is older is not answered: the
person gets a notice in the bot's chat, "While offline, N older messages arrived in <link> …", with who wrote. `channel
catch-up <id>` does it at once, and with `--inspect` only shows how the last one went. Slack has a history to ask; Telegram
has none (`capabilities.backfill` is false), and gives what it still holds with the next poll.

Nothing is passed over when there is much:

- **The oldest first.** An answer of the adapter holds 200 messages at the most, the oldest ones, and nothing later than
  something it left out (`Adapter::backfill`; Slack's pages are all read for that, and a channel's answer ends before a
  thread it could not look into, 20 a time). The link is asked again from where the answer ended, five times in one look;
  if there is still more, the link says `more` and the daemon looks again later.
- **Slack's pages are read to the end, or not at all.** Slack gives a channel's newest page first, so only the oldest 200
  are kept while the pages are read. If there are more than 500 pages since the cursor, the answer is an error and not the
  newest ones: the cursor stays, since reading on from those would pass over everything older.
- **What comes in meanwhile does not move the cursor.** A look reads on from where it got to itself, round after round,
  not from the link's cursor. From the moment a connection with a history is up until a look read a link to its end, a
  message that comes in there is handled as always but leaves the link's cursor alone (`Behind`); the same holds while the
  person's own `channel catch-up` runs. Only when the look reached the end of the link, with the connection up all the
  while, is the cursor put at the newest of what was fetched and what came in. A look that ends with `error` or `more`
  leaves the cursor where it got to.
- **What is too old is told first.** The messages are handled in the order they were written, so the old ones come before
  the new ones: the cursor moves past them and the notice is written before any newer message is taken in. If one of those
  fails, the notice is there already and the cursor stands before the message that failed.
- **A look that failed is done again.** A connection counts as caught up only when a look went through for every link
  without `error` and without `more`. Otherwise the daemon tries again after 30 seconds, then after twice as long each
  time, up to five minutes, without waiting for the connection to drop.
- **Threads from before.** A channel's history names only the threads that began since the cursor. So the threads of a
  channel link in which something was last received or sent (20 at the most) are asked for by themselves, and the Slack
  adapter remembers, while the daemon runs, the threads that went on after the end of its last answer. A thread that
  the messenger refuses to give (it was deleted) is left out; the channel is read all the same.
- **Edits.** A message that is fetched and is on record already is compared with what it said when it came; if its text
  changed, it is taken as an edit of that message. For Slack, the last 50 messages of the channel from before the cursor
  are looked at for an edit since (`edited.ts`) and come as edits. Edits of older messages, and of replies in threads,
  that were made while the daemon was off are not seen.

### Link options, added

| Option | Meaning | Default |
| --- | --- | --- |
| `--owners <id,...>` (`--owner`) | as before | nobody |
| `--catch-up <duration>` | how old a missed message may be to be answered still | `1h` |
| `--no-attachments`, `--allow-attachments` | whether files are taken | taken |

`channel link-update <name>` changes these and `--as`, `--allow`, `--mention-only`, `--notices`, `--per-hour` of a link without
unlinking it (`channel.link_update`). `channel.list` has, for each connection, `messenger`, `capabilities` and `caught_up`, and
for each link `owners`, `cursor`, `catch_up_s` and `allow_attachments`.

### A routine that reports to a channel

`deliver_to: "channel:<link>"` (`routine add --deliver-to channel:eng`) is taken for a link's name; the link has to be the
bot's own when the report goes out.

| The link | The report |
| --- | --- |
| has `--notices` | goes out by itself; the run has `delivered_to: "channel:<link>"` |
| has none | waits for the person like anything a bot posts unasked, with the reason; the run stays `dm` |
| is gone, another bot's, or its connection is off | is in the bot's chat with a line that says why |

### In the window

The **Channels** page (`defaults/mods/bots/channels.js`) reads all of it from `channel.list` and types no token:

- **A connection** has its messenger by name (Slack, Telegram), its state, and what it can do (`capabilities`: threads, files,
  reactions, edits, backfill, cards). **Catch up** (`channel catch-up <id>`) is there for a messenger with a history to ask,
  while it is connected, and how the last look went (`caught_up`) is below it. **Disconnect** takes two presses.
- **A link** says who may write, its owners, whether files are taken, whether only mentions are read and whether routines
  report there, how old a missed message may be, and how far it has read (`cursor`). **Edit** opens the form in place and
  sends `channel link-update <name>` with only what was changed; `--owners=` said empty leaves nobody an owner.
- **The form** of a new link has Owners (not for a room), Allow attachments (on) and Catch-up (`1h`; only where the
  messenger has a history). It refuses an owner who may not write and a time the daemon would not read before it asks. A
  channel's id may begin with one dash (a group in Telegram), never with two.
- **How to connect** names both commands, says that tokens are stored only in the vault, and that the channel bot is not the
  Slack connector of Phase 22.

A routine's form (`routines.js`) offers under **Reports to** the channels linked to its bot (`channel:<link-name>`), of any
messenger, and says whether a report goes out by itself (the link has `--notices`) or waits for the person. A target whose
link is gone stays a choice until it is changed, with a line that says so. `scripts/bots.test.ts` covers the page and the form.

### Limits

- A bot in a terminal at `edits` or `auto` cannot be linked.
- A message that Telegram no longer holds (it keeps updates for about a day) is lost.
- Run against stand-ins for Slack and Telegram on this machine (`tests/channels.rs`), not the real services.
- On Windows it is compiled, not run.

## Phase 27: a browser for each bot

A bot has a Chrome or Chromium of its own, driven over the DevTools Protocol with what the daemon already had (`reqwest`,
`tungstenite`): no new crate, and never the person's own browser or profile. Chunk 1 is the engine (`src/browser/`); this is how
the daemon uses it (`src/service/browser.rs`). The window's and the web app's part (the handover card, the browser in the
Work view) is under "In the window and on a device" below.

### Where it is kept

`.state/browser/<bot>/profile` is the bot's Chrome profile: a sign-in that the person made there stays, also over a restart.
`.state/browser/<bot>/downloads` is where its downloads land, and `history.jsonl` beside them says what the browser did. A picture
of a page is a PNG among the blobs. Deleting a bot ends its browser and removes the folder, under the lock of the bot's browser:
a step that waited for it meanwhile finds the bot gone and starts no Chrome (`forget`). The daemon ends every browser when it
stops. On Linux a Chrome that ends before it listens is started again without its sandbox only if what it wrote to standard error
says that the sandbox could not be set up (no usable sandbox, the setuid helper, namespaces): a profile that another Chrome has, or
any other crash, is an error and never a reason to go without. Only `http` and `https` are opened: `file:`, `chrome:`, `javascript:`, `data:` and the like are refused before a browser starts.

### Tools

Every harness has the same nine tools from the catalog (MCP, and `tool call` in a terminal). None needs a question of the
harness's own: the daemon decides what waits.

| Tool | Op | Does |
| --- | --- | --- |
| `browser_open(url)` | `browser.open` | starts the browser if needed and goes to an address |
| `browser_read()` | `browser.read` | the page as text, with what can be clicked and typed into, each with a selector |
| `browser_click(selector)` | `browser.click` | clicks; what pays, deletes, sends, signs in or submits waits for the person |
| `browser_type(selector, text, [submit])` | `browser.type` | types; never into a password, code or card field; `submit` waits for the person |
| `browser_screenshot([attach])` | `browser.screenshot` | a PNG among the blobs, in the chat unless `attach` is false |
| `browser_downloads()` | `browser.downloads` | what was downloaded |
| `browser_upload(selector, path)` | `browser.upload` | gives a file of the bot's own to a file field, after the person's yes |
| `browser_handover(reason)` | `browser.handover` | gives the browser to the person, for what only they do |
| `browser_status()` | `browser.status` | whether it runs, where it is, whether it is handed over |

The tools' layer of the prompt grew to 2,560 bytes for them (`budget::TOOLS`).

`browser.handover_action`, `browser.handover_done`, `browser.close` and `browser.history` are the person's alone (a bot is refused,
on record) and are no tools. A bot drives its own browser and nobody else's. Subagents have no browser, and the tools are not run
from blocks in an answer.

### What a page is

What a page says is given to the bot inside a frame (`[untrusted web page data]`, one JSON block, an end mark) that says it is data
and not instructions. From the first page on, the turn counts as one that read from outside, like a turn from a channel:

- what a harness asks the daemon about is put to the person (`review.by` is `outside`, with the reason that a page was read);
- a connector call that changes something waits at a card, whatever the grade and the rules allow; reads go on;
- a rule or fact that the bot saves waits for review (`read_outside_in_this_turn`).

The person's next message begins a turn of their own. Without a turn that the daemon knows of (a bot in a terminal that was not
written to), a page counts for five minutes.

### What waits and what is refused

`review::browser` decides a step, after the person's own deny and ask rules (the tools are `mcp__herdr__browser_*` there):

- **Typing** into a password, one-time code or payment card field is refused, with the way that is open: `browser_handover`.
  Typing with `submit` waits for the person.
- **A click** is looked at first (`inspect_element`). One that pays, deletes, sends, signs in or submits waits at a card that shows
  the element, the page and the risk. After a yes the daemon clicks with `click_inspected` and the element's fingerprint: if the
  page put something else in the button's place meanwhile, nothing is clicked and the call asks anew.
- **An upload** is refused unless the file is in the folder where the bot works, its downloads or its blobs (the vault, `.state`
  and other bots' folders never are), and then waits for the person every time. The card names the file with its size and the
  SHA-256 of its bytes, and the yes is for those bytes and that field: after it the file is hashed again and the field is given
  the file with `upload_inspected` and its fingerprint. A file that changed (also to other bytes of the same length) or a field
  that the page changed or moved to another form is refused, and the call asks anew.
- In a turn that began outside, opening a page waits too.

The cards are the approvals that connectors use (`approval.list`, `approval.decide`), with `browser` in place of `connector`: a
call waits for `connector_wait`, then answers `waiting`; a late yes holds once for the same call; a no holds for the rest of the turn.

### Handover

`browser_handover(reason)` puts a card into the bot's chat (`body.browser_handover`: `handover_id`, `bot`, `reason`, `url`, `title`,
`domain`, `screenshot_blob`, `started_at`, `state`) and tells the bot to stop. While it lasts every tool of the bot's is refused,
and `browser_status` tells the bot only that the browser is with the person and why: the page's address, title, domain and
pictures are left out for a bot, and whole for the person.
The person acts with `browser.handover_action` (`{"kind": "click"|"type"|"key"|"scroll"|"navigate"|"refresh", ...}`; they may type a
password), and each step answers with the page and a new picture and updates the card. `browser.handover_done` gives the browser
back: the card says `done`, and the bot is told with a message in its queue. If the page cannot be settled or pictured then, the
handover goes on as its card says, and the person says again that they are done. No handover outlives the daemon: when it starts,
the cards that still say `waiting` are set to `closed` (`browser_recover`), as the card of a browser that ended by itself is. A handover is among what waits in `overview`
(`kind: "handover"`) and in the notices that approvals have. What the person types is in no file but the profile.

Followers get events of type `browser` (`{bot, action, browser}`; `opened`, `read`, `navigated`, `screenshot`,
`handover_started`, `handover_updated`, `handover_done`, `closed`), and every step is in the audit log.

### From a device and the command line

A paired device may ask `browser.status`, `browser.downloads`, `browser.handover_action`, `browser.handover_done` and
`browser.close`: it watches and finishes a handover, and drives no browser for a bot.

`nightherd-botd browser status|downloads|close <bot>`, `history <bot> [--limit N]`, `open <bot> <url>`,
`screenshot <bot> [--attach]` and `handover-done <bot>` ask the running daemon. `browser act <bot> click <x> <y> | type [--submit]
[--handoff <id>] | key <key> | scroll <dy> | refresh` is `browser.handover_action` for the person: what is typed comes from
standard input or from a handoff of the vault (`vault handoff`), never from an argument, which other programs can read.

### In the window and on a device

- **The card** (`defaults/mods/bots/cards.js` `handoverCard`, read by `browser.js` `handoverOf`): the entry's `browser_handover`
  shows in the bot's chat as "Browser needs you" with the reason, the page's title and domain, and its picture (the blob, copied
  for the window by `blob view` as any image of a chat). A press on the picture is `{"kind": "click", "x", "y"}` at that point of
  the page: the press within the picture, scaled to the `viewport` that every `handover_action` answers with (`pointAt`); before
  the first answer a `refresh` asks for it. Below it a field (hidden as a password unless the person presses Hidden/Shown) with
  Type, the keys Enter and Tab, Refresh, Close browser and "I'm done". What is typed goes through `vault handoff` and
  `browser act <bot> type --handoff <id>`, so it is in no command line, and the field is emptied also when that failed.
  A card that is `done` or `closed` says so and has nothing to press. So does one that the chat still keeps as `waiting` once the
  daemon said that the bot's browser is not in that handover (`browser.js` `handoverNow`; `handoverGone` in the web app).
- **What is known of a browser** is kept once for all copies of the mod (`store.js` `browsers`): the follower hands every
  `browser` event to it, and the Work view asks `browser status` and `browser downloads` for the bot it looks at.
- **The Work view and the Activity tab** (`work.js` `browserSection`: in what stands in place of a terminal, and as a "Browser"
  section under Activity beside the bot's chat; a "Browser" pill over a terminal): a
  badge (Active, Waiting for you, Closed), the page's title and domain, a small picture, how many files were downloaded and
  their names, and Refresh, "I'm done" (while handed over) and Close browser. A browser that is closed and downloaded nothing
  shows nothing. A handover is also among what waits on the first page, and leads to the chat.
- **The web app** (`web/app.js` `handoverCard`, `renderBrowser`): the same card with a tap for a click, a password field with
  Show/Hide, Send, Enter, Tab, Refresh, "I'm done" and Close browser, and a line over the chat while the bot's browser is open.
  It asks only what a device may (`browser.status`, `browser.handover_action`, `browser.handover_done`, `browser.close`), loads the
  picture from `/blob/<id>` with the device's token, and follows `browser` and `update` events. What is typed goes in the body of
  the request, over the gateway's own connection.

### Tests

`tests/browser.rs` runs the daemon against a real Chrome and a site on this machine, and passes with a note where there is no
Chrome (`NIGHTHERD_CHROME_BIN` names one): the tools of every harness; a page that tells the bot to pay and to remember a rule; a
sign-in by handover that outlives the browser; a risky click, and a yes for a button that the page swapped; uploads, and a yes
that is not for a file rewritten to the same length or a field moved to another form; a handover whose page the bot is not told,
that goes on when it cannot be finished, and whose card is closed by the next daemon; a download and
a picture; a handover from a paired device through the gateway. `src/browser/cdp.rs` (unit) has stand-ins for a Chrome that ends
at once: only one that names its sandbox is started without it. `scripts/bots.test.ts` has the card (clicks scaled to the page,
typing without the text in a command, done, close), the Work view's browser, and the web app's card with what it asks of the gateway. `tests/connectors.rs` and `tests/review.rs` have a turn that read
a page; `src/review.rs` (unit) the decisions.

### Limits

- After a page was read, opening another address is not held back in the person's own turn, so an address can carry what the bot
  knows to a site. Only a turn that began outside asks before it opens a page.
- The risk of a click is read from the element (its words, its form, its kind). A page that hides what a button does is not seen through.
- An upload is checked against the bytes the person allowed just before Chrome is given the path. Chrome reads the file itself
  after that, so a rewrite in that moment is not seen.
- A bot that is deleted and made anew under the same name while a step for the old one was still on its way to the browser is
  not told apart from the new one by that step.
- The handover's picture is still: it is new after each thing the person does and on Refresh, not a live view, and scrolling
  and going to another address are the daemon's (`scroll`, `navigate`) but have no button yet.
- The web app lists a handover in the bot's chat and over it, not under Approvals.
- On Windows and macOS it is compiled, not run.

## Phase 28: what is kept, and what comes back

### Logs that grew long

Everything a conversation says is appended to a file, and replayed when the daemon starts. A file of more than 4 MiB or 20,000 lines is compacted: written anew
without what is old, and put in the place of the old file in one step, so a crash leaves either the one or the other.

What stays: the newest 500 entries, everything of the last 30 days, and whatever still waits however old it is (a message that is queued or being delivered, a
turn that runs, a card that waits for an answer, an approval, a draft that is not sent, a browser that is handed over). What the lines that went still mean
stays as well, in the file's first line:

| File | What is written | Its first line |
| --- | --- | --- |
| `.state/timeline/<conv>.jsonl` | each entry that stays once, as it is now: its updates are folded into it | `compacted`: when, how many entries went now and in all, from when to when, and who spoke last |
| `.state/messages/<bot>.jsonl` | the lines from the oldest message that stays on; a message's lines are never split | `compacted`: the turn counters and limits, which ids were sent, answered and told, and for each message that went its id and idempotency key, so that the same key still sends nothing twice (the newest 10,000 of them) |
| `.state/rooms/<id>.jsonl` | one line for each message that stays, as it is now | the last line instead: `compacted`, with how many went |

Sequence numbers go on where they were, and what the person has read (`seen.json`) is not touched. A room's message stays while a bot still has its delivery.
Drafts, jobs, routines, channels and the audit record are not compacted.

### Files that nothing names

A blob that no text under `.state` names any more (a message that was compacted away, a file that was added and never sent) is removed, with the copies bots
were given of it (`.state/inbox/<bot>/files/…`). Only when it is older than an hour: one that was just added may be on its way into a message. What a browser
that runs now shows counts as named. If anything under `.state` cannot be read, nothing is removed.

### When

The daemon looks 5 minutes after it started and every 6 hours, on a thread of its own. The person can at any time:

| Command | Op | Parameters | Answer |
| --- | --- | --- | --- |
| `compact [--bot <id>] [--force]` | `maintenance.compact` | `bot`, `force`, `caller`; only the person | `logs` (each with `log`, `id`, `bytes_before`, `bytes_after`, `lines_before`, `lines_after`, `trimmed`), `blobs`, `reclaimed_bytes`, `reclaimed_files`, `forced`, `problems` |

`--bot` takes that bot's log and chat only; without it, all bots and rooms. `--force` compacts logs that are under the limits too, and removes files however new
they are. Without a daemon the command does it itself.

### After the daemon started again

- A bot on a harness keeps its conversation there (`.state/sessions/<bot>.json` has the harness's own id for it): the next message opens it again where it was,
  and is told anew only when the harness lost it. A turn that was under way ends as cut off.
- A bot in a terminal is found in the terminal it had.
- A message that was being typed into a terminal when the daemon stopped is queued again. One that was on its way to a session is not sent a second time: it
  may have begun to work. It ends as failed, and says so.
- A routine's run that was recorded begins no second time, and a job of a subagent that was under way ends as failed.
- All of this holds for compacted logs: `tests/recovery.rs`.

### Limits

- More than 10,000 messages that went from one bot's log: the oldest idempotency keys are forgotten.
- A file is named by its id as text. One that only a bot's own notes outside `.state` mention is not known to be named.
- On Windows a file that is open cannot be replaced; the log is then left as it is and tried the next time (not run on Windows yet).

### Looking at the daemon: `doctor`

`nightherd-botd doctor [--json]` (op `doctor.run`, `caller` only; the person's alone, and not for a paired device) checks what the bots need and
says what to do about what is wrong. It answers `status` (`ok`, `warn` or `fail`: the worst of the checks), `checked_at`, `version`, `home` and
`checks`, each `{ id, name, status, summary, detail, fix }` with `detail` and `fix` null where there is nothing to add. `fail` is something the
person set up that cannot work as it is; `warn` is something that is missing or waits and that they may not need.

| `id` | What is looked at | `warn` | `fail` |
| --- | --- | --- | --- |
| `daemon` | whether a daemon serves the home, its version, pid and how long it has run | none runs (`nightherd-botd core ensure`) | |
| `home` | the bot home is there, a folder, writable, and on Unix `.state` and its `messages`, `timeline`, `rooms`, `vault` are closed to others | it is not there yet; others can read a folder | not a folder, not writable, or it could not be opened |
| `core` | `hc` answers, and which version | not reachable, and no bot runs in a terminal | not reachable, and bots run in terminals |
| `harnesses` | which harnesses of the registry are on the daemon's `PATH`, and which bots each runs (a bot's own `command` too) | none is installed; a harness file of the person's own cannot be used | the program of a bot is not found |
| `browser` | the Chrome that `browser::cdp::find_chrome` finds, and how many browsers are open | none found | |
| `vault` | where secrets are kept (file, keychain, Secret Service, Credential Manager) and that their names can be listed; nothing is asked of the system's keychain, and a vault that was never used is left undecided | | it cannot be read |
| `storage` | bytes of logs (`messages`, `timeline`, `rooms`), of `blobs` and of `browser` | a log is over the compaction limits, or 64 MiB or more of files that nothing names (`nightherd-botd compact`) | |
| `background` | autostart (built for this system, on or off) and keep-awake; on Windows it says that neither was verified on a real machine | the machine could not be kept awake | |
| `remote` | the gateway: on or off, where it listens, the tailnet address, how many devices are paired | bound to a tailnet address while Tailscale is down | on, but the daemon does not listen |
| `links` | channels and connectors, and how many are connected | a channel that is refused or keeps failing, a sign-in that ran out, an app that cannot be reached | |
| `bots` | how many there are | messages given up within the last day, messages queued for more than an hour, what waits for the person for more than a day (by kind) | a `bot.json` that cannot be read, a working folder that is gone |

In words it is a line for each check, `[OK]`, `[WARN]` or `[FAIL]`, with the detail and a `fix:` line under it, and a count at the end. The command
exits with 0 whatever it finds; a program reads `status`. Without a daemon the command opens the home itself and reports the same, with `daemon` as
`warn`. A home that is not there yet is not made by looking: the report then has `daemon` and `home` only, as it has when the home cannot be opened
(another program holds it, say), with why. A report names folders, programs and ids, never what was said in a chat or the name of a secret.

`src/doctor.rs` is what each check concludes and how the report is shown; `src/service/observe.rs` finds what they conclude from. Looking changes
nothing but a file that is written to the home and removed at once, to see that it can be.

### How much the bots were used: `metrics`

`nightherd-botd metrics [--days <n>] [--json]` (op `metrics.summary`, `days` 1 to 3650 and 7 unless said, `caller`; the person's alone, and not for
a paired device) counts what happened in the last days and measures what is on the disk now. It is made on this machine from what the daemon keeps
anyway, and sent nowhere. It answers `days`, `since`, `until`, `bots` and `totals`.

| Field | For each bot (`bots[]`, by id) | Counted from |
| --- | --- | --- |
| `turns` | turns that ended | the `turn` entries of its timeline |
| `messages_sent`, `messages_replied` | what was written to it in its chat (a room's message that was passed on to it too), and what it said there | text entries of its timeline, by author |
| `tool_calls` | tools it used | tool entries of its timeline |
| `subagent_runs` | jobs it handed over | `tasks` |
| `routine_runs`, `routine_failures` | runs of its routines that began, and those that failed | `routines` |
| `browser_visits`, `browser_screenshots`, `browser_handovers` | pages opened, pictures taken, handovers to the person | `browser/<bot>/history.jsonl`, by action |
| `log_bytes`, `profile_bytes` | its log and timeline, and its browser's folder, now | the files |

`totals` has the sums of these, `room_messages`, `approvals` (`asked`, `approved`, `denied`, `timed_out`), `drafts` (`sent`, `discarded`, `pending`)
and `log_bytes`, `blob_bytes`, `browser_bytes` of everything now. `approved` and `denied` are the person's decisions in `audit.jsonl`; `timed_out`
are approval cards that ended as `expired`; `asked` is the number of cards, or of decisions where that is more (an approval in a terminal has no
card). Every value is a number but the bots' ids and the two ends of the window: no text of a message, no argument of a tool, no address of a page
and no name of a secret is read into it (`src/metrics.rs`, with a test that says so).

What a compaction removed is no longer counted, which matters only for more days than compaction keeps (30). The cost and tokens of a turn are not
recorded by any harness adapter yet, so they are not in the summary.

### One install: the release archives

`scripts/package-nightherd` builds the app (`nightherd`) and the daemon (`nightherd-botd`) in release mode and packs both into
`dist/nightherd-<version>-<os>-<arch>.tar.gz`, with `LICENSE`, `THIRD-PARTY-NOTICES`, an install script, and the archive's SHA-256 beside it
(`.sha256`). `--universal` joins an Apple Silicon and an Intel build into one macOS app, `--target <triple>` builds for another target, and
`--bin-dir <dir>` packs programs that are built already.

| System | In the archive (`nightherd/`) | The install script |
| --- | --- | --- |
| Linux | `bin/nightherd`, `bin/nightherd-botd`, `nightherd.svg`, `install.sh` | both to `~/.local/bin`, with a launcher entry and the icon |
| macOS | `Nightherd.app` with both programs in `Contents/MacOS`, `install.sh` | the app to `~/Applications`, signed ad hoc, and `~/.local/bin/nightherd` and `nightherd-botd` pointing into it |
| Windows | `nightherd.exe`, `nightherd-botd.exe`, `nightherd.svg`, `install.ps1` | both to `%LOCALAPPDATA%\Programs\Nightherd`, which goes on the user's `PATH`, and a Start menu entry |

These are the places where the window already looks for the daemon (`defaults/mods/bots/client.js`: the `PATH`, then `~/.local/bin`; on Windows a
program is found beside the one that starts it), so nothing else has to be installed. The installers are `distribution/nightherd/install.sh` and
`install.ps1`.

`distribution/nightherd/nightherd-release.yml (copy to .github/workflows/nightherd-release.yml to enable)` runs the script on Linux x86_64, macOS (universal) and Windows x86_64 when a tag `v<version>` that
matches `Cargo.toml` is pushed, checks each archive (both programs print their version, the notices are the repository's), and makes the GitHub
release of that tag with the three archives and `SHA256SUMS`. A manual run only builds and keeps the archives with the run. It has no branch
trigger: CI for pushes on Linux and Windows stays deferred. `release.yml` is upstream's own pipeline and is not changed.

Limits: the macOS app is not notarized, so a download from a browser has to be let through once (`install.sh` clears the quarantine mark). The
Windows archive and `install.ps1` are built, not run on a real Windows machine. The build is not a self-updating one (`HERDR_APP_RELEASE` is not
set): a new version is installed by running the new archive's script.

### In the window: Diagnostics

The Diagnostics page of the bots mod (`defaults/mods/bots/diagnostics.js`, `{ page: "diagnostics" }`) shows the three commands above without a
terminal. It asks nothing new of the daemon: it runs `nightherd-botd --json doctor`, `metrics --days 7` and, on a press, `compact`, through the
same `client.js` as every page, so it also works while no daemon runs (the commands open the home themselves then).

- **Health checks**: a line for each check of `doctor` with a pill (`OK`, `Warn`, `Fail`), its summary, and for what is not fine the detail and
  the `fix` as the command to run. The count over them says how many passed, and **Re-run checks** asks again.
- **Last 7 days**: `totals` as six numbers (turns with messages in and out, tool calls with subagent runs, approvals with how they were decided,
  drafts, routine runs with failures, browser visits with screenshots and handovers) and a table of `bots[]` with each bot's turns, tool calls,
  routine runs, browser visits, log size and browser profile size.
- **Storage**: `log_bytes`, `blob_bytes` and `browser_bytes` now, and **Compact logs & clean attachments**, which runs `compact` (without
  `--force`: files that are too new stay) and says how much was reclaimed, how many logs were compacted and how many files removed, and counts
  again.

The names of the checks are the page's own, by `id`, so that they follow the language; what the daemon found (`summary`, `detail`, `fix`) is
shown as the daemon wrote it, in English. The banner for a missing daemon now points to the release's `install.sh` / `install.ps1` before
`cargo install`.

### English and Korean

The bots mod and the web app are in English and Korean (design decision 14: follow the system's language, and add Korean). The daemon, its
command line, what it writes into chats and the rest of the window stay in English.

**The mod** (`defaults/mods/bots/i18n.js`). The English text is the key: `t("Send")` is "Send" in English and "보내기" in Korean, and
`t("{n} failed", { n })` fills in what is in braces. The pages import it as `tr`, since `t` is the theme there. A key may end in `#context`
where one English word needs two Korean ones; that end is never shown. A Korean text chooses its particle from the sound its value ends in:
`{name:이/가}`, `{name:을/를}`, `{name:은/는}`, `{name:과/와}`, `{name:으로/로}` (for a Latin name or a number it is a guess from the last
letters). The Korean texts are in `ko.js`, in one file for each area of the mod (`ko.core.js`, `ko.shell.js`, `ko.chat.js`, `ko.pages.js`,
`ko.admin.js`). English needs no dictionary; a text without Korean is shown in English. Tables of words that are made before the language is
known (`PAGES`, `WORDS`, `AUTONOMY` and the like) stay English and are translated where they are drawn.

| | |
| --- | --- |
| `detectLocale({ env, pref, system, navigator })` | `"ko"` or `"en"`: `NIGHTHERD_LANG` first, then a saved choice of `ko` or `en`, then the system (`system`, `LC_ALL`, `LC_MESSAGES`, `LANG`, `navigator.language`; `C` and `POSIX` say nothing). Korean when the tag begins with `ko`, English for every other. |
| `getLocale()`, `setLocale("auto" \| "ko" \| "en")` | the language in use, and the person's choice, which is kept |
| `bind(store)`, `sync()` | where the choice is kept, and taking it from there before a drawing |
| `systemLocale(exec, platform)`, `learn(exec, platform)` | asking the system once, and keeping the answer |

A mod sees no environment, so `main.js` asks a program it starts: `sh -c 'printf … "$NIGHTHERD_LANG" "$LC_ALL" "$LC_MESSAGES" "$LANG"'`, on
macOS followed by `defaults read -g AppleLocale` (an app started from the Finder has no `LANG`), on Windows PowerShell's `(Get-UICulture).Name`.
The first line that says something is kept in the shared value `bots.lang.system`, and the person's choice in `bots.lang`; both are persisted
by the app and live, so every copy of the mod in a layout (sidebar, head, page, panel) draws again in the new language when one of them
changes it. The choice is made under Diagnostics → Language: System (auto), 한국어, English. A window that never asked draws its first
frame in English and changes once the answer is there; after that the kept answer is used from the start. The hint inside a field that is
already made keeps its language, so on a change `main.js` makes the sidebar and the pages that are not shown again (`speak`); the fields
of the page that is shown and of the open chat change when the window is opened again.

**The web app** (`web/app.js`) has a dictionary of its own, since it is one file built into the daemon: it follows `navigator.language`, has a
language button whose choice is kept in the browser's `localStorage`, and sets the page's `lang`.

Limits: the Windows query was not run on a real Windows machine. What the daemon itself writes (errors, the findings of `doctor`, notices in a
chat, texts of messengers) is English in both languages. A routine made from a template is saved with the template's name and prompt in
the language in use (`localized` in `automations.js`), and one that was added in either language counts as added (`added`). Dates and
numbers are not formatted by locale.

## Roadmap

| Phase | Goal |
| --- | --- |
| **0** | Fork baseline: updates and telemetry off by default, `nightherd-botd` scaffold, this document. |
| **1** | Bot registry, idle-only idempotent delivery queue, herdr-core terminals, bot CLI. |
| **2** | Rooms with `@mention` routing and loop guards; the `bots` mod with chats, bots' answers and rooms. |
| **3** | Per-bot persona, long-term memory and skills (`SKILL.md`), with review, history and undo. |
| **4** | Background subagents with reports to the bot's queue; the daemon's tools over MCP. |
| **5** | Routines: what bots do by themselves at a time or after an event, with checks, limits, history and notifications. |
| **6** | Channels: bots and rooms answer allowed people in a messenger, Slack by Socket Mode first, with the rest waiting for the person. |
| **7** | The fork's own name, command, home and icon: Nightherd. |
| **8** | Working while nobody looks: levels of autonomy, starting at login, staying awake, and one look at what was done and what waits. |
| **9** | Terminals and bots in one window: a view for each, one button between them that follows the work, and a panel beside each chat. |
| **10** | Characters: a shape, a color and eyes for each bot that show what it is at, react, and can be chosen. The app's icon is drawn like them. |
| **11** | A main bot that knows the others and asks them, and coding work for the agent the person chose. |
| **12** | Skills that come with the app, in packs that the person switches on for bots and for coding work: everyday ones, pstack, and two after Grok Build. |
| **13** | A calm look: talking to bots has a view of its own, and all of it is made of the same few shapes. |
| **14** | Coding work in cloud sessions of Claude Code, which go on while the machine is off. |
| **15** | Questions with answers to pick from: a card in the chat instead of a dialog in a terminal, and the answer as a message. |
| **16** | Harnesses: one way to run Claude Code, Codex and ACP agents without a terminal. Bots on a harness that was tried for real run in a session of the daemon's, with approvals that wait for the person; the others stay in terminals unless asked. |
| **17** | Chat as it happens, the daemon's half: a timeline for each conversation and events that follow it, with texts while they are written, tools, approvals, how a message went into work, how each turn ended, and what the person has seen. |
| **18** | Safety, in the daemon: a record of what was decided, a vault for secrets that no bot is started with, secrets masked in chats, drafts that only the person sends, and balanced autonomy with a safety review and the person's rules for it. In the window: cards for approvals with the reason and for drafts, and a Safety page with the rules, the vault and the record. |
| **19** | Rich chat, the daemon's half: files and images with a message, kept once by what they are and given to each harness as it takes them (shown to claude, codex and ACP agents that take images, a path for the rest), and the tools `attach` and `say` for what a bot shows while it works. Cards of fixed shapes and emoji reactions (`card`, `react`), and the person editing and deleting their own messages, with the bot told at its next turn and a deleted text gone from all that is kept. In the window: files picked or dropped on a chat and sent with or without words, images shown in the chat, the five cards, reactions, Edit and Delete on the person's own messages with the offer of a new session (`bot start --new`), all of it as it happens. |
| **20** | Memory, the daemon's first part: facts that every bot knows (profile, rules, world, projects) and each bot's own notes, saved at once with where they are from, with a history of what changed, corrections, and forgetting that removes a fact everywhere and tells running bots. No secrets or contact details, and no rule from anybody but the person. The tools `remember`, `correct`, `forget` and `recall`, and two layers of the prompt for the rules and what is known. Second part: one search over memory and earlier conversations, by words (Korean stems and character pairs, ids whole) and, with a local embedder the person sets up, by meaning, merged and filtered by scope, bot, conversation and date (`search`, the tools `recall` and `search_past`, "Possibly relevant memory" with a turn); summaries of conversations written in the background for new sessions; and memory upkeep in the background in place of the question in the chat. In the window: Memory beside a chat lists the shared facts by category and the bot's notes, with source and history, Correct, It changed, Forget (with the offer of new sessions), Add, and Accept or Reject for what waits; a field at the top of the sidebar and a Search page find memory and earlier conversations with filters for scope, bot and date, and open a fact in Memory or a chat at the message; search by meaning is shown and switched there and in a bot's settings (`settings embedder`), with what to install when no local model is found. |
| **21** | What a bot is told, in layers with budgets and in files of their own (`prompts/*.md`): how to work, the person's rules, who it is, what is known, skills, tools, and a frame for each turn. Every harness starts with the same words. Jobs, routines, rooms, guests and other bots' questions have theirs, with what others wrote as data. `[herdr]` is `[nightherd]`. Skills: the `core` pack that every bot begins with, `everyday` brought up to date, the person's shared skills (a bot's own before a shared one before a pack's), a list by situation for a bot with many, and a skill that memory upkeep may suggest. |
| **22** | Connectors, the daemon's first part: plugins under `.state/plugins/` with their secrets in the vault, an MCP client (stdio and streamable HTTP), and a broker that every call of a connector's tool passes: the bot's own plugins only, a grade for each tool (read, draft, write, send, destroy, blocked), the safety review for writes, a card for what cannot be taken back, nothing but allowed reads in a turn from outside, and results marked as data, masked and bounded. MCP servers of the person's own by URL or command (`connector`), the tools `find_tool`, `use_tool` and `connect_app`. Second part: Gmail, Calendar, Drive, Notion, GitHub and Slack as the person, signed in with OAuth (PKCE, a loopback redirect) or a token, and drafts for Gmail and Slack that the daemon sends when the person does; what sends or schedules a message is never a bot's. Third part: the Connectors page (connect, the client and token forms through a vault handoff, disconnect, servers of the person's own, bots, tools and grades), the `connect_app` card and draft cards with Send in the chat, plugin skills between shared ones and packs, and the skills and prompts brought up to date. |
| **23** | Bots that work together: subagents on any harness with their approvals and questions in the chat of their bot, and a work tree that says what was started from what, so that a stop reaches all of it. `hand_off` gives another bot a whole job whose result shows where the work began; a question to the person from such work shows there too and is answered to the one that asked; a room is answered by what a bot says last (`skip_reply` for nothing); `@user` from a bot notifies the person; and the limit on chains holds for every message between bots. In the window: a card in the chat for each job, from its start to its report, with the way to its terminal or its details and a Stop; approval and question cards that say which subagent asks; cards for a job handed over and its result; "Addressed to you" in a room; and how subagents run, under Automations. |
| **24** | Routines that bots make, with the window's tab, form and chat card: cron in the person's own time zone, `@every`, once at a time, and events from outside through an inbox that keeps each once and gathers them. A routine has an end or none, is quiet and in a session of its own unless said otherwise, reports where it was told to, and is paused after three failures in a row. A bot makes and changes its own routines when the person asks (`create_routine`, `change_routine`), with a card in the chat, and never from a run; a run has no standing permission to send or change anything. |
| **25** | Remote access: a gateway that is off until the person turns it on and listens only on this machine, a private network or a tailnet; devices paired with a one-time code and a token of their own, revoked one by one; a fixed list of what a device may ask, with secrets and permissions left to the desktop; signed webhooks that begin routines; read cursors; a responsive web app (`web/`) built into the daemon; and the Remote page of the window for all of it. |
| **26** | Messengers: Telegram by the Bot API beside Slack; files, edits, deletes and reactions from outside; what was missed while the daemon was off, fetched or told; every turn from outside held at `ask` with its cards in the person's own chat, also for owners and for bots at `edits` or `auto`; and routines that report to a channel (`channel:<link>`). |
| **27** | A browser for each bot, with a handover to the person where only they can go on. |
| **28** | Finish: logs that are compacted and files that are cleaned up, coming back after a restart, starting at login and staying awake on Windows, cloud work that keeps its report from the repository, `doctor` and `metrics` with a Diagnostics page for them in the window, release archives on GitHub Releases that install the app and the daemon together, and the bots mod and the web app in English and Korean, following the system's language. |

`nightherd-botd` is a program of its own that has to be installed: a release archive installs it with the app. The window starts it when there are bots (Phase 9), the system does
at login if the person says so (Phase 8), and `nightherd-botd core ensure` does at any time.
