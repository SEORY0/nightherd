//! More than text in a chat: cards, reactions, and the person editing and
//! deleting what they wrote. Also what followed from files in chats: copies
//! instead of links, sizes of images, and where a room's turn shows things.
//! The harnesses are agents that only play their protocols: this test
//! program once more, as [`fake_agent`].

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::ipc;
use herdr_bot_daemon::{Request, Response, Service, ServiceOptions};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(20);
/// A PNG's start that says how large it is: 640 by 480.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x02\x80\0\0\x01\xe0\x08\x06\0\0\0";

/// No test but a program: does something only when the daemon runs it.
#[test]
fn fake_agent() {
    if let Ok(role) = std::env::var("FAKE_AGENT") {
        fake_agent::run(&role);
        std::process::exit(0);
    }
}

/// A rig whose harnesses are all the fake agent, playing one protocol.
struct Fakes {
    rig: Rig,
    env: BTreeMap<String, String>,
}

impl std::ops::Deref for Fakes {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Fakes {
    fn new(protocol: &str) -> Self {
        let rig = Rig::new();
        let path = |name: &str| rig.tmp.path().join(name).to_string_lossy().into_owned();
        let env = [
            ("FAKE_AGENT", protocol.to_owned()),
            ("FAKE_LOG", path("log")),
            ("FAKE_BEAT", path("beat")),
            ("FAKE_ENV", "1".to_owned()),
        ];
        let mut fakes = Self {
            rig,
            env: env.map(|(k, v)| (k.to_owned(), v)).into(),
        };
        fakes.reopen();
        fakes
    }

    fn reopen(&mut self) {
        let options = ServiceOptions {
            harnesses: Box::new(|home| {
                let (mut harnesses, problems) = registry::list(home)?;
                for harness in &mut harnesses {
                    if let Some(structured) = &mut harness.structured {
                        structured.argv = fake_agent::again();
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: self.env.clone(),
            ..self.rig.options()
        };
        self.rig.service = None;
        let service = Service::open(&self.rig.home(), self.rig.core.clone(), options);
        self.rig.service = Some(Arc::new(service.unwrap()));
    }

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
        let status = self.ok("bot.status", json!({"id": bot}));
        status["session"]["status"].as_str().unwrap().to_owned()
    }

    fn replies(&self, bot: &str) -> usize {
        let entries = self.ok("history.list", json!({"bot": bot, "limit": 200}));
        let entries = entries["entries"].as_array().unwrap().iter();
        entries.filter(|entry| entry["event"] == "replied").count()
    }

    /// Sends a message, and waits for the answer to it.
    fn turn(&self, bot: &str, text: &str) -> Value {
        let before = self.replies(bot);
        let sent = self.ok(
            "message.send",
            json!({"bot": bot, "text": text, "deliver": true}),
        );
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("an answer", || {
            self.replies(bot) > before && self.status(bot) != "working"
        });
        sent
    }

    /// What the agent was told as the person's words, turn by turn.
    fn told(&self) -> Vec<String> {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        let lines = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        lines
            .filter(|line| line["type"] == "user")
            .map(|line| line["message"]["content"].as_str().unwrap().to_owned())
            .collect()
    }

    /// The endpoint of the session that was started last.
    fn endpoint(&self) -> String {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        let mut lines = log
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let env = lines.rfind(|line| line["env"].is_object());
        env.unwrap()["env"]["endpoint"].as_str().unwrap().to_owned()
    }
}

/// What a request at a session's endpoint came to.
fn at(address: &str, op: &str, params: Value) -> Response {
    let mut request = Request::new(op);
    request.params = params.as_object().unwrap().clone();
    ipc::call_session(address, &request).unwrap()
}

fn timeline(rig: &Rig, conv: &str) -> Vec<Value> {
    let listed = rig.ok("timeline.list", json!({"conv": conv}));
    listed["entries"].as_array().unwrap().clone()
}

fn entry(rig: &Rig, conv: &str, id: &Value) -> Value {
    let entries = timeline(rig, conv);
    let found = entries.into_iter().find(|entry| entry["id"] == *id);
    found.unwrap_or_else(|| panic!("no entry {id} in {conv}"))
}

fn cursor(rig: &Rig) -> Value {
    rig.ok("events.since", json!({}))["cursor"].clone()
}

/// The events since a cursor, without waiting.
fn events(rig: &Rig, cursor: &Value) -> Vec<Value> {
    let since = rig.ok("events.since", json!({"cursor": cursor, "wait_ms": 0}));
    since["events"].as_array().unwrap().clone()
}

fn kinds(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap())
        .collect()
}

/// Every file below a folder, as text: what is kept on the disk.
fn kept(dir: &Path) -> String {
    let mut all = String::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            all.push_str(&kept(&path));
        } else {
            all.push_str(&String::from_utf8_lossy(&fs::read(&path).unwrap()));
        }
    }
    all
}

#[test]
fn a_bot_shows_a_card_of_a_fixed_shape() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let from = cursor(&rig);

    let link = json!({"kind": "link", "title": "The plan", "summary": "Three steps", "url": "https://example.com/plan"});
    let shown = rig.ok(
        "chat.card",
        json!({"bot": "a", "card": link, "caller": address}),
    );
    assert_eq!(
        (&shown["bot"], &shown["conv"]),
        (&json!("a"), &json!("bot:a"))
    );
    let card = entry(&rig, "bot:a", &shown["entry"]);
    assert_eq!(
        (&card["kind"], &card["author"]),
        (&json!("card"), &json!("bot:a"))
    );
    assert_eq!(card["body"], json!({"card": link}));
    // It is something new to see, and told as every entry.
    let told = events(&rig, &from);
    assert_eq!(kinds(&told), ["entry"]);
    assert_eq!(told[0]["entry"]["body"]["card"]["kind"], "link");
    assert_eq!(
        rig.ok("timeline.seen", json!({}))["last"]["bot:a"],
        card["seq"]
    );

    // Every shape there is.
    let shapes = [
        json!({"kind": "items", "title": "To do", "items": [{"text": "Book", "status": "done"}, {"text": "Mail", "url": "https://example.com/mail"}]}),
        json!({"kind": "progress", "label": "Indexing", "progress": 40}),
        json!({"kind": "handoff", "to": "b", "what": "The search"}),
        json!({"kind": "table", "columns": ["Name", "Price"], "rows": [["A", "1"], ["B", "2"]]}),
    ];
    for shape in &shapes {
        let shown = rig.ok("chat.card", json!({"bot": "a", "card": shape}));
        assert_eq!(&shown["card"], shape);
    }

    // Nothing else: no other kind, no field that the shape has not, no
    // markup, no link that is not to the web, nothing too large.
    let refused = [
        json!({"kind": "draft", "title": "x"}),
        json!({"kind": "approval", "tool": "Bash"}),
        json!({"kind": "html", "html": "<script>alert(1)</script>"}),
        json!({"kind": "link", "title": "T", "url": "https://example.com", "html": "<b>"}),
        json!({"kind": "link", "title": "T", "url": "javascript:alert(1)"}),
        json!({"kind": "link", "title": "T", "url": "file:///etc/passwd"}),
        json!({"kind": "items", "items": [{"text": "A", "url": "data:text/html,x"}]}),
        json!({"kind": "items", "items": [{"text": "A", "script": "x"}]}),
        json!({"kind": "items", "items": (0..21).map(|n| json!({"text": n.to_string()})).collect::<Vec<_>>()}),
        json!({"kind": "table", "columns": ["A"], "rows": [[{"cell": 1}]]}),
        json!({"kind": "table", "columns": ["A"], "rows": [["x".repeat(201)]]}),
        json!({"kind": "progress", "label": "L", "progress": 140}),
        json!({"kind": "progress", "label": "L", "progress": 10, "task": "t-none"}),
        json!("<b>bold</b>"),
        Value::Null,
    ];
    for card in &refused {
        let asked = rig.ask("chat.card", json!({"bot": "a", "card": card}));
        assert_eq!(asked.unwrap_err(), "invalid", "{card}");
    }
    assert_eq!(timeline(&rig, "bot:a").len(), 5);

    // A secret is masked, and a link with one is not shown at all.
    let token = format!("ghp_{}", "a1".repeat(18));
    let handoff = json!({"kind": "handoff", "to": "b", "what": format!("Log in with {token}")});
    let shown = rig.ok("chat.card", json!({"bot": "a", "card": handoff}));
    assert_eq!(shown["card"]["what"], "Log in with [hidden: github_token]");
    let secret =
        json!({"kind": "link", "title": "T", "url": format!("https://example.com/?t={token}")});
    assert_eq!(
        rig.ask("chat.card", json!({"bot": "a", "card": secret}))
            .unwrap_err(),
        "invalid"
    );
    assert!(!kept(&rig.tmp.path().join(".state/timeline")).contains(&token));

    // A bot shows cards for itself only.
    let other = json!({"bot": "b", "card": link, "caller": address});
    assert_eq!(rig.ask("chat.card", other).unwrap_err(), "not_allowed");
}

