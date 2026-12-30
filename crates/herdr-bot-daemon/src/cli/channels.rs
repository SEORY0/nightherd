//! `channel`: people outside who may talk to bots, and what goes out to them.

use super::*;
use herdr_bot_daemon::channels::Messenger;
use herdr_bot_daemon::channels::secrets::Secrets;
use std::io::{BufRead, IsTerminal};

pub(super) const HELP: &str = "\
Channels (see Phase 6 and Phase 26 in docs/bot-architecture.md for setting up Slack and Telegram)
  channel connect slack|telegram [<id>]
                            connect a Slack app by Socket Mode, or a Telegram bot
                            (default id: the messenger's name). The tokens come from
                            HERDR_SLACK_APP_TOKEN and HERDR_SLACK_BOT_TOKEN, or
                            HERDR_TELEGRAM_BOT_TOKEN, or are asked for (one a line on
                            standard input). They are kept in the vault and nowhere
                            else, and never shown. Again with new ones to replace them
  channel link <channel id> --bot <bot>|--room <room> --allow <id,...> [options]
                            who reads what is written there, and who may write
      --as <name>           how you and bots call it (default: the channel's id)
      --on <id>             the connection, if there are several
      --thread <ts>         only this thread
      --mention-only        only what mentions the app, and what follows in that thread
      --notices             how the bot's routines ended is posted there too, and a
                            routine may report there by itself (--deliver-to channel:<name>)
      --per-hour <n>        messages taken in an hour (default 30)
      --owners <id,...>     who of them is you: a plain stop from them stops the bot.
                            What a turn from there wants to do still waits for you here
      --catch-up <time>     after the daemon was off, a missed message that is older
                            than this is not answered: you are told of it (default 1h;
                            such as 30m, 2h, 1d; 0 answers none)
      --no-attachments      files that come with a message are not taken
                            (--allow-attachments, the default, takes them)
  channel link-update <name> [options]
                            change a link: --allow, --owners, --per-hour, --catch-up,
                            --mention-only|--no-mention-only, --notices|--no-notices,
                            --allow-attachments|--no-attachments
  channel allow <name> <id,...> [--owners <id,...>]
                            who may write there, in place of who could
  channel unlink <name>
  channel list              connections, links, who was turned away, what waits for you
  channel catch-up <id> [--inspect]
                            fetch now what was written while the daemon was off, on a
                            connection whose messenger has a way to (Slack; Telegram
                            hands it over by itself). --inspect: what the last look found
  channel send <name> <text>
                            post there; a bot's waits until you approve it
  channel outbox [--all] [--bot <bot>] [--link <name>] [--limit <n>]
                            what wants to go out or could not; --all: what did, too
  channel approve <id>      send it, or send it again
  channel reject <id>
  channel disconnect <id>   forget it, with its links, messages and tokens
                            (the tokens are kept in the vault: see vault list)
";

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let link = |body: &Value| link_line(&body["link"]);
    match action {
        "connect" => connect(context, args),
        "disconnect" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("channel.disconnect").with("id", id)), |body| format!("deleted {}", word(&body["deleted"])))
        }
        "link" => {
            let values = ["bot", "room", "allow", "as", "on", "thread", "per-hour", "owner", "owners", "catch-up"];
            let switches = ["mention-only", "notices", "allow-attachments", "no-attachments"];
            let ([channel], args) = plain(context, args, ["channel"], &values, &switches)?;
            let on = match args.value("on") {
                Some(on) => on.to_owned(),
                None => the_only_one(context)?,
            };
            let allow = ids(args.value("allow").unwrap_or_default());
            let mut request = Request::new("channel.link").with("channel", channel).with("connection", on).with("allow", allow);
            for (option, param) in [("bot", "bot"), ("room", "room"), ("as", "name"), ("thread", "thread")] {
                request = request.with(param, args.value(option));
            }
            request = request.with("owners", owners(&args));
            request = numbers(request, &args, &[("per-hour", "per_hour")])?;
            request = link_options(request, &args)?;
            let request = request.with("mention_only", args.switch("mention-only")).with("notices", args.switch("notices"));
            context.show(&by_caller(request), link)
        }
        "link-update" | "update" => {
            let values = ["allow", "per-hour", "owner", "owners", "catch-up"];
            let switches = ["mention-only", "no-mention-only", "notices", "no-notices", "allow-attachments", "no-attachments"];
            let ([name], args) = plain(context, args, ["name"], &values, &switches)?;
            let mut request = Request::new("channel.link_update").with("name", name).with("allow", args.value("allow").map(ids)).with("owners", owners(&args));
            request = numbers(request, &args, &[("per-hour", "per_hour")])?;
            request = link_options(request, &args)?;
            for (name, param) in [("mention-only", "mention_only"), ("notices", "notices")] {
                request = request.with(param, on_or_off(&args, name, &format!("no-{name}"))?);
            }
            context.show(&by_caller(request), link)
        }
        "allow" => {
            let ([name, allow], args) = plain(context, args, ["name", "ids"], &["owner", "owners"], &[])?;
            let request = Request::new("channel.allow").with("name", name).with("allow", ids(&allow));
            context.show(&by_caller(request.with("owners", owners(&args))), link)
        }
        "catch-up" => {
            let ([id], args) = plain(context, args, ["connection"], &[], &["inspect"])?;
            let request = Request::new("channel.catch_up").with("id", id).with("inspect", args.switch("inspect"));
            context.show(&by_caller(request), caught_lines)
        }
        "unlink" => {
            let ([name], _) = plain(context, args, ["name"], &[], &[])?;
            context.show(&by_caller(Request::new("channel.unlink").with("name", name)), |body| format!("unlinked {}", word(&body["link"]["name"])))
        }
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("channel.list"), |body| {
                let mut lines: Vec<String> = items(&body["connections"]).flat_map(connection_lines).collect();
                lines.extend(items(&body["waiting"]).map(|out| format!("waits for you\t{}", out_line(out))));
                or_else(lines, "no channels; connect one with nightherd-botd channel connect slack")
            })
        }
        "send" => {
            let (mut request, _) = message(context, args, "channel.send", "link", &["client-id"], &[])?;
            // The key that makes it one message when it is asked for twice.
            if let Some(key) = request.params.remove("message_id") {
                request.params.insert("client_id".into(), key);
            }
            context.show(&by_caller(request), |body| out_line(&body["message"]))
        }
        "outbox" => {
            let (_, args) = plain(context, args, [], &["bot", "link", "limit"], &["all"])?;
            let request = Request::new("channel.outbox").with("bot", args.value("bot")).with("link", args.value("link")).with("all", args.switch("all"));
            let request = numbers(request, &args, &[("limit", "limit")])?;
            context.show(&request, |body| or_else(items(&body["messages"]).map(out_line).collect(), "nothing"))
        }
        "approve" | "reject" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new(format!("channel.{action}")).with("id", id)), |body| out_line(&body["message"]))
        }
        "" => usage("channel needs a subcommand"),
        _ => usage(format!("unknown command \"channel {action}\"")),
    }
}

