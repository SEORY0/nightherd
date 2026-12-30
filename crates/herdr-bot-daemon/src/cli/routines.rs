//! `routine`: what bots do by themselves.

use super::*;

pub(super) const HELP: &str = "\
Routines
  routine create <bot> <prompt> --when <when> [options]
                            what the bot does by itself, at a time or after an event
      --when <when>         \"every 30m\", \"@every 2h\", \"09:00\", \"weekdays 09:00\",
                            \"mon,wed 18:00\", cron in your time (\"0 9 * * 1-5\"); once:
                            \"at 2026-12-31 09:00\", \"at 09:00\", \"in 20m\"; in a terminal:
                            \"on done|blocked|error|exited\", \"on label <key>[=<value>]\",
                            with \"of <bot>\" or \"where <key>=<value>\" after it; from
                            outside: \"on slack.message in #releases\",
                            \"on github.pr_opened repo=me/app\",
                            \"on mail.received from=@bank.com\", \"on webhook deploy\"
                            (trigger list has all of them)
      --name <name>         how the lists call it (default: the start of the prompt)
      --tz <zone>           such as Asia/Seoul (default: this machine's)
      --check <script>      a shell script asked first: exit code 0 to go on (the bot
                            sees what it printed), 1 for nothing to do
      --fresh, --no-fresh   in a new session each time, beside the bot's own (default:
                            fresh, where the bot can run beside itself)
      --quiet, --no-quiet   say nothing when nothing is new (default: quiet)
      --expires-at <time>   when it is over: \"2026-12-31\" or \"2026-12-31 18:00\"
      --max-runs <n>        after so many runs it is over (a single time has one)
      --deliver-to <where>  where its reports go: dm (default), origin, room:<id>, or
                            channel:<link> (a linked channel of the bot's; there it
                            waits for you unless the link has --notices)
      --debounce <time>     how long events from outside are gathered into one run
                            (default 5s)
      --no-notify, --notify no notification when a run ends
      --retries <n>         more attempts after a failure (default 1)
      --grace <time>        how late it may start after the machine was off (default 1h)
      --cooldown <time>     the least time between two starts (default 0, after events
                            5m, after events from outside 1m)
      --max-per-day <n>     (default 300, after events 20, from outside 50)
  routine propose <bot> <prompt> --when <when> [the same options]
                            for bots: it waits until you approve it
  routine change <id> [the same options, and --prompt <prompt>]
                            what is left out stays; --expires-at \"\" and --max-runs 0
                            take the end away. A bot changes its own, in a turn you began
      --pause, --resume, --delete
                            instead of options
  routine update <id> [the same options, and --prompt <prompt>]
                            the same, for you alone
  routine list [--bot <bot>]
  routine show <id> [--limit <n>]
                            with its last runs
  routine approve <id>      accept what a bot proposed
  routine pause <id>
  routine resume <id>
  routine run <id>          now, whatever the time and the limits
  routine stop <id>         take back the run under way
  routine delete <id>
  routine preview <when> [--tz <zone>]
                            its next times
  routine notices           what your screen should tell you, once (for the app)
  trigger list [--bot <bot>]
                            what a routine can follow: times, terminals, and events from
                            outside with their filters, and whether the app they come
                            from is connected (and turned on for the bot)
  trigger emit <source> <event> [--id <ext_id>] [--json <payload>]
                            say that something happened outside, in place of its source:
                            trigger emit github pr_opened --id pr-7 --json '{\"repo\":\"me/app\"}'.
                            It is recorded once per id; the routines that wait for it
                            run once for all that comes together. Yours alone, not a bot's
";

/// The last one only for `update` and `change`.
const VALUES: [&str; 13] =
    ["when", "name", "tz", "check", "retries", "grace", "cooldown", "max-per-day", "expires-at", "max-runs", "deliver-to", "debounce", "prompt"];