#[test]
fn a_bot_changes_its_own_card_in_the_same_chat() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let progress =
        |percent: u32| json!({"kind": "progress", "label": "Indexing", "progress": percent});
    let shown = rig.ok("chat.card", json!({"bot": "a", "card": progress(10)}));
    let id = shown["entry"].clone();
    let from = cursor(&rig);

    let changed = rig.ok(
        "chat.card",
        json!({"bot": "a", "card": progress(80), "update": id, "caller": address}),
    );
    assert_eq!(
        (&changed["entry"], &changed["updated"]),
        (&id, &json!(true))
    );
    let card = entry(&rig, "bot:a", &id);
    assert_eq!(card["body"]["card"]["progress"], 80);
    assert!(card["updated_at"].is_string());
    // Told as what it is, with what changed.
    let told = events(&rig, &from);
    assert_eq!(kinds(&told), ["card_updated"]);
    assert_eq!(
        (&told[0]["id"], &told[0]["body"]["card"]["progress"]),
        (&id, &json!(80))
    );
    // One entry, not two.
    assert_eq!(timeline(&rig, "bot:a").len(), 1);

    // It stays the kind it is, and is checked as a new one is.
    let link = json!({"kind": "link", "title": "Done", "url": "https://example.com"});
    let other_kind = json!({"bot": "a", "card": link, "update": id});
    assert_eq!(rig.ask("chat.card", other_kind).unwrap_err(), "invalid");
    let bad = json!({"bot": "a", "card": {"kind": "progress", "label": "L", "progress": 5, "html": "x"}, "update": id});
    assert_eq!(rig.ask("chat.card", bad).unwrap_err(), "invalid");

    // Not a card of another bot, not another chat's, and not what is no card.
    rig.ok("chat.card", json!({"bot": "b", "card": progress(0)}));
    let theirs = rig.ok("chat.card", json!({"bot": "b", "card": progress(1)}));
    assert_ne!(theirs["entry"], id);
    let asked = json!({"bot": "a", "card": progress(2), "update": theirs["entry"]});
    assert_eq!(rig.ask("chat.card", asked).unwrap_err(), "not_found");
    rig.say("a", &address, "Hello");
    let message = timeline(&rig, "bot:a").pop().unwrap();
    let asked = json!({"bot": "a", "card": progress(2), "update": message["id"]});
    assert_eq!(rig.ask("chat.card", asked).unwrap_err(), "not_found");
    assert_eq!(
        entry(&rig, "bot:b", &theirs["entry"])["body"]["card"]["progress"],
        1
    );

    // After a restart the card is as it was last.
    let mut rig = rig;
    rig.restart();
    assert_eq!(entry(&rig, "bot:a", &id)["body"]["card"]["progress"], 80);
}

#[test]
fn a_progress_card_names_only_work_of_its_own() {
    let rig = Rig::new();
    rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let started = rig.ok(
        "task.start",
        json!({"bot": "a", "text": "Count", "title": "count"}),
    );
    let task = started["task"]["id"].clone();
    let card = json!({"kind": "progress", "label": "Counting", "progress": 5, "task": task});
    let shown = rig.ok("chat.card", json!({"bot": "a", "card": card}));
    assert_eq!(shown["card"]["task"], task);
    assert_eq!(
        rig.ask("chat.card", json!({"bot": "b", "card": card}))
            .unwrap_err(),
        "invalid"
    );
}

#[test]
fn the_person_reacts_and_a_thumb_down_is_told_at_the_next_turn() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.say("a", &address, "What is new?");
    rig.ok("bot.reply", json!({"bot": "a", "text": "Not much today."}));
    let entries = timeline(&rig, "bot:a");
    let (mine, answer) = (entries[0]["id"].clone(), entries[1]["id"].clone());
    assert_eq!(entries[1]["author"], "bot:a");
    let from = cursor(&rig);
    let typed = rig.core.received(&address).len();

    let set = rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": answer, "emoji": "👍"}),
    );
    assert_eq!(set["changed"], true);
    assert_eq!(set["reactions"], json!([{"emoji": "👍", "by": ["user"]}]));
    // Twice is once.
    let again = rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": answer, "emoji": "👍"}),
    );
    assert_eq!(again["changed"], false);
    rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": answer, "emoji": "👎🏽"}),
    );
    // On the entry, where a chat that is opened later finds it.
    let reacted = entry(&rig, "bot:a", &answer);
    assert_eq!(
        reacted["body"]["reactions"],
        json!([{"emoji": "👍", "by": ["user"]}, {"emoji": "👎🏽", "by": ["user"]}])
    );
    assert_eq!(reacted["body"]["text"], "Not much today.");
    let told = events(&rig, &from);
    assert_eq!(kinds(&told), ["reaction_added", "reaction_added"]);
    assert_eq!(
        (&told[0]["id"], &told[0]["emoji"], &told[0]["by"]),
        (&answer, &json!("👍"), &json!("user"))
    );
    assert_eq!(told[1]["body"]["reactions"], reacted["body"]["reactions"]);

    // And off again.
    let from = cursor(&rig);
    let off = rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": answer, "emoji": "👍", "remove": true}),
    );
    assert_eq!(off["reactions"], json!([{"emoji": "👎🏽", "by": ["user"]}]));
    assert_eq!(kinds(&events(&rig, &from)), ["reaction_removed"]);

    // Only an emoji, and only on what somebody said.
    for emoji in ["", "ok", "👍👍", ":+1:", "<img>", "👍 text"] {
        let asked = json!({"conv": "bot:a", "entry": answer, "emoji": emoji});
        assert_eq!(
            rig.ask("reaction.set", asked).unwrap_err(),
            "invalid",
            "{emoji}"
        );
    }
    let none = json!({"conv": "bot:a", "entry": "e-999", "emoji": "👍"});
    assert_eq!(rig.ask("reaction.set", none).unwrap_err(), "not_found");
    let nowhere = json!({"conv": "bot:none", "entry": answer, "emoji": "👍"});
    assert_eq!(rig.ask("reaction.set", nowhere).unwrap_err(), "not_found");
    // It is the person's: a bot has `react`.
    let by_bot = json!({"conv": "bot:a", "entry": answer, "emoji": "👍", "caller": address});
    assert_eq!(rig.ask("reaction.set", by_bot).unwrap_err(), "not_allowed");

    // A reaction begins no turn: nothing waits for the bot, and nothing was typed.
    let queued = rig.ok("queue.list", json!({"bot": "a"}));
    assert_eq!(queued["messages"], json!([]));
    assert_eq!(rig.core.received(&address).len(), typed);
    // A reaction to the person's own message is nothing to tell a bot.
    rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": mine, "emoji": "👎"}),
    );

    // The next turn says what the person did not like, once.
    let read = rig.say("a", &address, "And tomorrow?");
    // Before the message, in the frame of the turn: not among the person's words.
    let line = "\nFrom: the person\nSince last turn: the person reacted 👎 to your message \"Not much today.\"\n[nightherd] End of context\n\nAnd tomorrow?";
    assert!(read.starts_with("[nightherd] Context for this turn\n") && read.ends_with(line), "{read}");
    assert!(!read.contains("What is new?\""), "{read}");
    rig.ok("bot.reply", json!({"bot": "a", "text": "More."}));
    let read = rig.say("a", &address, "Good.");
    assert!(!read.contains("Since last turn"), "{read}");

    // One that was taken back before the next turn is not told.
    let answer = timeline(&rig, "bot:a")
        .into_iter()
        .rfind(|entry| entry["body"]["text"] == "More.")
        .unwrap()["id"]
        .clone();
    for remove in [false, true] {
        rig.ok(
            "reaction.set",
            json!({"conv": "bot:a", "entry": answer, "emoji": "👎", "remove": remove}),
        );
    }
    rig.ok("bot.reply", json!({"bot": "a", "text": "Fine."}));
    let read = rig.say("a", &address, "Go on.");
    assert!(!read.contains("Since last turn"), "{read}");
}

#[test]
fn a_bot_reacts_to_the_message_of_its_turn() {
    let fakes = Fakes::new("claude");
    fakes.service().served();
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.ok("bot.create", json!({"id": "b"}));
    let sent = fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "Thanks! <<slow>>", "deliver": true}),
    );
    let message = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    fakes.until("work", || fakes.status("a") == "working");
    let endpoint = fakes.endpoint();
    let from = cursor(&fakes);

    // From its session it is the bot's own, whoever is named.
    let reacted = at(&endpoint, "chat.react", json!({"bot": "b", "emoji": "🙏"}));
    assert!(reacted.ok, "{reacted:?}");
    assert_eq!(
        (&reacted.body["bot"], &reacted.body["entry"]),
        (&json!("a"), &json!(message))
    );
    let shown = entry(&fakes, "bot:a", &json!(message));
    assert_eq!(
        shown["body"]["reactions"],
        json!([{"emoji": "🙏", "by": ["bot:a"]}])
    );
    let told = events(&fakes, &from);
    let added: Vec<_> = told
        .iter()
        .filter(|event| event["type"] == "reaction_added")
        .collect();
    assert_eq!(added.len(), 1);
    assert_eq!(added[0]["by"], "bot:a");
    // It goes on with its turn, and no other one begins.
    assert_eq!(fakes.status("a"), "working");
    assert!(timeline(&fakes, "bot:b").is_empty());

    // Another message of the chat by its id, and off again.
    let named = json!({"bot": "a", "emoji": "👀", "message": sent["message"]["message_id"]});
    assert_eq!(fakes.ok("chat.react", named)["entry"], message);
    let off = json!({"bot": "a", "emoji": "🙏", "remove": true});
    assert_eq!(fakes.ok("chat.react", off)["changed"], true);
    let shown = entry(&fakes, "bot:a", &json!(message));
    assert_eq!(
        shown["body"]["reactions"],
        json!([{"emoji": "👀", "by": ["bot:a"]}])
    );

    // Only an emoji, only what is there, and so many in a turn.
    let text = json!({"bot": "a", "emoji": "great"});
    assert_eq!(fakes.ask("chat.react", text).unwrap_err(), "invalid");
    let none = json!({"bot": "a", "emoji": "👍", "message": "nothing"});
    assert_eq!(fakes.ask("chat.react", none).unwrap_err(), "not_found");
    for n in 0..17 {
        let emoji = if n % 2 == 0 { "👍" } else { "🎉" };
        fakes.ok("chat.react", json!({"bot": "a", "emoji": emoji}));
    }
    let more = json!({"bot": "a", "emoji": "👍"});
    assert_eq!(fakes.ask("chat.react", more).unwrap_err(), "limit");

    // What is the person's is not taken at a session's endpoint.
    for (op, params) in [
        (
            "reaction.set",
            json!({"conv": "bot:a", "entry": message, "emoji": "👍"}),
        ),
        (
            "message.edit",
            json!({"conv": "bot:a", "entry": message, "text": "x"}),
        ),
        ("message.delete", json!({"conv": "bot:a", "entry": message})),
        ("blob.view", json!({"id": "b-0", "app_home": "/tmp"})),
        ("blob.open", json!({"id": "b-0", "app_home": "/tmp"})),
    ] {
        let refused = at(&endpoint, op, params);
        assert_eq!(refused.code.as_deref(), Some("not_allowed"), "{op}");
    }
    // A card from there is the bot's own as well.
    let card = json!({"kind": "handoff", "to": "b", "what": "It"});
    let shown = at(&endpoint, "chat.card", json!({"bot": "b", "card": card}));
    assert!(shown.ok, "{shown:?}");
    assert_eq!(shown.body["conv"], "bot:a");
    fakes.ok("bot.interrupt", json!({"bot": "a"}));
}

