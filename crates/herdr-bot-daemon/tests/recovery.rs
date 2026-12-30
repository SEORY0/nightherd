//! What is still there after the daemon stopped and started again on the
//! same home: the conversations and where each was, the messages that were
//! on their way, the logs that were compacted, and the files that messages
//! name. The harnesses are agents that only play their protocols: this test
//! program once more, as [`fake_agent`].

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::compact::Policy;
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::{Service, ServiceOptions};
use serde_json::{Value, json};

/// Long enough for a busy machine; nothing waits for all of it when it works.
const LONG: Duration = Duration::from_secs(20);
const MINUTE: u64 = 60_000;

/// No test but a program: does something only when the daemon runs it.
#[test]
fn fake_agent() {
    if let Ok(role) = std::env::var("FAKE_AGENT") {
        fake_agent::run(&role);
        std::process::exit(0);
    }
}

/// A home whose daemon is started again and again. With `env`, its
/// harnesses are the fake agent; without, its bots run in terminals.
struct Bench {
    rig: Rig,
    env: Option<BTreeMap<String, String>>,
    /// Little stays, so that a few messages are already many.
    policy: Policy,
}

impl std::ops::Deref for Bench {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Bench {
    fn in_terminals() -> Self {
        Self::over(None)
    }

    fn with_sessions(protocol: &str) -> Self {
        Self::over(Some(protocol))
    }

    fn over(protocol: Option<&str>) -> Self {
        let rig = Rig::new();
        let path = |name: &str| rig.tmp.path().join(name).to_string_lossy().into_owned();
        let env = protocol.map(|protocol| {
            let env = [
                ("FAKE_AGENT", protocol.to_owned()),
                ("FAKE_LOG", path("log")),
                ("FAKE_BEAT", path("beat")),
                ("FAKE_ENV", "1".to_owned()),
            ];
            env.map(|(k, v)| (k.to_owned(), v)).into()
        });
        let policy = Policy {
            keep_entries: 4,
            keep_ms: 10 * MINUTE,
            ..Policy::default()
        };
        let mut bench = Self { rig, env, policy };
        bench.restart();
        bench
    }

