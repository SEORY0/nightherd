//! `know`: what the person's assistants know (see `memory`).

use super::*;

pub(super) const HELP: &str = "\
What your assistants know
  know list [--bot <id>] [--scope shared|bot|all] [--category <category>]
            [--subject <words>] [--query <words>] [--all] [--pending] [--limit <n>]
                            the shared facts, with --bot also that bot's own
                            notes, the newest first. --scope all: every bot's
                            notes too. --all: with the earlier states of facts
                            that changed. --pending: what waits for you
  know show <id>            one fact, with how it changed over time
  know save <category> <text> [--bot <id>] [--subject <words>] [--kind <word>]
            [--replaces <id>] [--source <where it is from>]
                            one fact. profile (you), rule (how you always want
                            something done), world (people, places,
                            organizations) and project (ongoing work) are known
                            to all bots; bot is a note of --bot's own.
                            --replaces: the newer state of that fact, which is
                            kept with the day it ended. No secrets, and no email
                            addresses, phone numbers or home addresses
  know correct <id> [<text>] [--subject <words>] [--kind <word>] [--category <category>]
                            change a record that was wrong. The mistake is not kept
  know forget <id>          remove a fact and all its earlier states for good.
                            Bots that run now are told not to use it any more;
                            what a harness wrote down of a session stays until
                            that session is started anew
  know history <id>         the states a fact went through, the oldest first
  know accept <id>          let a fact count that waited for you (forget turns
                            it down)
                            (text - reads standard input; after -- a text
                            may begin with dashes)

Search
  search <query> [--scope all|memory|chats|<category>] [--bot <id>]
         [--conv bot:<id>|room:<id>] [--since <day or time>] [--until <day or time>]
         [--literal] [--limit <n>]
                            what is known and what was said in earlier
                            conversations, the best match first: by its words,
                            also when the query is worded differently, and by
                            its meaning if an embedder is set up (see settings).
                            An id or a phrase in \"quotes\" is found word for
                            word and comes first; --literal finds only that.
                            --scope: only memory, only chats, or one category
                            of memory. --bot: what that bot saved, said or was
                            told. --since and --until take 2026-12-22 (UTC) or
                            2026-12-22T09:00:00Z. Each result says where it is:
                            a fact's id, or the conversation and the entry
  summary list <conv> [--limit <n>]
                            what earlier stretches of a conversation were about
                            and what was left open in them, the oldest first.
                            Written in the background; a new session of a bot is
                            told the newest of them
";

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            let values = ["bot", "scope", "category", "subject", "query", "limit"];
            let (_, args) = plain(context, args, [], &values, &["all", "pending"])?;
            let mut request = Request::new("know.list");
            for name in ["bot", "scope", "category", "subject", "query"] {
                request = request.with(name, args.value(name));
            }
            for name in ["all", "pending"] {
                if args.switch(name) {
                    request = request.with(name, true);
                }
            }
            context.show(&numbers(request, &args, &[("limit", "limit")])?, |body| {
                let mut lines: Vec<String> = items(&body["facts"]).map(fact_line).collect();
                if let Some(more) = body["more"].as_u64().filter(|more| *more > 0) {
                    lines.push(format!("({more} more: see --limit)"));
                }
                or_else(lines, "nothing is known")
            })
        }
        "show" | "history" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&Request::new("know.history").with("id", id), |body| {
                or_else(
                    items(&body["history"]).map(fact_line).collect(),
                    "no such fact",
                )
            })
        }
        "save" => {
            let values = ["bot", "subject", "kind", "replaces", "source"];
            let ([category, text], args) =
                worded(context, args, ["category", "text"], &values, &[])?;
            let mut request = Request::new("know.save")
                .with("category", category)
                .with("text", or_stdin(text)?);
            for name in ["bot", "subject", "kind", "replaces"] {
                request = request.with(name, args.value(name));
            }
            request = request.with("outside_source", args.value("source"));
            context.show(&request, |body| {
                let mut line = fact_line(&body["fact"]);
                if body["known"] == true {
                    line.push_str("\n(known already)");
                }
                if let Some(older) = body["replaced"]["id"].as_str() {
                    line.push_str(&format!(
                        "\n(in place of {older}, which is kept as its history)"
                    ));
                }
                line
            })
        }
        "correct" => {
            let values = ["subject", "kind", "category"];
            let mut args = Args::parse(args, &values, &[])?;
            args.positional.extend(args.rest.take().unwrap_or_default());
            context.json |= args.switch("json");
            let (id, text) = match args.positional.as_slice() {
                [id] => (id.clone(), None),
                [id, text] => (id.clone(), Some(or_stdin(text.clone())?)),
                [] => return usage("missing <id>"),
                [_, _, extra, ..] => return usage(format!("unexpected argument {extra:?}")),
            };
            let mut request = Request::new("know.correct")
                .with("id", id)
                .with("text", text);
            for name in values {
                // Given but empty takes it away.
                if let Some(value) = args.value(name) {
                    request = request.with(name, Some(value).filter(|value| !value.is_empty()));
                }
            }
            context.show(&request, |body| fact_line(&body["fact"]))
        }
        "forget" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&Request::new("know.forget").with("id", id), |body| {
                let gone = items(&body["forgotten"])
                    .map(word)
                    .collect::<Vec<_>>()
                    .join(", ");
                let told = items(&body["told"]).map(word).collect::<Vec<_>>();
                match told.is_empty() {
                    true => format!("forgot {gone}"),
                    false => format!(
                        "forgot {gone}; told {} not to use it any more",
                        told.join(", ")
                    ),
                }
            })
        }
        "accept" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&Request::new("know.accept").with("id", id), |body| {
                fact_line(&body["fact"])
            })
        }
        "" => usage("know needs a subcommand"),
        _ => usage(format!("unknown command \"know {action}\"")),
    }
}

