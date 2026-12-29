//! `events`, `timeline` and `bot continue`: what a chat shows of a
//! conversation, and what happens in it while it happens. Also what the
//! person does to what is there: `message edit`, `message delete`, `react`.

use super::*;

pub(super) const HELP: &str = "\
Chats: what a window shows of a conversation, bot:<id> or room:<id>
  timeline <conv> [--limit <n>] [--before <seq>]
                            what was said and done there, oldest first: texts,
                            tools, what waits to be allowed, questions, and how
                            each turn ended. With --json also the cursor to follow
                            it from and what it is at right now
  timeline seen [<conv> [--seq <n>]]
                            up to where you have seen each conversation; with
                            <conv>: you have seen it up to <seq>, or to its end
  events [--cursor <cursor>] [--conv <conv>] [--wait <ms>]
                            what happened since the cursor, in one conversation
                            or in all: waits for the first event, 20 seconds at
                            most. Without a cursor: the one to begin with. It
                            says reset for a cursor that cannot be continued
                            from: load the timelines again then
  bot continue <id>         have it go on with a turn that failed or was cut off.
                            Not with one that you stopped
  message edit <conv> <entry> <text>
                            change a message that you wrote: by the id of its
                            entry, as timeline --json has it. One that still waits
                            is read as it is now; one that was read changes in
                            the chat, and the bot is told at its next turn
                            (text - reads standard input)
      --keep-secret         as for send
  message delete <conv> <entry>
                            take a message of yours back. One that still waits
                            is cancelled; what it said is gone from the chat and
                            the history, and a bot that had read it is told at
                            its next turn. What its program remembers stays there
  react <conv> <entry> <emoji>
                            put an emoji on something in a chat. It begins no
                            turn; a 👎 on what a bot said is told to it at its
                            next turn
      --remove              take it off again
  tool card kind=<kind> ... run by a bot: show a card in the chat its turn is of.
                            link (title, url, [summary]), items (items, [title]),
                            progress (label, progress, [task]), handoff (to,
                            what), table (columns, rows, [title]); update=<entry>
                            changes one it showed before
  tool react emoji=<emoji> [message=<id>] [remove=true]
                            run by a bot: an emoji on the message that began its
                            turn, or on another one of that chat
";

pub(super) fn events(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["cursor", "conv", "wait"], &[])?;
    let mut request = Request::new("events.since");
    for name in ["cursor", "conv"] {
        if let Some(value) = args.value(name) {
            request = request.with(name, value);
        }
    }
    let request = numbers(request, &args, &[("wait", "wait_ms")])?;
    context.show(&request, |body| {
        let mut lines: Vec<String> = items(&body["events"]).map(event_line).collect();
        if body["reset"] == true {
            lines.push("reset: this cursor cannot be continued from; load the timelines again".into());
        }
        lines.push(format!("cursor {}", word(&body["cursor"])));
        lines.join("\n")
    })
}

/// An event on one line: where, what, and the gist of it.
fn event_line(event: &Value) -> String {
    let (conv, kind) = (word(&event["conv"]), word(&event["type"]));
    let gist = match kind.as_str() {
        "entry" => entry_line(&event["entry"]),
        "update" => format!("{}\t{}", word(&event["id"]), event["body"]),
        "delta" => format!("{}\t{:?}", word(&event["part"]), word(&event["text"])),
        "status" => {
            let more = ["detail", "title", "msg", "progress"].iter().filter(|name| !event[**name].is_null());
            let more: Vec<String> = more.map(|name| format!("{name}: {}", word(&event[*name]))).collect();
            format!("{}\t{}", word(&event["status"]), more.join("; "))
        }
        // An entry changed in a way of its own: what changed, as `update` has it.
        "edited" | "deleted" | "card_updated" => format!("{}\t{}", word(&event["id"]), event["body"]),
        "reaction_added" | "reaction_removed" => format!("{}\t{} by {}", word(&event["id"]), word(&event["emoji"]), word(&event["by"])),
        "turn_started" => word(&event["turn"]),
        "turn_ended" => format!("{}\t{}", word(&event["turn"]), word(&event["outcome"])),
        "stopped" => event["report"].to_string(),
        "seen" => event["seq"].to_string(),
        _ => String::new(),
    };
    format!("{conv}\t{kind}\t{gist}").trim_end().to_owned()
}

