//! `overview`, `activity`, `settings`, `compact` and `autostart`: what goes on
//! while nobody looks, and that it goes on.

use super::*;

pub(super) const HELP: &str = "\
Background
  overview                  everything at one look: bots, rooms, routines, jobs under
                            way, channels, and what waits for you
  activity [options]        what was done lately, the latest first
      --bot <bot>           by one bot
      --since <time>        such as 2026-12-22T09:00:00.000Z
      --limit <n>           (default 50)
  settings show
  settings set keep-awake <off|working|always>
                            whether the machine may fall asleep by itself: never
                            while a bot works, or not while the daemon runs
  settings set primary <bot|none>
                            the bot you talk to first: it knows the others and
                            passes work on to them
  settings set coding-agent <harness|none>
                            who does the coding work that bots hand over:
                            claude, codex, grok or another of `harness list`
                            (none: the bot's own program)
  settings set subagents <auto|adapter|terminal>
                            how the jobs that bots hand over run: without a
                            terminal wherever the harness has an adapter, always
                            in a terminal, or (auto) without one only where that
                            was tried with a real account
  settings set projects <folder>... | none
  settings set coding-autonomy <ask|edits|auto>
                            what it may do in those folders without asking you
  settings set coding-packs <pack>... | none
                            skills of the app that it works with: see library
  settings set coding-cloud <on|off>
                            whether bots may send work in those folders to a cloud
                            session of Claude Code, which goes on while this
                            machine is off. Experimental, and off by default
  settings set coding-cloud-public <owner>/<repo>... | none
                            public repositories on GitHub that work may go to
                            the cloud for all the same. Any other public one is
                            refused, as is one whose visibility cannot be found
                            out: everybody could read what a session pushes
  settings set embedder none | ollama <model> [<url>] | command <program> [<argument>...]
                            the model for searching by meaning, on this machine:
                            an Ollama (default http://127.0.0.1:11434) or a
                            program of yours that reads {\"model\", \"input\": [texts]}
                            and prints {\"embeddings\": [[numbers]]}. Never a
                            service elsewhere. none (default): search goes by
                            words, with common Korean paraphrases
  settings embedder [--url <url>]
                            whether search goes by meaning, and what there is
                            on this machine to turn that on with: the embedding
                            models of the Ollama here, those for many languages
                            first, and what to install when there is none
  settings set summaries <on|off>
                            whether summaries of conversations are written in the
                            background (default on)
  compact [--bot <id>] [--force]
                            make the logs of conversations shorter and remove the
                            files of chats that nothing names any more. The daemon
                            does this by itself for logs that grew long: the newest
                            500 entries, everything of the last 30 days and whatever
                            still waits for you stay. --bot: only that bot's log and
                            chat. --force: also logs that are not long yet, and
                            files that were added within the last hour
  autostart on              start the daemon when you log in, and again if it ends
      [--print]             only print what the system would be told
  autostart off             (a running daemon goes on)
  autostart status
";

pub(super) fn overview(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    context.show(&Request::new("overview"), |body| {
        let mut lines: Vec<String> = items(&body["bots"])
            .map(|bot| {
                let last = &bot["last"];
                let last = if last.is_object() { format!("{}: {}", word(&last["from"]), word(&last["text"])) } else { "nothing said yet".into() };
                format!("{}\t{}\t{last}", word(&bot["id"]), word(&bot["name"]))
            })
            .collect();
        lines.extend(items(&body["tasks"]).map(|task| format!("under way\t{}\t{}", word(&task["bot"]), word(&task["title"]))));
        lines.extend(items(&body["waiting"]).map(|item| format!("waits for you\t{}", activity_line(item))));
        or_else(lines, "no bots; make one with nightherd-botd bot create <id>")
    })
}

pub(super) fn activity(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["bot", "since", "limit"], &[])?;
    let request = Request::new("activity").with("bot", args.value("bot")).with("since", args.value("since"));
    context.show(&numbers(request, &args, &[("limit", "limit")])?, |body| {
        or_else(items(&body["activity"]).map(activity_line).collect(), "nothing yet")
    })
}

/// The model for the search by meaning, in a line.
fn embedder_line(embedder: &Value) -> String {
    match embedder["kind"].as_str() {
        Some("ollama") => format!("ollama {} at {}", word(&embedder["model"]), word(&embedder["url"])),
        Some("command") => format!("command {}", items(&embedder["command"]).map(word).collect::<Vec<_>>().join(" ")),
        _ => "none (search goes by words)".into(),
    }
}

fn activity_line(item: &Value) -> String {
    let words = ["at", "kind", "bot", "state", "title", "text"].map(|key| item[key].as_str().unwrap_or_default());
    words.into_iter().filter(|word| !word.is_empty()).collect::<Vec<_>>().join("\t")
}

pub(super) fn settings(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let shown = |body: &Value| {
        let (settings, coding) = (&body["settings"], &body["settings"]["coding"]);
        let or = |value: &Value, none: &str| if value.is_null() { none.to_owned() } else { word(value) };
        let projects: Vec<_> = items(&coding["projects"]).map(word).collect();
        let lines = [
            ("keep-awake", word(&settings["keep_awake"])),
            ("primary", or(&settings["primary"], "none")),
            ("coding-agent", or(&coding["agent"], "none (the bot's own program)")),
            ("projects", or_else(projects, "none").replace('\n', "\n          ")),
            ("coding-autonomy", word(&coding["autonomy"])),
            ("coding-packs", or_else(items(&coding["packs"]).map(word).collect(), "none").replace('\n', ", ")),
            ("coding-cloud", if coding["cloud"] == true { "on" } else { "off" }.into()),
            ("coding-cloud-public", or_else(items(&coding["cloud_public"]).map(word).collect(), "none").replace('\n', ", ")),
            ("subagents", or(&settings["subagents"], "auto")),
            ("embedder", embedder_line(&settings["embedder"])),
            ("summaries", if settings["summaries_off"] == true { "off" } else { "on" }.into()),
        ];
        lines.map(|(name, value)| format!("{name}: {value}")).join("\n")
    };
    match action {
        "show" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("settings.show"), shown)
        }
        "set" => {
            // These two take as many as there are.
            if let Some(name) = args.first().filter(|name| ["projects", "coding-packs", "coding-cloud-public"].contains(&name.as_str())).cloned() {
                let args = Args::parse(args, &[], &[])?;
                context.json |= args.switch("json");
                if args.positional.len() < 2 {
                    let what = match name.as_str() {
                        "projects" => "folders",
                        "coding-packs" => "packs",
                        _ => "repositories as <owner>/<repo>",
                    };
                    return usage(format!("settings set {name} needs {what}, or none"));
                }
                let given = args.positional[1..].iter().filter(|given| *given != "none");
                let request = Request::new("settings.update");
                let request = if name == "projects" {
                    let folders = given.map(std::path::absolute).collect::<std::io::Result<Vec<_>>>();
                    request.with("projects", json!(folders.map_err(|e| failed("invalid", e))?))
                } else if name == "coding-packs" {
                    request.with("coding_packs", json!(given.collect::<Vec<_>>()))
                } else {
                    request.with("coding_cloud_public", json!(given.collect::<Vec<_>>()))
                };
                return context.show(&by_caller(request), shown);
            }
            // The embedder is a kind and what that kind needs.
            if args.first().is_some_and(|name| name == "embedder") {
                let mut args = Args::parse(args, &[], &[])?;
                context.json |= args.switch("json");
                args.positional.extend(args.rest.take().unwrap_or_default());
                let words: Vec<&str> = args.positional[1..].iter().map(String::as_str).collect();
                let embedder = match words.as_slice() {
                    ["none"] => Value::Null,
                    ["ollama", model] => json!({ "kind": "ollama", "model": model, "url": "http://127.0.0.1:11434" }),
                    ["ollama", model, url] => json!({ "kind": "ollama", "model": model, "url": url }),
                    ["command", program, more @ ..] => {
                        let command: Vec<&str> = [*program].into_iter().chain(more.iter().copied()).collect();
                        json!({ "kind": "command", "command": command })
                    }
                    _ => return usage("settings set embedder needs none, ollama <model> [<url>], or command <program> [<argument>...]"),
                };
                return context.show(&by_caller(Request::new("settings.update").with("embedder", embedder)), shown);
            }
            let ([name, value], _) = plain(context, args, ["name", "value"], &[], &[])?;
            if name == "summaries" {
                let on = match value.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return usage("settings set summaries needs on or off"),
                };
                return context.show(&by_caller(Request::new("settings.update").with("summaries", on)), shown);
            }
            if name == "coding-cloud" {
                let on = match value.as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return usage("settings set coding-cloud needs on or off"),
                };
                return context.show(&by_caller(Request::new("settings.update").with("coding_cloud", on)), shown);
            }
            let (param, value) = match name.as_str() {
                "keep-awake" => ("keep_awake", Some(value)),
                "primary" => ("primary", Some(value).filter(|value| value != "none")),
                "coding-agent" => ("coding_agent", Some(value).filter(|value| value != "none")),
                "coding-autonomy" => ("coding_autonomy", Some(value)),
                "subagents" => ("subagents", Some(value)),
                _ => return usage(format!("unknown setting {name:?}; there are keep-awake, primary, coding-agent, projects, coding-autonomy, coding-packs, coding-cloud, coding-cloud-public, subagents, embedder and summaries")),
            };
            context.show(&by_caller(Request::new("settings.update").with(param, value)), shown)
        }
        "embedder" => {
            let (_, args) = plain(context, args, [], &["url"], &[])?;
            let request = Request::new("embedder.status").with("url", args.value("url"));
            context.show(&by_caller(request), |body| {
                let ollama = &body["ollama"];
                let names = |list: &Value| or_else(items(list).map(word).collect(), "none").replace('\n', ", ");
                let state = match (body["on"] == true, &body["ready"]) {
                    (false, _) => "off (search goes by words)".to_owned(),
                    (true, Value::Bool(false)) => format!("on, but not ready: {}", embedder_line(&body["embedder"])),
                    (true, _) => format!("on: {}", embedder_line(&body["embedder"])),
                };
                let mut lines = vec![
                    format!("search by meaning: {state}"),
                    format!("ollama at {}: {}", word(&ollama["url"]), if ollama["running"] == true { "runs" } else { "does not answer" }),
                    format!("embedding models: {}", names(&ollama["models"])),
                    format!("for many languages: {}", names(&ollama["multilingual"])),
                    format!("vectors: {} of {} texts", body["vectors"], body["texts"]),
                ];
                if let Some(model) = body["suggested"]["model"].as_str().filter(|_| body["on"] != true) {
                    lines.push(format!("turn it on with: nightherd-botd settings set embedder ollama {model}"));
                }
                lines.extend(["problem", "needs"].iter().filter_map(|key| body[*key].as_str().map(str::to_owned)));
                lines.join("\n")
            })
        }
        "" => usage("settings needs a subcommand"),
        _ => usage(format!("unknown command \"settings {action}\"")),
    }
}

