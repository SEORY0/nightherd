//! Stopping a bot: everything that was started from its work ends, also in
//! other bots, and what those do for themselves goes on.

mod common;

use common::Rig;
use herdr_bot_daemon::core::Status;
use herdr_bot_daemon::harness::terminal::StopTimes;
use herdr_bot_daemon::service::TerminalTimes;
use herdr_bot_daemon::{Service, ServiceOptions};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

/// A rig that does not wait long for a program to stop.
fn rig() -> Rig {
    let mut rig = Rig::new();
    reopen(&mut rig);
    rig
}

/// As when the daemon starts again.
fn reopen(rig: &mut Rig) {
    rig.service = None;
    let options = ServiceOptions {
        terminal: TerminalTimes {
            stop: StopTimes {
                deadline: Duration::from_secs(2),
                still: Duration::from_millis(20),
                poll: Duration::from_millis(5),
            },
            ..TerminalTimes::default()
        },
        ..rig.options()
    };
    let service = Service::open(&rig.home(), rig.core.clone(), options).unwrap();
    rig.service = Some(Arc::new(service));
}

/// A bot in a terminal whose program stops when its stop key is pressed.
fn bot(rig: &Rig, id: &str) -> String {
    let address = rig.bot(id, json!({}));
    rig.core
        .state()
        .terminals
        .get_mut(&address)
        .unwrap()
        .stops_on = vec!["esc".into()];
    address
}

/// Gives the bot its next message, and leaves it at work on it.
fn work(rig: &Rig, bot: &str, address: &str) {
    rig.core.set_status(address, Status::Idle);
    let flushed = json!(rig.service().flush_bot(bot, true).unwrap());
    assert_eq!(flushed["outcome"], "delivered", "{flushed}");
}

fn id(sent: &Value) -> String {
    sent["message"]["message_id"].as_str().unwrap().to_owned()
}