/// An entry on one line.
fn entry_line(entry: &Value) -> String {
    let body = &entry["body"];
    let gist = match entry["kind"].as_str() {
        Some("tool") => format!("{} ({})", word(&body["name"]), word(&body["status"])),
        Some("approval") => format!("{} ({})", word(&body["tool"]), word(&body["state"])),
        Some("choice") => format!("{} ({})", word(&body["question"]), word(&body["state"])),
        Some("system") if body["type"] == "turn" => format!("turn {}", word(&body["outcome"])),
        _ if body["deleted"] == true => "(deleted)".to_owned(),
        Some("card") => card_line(&body["card"]),
        _ => {
            let text = body["text"].as_str().unwrap_or_default();
            let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
            let start: String = text.chars().take(160).collect();
            let mut gist = if start.len() < text.len() { format!("{start}…") } else { start };
            // The files that came with it, or that it is.
            let files: Vec<String> = items(&body["attachments"]).map(blob_line).collect();
            if !files.is_empty() {
                let gap = if gist.is_empty() { "" } else { " " };
                gist.push_str(&format!("{gap}[{}]", files.join(", ")));
            }
            for (name, says) in [("delivery", ""), ("steered", "")] {
                if let Some(value) = body[name].as_str().filter(|value| *value != "delivered") {
                    gist.push_str(&format!(" [{says}{value}]"));
                }
            }
            if body["edited"] == true {
                gist.push_str(" [edited]");
            }
            gist
        }
    };
    // Who reacted with what.
    let reactions = items(&body["reactions"]).map(|reaction| format!("{} {}", word(&reaction["emoji"]), items(&reaction["by"]).count()));
    let reactions: Vec<String> = reactions.collect();
    let gist = match reactions.is_empty() {
        true => gist,
        false => format!("{gist} {{{}}}", reactions.join(" ")),
    };
    let (at, author, kind) = (word(&entry["at"]), word(&entry["author"]), word(&entry["kind"]));
    format!("{}\t{at}\t{author}\t{kind}\t{gist}", entry["seq"])
}

/// A card in a few words: its kind, and what it is about.
fn card_line(card: &Value) -> String {
    let about = match card["kind"].as_str() {
        Some("link") => format!("{} <{}>", word(&card["title"]), word(&card["url"])),
        Some("items") => {
            let items = items(&card["items"]).map(|item| match item["status"].as_str() {
                Some(status) => format!("{} ({status})", word(&item["text"])),
                None => word(&item["text"]),
            });
            items.collect::<Vec<_>>().join("; ")
        }
        Some("progress") => format!("{} {}%", word(&card["label"]), card["progress"]),
        Some("handoff") => format!("to {}: {}", word(&card["to"]), word(&card["what"])),
        Some("table") => format!("{} x {}", items(&card["columns"]).count(), items(&card["rows"]).count()),
        _ => String::new(),
    };
    format!("[{} card] {about}", word(&card["kind"]))
}

/// `message edit` and `message delete`: what the person does to a message of theirs.
pub(super) fn message(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let bots = |body: &Value, name: &str| items(&body[name]).map(word).collect::<Vec<_>>().join(", ");
    match action {
        "edit" => {
            let mut args = Args::parse(args, &[], &["keep-secret"])?;
            context.json |= args.switch("json");
            // The text may follow `--` to start with dashes.
            args.positional.extend(args.rest.take().unwrap_or_default());
            let [conv, entry, text] = args.exactly(["conv", "entry", "text"])?;
            let request = Request::new("message.edit").with("conv", conv).with("entry", entry.as_str()).with("text", or_stdin(text)?);
            let request = match args.switch("keep-secret") {
                true => request.with("keep_secret", true),
                false => request,
            };
            context.show(&by_caller(request), |body| {
                let entry = word(&body["entry"]);
                match (body["changed"] == true, bots(body, "told")) {
                    (false, _) => format!("{entry} reads that way already"),
                    (true, told) if told.is_empty() => format!("edited {entry}"),
                    (true, told) => format!("edited {entry}; {told} had read it, and is told at its next turn"),
                }
            })
        }
        "delete" => {
            let ([conv, entry], _) = plain(context, args, ["conv", "entry"], &[], &[])?;
            let request = Request::new("message.delete").with("conv", conv).with("entry", entry);
            context.show(&by_caller(request), |body| {
                let entry = word(&body["entry"]);
                let (told, cancelled) = (bots(body, "told"), bots(body, "cancelled"));
                let mut line = format!("deleted {entry}");
                if !cancelled.is_empty() {
                    line.push_str(&format!("; it was not read yet by {cancelled}, and is cancelled there"));
                }
                if !told.is_empty() {
                    line.push_str(&format!("; {told} had read it, and is told at its next turn. What its program remembers of it stays there"));
                }
                line
            })
        }
        "" => usage("message needs a subcommand: edit or delete"),
        other => usage(format!("unknown command \"message {other}\"")),
    }
}

/// `react`: the person's emoji on something in a chat.
pub(super) fn react(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([conv, entry, emoji], args) = plain(context, args, ["conv", "entry", "emoji"], &[], &["remove"])?;
    let request = Request::new("reaction.set").with("conv", conv).with("entry", entry).with("emoji", emoji);
    let request = match args.switch("remove") {
        true => request.with("remove", true),
        false => request,
    };
    context.show(&by_caller(request), |body| {
        let all = items(&body["reactions"]).map(|reaction| format!("{} {}", word(&reaction["emoji"]), items(&reaction["by"]).count()));
        let all = or_else(all.collect(), "no reactions");
        match body["changed"] == true {
            true => format!("{}\t{}", word(&body["entry"]), all.replace('\n', " ")),
            false => format!("{}\tnothing changed\t{}", word(&body["entry"]), all.replace('\n', " ")),
        }
    })
}

