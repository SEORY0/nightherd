//! Commands: each builds one request, sends it to the daemon (or runs it here
//! when no daemon does), and prints the answer.

use serde_json::{Map, Value, json};
use std::cell::Cell;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use herdr_bot_daemon::core::hc::{HcCli, run_args};
use herdr_bot_daemon::service::{ServiceError, ServiceOptions};
use herdr_bot_daemon::shell::quoted;
use herdr_bot_daemon::store::new_message_id;
use herdr_bot_daemon::{BotHome, Request, Response, Service, VERSION, autostart, daemon, ipc, replies, time};

mod approvals;
mod background;
mod browser;
mod chat;
mod choices;
mod connectors;
mod knowledge;
mod harness;
mod library;
mod mcp;
mod memory;
mod observe;
mod remote;
mod channels;
mod routines;
mod safety;
mod tasks;
mod tools;

const HELP: &str = "\
nightherd-botd: persistent bot daemon for the Nightherd app fork.

Usage: nightherd-botd [--home <dir>] [--hc <file>] <command> [--json]

Daemon
  serve                     listen on the local control endpoint and deliver messages
  status                    ask a running daemon for status
  core ensure               run `nightherd-botd serve` in a kept herdr-core terminal,
                            unless it is up; `autostart on` has it run at login
      [--restart]           replace a running one, e.g. after an update
      [--print]             only print the hc command
  core status               whether herdr-core can be reached
  version                   print the daemon version

