//! `tool`: what a bot can do with the daemon, run from a shell. The tools are
//! those of `tools::catalog`, as `mcp` has them for a harness.

use super::*;
use herdr_bot_daemon::settings::Settings;
pub(super) use herdr_bot_daemon::tools::catalog;

pub(super) fn run(context: &mut Context, args: Vec<String>) -> Result<()> {
    // --json takes the arguments here, so the line is read by hand.
    let (mut words, mut given, mut bot) = (Vec::new(), None, None);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.strip_prefix("--").map(|flag| flag.split_once('=')) {
            Some(Some((name, value))) => (name.to_owned(), Some(value.to_owned())),
            Some(None) => (arg[2..].to_owned(), None),
            None => {
                words.push(arg);
                continue;
            }
        };
        let place = match name.as_str() {
            "json" => &mut given,
            "bot" => &mut bot,
            // After it, words may begin with dashes.
            "" if inline.is_none() => {
                words.extend(args.by_ref());
                break;
            }
            _ => return usage(format!("unknown option {arg:?}")),
        };
        let listing = name == "json" && words.first().is_none_or(|word| word == "list");
        match inline.or_else(|| if listing { None } else { args.next() }) {
            Some(value) => *place = Some(value),
            // `tool list --json`, as every other command has it.
            None if listing => context.json = true,
            None => return usage(format!("--{name} needs a value")),
        }
    }
    let Some((name, words)) = words.split_first() else {
        return usage("tool needs the name of a tool, or list");
    };
    if name == "list" {
        if !words.is_empty() || given.is_some() {
            return usage("tool list takes nothing");
        }
        let coding =
            Settings::load(&context.home).is_ok_and(|settings| settings.coding.agent.is_some());
        let mut lines = catalog::all()
            .iter()
            // One under an earlier name still works, and is not shown.
            .filter(|tool| !catalog::EARLIER.contains(&tool.name))
            .map(catalog::Tool::line)
            .collect::<Vec<_>>();
        let mut tools = catalog::listed(coding, true);
        // And the tools of the apps that are connected for the bot that asks,
        // or that the person names.
        let me = context.ask(&Request::new("whoami")).ok();
        let me = me.as_ref().filter(|me| me["who"] == "bot").and_then(|me| me["id"].as_str());
        if let Some(bot) = bot.as_deref().or(me)
            && let Ok(offered) = context.ask(&by_caller(Request::new("connector.offer").with("bot", bot)))
        {
            for tool in items(&offered["tools"]) {
                let takes = tool["inputSchema"]["properties"].as_object().into_iter().flatten();
                let takes = takes.map(|(name, _)| name.as_str()).collect::<Vec<_>>().join(" ");
                let about = word(&tool["description"]);
                lines.push(format!("{}\t{takes}\t{}", word(&tool["name"]), about.lines().next().unwrap_or_default()));
            }
            if offered["many"] == true {
                lines.push(format!("({} tools of connected apps are not listed one by one: find_tool looks them up, use_tool calls one)", offered["count"]));
            }
            if let (Some(tools), Some(offered)) = (tools.as_array_mut(), offered["tools"].as_array()) {
                tools.extend(offered.iter().cloned());
            }
        }
        context.print(json!({ "tools": tools }), |_| {
            lines.join("\n")
        });
        return Ok(());
    }
    // A tool of a connected app, <app>__<tool>: what it takes is its server's to say.
    if catalog::is_connector_tool(name) {
        let given = match given {
            Some(_) if !words.is_empty() => {
                return usage("the arguments are either --json or words, not both");
            }
            Some(json) => {
                let given: Value = serde_json::from_str(&or_stdin(json)?)
                    .or_else(|e| usage(format!("--json is not JSON: {e}")))?;
                if !given.is_object() {
                    return usage("--json takes one object with the arguments");
                }
                given
            }
            None => {
                let mut given = Map::new();
                for word in words {
                    let Some((key, value)) = word.split_once('=') else {
                        return usage(format!("{word:?} is not <argument>=<value>; a longer call is easier with --json"));
                    };
                    // Nothing here says what the tool takes: what reads as JSON is JSON, the rest text.
                    let value = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
                    given.insert(key.to_owned(), value);
                }
                Value::Object(given)
            }
        };
        let bot = calling_bot(context, bot.as_deref(), "tool")?;
        return call(context, name, &given, &bot);
    }
    let Some(tool) = catalog::find(name) else {
        return usage(format!(
            "unknown tool {name:?}; see nightherd-botd tool list"
        ));
    };
    let given = match given {
        Some(_) if !words.is_empty() => {
            return usage("the arguments are either --json or words, not both");
        }
        Some(json) => {
            let json = or_stdin(json)?;
            let given: Value = serde_json::from_str(&json)
                .or_else(|e| usage(format!("--json is not JSON: {e}")))?;
            if !given.is_object() {
                return usage("--json takes one object with the arguments");
            }
            given
        }
        None => catalog::arguments(&tool, words).or_else(usage)?,
    };
    if let Some(missing) = tool
        .required
        .iter()
        .find(|name| given.get(**name).is_none_or(Value::is_null))
    {
        return usage(format!("{name} needs {missing}"));
    }
    let bot = calling_bot(context, bot.as_deref(), "tool")?;
    call(context, name, &given, &bot)
}