/// Puts the tokens into the vault, and then says that they are there. They are in no request.
fn connect(context: &mut Context, args: Vec<String>) -> Result<()> {
    let args = Args::parse(args, &[], &[])?;
    args.no_rest()?;
    context.json |= args.switch("json");
    let (messenger, id) = match &args.positional[..] {
        [messenger] => (messenger, messenger),
        [messenger, id] => (messenger, id),
        _ => return usage("channel connect needs a messenger: slack or telegram"),
    };
    let kind: Messenger = messenger.parse().map_err(|e: std::io::Error| Failure::Usage(e.to_string()))?;
    let bad = |e: std::io::Error| failed("invalid", e);
    let mut tokens = std::collections::BTreeMap::new();
    for token in kind.tokens() {
        let value = match std::env::var(token.variable) {
            Ok(value) if !value.is_empty() => value,
            // Typed in without being shown, and never printed.
            _ => typed(&match token.prefix {
                "" => format!("{} {} token: ", kind.title(), token.name),
                prefix => format!("{} {} token ({prefix}…): ", kind.title(), token.name),
            })
            .map_err(bad)?,
        };
        tokens.insert(token.name.to_owned(), value.trim().to_owned());
    }
    let secrets = Secrets::new(kind, tokens).map_err(bad)?;
    let asked = by_caller(Request::new("channel.connect").with("id", id.as_str()).with("messenger", messenger.as_str()));
    // A bot is refused before it can replace the tokens.
    context.ask(&by_caller(Request::new("person.may")))?;
    let vault = herdr_bot_daemon::vault::Vault::new(&context.home, herdr_bot_daemon::vault::Choice::Auto);
    secrets.save(&vault, id).map_err(|e| failed("vault", e))?;
    context.show(&asked, |body| {
        let id = word(&body["connection"]["id"]);
        format!("{id}: the daemon connects it; see nightherd-botd channel list\nThen link a channel: nightherd-botd channel link <channel id> --bot <bot> --allow <your member id>")
    })
}

/// A line of standard input, not shown while it is typed where that can be done.
pub(super) fn typed(prompt: &str) -> std::io::Result<String> {
    let mut line = String::new();
    let stdin = std::io::stdin();
    let shown = stdin.is_terminal();
    let echo = |on: bool| {
        if cfg!(unix) && shown {
            let _ = std::process::Command::new("stty").arg(if on { "echo" } else { "-echo" }).status();
        }
    };
    if shown {
        eprint!("{prompt}");
    }
    echo(false);
    let read = stdin.lock().read_line(&mut line);
    echo(true);
    if shown {
        eprintln!();
    }
    read.map(|_| line)
}

/// `--owners`, or `--owner` as it was called first.
fn owners(args: &Args) -> Option<Vec<String>> {
    args.value("owners").or_else(|| args.value("owner")).map(ids)
}