Bots
  bot create <id> [options] [-- <program> <args>...]
      --name <name>         shown name (default: the id)
      --harness <name>      claude (default), codex, another one of `harness list`,
                            or any name with a program after --
      --driver <how>        structured: the daemon talks to the harness by its own
                            protocol, without a terminal; acp: the same by the Agent
                            Client Protocol, also for a program after --; terminal:
                            it is typed to in a herdr-core terminal. Default:
                            structured where the harness is verified for it and has
                            no program of your own, else terminal. Only you set it
      --model <model>       for claude and codex
      --autonomy <how>      balanced (default): it changes files where it works,
                            a safety review looks at what else it wants to do
                            (see review), and deleting, sending and buying wait
                            for you. In a terminal its program asks by itself as
                            with ask, and only the daemon's tools are reviewed;
                            ask: it asks as claude or codex does by itself;
                            edits: its harness lets it change files where it
                            works, and asks for the rest; auto: claude's or
                            codex's own reviewer decides what you have to see.
                            From its next start on.
      --cwd <dir>           where it works (default: the bot's own directory)
      --label <key=value>   extra terminal label (repeatable)
      --memory-updates <how>
                            auto (default): it saves what is worth remembering
                            at once; review: each fact waits for you, and it
                            corrects and forgets nothing itself; off: it saves
                            nothing
      --reflect-every <n>   after so many turns that you began, the daemon looks
                            back at them in the background and saves what is
                            worth remembering, without a word in the chat
                            (default 20; 0: never)
      --about <text>        what it is for, in a line: for lists and the main bot
      --color <color>       teal, or #rrggbb: what it is shown in
      --shape <shape>       circle, drop, star...: what it looks like in the app
      --packs <pack,...>    skills of the app that it has beside its own: see
                            library. Default: core, which every bot begins with.
                            What you name here is all it has, so name core too
                            to keep it
      --reply-tools         a bot in a terminal whose program has no tools of the
                            daemon may call the harmless ones from blocks in its
                            answers. Off unless you say so; --no-reply-tools ends it
  bot update <id> [the same options]
                            an empty --model, --cwd, --about, --color, --shape or
                            --packs clears it (--packs= also switches core off),
                            --label key= removes one,
                            --no-command goes back to the harness's own program
  bot list
  bot show <id>
  bot status <id>           its session: idle, working, blocked, error or none; or
                            its terminal: working, blocked, done, idle, error or
                            unknown, and whether its program reported that, the
                            daemon followed it (tracked), or took it from a still
                            screen (inferred)
  bot context <id>          what it is told before anything else: how to work, the
                            person's rules, who it is, what is known, skills, tools
  bot start <id>            open its session or start its terminal if it has none
      [--restart]           end the running one first
      [--new]               end the running one, and begin a new conversation in
                            place of going on with the last: it is told what the
                            chat has, so nothing of what you deleted. Only you
  bot stop <id>             stop all of its work, for good: its turn, its subagents,
                            the runs of its routines, what waits for it, and what
                            it handed to other bots. Says what it could not confirm
  bot interrupt <id>        stop only what it is at now; what waits comes next
  bot delete <id>           remove its directory, queue and history
      [--kill]              end its terminal too

Messages
  send <bot> [<text>]       queue a message; it is typed once the bot is idle or done.
                            Yours goes to a bot at work at once: into its work where
                            its harness takes that, and else its work is stopped
                            for it. One too long to type goes to a terminal as a file
      --attach <path|blob>  a file or an image to go with it, or the id of a blob;
                            more than once for several, and then the text can be
                            left out. A harness that takes images in a message
                            is shown the image; any other is told where the file is.
                            <blob>:<name> gives a blob the name it has in this
                            message, when it was kept before under another
      --keep-secret         send it although it looks like it has a password or a
                            token in it. Without this such a message is not sent
                            (code secret_found): keep the secret in the vault
  dm <to> <text> --from <bot>
                            the same, from one bot to another
      --ask                 the answer comes back to that bot as a message
      --hand-off            the other bot takes the whole job: it does it in its
                            own chat, and what comes of it is shown to the person
                            in the conversation the work began in
      --client-id <key>     sending the same key again returns the first message
      --now                 try to deliver at once
                            (text - reads standard input)
  blob add <path> [--name <name>]
                            keep a copy of a file for a chat, by what is in it: the
                            same file twice is one blob. Prints its id (b-<sha256>),
                            name, kind and size. At most 25 MB, and only a file
  blob get <id>             what is known of a blob, and where its bytes are
  blob view <id> --app-home <dir>
                            put a copy of an image where a window of the app shows
                            it from, and print that path from the app's home:
                            data/bots-images/<sha256>.<ending>. PNG, JPEG, GIF
                            and WebP of at most 16 MB
  blob open <id> --app-home <dir> [--name <name>]
                            put a copy of a file under its own name (or <name>)
                            into a folder of its own in the app's home, and print
                            open or reveal, and that path from the app's home:
                            data/bots-files/<sha256>/<name>. open for kinds that
                            are safe to open (images, PDF, text, Markdown, CSV,
                            JSON, sound and video); anything else is only to be
                            shown in its folder
  queue list [--bot <id>] [--all]
                            undelivered messages; --all: delivered ones too
  queue flush [--bot <id>]  try to deliver now, without waiting out a backoff
  history <bot> [--limit <n>] [--before <seq>]
                            every message, delivery step and answer, oldest first
  reply <bot> <text>        record what a bot answered (text - reads standard input);
                            claude and codex do it by themselves. --answers <id>:
                            to the message with [nightherd message <id>] at its end
  reply <text>              run by a bot itself: the answer of its present turn.
                            In a session it takes the place of its last words
      [--bot <id>]          for you, in place of that bot

Tools: what a bot can do with the daemon, the same as by `mcp`
  tool list                 each tool with what it takes ([optional])
  tool <name> [--json '<arguments>' | <argument>=<value>...]
                            run one as the bot that calls. The arguments are one
                            JSON object (- reads standard input), or words; text
                            stays text, anything else is JSON
      [--bot <id>]          for you, in place of that bot
  mcp <bot>                 the same tools for a harness that speaks MCP, on
                            standard input and output
      [--reply]             with `reply` among them, for a harness in a terminal
                            that nothing reports the answers of
  hook claude|codex <bot>   what they run for that, with their own JSON

Rooms
  room create <id> [options]
                            several bots and you in one conversation
      --name <name>         shown name (default: the id)
      --member <bot>        who is in it (repeatable, or a,b)
      --default-host <bot>  gets your messages that mention nobody
      --max-hops <n>        how long bots may keep answering bots (default 3)
      --max-replies <n>     replies one turn may ask of bots (default 5)
  room update <id> [the same options but --member]
                            an empty --default-host clears it
  room list
  room show <id>
  room delete <id>          remove it with its history; its bots stay
  room join <room> <bot>    (or add-member)
  room leave <room> <bot>   (or remove-member)
  room stop <room> <bot>    take back what the room still has queued for the bot
      [--interrupt]         and stop the turn a message of the room began in it
  room send <room> [<text>] record a message and queue it for every member it
                            mentions: @<bot>, @everyone; @user is you
      --attach <path|blob>  as for send, for a message of yours
      --from <bot>          a member speaks (default: user)
      --hop <n>             how many bots answered bots before this (default 0)
      --turn-id <id>        the turn this belongs to (default: a new one, or for a
                            bot the one it was last sent)
      --client-id <key>     sending the same key again returns the first message
      --keep-secret         as for send, for a message of yours
                            (text - reads standard input)
  room history <room> [--limit <n>] [--before <seq>]
                            messages with each delivery's state, oldest first

%MORE%--json prints one JSON object with \"ok\"; on failure also \"error\" and \"code\".
Exit codes: 0 done, 1 failed, 2 wrong usage.

Without a daemon, commands work on the files directly, and only `send --now`
and `queue flush` deliver.

Home: --home, else $HERDR_BOT_HOME, else $HERDR_APP_HOME/bots, else
~/.config/nightherd/bots. herdr-core: --hc, else $HERDR_BOT_HC, else found
like the desktop app does.
";

enum Failure {
    Usage(String),
    /// A code for programs, and what to tell a person.
    Failed(String, String),
}

fn service_failure(error: impl Into<ServiceError>) -> Failure {
    let error = error.into();
    Failure::Failed(error.code.into(), error.message)
}

type Result<T> = std::result::Result<T, Failure>;

fn usage<T>(message: impl Into<String>) -> Result<T> {
    Err(Failure::Usage(message.into()))
}

fn failed(code: &str, error: impl ToString) -> Failure {
    Failure::Failed(code.into(), error.to_string())
}

/// Runs one command and returns the exit code.
pub fn main(args: Vec<String>) -> i32 {
    // Known early: a usage error is JSON too when asked for.
    let json = args.iter().take_while(|a| *a != "--").any(|a| a == "--json");
    let (code, error, exit) = match run(args) {
        Ok(()) => return 0,
        Err(Failure::Usage(error)) => ("usage".to_owned(), error, 2),
        Err(Failure::Failed(code, error)) => (code, error, 1),
    };
    if json {
        out(&format!("{:#}", json!(Response::err(&code, error))));
    } else if exit == 2 {
        eprintln!("nightherd-botd: {error}\n\nSee nightherd-botd --help.");
    } else {
        eprintln!("nightherd-botd: {error}");
    }
    exit
}

/// Prints a line; a reader that went away is no reason to panic.
fn out(text: &str) {
    let _ = writeln!(std::io::stdout(), "{}", text.trim_end());
}

struct Context {
    home: BotHome,
    hc: Option<PathBuf>,
    json: bool,
    /// Whether the last request ran here because no daemon does.
    direct: Cell<bool>,
}

impl Context {
    fn core(&self) -> HcCli {
        match &self.hc {
            Some(hc) => HcCli::new(Some(hc.clone())),
            None => HcCli::from_env(),
        }
    }

    /// The daemon's answer, or without one this process's own. The store's lock
    /// decides: whoever is refused it asks the other again.
    ///
    /// A command run inside a bot's session asks at that session's endpoint,
    /// where it counts as the bot's. Every request says where it was sent
    /// from, which can only make the caller a bot, never the person.
    fn ask(&self, request: &Request) -> Result<Value> {
        let request = &match request.params.contains_key("caller") {
            true => request.clone(),
            false => by_caller(request.clone()),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut session = std::env::var(ipc::ENDPOINT_VARIABLE).ok().filter(|address| !address.is_empty());
        let response = loop {
            if let Some(address) = &session {
                match ipc::call_session(address, request) {
                    Ok(response) => break response,
                    // The session is over. The daemon then knows by `caller` that this is not the person.
                    Err(e) if ipc::nobody_listens(&e) => session = None,
                    Err(e) => return Err(failed("daemon", format!("the daemon did not answer: {e}"))),
                }
            }
            match ipc::call(&self.home, request) {
                Ok(response) => break response,
                Err(e) if ipc::nobody_listens(&e) => {}
                Err(e) => return Err(failed("daemon", format!("the daemon did not answer: {e}"))),
            }
            let options = ServiceOptions {
                lock_wait: Duration::from_millis(100),
                // A session lives in the daemon: a command by itself only queues for one.
                sessions: false,
                vault: herdr_bot_daemon::vault::Choice::Auto,
                ..Default::default()
            };
            match Service::open(&self.home, Arc::new(self.core()), options) {
                Ok(service) => {
                    self.direct.set(true);
                    break service.handle(request);
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::ResourceBusy
                        && Instant::now() < deadline => {}
                Err(e) => return Err(service_failure(e)),
            }
        };
        body(response)
    }

    /// Prints the answer as JSON, or in words.
    fn show(&self, request: &Request, words: impl FnOnce(&Value) -> String) -> Result<()> {
        let body = self.ask(request)?;
        self.print(body, words);
        Ok(())
    }

    fn print(&self, body: Value, words: impl FnOnce(&Value) -> String) {
        if self.json {
            out(&format!("{:#}", json!(Response::ok(body))));
        } else {
            out(&words(&body));
        }
    }
}

fn body(response: Response) -> Result<Value> {
    if response.ok {
        let mut body = response.body;
        // An answer may have a `code` of its own (a pairing code). Read from the
        // daemon it is taken for the word of an error, so it is put back.
        if let (Some(code), Some(fields)) = (response.code, body.as_object_mut()) {
            fields.insert("code".to_owned(), Value::String(code));
        }
        return Ok(body);
    }
    Err(Failure::Failed(
        response.code.unwrap_or_else(|| "failed".into()),
        response.error.unwrap_or_else(|| "the request failed".into()),
    ))
}

/// A command's arguments, split by what the command takes.
#[derive(Debug, Default)]
struct Args {
    positional: Vec<String>,
    values: Vec<(String, String)>,
    switches: Vec<String>,
    /// After `--`.
    rest: Option<Vec<String>>,
}

impl Args {
    fn parse(args: Vec<String>, values: &[&str], switches: &[&str]) -> Result<Self> {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                parsed.rest = Some(args.collect());
                break;
            }
            let Some(flag) = arg.strip_prefix("--") else {
                parsed.positional.push(arg);
                continue;
            };
            let (name, inline) = match flag.split_once('=') {
                Some((name, value)) => (name, Some(value.to_owned())),
                None => (flag, None),
            };
            if values.contains(&name) {
                let Some(value) = inline.or_else(|| args.next()) else {
                    return usage(format!("--{name} needs a value"));
                };
                parsed.values.push((name.to_owned(), value));
            } else if inline.is_none() && (switches.contains(&name) || name == "json") {
                parsed.switches.push(name.to_owned());
            } else {
                return usage(format!("unknown option {arg:?}"));
            }
        }
        Ok(parsed)
    }

    fn exactly<const N: usize>(&self, names: [&str; N]) -> Result<[String; N]> {
        <[String; N]>::try_from(self.positional.clone()).or_else(|given| {
            usage(match names.get(given.len()) {
                Some(missing) => format!("missing <{missing}>"),
                None => format!("unexpected argument {:?}", given[N]),
            })
        })
    }

    fn no_rest(&self) -> Result<()> {
        match &self.rest {
            Some(_) => usage("nothing can follow -- here"),
            None => Ok(()),
        }
    }

    fn value(&self, name: &str) -> Option<&str> {
        let mut values = self.values.iter().rev();
        values.find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    fn switch(&self, name: &str) -> bool {
        self.switches.iter().any(|s| s == name)
    }
}

fn run(mut args: Vec<String>) -> Result<()> {
    let (mut home, mut hc, mut json) = (None, None, false);
    loop {
        let place = match args.first().map(String::as_str) {
            Some("--home") => &mut home,
            Some("--hc") => &mut hc,
            Some("--json") => {
                args.remove(0);
                json = true;
                continue;
            }
            _ => break,
        };
        if args.len() < 2 {
            return usage(format!("{} needs a value", args[0]));
        }
        *place = Some(PathBuf::from(args.remove(1)));
        args.remove(0);
    }
    let command = if args.is_empty() { "help".into() } else { args.remove(0) };
    let asks_help = |a: &String| a == "--help" || a == "-h";
    if ["help", "--help", "-h"].contains(&command.as_str())
        || args.iter().take_while(|a| *a != "--").any(asks_help)
    {
        out(&HELP.replace(
            "%MORE%",
            &format!(
                "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
                chat::HELP,
                choices::HELP,
                approvals::HELP,
                safety::HELP,
                connectors::HELP,
                knowledge::HELP,
                memory::HELP,
                library::HELP,
                harness::HELP,
                tasks::HELP,
                routines::HELP,
                channels::HELP,
                remote::HELP,
                browser::HELP,
                background::HELP,
                observe::HELP
            ),
        ));
        return Ok(());
    }
    if ["version", "--version", "-V"].contains(&command.as_str()) {
        let args = Args::parse(args, &[], &[])?;
        args.exactly([])?;
        if json || args.switch("json") {
            out(&format!("{:#}", json!(Response::ok(json!({ "version": VERSION })))));
        } else {
            out(&format!("nightherd-botd {VERSION}"));
        }
        return Ok(());
    }
    let home = match home {
        Some(root) => BotHome::at(&root),
        None => BotHome::resolve(),
    };
    let mut context = Context {
        home: home.map_err(|e| failed("home", e))?,
        hc,
        json,
        direct: Cell::new(false),
    };
    let group = [
        "bot",
        "choice",
        "approval",
        "queue",
        "room",
        "core",
        "soul",
        "memory",
        "know",
        "summary",
        "skill",
        "change",
        "library",
        "harness",
        "task",
        "routine",
        "trigger",
        "channel",
        "vault",
        "connector",
        "draft",
        "blob",
        "message",
        "review",
        "settings",
        "autostart",
        "remote",
        "webhook",
        "browser",
    ]
    .contains(&command.as_str());
    let action = if group && !args.is_empty() {
        args.remove(0)
    } else {
        String::new()
    };
    let context = &mut context;
    match (command.as_str(), action.as_str()) {
        ("serve", _) => serve(context, args),
        ("status", _) => status(context, args),
        ("core", "ensure") => core_ensure(context, args),
        ("core", "status") => core_status(context, args),
        ("bot", "create") => bot_write(context, args, "bot.create"),
        ("bot", "update") => bot_write(context, args, "bot.update"),
        ("bot", "list") => bot_list(context, args),
        ("bot", "show") => bot_show(context, args),
        ("bot", "context") => bot_context(context, args),
        ("bot", "status") => bot_status(context, args),
        ("bot", "start") => bot_start(context, args),
        ("bot", "stop") => bot_stop(context, args),
        ("bot", "interrupt") => bot_interrupt(context, args),
        ("bot", "continue") => chat::bot_continue(context, args),
        ("bot", "delete") => bot_delete(context, args),
        ("send", _) => send(context, args),
        ("dm", _) => dm(context, args),
        ("choice", _) => choices::run(context, &action, args),
        ("approval", _) => approvals::run(context, &action, args),
        ("queue", "list") => queue_list(context, args),
        ("queue", "flush") => queue_flush(context, args),
        ("history", _) => history(context, args),
        ("events", _) => chat::events(context, args),
        ("timeline", _) => chat::timeline(context, args),
        ("reply", _) => reply(context, args),
        ("hook", _) => hook(context, args),
        ("room", "create") => room_write(context, args, "room.create"),
        ("room", "update") => room_write(context, args, "room.update"),
        ("room", "list") => room_list(context, args),
        ("room", "show") => room_show(context, args),
        ("room", "delete") => room_delete(context, args),
        ("room", "join" | "add-member") => room_member(context, args, "room.member.add"),
        ("room", "leave" | "remove-member") => room_member(context, args, "room.member.remove"),
        ("room", "stop") => room_member(context, args, "room.member.stop"),
        ("room", "send") => room_send(context, args),
        ("room", "history") => room_history(context, args),
        ("soul" | "memory" | "skill" | "change", _) => knowledge::run(context, &command, &action, args),
        ("know", _) => memory::run(context, &action, args),
        ("search", _) => memory::search(context, args),
        ("summary", _) => memory::summary(context, &action, args),
        ("harness", _) => harness::run(context, &action, args),
        ("library", _) => library::run(context, &action, args),
        ("task", _) => tasks::run(context, &action, args),
        ("routine", _) => routines::run(context, &action, args),
        ("trigger", _) => routines::trigger(context, &action, args),
        ("channel", _) => channels::run(context, &action, args),
        ("vault", _) => safety::vault(context, &action, args),
        ("connector", _) => connectors::run(context, &action, args),
        ("draft", _) => safety::draft(context, &action, args),
        ("blob", _) => chat::blob(context, &action, args),
        ("message", _) => chat::message(context, &action, args),
        ("react", _) => chat::react(context, args),
        ("audit", _) => safety::audit(context, args),
        ("review", _) => safety::review(context, &action, args),
        ("overview", _) => background::overview(context, args),
        ("activity", _) => background::activity(context, args),
        ("settings", _) => background::settings(context, &action, args),
        ("autostart", _) => background::autostart(context, &action, args),
        ("compact", _) => background::compact(context, args),
        ("doctor", _) => observe::doctor(context, args),
        ("metrics", _) => observe::metrics(context, args),
        ("remote", _) => remote::run(context, &action, args),
        ("webhook", _) => remote::webhook(context, &action, args),
        ("browser", _) => browser::run(context, &action, args),
        ("mcp", _) => mcp::run(context, args),
        ("tool", _) => tools::run(context, args),
        (_, "") if group => usage(format!("{command} needs a subcommand")),
        _ if group => usage(format!("unknown command \"{command} {action}\"")),
        _ => usage(format!("unknown argument {command:?}")),
    }
}

/// Parses a command that takes nothing after `--`.
fn plain<const N: usize>(
    context: &mut Context,
    args: Vec<String>,
    names: [&str; N],
    values: &[&str],
    switches: &[&str],
) -> Result<([String; N], Args)> {
    let args = Args::parse(args, values, switches)?;
    args.no_rest()?;
    context.json |= args.switch("json");
    Ok((args.exactly(names)?, args))
}

// Daemon

fn serve(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    // Ends with the process: deliveries cut short are recovered on the next start.
    let stop = Arc::new(AtomicBool::new(false));
    ipc::serve(&context.home, Arc::new(context.core()), stop).map_err(|e| failed("serve", e))
}

/// Always JSON, as it was before `--json` existed.
fn status(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    let response = ipc::call(&context.home, &Request::new("status")).map_err(|e| {
        let endpoint = ipc::Endpoint::for_home(&context.home).display();
        failed("not_running", format!("daemon is not running at {endpoint}: {e}"))
    })?;
    context.json = true;
    context.print(body(response)?, |_| String::new());
    Ok(())
}

fn core_ensure(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &[], &["restart", "print"])?;
    let core = context.core();
    let exe = std::env::current_exe().map_err(|e| failed("io", e))?;
    let located = core.locate();
    let hc = located.as_ref().ok().map(|info| info.hc.as_path());
    let launch = daemon::launch(&context.home, &exe, hc);
    let mut command = vec![hc.unwrap_or(Path::new("hc")).to_string_lossy().into_owned()];
    command.extend(run_args(&launch).iter().map(|a| a.to_string_lossy().into_owned()));
    if args.switch("print") {
        let line: Vec<String> = command.iter().map(|arg| quoted(arg)).collect();
        context.print(json!({ "command": command }), |_| line.join(" "));
        return Ok(());
    }
    let restart = args.switch("restart");
    let ensured = daemon::ensure(&context.home, &core, &launch, restart, daemon::START_WAIT)
        .map_err(service_failure)?;
    let mut answer = json!(ensured);
    answer["command"] = json!(command);
    context.print(answer, |_| {
        let place = match &ensured.terminal {
            Some(terminal) => format!("in {terminal}"),
            None => "outside herdr-core".into(),
        };
        let what = if ensured.started { "started" } else { "already running" };
        format!("nightherd-botd {what} {place}")
    });
    Ok(())
}

fn core_status(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    context.show(&Request::new("core.status"), |body| {
        let core = &body["core"];
        match core["version"].as_str() {
            Some(version) => format!("{version} at {}", word(&core["hc"])),
            None => format!("unavailable: {}", word(&core["error"])),
        }
    })
}

// Bots

fn bot_write(context: &mut Context, args: Vec<String>, op: &str) -> Result<()> {
    let values = [
        "name",
        "harness",
        "driver",
        "model",
        "autonomy",
        "cwd",
        "label",
        "memory-updates",
        "reflect-every",
        "about",
        "color",
        "shape",
        "packs",
    ];
    let args = Args::parse(args, &values, &["no-command", "reply-tools", "no-reply-tools"])?;
    context.json |= args.switch("json");
    let [id] = args.exactly(["id"])?;
    let mut request = by_caller(Request::new(op).with("id", id));
    for name in ["name", "harness", "driver", "autonomy"] {
        if let Some(value) = args.value(name) {
            request = request.with(name, value);
        }
    }
    for name in ["model", "about", "color", "shape"] {
        if let Some(value) = args.value(name) {
            request = request.with(name, Some(value).filter(|v| !v.is_empty()));
        }
    }
    if let Some(cwd) = args.value("cwd") {
        // The daemon runs elsewhere: a relative folder is relative to here.
        let cwd = Some(cwd).filter(|c| !c.is_empty()).map(std::path::absolute);
        let cwd = cwd.transpose().map_err(|e| failed("invalid", e))?;
        request = request.with("working_directory", json!(cwd));
    }
    if let Some(packs) = args.value("packs") {
        request = request.with("packs", json!(packs.split(',').map(str::trim).filter(|pack| !pack.is_empty()).collect::<Vec<_>>()));
    }
    if let Some(updates) = args.value("memory-updates") {
        request = request.with("memory_updates", updates);
    }
    request = numbers(request, &args, &[("reflect-every", "reflect_every")])?;
    match (args.switch("reply-tools"), args.switch("no-reply-tools")) {
        (true, true) => return usage("--reply-tools and --no-reply-tools"),
        (true, false) => request = request.with("reply_tools", true),
        (false, true) => request = request.with("reply_tools", false),
        (false, false) => {}
    }
    match (&args.rest, args.switch("no-command")) {
        (Some(_), true) => return usage("--no-command and a program after --"),
        (Some(command), false) => request = request.with("command", json!(command)),
        (None, true) => request = request.with("command", Value::Null),
        (None, false) => {}
    }
    let mut labels = Map::new();
    for (_, label) in args.values.iter().filter(|(name, _)| name == "label") {
        let Some((key, value)) = label.split_once('=') else {
            return usage(format!("--label {label:?} is not key=value"));
        };
        labels.insert(key.into(), value.into());
    }
    if !labels.is_empty() {
        request = request.with("labels", labels);
    }
    let done = if op == "bot.create" { "created" } else { "updated" };
    context.show(&request, |body| {
        let bot = &body["bot"];
        format!("{done} {} in {}", word(&bot["id"]), word(&bot["directory"]))
    })
}

fn bot_list(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    context.show(&Request::new("bot.list"), |body| {
        let mut lines: Vec<String> = items(&body["bots"])
            .map(|b| {
                let (id, name) = (word(&b["id"]), word(&b["name"]));
                let queued = &b["queue"]["queued"];
                let main = if b["primary"] == true { "\tthe main bot" } else { "" };
                format!("{id}\t{name}\t{}\t{queued} queued{main}", word(&b["harness"]))
            })
            .collect();
        for problem in items(&body["problems"]) {
            lines.push(format!("{}\tbroken: {}", word(&problem["id"]), word(&problem["error"])));
        }
        or_else(lines, "no bots; make one with nightherd-botd bot create <id>")
    })
}

fn bot_show(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    context.show(&Request::new("bot.show").with("id", id), |body| {
        fields(&body["bot"])
    })
}

fn bot_context(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    context.show(&Request::new("context.show").with("bot", id), |body| {
        let mut lines = vec![word(&body["text"]).trim_end().to_owned()];
        lines.extend(items(&body["held"]).map(|s| format!("({} was edited and waits for you; the text from before is used)", word(s))));
        lines.extend(items(&body["problems"]).map(|p| format!("({} cannot be used: {})", word(&p["id"]), word(&p["error"]))));
        or_else(lines.into_iter().filter(|l| !l.is_empty()).collect(), "nothing: no persona, memory or skills")
    })
}

fn bot_status(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    context.show(&Request::new("bot.status").with("id", id), |body| {
        running(body)
    })
}

fn bot_start(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], args) = plain(context, args, ["id"], &[], &["restart", "new"])?;
    let request = Request::new("bot.start")
        .with("id", id)
        .with("restart", args.switch("restart"));
    // Only the person has a bot begin anew, so who asks is said.
    let request = match args.switch("new") {
        true => by_caller(request.with("anew", true)),
        false => request,
    };
    context.show(&request, |body| {
        let how = if body["started"] == true {
            "started"
        } else {
            "already running"
        };
        format!("{how}: {}", running(body))
    })
}

