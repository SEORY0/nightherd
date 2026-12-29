//! Phase 18: the audit record, the vault, secrets kept out of chats, and drafts.

mod common;

use common::Rig;
use herdr_bot_daemon::tools::catalog;
use herdr_bot_daemon::vault::{Backend, Choice, Vault};
use serde_json::{Value, json};

/// The vault of these tests: the file, never a keychain.
fn vault(rig: &Rig) -> Vault {
    Vault::new(&rig.home(), Choice::Only(Backend::File))
}

// Put together here, so that no scanner takes this file for a leak.
fn token() -> String {
    format!("ghp_{}", "a1".repeat(18))
}

fn records(rig: &Rig, params: Value) -> Vec<Value> {
    rig.ok("audit.list", params)["records"]
        .as_array()
        .unwrap()
        .clone()
}

/// Whether any file of the home has `text` in it as it is.
fn on_disk(rig: &Rig, text: &str) -> Option<std::path::PathBuf> {
    let mut dirs = vec![rig.home().root().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if String::from_utf8_lossy(&std::fs::read(&path).unwrap_or_default())
                .contains(text)
            {
                return Some(path);
            }
        }
    }
    None
}

#[test]
fn what_was_decided_and_changed_is_on_record_for_the_person_alone() {
    let mut rig = Rig::new();
    let work = tempfile::tempdir().unwrap();
    let a = rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    rig.ok(
        "bot.update",
        json!({"id": "a", "autonomy": "edits", "working_directory": work.path()}),
    );
    rig.ok("bot.update", json!({"id": "a", "reply_tools": true}));
    // Nothing changed about what it may do: nothing to record.
    rig.ok("bot.update", json!({"id": "a", "about": "Helps"}));
    rig.ok(
        "routine.create",
        json!({"bot": "b", "name": "Morning", "prompt": "Look", "when": "every 5m"}),
    );
    let proposed = rig.ok(
        "routine.propose",
        json!({"bot": "a", "name": "Evening", "prompt": "Look", "when": "every 5m", "caller": a}),
    );
    rig.ok("routine.approve", json!({"id": proposed["routine"]["id"]}));
    rig.ok("settings.update", json!({"primary": "a"}));

    let all = records(&rig, json!({}));
    let has = |kind: &str, actor: &str, bot: Value, outcome: &str, summary: &str| {
        all.iter().any(|r| {
            r["kind"] == kind
                && r["actor"] == actor
                && r["bot"] == bot
                && r["outcome"] == outcome
                && r["summary"].as_str().unwrap().contains(summary)
        })
    };
    assert!(
        has(
            "permission",
            "person",
            json!("a"),
            "created",
            "autonomy balanced"
        ),
        "{all:?}"
    );
    assert!(
        has(
            "permission",
            "person",
            json!("a"),
            "changed",
            "autonomy balanced -> edits"
        ),
        "{all:?}"
    );
    assert!(
        has(
            "permission",
            "person",
            json!("a"),
            "changed",
            "reply_tools false -> true"
        ),
        "{all:?}"
    );
    assert!(
        has("routine", "person", json!("b"), "created", "Morning"),
        "{all:?}"
    );
    assert!(
        has("routine", "bot:a", json!("a"), "proposed", "Evening"),
        "{all:?}"
    );
    assert!(
        has("routine", "person", json!("a"), "created", "Evening"),
        "{all:?}"
    );
    assert!(
        has("settings", "person", Value::Null, "changed", "primary"),
        "{all:?}"
    );
    let changes = all
        .iter()
        .filter(|r| r["kind"] == "permission" && r["outcome"] == "changed");
    assert_eq!(changes.count(), 2, "{all:?}");
    // The latest first, each with a time, and by bot or so many.
    assert_eq!(all[0]["kind"], "settings");
    assert!(all.iter().all(|r| r["at"].as_str().unwrap().ends_with('Z')));
    assert!(
        records(&rig, json!({"bot": "b"}))
            .iter()
            .all(|r| r["bot"] == "b")
    );
    assert_eq!(records(&rig, json!({"limit": 2})).len(), 2);

    // A bot does not read it, and that it tried is in it.
    assert_eq!(
        rig.ask("audit.list", json!({"caller": a})),
        Err("not_allowed".into())
    );
    let refused = &records(&rig, json!({"bot": "a", "limit": 1}))[0];
    assert_eq!(
        (&refused["kind"], &refused["actor"], &refused["outcome"]),
        (&json!("refused"), &json!("bot:a"), &json!("refused"))
    );
    assert!(
        refused["summary"]
            .as_str()
            .unwrap()
            .starts_with("audit.list: "),
        "{refused}"
    );

    // Refusals from before this record are taken in when the home is opened.
    rig.write(
        ".state/refused.jsonl",
        "{\"at\":\"2026-12-01T00:00:00.000Z\",\"who\":\"b\",\"op\":\"bot.delete\",\"why\":\"only the person can do this\"}\n",
    );
    rig.restart();
    assert!(!rig.tmp.path().join(".state/refused.jsonl").exists());
    let old = records(&rig, json!({"bot": "b"}));
    assert!(
        old.iter()
            .any(|r| r["summary"] == "bot.delete: only the person can do this"),
        "{old:?}"
    );
}