/// `compact`: the logs of conversations made shorter, and the files of chats that nothing names removed.
pub(super) fn compact(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["bot"], &["force"])?;
    let mut request = Request::new("maintenance.compact").with("bot", args.value("bot"));
    if args.switch("force") {
        request = request.with("force", true);
    }
    context.show(&by_caller(request), |body| {
        let size = herdr_bot_daemon::blobs::size;
        let mut lines: Vec<String> = items(&body["logs"])
            .map(|log| {
                let (before, after) = (log["bytes_before"].as_u64().unwrap_or_default(), log["bytes_after"].as_u64().unwrap_or_default());
                format!("{} {}: {} -> {}, {} older entries removed", word(&log["log"]), word(&log["id"]), size(before), size(after), log["trimmed"])
            })
            .collect();
        if lines.is_empty() {
            lines.push("no log needed compacting".into());
        }
        let blobs = &body["blobs"];
        let files = body["reclaimed_files"].as_u64().unwrap_or_default();
        lines.push(match files {
            0 => "no files of chats to remove".to_owned(),
            _ => format!("{files} files of chats removed that nothing names any more"),
        });
        if let Some(waiting) = blobs["waiting"].as_u64().filter(|waiting| *waiting > 0) {
            lines.push(format!("{waiting} more are too new to be removed yet (--force removes them now)"));
        }
        lines.push(format!("reclaimed: {}", size(body["reclaimed_bytes"].as_u64().unwrap_or_default())));
        lines.extend(items(&body["problems"]).map(|problem| format!("problem: {}", word(problem))));
        lines.join("\n")
    })
}