#[test]
fn a_message_that_still_waits_is_changed_or_cancelled_in_the_queue() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    // The bot is at something, so what is sent waits.
    rig.core
        .set_status(&address, herdr_bot_daemon::core::Status::Blocked);
    let first = rig.ok("message.send", json!({"bot": "a", "text": "Buy mlik"}));
    let second = rig.ok("message.send", json!({"bot": "a", "text": "And eggs"}));
    assert_eq!(first["message"]["state"], "queued");
    let id = |sent: &Value| format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    let from = cursor(&rig);

    let edited = rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": id(&first), "text": "Buy milk"}),
    );
    assert_eq!(
        (&edited["changed"], &edited["queued"], &edited["told"]),
        (&json!(true), &json!(true), &json!([]))
    );
    let queued = rig.ok("queue.list", json!({"bot": "a"}));
    assert_eq!(queued["messages"][0]["text"], "Buy milk");
    assert_eq!(queued["messages"][0]["state"], "queued");
    let shown = entry(&rig, "bot:a", &json!(id(&first)));
    assert_eq!(
        (&shown["body"]["text"], &shown["body"]["edited"]),
        (&json!("Buy milk"), &json!(true))
    );
    let told = events(&rig, &from);
    assert_eq!(kinds(&told), ["edited"]);
    assert_eq!(told[0]["body"]["text"], "Buy milk");
    // The same text again changes nothing.
    let same = rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": id(&first), "text": "Buy milk"}),
    );
    assert_eq!(same["changed"], false);

    // One that is deleted is never read.
    let from = cursor(&rig);
    let deleted = rig.ok(
        "message.delete",
        json!({"conv": "bot:a", "entry": id(&second)}),
    );
    assert_eq!(
        (&deleted["cancelled"], &deleted["told"]),
        (&json!(["a"]), &json!([]))
    );
    assert_eq!(kinds(&events(&rig, &from)), ["deleted"]);
    let all = rig.ok("queue.list", json!({"bot": "a", "all": true}));
    let gone = &all["messages"][1];
    assert_eq!(
        (&gone["state"], &gone["deleted"], gone.get("text")),
        (&json!("cancelled"), &json!(true), None)
    );

    // The bot reads the first as it is now, and nothing of either change.
    let read = rig.deliver("a", &address);
    assert!(read.ends_with("Buy milk"), "{read}");
    assert!(!read.contains("mlik") && !read.contains("eggs"), "{read}");
    assert!(!read.contains("Since last turn"), "{read}");
    assert_eq!(
        rig.ok("queue.list", json!({"bot": "a"}))["messages"],
        json!([])
    );
    let history = rig.ok("history.list", json!({"bot": "a", "limit": 200}));
    assert!(!history.to_string().contains("eggs"), "{history}");

    // After a restart both are as they were left.
    let mut rig = rig;
    rig.restart();
    let all = rig.ok("queue.list", json!({"bot": "a", "all": true}));
    assert_eq!(all["messages"][0]["text"], "Buy milk");
    assert_eq!(all["messages"][0]["edited"], true);
    assert_eq!(all["messages"][1]["deleted"], true);
    assert_eq!(all["messages"][1].get("text"), None);
}

#[test]
fn an_edit_of_what_was_read_shows_in_the_chat_and_is_told_at_the_next_turn() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.say("a", &address, "Meet at nine");
    rig.ok("bot.reply", json!({"bot": "a", "text": "Noted: nine."}));
    let entries = timeline(&rig, "bot:a");
    let (mine, answer) = (entries[0]["id"].clone(), entries[1]["id"].clone());
    let from = cursor(&rig);
    let typed = rig.core.received(&address).len();

    let edited = rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": mine, "text": "Meet at ten"}),
    );
    assert_eq!(
        (&edited["changed"], &edited["queued"], &edited["told"]),
        (&json!(true), &json!(false), &json!(["a"]))
    );
    let shown = entry(&rig, "bot:a", &mine);
    assert_eq!(
        (
            &shown["body"]["text"],
            &shown["body"]["edited"],
            &shown["body"]["delivery"]
        ),
        (&json!("Meet at ten"), &json!(true), &json!("delivered"))
    );
    assert_eq!(kinds(&events(&rig, &from)), ["edited"]);
    // It begins no turn, and delivers nothing again.
    assert_eq!(rig.core.received(&address).len(), typed);
    assert_eq!(
        rig.ok("queue.list", json!({"bot": "a"}))["messages"],
        json!([])
    );

    // By the id of the message as well as by its entry's.
    let bare = mine.as_str().unwrap().strip_prefix("m-").unwrap();
    rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": bare, "text": "Meet at eleven"}),
    );

    // The same check as for a message that is sent.
    let token = format!("ghp_{}", "a1".repeat(18));
    let secret = json!({"conv": "bot:a", "entry": mine, "text": format!("Use {token}")});
    assert_eq!(
        rig.ask("message.edit", secret.clone()).unwrap_err(),
        "secret_found"
    );
    assert_eq!(
        entry(&rig, "bot:a", &mine)["body"]["text"],
        "Meet at eleven"
    );
    // Kept all the same, it is masked where it is shown.
    let mut kept_secret = secret;
    kept_secret["keep_secret"] = json!(true);
    rig.ok("message.edit", kept_secret);
    assert_eq!(
        entry(&rig, "bot:a", &mine)["body"]["text"],
        "Use [hidden: github_token]"
    );
    rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": mine, "text": "Meet at eleven"}),
    );

    // Only the person, and only what they wrote themselves.
    let by_bot = json!({"conv": "bot:a", "entry": mine, "text": "Meet never", "caller": address});
    assert_eq!(rig.ask("message.edit", by_bot).unwrap_err(), "not_allowed");
    let by_bot = json!({"conv": "bot:a", "entry": mine, "caller": address});
    assert_eq!(
        rig.ask("message.delete", by_bot).unwrap_err(),
        "not_allowed"
    );
    let theirs = json!({"conv": "bot:a", "entry": answer, "text": "I said ten"});
    assert_eq!(rig.ask("message.edit", theirs).unwrap_err(), "not_found");
    let theirs = json!({"conv": "bot:a", "entry": answer});
    assert_eq!(rig.ask("message.delete", theirs).unwrap_err(), "not_found");
    assert_eq!(
        entry(&rig, "bot:a", &answer)["body"]["text"],
        "Noted: nine."
    );
    let empty = json!({"conv": "bot:a", "entry": mine, "text": "  "});
    assert_eq!(rig.ask("message.edit", empty).unwrap_err(), "invalid");
    // The next turn says that it changed, with the text as it is now, once.
    let read = rig.say("a", &address, "So when?");
    assert!(
        read.contains(
            "\nFrom: the person\nSince last turn: the person edited the message they sent at "
        ),
        "{read}"
    );
    assert!(
        read.ends_with("; it now reads \"Meet at eleven\"\n[nightherd] End of context\n\nSo when?"),
        "{read}"
    );
    rig.ok("bot.reply", json!({"bot": "a", "text": "Eleven."}));
    let read = rig.say("a", &address, "Right.");
    assert!(!read.contains("Since last turn"), "{read}");

    // What another bot wrote to this one is not the person's either.
    rig.bot("b", json!({}));
    let dm = rig.ok("dm", json!({"from": "b", "to": "a", "text": "Hi from b"}));
    let dm = format!("m-{}", dm["message"]["message_id"].as_str().unwrap());
    let theirs = json!({"conv": "bot:a", "entry": dm, "text": "Hi from me"});
    assert_eq!(rig.ask("message.edit", theirs).unwrap_err(), "not_allowed");
    assert_eq!(
        rig.ask("message.delete", json!({"conv": "bot:a", "entry": dm}))
            .unwrap_err(),
        "not_allowed"
    );
    rig.deliver("a", &address);
    rig.ok("bot.reply", json!({"bot": "a", "text": "Hi b."}));

    // A new terminal is told the conversation as it reads now.
    let address = rig.start("a");
    let read = rig.say("a", &address, "Still there?");
    assert!(read.contains("This terminal is new"), "{read}");
    assert!(
        read.contains("Meet at eleven")
            && !read.contains("Meet at nine")
            && !read.contains("Meet at ten"),
        "{read}"
    );
}