const SWITCHES: [&str; 6] = ["fresh", "no-fresh", "quiet", "no-quiet", "notify", "no-notify"];
/// What `change` does instead of changing settings.
const ACTIONS: [&str; 3] = ["pause", "resume", "delete"];

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let one = |body: &Value| routine_line(&body["routine"]);
    match action {
        "create" | "propose" => {
            let ([bot, prompt], args) = plain(context, args, ["bot", "prompt"], &[&VALUES[..12], &["client-id"]].concat(), &SWITCHES)?;
            if args.value("when").is_none() {
                return usage("say when with --when");
            }
            // Named here, so a transport that has to ask twice makes it once.
            let key = args.value("client-id").map_or_else(|| new_message_id(time::now_ms()), str::to_owned);
            let request = Request::new(format!("routine.{action}")).with("bot", bot).with("prompt", or_stdin(prompt)?).with("client_id", key);
            context.show(&by_caller(settings(request, &args)?), one)?;
            if context.direct.get() && !context.json {
                eprintln!("nightherd-botd: no daemon runs to start it; start one with nightherd-botd core ensure");
            }
            Ok(())
        }
        "update" => {
            let ([id], args) = plain(context, args, ["id"], &VALUES, &SWITCHES)?;
            context.show(&by_caller(settings(Request::new("routine.update").with("id", id), &args)?), one)
        }
        "change" => {
            let ([id], args) = plain(context, args, ["id"], &VALUES, &[&SWITCHES[..], &ACTIONS[..]].concat())?;
            let mut actions = ACTIONS.into_iter().filter(|action| args.switch(action));
            let request = Request::new("routine.change").with("id", id);
            let request = match (actions.next(), actions.next()) {
                (Some(_), Some(_)) => return usage("say one of --pause, --resume and --delete"),
                (Some(action), None) => request.with("action", action),
                (None, _) => request,
            };
            context.show(&by_caller(settings(request, &args)?), |body| match body["deleted"].as_str() {
                Some(id) => format!("deleted {id}"),
                None => one(body),
            })
        }
        "list" => {
            let (_, args) = plain(context, args, [], &["bot"], &[])?;
            let request = Request::new("routine.list").with("bot", args.value("bot"));
            context.show(&request, |body| or_else(items(&body["routines"]).map(routine_line).collect(), "no routines"))
        }
        "show" => {
            let ([id], args) = plain(context, args, ["id"], &["limit"], &[])?;
            let request = numbers(Request::new("routine.show").with("id", id), &args, &[("limit", "limit")])?;
            context.show(&request, |body| {
                let runs: Vec<_> = items(&body["runs"]).map(run_line).collect();
                let mut routine = body["routine"].clone();
                routine.as_object_mut().map(|routine| routine.remove("last_run"));
                format!("{}\n\n{}", fields(&routine), or_else(runs, "no runs yet"))
            })
        }
        "approve" | "pause" | "resume" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new(format!("routine.{action}")).with("id", id)), one)
        }
        "run" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("routine.run").with("id", id)), |body| run_line(&body["run"]))
        }
        "stop" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("routine.stop").with("id", id)), |body| match body["stopped"].as_u64() {
                Some(0) => "nothing is under way".into(),
                _ => "stopped".into(),
            })
        }
        "delete" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("routine.delete").with("id", id)), |body| format!("deleted {}", word(&body["deleted"])))
        }
        "preview" => {
            let ([when], args) = plain(context, args, ["when"], &["tz"], &[])?;
            let request = Request::new("routine.preview").with("when", when).with("time_zone", args.value("tz"));
            context.show(&request, |body| match body["event"] == true {
                true => "when it happens".into(),
                false if body["once"] == true => format!("once: {}", items(&body["next"]).map(word).collect::<Vec<_>>().join("\n")),
                false => items(&body["next"]).map(word).collect::<Vec<_>>().join("\n"),
            })
        }
        "notices" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("routine.notices"), |body| {
                let line = |n: &Value| format!("{}\t{}\t{}\t{}", word(&n["kind"]), word(&n["bot"]), word(&n["name"]), word(&n["text"]));
                items(&body["notices"]).map(line).collect::<Vec<_>>().join("\n")
            })
        }
        "" => usage("routine needs a subcommand"),
        _ => usage(format!("unknown command \"routine {action}\"")),
    }
}

fn settings(mut request: Request, args: &Args) -> Result<Request> {
    for (option, param) in [("when", "when"), ("name", "name"), ("tz", "time_zone"), ("check", "check"), ("prompt", "prompt")] {
        if let Some(value) = args.value(option) {
            request = request.with(param, or_stdin(value.to_owned())?);
        }
    }
    for (option, param) in [("expires-at", "expires_at"), ("deliver-to", "deliver_to")] {
        if let Some(value) = args.value(option) {
            request = request.with(param, value);
        }
    }
    request = numbers(request, args, &[("retries", "retries"), ("max-per-day", "max_per_day"), ("max-runs", "max_runs")])?;
    for (option, param) in [("grace", "grace_s"), ("cooldown", "cooldown_s"), ("debounce", "debounce_s")] {
        if let Some(value) = args.value(option) {
            request = request.with(param, seconds(option, value)?);
        }
    }
    for name in ["fresh", "quiet", "notify"] {
        let (yes, no) = (args.switch(name), args.switch(&format!("no-{name}")));
        if yes || no {
            request = request.with(name, yes);
        }
    }
    Ok(request)
}

