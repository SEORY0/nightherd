//! `soul`, `memory`, `skill` and `change`.

use super::*;

pub(super) const HELP: &str = "\
Memory and skills
  soul show|write <bot> [<text>]
                            who the bot is: its SOUL.md
  memory show|write <bot> [<text>]
                            its own notes as one page, a line each. Writing it
                            adds the lines that are new and forgets those that
                            are gone (see know, which has all of memory)
  memory propose <bot> --add <line>
                            one note of its own, as the bot saves it (the tool
                            remember does the same, and files it too)
  skill list <bot>          its own, your shared ones, those of its connected
                            apps, and those of its packs. By one name, its own
                            comes first, then a shared one, then an app's
  skill show <bot> <name> [--file <path>]
                            one SKILL.md, to read before using it, or a file beside it
  skill write|propose <bot> <name> <text>
                            add or replace one; the text has to start with a
                            name and a description between --- lines
  skill delete <bot> <name>
  skill shared list         the skills that all of your bots have: yours alone,
                            in .shared/skills/<name>/SKILL.md of the bot home
  skill shared show <name> [--file <path>]
  skill shared write <name> <text>
                            add or replace one. A bot cannot: what it suggests
                            waits for you (change approve --shared)
  skill shared delete <name>
                            with all that is in its folder
  skill share <bot> <name>  make one of a bot's own skills a shared one, with
                            the files beside it. The bot's own is removed, so
                            that it reads the shared one too
      [--keep]              leave the bot's own, which still comes first for it
      [--force]             replace a shared one of that name that says
                            something else
  change list <bot> [--pending] [--limit <n>]
                            what was changed, by whom, and what waits for you
  change show <bot> <id>    with the text before and after
  change approve|reject <bot> <id>
      [--shared]            approve a skill that a bot suggested as a shared one
                            of all your bots, in place of that bot's own
      [--replace]           with --shared: replace a shared one of that name
                            that says something else
  change undo <bot> <id>|soul|memory|skill:<name>
                            one change, or the newest to that file
      [--force]             approve or undo although the file changed since
                            (text - reads standard input)
";