/// A switch and the one that says the opposite: what was said, if either was.
fn on_or_off(args: &Args, on: &str, off: &str) -> Result<Option<bool>> {
    match (args.switch(on), args.switch(off)) {
        (true, true) => usage(format!("--{on} and --{off} cannot both be said")),
        (true, false) => Ok(Some(true)),
        (false, true) => Ok(Some(false)),
        (false, false) => Ok(None),
    }
}

/// `--catch-up` and whether files are taken, for a link that is made or changed.
fn link_options(mut request: Request, args: &Args) -> Result<Request> {
    if let Some(time) = args.value("catch-up") {
        request = request.with("catch_up_s", routines::seconds("catch-up", time)?);
    }
    Ok(request.with("allow_attachments", on_or_off(args, "allow-attachments", "no-attachments")?))
}

/// What a look for missed messages found, link by link.
fn caught_lines(body: &Value) -> String {
    let id = word(&body["connection"]);
    if body["backfill"] == false {
        return format!("{id}: this messenger hands over what was missed by itself; there is nothing to fetch");
    }
    let last = &body["last"];
    if last.is_null() {
        return format!("{id}: nothing was looked for yet since the daemon started");
    }
    let lines = items(&last["links"]).map(|link| match link["error"].as_str() {
        Some(error) => format!("  {}\tcould not be fetched: {error}", word(&link["link"])),
        None => format!("  {}\t{} recovered\t{} too old to answer", word(&link["link"]), link["recovered"], link["older"]),
    });
    let lines: Vec<String> = lines.collect();
    match lines.is_empty() {
        true => format!("{id}\tlooked at {}\tno link has been read yet, so nothing was missed", word(&last["at"])),
        false => format!("{id}\tlooked at {}\n{}", word(&last["at"]), lines.join("\n")),
    }
}

fn ids(list: &str) -> Vec<String> {
    list.split(',').map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned).collect()
}

fn the_only_one(context: &Context) -> Result<String> {
    let body = context.ask(&Request::new("channel.list"))?;
    let ids: Vec<_> = items(&body["connections"]).map(|c| word(&c["id"])).collect();
    match &ids[..] {
        [id] => Ok(id.clone()),
        [] => Err(failed("not_found", "nothing is connected; run nightherd-botd channel connect slack (or telegram)")),
        _ => usage(format!("say on which connection with --on: {}", ids.join(", "))),
    }
}

fn connection_lines(connection: &Value) -> Vec<String> {
    let mut first = format!("{}\t{}\t{}", word(&connection["id"]), word(&connection["messenger"]), word(&connection["state"]));
    if connection["error"].is_string() {
        first.push_str(&format!("\t{}", word(&connection["error"])));
    }
    let links = items(&connection["links"]).map(|link| format!("  {}", link_line(link)));
    let turned = items(&connection["turned_away"]).map(|t| {
        format!("  turned away\t{} in {}\t{}\t{}", word(&t["from"]), word(&t["channel"]), word(&t["why"]), word(&t["at"]))
    });
    [first].into_iter().chain(links).chain(turned).collect()
}

fn link_line(link: &Value) -> String {
    let (kind, id) = match &link["reader"]["room"] {
        Value::String(room) => ("room", room.clone()),
        _ => ("bot", word(&link["reader"]["bot"])),
    };
    let place = [&link["channel"], &link["thread"]].into_iter().filter(|part| part.is_string()).map(word).collect::<Vec<_>>().join("/");
    let allow = items(&link["allow"]).map(word).collect::<Vec<_>>().join(",");
    let mut line = format!("{}\t{place}\t{kind} {id}\tfrom {allow}", word(&link["name"]));
    if link["owners"].as_array().is_some_and(|owners| !owners.is_empty()) {
        let owners = items(&link["owners"]).map(word).collect::<Vec<_>>().join(",");
        line.push_str(&format!("\towner {owners}"));
    }
    for (key, says) in [("mention_only", "mentions only"), ("notices", "with notices")] {
        if link[key] == true {
            line.push_str(&format!("\t{says}"));
        }
    }
    if link["allow_attachments"] == false {
        line.push_str("\tno files");
    }
    if let Some(cursor) = link["cursor"].as_str() {
        line.push_str(&format!("\tread to {cursor}"));
    }
    line
}

fn out_line(out: &Value) -> String {
    let from = out["bot"].as_str().unwrap_or("you");
    let mut line = format!("{}\t{from} to {}\t{}", word(&out["id"]), word(&out["link"]), word(&out["state"]));
    for part in ["error", "reason"] {
        if let Some(text) = out[part].as_str().filter(|_| out["state"] != "sent") {
            line.push_str(&format!("\t{text}"));
        }
    }
    let text = out["text"].as_str().unwrap_or_default();
    format!("{line}\t{}", text.lines().next().unwrap_or_default())
}
