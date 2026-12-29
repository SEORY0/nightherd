//! Bots in a terminal whose program is not claude or codex: a command of the
//! person's own that reports nothing, and a harness from the registry.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::Rig;
use herdr_bot_daemon::core::{Interrupted, Report, Status};
use herdr_bot_daemon::harness::terminal::StopTimes;
use herdr_bot_daemon::service::TerminalTimes;
use herdr_bot_daemon::{Service, ServiceOptions};
use serde_json::{Value, json};

/// A screen has to stand still this long before a silent program gets its
/// first message, and this long before its turn is taken for over.
const SETTLE: u64 = 1_000;
const STILL: u64 = 5_000;
const GRACE: u64 = 500;

/// A rig whose looks at terminals are short, on the tests' clock. Stopping
/// goes by the real one.
fn rig() -> Rig {
    let mut rig = Rig::new();
    reopen(&mut rig);
    rig
}

fn reopen(rig: &mut Rig) {
    rig.service = None;
    let options = ServiceOptions {
        terminal: TerminalTimes {
            settle: Duration::from_millis(SETTLE),
            turn_still: Duration::from_millis(STILL),
            reply_grace: Duration::from_millis(GRACE),
            start_grace: Duration::from_millis(2 * GRACE),
            stop: StopTimes {
                deadline: Duration::from_secs(2),
                still: Duration::from_millis(20),
                poll: Duration::from_millis(5),
            },
        },
        ..rig.options()
    };
    let service = Service::open(&rig.home(), rig.core.clone(), options).unwrap();
    rig.service = Some(Arc::new(service));
}

/// A program of the person's own, which reports nothing.
fn silent(rig: &Rig, id: &str) -> String {
    rig.ok(
        "bot.create",
        json!({"id": id, "harness": "mine", "command": ["agent"]}),
    );
    started(rig, id)
}

/// The bot's terminal, started and left as it is: nothing says what it is at.
fn started(rig: &Rig, id: &str) -> String {
    let started = rig.ok("bot.start", json!({"id": id}));
    started["terminal"]["address"].as_str().unwrap().to_owned()
}

/// A harness that the person added to the registry.
fn harness(rig: &Rig, id: &str, terminal: Value) {
    let file = json!({"argv": [id], "terminal": terminal});
    rig.write(format!(".shared/harnesses/{id}.json"), &file.to_string());
}

fn send(rig: &Rig, bot: &str, text: &str) -> String {
    let sent = rig.ok("message.send", json!({"bot": bot, "text": text}));
    sent["message"]["message_id"].as_str().unwrap().to_owned()
}

fn flush(rig: &Rig, bot: &str) -> String {
    let flushed = json!(rig.service().flush_bot(bot, true).unwrap());
    flushed["outcome"].as_str().unwrap().to_owned()
}

/// What `bot.status` says of the bot's terminal.
fn terminal(rig: &Rig, bot: &str) -> Value {
    rig.ok("bot.status", json!({"id": bot}))["terminal"].clone()
}

fn replies(rig: &Rig, bot: &str) -> Vec<Value> {
    let history = rig.ok("history.list", json!({"bot": bot}));
    let entries = history["entries"].as_array().unwrap().iter();
    let replies =
        entries.filter(|entry| entry["event"] == "replied" && entry["message"]["kind"] == "reply");
    replies.map(|entry| entry["message"].clone()).collect()
}

fn queued(rig: &Rig, bot: &str) -> Vec<Value> {
    let all = rig.ok("queue.list", json!({"bot": bot}));
    all["messages"].as_array().unwrap().clone()
}

fn last(rig: &Rig, address: &str) -> String {
    rig.core.received(address).pop().unwrap()
}

/// Gets the silent program in `address` its first message.
fn settle(rig: &Rig, bot: &str) {
    assert_eq!(flush(rig, bot), "not_ready");
    rig.advance(SETTLE);
}

