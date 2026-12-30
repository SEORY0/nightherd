//! `connector`: the apps and MCP servers that bots may use (see
//! `connectors`). All of it is the person's; a bot is refused.
//!
//! A token never passes the daemon or a command line: this reads it from
//! standard input, or from a handoff, and puts it into the vault itself.
//! The same for the client ID and secret of an app that signs in with the
//! browser. The tokens of such a sign-in the daemon gets itself, from the
//! service, and puts into the vault.

use super::*;
use herdr_bot_daemon::connectors::{builtin, secret_name};
use herdr_bot_daemon::vault::{Choice, Vault};

pub(super) const HELP: &str = "\
Connected apps and MCP servers (yours alone; a bot is refused)
  connector list            the plugins there are: whether each is connected, how
                            many tools it has, and which bots have it; and the
                            apps that come with Nightherd and are there to
                            connect: gmail, calendar, drive, notion, github, slack
  connector show <id>
  connector add <id> --url <url>
  connector add <id> -- <program> <args>...
                            add an MCP server of your own: one that answers at a
                            URL (https, or http on this machine), or a program
                            that is started and spoken to on its standard input
                            and output. A program gets only the environment that
                            is named here, never the daemon's
      --name <name>         shown name (default: the id)
      --about <text>        what it is, in a line
      --auth none|bearer    bearer: a token goes with each request to a URL, or
                            to the program in the variable of --token-env.
                            The token is asked for by connector connect and kept
                            in the vault as connector.<id>.token
      --token-env <NAME>    for a program with --auth bearer
      --env <NAME=value>    a variable for the program (repeatable). Not for
                            secrets: those are --secret-env
      --secret-env <NAME>   a variable whose value is a secret (repeatable):
                            store it with connector secret <id> <NAME>
      --header <Name=value> a header for each request to a URL (repeatable).
                            Not for secrets
  connector secret <id> <NAME>
                            store the value of a --secret-env variable in the
                            vault, read from standard input
      [--handoff <id>]      from a handoff instead (see vault handoff)
  connector connect <id>    reach the server and take its list of tools. With
                            --auth bearer the token is read from standard input
                            the first time. The first time it connects, your
                            main bot gets the plugin; other bots get it with
                            connector enable
      [--token]             read a new token although one is stored
      [--handoff <id>]      take the token from a handoff instead
                            An app that comes with Nightherd connects so:
                            github takes a personal access token, as above.
                            notion, gmail, calendar, drive and slack are signed
                            in to in your browser: its address is printed and
                            opened, and the daemon (which has to be running)
                            listens on this machine until the browser comes
                            back, ten minutes at most. Tokens go to the vault
                            and are renewed by the daemon. gmail, calendar,
                            drive (one Google Cloud client for the three) and
                            slack (a Slack app of yours) first ask for the
                            client ID and secret of a client that you made:
                            connector show <id> says how
      [--no-browser]        only print the address
      [--port <n>]          listen there for the browser (slack: 43917, which
                            the Slack app names as http://localhost:43917/callback)
      [--client]            ask for the client ID and secret again
  connector client <id>     store the client ID and secret for such an app:
                            two lines on standard input, the ID and the secret
                            (no second line for a Slack app with PKCE, which
                            has none to give)
      [--handoff <id>]      take the two lines from a handoff instead
  connector signin <id>     only begin the sign-in in the browser and answer
                            with its address at once, for a window that shows
                            it; connector connect does the same and waits
      [--no-browser]        do not open the address
      [--port <n>]          as for connector connect
      [--status]            how far it is instead: none, pending, done or
                            failed, with the plugin as it is now
      [--wait <ms>]         with --status: wait so long for news (20 seconds
                            at most)
      [--cancel]            call it off instead
  connector disconnect <id> sign out: its tools are offered to nobody, and its
                            secrets leave the vault
      [--keep-secrets]      leave them there
  connector remove <id>     disconnect it and forget it, for every bot
  connector tools <id>      its tools, with what each may do by itself (its
                            grade) and what the server says of it (a hint only)
      [--refresh]           ask the server again
  connector grade <id> <tool> read|draft|write|send|destroy|blocked|ask
                            read, draft: run at once. write: the safety review
                            looks at it. destroy, ask: you are asked each time.
                            send: never offered to a bot. blocked: to nobody.
                            A tool that nobody graded counts as ask
  connector grade <id> --default ask|blocked
                            what a tool counts as that nobody graded
  connector grade <id> --outside-reads on|off
                            whether its tools that only read also run in a turn
                            that somebody outside began (default off). Nothing
                            that changes anything runs in such a turn
  connector enable <id> --bot <bot>
  connector disable <id> --bot <bot>
                            which bots may use it
  connector call <id> <tool> [--args '<arguments>']
                            call a tool yourself, with one JSON object of what
                            it takes (- reads standard input)
";

/// Reads the client ID and the client secret of an app of the person's
/// and puts them into the vault: two lines of standard input, or two
/// questions at a terminal. No secret for a public client.
fn store_client(context: &Context, id: &str, name: &str, handoff: Option<&str>) -> Result<()> {
    use std::io::IsTerminal;
    context.ask(&by_caller(Request::new("person.may")))?;
    let lines = |all: String| {
        let mut lines = all.lines().map(str::trim);
        let client = lines.next().unwrap_or_default().to_owned();
        (client, lines.next().unwrap_or_default().to_owned())
    };
    let (client, secret) = match (handoff, std::io::stdin().is_terminal()) {
        (Some(handoff), _) => {
            let vault = Vault::new(&context.home, Choice::Auto);
            lines(vault.handoff_take(handoff).map_err(|e| failed("vault", e))?)
        }
        (None, true) => (
            safety::secret(&format!("client ID for {name}: "))?,
            safety::secret(&format!("client secret for {name} (empty if it has none): "))?,
        ),
        (None, false) => lines(safety::secret("")?),
    };
    if client.is_empty() {
        return Err(failed("invalid", "no client ID was given"));
    }
    let (id_name, secret_name) = builtin::client_names(id);
    let vault = Vault::new(&context.home, Choice::Auto);
    vault.set(&id_name, &client).map_err(|e| failed("vault", e))?;
    context.ask(&by_caller(Request::new("vault.note").with("name", id_name.as_str())))?;
    match secret.is_empty() {
        true => drop(vault.delete(&secret_name).map_err(|e| failed("vault", e))?),
        false => {
            vault.set(&secret_name, &secret).map_err(|e| failed("vault", e))?;
            context.ask(&by_caller(Request::new("vault.note").with("name", secret_name.as_str())))?;
        }
    }
    Ok(())
}

/// Signs in to an app in the person's browser: prints the address, and
/// waits until the daemon says how it ended.
fn sign_in(context: &mut Context, id: &str, args: &Args) -> Result<()> {
    let mut request = Request::new("connector.signin").with("id", id).with("open", !args.switch("no-browser"));
    if let Some(port) = args.value("port") {
        let Ok(port) = port.parse::<u16>() else {
            return usage("--port takes a number");
        };
        request = request.with("port", port);
    }
    let began = context.ask(&by_caller(request))?;
    // Printed at once, and not as the result: the person needs it now.
    let how = match began["opened"] == true {
        true => "Your browser opens this address",
        false => "Open this address in your browser",
    };
    eprintln!("{how} to sign in (this waits for you there, ten minutes at most):\n{}", word(&began["url"]));
    loop {
        let request = Request::new("connector.signin.status").with("id", id).with("wait_ms", 15_000);
        let now = context.ask(&by_caller(request))?;
        match now["state"].as_str() {
            Some("pending") if now["signin"] == began["signin"] => {}
            Some("done") if now["signin"] == began["signin"] => {
                context.print(now, |body| {
                    let plugin = &body["plugin"];
                    let bots: Vec<String> = items(&plugin["bots"]).map(word).collect();
                    let given = match bots.is_empty() {
                        true => String::new(),
                        false => format!("; {} has it", bots.join(", ")),
                    };
                    format!("signed in and connected {}: {} tools{given}", word(&plugin["id"]), plugin["tools"])
                });
                return Ok(());
            }
            Some("failed") if now["signin"] == began["signin"] => {
                return Err(failed("signin", format!("not signed in: {}", word(&now["problem"]))));
            }
            _ => return Err(failed("signin", "another sign-in took this one's place")),
        }
    }
}

fn plugin_line(plugin: &Value) -> String {
    let state = match (plugin["connected"] == true, plugin["problem"].as_str()) {
        (true, _) if plugin["needs_signin"] == true => "needs a new sign-in: connector connect".to_owned(),
        (true, _) => "connected".to_owned(),
        (false, Some(problem)) => format!("not connected: {problem}"),
        (false, None) => "not connected".to_owned(),
    };
    let bots: Vec<String> = items(&plugin["bots"]).map(word).collect();
    let bots = if bots.is_empty() {
        "no bot".to_owned()
    } else {
        format!("for {}", bots.join(", "))
    };
    let ungraded = plugin["unconfirmed"]
        .as_u64()
        .filter(|n| *n > 0)
        .map(|n| format!(", {n} not graded"))
        .unwrap_or_default();
    format!(
        "{}\t{}\t{}\t{}\t{} tools{ungraded}\t{bots}\t{state}",
        word(&plugin["id"]),
        word(&plugin["name"]),
        word(&plugin["transport"]),
        word(&plugin["place"]),
        plugin["tools"],
    )
}

/// The values of an option that may be given more than once.
fn every<'a>(args: &'a Args, name: &'a str) -> impl Iterator<Item = &'a str> {
    args.values
        .iter()
        .filter(move |(known, _)| known == name)
        .map(|(_, value)| value.as_str())
}

/// `NAME=value` words as an object.
fn pairs(args: &Args, name: &str) -> Result<Map<String, Value>> {
    let mut all = Map::new();
    for pair in every(args, name) {
        let Some((key, value)) = pair.split_once('=') else {
            return usage(format!("--{name} takes <name>=<value>"));
        };
        all.insert(key.to_owned(), json!(value));
    }
    Ok(all)
}

/// Reads a secret and puts it into the vault under `name`, and tells the
/// daemon that it is there. The person is asked for first: a bot stores nothing.
fn store(context: &Context, name: &str, handoff: Option<&str>, prompt: &str) -> Result<()> {
    context.ask(&by_caller(Request::new("person.may")))?;
    let vault = Vault::new(&context.home, Choice::Auto);
    let value = match handoff {
        Some(id) => vault.handoff_take(id).map_err(|e| failed("vault", e))?,
        None => safety::secret(prompt)?,
    };
    if value.is_empty() {
        return Err(failed("invalid", "no value on standard input"));
    }
    vault.set(name, &value).map_err(|e| failed("vault", e))?;
    context.ask(&by_caller(Request::new("vault.note").with("name", name)))?;
    Ok(())
}

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&by_caller(Request::new("connector.list")), |body| {
                let mut lines: Vec<String> = items(&body["plugins"]).map(plugin_line).collect();
                lines.extend(items(&body["problems"]).map(|problem| {
                    format!(
                        "{}\tcannot be read: {}",
                        word(&problem["id"]),
                        word(&problem["error"])
                    )
                }));
                lines.extend(items(&body["available"]).map(|plugin| {
                    format!(
                        "{}\t{}\tcomes with Nightherd; not connected: connector connect {}",
                        word(&plugin["id"]),
                        word(&plugin["name"]),
                        word(&plugin["id"])
                    )
                }));
                or_else(lines, "no plugins: add an MCP server with connector add")
            })
        }
        "show" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(
                &by_caller(Request::new("connector.show").with("id", id)),
                |body| format!("{:#}", body["plugin"]),
            )
        }
        "add" => {
            let values = [
                "url",
                "name",
                "about",
                "auth",
                "token-env",
                "env",
                "secret-env",
                "header",
            ];
            let args = Args::parse(args, &values, &[])?;
            context.json |= args.switch("json");
            let [id] = args.exactly(["id"])?;
            let mut request = Request::new("connector.add").with("id", id.as_str());
            for (option, param) in [
                ("url", "url"),
                ("name", "name"),
                ("about", "description"),
                ("auth", "auth"),
                ("token-env", "token_env"),
            ] {
                if let Some(value) = args.value(option) {
                    request = request.with(param, value);
                }
            }
            if let Some(command) = &args.rest {
                request = request.with("command", command.clone());
            }
            let secret: Vec<&str> = every(&args, "secret-env").collect();
            request = request
                .with("env", pairs(&args, "env")?)
                .with("headers", pairs(&args, "header")?)
                .with("secret_env", json!(secret));
            let added = context.ask(&by_caller(request))?;
            // One that needs no secret is reached at once.
            let needs = items(&added["plugin"]["secrets"]).next().is_some();
            if needs {
                context.print(added, |body| {
                    let names: Vec<String> = items(&body["plugin"]["secrets"]).map(|secret| word(&secret["name"])).collect();
                    format!("added {id}. It needs {} in the vault: connector connect {id} asks for a token, connector secret {id} <NAME> for a variable", names.join(", "))
                });
                return Ok(());
            }
            match context.ask(&by_caller(
                Request::new("connector.connect").with("id", id.as_str()),
            )) {
                Ok(connected) => {
                    context.print(connected, connected_line);
                    Ok(())
                }
                Err(Failure::Failed(code, error)) => Err(Failure::Failed(
                    code,
                    format!(
                        "added {id}, but it does not connect yet: {error}. Try connector connect {id} again"
                    ),
                )),
                Err(e) => Err(e),
            }
        }
        "secret" => {
            let ([id, name], args) = plain(context, args, ["id", "NAME"], &["handoff"], &[])?;
            let shown = context.ask(&by_caller(
                Request::new("connector.show").with("id", id.as_str()),
            ))?;
            let secret = secret_name(&id, &format!("env.{name}"));
            if !items(&shown["plugin"]["secrets"]).any(|known| known["name"] == secret.as_str()) {
                return Err(failed(
                    "not_found",
                    format!(
                        "{id} has no secret variable {name}; they are named with connector add --secret-env"
                    ),
                ));
            }
            store(
                context,
                &secret,
                args.value("handoff"),
                &format!("value of {name}: "),
            )?;
            context.print(json!({ "id": id, "name": secret }), |body| {
                format!("stored {} in the vault", word(&body["name"]))
            });
            Ok(())
        }
        "client" => {
            let ([id], args) = plain(context, args, ["id"], &["handoff"], &[])?;
            let shown = context.ask(&by_caller(
                Request::new("connector.show").with("id", id.as_str()),
            ))?;
            if shown["plugin"]["signin"]["client"]["kind"] != "own" {
                return Err(failed(
                    "invalid",
                    format!("{id} does not sign in with a client of your own"),
                ));
            }
            store_client(
                context,
                &id,
                &word(&shown["plugin"]["name"]),
                args.value("handoff"),
            )?;
            context.print(json!({ "id": id }), |_| {
                format!("stored the client for {id} in the vault; sign in with connector connect {id}")
            });
            Ok(())
        }
        "connect" => {
            let ([id], args) = plain(
                context,
                args,
                ["id"],
                &["handoff", "port"],
                &["token", "no-browser", "client"],
            )?;
            let shown = context.ask(&by_caller(
                Request::new("connector.show").with("id", id.as_str()),
            ))?;
            // An app that is signed in to in the browser.
            if shown["plugin"]["auth"] == "oauth" {
                let client = &shown["plugin"]["signin"]["client"];
                if client["kind"] == "own" && (client["id_stored"] != true || args.switch("client")) {
                    eprintln!("{}", word(&shown["plugin"]["setup"]));
                    store_client(context, &id, &word(&shown["plugin"]["name"]), None)?;
                }
                return sign_in(context, &id, &args);
            }
            let token = secret_name(&id, "token");
            let stored = items(&shown["plugin"]["secrets"])
                .find(|known| known["name"] == token.as_str())
                .map(|known| known["stored"] == true);
            match stored {
                // It signs in with a token: asked for when there is none, or a new one is meant.
                Some(stored)
                    if !stored || args.switch("token") || args.value("handoff").is_some() =>
                {
                    store(
                        context,
                        &token,
                        args.value("handoff"),
                        &format!("token for {}: ", word(&shown["plugin"]["name"])),
                    )?;
                }
                None if args.switch("token") || args.value("handoff").is_some() => {
                    return usage(format!(
                        "{id} takes no token: it was added without --auth bearer"
                    ));
                }
                _ => {}
            }
            context.show(
                &by_caller(Request::new("connector.connect").with("id", id)),
                connected_line,
            )
        }
        // The parts of a sign-in one by one, for a window: nothing here waits
        // for the browser.
        "signin" => {
            let ([id], args) = plain(
                context,
                args,
                ["id"],
                &["port", "wait"],
                &["no-browser", "status", "cancel"],
            )?;
            let number = |name: &str| -> Result<Option<u64>> {
                match args.value(name).map(str::parse::<u64>) {
                    None => Ok(None),
                    Some(Ok(number)) => Ok(Some(number)),
                    Some(Err(_)) => usage(format!("--{name} takes a number")),
                }
            };
            let wait = number("wait")?;
            if wait.is_some() && !args.switch("status") {
                return usage("--wait goes with --status");
            }
            if args.switch("cancel") {
                let request = Request::new("connector.signin.cancel").with("id", id);
                return context.show(&by_caller(request), |body| {
                    match body["cancelled"] == true {
                        true => "the sign-in was called off".to_owned(),
                        false => "no sign-in was under way".to_owned(),
                    }
                });
            }
            if args.switch("status") {
                let mut request = Request::new("connector.signin.status").with("id", id);
                if let Some(wait) = wait {
                    request = request.with("wait_ms", wait);
                }
                return context.show(&by_caller(request), |body| {
                    match body["problem"].as_str() {
                        Some(problem) => format!("{}: {problem}", word(&body["state"])),
                        None => word(&body["state"]),
                    }
                });
            }
            let mut request = Request::new("connector.signin")
                .with("id", id)
                .with("open", !args.switch("no-browser"));
            if let Some(port) = number("port")? {
                let Ok(port) = u16::try_from(port) else {
                    return usage("--port takes a number below 65536");
                };
                request = request.with("port", port);
            }
            context.show(&by_caller(request), |body| {
                format!(
                    "open this address in your browser to sign in:\n{}",
                    word(&body["url"])
                )
            })
        }
        "disconnect" => {
            let ([id], args) = plain(context, args, ["id"], &[], &["keep-secrets"])?;
            let request = Request::new("connector.disconnect")
                .with("id", id)
                .with("keep_secrets", args.switch("keep-secrets"));
            context.show(&by_caller(request), |body| {
                let deleted: Vec<String> = items(&body["secrets_deleted"]).map(word).collect();
                match deleted.is_empty() {
                    true => format!("disconnected {}", word(&body["plugin"]["id"])),
                    false => format!(
                        "disconnected {}; deleted from the vault: {}",
                        word(&body["plugin"]["id"]),
                        deleted.join(", ")
                    ),
                }
            })
        }
        "remove" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(
                &by_caller(Request::new("connector.remove").with("id", id)),
                |body| format!("removed {}", word(&body["removed"])),
            )
        }
        "tools" => {
            let ([id], args) = plain(context, args, ["id"], &[], &["refresh"])?;
            let request = Request::new("connector.tools")
                .with("id", id)
                .with("refresh", args.switch("refresh"));
            context.show(&by_caller(request), |body| {
                let line = |tool: &Value| {
                    let graded = if tool["confirmed"] == true {
                        ""
                    } else {
                        " (not graded)"
                    };
                    let hint = tool["hint"]
                        .as_str()
                        .map(|hint| format!("\tthe server says: {hint}"))
                        .unwrap_or_default();
                    let about = word(&tool["description"]);
                    let about = about.lines().next().unwrap_or_default();
                    format!(
                        "{}\t{}{graded}{hint}\t{about}",
                        word(&tool["name"]),
                        word(&tool["grade"])
                    )
                };
                let mut lines: Vec<String> = items(&body["tools"]).map(line).collect();
                let skipped: Vec<String> = items(&body["skipped"]).map(word).collect();
                if !skipped.is_empty() {
                    lines.push(format!(
                        "not offered, since no harness takes such a name or there are too many: {}",
                        skipped.join(", ")
                    ));
                }
                or_else(lines, "no tools: connect it first (connector connect)")
            })
        }
        "grade" => {
            let args = Args::parse(args, &["default", "outside-reads"], &[])?;
            args.no_rest()?;
            context.json |= args.switch("json");
            let mut request = Request::new("connector.grade");
            match args.positional.as_slice() {
                [id] => request = request.with("id", id.as_str()),
                [id, tool, grade] => {
                    request = request
                        .with("id", id.as_str())
                        .with("tool", tool.as_str())
                        .with("grade", grade.as_str())
                }
                _ => {
                    return usage(
                        "connector grade <id> <tool> <grade>, or connector grade <id> --default <grade> | --outside-reads on|off",
                    );
                }
            }
            if let Some(default) = args.value("default") {
                request = request.with("default", default);
            }
            match args.value("outside-reads") {
                Some("on") => request = request.with("outside_reads", true),
                Some("off") => request = request.with("outside_reads", false),
                Some(_) => return usage("--outside-reads takes on or off"),
                None => {}
            }
            context.show(&by_caller(request), |body| {
                let policy = &body["policy"];
                let graded = policy["tools"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(tool, grade)| format!("{tool}\t{}", word(grade)));
                let mut lines: Vec<String> = graded.collect();
                lines.push(format!("anything else\t{}", word(&policy["default_grade"])));
                lines.push(format!(
                    "reading in a turn from outside\t{}",
                    if policy["outside_reads"] == true {
                        "on"
                    } else {
                        "off"
                    }
                ));
                lines.join("\n")
            })
        }
        "enable" | "disable" => {
            let ([id], args) = plain(context, args, ["id"], &["bot"], &[])?;
            let Some(bot) = args.value("bot") else {
                return usage(format!("connector {action} needs --bot <bot>"));
            };
            let request = Request::new(format!("connector.{action}"))
                .with("id", id)
                .with("bot", bot);
            context.show(&by_caller(request), |body| {
                let (id, bot) = (word(&body["id"]), word(&body["bot"]));
                match (body["enabled"] == true, body["connected"] == true) {
                    (true, true) => format!("{bot} may use {id} from its next start on, and at once with find_tool and use_tool"),
                    (true, false) => format!("{bot} may use {id} once it is connected (connector connect {id})"),
                    (false, _) => format!("{bot} no longer has {id}"),
                }
            })
        }
        "call" => {
            let ([id, tool], args) = plain(context, args, ["id", "tool"], &["args"], &[])?;
            let given = match args.value("args") {
                Some(given) => {
                    let given = or_stdin(given.to_owned())?;
                    serde_json::from_str::<Value>(&given)
                        .or_else(|e| usage(format!("--args is not JSON: {e}")))?
                }
                None => json!({}),
            };
            let request = Request::new("connector.call")
                .with("id", id)
                .with("tool", tool)
                .with("arguments", given);
            context.show(&by_caller(request), |body| format!("{:#}", body["result"]))
        }
        "" => usage("connector needs a subcommand"),
        _ => usage(format!("unknown command \"connector {action}\"")),
    }
}

fn connected_line(body: &Value) -> String {
    let plugin = &body["plugin"];
    let bots: Vec<String> = items(&body["enabled_for"]).map(word).collect();
    let given = match bots.is_empty() {
        true => String::new(),
        false => format!("; {} has it now", bots.join(", ")),
    };
    let ungraded = plugin["unconfirmed"].as_u64().filter(|n| *n > 0);
    let ungraded = ungraded.map(|n| format!("\n{n} of them are not graded yet, so a bot is asked about each time: see connector tools {}", word(&plugin["id"])));
    format!(
        "connected {}: {} tools{given}{}",
        word(&plugin["id"]),
        plugin["tools"],
        ungraded.unwrap_or_default()
    )
}