#[test]
fn what_was_deleted_does_not_come_back() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    let from = cursor(&rig);
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("zebra-plan.txt"), "stripes").unwrap();
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "The code is wombat-7741", "attachments": [dir.join("zebra-plan.txt")]}),
    );
    let mine = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    rig.deliver("a", &address);
    rig.ok("bot.reply", json!({"bot": "a", "text": "Got it."}));
    // Edited once before, so that more than one line has had its words.
    rig.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": mine, "text": "The code is wombat-7742"}),
    );
    rig.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": mine, "emoji": "👀"}),
    );
    let before = events(&rig, &from);
    assert!(json!(before).to_string().contains("wombat-7741"));
    let state = rig.tmp.path().join(".state");
    assert!(kept(&state.join("messages")).contains("wombat-7742"));
    assert!(kept(&state.join("timeline")).contains("wombat-7741"));
    let last = rig.ok("overview", json!({})).to_string();
    let later = cursor(&rig);

    let deleted = rig.ok("message.delete", json!({"conv": "bot:a", "entry": mine}));
    assert_eq!(
        (&deleted["deleted"], &deleted["told"], &deleted["cancelled"]),
        (&json!(true), &json!(["a"]), &json!([]))
    );
    // In the chat it is a place without words.
    let shown = entry(&rig, "bot:a", &json!(mine));
    assert_eq!(shown["body"]["deleted"], true);
    for key in ["text", "attachments"] {
        assert_eq!(shown["body"].get(key), None, "{key}");
    }
    let told = events(&rig, &later);
    assert_eq!(kinds(&told), ["deleted"]);
    assert_eq!(told[0]["body"]["deleted"], true);

    // Nothing that is shown has what it said: not the chat, not the events
    // from before it was deleted, not the history, not the lists.
    let gone = |what: &str, text: String| {
        for word in ["wombat", "zebra"] {
            assert!(!text.contains(word), "{what} still has {word}: {text}");
        }
    };
    gone("the timeline", json!(timeline(&rig, "bot:a")).to_string());
    gone("the events", json!(events(&rig, &from)).to_string());
    gone(
        "the history",
        rig.ok("history.list", json!({"bot": "a", "limit": 200}))
            .to_string(),
    );
    gone(
        "the queue",
        rig.ok("queue.list", json!({"bot": "a", "all": true}))
            .to_string(),
    );
    gone("the overview", rig.ok("overview", json!({})).to_string());
    assert!(
        last.contains("Got it.") || !last.contains("wombat"),
        "{last}"
    );
    // Nor what is kept of the chat on the disk.
    gone("the log", kept(&state.join("messages")));
    gone("the timeline's file", kept(&state.join("timeline")));
    gone("the notes for the next turn", kept(&state.join("since")));
    // The lines themselves are still there: the answer, and that there was a message.
    assert!(kept(&state.join("messages")).contains("Got it."));

    // Deleted is deleted: not again, not edited, no reaction.
    let again = json!({"conv": "bot:a", "entry": mine});
    assert_eq!(rig.ask("message.delete", again).unwrap_err(), "not_found");
    let edit = json!({"conv": "bot:a", "entry": mine, "text": "Back"});
    assert_eq!(rig.ask("message.edit", edit).unwrap_err(), "not_found");
    let react = json!({"conv": "bot:a", "entry": mine, "emoji": "👍"});
    assert_eq!(rig.ask("reaction.set", react).unwrap_err(), "invalid");

    // The bot is told that it was deleted, not what it said, once.
    let read = rig.say("a", &address, "Anything else?");
    assert!(
        read.contains("\nSince last turn: the person deleted the message they sent at ")
            && read.ends_with(": leave it out of account\n[nightherd] End of context\n\nAnything else?"),
        "{read}"
    );
    assert!(!read.contains("edited"), "{read}");
    gone("what the bot is told", read);
    rig.ok("bot.reply", json!({"bot": "a", "text": "No."}));

    // After a restart it is still gone, and a new terminal is told a
    // conversation without it.
    let mut rig = rig;
    rig.restart();
    gone("the timeline", json!(timeline(&rig, "bot:a")).to_string());
    gone(
        "the history",
        rig.ok("history.list", json!({"bot": "a", "limit": 200}))
            .to_string(),
    );
    let address = rig.start("a");
    let read = rig.say("a", &address, "Where were we?");
    assert!(read.contains("This terminal is new"), "{read}");
    assert!(read.contains("Anything else?"), "{read}");
    gone("the recap", read);
}

#[test]
fn a_crash_between_a_deletion_and_its_tidying_leaves_nothing_to_read() {
    let mut rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.say("a", &address, "The code is wombat-7741");
    let mine = timeline(&rig, "bot:a")[0]["id"].clone();
    let state = rig.tmp.path().join(".state");
    let (log, chat) = (
        state.join("messages/a.jsonl"),
        state.join("timeline/bot-a.jsonl"),
    );
    let (log_before, chat_before) = (fs::read(&log).unwrap(), fs::read(&chat).unwrap());
    rig.ok("message.delete", json!({"conv": "bot:a", "entry": mine}));
    // As if the daemon had ended after it wrote that the message is
    // deleted, and before it took the words out of the lines before.
    let added = |before: &[u8], path: &Path| {
        let now = fs::read(path).unwrap();
        let last = now
            .split(|byte| *byte == b'\n')
            .rfind(|line| !line.is_empty());
        [before, last.unwrap(), b"\n"].concat()
    };
    rig.service = None;
    fs::write(&log, added(&log_before, &log)).unwrap();
    fs::write(&chat, added(&chat_before, &chat)).unwrap();
    assert!(kept(&state.join("messages")).contains("wombat"));
    rig.restart();
    let shown = rig
        .ok("history.list", json!({"bot": "a", "limit": 200}))
        .to_string();
    assert!(!shown.contains("wombat"), "{shown}");
    let shown = json!(timeline(&rig, "bot:a")).to_string();
    assert!(!shown.contains("wombat"), "{shown}");
    assert!(!kept(&state.join("messages")).contains("wombat"));
}

#[test]
fn a_session_is_told_of_edits_and_reactions_in_the_context_of_its_turn() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let sent = fakes.turn("a", "Meet at nine");
    let mine = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    let answer = timeline(&fakes, "bot:a")
        .into_iter()
        .rfind(|entry| entry["author"] == "bot:a" && entry["kind"] == "text")
        .unwrap();
    fakes.ok(
        "message.edit",
        json!({"conv": "bot:a", "entry": mine, "text": "Meet at ten"}),
    );
    fakes.ok(
        "reaction.set",
        json!({"conv": "bot:a", "entry": answer["id"], "emoji": "👎"}),
    );
    // Neither began a turn.
    assert_eq!(fakes.told().len(), 1);
    assert_eq!(fakes.status("a"), "idle");

    fakes.turn("a", "So when?");
    let told = fakes.told();
    let context = &told[1];
    let (frame, message) = context
        .split_once("\n[nightherd] End of context\n\n")
        .unwrap();
    assert_eq!(message, "So when?");
    let since = frame.lines().last().unwrap();
    assert!(
        since.starts_with("Since last turn: the person edited the message they sent at "),
        "{context}"
    );
    assert!(
        since.contains("; it now reads \"Meet at ten\"; the person reacted 👎 to your message \""),
        "{context}"
    );
    // One line of the frame, after who it is from.
    assert!(
        frame.contains("\nFrom: the person\nSince last turn: "),
        "{context}"
    );
    // Once.
    fakes.turn("a", "Fine.");
    assert!(!fakes.told()[2].contains("Since last turn"));

    // A deleted one: that it is, and never what it said.
    fakes.ok("message.delete", json!({"conv": "bot:a", "entry": mine}));
    fakes.turn("a", "And now?");
    let context = &fakes.told()[3];
    assert!(
        context.contains("\nSince last turn: the person deleted the message they sent at "),
        "{context}"
    );
    assert!(!context.contains("Meet at"), "{context}");
}

#[test]
fn a_bot_begins_anew_without_what_the_person_deleted() {
    let fakes = Fakes::new("claude");
    fakes.service().served();
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.turn("a", "Meet at nine");
    let sent = fakes.turn("a", "The door code is tulip");
    let mine = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    let saved = || -> Value {
        let path = fakes.home().root().join(".state/sessions/a.json");
        serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
    };
    assert!(saved()["handle"].is_string());
    fakes.ok("message.delete", json!({"conv": "bot:a", "entry": mine}));

    // A bot does not make itself or another one forget.
    let endpoint = fakes.endpoint();
    let by_bot = at(&endpoint, "bot.start", json!({"id": "a", "anew": true}));
    assert!(!by_bot.ok, "{by_bot:?}");
    assert!(saved()["handle"].is_string());

    // Restarted, it goes on with its conversation. Anew, it does not.
    fakes.ok("bot.start", json!({"id": "a", "restart": true}));
    assert!(saved()["handle"].is_string());
    let started = fakes.ok("bot.start", json!({"id": "a", "anew": true}));
    assert_eq!(started["started"], true);
    assert!(saved()["handle"].is_null());

    // The new one is told what the chat has: not what was deleted.
    fakes.turn("a", "So when?");
    let told = fakes.told().pop().unwrap();
    assert!(
        told.contains("This session is new") && told.contains("Meet at nine"),
        "{told}"
    );
    assert!(!told.contains("tulip"), "{told}");
}