#[test]
fn a_program_that_reports_nothing_gets_its_messages_and_its_turn_is_followed() {
    let rig = rig();
    let t = silent(&rig, "a");
    let id = send(&rig, "a", "hi");
    // It may still be starting: nothing is typed until its screen stood still.
    assert_eq!(flush(&rig, "a"), "not_ready");
    assert_eq!(
        (
            &terminal(&rig, "a")["status"],
            &terminal(&rig, "a")["reported_status"]
        ),
        (&json!("unknown"), &json!("unknown"))
    );
    rig.core.print(&t, "Welcome.\n");
    rig.advance(SETTLE);
    assert_eq!(flush(&rig, "a"), "not_ready"); // it wrote something meanwhile
    rig.advance(SETTLE);
    assert_eq!(flush(&rig, "a"), "delivered");

    // What it is told of itself is not typed: the terminal is told where it is.
    let typed = last(&rig, &t);
    let told = rig.tmp.path().join(".state/context/a.md");
    assert!(
        typed.contains(&format!(
            "Read the file {} before you go on.",
            told.display()
        )),
        "{typed}"
    );
    assert!(typed.len() < 600 && typed.ends_with("\n\nhi") && !typed.contains("# How you work"));
    let guide = std::fs::read_to_string(told).unwrap();
    assert!(guide.starts_with("# How you work\n") && guide.contains(" tool <name> --json "));

    // The daemon typed to it, so it knows that it works; core still knows nothing.
    let now = terminal(&rig, "a");
    assert_eq!(
        (
            &now["status"],
            &now["source"],
            &now["reported_status"],
            &now["turn"]
        ),
        (
            &json!("working"),
            &json!("tracked"),
            &json!("unknown"),
            &json!(id)
        )
    );
    assert_eq!(now["capabilities"]["status"], "inferred", "{now}");
    let listed = rig.ok("bot.list", json!({}))["bots"][0]["terminal"].clone();
    assert_eq!(
        listed,
        json!({"address": t, "status": "working", "source": "tracked", "turn": id})
    );
    // What others write waits for the end of its turn.
    rig.ok("bot.create", json!({"id": "b"}));
    rig.ok("dm", json!({"from": "b", "to": "a", "text": "psst"}));
    assert_eq!(flush(&rig, "a"), "not_ready");

    // It hands in its answer, and that ends the turn.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Hello.", "current": true}),
    );
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["source"], &now["turn"]),
        (&json!("idle"), &json!("tracked"), &Value::Null)
    );
    let said = replies(&rig, "a");
    assert_eq!(
        (said.len(), &said[0]["text"], &said[0]["screen"]),
        (1, &json!("Hello."), &Value::Null)
    );
    assert_eq!(flush(&rig, "a"), "delivered");
    assert_eq!(last(&rig, &t), "[dm from b] psst");
}

#[test]
fn a_turn_without_an_answer_leaves_what_the_terminal_showed() {
    let rig = rig();
    let t = silent(&rig, "a");
    rig.core.print(&t, "Welcome.\n> ");
    send(&rig, "a", "What is six times seven?");
    settle(&rig, "a");
    assert_eq!(flush(&rig, "a"), "delivered");
    rig.core.print(&t, "Thinking...\n");
    rig.advance(STILL - 1);
    assert_eq!(terminal(&rig, "a")["status"], "working");
    rig.core.print(&t, "It is 42.\n> ");
    assert_eq!(terminal(&rig, "a")["status"], "working");
    rig.advance(STILL - 1);
    assert_eq!(terminal(&rig, "a")["status"], "working");
    rig.advance(1);
    // Its screen stood still: a guess, and said to be one.
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["source"]),
        (&json!("idle"), &json!("inferred"))
    );
    let said = replies(&rig, "a");
    assert_eq!(said.len(), 1, "{said:?}");
    let text = said[0]["text"].as_str().unwrap();
    assert!(
        text.contains("It is 42.")
            && !text.contains("six times seven")
            && !text.contains("Welcome"),
        "{text}"
    );
    assert_eq!(said[0]["screen"], true);
    // Once.
    rig.advance(STILL);
    terminal(&rig, "a");
    assert_eq!(replies(&rig, "a").len(), 1);

    // It is no answer to another bot: that one is told that there was none.
    rig.ok("bot.create", json!({"id": "b"}));
    rig.ok(
        "dm",
        json!({"from": "b", "to": "a", "text": "And eight times eight?", "ask": true}),
    );
    assert_eq!(flush(&rig, "a"), "delivered");
    rig.core.print(&t, "64, I think.\n> ");
    rig.service().terminals_tend();
    rig.advance(STILL);
    rig.service().terminals_tend();
    assert_eq!(replies(&rig, "a").len(), 2);
    let back = queued(&rig, "b");
    let text = back[0]["text"].as_str().unwrap();
    assert!(
        text.contains("without handing in an answer") && !text.contains("64"),
        "{text}"
    );
}