fn bot_stop(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    let request = by_caller(Request::new("bot.stop").with("bot", id.as_str()));
    context.show(&request, |body| {
        if body["stopping"] == true {
            return format!("stopping {id}");
        }
        let counts = [("turns", "turn"), ("tasks", "background job"), ("runs", "routine run"), ("messages", "waiting message")];
        let counts = counts.iter().filter_map(|(key, what)| match body[*key].as_u64() {
            Some(0) | None => None,
            Some(1) => Some(format!("1 {what}")),
            Some(n) => Some(format!("{n} {what}s")),
        });
        let counts: Vec<String> = counts.collect();
        let mut lines = vec![match counts.is_empty() {
            true => format!("{id}: nothing was running"),
            false => format!("stopped {id}: {}", counts.join(", ")),
        }];
        for left in items(&body["remaining"]) {
            let what = match left["kind"].as_str() {
                Some("turn") => format!("the turn of {}", word(&left["bot"])),
                _ => format!("job {}", word(&left["id"])),
            };
            lines.push(format!("not confirmed as stopped: {what}: {}", word(&left["why"])));
        }
        lines.join("\n")
    })
}

fn bot_interrupt(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    let request = by_caller(Request::new("bot.interrupt").with("bot", id.as_str()));
    context.show(&request, |body| match body["stopped"].as_str() {
        Some("idle") => format!("{id} was not at anything"),
        Some("killed") => format!("{id} did not stop in time: its program was ended, and goes on with the conversation at its next message"),
        _ => format!("stopped the turn of {id}"),
    })
}