#[test]
fn a_room_follows_edits_and_deletions_and_shows_what_its_turn_shows() {
    let rig = Rig::new();
    let start = cursor(&rig);
    let a = rig.bot("a", json!({}));
    let b = rig.bot("b", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "Lab", "members": ["a", "b"]}),
    );
    // b is at something, so its copy waits.
    rig.core
        .set_status(&b, herdr_bot_daemon::core::Status::Blocked);
    let sent = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a @b the door code is wombat-7741"}),
    );
    let mine = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    let read = rig.deliver("a", &a);
    assert!(read.contains("wombat-7741"), "{read}");
    let from = cursor(&rig);

    // What a bot shows in a turn that a room began is shown in the room.
    let said = rig.ok(
        "chat.say",
        json!({"bot": "a", "text": "Looking.", "caller": a}),
    );
    assert_eq!(said["conv"], "room:r");
    let work = rig.tmp.path().join("a");
    fs::write(work.join("plan.png"), PNG).unwrap();
    let attached = rig.ok("chat.attach", json!({"bot": "a", "path": "plan.png"}));
    assert_eq!(attached["conv"], "room:r");
    let card = json!({"kind": "handoff", "to": "b", "what": "The door"});
    let shown = rig.ok("chat.card", json!({"bot": "a", "card": card}));
    assert_eq!(shown["conv"], "room:r");
    let reacted = rig.ok("chat.react", json!({"bot": "a", "emoji": "👍"}));
    assert_eq!(
        (&reacted["conv"], &reacted["entry"]),
        (&json!("room:r"), &json!(mine))
    );
    let room = timeline(&rig, "room:r");
    let shows: Vec<_> = room
        .iter()
        .map(|entry| {
            (
                entry["kind"].as_str().unwrap(),
                entry["author"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        shows,
        [
            ("text", "user"),
            ("text", "bot:a"),
            ("attachment", "bot:a"),
            ("card", "bot:a")
        ]
    );
    // Of the room's turn, as the room's message is.
    assert!(room.iter().all(|entry| entry["turn"] == room[0]["turn"]));
    assert_eq!(
        room[0]["body"]["reactions"],
        json!([{"emoji": "👍", "by": ["bot:a"]}])
    );
    assert_eq!(
        room[1]["body"],
        json!({"text": "Looking.", "source": "say"})
    );
    // And not in its own chat, which has the room's message and nothing more.
    assert_eq!(timeline(&rig, "bot:a").len(), 1);
    let told = events(&rig, &from);
    assert!(
        told.iter().all(|event| event["conv"] == "room:r"),
        "{told:?}"
    );
    // The person reacts there as in any chat.
    let set = rig.ok(
        "reaction.set",
        json!({"conv": "room:r", "entry": room[1]["id"], "emoji": "👎"}),
    );
    assert_eq!(set["reactions"], json!([{"emoji": "👎", "by": ["user"]}]));

    // An edit: who has not read it reads it as it is now, who has is told.
    let from = cursor(&rig);
    let edited = rig.ok(
        "message.edit",
        json!({"conv": "room:r", "entry": mine, "text": "@a @b the door code is wombat-7742"}),
    );
    assert_eq!(edited["told"], json!(["a"]));
    let told = events(&rig, &from);
    let told: Vec<_> = told
        .iter()
        .map(|event| {
            (
                event["type"].as_str().unwrap(),
                event["conv"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(told, [("edited", "bot:b"), ("edited", "room:r")]);
    let shown = entry(&rig, "room:r", &json!(mine));
    assert_eq!(
        (&shown["body"]["text"], &shown["body"]["edited"]),
        (&json!("@a @b the door code is wombat-7742"), &json!(true))
    );
    let history = rig.ok("room.history", json!({"room": "r"}));
    assert_eq!(
        history["messages"][0]["text"],
        "@a @b the door code is wombat-7742"
    );
    let waiting = rig.ok("queue.list", json!({"bot": "b"}));
    let waiting = waiting["messages"][0]["text"].as_str().unwrap();
    assert!(
        waiting.contains("wombat-7742") && !waiting.contains("wombat-7741"),
        "{waiting}"
    );
    // Only the person, and only their own.
    let by_bot = json!({"conv": "room:r", "entry": mine, "text": "@a no", "caller": a});
    assert_eq!(rig.ask("message.edit", by_bot).unwrap_err(), "not_allowed");
    rig.ok(
        "room.send",
        json!({"room": "r", "from": "a", "text": "It is open."}),
    );
    let theirs = timeline(&rig, "room:r").pop().unwrap()["id"].clone();
    let asked = json!({"conv": "room:r", "entry": theirs, "text": "It is shut."});
    assert_eq!(rig.ask("message.edit", asked).unwrap_err(), "not_allowed");
    let asked = json!({"conv": "room:r", "entry": theirs});
    assert_eq!(rig.ask("message.delete", asked).unwrap_err(), "not_allowed");

    // A later message quotes the conversation for whoever it goes to.
    rig.ok(
        "room.send",
        json!({"room": "r", "text": "@b and the alarm?"}),
    );
    let quoted = rig.ok("queue.list", json!({"bot": "b"})).to_string();
    assert!(
        quoted.contains("and the alarm?") && quoted.contains("wombat-7742"),
        "{quoted}"
    );

    // Deleted: cancelled where it still waits, told where it was read, and
    // gone from the room, from both bots' chats and logs, and from what
    // later messages quoted.
    let deleted = rig.ok("message.delete", json!({"conv": "room:r", "entry": mine}));
    assert_eq!(
        (&deleted["told"], &deleted["cancelled"]),
        (&json!(["a"]), &json!(["b"]))
    );
    let shown = entry(&rig, "room:r", &json!(mine));
    assert_eq!(
        (&shown["body"]["deleted"], shown["body"].get("text")),
        (&json!(true), None)
    );
    let gone = |what: &str, text: String| {
        assert!(!text.contains("wombat"), "{what}: {text}");
    };
    gone("the room", json!(timeline(&rig, "room:r")).to_string());
    gone(
        "the room's history",
        rig.ok("room.history", json!({"room": "r"})).to_string(),
    );
    for bot in ["a", "b"] {
        gone(
            "a chat",
            json!(timeline(&rig, &format!("bot:{bot}"))).to_string(),
        );
        gone(
            "a history",
            rig.ok("history.list", json!({"bot": bot, "limit": 200}))
                .to_string(),
        );
        gone(
            "a queue",
            rig.ok("queue.list", json!({"bot": bot, "all": true}))
                .to_string(),
        );
    }
    gone("the events", json!(events(&rig, &start)).to_string());
    gone("the disk", kept(&rig.tmp.path().join(".state/rooms")));
    gone("the disk", kept(&rig.tmp.path().join(".state/messages")));
    gone("the disk", kept(&rig.tmp.path().join(".state/timeline")));

    // b reads the later message, without the one that is gone.
    rig.core
        .set_status(&b, herdr_bot_daemon::core::Status::Idle);
    let read = rig.deliver("b", &b);
    assert!(read.contains("and the alarm?"), "{read}");
    gone("what b reads", read);
    // a is told at its next turn: what was deleted, and what the person did not like.
    let read = rig.say("a", &a, "Thanks.");
    assert!(
        read.contains("Since last turn: in the room Lab, the person reacted 👎 to your message \"Looking.\"; in the room Lab, the person deleted the message they sent at "),
        "{read}"
    );
    gone("what a is told", read);

    // After a restart the room is as it was left.
    let mut rig = rig;
    rig.restart();
    gone("the room", json!(timeline(&rig, "room:r")).to_string());
    gone(
        "the room's history",
        rig.ok("room.history", json!({"room": "r"})).to_string(),
    );
    assert_eq!(
        rig.ok("room.history", json!({"room": "r"}))["messages"][0]["deleted"],
        true
    );
}

/// Adds a line to a log of the daemon's, numbered after its last one: what
/// a change that came in late would have written.
fn late_line(path: &Path, fill: impl FnOnce(&mut Value)) {
    let log = fs::read_to_string(path).unwrap();
    let last: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
    let mut line = json!({"seq": last["seq"].as_u64().unwrap() + 1, "at": last["at"]});
    fill(&mut line);
    fs::write(path, format!("{log}{line}\n")).unwrap();
}

#[test]
fn an_edit_that_comes_after_the_deletion_puts_nothing_back() {
    let mut rig = Rig::new();
    let a = rig.bot("a", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "Lab", "members": ["a"]}),
    );
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "The code is wombat-7741"}),
    );
    let id = sent["message"]["message_id"].as_str().unwrap().to_owned();
    rig.deliver("a", &a);
    rig.ok("bot.reply", json!({"bot": "a", "text": "Got it."}));
    let posted = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a the door is wombat-7741"}),
    );
    let room_id = posted["message"]["message_id"].as_str().unwrap().to_owned();
    rig.ok(
        "message.delete",
        json!({"conv": "bot:a", "entry": format!("m-{id}")}),
    );
    rig.ok(
        "message.delete",
        json!({"conv": "room:r", "entry": format!("m-{room_id}")}),
    );

    // Asked for after the deletion, it is refused, and deleting twice is once.
    for (conv, entry) in [("bot:a", &id), ("room:r", &room_id)] {
        let edit = json!({"conv": conv, "entry": format!("m-{entry}"), "text": "wombat-7742"});
        assert_eq!(rig.ask("message.edit", edit).unwrap_err(), "not_found");
        let again = json!({"conv": conv, "entry": format!("m-{entry}")});
        assert_eq!(rig.ask("message.delete", again).unwrap_err(), "not_found");
    }
    // The store itself refuses, whoever asks: the look at the message and
    // the change are one step, with nothing in between.
    {
        use herdr_bot_daemon::store::Store;
        drop(rig.service.take());
        let mut store = Store::try_open(&rig.home(), 1).unwrap().unwrap();
        let edited = store.edit("a", &id, "wombat-7742".into(), 2);
        assert_eq!(edited.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        let edited = store
            .rooms
            .edit_message("r", &room_id, "wombat-7742".into(), 2);
        assert_eq!(edited.unwrap_err().kind(), std::io::ErrorKind::NotFound);
        assert!(store.delete("a", &id, 2).unwrap().deleted);
        assert!(
            store
                .rooms
                .delete_message("r", &room_id, 2)
                .unwrap()
                .deleted
        );
    }
    let state = rig.tmp.path().join(".state");
    let before = (kept(&state.join("messages")), kept(&state.join("rooms")));

    // A log that such an edit was written into before this was so: reading
    // it again leaves the message deleted.
    late_line(&state.join("messages/a.jsonl"), |line| {
        line["event"] = json!("edited");
        line["message"] = sent["message"].clone();
        line["message"]["text"] = json!("The code is wombat-7742");
        line["message"]["edited"] = json!(true);
        line["message"]["deleted"] = json!(true);
    });
    late_line(&state.join("rooms/r.jsonl"), |line| {
        line["event"] = json!("edited");
        line["message_id"] = json!(room_id);
        line["text"] = json!("@a the door is wombat-7742");
    });
    assert_ne!(before.0, kept(&state.join("messages")));
    rig.restart();
    let gone = |what: &str, text: String| {
        assert!(!text.contains("wombat"), "{what}: {text}");
    };
    let history = rig.ok("history.list", json!({"bot": "a", "limit": 200}));
    gone("the history", history.to_string());
    gone(
        "the queue",
        rig.ok("queue.list", json!({"bot": "a", "all": true}))
            .to_string(),
    );
    gone("the chat", json!(timeline(&rig, "bot:a")).to_string());
    gone("the overview", rig.ok("overview", json!({})).to_string());
    let room = rig.ok("room.history", json!({"room": "r"}));
    gone("the room's history", room.to_string());
    assert_eq!(room["messages"][0]["deleted"], true);
    gone("the room", json!(timeline(&rig, "room:r")).to_string());
    // And a bot that begins anew is told nothing of it.
    let read = rig.say("a", &a, "Hello again.");
    gone("what a reads", read);
}

#[test]
fn a_deleted_message_of_a_room_is_not_delivered_later() {
    let mut rig = Rig::new();
    let a = rig.bot("a", json!({}));
    let b = rig.bot("b", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "Lab", "members": ["a", "b"]}),
    );
    let sent = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a @b the door is wombat-7741"}),
    );
    let id = sent["message"]["message_id"].as_str().unwrap().to_owned();
    rig.ok(
        "message.delete",
        json!({"conv": "room:r", "entry": format!("m-{id}")}),
    );
    let queued = |rig: &Rig, bot: &str| {
        let all = rig.ok("queue.list", json!({"bot": bot, "all": true}));
        all["messages"].as_array().unwrap().len()
    };
    assert_eq!((queued(&rig, "a"), queued(&rig, "b")), (1, 1));

    // A delivery that was recorded and never queued (the daemon stopped in
    // between) is queued when it starts. Not one of a message that is gone.
    let transcript = rig.tmp.path().join(".state/rooms/r.jsonl");
    late_line(&transcript, |line| {
        line["event"] = json!("routed");
        line["message_id"] = json!(id);
        line["target"] = json!({"bot": "b"});
    });
    rig.restart();
    assert_eq!((queued(&rig, "a"), queued(&rig, "b")), (1, 1));
    let history = rig.ok("room.history", json!({"room": "r"}));
    let targets = history["messages"][0]["targets"].to_string();
    assert!(
        targets.contains("the person deleted the message"),
        "{targets}"
    );
    for (bot, address) in [("a", &a), ("b", &b)] {
        let read = rig.say(bot, address, "Anything?");
        assert!(
            !read.contains("wombat") && !read.contains("[herdr room r]"),
            "{read}"
        );
    }
}