#[test]
fn a_program_that_reports_its_status_is_believed_and_its_screen_kept() {
    let rig = rig();
    let t = silent(&rig, "a");
    rig.core.set_status(&t, Status::Idle);
    send(&rig, "a", "Go");
    assert_eq!(flush(&rig, "a"), "delivered");
    rig.core.print(&t, "Done: 3 files.\n");
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["source"]),
        (&json!("working"), &json!("reported"))
    );
    assert_eq!(now["capabilities"]["status"], "reported", "{now}");
    // It says that it is done. Its answer may still be on its way.
    rig.core.set_status(&t, Status::Idle);
    assert_eq!(terminal(&rig, "a")["status"], "idle");
    assert!(replies(&rig, "a").is_empty());
    rig.advance(GRACE);
    rig.service().terminals_tend();
    let said = replies(&rig, "a");
    assert_eq!(
        (said.len(), &said[0]["text"], &said[0]["screen"]),
        (1, &json!("Done: 3 files."), &json!(true))
    );

    // What it says of its work is passed on.
    let report = Report {
        kind: Some("question".into()),
        msg: Some("Which file?".into()),
        title: Some("Renaming".into()),
        progress: Some(40),
        ..Report::default()
    };
    rig.core.report(&t, Status::Blocked, report);
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["kind"], &now["msg"]),
        (&json!("blocked"), &json!("question"), &json!("Which file?"))
    );
    assert_eq!(
        (&now["title"], &now["progress"]),
        (&json!("Renaming"), &json!(40))
    );
    // Nobody knows which keys answer it there, so it shows, and is answered in the terminal.
    let waiting = rig.ok("approval.list", json!({"bot": "a"}))["approvals"].clone();
    assert_eq!(
        (
            &waiting[0]["id"],
            &waiting[0]["kind"],
            &waiting[0]["reason"],
            &waiting[0]["keys"]
        ),
        (
            &json!("terminal:a"),
            &json!("question"),
            &json!("Which file?"),
            &json!(false)
        )
    );
    assert_eq!(
        rig.ask(
            "approval.decide",
            json!({"id": "terminal:a", "allow": true})
        ),
        Err("not_supported".into())
    );
    assert!(rig.core.state().terminals[&t].keys.is_empty());

    // claude's own hook reports its answers: its screen is never taken for one.
    rig.ok("bot.create", json!({"id": "c"}));
    let c = rig.start("c");
    send(&rig, "c", "Go");
    assert_eq!(flush(&rig, "c"), "delivered");
    rig.core.print(&c, "Some output.\n");
    rig.core.set_status(&c, Status::Idle);
    assert_eq!(terminal(&rig, "c")["status"], "idle");
    rig.advance(10 * STILL);
    rig.service().terminals_tend();
    assert_eq!(terminal(&rig, "c")["turn"], Value::Null);
    assert!(replies(&rig, "c").is_empty());
}