/// `90s`, `5m`, `2h`, `1d`, or seconds.
pub(super) fn seconds(option: &str, text: &str) -> Result<u64> {
    let (number, unit) = match text.char_indices().last() {
        Some((at, 's')) => (&text[..at], 1),
        Some((at, 'm')) => (&text[..at], 60),
        Some((at, 'h')) => (&text[..at], 3_600),
        Some((at, 'd')) => (&text[..at], 86_400),
        _ => (text, 1),
    };
    let seconds = number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit));
    seconds.map_or_else(|| usage(format!("--{option} needs a time such as 5m or 2h")), Ok)
}

fn routine_line(routine: &Value) -> String {
    let mut line = format!(
        "{}\t{}\t{}\t{}\t{}",
        word(&routine["id"]), word(&routine["bot"]), word(&routine["state"]), word(&routine["when"]), word(&routine["name"])
    );
    if routine["next_at"].is_string() {
        line.push_str(&format!("\tnext {}", word(&routine["next_at"])));
    }
    if let Some(left) = routine["runs_left"].as_u64() {
        line.push_str(&format!("\t{left} runs left"));
    }
    if routine["expires_at"].is_string() {
        line.push_str(&format!("\tuntil {}", word(&routine["expires_at"])));
    }
    if let Some(to) = routine["deliver_to"].as_str().filter(|to| *to != "dm") {
        line.push_str(&format!("\tto {to}"));
    }
    line
}

fn run_line(run: &Value) -> String {
    let mut line = format!("{}\t{}\t{}", word(&run["due_at"]), word(&run["cause"]), word(&run["state"]));
    if run["count"].as_u64().unwrap_or(1) > 1 {
        line.push_str(&format!(" ({} times)", run["count"]));
    }
    if run["nothing_new"] == true {
        line.push_str("\tnothing new");
    }
    if let Some(events) = run["events"].as_array().filter(|events| events.len() > 1) {
        line.push_str(&format!("\t{} events", events.len()));
    }
    if let Some(to) = run["delivered_to"].as_str().filter(|to| *to != "dm") {
        line.push_str(&format!("\tto {to}"));
    }
    for part in ["error", "answer"] {
        if let Some(text) = run[part].as_str() {
            line.push_str(&format!("\t{}", text.lines().next().unwrap_or_default()));
        }
    }
    line
}

/// `trigger`: what routines can follow, and events from outside by hand.
pub(super) fn trigger(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            let (_, args) = plain(context, args, [], &["bot"], &[])?;
            let request = by_caller(Request::new("trigger.list").with("bot", args.value("bot")));
            context.show(&request, |body| {
                let line = |trigger: &Value| {
                    let mut line = format!("{}\t{}\t{}", word(&trigger["kind"]), word(&trigger["format"]), word(&trigger["description"]));
                    if trigger["app"].is_string() {
                        let state = match (trigger["connected"] == true, trigger["enabled"].as_bool()) {
                            (false, _) => "not connected",
                            (true, Some(false)) => "connected, not turned on for this bot",
                            (true, _) => "connected",
                        };
                        line.push_str(&format!("\t{}: {state}", word(&trigger["app"])));
                    }
                    line
                };
                items(&body["triggers"]).map(line).collect::<Vec<_>>().join("\n")
            })
        }
        "emit" => {
            let ([source, event], args) = plain(context, args, ["source", "event"], &["id", "json"], &[])?;
            let mut request = Request::new("trigger.emit").with("source", source).with("event", event).with("ext_id", args.value("id"));
            if let Some(payload) = args.value("json") {
                let payload: Value = match serde_json::from_str(&or_stdin(payload.to_owned())?) {
                    Ok(payload) => payload,
                    Err(e) => return usage(format!("--json needs a JSON object: {e}")),
                };
                request = request.with("payload", payload);
            }
            context.show(&by_caller(request), |body| match body["duplicate"] == true {
                true => "known already; nothing was recorded".into(),
                false => {
                    let routines: Vec<_> = items(&body["routines"]).map(word).collect();
                    let waits = if routines.is_empty() { "no routine waits for it".to_owned() } else { format!("for {}", routines.join(", ")) };
                    format!("recorded {}\t{waits}", word(&body["event"]["id"]))
                }
            })
        }
        "" => usage("trigger needs a subcommand"),
        _ => usage(format!("unknown command \"trigger {action}\"")),
    }
}