pub(super) fn run(context: &mut Context, group: &str, action: &str, args: Vec<String>) -> Result<()> {
    match (group, action) {
        ("soul" | "memory", "show") => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(&Request::new(format!("{group}.show")).with("bot", bot), |body| {
                let mut text = word(&body["text"]);
                if body["held"] == true {
                    text.push_str("\n(the file was edited since and that waits for the person: see change list --pending)");
                }
                or_else(vec![text].into_iter().filter(|t| !t.is_empty()).collect(), "(empty)")
            })
        }
        ("soul" | "memory", "write") => {
            let (request, _) = with_text(context, args, &format!("{group}.write"), ["bot"], &["summary"])?;
            context.show(&by_caller(request), changed)
        }
        ("memory", "propose") => {
            let adds = args.iter().take_while(|a| *a != "--").any(|a| a == "--add" || a.starts_with("--add="));
            if adds {
                let ([bot], args) = plain(context, args, ["bot"], &["add", "summary"], &[])?;
                let request = Request::new("memory.propose").with("bot", bot);
                let request = request.with("add", args.value("add")).with("summary", args.value("summary"));
                return context.show(&request, changed);
            }
            let (request, _) = with_text(context, args, "memory.propose", ["bot"], &["summary"])?;
            context.show(&request, changed)
        }
        ("skill", "list") => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(&Request::new("skill.list").with("bot", bot), |body| {
                let line = |s: &Value, from: Option<String>| {
                    let marks = from.into_iter().chain((s["on_request"] == true).then(|| "only when asked for".into())).collect::<Vec<String>>();
                    let marks = if marks.is_empty() { String::new() } else { format!("\t({})", marks.join(", ")) };
                    format!("{}\t{}{marks}", word(&s["name"]), word(&s["description"]))
                };
                let skills = items(&body["skills"]).map(|s| line(s, None));
                let shared = items(&body["shared"]).map(|s| line(s, Some("shared".into())));
                let unusable = items(&body["shared_problems"]).map(|p| format!("{}\tshared, broken: {}", word(&p["id"]), word(&p["error"])));
                let brought = items(&body["plugin"]).map(|s| line(s, Some(format!("from the app {}", word(&s["plugin"])))));
                let unread = items(&body["plugin_problems"]).map(|p| format!("{}\tof an app, broken: {}", word(&p["id"]), word(&p["error"])));
                let packs = items(&body["packs"]).flat_map(|pack| items(&pack["skills"]).map(move |s| line(s, Some(format!("from {}", word(&pack["id"]))))));
                let held = items(&body["held"]).map(|name| format!("{}\theld back until the person looks at it", word(name)));
                let broken = items(&body["problems"]).map(|p| format!("{}\tbroken: {}", word(&p["id"]), word(&p["error"])));
                or_else(skills.chain(held).chain(broken).chain(shared).chain(unusable).chain(brought).chain(unread).chain(packs).collect(), "no skills")
            })
        }
        ("skill", "show") => {
            let ([bot, name], args) = plain(context, args, ["bot", "name"], &["file"], &[])?;
            context.show(&Request::new("skill.show").with("bot", bot).with("name", name).with("file", args.value("file")), page)
        }
        ("skill", "write" | "propose") => {
            let (request, _) = with_text(context, args, &format!("skill.{action}"), ["bot", "name"], &["summary"])?;
            context.show(&if action == "write" { by_caller(request) } else { request }, changed)
        }
        ("skill", "delete") => {
            let ([bot, name], _) = plain(context, args, ["bot", "name"], &[], &[])?;
            context.show(&by_caller(Request::new("skill.delete").with("bot", bot).with("name", name)), changed)
        }
        ("skill", "shared") => shared(context, args),
        ("skill", "share") => {
            let ([bot, name], args) = plain(context, args, ["bot", "name"], &[], &["keep", "force"])?;
            let request = Request::new("skill.share").with("bot", bot).with("name", name);
            let request = request.with("keep", args.switch("keep")).with("force", args.switch("force"));
            context.show(&by_caller(request), |body| {
                let own = if body["change"].is_object() { "its own was removed" } else { "its own stays, and comes first for it" };
                format!("{} is a shared skill of all bots now, at {}; {own}", word(&body["name"]), word(&body["path"]))
            })
        }
        ("change", "list") => {
            let ([bot], args) = plain(context, args, ["bot"], &["limit"], &["pending"])?;
            let mut request = Request::new("change.list").with("bot", bot);
            if args.switch("pending") {
                request = request.with("state", "pending");
            }
            context.show(&numbers(request, &args, &[("limit", "limit")])?, |body| {
                or_else(items(&body["changes"]).map(change_line).collect(), "no changes")
            })
        }
        ("change", "show") => {
            let ([bot, id], _) = plain(context, args, ["bot", "id"], &[], &[])?;
            context.show(&Request::new("change.show").with("bot", bot).with("id", id), |body| {
                let change = &body["change"];
                let text = |key: &str| change[key].as_str().unwrap_or("(no file)").trim_end().to_owned();
                format!("{}\n\nBefore:\n{}\n\nAfter:\n{}", change_line(change), text("before"), text("after"))
            })
        }
        ("change", "approve" | "reject") => {
            let switches: &[&str] = if action == "approve" { &["force", "replace", "shared"] } else { &[] };
            let ([bot, id], args) = plain(context, args, ["bot", "id"], &[], switches)?;
            let mut request = Request::new(format!("change.{action}")).with("bot", bot).with("id", id);
            for switch in ["force", "replace", "shared"] {
                if args.switch(switch) {
                    request = request.with(switch, true);
                }
            }
            context.show(&by_caller(request), changed)
        }
        ("change", "undo") => {
            let ([bot, what], args) = plain(context, args, ["bot", "change or subject"], &[], &["force"])?;
            let which = if what.starts_with("c-") { "id" } else { "subject" };
            let request = Request::new("change.undo").with("bot", bot).with(which, what);
            context.show(&by_caller(request.with("force", args.switch("force"))), changed)
        }
        (_, "") => usage(format!("{group} needs a subcommand")),
        _ => usage(format!("unknown command \"{group} {action}\"")),
    }
}