#[test]
fn the_persons_message_stops_work_that_cannot_take_it() {
    let rig = rig();
    let t = silent(&rig, "a");
    send(&rig, "a", "Count to a million");
    settle(&rig, "a");
    assert_eq!(flush(&rig, "a"), "delivered");
    rig.core.print(&t, "1 2 3\n");
    rig.core.state().terminals.get_mut(&t).unwrap().when_stopped = "^C\n(stopped)\n".into();
    rig.core.state().terminals.get_mut(&t).unwrap().on_interrupt = Interrupted::Unknown;

    // Typed at once, not at the next look: its work is stopped for it.
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "Stop at ten instead"}),
    );
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    assert_eq!(rig.core.state().terminals[&t].interrupts, 1);
    let typed = last(&rig, &t);
    assert!(
        typed.starts_with("[nightherd] This message came while you were working, and stopped you.")
            && typed.ends_with("Stop at ten instead"),
        "{typed}"
    );
    // What it had on its screen when it was stopped is no answer.
    assert!(replies(&rig, "a").is_empty());
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["turn"]),
        (&json!("working"), &sent["message"]["message_id"])
    );

    // A core from before it could stop work ends nothing for a message: it waits, as it did.
    rig.core.state().old = true;
    let sent = rig.ok("message.send", json!({"bot": "a", "text": "Or at five"}));
    assert_eq!(
        (&sent["delivery"], &sent["message"]["state"]),
        (&Value::Null, &json!("queued"))
    );
    assert_eq!(flush(&rig, "a"), "not_ready");
    assert_eq!(rig.core.state().terminals[&t].interrupts, 1);
    rig.core.state().old = false;
    // Its terminal ends.
    rig.core.state().terminals.remove(&t);

    // A new one is started for it, and is told what was said in the old one.
    assert_eq!(flush(&rig, "a"), "starting");
    let new = rig.ok("bot.status", json!({"id": "a"}))["terminal"]["address"].clone();
    let new = new.as_str().unwrap();
    assert_ne!(new, t);
    settle(&rig, "a");
    assert_eq!(flush(&rig, "a"), "delivered");
    let typed = last(&rig, new);
    assert!(
        typed.starts_with(
            "[nightherd] This terminal is new, but your conversation with the person is not."
        ) && typed.contains("Stop at ten instead")
            && typed.ends_with("Or at five"),
        "{typed}"
    );
    // Once.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Ok.", "current": true}),
    );
    send(&rig, "a", "Thanks");
    assert_eq!(flush(&rig, "a"), "delivered");
    assert_eq!(last(&rig, new), "Thanks");
}