#[test]
fn the_vault_tells_names_and_never_a_value() {
    let mut rig = Rig::new();
    let a = rig.bot("a", json!({}));
    assert_eq!(
        rig.ok("vault.list", json!({})),
        json!({"names": [], "backend": "file"})
    );
    // As `vault set` does: the value goes into the vault, and only its name to the daemon.
    vault(&rig).set("github.token", &token()).unwrap();
    let noted = rig.ok("vault.note", json!({"name": "github.token"}));
    assert_eq!(noted, json!({"name": "github.token", "backend": "file"}));
    assert_eq!(
        rig.ask("vault.note", json!({"name": "not.there"})),
        Err("not_found".into())
    );
    let listed = rig.ok("vault.list", json!({}));
    assert_eq!(listed["names"], json!(["github.token"]));
    assert!(!listed.to_string().contains(&token()));
    // No operation gives a value back.
    for op in ["vault.get", "vault.show", "vault.read"] {
        assert_eq!(
            rig.ask(op, json!({"name": "github.token"})),
            Err("unknown_op".into())
        );
    }
    // A bot neither looks nor changes anything there.
    for (op, params) in [
        ("vault.list", json!({"caller": a})),
        ("vault.note", json!({"name": "github.token", "caller": a})),
        ("vault.delete", json!({"name": "github.token", "caller": a})),
    ] {
        assert_eq!(rig.ask(op, params), Err("not_allowed".into()), "{op}");
    }
    assert_eq!(on_disk(&rig, &token()), None);
    assert_eq!(
        rig.ok("vault.delete", json!({"name": "github.token"}))["deleted"],
        "github.token"
    );
    assert_eq!(
        rig.ask("vault.delete", json!({"name": "github.token"})),
        Err("not_found".into())
    );
    let secrets: Vec<_> = records(&rig, json!({}))
        .into_iter()
        .filter(|r| r["kind"] == "secret")
        .map(|r| {
            (
                r["summary"].as_str().unwrap().to_owned(),
                r["outcome"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        secrets,
        [
            ("github.token".to_owned(), "deleted".to_owned()),
            ("github.token".to_owned(), "set".to_owned())
        ]
    );

    // Token files from before the vault move into it when the home is opened.
    let old = rig.home().state_dir().join("secrets");
    std::fs::create_dir_all(&old).unwrap();
    let (app, bot) = ("xapp-1-A-made-up", "xoxb-1-made-up");
    herdr_bot_daemon::vault::write_private(
        &old.join("work.json"),
        json!({"app": app, "bot": bot}).to_string().as_bytes(),
    )
    .unwrap();
    rig.restart();
    assert!(!old.exists());
    assert_eq!(
        rig.ok("vault.list", json!({}))["names"],
        json!(["channel.work.app", "channel.work.bot"])
    );
    assert_eq!(on_disk(&rig, "made-up"), None);
    let moved = &records(&rig, json!({"limit": 1}))[0];
    assert_eq!(
        (&moved["actor"], &moved["kind"], &moved["outcome"]),
        (&json!("daemon"), &json!("secret"), &json!("set"))
    );
    assert!(
        moved["summary"]
            .as_str()
            .unwrap()
            .contains("channel.work.app, channel.work.bot"),
        "{moved}"
    );
    // And the connection finds them there.
    rig.ok(
        "channel.connect",
        json!({"id": "work", "messenger": "slack"}),
    );
    rig.ok("channel.disconnect", json!({"id": "work"}));
    assert_eq!(rig.ok("vault.list", json!({}))["names"], json!([]));
}

#[test]
fn a_secret_is_held_back_from_a_message_and_masked_in_the_chat() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({}));
    let text = format!("Use {} for the release", token());
    // Not sent, with a code of its own for whoever offers the vault instead.
    assert_eq!(
        rig.ask("message.send", json!({"bot": "a", "text": text})),
        Err("secret_found".into())
    );
    assert_eq!(
        rig.ok("queue.list", json!({"bot": "a"}))["messages"],
        json!([])
    );
    assert_eq!(on_disk(&rig, &token()), None);
    let request = herdr_bot_daemon::Request::new("message.send")
        .with("bot", "a")
        .with("text", text.as_str());
    let refused = rig.service().handle(&request);
    let said = refused.error.unwrap();
    assert!(
        said.contains("github_token") && said.contains("--keep-secret") && !said.contains(&token()),
        "{said}"
    );
    // The same in a room, for what the person says there.
    rig.ok("room.create", json!({"id": "team", "members": ["a"]}));
    assert_eq!(
        rig.ask(
            "room.send",
            json!({"room": "team", "text": format!("@a {text}")})
        ),
        Err("secret_found".into())
    );
    // An ordinary message is as before.
    assert!(
        rig.say("a", &a, "Tokens are kept in 1Password.")
            .contains("1Password")
    );

    // Sent all the same, the bot reads it as it is, and the chat shows it masked.
    rig.ok(
        "message.send",
        json!({"bot": "a", "text": text, "keep_secret": true}),
    );
    assert!(rig.deliver("a", &a).contains(&token()));
    let texts = |rig: &Rig| {
        let entries = rig.ok("timeline.list", json!({"conv": "bot:a"}))["entries"].clone();
        entries.to_string()
    };
    assert!(
        texts(&rig).contains("Use [hidden: github_token] for the release"),
        "{}",
        texts(&rig)
    );
    assert!(!texts(&rig).contains(&token()));

    // What the bot answers and what its tools returned is masked the same way.
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": format!("I will use {}.", token())}),
    );
    let noted = rig.ok(
        "tool.note",
        json!({"bot": "a", "tool": "list_bots", "args": {"note": token()}, "ok": true, "output": format!("found {}", token()), "caller": a}),
    );
    assert_eq!(noted["noted"], true);
    let shown = texts(&rig);
    assert!(
        shown.contains("I will use [hidden: github_token]."),
        "{shown}"
    );
    assert!(shown.contains("found [hidden: github_token]"), "{shown}");
    assert!(!shown.contains(&token()), "{shown}");
    // Also what was in the vault, which looks like nothing the guard knows.
    let plain = "correct-horse-battery-staple";
    vault(&rig).set("wifi", plain).unwrap();
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": format!("The wifi is {plain} today")}),
    );
    assert!(
        texts(&rig).contains("The wifi is [secret] today"),
        "{}",
        texts(&rig)
    );
    // The log that the person is shown is masked like the chat.
    let history = rig.ok("history.list", json!({"bot": "a"})).to_string();
    assert!(
        !history.contains(&token()) && !history.contains(plain),
        "{history}"
    );
    assert!(
        history.contains("Use [hidden: github_token] for the release")
            && history.contains("The wifi is [secret] today"),
        "{history}"
    );
    // A bot that asks gets what was said: it answers from it. And the store
    // keeps it, for what reads there.
    let own = rig
        .ok("history.list", json!({"bot": "a", "caller": a}))
        .to_string();
    assert!(own.contains(&token()) && own.contains(plain), "{own}");
    assert!(on_disk(&rig, &token()).is_some());
    // The same for what was said in a room.
    rig.ok(
        "room.send",
        json!({"room": "team", "text": format!("@a {text}"), "keep_secret": true}),
    );
    let room = rig.ok("room.history", json!({"room": "team"}));
    assert_eq!(
        room["messages"][0]["text"],
        "@a Use [hidden: github_token] for the release"
    );
    let own = rig.ok("room.history", json!({"room": "team", "caller": a}));
    assert_eq!(own["messages"][0]["text"], format!("@a {text}"));
}