/// `skill shared ...`: the person's skills that every bot has.
fn shared(context: &mut Context, mut args: Vec<String>) -> Result<()> {
    let action = if args.is_empty() { String::new() } else { args.remove(0) };
    match action.as_str() {
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("skill.shared.list"), |body| {
                let skills = items(&body["skills"]).map(|s| format!("{}\t{}", word(&s["name"]), word(&s["description"])));
                let broken = items(&body["problems"]).map(|p| format!("{}\tbroken: {}", word(&p["id"]), word(&p["error"])));
                or_else(skills.chain(broken).collect(), "no shared skills")
            })
        }
        "show" => {
            let ([name], args) = plain(context, args, ["name"], &["file"], &[])?;
            context.show(&Request::new("skill.shared.show").with("name", name).with("file", args.value("file")), page)
        }
        "write" => {
            let (request, _) = with_text(context, args, "skill.shared.write", ["name"], &[])?;
            context.show(&by_caller(request), |body| {
                let how = if body["replaced"] == true { "changed" } else { "added" };
                format!("{how} the shared skill {}, at {}", word(&body["name"]), word(&body["path"]))
            })
        }
        "delete" => {
            let ([name], _) = plain(context, args, ["name"], &[], &[])?;
            context.show(&by_caller(Request::new("skill.shared.delete").with("name", name)), |body| format!("deleted the shared skill {}", word(&body["deleted"])))
        }
        "" => usage("skill shared needs a subcommand: list, show, write or delete"),
        _ => usage(format!("unknown command \"skill shared {action}\"")),
    }
}

/// `<names...> <text>` as a request.
fn with_text<const N: usize>(
    context: &mut Context,
    args: Vec<String>,
    op: &str,
    names: [&str; N],
    values: &[&str],
) -> Result<(Request, Args)> {
    let mut args = Args::parse(args, values, &[])?;
    context.json |= args.switch("json");
    args.positional.extend(args.rest.take().unwrap_or_default());
    let Some(text) = args.positional.pop().filter(|_| args.positional.len() >= N) else {
        let given = args.positional.len();
        return usage(format!("missing <{}>", names.get(given + 1).unwrap_or(&"text")));
    };
    let given = args.exactly(names)?;
    let mut request = Request::new(op).with("text", or_stdin(text)?);
    for (name, value) in names.iter().zip(given) {
        request = request.with(name, value);
    }
    for name in values {
        request = request.with(name, args.value(name));
    }
    Ok((request, args))
}

/// A skill with what belongs to it, or a file that it names.
pub(super) fn page(body: &Value) -> String {
    let mut text = word(&body["text"]).trim_end().to_owned();
    if let Some(note) = body["note"].as_str() {
        text = format!("{}\n\n---\n\n{text}", note.trim_end());
    }
    let files = items(&body["files"]).map(word).collect::<Vec<_>>();
    if !files.is_empty() {
        text = format!("{text}\n\nFiles beside it:\n{}", files.join("\n"));
    }
    text
}

fn change_line(change: &Value) -> String {
    let mut line = format!(
        "{}\t{}\t{}\t{}\tby {}",
        word(&change["id"]), word(&change["updated_at"]), word(&change["state"]), word(&change["subject"]), word(&change["from"]),
    );
    for key in ["append", "summary"] {
        if let Some(text) = change[key].as_str() {
            line.push_str(&format!("\t{}", text.lines().next().unwrap_or_default()));
        }
    }
    for finding in items(&change["findings"]) {
        line.push_str(&format!("\n  looks like {} (line {})", word(&finding["rule"]), finding["line"]));
    }
    line
}

fn changed(body: &Value) -> String {
    change_line(&body["change"])
}