#[test]
fn a_message_too_long_to_type_goes_as_a_file() {
    let rig = rig();
    let t = silent(&rig, "a");
    let long = "word ".repeat(10_000);
    send(&rig, "a", &long);
    settle(&rig, "a");
    assert_eq!(flush(&rig, "a"), "delivered");
    let typed = last(&rig, &t);
    assert!(
        typed.len() < 1_000 && typed.starts_with("[nightherd] This message is too long to type"),
        "{typed}"
    );
    // Core put it beside the terminal. All of it is there, with what was to come before it.
    let (terminal, file) = rig.core.state().puts[0].clone();
    assert_eq!(terminal, t);
    assert!(typed.contains(&file.display().to_string()), "{typed}");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(
        text.starts_with("[nightherd] Who you are") && text.contains(long.trim_end()),
        "{}",
        &text[..200]
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let inbox = rig.tmp.path().join(".state/inbox/a");
        assert_eq!(
            std::fs::metadata(inbox).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Read.", "current": true}),
    );

    // A core that cannot put files leaves it where the daemon wrote it.
    rig.core.state().old = true;
    send(&rig, "a", &long);
    assert_eq!(flush(&rig, "a"), "delivered");
    let typed = last(&rig, &t);
    let inbox = rig.tmp.path().join(".state/inbox/a");
    assert!(typed.contains(&inbox.display().to_string()), "{typed}");
    assert_eq!(rig.core.state().puts.len(), 1);

    // Nothing is left of it once the bot is gone.
    rig.ok("bot.delete", json!({"id": "a", "kill_terminal": true}));
    assert!(!inbox.exists());
    assert!(!rig.tmp.path().join(".state/terminals/a.json").exists());
}

#[test]
fn a_bot_calls_harmless_tools_from_its_answer_once_the_person_said_so() {
    let rig = rig();
    let t = silent(&rig, "a");
    rig.ok("bot.create", json!({"id": "b", "about": "Finds papers"}));
    let block =
        "Let me look.\n```nightherd-tool\n{\"tool\": \"list_bots\", \"arguments\": {}}\n```\n";

    // Off by default: what it writes is text.
    rig.ok("bot.reply", json!({"bot": "a", "text": block}));
    assert!(
        replies(&rig, "a")[0]["text"]
            .as_str()
            .unwrap()
            .contains("nightherd-tool")
    );
    assert!(queued(&rig, "a").is_empty());
    let told = rig.ok("context.show", json!({"bot": "a"}))["text"].to_string();
    assert!(!told.contains("nightherd-tool"), "{told}");

    // Only the person turns it on, and not for a bot without a terminal.
    assert_eq!(
        rig.ask(
            "bot.update",
            json!({"id": "a", "reply_tools": true, "caller": t})
        ),
        Err("not_allowed".into())
    );
    assert_eq!(
        rig.ask(
            "bot.create",
            json!({"id": "s", "driver": "structured", "reply_tools": true})
        ),
        Err("invalid".into())
    );
    let updated = rig.ok("bot.update", json!({"id": "a", "reply_tools": true}));
    assert_eq!(updated["bot"]["reply_tools"], true);
    let told = rig.ok("context.show", json!({"bot": "a"}))["text"].to_string();
    assert!(
        told.contains("```nightherd-tool") && told.contains("list_bots"),
        "{told}"
    );
    assert!(!told.contains(" tool <name> --json "), "{told}");

    // The call is taken out of the answer, and what it returned is its next message.
    rig.ok("bot.reply", json!({"bot": "a", "text": block}));
    let said = replies(&rig, "a");
    assert_eq!((said.len(), &said[1]["text"]), (2, &json!("Let me look.")));
    let waiting = queued(&rig, "a");
    assert_eq!((waiting.len(), &waiting[0]["kind"]), (1, &json!("tool")));
    let returned = waiting[0]["text"].as_str().unwrap();
    assert!(
        returned.starts_with("[nightherd] What the tools in your answer returned:")
            && returned.contains("- list_bots: ")
            && returned.contains("Finds papers"),
        "{returned}"
    );

    // What needs the person's word anywhere else is not run from an answer, and a block that is no call says so.
    let more = "```nightherd-tool\n{\"tool\": \"task\", \"arguments\": {\"prompt\": \"rm -rf\", \"description\": \"x\"}}\n```\n\
                ```nightherd-tool\nnot json\n```\n";
    let done = rig.ok("bot.reply", json!({"bot": "a", "text": more}));
    assert_eq!(done["accepted"], "tools");
    assert_eq!(replies(&rig, "a").len(), 2);
    let returned = queued(&rig, "a")[1]["text"].as_str().unwrap().to_owned();
    assert!(
        returned.contains("- task: not run: ") && returned.contains("- not run: "),
        "{returned}"
    );
    assert_eq!(rig.ok("task.list", json!({}))["tasks"], json!([]));

    // Also from what its terminal showed; and it does not go on calling forever.
    settle(&rig, "a");
    for turn in 0..3 {
        assert_eq!(flush(&rig, "a"), "delivered", "{turn}");
        rig.core.print(&t, block);
        rig.service().terminals_tend();
        rig.advance(STILL);
        rig.service().terminals_tend();
    }
    let returned = queued(&rig, "a").pop().unwrap()["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        returned.contains("turns in a row began with what tools returned"),
        "{returned}"
    );
    let said = replies(&rig, "a");
    assert!(
        said.len() > 2
            && said[1..]
                .iter()
                .all(|reply| !reply["text"].as_str().unwrap().contains("```")),
        "{said:?}"
    );
}

#[test]
fn a_harness_of_the_registry_is_started_typed_to_and_stopped_as_it_says() {
    let rig = rig();
    let known = json!({
        "ready": "^> ?$",
        "mcp_config_option": "--mcp-config",
        "steer_while_working": true,
        "resume_args": ["--resume", "{session}"],
        "approval_keys": {"allow": ["y"], "deny": ["n", "enter"]},
    });
    harness(&rig, "tui", known);
    rig.ok(
        "bot.create",
        json!({"id": "a", "harness": "tui", "driver": "terminal"}),
    );
    let t = started(&rig, "a");

    // It has the daemon's tools by MCP, `reply` among them, and is told so.
    let argv = rig.core.state().terminals[&t].launch.argv.clone();
    let config = rig.tmp.path().join(".state/harness/a.mcp.json");
    assert_eq!(argv, ["tui", "--mcp-config", config.to_str().unwrap()]);
    let servers: Value = serde_json::from_str(&std::fs::read_to_string(&config).unwrap()).unwrap();
    let server = &servers["mcpServers"]["herdr"];
    let args: Vec<&str> = server["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(args[2..], ["mcp", "a", "--reply"], "{server}");
    let told = rig.ok("context.show", json!({"bot": "a"}))["text"].to_string();
    assert!(
        !told.contains(" tool <name> --json ") && told.contains("- reply: "),
        "{told}"
    );
    assert_eq!(terminal(&rig, "a")["capabilities"]["tools"], "mcp");

    // It takes messages once it shows its prompt, however long that takes.
    send(&rig, "a", "hi");
    rig.core.print(&t, "Loading...\n");
    rig.advance(3 * SETTLE);
    assert_eq!(flush(&rig, "a"), "not_ready");
    rig.core.print(&t, "> ");
    assert_eq!(flush(&rig, "a"), "delivered");
    assert_eq!(terminal(&rig, "a")["source"], "tracked");

    // The person's words go into its work at once, and nothing is stopped for them.
    let sent = rig.ok("message.send", json!({"bot": "a", "text": "and be brief"}));
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    assert_eq!(last(&rig, &t), "and be brief");
    let state = rig.core.state();
    assert_eq!(
        (
            state.terminals[&t].interrupts,
            state.terminals[&t].keys.len()
        ),
        (0, 0)
    );
    drop(state);

    // Its prompt is back: the turn is over, and that is known, not guessed.
    rig.core.print(&t, "Hello!\n> ");
    let now = terminal(&rig, "a");
    assert_eq!(
        (&now["status"], &now["source"]),
        (&json!("idle"), &json!("tracked"))
    );
    let said = replies(&rig, "a");
    assert_eq!(
        (said.len(), &said[0]["text"], &said[0]["screen"]),
        (1, &json!("Hello!"), &json!(true))
    );
    // More than the message that began it went into that turn.
    assert!(
        said[0]["client_id"]
            .as_str()
            .unwrap()
            .starts_with("follows:"),
        "{said:?}"
    );

    // What it asks is answered with the keys that the person said it takes.
    let report = Report {
        kind: Some("permission".into()),
        msg: Some("Run make?".into()),
        ..Report::default()
    };
    rig.core.report(&t, Status::Blocked, report);
    let waiting = rig.ok("approval.list", json!({"bot": "a"}))["approvals"].clone();
    assert_eq!(
        (
            &waiting[0]["id"],
            &waiting[0]["reason"],
            &waiting[0]["keys"]
        ),
        (&json!("terminal:a"), &json!("Run make?"), &json!(true))
    );
    assert_eq!(
        rig.ask(
            "approval.decide",
            json!({"id": "terminal:a", "allow": false, "caller": t})
        ),
        Err("not_allowed".into())
    );
    let decided = rig.ok(
        "approval.decide",
        json!({"id": "terminal:a", "allow": false}),
    );
    assert_eq!(decided["allowed"], false);
    assert_eq!(rig.core.state().terminals[&t].keys, [["n", "enter"]]);
    rig.core.set_status(&t, Status::Unknown);
    assert_eq!(
        rig.ask(
            "approval.decide",
            json!({"id": "terminal:a", "allow": true})
        ),
        Err("not_found".into())
    );

    // Its next terminal goes on with the conversation that its harness named, and needs no telling.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Hello again.", "session": "conv-7"}),
    );
    assert_eq!(terminal(&rig, "a")["handle"], "conv-7");
    rig.ok("bot.start", json!({"id": "a", "restart": true}));
    let new = terminal(&rig, "a")["address"].as_str().unwrap().to_owned();
    assert_eq!(
        rig.core.state().terminals[&new].launch.argv[3..],
        ["--resume", "conv-7"]
    );
    rig.core.print(&new, "> ");
    send(&rig, "a", "Still there?");
    assert_eq!(flush(&rig, "a"), "delivered");
    let typed = last(&rig, &new);
    assert!(
        typed.ends_with("\n\nStill there?") && !typed.contains("This terminal is new"),
        "{typed}"
    );
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Yes.", "current": true}),
    );

    // One that ends before it took anything may have ended for that: the next one begins anew, and is told.
    rig.ok("bot.start", json!({"id": "a", "restart": true}));
    let resumed = terminal(&rig, "a")["address"].as_str().unwrap().to_owned();
    rig.core.state().terminals.remove(&resumed);
    send(&rig, "a", "Hm?");
    assert_eq!(flush(&rig, "a"), "starting");
    let fresh = terminal(&rig, "a")["address"].as_str().unwrap().to_owned();
    assert_eq!(rig.core.state().terminals[&fresh].launch.argv.len(), 3);
    rig.core.print(&fresh, "> ");
    assert_eq!(flush(&rig, "a"), "delivered");
    assert!(
        last(&rig, &fresh).starts_with("[nightherd] This terminal is new"),
        "{}",
        last(&rig, &fresh)
    );

    // Another program has another conversation.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "Here.", "session": "conv-8"}),
    );
    assert_eq!(terminal(&rig, "a")["handle"], "conv-8");
    rig.ok(
        "bot.update",
        json!({"id": "a", "working_directory": rig.tmp.path()}),
    );
    assert_eq!(terminal(&rig, "a")["handle"], Value::Null);
}