fn bot_delete(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], args) = plain(context, args, ["id"], &[], &["kill"])?;
    let request = Request::new("bot.delete")
        .with("id", id)
        .with("kill_terminal", args.switch("kill"));
    context.show(&request, |body| format!("deleted {}", word(&body["deleted"])))
}

// Messages

const MESSAGE_VALUES: [&str; 3] = ["client-id", "from", "attach"];

/// `<bot> <text>`, where the text may follow `--` to start with dashes.
fn message(
    context: &mut Context,
    args: Vec<String>,
    op: &str,
    to: &str,
    values: &[&str],
    switches: &[&str],
) -> Result<(Request, Args)> {
    let mut args = Args::parse(args, values, switches)?;
    context.json |= args.switch("json");
    args.positional.extend(args.rest.take().unwrap_or_default());
    // Files can stand for the text.
    let files = attached(&args)?;
    if !files.is_empty() && args.positional.len() == 1 {
        args.positional.push(String::new());
    }
    let [recipient, text] = args.exactly([to, "text"])?;
    let text = or_stdin(text)?;
    let mut request = Request::new(op).with(to, recipient).with("text", text);
    if !files.is_empty() {
        request = request.with("attachments", files);
    }
    if switches.contains(&"now") {
        request = request.with("deliver", args.switch("now"));
    }
    request = match args.value("client-id") {
        Some(key) => request.with("client_id", key),
        // Named here, so a transport that has to ask twice queues it once.
        None => request.with("message_id", new_message_id(time::now_ms())),
    };
    Ok((request, args))
}

