//! `events`, `timeline` and `bot continue`: what a chat shows of a
//! conversation, and what happens in it while it happens.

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
            gist
        }
    };
    let (at, author, kind) = (word(&entry["at"]), word(&entry["author"]), word(&entry["kind"]));
    format!("{}\t{at}\t{author}\t{kind}\t{gist}", entry["seq"])
}

/// A file of a chat in a few words: its name, kind and size.
fn blob_line(blob: &Value) -> String {
    let bytes = blob["bytes"].as_u64().unwrap_or_default();
    let size = herdr_bot_daemon::blobs::size(bytes);
    format!("{} ({}, {size})", word(&blob["name"]), word(&blob["mime"]))
}

/// `blob add` and `blob get`: the files of chats, kept by what is in them.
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
        "" => usage("blob needs a subcommand: add or get"),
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