#[test]
fn stop_keys_of_the_registry_stop_a_harness_and_a_stubborn_one_is_ended() {
    let rig = rig();
    harness(&rig, "plain", json!({"stop_keys": ["esc", "esc"]}));
    rig.ok(
        "bot.create",
        json!({"id": "a", "harness": "plain", "driver": "terminal"}),
    );
    let t = started(&rig, "a");
    // Without an option for MCP it has the tools by the command line.
    assert_eq!(rig.core.state().terminals[&t].launch.argv, ["plain"]);
    assert_eq!(terminal(&rig, "a")["capabilities"]["tools"], "cli");
    send(&rig, "a", "Go");
    settle(&rig, "a");
    assert_eq!(flush(&rig, "a"), "delivered");
    {
        let mut state = rig.core.state();
        let terminal = state.terminals.get_mut(&t).unwrap();
        terminal.stops_on = vec!["esc".into()];
        terminal.when_stopped = "Interrupted.\n".into();
    }
    let sent = rig.ok("message.send", json!({"bot": "a", "text": "Wait"}));
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    let state = rig.core.state();
    assert_eq!(
        (&state.terminals[&t].keys, state.terminals[&t].interrupts),
        (&vec![vec!["esc".to_owned(), "esc".to_owned()]], 0)
    );
    drop(state);
    assert!(last(&rig, &t).starts_with("[nightherd] This message came while you were working"));

    // One that reports, and goes on working whatever is pressed, is ended with its terminal.
    rig.ok(
        "bot.create",
        json!({"id": "b", "harness": "mine", "command": ["agent"]}),
    );
    let b = started(&rig, "b");
    rig.core.set_status(&b, Status::Idle);
    send(&rig, "b", "Go");
    assert_eq!(flush(&rig, "b"), "delivered");
    rig.core.state().terminals.get_mut(&b).unwrap().on_interrupt = Interrupted::StillWorking;
    let sent = rig.ok("message.send", json!({"bot": "b", "text": "Wait"}));
    assert_eq!(sent["delivery"], Value::Null, "{sent}");
    assert!(!rig.core.state().terminals.contains_key(&b));
    // Something else waits longer. The message that work was stopped for
    // still comes first in the next terminal, and says that it stopped it.
    assert_eq!(flush(&rig, "b"), "starting");
    let next = terminal(&rig, "b")["address"].as_str().unwrap().to_owned();
    rig.core.set_status(&next, Status::Idle);
    assert_eq!(flush(&rig, "b"), "delivered");
    let typed = last(&rig, &next);
    assert!(typed.contains("[nightherd] This message came while you were working, and stopped you."), "{typed}");
    assert!(typed.ends_with("Wait"), "{typed}");
    // Said once: the next message is one like any other.
    rig.core.set_status(&next, Status::Idle);
    send(&rig, "b", "Next");
    assert_eq!(flush(&rig, "b"), "delivered");
    assert!(!last(&rig, &next).contains("stopped you"), "{}", last(&rig, &next));
}