/// What `--attach` names, each time it is given: the id of a blob as it is,
/// `<blob>:<name>` for a blob under the name it has in this message, and a
/// path made whole from here, since the daemon runs somewhere else.
fn attached(args: &Args) -> Result<Vec<Value>> {
    use herdr_bot_daemon::blobs::is_id;
    let named = args.values.iter().filter(|(name, _)| name == "attach");
    let whole = |(_, file): &(String, String)| {
        if is_id(file) {
            return Ok(json!(file));
        }
        match file.split_once(':') {
            Some((id, name)) if is_id(id) && !name.trim().is_empty() => Ok(json!({ "id": id, "name": name })),
            Some((id, _)) if is_id(id) => Ok(json!(id)),
            _ => Ok(json!(whole_path(file)?)),
        }
    };
    named.map(whole).collect()
}

/// A path as the daemon finds it: from the folder this command runs in.
fn whole_path(path: &str) -> Result<String> {
    let whole = std::path::absolute(path);
    let whole = whole.map_err(|e| failed("invalid", format!("{path}: {e}")))?;
    Ok(whole.to_string_lossy().into_owned())
}

/// `-` is standard input.
fn or_stdin(mut text: String) -> Result<String> {
    if text == "-" {
        text.clear();
        let read = std::io::stdin().read_to_string(&mut text);
        read.map_err(|e| failed("io", format!("cannot read standard input: {e}")))?;
        text.truncate(text.trim_end().len());
    }
    Ok(text)
}

