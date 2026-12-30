//! `doctor` and `metrics`: what the daemon says of itself and of how much
//! the bots were used, asked of a service over a scratch home and of the
//! `nightherd-botd` program with and without a daemon. Never a real home,
//! a real keychain or a real hc.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::compact::Policy;
use herdr_bot_daemon::doctor::{Report, Status};
use herdr_bot_daemon::metrics::Summary;
use herdr_bot_daemon::{BotHome, Service, ServiceOptions, ipc};
use serde_json::{Value, json};

const HOUR: u64 = 60 * 60 * 1000;
const DAY: u64 = 24 * HOUR;

/// In this order, always.
const CHECKS: [&str; 11] = [
    "daemon",
    "home",
    "core",
    "harnesses",
    "browser",
    "vault",
    "storage",
    "background",
    "remote",
    "links",
    "bots",
];

fn report(rig: &Rig) -> Report {
    serde_json::from_value(rig.ok("doctor.run", json!({}))).unwrap()
}

fn check(report: &Report, id: &str) -> herdr_bot_daemon::doctor::Check {
    report
        .check(id)
        .unwrap_or_else(|| panic!("no {id}: {report:?}"))
        .clone()
}

fn summary(rig: &Rig, params: Value) -> Summary {
    serde_json::from_value(rig.ok("metrics.summary", params)).unwrap()
}

#[test]
fn every_check_is_made_and_only_for_the_person() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.say("a", &address, "hello");

    let found = report(&rig);
    let ids: Vec<&str> = found.checks.iter().map(|check| check.id.as_str()).collect();
    assert_eq!(ids, CHECKS);
    assert_eq!(found.home, rig.tmp.path());
    assert_eq!(found.version, herdr_bot_daemon::VERSION);
    assert_eq!(found.checked_at, "2026-12-22T00:00:00.000Z");
    // As bad as the worst of them.
    let worst = found.checks.iter().map(|check| check.status).max().unwrap();
    assert_eq!(found.status, worst);

    // No daemon serves this service: a command stands in for it.
    let daemon = check(&found, "daemon");
    assert_eq!(
        (daemon.status, daemon.summary.as_str()),
        (Status::Warn, "not running")
    );
    assert!(daemon.fix.unwrap().contains("nightherd-botd core ensure"));
    assert_eq!(check(&found, "home").status, Status::Ok);
    let core = check(&found, "core");
    assert_eq!(
        (core.status, core.summary.as_str()),
        (Status::Ok, "hc 0.0.0 at memory")
    );
    let vault = check(&found, "vault");
    assert_eq!(vault.status, Status::Ok, "{vault:?}");
    assert!(
        vault.summary.contains("0 secrets in an encrypted file"),
        "{vault:?}"
    );
    let storage = check(&found, "storage");
    assert_eq!(storage.status, Status::Ok, "{storage:?}");
    assert!(storage.summary.starts_with("logs "), "{storage:?}");
    let remote = check(&found, "remote");
    assert_eq!(remote.status, Status::Ok, "{remote:?}");
    assert!(
        remote.summary.starts_with("off, 0 paired devices"),
        "{remote:?}"
    );
    let links = check(&found, "links");
    assert_eq!(links.status, Status::Ok, "{links:?}");
    let bots = check(&found, "bots");
    assert_eq!((bots.status, bots.summary.as_str()), (Status::Ok, "1 bot"));
    // The bot's harness is listed with the bot, installed here or not.
    let harnesses = check(&found, "harnesses");
    let listed = harnesses.detail.unwrap();
    assert!(
        listed
            .lines()
            .any(|line| line.starts_with("claude: ") && line.ends_with("(bots: a)")),
        "{listed}"
    );
    let background = check(&found, "background");
    assert!(
        background.summary.contains("autostart") && background.summary.contains("keep-awake off"),
        "{background:?}"
    );
    // Nothing of what was said is in a report.
    let written = serde_json::to_string(&found).unwrap();
    assert!(!written.contains("hello"), "{written}");

    // Once a daemon serves it, it says so, and for how long.
    rig.service().served();
    rig.advance(3 * HOUR + 5 * 60_000);
    let daemon = check(&report(&rig), "daemon");
    assert_eq!(daemon.status, Status::Ok, "{daemon:?}");
    let pid = format!("pid {}", std::process::id());
    assert!(
        daemon.summary.contains("running")
            && daemon.summary.contains(&pid)
            && daemon.summary.ends_with("up 3h 5m"),
        "{daemon:?}"
    );

    // A bot is not told how the machine is set up, nor how much the others did.
    for op in ["doctor.run", "metrics.summary"] {
        assert_eq!(
            rig.ask(op, json!({"caller": address})).unwrap_err(),
            "not_allowed",
            "{op}"
        );
        assert!(rig.ask(op, json!({"more": 1})).is_err(), "{op}");
    }
}