    fn options(&self) -> ServiceOptions {
        let options = ServiceOptions {
            compact: self.policy.clone(),
            ..self.rig.options()
        };
        let Some(env) = &self.env else {
            return options;
        };
        ServiceOptions {
            harnesses: Box::new(|home| {
                let (mut harnesses, problems) = registry::list(home)?;
                for harness in &mut harnesses {
                    if let Some(structured) = &mut harness.structured {
                        structured.argv = fake_agent::again();
                        // The way the fake agent signs in.
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: env.clone(),
            ..options
        }
    }

    /// The daemon stops, and another one starts on the same home.
    fn restart(&mut self) {
        self.rig.service = None;
        let service = Service::open(&self.rig.home(), self.rig.core.clone(), self.options());
        self.rig.service = Some(Arc::new(service.unwrap()));
    }

    /// Takes in what the sessions say until something holds.
    fn until(&self, what: &str, holds: impl Fn() -> bool) {
        let start = Instant::now();
        loop {
            self.service().pump();
            if holds() {
                return;
            }
            assert!(start.elapsed() < LONG, "never: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn status(&self, bot: &str) -> String {
        let session = self.ok("bot.status", json!({"id": bot}))["session"].clone();
        session["status"].as_str().unwrap().to_owned()
    }

    fn history(&self, bot: &str) -> Vec<Value> {
        self.ok("history.list", json!({"bot": bot, "limit": 500}))["entries"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// What the bot answered, oldest first.
    fn replies(&self, bot: &str) -> Vec<Value> {
        let entries = self
            .history(bot)
            .into_iter()
            .filter(|entry| entry["event"] == "replied" && entry["message"]["kind"] == "reply");
        entries.map(|entry| entry["message"].clone()).collect()
    }

    /// Sends to a session, and waits for the answer to it.
    fn turn(&self, bot: &str, text: &str) -> Value {
        let before = self.replies(bot).len();
        let sent = self.ok(
            "message.send",
            json!({"bot": bot, "text": text, "deliver": true}),
        );
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("an answer", || {
            self.replies(bot).len() > before && self.status(bot) != "working"
        });
        self.replies(bot).pop().unwrap()
    }

    /// What the agents were started with, each time.
    fn starts(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        let lines = log.lines().map(|line| serde_json::from_str(line).unwrap());
        lines
            .filter(|line: &Value| line.is_array())
            .map(|line| serde_json::from_value(line).unwrap())
            .collect()
    }

    /// The texts the agent was sent as the person's turns, as claude gets them.
    fn told(&self) -> Vec<String> {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        let lines = log.lines().map(|line| serde_json::from_str(line).unwrap());
        lines
            .filter(|line: &Value| line["type"] == "user")
            .map(|line| {
                line["message"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    fn saved(&self, bot: &str) -> Value {
        serde_json::from_str(&self.read(format!(".state/sessions/{bot}.json"))).unwrap()
    }

    fn queue(&self, bot: &str) -> Vec<Value> {
        self.ok("queue.list", json!({"bot": bot, "all": true}))["messages"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn timeline(&self, conv: &str) -> Vec<Value> {
        self.ok("timeline.list", json!({"conv": conv, "limit": 500}))["entries"]
            .as_array()
            .unwrap()
            .clone()
    }

    /// The texts of what a conversation shows, oldest first.
    fn shown(&self, conv: &str) -> Vec<String> {
        let entries = self.timeline(conv).into_iter();
        entries
            .filter_map(|entry| entry["body"]["text"].as_str().map(str::to_owned))
            .collect()
    }

    /// As when the daemon stopped while the bot's newest message was being
    /// given to it: the log's last word on it is that the delivery began.
    fn stop_during_delivery(&mut self, bot: &str, session: bool) {
        self.rig.service = None;
        let path = format!(".state/messages/{bot}.jsonl");
        let log = self.read(&path);
        let mut line: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert_eq!(line["message"]["state"], "queued", "{line}");
        line["seq"] = json!(line["seq"].as_u64().unwrap() + 1);
        line["event"] = json!("delivering");
        line["message"]["state"] = json!("delivering");
        line["message"]["attempts"] = json!(1);
        if session {
            line["message"]["session"] = json!(true);
        }
        self.write(&path, &format!("{log}{line}\n"));
    }
}

#[test]
fn a_session_goes_on_where_it_was_after_the_daemon_started_again() {
    let mut bench = Bench::with_sessions("claude");
    bench.ok("bot.create", json!({"id": "a"}));
    assert_eq!(bench.turn("a", "the first thing")["text"], "Hello");
    let handle = bench.saved("a")["handle"].as_str().unwrap().to_owned();
    assert!(!handle.is_empty());
    assert!(!bench.starts()[0].contains(&"--resume".to_owned()));

    // The daemon stops with the session open, and starts again.
    bench.restart();
    assert_eq!(bench.status("a"), "none");
    assert_eq!(bench.saved("a")["handle"], handle.as_str());
    // What was said is there, in the order it was said.
    let texts: Vec<_> = bench.shown("bot:a");
    assert_eq!(texts, ["the first thing", "Hello"]);

    // The next message opens the same conversation of the harness: nothing is told anew.
    assert_eq!(bench.turn("a", "the second thing")["text"], "Hello");
    let starts = bench.starts();
    assert_eq!(starts.len(), 2);
    let at = starts[1].iter().position(|arg| arg == "--resume").unwrap();
    assert_eq!(starts[1][at + 1], handle);
    let told = bench.told().pop().unwrap();
    assert!(!told.contains("This session is new"), "{told}");
    assert!(told.contains("the second thing"), "{told}");

    // And once more, with the log compacted in between: little of it is left.
    for n in 0..6 {
        bench.advance(20 * MINUTE);
        bench.turn("a", &format!("thing {n}"));
    }
    let compacted = bench.ok("maintenance.compact", json!({"force": true}));
    assert!(
        compacted["logs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|log| log["id"] == "a"),
        "{compacted}"
    );
    bench.restart();
    assert_eq!(bench.saved("a")["handle"], handle.as_str());
    assert_eq!(bench.turn("a", "the last thing")["text"], "Hello");
    let starts = bench.starts();
    assert!(starts.last().unwrap().contains(&handle), "{starts:?}");
    assert!(!bench.told().pop().unwrap().contains("This session is new"));
}

#[test]
fn a_bot_in_a_terminal_is_found_again_and_its_queue_goes_on() {
    let mut bench = Bench::in_terminals();
    let address = bench.bot("a", json!({}));
    bench.say("a", &address, "one");
    // Two wait while the daemon is away.
    bench.ok(
        "message.send",
        json!({"bot": "a", "text": "two", "client_id": "k2"}),
    );
    bench.ok("message.send", json!({"bot": "a", "text": "three"}));

    bench.restart();
    // The bot is where it was: no terminal is made for it.
    let status = bench.ok("bot.status", json!({"id": "a"}));
    assert_eq!(status["terminal"]["address"], address.as_str(), "{status}");
    // What waited is given in its order, and into that terminal.
    assert!(bench.deliver("a", &address).ends_with("two"));
    assert!(bench.deliver("a", &address).ends_with("three"));
    let states: Vec<_> = bench
        .queue("a")
        .iter()
        .map(|m| m["state"].clone())
        .collect();
    assert_eq!(states, ["delivered", "delivered", "delivered"]);
    // It is not told that its terminal is new, for it is not.
    assert!(
        !bench
            .core
            .received(&address)
            .iter()
            .any(|typed| typed.contains("This terminal is new"))
    );

    // What was sent before is known to have been: the same key sends nothing again.
    let again = bench.ok(
        "message.send",
        json!({"bot": "a", "text": "two", "client_id": "k2"}),
    );
    assert_eq!(again["duplicate"], true, "{again}");
    assert_eq!(bench.queue("a").len(), 3);
}

#[test]
fn a_message_that_was_on_its_way_is_given_again_or_told_as_unsure() {
    // Into a terminal nothing was typed for sure before the daemon knew of it: it is typed again.
    let mut bench = Bench::in_terminals();
    let address = bench.bot("a", json!({}));
    bench.ok("message.send", json!({"bot": "a", "text": "stuck"}));
    bench.stop_during_delivery("a", false);
    bench.restart();
    let message = bench.queue("a").pop().unwrap();
    assert_eq!(
        (&message["state"], &message["attempts"]),
        (&json!("queued"), &json!(1)),
        "{message}"
    );
    assert_eq!(bench.history("a").last().unwrap()["event"], "recovered");
    assert!(bench.deliver("a", &address).ends_with("stuck"));
    assert_eq!(bench.queue("a").pop().unwrap()["state"], "delivered");
    // Once: a further restart finds nothing on its way.
    bench.restart();
    assert_eq!(bench.queue("a").pop().unwrap()["state"], "delivered");
    assert_eq!(
        bench
            .core
            .received(&address)
            .iter()
            .filter(|typed| typed.contains("stuck"))
            .count(),
        1
    );

    // A session may have begun to work on it: it is not sent a second time by itself.
    let mut bench = Bench::with_sessions("claude");
    bench.ok("bot.create", json!({"id": "s"}));
    bench.turn("s", "first");
    bench.ok("bot.stop", json!({"bot": "s"}));
    bench.ok("message.send", json!({"bot": "s", "text": "half sent"}));
    let begun = bench.starts().len();
    bench.stop_during_delivery("s", true);
    bench.restart();
    let message = bench.queue("s").pop().unwrap();
    assert_eq!(message["state"], "failed", "{message}");
    assert!(
        message["last_error"]
            .as_str()
            .is_some_and(|why| !why.is_empty()),
        "{message}"
    );
    assert_eq!(bench.history("s").last().unwrap()["event"], "uncertain");
    let _ = bench.service().flush_bot("s", true);
    bench.service().pump();
    assert_eq!(bench.starts().len(), begun, "nothing began for it");
    // It is the person's to send it again, and the session goes on with that.
    assert_eq!(bench.turn("s", "sent again")["text"], "Hello");
    assert!(!bench.told().iter().any(|told| told.contains("half sent")));
}

#[test]
fn compacted_logs_read_the_same_after_the_daemon_started_again() {
    let mut bench = Bench::in_terminals();
    let address = bench.bot("a", json!({}));
    bench.ok("bot.create", json!({"id": "b"}));
    bench.ok("room.create", json!({"id": "r", "members": ["a", "b"]}));
    for n in 0..12 {
        bench.advance(20 * MINUTE);
        let key = format!("k{n}");
        bench.ok(
            "message.send",
            json!({"bot": "a", "text": format!("message {n}"), "client_id": key}),
        );
        bench.deliver("a", &address);
        bench.ok(
            "room.send",
            json!({"room": "r", "text": format!("to all {n}")}),
        );
    }
    // One still waits, and is old by the time the logs are compacted.
    bench.ok(
        "message.send",
        json!({"bot": "b", "text": "waits for b", "client_id": "w"}),
    );
    bench.advance(60 * MINUTE);
    bench.ok(
        "message.send",
        json!({"bot": "a", "text": "the newest", "client_id": "new"}),
    );
    let before = (
        bench.shown("bot:a"),
        bench.shown("room:r"),
        bench.queue("a"),
    );
    assert_eq!(before.0.len(), 13);
    // The person read all of the room, and of the chat all but the newest.
    let entries = bench.timeline("bot:a");
    let read_to = entries[entries.len() - 2]["seq"].clone();
    bench.ok("timeline.seen", json!({"conv": "bot:a", "seq": read_to}));
    let unread = bench.ok("timeline.seen", json!({"conv": "room:r"}));

    // Only the person compacts.
    let asked = json!({"force": true, "caller": address});
    assert_eq!(
        bench.ask("maintenance.compact", asked).unwrap_err(),
        "not_allowed"
    );
    assert_eq!(
        bench
            .ask("maintenance.compact", json!({"bot": "nobody"}))
            .unwrap_err(),
        "not_found"
    );
    // Logs this short are left alone unless it is asked for.
    let left = bench.ok("maintenance.compact", json!({}));
    assert_eq!(
        (&left["logs"], &left["forced"]),
        (&json!([]), &json!(false)),
        "{left}"
    );
    assert_eq!(bench.shown("bot:a"), before.0);

    let compacted = bench.ok("maintenance.compact", json!({"force": true}));
    assert_eq!(compacted["problems"], json!([]), "{compacted}");
    let logs = compacted["logs"].as_array().unwrap();
    assert!(
        logs.iter()
            .all(|log| log["bytes_after"].as_u64() < log["bytes_before"].as_u64()),
        "{compacted}"
    );
    assert!(
        compacted["reclaimed_bytes"].as_u64().unwrap() > 0,
        "{compacted}"
    );
    // Again there is nothing more to take.
    let again = bench.ok("maintenance.compact", json!({"force": true}));
    assert_eq!(again["reclaimed_bytes"], 0, "{again}");

    let read = |bench: &Bench| {
        let shown = bench.shown("bot:a");
        // The newest are there, in their order; the oldest went.
        assert!(
            shown.len() < before.0.len() && shown.len() >= 4,
            "{shown:?}"
        );
        assert_eq!(shown[..], before.0[before.0.len() - shown.len()..]);
        assert_eq!(shown.last().unwrap(), "the newest");
        let room = bench.shown("room:r");
        assert!(room.len() < before.1.len() && !room.is_empty(), "{room:?}");
        assert_eq!(room[..], before.1[before.1.len() - room.len()..]);
        // What waits is whole, however old: for a, and for b who never ran.
        let queue = bench.queue("a");
        assert_eq!(queue.last().unwrap(), before.2.last().unwrap());
        assert_eq!(queue.last().unwrap()["state"], "queued");
        let waits = bench.queue("b");
        let waits: Vec<_> = waits.iter().filter(|m| m["state"] == "queued").collect();
        assert!(
            waits.iter().any(|m| m["text"] == "waits for b"),
            "{waits:?}"
        );
        // The file says that it was compacted, in its first line.
        let first: Value = serde_json::from_str(
            bench
                .read(".state/messages/a.jsonl")
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert!(first["compacted"].is_object(), "{first}");
        let first: Value = serde_json::from_str(
            bench
                .read(".state/timeline/bot-a.jsonl")
                .lines()
                .next()
                .unwrap(),
        )
        .unwrap();
        assert!(
            first["compacted"]["trimmed"].as_u64().unwrap() > 0,
            "{first}"
        );
    };
    read(&bench);
    assert_eq!(bench.ok("timeline.seen", json!({})), unread);

    bench.restart();
    read(&bench);
    // What is unread is as unread as it was.
    assert_eq!(bench.ok("timeline.seen", json!({})), unread);
    assert_eq!(unread["seen"]["bot:a"], read_to);
    // A message that went is still known to have been sent, and one that waits is itself.
    let old = bench.ok(
        "message.send",
        json!({"bot": "a", "text": "message 0", "client_id": "k0"}),
    );
    assert_eq!(old["duplicate"], true, "{old}");
    let new = bench.ok(
        "message.send",
        json!({"bot": "a", "text": "the newest", "client_id": "new"}),
    );
    assert_eq!(
        (&new["duplicate"], &new["message"]["text"]),
        (&json!(true), &json!("the newest")),
        "{new}"
    );
    // And the conversation goes on, with numbers that go on.
    let last = bench.timeline("bot:a").pop().unwrap()["seq"]
        .as_u64()
        .unwrap();
    assert!(bench.deliver("a", &address).ends_with("the newest"));
    bench.ok("message.send", json!({"bot": "a", "text": "and on"}));
    assert!(bench.deliver("a", &address).ends_with("and on"));
    let entries = bench.timeline("bot:a");
    assert_eq!(entries.last().unwrap()["body"]["text"], "and on");
    assert!(entries.last().unwrap()["seq"].as_u64().unwrap() > last);
    bench.ok("room.send", json!({"room": "r", "text": "to all, later"}));
    assert_eq!(bench.shown("room:r").pop().unwrap(), "to all, later");
}

#[test]
fn files_that_nothing_names_are_removed_and_the_others_are_not() {
    let mut bench = Bench::in_terminals();
    let address = bench.bot("a", json!({}));
    let file = |name: &str, text: &str| {
        let path = bench.tmp.path().join(name);
        fs::write(&path, text).unwrap();
        path.to_string_lossy().into_owned()
    };
    let add = |path: String| bench.ok("blob.add", json!({"path": path}))["blob"].clone();
    let kept = add(file("kept.txt", "a file that a message names"));
    let waits = add(file("waits.txt", "a file of a message that still waits"));
    let lost = add(file("lost.txt", "a file that was added and never sent"));
    let sent = bench.ok(
        "message.send",
        json!({"bot": "a", "text": "read this", "attachments": [kept["id"]]}),
    );
    bench.deliver("a", &address);
    // For a bot that does not run yet: its message waits for as long as that takes.
    bench.ok("bot.create", json!({"id": "b"}));
    bench.ok(
        "message.send",
        json!({"bot": "b", "attachments": [waits["id"]]}),
    );
    let sha = sent["message"]["attachments"][0]["sha256"]
        .as_str()
        .unwrap()
        .to_owned();
    let copy = bench
        .tmp
        .path()
        .join(".state/inbox/a/files")
        .join(&sha[..12])
        .join("kept.txt");
    assert!(copy.is_file());
    let has =
        |bench: &Bench, blob: &Value| bench.ask("blob.get", json!({"id": blob["id"]})).is_ok();

    // A file that was just added may be on its way into a message: it stays.
    let cleaned = bench.ok("maintenance.compact", json!({}));
    assert_eq!(cleaned["reclaimed_files"], 0, "{cleaned}");
    assert!(has(&bench, &lost));

    // The same after the daemon started again; with force it goes, and only it.
    bench.restart();
    assert!(has(&bench, &lost));
    let cleaned = bench.ok("maintenance.compact", json!({"force": true}));
    assert_eq!(cleaned["blobs"]["blobs"], 1, "{cleaned}");
    assert!(
        cleaned["reclaimed_bytes"].as_u64().unwrap() > 0,
        "{cleaned}"
    );
    assert!(!has(&bench, &lost));
    assert!(has(&bench, &kept) && has(&bench, &waits));
    assert!(copy.is_file());

    // Much later, with the log compacted until the message is gone from the
    // chat, what still waits keeps its file.
    for n in 0..8 {
        bench.advance(20 * MINUTE);
        bench.ok(
            "message.send",
            json!({"bot": "a", "text": format!("message {n}")}),
        );
    }
    while bench.queue("a").iter().any(|m| m["state"] == "queued") {
        bench.deliver("a", &address);
    }
    bench.advance(60 * MINUTE);
    bench.ok("message.send", json!({"bot": "a", "text": "the newest"}));
    bench.ok("maintenance.compact", json!({"force": true}));
    bench.restart();
    assert!(!bench.shown("bot:a").contains(&"read this".to_owned()));
    assert!(
        !has(&bench, &kept),
        "the file of a message that went is removed with it"
    );
    assert!(!copy.exists());
    assert!(has(&bench, &waits));
    // The message with the file is given, file and all.
    let address = bench.start("b");
    let read = bench.deliver("b", &address);
    assert!(read.contains("waits.txt"), "{read}");
}