/// Says which core terminal asks, for what only the person may do; or which
/// bot's session, which has no terminal.
fn by_caller(request: Request) -> Request {
    let named = |name: &str| std::env::var(name).ok().filter(|id| !id.is_empty());
    let caller =
        named("HC_TERMINAL_ID").or_else(|| named(herdr_bot_daemon::service::SESSION_VARIABLE));
    match caller {
        Some(caller) => request.with("caller", caller),
        None => request,
    }
}

fn send(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (mut request, args) = message(context, args, "message.send", "bot", &MESSAGE_VALUES, &["now", "keep-secret"])?;
    if args.value("from").is_some() {
        return usage("--from is for dm");
    }
    if args.switch("keep-secret") {
        request = request.with("keep_secret", true);
    }
    queue(context, &request, sent)
}

fn dm(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (request, args) = message(context, args, "dm", "to", &["client-id", "from"], &["now", "ask", "hand-off"])?;
    let Some(from) = args.value("from") else {
        return usage("dm needs --from <bot>");
    };
    let mut request = request.with("from", from);
    if args.switch("ask") {
        request = request.with("ask", true);
    }
    if args.switch("hand-off") {
        request = request.with("hand_off", true);
    }
    queue(context, &request, sent)
}

fn reply(context: &mut Context, args: Vec<String>) -> Result<()> {
    let mut args = Args::parse(args, &["answers", "bot"], &[])?;
    context.json |= args.switch("json");
    args.positional.extend(args.rest.take().unwrap_or_default());
    // With the text alone it is the bot itself that gives the answer of its turn.
    if args.positional.len() == 1 && args.value("answers").is_none() {
        let [text] = args.exactly(["text"])?;
        let bot = tools::calling_bot(context, args.value("bot"), "reply")?;
        let given = json!({ "text": or_stdin(text)? });
        return tools::call(context, tools::catalog::REPLY, &given, &bot);
    }
    if args.value("bot").is_some() {
        return usage("--bot is for reply <text>, by the bot itself");
    }
    let [bot, text] = args.exactly(["bot", "text"])?;
    let mut request = Request::new("bot.reply").with("bot", bot).with("text", or_stdin(text)?);
    request = request.with("message_id", new_message_id(time::now_ms()));
    if let Some(id) = args.value("answers") {
        request = request.with("answers", id);
    }
    context.show(&request, |body| word(&body["message_id"]))
}

/// Run by a harness at the begin and the end of a turn, and when it would ask the person something.
/// Whatever goes wrong here must not trouble it, so this only complains on standard error. It prints
/// something only when such a question is in the chat instead.
fn hook(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([harness, bot], input) = match &args[..] {
        [harness, bot] => ([harness, bot], None),
        [harness, bot, input] => ([harness, bot], Some(input.clone())),
        _ => return usage("hook needs a harness and a bot"),
    };
    let input = input.map_or_else(|| std::io::read_to_string(std::io::stdin()), Ok);
    let input = input.map_err(|e| e.to_string());
    let done = input.and_then(|input| Ok((replies::parse(harness, &input)?, replies::conversation(harness, &input)))).and_then(|(report, conversation)| {
        // The harness's own name for the conversation: a later terminal goes on with it.
        let named = |request: Request| match &conversation {
            Some(conversation) => request.with("session", conversation.as_str()),
            None => request,
        };
        let request = match report {
            None => return Ok(()),
            Some(replies::Report::Ask { id, questions }) => choices::ask(bot, questions, id),
            Some(replies::Report::Prompt(id)) => named(Request::new("bot.prompt").with("bot", bot.as_str()).with("message_id", id)),
            Some(replies::Report::Reply(reply)) => {
                let mut request = Request::new("bot.reply").with("bot", bot.as_str()).with("text", reply.text).with("message_id", reply.id);
                if reply.failed {
                    request = request.with("failed", true);
                }
                if let Some(turn) = reply.turn {
                    request = request.with("answers", turn.message_id.unwrap_or_default()).with("mixed", turn.mixed);
                }
                named(request)
            }
        };
        let done = context.ask(&request).map_err(|e| match e {
            Failure::Usage(error) | Failure::Failed(_, error) => error,
        })?;
        if done["choices"].is_array() {
            out(&replies::instead(choices::SHOWN));
        }
        Ok(())
    });
    if let Err(error) = done {
        eprintln!("nightherd-botd: what {bot} said was not recorded: {error}");
    }
    Ok(())
}