/// `nightherd-botd vault set <name>` as a process of its own, with the value
/// on its standard input: nothing of it passes through this process.
fn stored_by_the_command_line(home: &std::path::Path, name: &str, value: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut command = Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
    command
        .env("HERDR_BOT_HOME", home)
        .env("HERDR_BOT_HC", home.join("no-hc-here"))
        // Never the keychain of whoever runs the tests.
        .env("NIGHTHERD_VAULT_BACKEND", "file")
        .env("NIGHTHERD_REVIEWER", "off")
        .current_dir(home);
    for said in ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"] {
        command.env_remove(said);
    }
    let mut child = command
        .args(["vault", "set", name])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(format!("{value}\n").as_bytes()).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn what_the_command_line_stored_is_hidden_by_the_daemon() {
    let mut rig = Rig::new();
    rig.bot("a", json!({}));
    let shown = |rig: &Rig, text: String| {
        rig.ok("bot.reply", json!({"bot": "a", "text": text}));
        rig.ok("timeline.list", json!({"conv": "bot:a"}))["entries"].to_string()
    };
    // Values of this test alone, which nothing in this process puts into a
    // vault: only reading the vault tells the daemon what to hide.
    let (wifi, slack, later) = (
        "purple-monkey-dishwasher-41",
        // Not the look of a token, which the guard would mask by itself.
        "made-up-for-the-connection-41",
        "seven-green-bottles-on-a-wall",
    );

    // The daemon is not running, the command line stores, the daemon starts.
    rig.service = None;
    let home = rig.home().root().to_path_buf();
    stored_by_the_command_line(&home, "wifi.password", wifi);
    // As `channel connect` names the tokens of a connection.
    stored_by_the_command_line(&home, "channel.work.bot", slack);
    rig.restart();
    let chat = shown(&rig, format!("The wifi is {wifi} and Slack is {slack}"));
    assert!(
        chat.contains("The wifi is [secret] and Slack is [secret]"),
        "{chat}"
    );
    assert!(!chat.contains(wifi) && !chat.contains(slack), "{chat}");

    // While the daemon runs: another process stores, and tells it the name.
    // That process writes the vault of another home here, which is then put
    // in place of this one, since the home is held by the daemon of this test.
    let other = tempfile::tempdir().unwrap();
    stored_by_the_command_line(other.path(), "door.code", later);
    for file in ["secrets.enc", "key"] {
        let from = other.path().join(".state/vault").join(file);
        std::fs::copy(from, rig.home().state_dir().join("vault").join(file)).unwrap();
    }
    assert_eq!(
        rig.ok("vault.note", json!({"name": "door.code"}))["name"],
        "door.code"
    );
    let chat = shown(&rig, format!("The door opens with {later}"));
    assert!(chat.contains("The door opens with [secret]"), "{chat}");
    assert!(!chat.contains(later), "{chat}");

    // A home without a vault gets none from being opened.
    let bare = Rig::new();
    assert!(!bare.home().state_dir().join("vault").exists());
}