#[test]
fn what_is_wrong_is_found_and_says_what_to_do() {
    let mut rig = Rig::new();
    // Logs are long here after a few lines.
    rig.service = None;
    let options = ServiceOptions {
        compact: Policy {
            max_bytes: 600,
            ..Policy::default()
        },
        ..rig.options()
    };
    let service = Service::open(&rig.home(), rig.core.clone(), options).unwrap();
    rig.service = Some(Arc::new(service));

    let project = rig.tmp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    let address = rig.bot("a", json!({"working_directory": project}));
    rig.bot("own", json!({"command": ["/nowhere/at/all/agent", "--go"]}));
    for n in 0..4 {
        rig.say("a", &address, &format!("message {n}"));
    }
    // One that waits, a file that no message names, a folder that goes, and a bot that cannot be read.
    rig.ok("message.send", json!({"bot": "a", "text": "still waiting"}));
    rig.write("lost.txt", "never sent");
    let lost = rig.tmp.path().join("lost.txt");
    rig.ok("blob.add", json!({"path": lost}));
    fs::remove_dir_all(&project).unwrap();
    rig.write("broken/bot.json", "{ not json");
    rig.advance(2 * HOUR);

    let found = report(&rig);
    assert_eq!(found.status, Status::Fail);

    let bots = check(&found, "bots");
    assert_eq!(bots.status, Status::Fail, "{bots:?}");
    let detail = bots.detail.unwrap();
    assert!(
        detail.contains("broken: its bot.json cannot be used"),
        "{detail}"
    );
    assert!(
        detail.contains("a: the folder it works in is gone"),
        "{detail}"
    );
    assert!(
        detail.contains("a: 1 messages queued for more than an hour"),
        "{detail}"
    );
    let fix = bots.fix.unwrap();
    assert!(fix.contains("--cwd") && fix.contains("queue list"), "{fix}");

    let harnesses = check(&found, "harnesses");
    assert_eq!(harnesses.status, Status::Fail, "{harnesses:?}");
    assert!(
        harnesses
            .summary
            .contains("agent not on the PATH, needed by own"),
        "{harnesses:?}"
    );

    let storage = check(&found, "storage");
    assert_eq!(storage.status, Status::Warn, "{storage:?}");
    let detail = storage.detail.unwrap();
    assert!(
        detail.contains("messages/a.jsonl is ") && detail.contains("due for compaction"),
        "{detail}"
    );
    assert!(detail.contains("1 files of chats"), "{detail}");
    assert!(storage.fix.unwrap().starts_with("nightherd-botd compact"));

    // Without core, a bot in a terminal cannot be reached at all.
    rig.core.state().down = true;
    let core = check(&report(&rig), "core");
    assert_eq!(core.status, Status::Fail, "{core:?}");
    assert!(core.detail.unwrap().contains("in terminals: a"));
    rig.core.state().down = false;

    // Looking changed nothing: the file is still there, and so is the message.
    let cleaned = rig.ok("maintenance.compact", json!({"force": true}));
    assert_eq!(cleaned["reclaimed_files"], 1, "{cleaned}");
    let after = check(&report(&rig), "storage");
    assert!(!after.detail.unwrap_or_default().contains("files of chats"));
}