pub(super) fn autostart(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let print = |context: &Context| {
        let status = autostart::status(&context.home);
        let line = match (status.supported, status.enabled) {
            (false, _) => "not built for this system yet",
            (_, true) => "on: the daemon starts when you log in",
            (_, false) => "off",
        };
        context.print(json!({ "autostart": status }), |_| line.into());
        Ok(())
    };
    match action {
        "status" => {
            plain(context, args, [], &[], &[])?;
            print(context)
        }
        "on" => {
            let (_, args) = plain(context, args, [], &[], &["print"])?;
            let exe = std::env::current_exe().map_err(|e| failed("io", e))?;
            // Only when it was named: core's place may change with an update.
            let plan = autostart::plan(&context.home, &exe, context.hc.as_deref()).map_err(service_failure)?;
            if args.switch("print") {
                let files: Vec<_> = plan.files.iter().map(|(path, text)| json!({ "path": path, "text": text })).collect();
                let text: Vec<_> = plan.files.iter().map(|(path, text)| format!("{}\n\n{text}", path.display())).collect();
                context.print(json!({ "files": files }), |_| text.join("\n"));
                return Ok(());
            }
            the_person_asks(context)?;
            autostart::enable(&plan).map_err(service_failure)?;
            print(context)
        }
        "off" => {
            plain(context, args, [], &[], &[])?;
            the_person_asks(context)?;
            autostart::disable(&context.home).map_err(service_failure)?;
            print(context)
        }
        "" => usage("autostart needs a subcommand"),
        _ => usage(format!("unknown command \"autostart {action}\"")),
    }
}

/// These change the person's system, not the daemon's files, so the daemon
/// only says whether the caller may.
fn the_person_asks(context: &Context) -> Result<()> {
    context.ask(&by_caller(Request::new("person.may"))).map(drop)
}