fn queue(context: &Context, request: &Request, words: fn(&Value) -> String) -> Result<()> {
    context.show(request, words)?;
    if context.direct.get() && !context.json {
        eprintln!("nightherd-botd: no daemon runs to deliver it; start one with nightherd-botd core ensure");
    }
    Ok(())
}

fn sent(body: &Value) -> String {
    let mut text = line(&body["message"]);
    if body["duplicate"] == true {
        text.push_str(" (sent before)");
    }
    if body["delivery"].is_object() {
        text = format!("{text}\n{}", flushed(&body["delivery"]));
    }
    text
}

fn queue_list(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["bot"], &["all"])?;
    let request = Request::new("queue.list")
        .with("bot", args.value("bot"))
        .with("all", args.switch("all"));
    context.show(&request, |body| {
        let lines = items(&body["messages"]).map(|m| format!("{}: {}", line(m), brief(m)));
        or_else(lines.collect(), "nothing queued")
    })
}

fn queue_flush(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["bot"], &[])?;
    let request = Request::new("queue.flush").with("bot", args.value("bot"));
    context.show(&request, |body| {
        or_else(items(&body["results"]).map(flushed).collect(), "no bots")
    })
}

fn history(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([bot], args) = plain(context, args, ["bot"], &["limit", "before"], &[])?;
    let request = Request::new("history.list").with("bot", bot);
    let request = numbers(request, &args, &[("limit", "limit"), ("before", "before")])?;
    context.show(&request, |body| {
        let lines = items(&body["entries"]).map(|e| {
            let message = &e["message"];
            let (at, event) = (word(&e["at"]), word(&e["event"]));
            let mut line = format!("{}\t{at}\t{event}\t{}", e["seq"], word(&message["message_id"]));
            if message["text"].is_string() {
                let (from, to) = (word(&message["from"]), word(&message["bot"]));
                line.push_str(&format!("\t{from} -> {to}: {}", brief(message)));
            } else if message["last_error"].is_string() {
                line.push_str(&format!("\t{}", word(&message["last_error"])));
            }
            line
        });
        or_else(lines.collect(), "no messages")
    })
}

/// Adds options that are numbers under the names the request has for them.
fn numbers(mut request: Request, args: &Args, names: &[(&str, &str)]) -> Result<Request> {
    for (option, param) in names {
        if let Some(value) = args.value(option) {
            let Ok(number) = value.parse::<u64>() else {
                return usage(format!("--{option} needs a number"));
            };
            request = request.with(param, number);
        }
    }
    Ok(request)
}

// Rooms

fn room_write(context: &mut Context, args: Vec<String>, op: &str) -> Result<()> {
    let create = op == "room.create";
    let mut values = vec!["name", "default-host", "max-hops", "max-replies"];
    if create {
        values.push("member");
    }
    let ([id], args) = plain(context, args, ["id"], &values, &[])?;
    let mut request = Request::new(op).with("id", id);
    if let Some(name) = args.value("name") {
        request = request.with("name", name);
    }
    if let Some(host) = args.value("default-host") {
        request = request.with("default_host", Some(host).filter(|h| !h.is_empty()));
    }
    if create {
        let members = args.values.iter().filter(|(name, _)| name == "member");
        let members = members.flat_map(|(_, bots)| bots.split(',')).map(str::trim);
        let members: Vec<&str> = members.filter(|bot| !bot.is_empty()).collect();
        request = request.with("members", members);
    }
    let limits = [("max-hops", "max_hops"), ("max-replies", "max_replies_per_turn")];
    let request = numbers(request, &args, &limits)?;
    let done = if create { "created" } else { "updated" };
    context.show(&request, |body| format!("{done} {}", room_line(&body["room"])))
}

fn room_list(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    context.show(&Request::new("room.list"), |body| {
        let mut lines: Vec<String> = items(&body["rooms"]).map(room_line).collect();
        for problem in items(&body["problems"]) {
            lines.push(format!("{}\tbroken: {}", word(&problem["id"]), word(&problem["error"])));
        }
        or_else(lines, "no rooms; make one with nightherd-botd room create <id> --member <bot>")
    })
}

fn room_show(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    context.show(&Request::new("room.show").with("id", id), |body| fields(&body["room"]))
}

fn room_delete(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    let request = Request::new("room.delete").with("id", id);
    context.show(&request, |body| format!("deleted {}", word(&body["deleted"])))
}

/// Joining, leaving and stopping.
fn room_member(context: &mut Context, args: Vec<String>, op: &str) -> Result<()> {
    let switches: &[&str] = if op == "room.member.stop" { &["interrupt"] } else { &[] };
    let ([room, bot], args) = plain(context, args, ["room", "bot"], &[], switches)?;
    let mut request = Request::new(op).with("room", room).with("bot", bot.as_str());
    if args.switch("interrupt") {
        request = request.with("interrupt", true);
    }
    context.show(&request, |body| {
        let cancelled = items(&body["cancelled"]).count();
        let mut line = match op {
            "room.member.stop" if matches!(body["stopped"].as_str(), Some("turn" | "killed")) => {
                format!("stopped {bot}: {cancelled} cancelled, and its turn ended")
            }
            "room.member.stop" => format!("stopped {bot}: {cancelled} cancelled"),
            _ => room_line(&body["room"]),
        };
        if body["terminal"].is_object() {
            line.push_str(&format!("; its terminal is {}", terminal(&body["terminal"])));
        }
        line
    })
}

fn room_send(context: &mut Context, args: Vec<String>) -> Result<()> {
    let values = ["client-id", "from", "hop", "turn-id", "attach"];
    let (mut request, args) = message(context, args, "room.send", "room", &values, &["keep-secret"])?;
    if args.switch("keep-secret") {
        request = request.with("keep_secret", true);
    }
    for (option, param) in [("from", "from"), ("turn-id", "turn_id")] {
        if let Some(value) = args.value(option) {
            request = request.with(param, value);
        }
    }
    let request = numbers(request, &args, &[("hop", "hop")])?;
    queue(context, &request, |body| {
        let message = &body["message"];
        let mut line = format!("{} {}", word(&message["message_id"]), reached(message));
        if body["duplicate"] == true {
            line.push_str(" (sent before)");
        }
        for name in items(&message["mentions"]["unknown"]) {
            line.push_str(&format!("\n@{} is not a member", word(name)));
        }
        line
    })
}