fn state(rig: &Rig, bot: &str, message: &str) -> String {
    let history = rig.ok("history.list", json!({"bot": bot}));
    let entries = history["entries"].as_array().unwrap().iter();
    let last = entries
        .rev()
        .find(|entry| entry["message"]["message_id"] == message);
    last.unwrap()["message"]["state"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn task(rig: &Rig, id: &str) -> String {
    let task = rig.ok("task.show", json!({"id": id}));
    task["task"]["state"].as_str().unwrap().to_owned()
}

fn start(rig: &Rig, params: Value) -> String {
    let started = rig.ok("task.start", params);
    started["task"]["id"].as_str().unwrap().to_owned()
}

fn waiting(rig: &Rig, bot: &str) -> Vec<Value> {
    let all = rig.ok("queue.list", json!({"bot": bot}));
    all["messages"].as_array().unwrap().clone()
}

fn notices(rig: &Rig, bot: &str) -> Vec<String> {
    let history = rig.ok("history.list", json!({"bot": bot}));
    let entries = history["entries"].as_array().unwrap().iter();
    let notices = entries.filter(|entry| entry["message"]["kind"] == "notice");
    notices
        .map(|entry| entry["message"]["text"].as_str().unwrap().to_owned())
        .collect()
}

/// Ada at work for the person, who handed something to bob, who started a
/// subagent for it. Bob has work of his own beside.
struct Nested {
    rig: Rig,
    ada: String,
    bob: String,
    /// What ada asked bob.
    asked: String,
    /// Bob's subagent for ada's request, ada's own, and one the person gave bob.
    for_ada: String,
    adas: String,
    bobs: String,
    /// What cy wrote to each of them, which waits.
    to_ada: String,
    to_bob: String,
}

fn nested() -> Nested {
    let rig = rig();
    let (ada, bob) = (bot(&rig, "ada"), bot(&rig, "bob"));
    bot(&rig, "cy");
    rig.ok("message.send", json!({"bot": "ada", "text": "Sort it out"}));
    work(&rig, "ada", &ada);
    let adas = start(&rig, json!({"text": "Look it up", "caller": ada}));
    let asked = id(&rig.ok(
        "dm",
        json!({"from": "ada", "to": "bob", "text": "Your part?", "ask": true}),
    ));
    work(&rig, "bob", &bob);
    let for_ada = start(&rig, json!({"text": "Dig for ada", "caller": bob}));
    // Not from that turn: the person gave bob this one.
    let bobs = start(&rig, json!({"bot": "bob", "text": "Tidy up"}));
    let to_ada = id(&rig.ok(
        "dm",
        json!({"from": "cy", "to": "ada", "text": "By the way"}),
    ));
    let to_bob = id(&rig.ok(
        "dm",
        json!({"from": "cy", "to": "bob", "text": "For later"}),
    ));
    Nested {
        rig,
        ada,
        bob,
        asked,
        for_ada,
        adas,
        bobs,
        to_ada,
        to_bob,
    }
}

#[test]
fn a_stop_ends_what_the_bot_started_also_in_other_bots_and_nothing_else() {
    let Nested {
        rig,
        ada,
        bob,
        asked,
        for_ada,
        adas,
        bobs,
        to_ada,
        to_bob,
    } = nested();
    let stopped = rig.ok("bot.stop", json!({"bot": "ada"}));
    assert_eq!(stopped["stopped"], true, "{stopped}");
    assert_eq!(stopped["remaining"], json!([]));
    // Ada's turn and bob's turn for her; her subagent and the one bob started for her; what waited for her.
    assert_eq!(
        (&stopped["turns"], &stopped["tasks"], &stopped["messages"]),
        (&json!(2), &json!(2), &json!(1)),
        "{stopped}"
    );
    let state_of = rig.core.state();
    assert_eq!(state_of.terminals[&ada].keys, [["esc"]]);
    assert_eq!(state_of.terminals[&bob].keys, [["esc"]]);
    drop(state_of);
    assert_eq!(
        (task(&rig, &adas), task(&rig, &for_ada)),
        ("stopped".into(), "stopped".into())
    );
    assert_eq!(state(&rig, "ada", &to_ada), "cancelled");

    // What bob does for himself goes on, and what waits for him still does.
    assert_ne!(task(&rig, &bobs), "stopped");
    assert_eq!(state(&rig, "bob", &to_bob), "queued");
    // Nobody is told of the ends: ada has nothing to go on with, and no answer of bob's reaches her.
    rig.ok(
        "bot.reply",
        json!({"bot": "bob", "text": "My part.", "answers": asked}),
    );
    rig.service().answers_all();
    assert_eq!(waiting(&rig, "ada"), Vec::<Value>::new());
    rig.core.set_status(&ada, Status::Idle);
    assert_eq!(
        json!(rig.service().flush_bot("ada", true).unwrap())["outcome"],
        "empty"
    );
    // The next message to ada is work like any other.
    rig.ok("message.send", json!({"bot": "ada", "text": "Now this"}));
    work(&rig, "ada", &ada);
    start(&rig, json!({"text": "Anew", "caller": ada}));
}

#[test]
fn what_was_stopped_does_not_begin_again_when_the_daemon_starts_again() {
    let Nested {
        mut rig,
        ada,
        bob,
        for_ada,
        adas,
        bobs,
        to_ada,
        to_bob,
        ..
    } = nested();
    // A routine of ada's that is due: its run ends, the routine stays.
    let routine = rig.ok(
        "routine.create",
        json!({"bot": "ada", "name": "Look", "prompt": "Look around", "when": "every 30m"}),
    );
    let routine = routine["routine"]["id"].as_str().unwrap().to_owned();
    rig.ok("routine.run", json!({"id": routine}));
    rig.service().routine_tick();
    let stopped = rig.ok("bot.stop", json!({"bot": "ada"}));
    assert_eq!(
        (&stopped["stopped"], &stopped["runs"]),
        (&json!(true), &json!(1)),
        "{stopped}"
    );

    reopen(&mut rig);
    for _ in 0..3 {
        rig.advance(10_000);
        rig.service().work_tend();
        rig.service().routine_tick();
        rig.service().answers_all();
        for job in [&adas, &for_ada] {
            assert_eq!(
                rig.service()
                    .tend(job)
                    .unwrap_or_else(|e| panic!("{}", e.message)),
                herdr_bot_daemon::tasks::TaskState::Stopped
            );
        }
        rig.core.set_status(&ada, Status::Idle);
        assert_eq!(
            json!(rig.service().flush_bot("ada", true).unwrap())["outcome"],
            "empty"
        );
    }
    assert_eq!(state(&rig, "ada", &to_ada), "cancelled");
    assert_eq!(
        rig.core.received(&ada).len(),
        1,
        "nothing more was typed to ada"
    );
    assert_eq!(rig.core.received(&bob).len(), 1, "nor to bob for her");
    // The routine is still there, and bob's own work as it was.
    let shown = rig.ok("routine.show", json!({"id": routine}));
    assert_eq!(shown["routine"]["state"], "active", "{shown}");
    let runs = shown["runs"].as_array().unwrap();
    assert!(runs.iter().all(|run| run["state"] == "skipped"), "{runs:?}");
    assert_ne!(task(&rig, &bobs), "stopped");
    assert_eq!(state(&rig, "bob", &to_bob), "queued");
}

#[test]
fn a_stop_that_cannot_be_confirmed_says_what_remains() {
    let Nested {
        rig,
        ada,
        for_ada,
        adas,
        ..
    } = nested();
    // Core is gone: nothing says whether the terminals stopped.
    rig.core.state().down = true;
    let stopped = rig.ok("bot.stop", json!({"bot": "ada"}));
    assert_eq!(stopped["stopped"], false, "{stopped}");
    let remaining = stopped["remaining"].as_array().unwrap();
    let left = |kind: &str, key: &str, value: &str| {
        remaining
            .iter()
            .any(|left| left["kind"] == kind && left[key] == value)
    };
    assert!(
        left("turn", "bot", "ada") && left("turn", "bot", "bob"),
        "{remaining:?}"
    );
    assert!(
        left("task", "id", &adas) && left("task", "id", &for_ada),
        "{remaining:?}"
    );
    assert!(
        remaining
            .iter()
            .all(|left| left["why"].as_str().is_some_and(|why| !why.is_empty()))
    );
    // On record they are over all the same, and the turn that may still run starts nothing.
    assert_eq!(
        (task(&rig, &adas), task(&rig, &for_ada)),
        ("stopped".into(), "stopped".into())
    );
    rig.core.state().down = false;
    let refused = rig.ask("task.start", json!({"text": "One more", "caller": ada}));
    assert_eq!(refused, Err("stopped".into()));
    let refused = rig.ask(
        "dm",
        json!({"from": "ada", "to": "cy", "text": "Carry on for me"}),
    );
    assert_eq!(refused, Err("stopped".into()));
    // Their terminals end once core is back.
    assert_eq!(
        rig.service().tend(&adas).unwrap(),
        herdr_bot_daemon::tasks::TaskState::Stopped
    );
}

#[test]
fn what_goes_on_after_the_turns_that_began_it_is_stopped_too() {
    let Nested {
        rig,
        for_ada,
        adas,
        bobs,
        to_bob,
        ..
    } = nested();
    // Both turns are over; the subagents they started still run.
    for bot in ["ada", "bob"] {
        assert_eq!(
            rig.ok("bot.interrupt", json!({"bot": bot}))["stopped"],
            "turn"
        );
    }
    rig.advance(10_000);
    rig.service().work_tend();
    let stopped = rig.ok("bot.stop", json!({"bot": "ada"}));
    assert_eq!(
        (&stopped["stopped"], &stopped["turns"], &stopped["tasks"]),
        (&json!(true), &json!(0), &json!(2)),
        "{stopped}"
    );
    assert_eq!(
        (task(&rig, &adas), task(&rig, &for_ada)),
        ("stopped".into(), "stopped".into())
    );
    assert_ne!(task(&rig, &bobs), "stopped");
    assert_eq!(state(&rig, "bob", &to_bob), "queued");

    // What was stopped is kept a week, so that nothing late is taken for new. Then it is dropped.
    rig.service().work_tend();
    assert!(!rig.read(".state/work.jsonl").contains("dropped"));
    rig.advance(8 * 24 * 60 * 60 * 1_000);
    rig.service().work_tend();
    let noted = rig.read(".state/work.jsonl");
    let last = noted.lines().last().unwrap();
    assert!(
        last.contains("dropped") && last.contains(&adas) && last.contains(&for_ada),
        "{last}"
    );
}

#[test]
fn a_bot_stops_only_itself() {
    let Nested {
        rig,
        ada,
        bob,
        bobs,
        ..
    } = nested();
    let refused = rig.ask("bot.stop", json!({"bot": "bob", "caller": ada}));
    assert_eq!(refused, Err("not_allowed".into()));
    // Nor does a subagent stop the bot it works for.
    rig.service().tend(&bobs).unwrap();
    let terminal = rig.ok("task.show", json!({"id": bobs}))["task"]["terminal"].clone();
    let refused = rig.ask("bot.stop", json!({"bot": "bob", "caller": terminal}));
    assert_eq!(refused, Err("not_allowed".into()));
    assert_eq!(rig.core.state().terminals[&bob].keys.len(), 0);

    // Its own work it may: with no daemon to answer first, at once.
    let stopped = rig.ok("bot.stop", json!({"bot": "ada", "caller": ada}));
    assert_eq!(stopped["stopped"], true, "{stopped}");
    assert_eq!(rig.core.state().terminals[&bob].keys, [["esc"]]);
    let told = notices(&rig, "ada");
    assert!(
        told.iter()
            .any(|text| text.starts_with("The bot stopped all of its work. Stopped: 2 turns")),
        "{told:?}"
    );
}

#[test]
fn a_plain_word_to_stop_stops_a_bot_at_work_and_is_a_message_otherwise() {
    let rig = rig();
    let ada = bot(&rig, "ada");
    // Nothing to stop: the bot reads it.
    let sent = rig.ok("message.send", json!({"bot": "ada", "text": "stop"}));
    assert_eq!(
        (&sent["message"]["state"], sent.get("stopped")),
        (&json!("queued"), None)
    );
    work(&rig, "ada", &ada);
    assert!(rig.core.received(&ada)[0].ends_with("stop"));

    // More than the word is a message, which changes the direction of the work.
    let job = start(&rig, json!({"text": "Look it up", "caller": ada}));
    let sent = rig.ok(
        "message.send",
        json!({"bot": "ada", "text": "stop the server on port 80"}),
    );
    assert_eq!(sent.get("stopped"), None);
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    assert_eq!(task(&rig, &job), "starting");

    // The word alone, in the person's language, stops everything. The bot never reads it.
    for (n, word) in ["멈춰", "Stop all!"].into_iter().enumerate() {
        let before = rig.core.received(&ada).len();
        let sent = rig.ok("message.send", json!({"bot": "ada", "text": word}));
        assert_eq!(sent["message"]["state"], "cancelled", "{sent}");
        assert_eq!(sent["stopped"]["stopped"], true, "{sent}");
        assert_eq!(rig.core.received(&ada).len(), before);
        if n == 0 {
            assert_eq!(
                (&sent["stopped"]["turns"], &sent["stopped"]["tasks"]),
                (&json!(1), &json!(1))
            );
            assert_eq!(task(&rig, &job), "stopped");
            let told = notices(&rig, "ada");
            assert!(
                told.iter()
                    .any(|text| text
                        .starts_with("You asked to stop. Stopped: 1 turn, 1 background job")),
                "{told:?}"
            );
            // Something waits again: that is enough to stop.
            bot(&rig, "ada2");
            rig.ok(
                "dm",
                json!({"from": "ada2", "to": "ada", "text": "And this"}),
            );
        } else {
            assert_eq!(sent["stopped"]["messages"], 1, "{sent}");
            assert_eq!(waiting(&rig, "ada"), Vec::<Value>::new());
        }
    }
}

#[test]
fn a_member_of_a_room_is_stopped_at_the_rooms_turn_only() {
    let rig = rig();
    let (ada, bob) = (bot(&rig, "ada"), bot(&rig, "bob"));
    rig.ok(
        "room.create",
        json!({"id": "team", "members": ["ada", "bob"]}),
    );
    // Bob is at something of his own; the room's message waits behind it.
    rig.ok("message.send", json!({"bot": "bob", "text": "Own work"}));
    work(&rig, "bob", &bob);
    rig.ok(
        "room.send",
        json!({"room": "team", "text": "@ada @bob what now?"}),
    );
    work(&rig, "ada", &ada);

    let stopped = rig.ok(
        "room.member.stop",
        json!({"room": "team", "bot": "bob", "interrupt": true}),
    );
    assert_eq!(
        stopped["cancelled"].as_array().unwrap().len(),
        1,
        "{stopped}"
    );
    assert_eq!(stopped["stopped"], "idle", "{stopped}");
    assert_eq!(rig.core.state().terminals[&bob].keys.len(), 0);
    // Without the word for it, only what waits is taken back.
    let stopped = rig.ok("room.member.stop", json!({"room": "team", "bot": "ada"}));
    assert_eq!(stopped["stopped"], Value::Null, "{stopped}");
    assert_eq!(rig.core.state().terminals[&ada].keys.len(), 0);
    let stopped = rig.ok(
        "room.member.stop",
        json!({"room": "team", "bot": "ada", "interrupt": true}),
    );
    assert_eq!(stopped["stopped"], "turn", "{stopped}");
    assert_eq!(rig.core.state().terminals[&ada].keys, [["esc"]]);
    // And the turn alone, whatever began it.
    assert_eq!(
        rig.ok("bot.interrupt", json!({"bot": "bob"}))["stopped"],
        "turn"
    );
    assert_eq!(
        rig.ok("bot.interrupt", json!({"bot": "bob"}))["stopped"],
        "idle"
    );
}