#[test]
fn usage_is_counted_for_each_bot_and_for_the_days_asked() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({}));
    let b = rig.bot("b", json!({}));
    rig.say("a", &a, "the first secret words");
    rig.ok(
        "bot.reply",
        json!({"bot": "a", "text": "an answer with secret words"}),
    );
    rig.say("b", &b, "for b");
    // Ten days later the first ones are out of a week.
    rig.advance(10 * DAY);
    rig.say("a", &a, "a later one");
    rig.say("a", &a, "and one more");
    rig.ok("bot.reply", json!({"bot": "a", "text": "done"}));
    rig.ok(
        "task.start",
        json!({"bot": "a", "text": "Read the logs", "title": "Logs"}),
    );
    rig.ok("room.create", json!({"id": "r", "members": ["a", "b"]}));
    rig.ok("room.send", json!({"room": "r", "text": "@a look"}));

    let week = summary(&rig, json!({}));
    assert_eq!(week.days, 7);
    assert_eq!(
        (week.since.as_str(), week.until.as_str()),
        ("2026-12-25T00:00:00.000Z", "2027-01-01T00:00:00.000Z")
    );
    let ids: Vec<&str> = week.bots.iter().map(|bot| bot.bot.as_str()).collect();
    assert_eq!(ids, ["a", "b"]);
    let (of_a, of_b) = (&week.bots[0], &week.bots[1]);
    assert_eq!(
        (
            of_a.messages_sent,
            of_a.messages_replied,
            of_a.subagent_runs
        ),
        (3, 1, 1),
        "{of_a:?}"
    );
    assert_eq!(
        (of_b.messages_sent, of_b.messages_replied),
        (0, 0),
        "{of_b:?}"
    );
    // The two that were sent to it, and the one of the room that names it.
    assert_eq!(week.totals.messages_sent, 3);
    assert_eq!(week.totals.room_messages, 1);
    assert_eq!(week.totals.subagent_runs, 1);

    let month = summary(&rig, json!({"days": 30}));
    assert_eq!(month.days, 30);
    let (of_a, of_b) = (&month.bots[0], &month.bots[1]);
    assert_eq!(
        (of_a.messages_sent, of_a.messages_replied),
        (4, 2),
        "{of_a:?}"
    );
    assert_eq!(of_b.messages_sent, 1, "{of_b:?}");
    assert_eq!(month.totals.messages_sent, 5);

    // What is on the disk is counted as it is now, whatever the days.
    let state = rig.home().state_dir();
    let log = fs::metadata(state.join("messages/a.jsonl")).unwrap().len();
    let chat = fs::metadata(state.join("timeline/bot-a.jsonl"))
        .unwrap()
        .len();
    assert_eq!(week.bots[0].log_bytes, log + chat);
    assert_eq!(month.bots[0].log_bytes, log + chat);
    assert!(week.totals.log_bytes >= week.bots.iter().map(|bot| bot.log_bytes).sum::<u64>());
    assert_eq!(week.totals.blob_bytes, 0);
    rig.write("kept.txt", "0123456789");
    let kept = rig.tmp.path().join("kept.txt");
    rig.ok("blob.add", json!({"path": kept}));
    assert!(summary(&rig, json!({})).totals.blob_bytes >= 10);

    // Numbers and ids, and nothing that was said.
    let written = rig.ok("metrics.summary", json!({"days": 30})).to_string();
    for said in ["secret words", "for b", "Read the logs", "Logs", "look"] {
        assert!(!written.contains(said), "{said}: {written}");
    }
    for days in [json!(0), json!(4000), json!("many"), json!(-1)] {
        assert!(
            rig.ask("metrics.summary", json!({"days": days})).is_err(),
            "{days}"
        );
    }
}

// The program

fn bin(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
    command
        .env("HERDR_BOT_HOME", home)
        .env("HERDR_BOT_HC", home.join("no-hc-here"))
        // Never the keychain of whoever runs the tests.
        .env("NIGHTHERD_VAULT_BACKEND", "file")
        .env("NIGHTHERD_REVIEWER", "off")
        .current_dir(home.parent().unwrap());
    for said in ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"] {
        command.env_remove(said);
    }
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    bin(home).args(args).output().unwrap()
}