/// The bot a tool is run for: the one that calls, as the daemon sees it, or
/// the one the person names.
pub(super) fn calling_bot(context: &Context, named: Option<&str>, command: &str) -> Result<String> {
    let me = context.ask(&Request::new("whoami"))?;
    match (me["who"].as_str(), me["id"].as_str(), named) {
        (Some("bot"), Some(id), None) => Ok(id.to_owned()),
        (Some("bot"), Some(id), Some(named)) if id == named => Ok(id.to_owned()),
        (Some("bot"), Some(id), Some(named)) => Err(failed(
            "not_allowed",
            format!("{id} can only do this as itself, not as {named}"),
        )),
        (Some("subagent"), ..) => Err(failed(
            "not_allowed",
            "these are for bots, not for a subagent; report to the bot that started you",
        )),
        (_, _, Some(named)) => Ok(named.to_owned()),
        _ => usage(format!(
            "{command} is for a bot to run; for yourself, say which with --bot <id>"
        )),
    }
}

/// What tells the daemon that `bot` used a tool, for the bot's chat: nothing
/// else shows what a bot in a terminal does with the daemon. None for a bot in
/// a session, whose harness reports its tools itself, for `reply`, and for
/// a `say`, `attach`, `card` or `react` that worked: the chat has what they did. The daemon
/// keeps it only from the bot itself: what you run for a bot is not what the
/// bot did.
pub(super) fn note(name: &str, given: &Value, bot: &str, ok: bool, output: &str, began: Instant) -> Option<Request> {
    let in_session = std::env::var(herdr_bot_daemon::service::SESSION_VARIABLE).is_ok_and(|session| !session.is_empty());
    let shows_itself = ok && catalog::SHOWS_ITSELF.contains(&name);
    if in_session || name == catalog::REPLY || shows_itself {
        return None;
    }
    let ms = began.elapsed().as_millis() as u64;
    let request = Request::new("tool.note").with("bot", bot).with("tool", name).with("args", given.clone());
    Some(by_caller(request.with("ok", ok).with("output", output).with("ms", ms)))
}

/// Runs one tool for `bot` and prints what the bot is told of it.
pub(super) fn call(context: &Context, name: &str, given: &Value, bot: &str) -> Result<()> {
    let Some(request) = catalog::request(name, given, bot) else {
        return usage(format!(
            "unknown tool {name:?}; see nightherd-botd tool list"
        ));
    };
    let began = Instant::now();
    let asked = context.ask(&request);
    let said = match &asked {
        Ok(body) => (true, catalog::said(name, body, bot)),
        Err(Failure::Usage(e) | Failure::Failed(_, e)) => (false, e.clone()),
    };
    if let Some(note) = note(name, given, bot, said.0, &said.1, began) {
        // The tool is run either way.
        let _ = context.ask(&note);
    }
    let body = asked?;
    let text = said.1;
    context.print(
        json!({ "tool": name, "text": text, "result": body }),
        |_| text.clone(),
    );
    Ok(())
}