#[test]
fn a_bot_prepares_drafts_and_only_the_person_settles_them() {
    let mut rig = Rig::new();
    let (a, b) = (rig.bot("a", json!({})), rig.bot("b", json!({})));
    // The tool is the request, for the bot that calls.
    let given = json!({"kind": "email", "target": "mina@example.com", "title": "Friday", "body": "See you at ten."});
    let request = catalog::request("draft", &given, "a").unwrap();
    assert_eq!(request.op, "draft.create");
    assert_eq!(request.params["bot"], "a");
    let mut params = Value::Object(request.params.clone());
    params["caller"] = json!(a);
    let made = rig.ok("draft.create", params.clone());
    let draft = made["draft"].clone();
    let id = draft["id"].as_str().unwrap().to_owned();
    assert_eq!(made["duplicate"], false);
    assert_eq!(
        json!([
            draft["bot"],
            draft["kind"],
            draft["target"],
            draft["title"],
            draft["body"],
            draft["state"],
            draft["outcome"]
        ]),
        json!([
            "a",
            "email",
            "mina@example.com",
            "Friday",
            "See you at ten.",
            "pending",
            null
        ])
    );
    assert!(
        draft["created"].is_string() && id.starts_with("d-"),
        "{draft}"
    );
    assert!(catalog::said("draft", &made, "a").contains(&id));
    // Asked twice by a transport, it is one draft.
    assert_eq!(rig.ok("draft.create", params)["duplicate"], true);

    // It waits for the person: in the overview, in the chat, and they are told once.
    let waiting = rig.ok("overview", json!({}))["waiting"].clone();
    let waits = waiting
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["id"] == id)
        .unwrap();
    assert_eq!(
        json!([
            waits["kind"],
            waits["bot"],
            waits["title"],
            waits["text"],
            waits["draft_kind"],
            waits["target"],
            waits["state"]
        ]),
        json!([
            "draft",
            "a",
            "Friday",
            "See you at ten.",
            "email",
            "mina@example.com",
            "pending"
        ])
    );
    let entry = |rig: &Rig, id: &str| {
        let entries = rig.ok("timeline.list", json!({"conv": "bot:a"}))["entries"].clone();
        let entry = entries
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["id"] == id)
            .cloned();
        entry.unwrap()
    };
    let shown = entry(&rig, &id);
    assert_eq!(
        (&shown["kind"], &shown["author"]),
        (&json!("draft"), &json!("bot:a"))
    );
    assert_eq!(
        shown["body"],
        json!({"draft_kind": "email", "target": "mina@example.com", "title": "Friday", "text": "See you at ten.", "state": "pending", "warning": null, "outcome": null})
    );
    let marks = rig.ok("timeline.seen", json!({}));
    assert!(
        marks["last"]["bot:a"].as_u64() > marks["seen"]["bot:a"].as_u64(),
        "{marks}"
    );
    let notices = rig.ok("routine.notices", json!({}))["notices"].clone();
    assert!(
        notices
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["kind"] == "draft" && n["bot"] == "a"),
        "{notices}"
    );
    assert_eq!(rig.ok("routine.notices", json!({}))["notices"], json!([]));

    // A bot sees its own, and settles none: not its own either.
    assert_eq!(
        rig.ok("draft.list", json!({"caller": a}))["drafts"][0]["id"],
        id
    );
    assert_eq!(
        rig.ok("draft.list", json!({"caller": b}))["drafts"],
        json!([])
    );
    assert_eq!(
        rig.ok("draft.list", json!({"caller": b, "bot": "a"}))["drafts"],
        json!([])
    );
    assert_eq!(
        rig.ask("draft.show", json!({"id": id, "caller": b})),
        Err("not_allowed".into())
    );
    assert_eq!(
        rig.ask(
            "draft.create",
            json!({"bot": "a", "kind": "email", "body": "x", "caller": b})
        ),
        Err("not_allowed".into())
    );
    for op in ["draft.send", "draft.done", "draft.discard"] {
        assert_eq!(
            rig.ask(op, json!({"id": id, "caller": a})),
            Err("not_allowed".into()),
            "{op}"
        );
    }
    assert_eq!(
        rig.ask(
            "draft.edit",
            json!({"id": id, "body": "Mine now", "caller": a})
        ),
        Err("not_allowed".into())
    );

    // The person changes it, and the chat follows.
    assert_eq!(
        rig.ask("draft.edit", json!({"id": id})),
        Err("invalid".into())
    );
    let edited = rig.ok(
        "draft.edit",
        json!({"id": id, "body": "See you at eleven.", "title": "Friday, later"}),
    );
    assert_eq!(edited["draft"]["body"], "See you at eleven.");
    assert_eq!(
        (
            &entry(&rig, &id)["body"]["text"],
            &entry(&rig, &id)["body"]["title"]
        ),
        (&json!("See you at eleven."), &json!("Friday, later"))
    );

    // Nothing here sends a mail yet: it stays, and the person marks it once they did.
    assert_eq!(
        rig.ask("draft.send", json!({"id": id})),
        Err("no_backend".into())
    );
    assert_eq!(
        rig.ok("draft.show", json!({"id": id}))["draft"]["state"],
        "pending"
    );
    let done = rig.ok("draft.done", json!({"id": id}));
    assert_eq!(
        (&done["draft"]["state"], &done["duplicate"]),
        (&json!("sent"), &json!(false))
    );
    assert!(
        done["draft"]["outcome"]
            .as_str()
            .unwrap()
            .contains("by the person")
    );
    assert_eq!(rig.ok("draft.done", json!({"id": id}))["duplicate"], true);
    assert_eq!(rig.ok("draft.send", json!({"id": id}))["duplicate"], true);
    assert_eq!(
        rig.ask("draft.discard", json!({"id": id})),
        Err("conflict".into())
    );
    assert_eq!(
        rig.ask("draft.edit", json!({"id": id, "body": "Too late"})),
        Err("conflict".into())
    );
    assert_eq!(entry(&rig, &id)["body"]["state"], "sent");

    // Discarding is for good, and twice is once. Each draft is made a moment
    // after the one before: they are listed by when they were made.
    rig.advance(1);
    let second = rig.ok(
        "draft.create",
        json!({"kind": "post", "body": "Hello, world", "caller": a}),
    )["draft"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let discarded = rig.ok("draft.discard", json!({"id": second}));
    assert_eq!(
        (&discarded["draft"]["state"], &discarded["duplicate"]),
        (&json!("discarded"), &json!(false))
    );
    assert_eq!(
        rig.ok("draft.discard", json!({"id": second}))["duplicate"],
        true
    );
    assert_eq!(
        rig.ask("draft.send", json!({"id": second})),
        Err("conflict".into())
    );
    assert_eq!(
        rig.ask("draft.done", json!({"id": second})),
        Err("conflict".into())
    );
    assert_eq!(entry(&rig, &second)["body"]["state"], "discarded");

    // What is no draft, and what should be looked at twice.
    assert_eq!(
        rig.ask(
            "draft.create",
            json!({"kind": "channel", "body": "x", "caller": a})
        ),
        Err("invalid".into())
    );
    assert_eq!(
        rig.ask(
            "draft.create",
            json!({"kind": "email", "body": " ", "caller": a})
        ),
        Err("invalid".into())
    );
    assert_eq!(
        rig.ask("draft.send", json!({"id": "d-none"})),
        Err("not_found".into())
    );
    rig.advance(1);
    let risky = rig.ok(
        "draft.create",
        json!({"kind": "email", "body": format!("The key is {}", token()), "caller": a}),
    )["draft"]
        .clone();
    assert!(
        risky["warning"].as_str().unwrap().contains("github_token"),
        "{risky}"
    );

    // Settled ones leave the list, and all of it is still there after a restart.
    let listed = |rig: &Rig, params: Value| {
        let drafts = rig.ok("draft.list", params)["drafts"].clone();
        drafts
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["state"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(listed(&rig, json!({})), ["pending"]);
    rig.restart();
    // The oldest first, as they were made.
    assert_eq!(
        listed(&rig, json!({"all": true})),
        ["sent", "discarded", "pending"]
    );
    assert_eq!(
        listed(&rig, json!({"all": true, "kind": "post"})),
        ["discarded"]
    );
    assert_eq!(
        rig.ok("draft.show", json!({"id": id}))["draft"]["body"],
        "See you at eleven."
    );

    // On record: what was done with them, never what they say.
    let record = records(&rig, json!({"bot": "a"}));
    let outcomes: Vec<_> = record
        .iter()
        .filter(|r| r["kind"] == "draft")
        .map(|r| r["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["discarded", "marked_sent", "edited"]);
    assert!(
        record
            .iter()
            .any(|r| r["summary"] == format!("email draft {id} to mina@example.com")),
        "{record:?}"
    );
    assert!(!rig.read(".state/audit.jsonl").contains("eleven"));

    // A subagent has none, and a deleted bot's are gone with it.
    rig.ok("bot.delete", json!({"id": "a"}));
    assert_eq!(
        rig.ok("draft.list", json!({"all": true}))["drafts"],
        json!([])
    );
}