fn said(home: &Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn answered(home: &Path, args: &[&str]) -> Value {
    let output = bin(home).arg("--json").args(args).output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"));
    assert_eq!(value["ok"], output.status.success(), "{args:?}: {value}");
    value
}

/// `nightherd-botd serve`, killed when the test ends.
struct Daemon(Child);

impl Daemon {
    fn start(home: &Path) -> Self {
        let child = bin(home)
            .arg("serve")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let daemon = Self(child);
        let start = Instant::now();
        while !ipc::daemon_running(&BotHome::at(home).unwrap()) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "daemon did not start"
            );
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_commands_work_with_and_without_a_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("bots");
    let home = home.as_path();

    let help = said(home, &["--help"]);
    for word in ["doctor ", "metrics [--days <n>]", "[OK], [WARN]"] {
        assert!(help.contains(word), "{word}");
    }

    // No home yet: it says so, and makes none by looking.
    let nothing = said(home, &["doctor"]);
    assert!(nothing.contains("[WARN] Daemon: not running"), "{nothing}");
    assert!(
        nothing.contains("[WARN] Home and permissions: ") && nothing.contains("is not there yet"),
        "{nothing}"
    );
    assert!(
        nothing.contains("fix: nightherd-botd core ensure"),
        "{nothing}"
    );
    assert!(!home.exists());
    let nothing = answered(home, &["doctor"]);
    assert_eq!(
        (
            &nothing["status"],
            nothing["checks"].as_array().unwrap().len()
        ),
        (&json!("warn"), 2),
        "{nothing}"
    );
    assert!(!home.exists());

    // Without a daemon the command looks at the files itself.
    said(
        home,
        &["bot", "create", "ada", "--", "/nowhere/at/all/agent"],
    );
    let offline = answered(home, &["doctor"]);
    let ids: Vec<&str> = offline["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|check| check["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, CHECKS, "{offline}");
    let of = |report: &Value, id: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|check| check["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(of(&offline, "daemon")["status"], "warn");
    assert_eq!(of(&offline, "home")["status"], "ok");
    // No hc here, and the bot's own program is nowhere.
    assert_eq!(of(&offline, "core")["status"], "fail", "{offline}");
    assert_eq!(of(&offline, "harnesses")["status"], "fail", "{offline}");
    assert_eq!(offline["status"], "fail");
    for check in offline["checks"].as_array().unwrap() {
        for key in ["id", "name", "status", "summary", "detail", "fix"] {
            assert!(check.get(key).is_some(), "{key}: {check}");
        }
        assert!(
            ["ok", "warn", "fail"].contains(&check["status"].as_str().unwrap()),
            "{check}"
        );
    }
    let shown = said(home, &["doctor"]);
    assert!(
        shown.contains("[FAIL] Harnesses: agent not on the PATH, needed by ada"),
        "{shown}"
    );
    assert!(shown.contains("[OK] Home and permissions: "), "{shown}");
    assert!(shown.contains("       fix: "), "{shown}");
    assert!(shown.trim_end().ends_with("to look at"), "{shown}");

    let usage = answered(home, &["metrics"]);
    assert_eq!(
        (&usage["days"], &usage["bots"][0]["bot"]),
        (&json!(7), &json!("ada")),
        "{usage}"
    );
    let usage = answered(home, &["metrics", "--days", "3"]);
    assert_eq!(usage["days"], 3, "{usage}");
    let shown = said(home, &["metrics", "--days", "30"]);
    assert!(
        shown.starts_with("the last 30 days (") && shown.contains("\nada\t0\t0\t"),
        "{shown}"
    );
    assert_eq!(
        run(home, &["metrics", "--days", "many"]).status.code(),
        Some(2)
    );
    assert_eq!(
        run(home, &["metrics", "--days", "0"]).status.code(),
        Some(1)
    );
    assert_eq!(run(home, &["doctor", "now"]).status.code(), Some(2));

    // With one, it is the daemon's own report.
    let _daemon = Daemon::start(home);
    let online = answered(home, &["doctor"]);
    let daemon = of(&online, "daemon");
    assert_eq!(daemon["status"], "ok", "{online}");
    assert!(
        daemon["summary"]
            .as_str()
            .unwrap()
            .starts_with("running, version "),
        "{daemon}"
    );
    assert_eq!(online["checks"].as_array().unwrap().len(), CHECKS.len());
    assert!(said(home, &["doctor"]).contains("[OK] Daemon: running"));
    assert_eq!(answered(home, &["metrics"])["days"], 7);

    // A bot is refused both.
    for args in [&["doctor"][..], &["metrics"]] {
        let output = bin(home)
            .env("HERDR_BOT_SESSION", "s-0123456789a-0123456789abcdef")
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        let refused: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(refused["ok"], false, "{args:?}: {refused}");
        assert!(
            refused.get("checks").is_none() && refused.get("bots").is_none(),
            "{args:?}: {refused}"
        );
    }
}