#[test]
fn a_turn_stays_the_rooms_when_its_message_is_deleted() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "Lab", "members": ["a"]}),
    );
    let sent = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a the door is wombat-7741"}),
    );
    let mine = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    rig.deliver("a", &a);
    let own = timeline(&rig, "bot:a").len();
    // The person takes it back while the bot is still at it.
    let deleted = rig.ok("message.delete", json!({"conv": "room:r", "entry": mine}));
    assert_eq!(deleted["told"], json!(["a"]));
    let turn = timeline(&rig, "room:r")[0]["turn"].clone();

    // What the bot still shows goes to the room, never into its chat with the person.
    let work = rig.tmp.path().join("a");
    fs::write(work.join("plan.png"), PNG).unwrap();
    let said = rig.ok("chat.say", json!({"bot": "a", "text": "Still looking."}));
    let attached = rig.ok("chat.attach", json!({"bot": "a", "path": "plan.png"}));
    let card = json!({"kind": "handoff", "to": "a", "what": "The door"});
    let shown = rig.ok("chat.card", json!({"bot": "a", "card": card}));
    for showed in [&said, &attached, &shown] {
        assert_eq!(showed["conv"], "room:r", "{showed}");
    }
    let reacted = rig.ok(
        "chat.react",
        json!({"bot": "a", "emoji": "👍", "message": said["entry"]}),
    );
    assert_eq!(reacted["conv"], "room:r");
    // The message itself is no longer there to react to.
    let asked = rig.ask("chat.react", json!({"bot": "a", "emoji": "👍"}));
    assert_eq!(asked.unwrap_err(), "invalid");
    let room = timeline(&rig, "room:r");
    assert_eq!(room.len(), 4);
    assert!(room.iter().all(|entry| entry["turn"] == turn), "{room:?}");
    assert_eq!(room[0]["body"].get("reactions"), None);
    assert_eq!(timeline(&rig, "bot:a").len(), own);
}

/// A bot's chat shows what was said in a room, and never what the room
/// quoted around it for the bot: there is nothing of a deleted message to
/// take out of it later.
#[test]
fn a_chat_never_has_what_a_room_quoted_for_its_bot() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "Lab", "members": ["a"]}),
    );
    let first = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a the door is wombat-7741"}),
    );
    let mine = format!("m-{}", first["message"]["message_id"].as_str().unwrap());
    rig.deliver("a", &a);
    rig.ok(
        "room.send",
        json!({"room": "r", "from": "a", "text": "Noted."}),
    );
    rig.ok("bot.reply", json!({"bot": "a", "text": "Done."}));
    // The next one quotes the first for the bot.
    rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a and the alarm?"}),
    );
    let read = rig.deliver("a", &a);
    assert!(
        read.contains("recent_messages") && read.contains("wombat-7741"),
        "{read}"
    );
    let chat = timeline(&rig, "bot:a");
    let later = chat
        .iter()
        .find(|entry| entry["body"]["text"] == "@a and the alarm?");
    assert_eq!(later.expect("the later message")["body"]["room"], "r");
    // The quote is in the log of what the bot was told, and only there.
    let state = rig.tmp.path().join(".state");
    let own = fs::read_to_string(state.join("timeline/bot-a.jsonl")).unwrap();
    assert_eq!(own.matches("wombat-7741").count(), 1, "{own}");
    assert!(!own.contains("recent_messages"), "{own}");

    rig.ok("message.delete", json!({"conv": "room:r", "entry": mine}));
    for folder in ["timeline", "messages", "rooms"] {
        let left = kept(&state.join(folder));
        assert!(!left.contains("wombat"), "{folder}: {left}");
    }
    let chat = json!(timeline(&rig, "bot:a")).to_string();
    assert!(
        !chat.contains("wombat") && chat.contains("and the alarm?"),
        "{chat}"
    );
    let told = rig
        .ok("events.since", json!({"cursor": null, "wait_ms": 0}))
        .to_string();
    assert!(!told.contains("wombat"), "{told}");
}

#[test]
fn a_bot_gets_a_copy_of_a_file_and_never_the_kept_bytes() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("notes.txt"), "as sent").unwrap();
    let send = || {
        let sent = rig.ok(
            "message.send",
            json!({"bot": "a", "text": "Read this", "attachments": [dir.join("notes.txt")]}),
        );
        rig.deliver("a", &address);
        sent["message"]["attachments"][0].clone()
    };
    let file = send();
    let blob = PathBuf::from(file["path"].as_str().unwrap());
    let sha256 = file["sha256"].as_str().unwrap();
    let folder = rig
        .tmp
        .path()
        .join(".state/inbox/a/files")
        .join(&sha256[..12]);
    let given = folder.join("notes.txt");
    assert_eq!(fs::read_to_string(&given).unwrap(), "as sent");
    // A file of its own: changing it changes nothing that is kept.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&given).unwrap().nlink(), 1);
        assert_eq!(fs::metadata(&blob).unwrap().nlink(), 1);
        assert_ne!(
            fs::metadata(&given).unwrap().ino(),
            fs::metadata(&blob).unwrap().ino()
        );
    }
    fs::write(&given, "changed by the bot").unwrap();
    assert_eq!(fs::read_to_string(&blob).unwrap(), "as sent");
    // Sent again, the copy is what was sent again, also when only its words changed.
    send();
    assert_eq!(fs::read_to_string(&given).unwrap(), "as sent");
    fs::write(&given, "AS SENT").unwrap();
    send();
    assert_eq!(fs::read_to_string(&given).unwrap(), "as sent");

    // A link put in its place is not followed: neither to the kept bytes nor elsewhere.
    #[cfg(unix)]
    {
        let elsewhere = rig.tmp.path().join("elsewhere.txt");
        fs::write(&elsewhere, "not the bot's to change").unwrap();
        for target in [&elsewhere, &blob] {
            fs::remove_file(&given).unwrap();
            std::os::unix::fs::symlink(target, &given).unwrap();
            send();
            assert!(
                !fs::symlink_metadata(&given)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(fs::read_to_string(&given).unwrap(), "as sent");
        }
        assert_eq!(
            fs::read_to_string(&elsewhere).unwrap(),
            "not the bot's to change"
        );
        assert_eq!(fs::read_to_string(&blob).unwrap(), "as sent");
        // Nor a folder on the way that is a link.
        let outside = rig.tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::remove_dir_all(&folder).unwrap();
        std::os::unix::fs::symlink(&outside, &folder).unwrap();
        send();
        assert!(fs::symlink_metadata(&folder).unwrap().is_dir());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(fs::read_to_string(&given).unwrap(), "as sent");
    }
}

#[test]
fn an_image_says_how_large_it_is_and_is_copied_to_where_a_window_shows_it() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("shot.png"), PNG).unwrap();
    fs::write(dir.join("notes.txt"), "hello").unwrap();
    let gif = [b"GIF89a".as_slice(), &[0x40, 0x01, 0xf0, 0x00], &[0; 8]].concat();
    fs::write(dir.join("anim.gif"), gif).unwrap();

    let blob = rig.ok("blob.add", json!({"path": dir.join("shot.png")}))["blob"].clone();
    assert_eq!(
        (&blob["width"], &blob["height"]),
        (&json!(640), &json!(480))
    );
    let got = rig.ok("blob.get", json!({"id": blob["id"]}))["blob"].clone();
    assert_eq!(got, blob);
    let gif = rig.ok("blob.add", json!({"path": dir.join("anim.gif")}))["blob"].clone();
    assert_eq!((&gif["width"], &gif["height"]), (&json!(320), &json!(240)));
    // Anything else has none.
    let text = rig.ok("blob.add", json!({"path": dir.join("notes.txt")}))["blob"].clone();
    assert_eq!((text.get("width"), text.get("height")), (None, None));
    // A message and its entry have them, and so has what a bot attaches.
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "attachments": [blob["id"]]}),
    );
    assert_eq!(sent["message"]["attachments"][0]["width"], 640);
    assert_eq!(
        timeline(&rig, "bot:a")[0]["body"]["attachments"][0]["height"],
        480
    );
    fs::write(rig.tmp.path().join("a/made.png"), PNG).unwrap();
    let attached = rig.ok("chat.attach", json!({"bot": "a", "path": "made.png"}));
    assert_eq!(attached["attachment"]["width"], 640);

    // A copy inside the app's home, by what it is.
    let app = rig.tmp.path().join("app-home");
    fs::create_dir_all(&app).unwrap();
    let view = rig.ok("blob.view", json!({"id": blob["id"], "app_home": app}));
    let sha256 = blob["sha256"].as_str().unwrap();
    assert_eq!(view["path"], format!("data/bots-images/{sha256}.png"));
    assert_eq!(view["blob"], blob);
    let copy = app.join("data/bots-images").join(format!("{sha256}.png"));
    assert_eq!(fs::read(&copy).unwrap(), PNG);
    let kept_at = PathBuf::from(blob["path"].as_str().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&copy).unwrap().nlink(), 1);
        assert_ne!(
            fs::metadata(&copy).unwrap().ino(),
            fs::metadata(&kept_at).unwrap().ino()
        );
    }
    // Changed there, the kept bytes are as they were, and it is made again.
    fs::write(&copy, "scribbled").unwrap();
    assert_eq!(fs::read(&kept_at).unwrap(), PNG);
    rig.ok("blob.view", json!({"id": blob["id"], "app_home": app}));
    assert_eq!(fs::read(&copy).unwrap(), PNG);
    #[cfg(unix)]
    {
        let elsewhere = rig.tmp.path().join("elsewhere.png");
        fs::write(&elsewhere, "someone's").unwrap();
        fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &copy).unwrap();
        rig.ok("blob.view", json!({"id": blob["id"], "app_home": app}));
        assert!(
            !fs::symlink_metadata(&copy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "someone's");
    }

    // Only an image that a chat shows, only into a folder that is there,
    // and only for the person.
    let asked = json!({"id": text["id"], "app_home": app});
    assert_eq!(rig.ask("blob.view", asked).unwrap_err(), "invalid");
    let nowhere = json!({"id": blob["id"], "app_home": rig.tmp.path().join("none")});
    assert_eq!(rig.ask("blob.view", nowhere).unwrap_err(), "invalid");
    let relative = json!({"id": blob["id"], "app_home": "app-home"});
    assert_eq!(rig.ask("blob.view", relative).unwrap_err(), "invalid");
    let unknown = json!({"id": format!("b-{}", "0".repeat(64)), "app_home": app});
    assert_eq!(rig.ask("blob.view", unknown).unwrap_err(), "not_found");
    let by_bot = json!({"id": blob["id"], "app_home": app, "caller": address});
    assert_eq!(rig.ask("blob.view", by_bot).unwrap_err(), "not_allowed");
    let big = dir.join("big.png");
    let file = fs::File::create(&big).unwrap();
    std::io::Write::write_all(&mut &file, PNG).unwrap();
    file.set_len(16 * 1024 * 1024 + 1).unwrap();
    let big = rig.ok("blob.add", json!({"path": big}))["blob"].clone();
    let asked = json!({"id": big["id"], "app_home": app});
    assert_eq!(rig.ask("blob.view", asked).unwrap_err(), "invalid");
}