/// A file of a chat in a few words: its name, kind and size.
fn blob_line(blob: &Value) -> String {
    let bytes = blob["bytes"].as_u64().unwrap_or_default();
    let size = herdr_bot_daemon::blobs::size(bytes);
    let pixels = match (blob["width"].as_u64(), blob["height"].as_u64()) {
        (Some(width), Some(height)) => format!(", {width}x{height}"),
        _ => String::new(),
    };
    format!("{} ({}, {size}{pixels})", word(&blob["name"]), word(&blob["mime"]))
}

/// `blob add`, `blob get`, `blob view` and `blob open`: the files of chats, kept by what is in them.
pub(super) fn blob(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let one = |body: &Value| {
        let blob = &body["blob"];
        format!("{}\t{}\t{}", word(&blob["id"]), blob_line(blob), word(&blob["path"]))
    };
    match action {
        "add" => {
            let ([path], args) = plain(context, args, ["path"], &["name"], &[])?;
            let request = Request::new("blob.add").with("path", whole_path(&path)?);
            let request = match args.value("name") {
                Some(name) => request.with("name", name),
                None => request,
            };
            context.show(&by_caller(request), one)
        }
        "get" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("blob.get").with("id", id)), one)
        }
        "view" => {
            let ([id], args) = plain(context, args, ["id"], &["app-home"], &[])?;
            let Some(app_home) = args.value("app-home") else {
                return usage("blob view needs --app-home <dir>: the home of the app whose window shows it");
            };
            let request = Request::new("blob.view").with("id", id).with("app_home", whole_path(app_home)?);
            context.show(&by_caller(request), |body| word(&body["path"]))
        }
        "open" => {
            let ([id], args) = plain(context, args, ["id"], &["app-home", "name"], &[])?;
            let Some(app_home) = args.value("app-home") else {
                return usage("blob open needs --app-home <dir>: the home of the app whose window opens it");
            };
            let request = Request::new("blob.open").with("id", id).with("app_home", whole_path(app_home)?);
            let request = match args.value("name") {
                Some(name) => request.with("name", name),
                None => request,
            };
            context.show(&by_caller(request), |body| {
                let how = if body["open"] == true { "open" } else { "reveal" };
                format!("{how}\t{}", word(&body["path"]))
            })
        }
        "" => usage("blob needs a subcommand: add, get, view or open"),
        other => usage(format!("unknown command \"blob {other}\"")),
    }
}

pub(super) fn timeline(context: &mut Context, args: Vec<String>) -> Result<()> {
    if args.first().is_some_and(|first| first == "seen") {
        return seen(context, args[1..].to_vec());
    }
    let ([conv], args) = plain(context, args, ["conv"], &["limit", "before"], &[])?;
    let request = Request::new("timeline.list").with("conv", conv);
    let request = numbers(request, &args, &[("limit", "limit"), ("before", "before")])?;
    context.show(&request, |body| {
        let mut lines: Vec<String> = items(&body["entries"]).map(entry_line).collect();
        let live = &body["live"];
        for part in items(&live["parts"]) {
            lines.push(format!("\t\twriting\t{}", word(&part["text"])));
        }
        if live["stopping"] == true {
            lines.push("\t\tstopping".into());
        }
        if !body["continue"].is_null() {
            lines.push(format!("\t\tcan go on: nightherd-botd bot continue <id> ({})", word(&body["continue"]["outcome"])));
        }
        or_else(lines, "nothing yet")
    })
}

fn seen(context: &mut Context, args: Vec<String>) -> Result<()> {
    let args = Args::parse(args, &["seq"], &[])?;
    args.no_rest()?;
    context.json |= args.switch("json");
    let mut request = Request::new("timeline.seen");
    match args.positional.as_slice() {
        [] if args.value("seq").is_some() => return usage("--seq needs a <conv>"),
        [] => {}
        [conv] => {
            request = numbers(request.with("conv", conv.as_str()), &args, &[("seq", "seq")])?;
            request = by_caller(request);
        }
        [_, more, ..] => return usage(format!("unexpected argument {more:?}")),
    }
    context.show(&request, |body| {
        let last = body["last"].as_object().into_iter().flatten();
        let lines = last.map(|(conv, last)| {
            let seen = body["seen"][conv].as_u64().unwrap_or_default();
            let unread = if last.as_u64().unwrap_or_default() > seen { "\tunread" } else { "" };
            format!("{conv}\tseen {seen}\tlast {last}{unread}")
        });
        or_else(lines.collect(), "no conversations")
    })
}

pub(super) fn bot_continue(context: &mut Context, args: Vec<String>) -> Result<()> {
    let ([id], _) = plain(context, args, ["id"], &[], &[])?;
    let request = by_caller(Request::new("turn.continue").with("bot", id.as_str()));
    context.show(&request, |body| {
        format!("asked {id} to go on ({})", word(&body["message"]["state"]))
    })
}