/// As `plain`, with what follows `--` as the last of the arguments: a fact or
/// a query may begin with dashes, and a window cannot know that none does.
fn worded<const N: usize>(
    context: &mut Context,
    args: Vec<String>,
    names: [&str; N],
    values: &[&str],
    switches: &[&str],
) -> Result<([String; N], Args)> {
    let mut args = Args::parse(args, values, switches)?;
    args.positional.extend(args.rest.take().unwrap_or_default());
    context.json |= args.switch("json");
    Ok((args.exactly(names)?, args))
}

/// `search`: one search over memory and earlier conversations.
pub(super) fn search(context: &mut Context, args: Vec<String>) -> Result<()> {
    let values = ["scope", "bot", "conv", "since", "until", "limit"];
    let ([query], args) = worded(context, args, ["query"], &values, &["literal"])?;
    let mut request = Request::new("search").with("query", query);
    for name in ["scope", "bot", "conv", "since", "until"] {
        request = request.with(name, args.value(name));
    }
    if args.switch("literal") {
        request = request.with("literal", true);
    }
    let request = by_caller(numbers(request, &args, &[("limit", "limit")])?);
    context.show(&request, |body| {
        let mut lines: Vec<String> = items(&body["results"]).map(result_line).collect();
        if let Some(more) = body["more"].as_u64().filter(|more| *more > 0) {
            lines.push(format!("({more} more: see --limit, or narrow it down)"));
        }
        or_else(lines, "nothing found")
    })
}

/// One result in a line: a fact as `know list` has it, or what was said
/// with where and when.
fn result_line(found: &Value) -> String {
    let exact = if found["exact"] == true { "\t(word for word)" } else { "" };
    if found["kind"] == "fact" {
        return format!("fact\t{}{exact}", fact_line(&found["fact"]));
    }
    let outside = if found["outside"] == true { " (from outside)" } else { "" };
    format!(
        "said\t{}\t{}\t{}\t{}{outside}\t{}{exact}",
        word(&found["conv"]),
        word(&found["entry"]),
        word(&found["at"]),
        word(&found["author"]),
        word(&found["text"]).replace('\n', " ")
    )
}

/// `summary list`: what earlier stretches of a conversation were about.
pub(super) fn summary(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            let ([conv], args) = plain(context, args, ["conv"], &["limit"], &[])?;
            let request = Request::new("summary.list").with("conv", conv);
            let request = by_caller(numbers(request, &args, &[("limit", "limit")])?);
            context.show(&request, |body| {
                let lines = items(&body["summaries"]).map(|summary| {
                    let mut line = format!(
                        "{}-{}\t{} to {}\t{}",
                        summary["from_seq"],
                        summary["to_seq"],
                        word(&summary["from_at"]),
                        word(&summary["to_at"]),
                        word(&summary["text"])
                    );
                    for open in items(&summary["open_threads"]) {
                        line.push_str(&format!("\n  open: {}", word(open)));
                    }
                    line
                });
                or_else(lines.collect(), "nothing was summed up yet")
            })
        }
        "" => usage("summary needs a subcommand"),
        _ => usage(format!("unknown command \"summary {action}\"")),
    }
}

/// One fact in a line: its id, where it belongs, what it says, and what
/// else there is to say of it.
fn fact_line(fact: &Value) -> String {
    let scope = word(&fact["scope"]);
    let category = word(&fact["category"]);
    let place = if scope == "shared" { category } else { scope };
    let mut line = format!("{}\t{place}\t{}", word(&fact["id"]), word(&fact["text"]));
    if let Some(subject) = fact["subject"].as_str() {
        let kind = fact["kind"]
            .as_str()
            .map(|kind| format!(" ({kind})"))
            .unwrap_or_default();
        line.push_str(&format!("\tabout {subject}{kind}"));
    }
    let source = &fact["source"];
    let by = source["by"].as_str().map_or("you".to_owned(), |bot| {
        format!("{bot} ({})", word(&source["kind"]))
    });
    line.push_str(&format!("\tby {by}"));
    if let Some(origin) = source["origin"].as_str() {
        line.push_str(&format!(", from {origin}"));
    }
    line.push_str(&format!("\tsince {}", word(&fact["valid_from"])));
    if let Some(until) = fact["valid_to"].as_str() {
        line.push_str(&format!(" until {until}"));
    }
    if fact["pending"] == true {
        line.push_str("\twaits for you");
    }
    for finding in items(&fact["findings"]) {
        line.push_str(&format!(
            "\n  looks like {} (line {})",
            word(&finding["rule"]),
            finding["line"]
        ));
    }
    line
}