fn room_history(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([room], args) = plain(context, args, ["room"], &["limit", "before"], &[])?;
    let request = Request::new("room.history").with("room", room);
    let request = numbers(request, &args, &[("limit", "limit"), ("before", "before")])?;
    context.show(&request, |body| {
        let lines = items(&body["messages"]).map(|m| {
            let (at, from) = (word(&m["created_at"]), word(&m["from"]));
            format!("{}\t{at}\t{from}: {}\t{}", m["seq"], brief(m), reached(m))
        });
        or_else(lines.collect(), "no messages")
    })
}

// Words

fn items(list: &Value) -> impl Iterator<Item = &Value> {
    list.as_array().into_iter().flatten()
}

fn or_else(lines: Vec<String>, empty: &str) -> String {
    if lines.is_empty() { empty.into() } else { lines.join("\n") }
}

/// A string without its quotes; anything else as JSON.
fn word(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// An object, one field to a line.
fn fields(object: &Value) -> String {
    let fields = object.as_object().into_iter().flatten();
    let lines = fields.map(|(key, value)| format!("{key}: {}", word(value)));
    lines.collect::<Vec<_>>().join("\n")
}

fn room_line(room: &Value) -> String {
    let members = items(&room["members"]).map(word).collect::<Vec<_>>().join(", ");
    let members = if members.is_empty() { "nobody".into() } else { members };
    format!("{}\t{}\t{members}", word(&room["id"]), word(&room["name"]))
}

/// Whom a room message went to, and how far it got.
fn reached(message: &Value) -> String {
    let targets = items(&message["targets"]).map(|t| {
        let mut text = format!("{} {}", word(&t["bot"]), word(&t["state"]));
        for key in ["reason", "last_error"] {
            if t[key].is_string() {
                text.push_str(&format!(" ({})", word(&t[key])));
            }
        }
        text
    });
    let targets = targets.collect::<Vec<_>>().join(", ");
    if targets.is_empty() { "to nobody".into() } else { format!("to {targets}") }
}

/// Where a bot runs, and how it does: its session, or its terminal.
fn running(body: &Value) -> String {
    let session = &body["session"];
    if !session.is_object() {
        return terminal(&body["terminal"]);
    }
    let mut line = format!(
        "{} session {}",
        word(&session["harness"]),
        word(&session["status"])
    );
    if let Some(waiting) = session["approvals"].as_u64().filter(|waiting| *waiting > 0) {
        line.push_str(&format!(
            " ({waiting} to approve: nightherd-botd approval list)"
        ));
    }
    if session["error"].is_string() {
        line.push_str(&format!(": {}", word(&session["error"])));
    }
    line
}

fn terminal(terminal: &Value) -> String {
    if terminal.is_null() {
        return "no terminal".into();
    }
    let mut line = format!("{} {}", word(&terminal["address"]), word(&terminal["status"]));
    // Where that comes from, unless its program said it itself.
    if let Some(source) = terminal["source"].as_str().filter(|source| *source != "reported") {
        line.push_str(&format!(" ({source})"));
    }
    if let Some(progress) = terminal["progress"].as_u64() {
        line.push_str(&format!(" {progress}%"));
    }
    for name in ["title", "msg"] {
        if let Some(said) = terminal[name].as_str() {
            line.push_str(&format!(": {said}"));
        }
    }
    line
}

fn line(message: &Value) -> String {
    let (id, bot) = (word(&message["message_id"]), word(&message["bot"]));
    let mut line = format!("{id} to {bot} {}", word(&message["state"]));
    if message["last_error"].is_string() {
        line.push_str(&format!(" ({})", word(&message["last_error"])));
    }
    line
}

/// The start of a message on one line.
fn brief(message: &Value) -> String {
    let text = word(&message["text"]);
    let first = text.lines().next().unwrap_or_default();
    let mut brief: String = first.chars().take(80).collect();
    if brief.len() < text.len() {
        brief.push('…');
    }
    brief
}

fn flushed(result: &Value) -> String {
    let mut line = format!("{}: {}", word(&result["bot"]), word(&result["outcome"]));
    if result["terminal"].is_object() {
        line.push_str(&format!(" ({})", terminal(&result["terminal"])));
    }
    if result["error"].is_string() {
        line.push_str(&format!(": {}", word(&result["error"])));
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Args> {
        let args = args.iter().map(|a| a.to_string()).collect();
        Args::parse(args, &["name", "label"], &["now"])
    }

    #[test]
    fn a_code_in_an_answer_from_the_daemon_is_kept() {
        // As `remote pair` is answered over the socket.
        let text = r#"{"ok":true,"code":"ABCD-EFGH","url":"http://127.0.0.1:7420/?pair=ABCD-EFGH","expires_at":"t"}"#;
        let answer = body(serde_json::from_str(text).unwrap()).ok().unwrap();
        assert_eq!(answer["code"], "ABCD-EFGH");
        // And as `--json` prints it again.
        assert_eq!(json!(Response::ok(answer))["code"], "ABCD-EFGH");
        // The word of an error stays what it is.
        let refused = serde_json::from_str(r#"{"ok":false,"code":"not_ready","error":"off"}"#).unwrap();
        assert!(matches!(body(refused), Err(Failure::Failed(code, _)) if code == "not_ready"));
    }

    #[test]
    fn options_and_arguments_mix_until_the_dashes() {
        let args = parse(&["a", "--name=x", "--label", "k=v", "--now", "b", "--", "--name", "c"]);
        let args = args.ok().unwrap();
        assert_eq!(args.positional, ["a", "b"]);
        assert_eq!(args.value("name"), Some("x"));
        assert_eq!(args.value("label"), Some("k=v"));
        assert!(args.switch("now"));
        assert_eq!(args.rest.unwrap(), ["--name", "c"]);
        for bad in [&["--nope"][..], &["--name"], &["--now=1"]] {
            assert!(matches!(parse(bad), Err(Failure::Usage(_))), "{bad:?}");
        }
    }
}