#[test]
fn a_file_is_copied_under_its_own_name_to_where_the_person_opens_it() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("shot.png"), PNG).unwrap();
    fs::write(dir.join("notes.txt"), "hello").unwrap();
    fs::write(dir.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::write(dir.join("page.html"), "<script>1</script>").unwrap();
    fs::write(dir.join("fake.png"), "MZ not a picture").unwrap();
    fs::write(dir.join("report.pdf"), "%PDF-1.7 ...").unwrap();
    let app = rig.tmp.path().join("app-home");
    fs::create_dir_all(&app).unwrap();
    let add = |name: &str| rig.ok("blob.add", json!({"path": dir.join(name)}))["blob"].clone();
    let open = |blob: &Value, name: Option<&str>| {
        let mut asked = json!({"id": blob["id"], "app_home": app});
        if let Some(name) = name {
            asked["name"] = json!(name);
        }
        rig.ok("blob.open", asked)
    };

    // Under the name it has, in a folder of its own, and a copy as a bot's is.
    let png = add("shot.png");
    let sha256 = png["sha256"].as_str().unwrap();
    let opened = open(&png, None);
    assert_eq!(opened["path"], format!("data/bots-files/{sha256}/shot.png"));
    assert_eq!(opened["open"], true);
    assert_eq!(opened["blob"], png);
    let copy = app.join("data/bots-files").join(sha256).join("shot.png");
    assert_eq!(fs::read(&copy).unwrap(), PNG);
    let kept_at = PathBuf::from(png["path"].as_str().unwrap());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(fs::metadata(&copy).unwrap().nlink(), 1);
        assert_ne!(
            fs::metadata(&copy).unwrap().ino(),
            fs::metadata(&kept_at).unwrap().ino()
        );
    }
    // Changed there, the kept bytes are as they were, and it is made again.
    fs::write(&copy, "scribbled").unwrap();
    open(&png, None);
    assert_eq!(fs::read(&copy).unwrap(), PNG);
    assert_eq!(fs::read(&kept_at).unwrap(), PNG);
    #[cfg(unix)]
    {
        // Neither a link at its place nor one at its folder's is followed.
        let elsewhere = rig.tmp.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("theirs.png"), "someone's").unwrap();
        fs::remove_file(&copy).unwrap();
        std::os::unix::fs::symlink(elsewhere.join("theirs.png"), &copy).unwrap();
        open(&png, None);
        assert!(!fs::symlink_metadata(&copy).unwrap().is_symlink());
        assert_eq!(
            fs::read_to_string(elsewhere.join("theirs.png")).unwrap(),
            "someone's"
        );
        let folder = copy.parent().unwrap();
        fs::remove_dir_all(folder).unwrap();
        std::os::unix::fs::symlink(&elsewhere, folder).unwrap();
        open(&png, None);
        assert!(fs::symlink_metadata(folder).unwrap().is_dir());
        assert!(!elsewhere.join("shot.png").exists());
    }

    // The name of the message at hand, when the bytes were kept under another.
    let again = open(&png, Some("../../chart of May.png"));
    assert_eq!(
        again["path"],
        format!("data/bots-files/{sha256}/chart of May.png")
    );
    assert_eq!(again["blob"]["name"], "chart of May.png");
    assert_eq!(again["open"], true);
    // A picture whose name says nothing, or something else, ends as what it is.
    let plain = open(&png, Some("shot"));
    assert_eq!(plain["path"], format!("data/bots-files/{sha256}/shot.png"));
    let odd = open(&png, Some("shot.txt"));
    assert_eq!(
        (&odd["path"], &odd["open"]),
        (
            &json!(format!("data/bots-files/{sha256}/shot.txt.png")),
            &json!(true)
        )
    );
    // A name that Windows keeps for a device is not one a file gets.
    let device = open(&png, Some("NUL.png"));
    assert_eq!(device["path"], format!("data/bots-files/{sha256}/_NUL.png"));

    // Text and PDF are opened too.
    for name in ["notes.txt", "report.pdf"] {
        let opened = open(&add(name), None);
        assert_eq!(opened["open"], true, "{name}");
        assert!(opened["path"].as_str().unwrap().ends_with(name), "{opened}");
    }
    // Nothing that runs or carries a program, whatever it is called, and
    // nothing whose bytes are not what its name says: those are only shown.
    let script = add("run.sh");
    assert_eq!(open(&script, None)["open"], false);
    assert_eq!(open(&add("page.html"), None)["open"], false);
    assert_eq!(open(&add("fake.png"), None)["open"], false);
    for name in ["run.exe", "run.desktop", "run.txt.lnk", "run", "notes.svg"] {
        let shown = open(&script, Some(name));
        assert_eq!(shown["open"], false, "{name}");
        assert!(shown["path"].as_str().unwrap().ends_with(name), "{shown}");
    }
    assert_eq!(open(&add("report.pdf"), Some("report.txt"))["open"], false);
    assert_eq!(open(&script, Some("song.mp3"))["open"], true);

    // Only into a folder that is there, and only for the person.
    let nowhere = json!({"id": png["id"], "app_home": rig.tmp.path().join("none")});
    assert_eq!(rig.ask("blob.open", nowhere).unwrap_err(), "invalid");
    let relative = json!({"id": png["id"], "app_home": "app-home"});
    assert_eq!(rig.ask("blob.open", relative).unwrap_err(), "invalid");
    let unknown = json!({"id": format!("b-{}", "0".repeat(64)), "app_home": app});
    assert_eq!(rig.ask("blob.open", unknown).unwrap_err(), "not_found");
    let by_bot = json!({"id": png["id"], "app_home": app, "caller": address});
    assert_eq!(rig.ask("blob.open", by_bot).unwrap_err(), "not_allowed");
}

#[test]
fn the_names_of_files_are_masked_where_the_person_reads_a_history() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "R", "members": ["a"]}),
    );
    let token = format!("ghp_{}", "a1".repeat(18));
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{token}.txt"));
    fs::write(&path, "x").unwrap();
    rig.ok(
        "message.send",
        json!({"bot": "a", "text": "See", "attachments": [path]}),
    );
    rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a see", "attachments": [path]}),
    );

    let history = rig.ok("history.list", json!({"bot": "a", "limit": 200}));
    let name = &history["entries"][0]["message"]["attachments"][0]["name"];
    assert_eq!(name, "[hidden: github_token].txt");
    let room = rig.ok("room.history", json!({"room": "r"}));
    assert_eq!(
        room["messages"][0]["attachments"][0]["name"],
        "[hidden: github_token].txt"
    );
    assert!(!room.to_string().contains(&token), "{room}");
    // The bot itself gets the name as it is: it opens the file by it.
    let own = rig.ok(
        "history.list",
        json!({"bot": "a", "limit": 200, "caller": address}),
    );
    let name = own["entries"][0]["message"]["attachments"][0]["name"]
        .as_str()
        .unwrap();
    assert_eq!(name, format!("{token}.txt"));
}