#[test]
fn a_terminal_that_nobody_gave_work_is_not_stopped_while_nothing_says_what_it_is_at() {
    let rig = rig();
    // claude that still starts: it reports nothing yet.
    rig.ok("bot.create", json!({"id": "c"}));
    let c = started(&rig, "c");
    assert_eq!(terminal(&rig, "c")["status"], "unknown");
    let stopped = rig.ok("bot.interrupt", json!({"bot": "c"}));
    assert_eq!(stopped["stopped"], "idle");
    // And a silent program that still settles.
    let a = silent(&rig, "a");
    assert_eq!(rig.ok("bot.interrupt", json!({"bot": "a"}))["stopped"], "idle");
    let state = rig.core.state();
    for t in [&c, &a] {
        assert_eq!((state.terminals[t].keys.len(), state.terminals[t].interrupts), (0, 0));
    }
    drop(state);

    // One that waits for the person in the middle of work is stopped all the same.
    send(&rig, "c", "Go");
    rig.core.set_status(&c, Status::Idle);
    assert_eq!(flush(&rig, "c"), "delivered");
    rig.core.set_status(&c, Status::Blocked);
    rig.core.state().terminals.get_mut(&c).unwrap().stops_on = vec!["esc".into()];
    assert_eq!(rig.ok("bot.interrupt", json!({"bot": "c"}))["stopped"], "turn");
    assert_eq!(rig.core.state().terminals[&c].keys, [["esc"]]);
}