#[test]
fn cards_and_reactions_are_tools_that_need_no_question() {
    use herdr_bot_daemon::tools::catalog;
    let listed = catalog::listed(false, false);
    let quiet = json!({"destructiveHint": false, "openWorldHint": false});
    let find = |name: &str| {
        let tools = listed.as_array().unwrap().iter();
        tools
            .clone()
            .find(|tool| tool["name"] == name)
            .unwrap()
            .clone()
    };
    for name in ["card", "react"] {
        assert_eq!(find(name)["annotations"], quiet, "{name}");
        assert_eq!(find(name)["inputSchema"]["additionalProperties"], false);
    }
    assert_eq!(
        find("card")["inputSchema"]["properties"]["kind"]["enum"],
        json!(["link", "items", "progress", "handoff", "table"])
    );
    // The descriptions are sentences, without runs of spaces in them.
    for tool in listed.as_array().unwrap() {
        let about = tool["description"].as_str().unwrap();
        assert!(!about.contains("  "), "{}: {about:?}", tool["name"]);
    }

    let given = json!({"kind": "link", "title": "T", "url": "https://example.com", "update": "e-4", "summary": null});
    let card = catalog::request("card", &given, "a").unwrap();
    assert_eq!(card.op, "chat.card");
    assert_eq!(
        json!(card.params),
        json!({"bot": "a", "update": "e-4", "card": {"kind": "link", "title": "T", "url": "https://example.com"}})
    );
    let react = catalog::request("react", &json!({"emoji": "👍", "bot": "b"}), "a").unwrap();
    assert_eq!(
        (react.op.as_str(), json!(react.params)),
        ("chat.react", json!({"bot": "a", "emoji": "👍"}))
    );
    let told = catalog::said("card", &json!({"entry": "e-4"}), "a");
    assert!(
        told.contains("update set to that") && told.contains("e-4"),
        "{told}"
    );

    // A terminal bot runs them from its shell or by MCP: what they do is in
    // the chat, and no line beside it says that a tool was used.
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    for (tool, ok) in [("card", true), ("react", true), ("card", false)] {
        let noted = rig.ok("tool.note", json!({"bot": "a", "tool": tool, "args": {}, "ok": ok, "output": "", "caller": address}));
        assert_eq!(noted["noted"], !ok, "{tool}");
    }

    // A bot that calls one from its answer is not asked.
    rig.ok("bot.update", json!({"id": "a", "reply_tools": true}));
    let block = "Here.\n```nightherd-tool\n{\"tool\": \"card\", \"arguments\": {\"kind\": \"handoff\", \"to\": \"b\", \"what\": \"The search\"}}\n```\n";
    rig.say("a", &address, "Hand it over");
    rig.ok("bot.reply", json!({"bot": "a", "text": block}));
    let cards = |rig: &Rig| {
        let entries = timeline(rig, "bot:a").into_iter();
        entries.filter(|entry| entry["kind"] == "card").count()
    };
    assert_eq!(cards(&rig), 1);
    // Asked for by a session, the review lets both through unseen, after
    // the rules of the person's that refuse or ask.
    use herdr_bot_daemon::config::Autonomy;
    use herdr_bot_daemon::review::{self, Asked, Outcome, Places};
    let home = rig.home();
    let places = Places::of(&home, "a").unwrap();
    let args = json!({"emoji": "👍"});
    let cwd = rig.tmp.path().join("a");
    let decide = |tool: &str| {
        let asked = Asked {
            bot: "a",
            tool,
            args: &args,
            cwd: &cwd,
            places: &places,
            autonomy: Autonomy::Balanced,
            outside: false,
            coding: false,
        };
        review::decide(&asked, &review::load(&home)).outcome
    };
    for tool in ["mcp__herdr__card", "mcp__herdr__react"] {
        assert_eq!(decide(tool), Outcome::Allow, "{tool}");
    }
    rig.ok(
        "review.add",
        json!({"action": "deny", "tool": "mcp__herdr__card"}),
    );
    rig.ok(
        "review.add",
        json!({"action": "ask", "tool": "mcp__herdr__react", "bot": "a"}),
    );
    assert_eq!(decide("mcp__herdr__card"), Outcome::Deny);
    assert_eq!(decide("mcp__herdr__react"), Outcome::Ask);

    // A session's claude need not ask for either, and every bot is told of both.
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.turn("a", "hello");
    let settings = fakes.read(".state/harness/a.session.json");
    assert!(
        settings.contains("mcp__herdr__card") && settings.contains("mcp__herdr__react"),
        "{settings}"
    );
    let context = fakes.ok("context.show", json!({"bot": "a"}))["text"].to_string();
    for line in [
        "- card: show a structured summary that the person can act on.",
        "- react: add an emoji reaction to a message.",
        "- Use a card when a short structured view is easier to read than a paragraph.",
        "- React with an emoji only when a reaction fully replaces a reply.",
    ] {
        assert!(context.contains(line), "{line}: {context}");
    }
}

/// The program itself, on a home without a daemon and never with a real hc.
fn botd(home: &Path, args: &[&str]) -> (bool, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
    command
        .env("HERDR_BOT_HOME", home)
        .env("HERDR_BOT_HC", home.join("no-hc-here"))
        .env("NIGHTHERD_VAULT_BACKEND", "file")
        .env("NIGHTHERD_REVIEWER", "off")
        .current_dir(home);
    for said in ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"] {
        command.env_remove(said);
    }
    let output = command.args(args).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    (output.status.success(), text)
}

#[test]
fn the_command_line_has_each_of_them() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let run = |args: &[&str]| {
        let (ok, text) = botd(home, args);
        assert!(ok, "{args:?}: {text}");
        text
    };
    let json = |args: &[&str]| -> Value {
        let text = run(&[&["--json"], args].concat());
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{args:?}: {e}: {text}"))
    };
    run(&["bot", "create", "a", "--driver", "terminal"]);
    run(&["bot", "create", "b", "--driver", "terminal"]);
    run(&["room", "create", "r", "--member", "a,b"]);
    let sent = json(&["send", "a", "Buy mlik"]);
    let entry = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());

    // A message of the person's, in a bot's chat.
    let edited = run(&["message", "edit", "bot:a", &entry, "Buy milk"]);
    assert_eq!(edited.trim(), format!("edited {entry}"));
    let listed = run(&["timeline", "bot:a"]);
    assert!(listed.contains("Buy milk [queued] [edited]"), "{listed}");
    let reacted = run(&["react", "bot:a", &entry, "👍"]);
    assert_eq!(reacted.trim(), format!("{entry}\t👍 1"));
    assert!(run(&["timeline", "bot:a"]).contains("{👍 1}"));
    let off = json(&["react", "bot:a", &entry, "👍", "--remove"]);
    assert_eq!(off["reactions"], json!([]));
    let (ok, refused) = botd(home, &["react", "bot:a", &entry, "nice"]);
    assert!(!ok && refused.contains("not an emoji"), "{refused}");
    let token = format!("ghp_{}", "a1".repeat(18));
    let (ok, refused) = botd(
        home,
        &["message", "edit", "bot:a", &entry, &format!("Use {token}")],
    );
    assert!(
        !ok && refused.contains("looks like it has a secret"),
        "{refused}"
    );
    run(&[
        "message",
        "edit",
        "bot:a",
        &entry,
        "--keep-secret",
        "--",
        &format!("--use {token}"),
    ]);
    let deleted = run(&["message", "delete", "bot:a", &entry]);
    assert!(
        deleted.starts_with(&format!("deleted {entry}; it was not read yet by a")),
        "{deleted}"
    );
    let listed = run(&["timeline", "bot:a"]);
    assert!(
        listed.contains("(deleted)") && !listed.contains("milk"),
        "{listed}"
    );
    let events = run(&["history", "a"]);
    assert!(
        events.contains("deleted") && !events.contains("milk"),
        "{events}"
    );

    // And in a room.
    let sent = json(&["room", "send", "r", "@a hello thre"]);
    let entry = format!("m-{}", sent["message"]["message_id"].as_str().unwrap());
    run(&["message", "edit", "room:r", &entry, "@a hello there"]);
    assert!(run(&["room", "history", "r"]).contains("hello there"));
    run(&["react", "room:r", &entry, "🎉"]);
    let listed = run(&["timeline", "room:r"]);
    assert!(
        listed.contains("@a hello there [edited] {🎉 1}"),
        "{listed}"
    );
    run(&["message", "delete", "room:r", &entry]);
    let listed = run(&["timeline", "room:r"]) + &run(&["room", "history", "r"]);
    assert!(!listed.contains("hello"), "{listed}");

    // What a bot runs: a card, changed later, and a reaction.
    let shown = json(&[
        "tool",
        "card",
        "--bot",
        "a",
        "kind=progress",
        "label=Indexing",
        "progress=10",
    ]);
    let card = shown["result"]["entry"].as_str().unwrap().to_owned();
    assert!(shown["text"].as_str().unwrap().contains(&card), "{shown}");
    let update = format!("update={card}");
    run(&[
        "tool",
        "card",
        "--bot",
        "a",
        "kind=progress",
        "label=Indexing",
        "progress=90",
        &update,
    ]);
    let listed = run(&["timeline", "bot:a"]);
    assert!(listed.contains("[progress card] Indexing 90%"), "{listed}");
    let (ok, refused) = botd(
        home,
        &[
            "tool",
            "card",
            "--bot",
            "a",
            "kind=link",
            "title=T",
            "url=javascript:x",
        ],
    );
    assert!(!ok && refused.contains("http"), "{refused}");
    let items = r#"items=[{"text":"Book","status":"done"},{"text":"Mail"}]"#;
    run(&["tool", "card", "--bot", "a", "kind=items", items]);
    assert!(run(&["timeline", "bot:a"]).contains("[items card] Book (done); Mail"));
    let message = format!("message={card}");
    run(&["tool", "react", "--bot", "a", "emoji=✅", &message]);
    assert!(run(&["timeline", "bot:a"]).contains("{✅ 1}"));
    let listed = run(&["tool", "list"]);
    assert!(
        listed.contains("card\t") && listed.contains("react\t"),
        "{listed}"
    );

    // An image, and a copy of it where a window shows it.
    fs::write(home.join("shot.png"), PNG).unwrap();
    let added = run(&["blob", "add", "shot.png"]);
    assert!(
        added.contains("shot.png (image/png, 29 B, 640x480)"),
        "{added}"
    );
    let id = added.split('\t').next().unwrap();
    let app = home.join("app");
    fs::create_dir_all(&app).unwrap();
    let path = run(&["blob", "view", id, "--app-home", "app"]);
    let path = path.trim();
    assert!(
        path.starts_with("data/bots-images/") && path.ends_with(".png"),
        "{path}"
    );
    assert_eq!(fs::read(app.join(path)).unwrap(), PNG);
    let (ok, refused) = botd(home, &["blob", "view", id]);
    assert!(!ok && refused.contains("--app-home"), "{refused}");

    let help = run(&["--help"]);
    for line in [
        "message edit <conv> <entry> <text>",
        "message delete <conv> <entry>",
        "react <conv> <entry> <emoji>",
        "blob view <id> --app-home <dir>",
        "tool card kind=<kind>",
    ] {
        assert!(help.contains(line), "{line}");
    }
}