#[test]
fn claude_is_stopped_for_the_persons_message_and_resumes_its_conversation() {
    let mut rig = rig();
    rig.ok("bot.create", json!({"id": "c"}));
    let c = rig.start("c");
    send(&rig, "c", "Go");
    assert_eq!(flush(&rig, "c"), "delivered");
    assert_eq!(terminal(&rig, "c")["status"], "working");
    // What is typed while claude writes would wait there for the end of its
    // turn. So its work is stopped first, with its own key, as in a session.
    rig.core.state().terminals.get_mut(&c).unwrap().stops_on = vec!["esc".into()];
    let sent = rig.ok(
        "message.send",
        json!({"bot": "c", "text": "One more thing"}),
    );
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    assert!(
        last(&rig, &c).starts_with("[nightherd] This message came while you were working"),
        "{}",
        last(&rig, &c)
    );
    assert!(last(&rig, &c).contains("One more thing"));
    assert_eq!(rig.core.state().terminals[&c].keys, [["esc"]]);
    assert_eq!(terminal(&rig, "c")["capabilities"]["steer"], "interrupt_and_redirect");

    // codex takes what is typed into its work: nothing is stopped for it.
    rig.ok("bot.create", json!({"id": "x", "harness": "codex"}));
    let x = rig.start("x");
    send(&rig, "x", "Go");
    assert_eq!(flush(&rig, "x"), "delivered");
    let sent = rig.ok("message.send", json!({"bot": "x", "text": "And this"}));
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    assert!(last(&rig, &x).starts_with("And this"), "{}", last(&rig, &x));
    let state = rig.core.state();
    assert_eq!((state.terminals[&x].keys.len(), state.terminals[&x].interrupts), (0, 0));
    drop(state);

    // Its hook names the conversation; the daemon remembers it over a restart of its own.
    rig.ok("bot.prompt", json!({"bot": "c", "session": "0b1e-22"}));
    reopen(&mut rig);
    rig.ok("bot.start", json!({"id": "c", "restart": true}));
    let new = terminal(&rig, "c")["address"].as_str().unwrap().to_owned();
    let argv = rig.core.state().terminals[&new].launch.argv.clone();
    assert!(
        argv.windows(2).any(|pair| pair == ["--resume", "0b1e-22"]),
        "{argv:?}"
    );
}
