//! The `nightherd-botd` program, with and without a daemon, and never with a real hc.

use std::io::Write;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use herdr_bot_daemon::BotHome;
use herdr_bot_daemon::ipc;
use serde_json::{Value, json};

fn bin(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
    command
        .env("HERDR_BOT_HOME", home)
        .env("HERDR_BOT_HC", home.join("no-hc-here"))
        // Never the keychain of whoever runs the tests.
        .env("NIGHTHERD_VAULT_BACKEND", "file")
        // And never a model of theirs to look at what a bot asks for.
        .env("NIGHTHERD_REVIEWER", "off")
        .current_dir(home);
    // The tests may themselves run in a terminal of herdr-core, or in a bot's session.
    for said in ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"] {
        command.env_remove(said);
    }
    command
}

fn run(home: &Path, args: &[&str]) -> Output {
    bin(home).args(args).output().unwrap()
}

/// The JSON a command prints, checked against its exit code.
fn json(home: &Path, args: &[&str]) -> Value {
    let output = bin(home).arg("--json").args(args).output().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!("{args:?}: {e}: {output:?}");
    });
    assert_eq!(value["ok"], output.status.success(), "{args:?}: {value}");
    value
}

fn text(home: &Path, args: &[&str]) -> String {
    let output = run(home, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

/// `nightherd-botd serve`, killed when the test ends.
struct Daemon(Child);

impl Daemon {
    fn start(home: &Path) -> Self {
        let child = bin(home).arg("serve").stderr(Stdio::null()).spawn().unwrap();
        let daemon = Self(child);
        let start = Instant::now();
        while !ipc::daemon_running(&BotHome::at(home).unwrap()) {
            assert!(start.elapsed() < Duration::from_secs(10), "daemon did not start");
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
fn version_and_help_print() {
    let tmp = tempfile::tempdir().unwrap();
    assert!(text(tmp.path(), &["version"]).starts_with("nightherd-botd "));
    assert!(json(tmp.path(), &["version"])["version"].is_string());
    let help = text(tmp.path(), &["--help"]);
    for word in ["serve", "status", "core ensure", "bot create", "send", "dm", "queue flush", "history", "room send", "timeline <conv>", "timeline seen", "events [--cursor", "bot continue"] {
        assert!(help.contains(word), "{word}");
    }
    assert_eq!(text(tmp.path(), &["bot", "create", "--help"]), help);
}

#[test]
fn a_conversation_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    text(home, &["send", "ada", "Hello"]);
    let shown = text(home, &["timeline", "bot:ada"]);
    assert!(shown.contains("\tuser\ttext\tHello [queued]"), "{shown}");
    let listed = json(home, &["timeline", "bot:ada", "--limit", "1"]);
    assert_eq!(listed["entries"][0]["body"]["text"], "Hello", "{listed}");
    assert!(listed["cursor"].is_string() && listed["live"].is_object(), "{listed}");
    assert_eq!(json(home, &["timeline", "bot:ada", "--before", "1"])["entries"], json!([]));

    // Without a daemon nothing happens that could be waited for.
    let begun = json(home, &["events"]);
    assert_eq!(begun["events"], json!([]), "{begun}");
    let cursor = begun["cursor"].as_str().unwrap();
    let start = Instant::now();
    let next = json(home, &["events", "--cursor", cursor, "--conv", "bot:ada", "--wait", "8000"]);
    assert!(start.elapsed() < Duration::from_secs(6), "{:?}", start.elapsed());
    assert_eq!(next["reset"], true, "{next}");
    assert!(text(home, &["events", "--cursor", cursor]).starts_with("reset: "));

    assert_eq!(text(home, &["timeline", "seen"]), "bot:ada\tseen 0\tlast 0\n");
    assert_eq!(text(home, &["timeline", "seen", "bot:ada"]), "bot:ada\tseen 1\tlast 0\n");
    assert_eq!(json(home, &["timeline", "seen"])["seen"]["bot:ada"], 1);
    // Nothing broke that could be gone on with.
    assert_eq!(json(home, &["bot", "continue", "ada"])["code"], "not_found");
    let wrong = [
        &["timeline"][..],
        &["timeline", "bot:ada", "more"],
        &["timeline", "seen", "--seq", "1"],
        &["events", "--wait", "soon"],
        &["bot", "continue"],
    ];
    for wrong in wrong {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }
    assert_eq!(run(home, &["timeline", "bot:nobody"]).status.code(), Some(1));
}

#[test]
fn files_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    std::fs::write(home.join("first.txt"), "the same words").unwrap();
    let blob = json(home, &["blob", "add", "first.txt"])["blob"].clone();
    let id = blob["id"].as_str().unwrap();
    assert_eq!(blob["name"], "first.txt");

    // A blob goes under the name the message gives it, and without one as it was kept.
    let named = format!("{id}:notes of May.md");
    let sent = json(home, &["send", "ada", "--attach", &named, "--attach", "first.txt"]);
    let files = sent["message"]["attachments"].as_array().unwrap().clone();
    assert_eq!(files.len(), 1, "the same bytes once: {sent}");
    assert_eq!((&files[0]["name"], &files[0]["mime"], &files[0]["id"]), (&json!("notes of May.md"), &json!("text/markdown"), &blob["id"]));
    let sent = json(home, &["send", "ada", "--attach", id]);
    assert_eq!(sent["message"]["attachments"][0]["name"], "first.txt");
    let sent = json(home, &["send", "ada", "--attach", &format!("{id}:")]);
    assert_eq!(sent["message"]["attachments"][0]["name"], "first.txt");

    // A copy to open, under that name: what is safe is opened, the rest shown.
    let app = home.join("app");
    std::fs::create_dir(&app).unwrap();
    let app = app.to_string_lossy().into_owned();
    let sha256 = blob["sha256"].as_str().unwrap();
    assert_eq!(text(home, &["blob", "open", id, "--app-home", &app]), format!("open\tdata/bots-files/{sha256}/first.txt\n"));
    assert_eq!(text(home, &["blob", "open", id, "--app-home", &app, "--name", "run.sh"]), format!("reveal\tdata/bots-files/{sha256}/run.sh\n"));
    assert_eq!(std::fs::read_to_string(home.join("app/data/bots-files").join(sha256).join("run.sh")).unwrap(), "the same words");
    assert_eq!(run(home, &["blob", "open", id]).status.code(), Some(2));
    // Only the person.
    let as_bot = bin(home).env("HERDR_BOT_SESSION", "s-0123456789a-0123456789abcdef").args(["--json", "blob", "open", id, "--app-home", &app]).output().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&as_bot.stdout).unwrap()["ok"], false);
}

#[test]
fn search_and_summaries_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    text(home, &["know", "save", "project", "결제 오류 INC-2026-0412 는 환불 한도 설정 때문이었다."]);
    text(home, &["send", "ada", "환불 한도를 올려 줘"]);
    // A fact by its id, word for word, and what was said with where it is.
    let found = text(home, &["search", "inc-2026-0412"]);
    assert!(found.starts_with("fact\tf-1\t") && found.trim_end().ends_with("\t(word for word)"), "{found}");
    let said = text(home, &["search", "환불 한도", "--scope", "chats"]);
    assert!(said.starts_with("said\tbot:ada\tm-") && said.contains("\tuser\t환불 한도를 올려 줘"), "{said}");
    assert_eq!(text(home, &["search", "환불", "--scope", "memory", "--since", "2100-01-01"]), "nothing found\n");
    assert_eq!(text(home, &["search", "지불 에러", "--literal"]), "nothing found\n");
    let listed = json(home, &["search", "지불 에러", "--bot", "ada", "--limit", "1"]);
    assert_eq!((&listed["results"], &listed["semantic"]), (&serde_json::json!([]), &serde_json::json!(false)), "{listed}");
    assert_eq!(json(home, &["search", "환불", "--since", "soon"])["code"], "invalid");
    // Nothing is summed up yet.
    assert_eq!(json(home, &["summary", "list", "bot:ada"])["summaries"], serde_json::json!([]));
    // What search goes by, and whether summaries are written, are settings.
    assert!(text(home, &["settings", "set", "embedder", "ollama", "bge-m3"]).contains("\nembedder: ollama bge-m3 at http://127.0.0.1:11434\n"));
    assert_eq!(json(home, &["settings", "set", "embedder", "ollama", "bge-m3", "https://example.com"])["code"], "invalid");
    assert!(text(home, &["settings", "set", "embedder", "none"]).contains("\nembedder: none (search goes by words)\n"));
    // After -- a fact or a query may begin with dashes.
    let dashed = json(home, &["know", "save", "project", "--", "--release is the flag of the launch script"]);
    assert_eq!(dashed["fact"]["text"], "--release is the flag of the launch script", "{dashed}");
    let found = json(home, &["search", "--scope", "memory", "--", "--release"]);
    assert_eq!(found["results"][0]["fact"]["id"], dashed["fact"]["id"], "{found}");
    let fixed = json(home, &["know", "correct", dashed["fact"]["id"].as_str().unwrap(), "--", "--fast is the flag of the launch script"]);
    assert_eq!(fixed["fact"]["text"], "--fast is the flag of the launch script");
    assert_eq!(json(home, &["know", "forget", dashed["fact"]["id"].as_str().unwrap()])["ok"], true);
    // What there is to turn it on with: asked of this machine only, here where nothing listens.
    let nobody = format!("http://{}", std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap());
    let status = text(home, &["settings", "embedder", "--url", &nobody]);
    assert!(status.starts_with("search by meaning: off (search goes by words)\n") && status.contains("does not answer") && status.contains("ollama pull bge-m3"), "{status}");
    assert_eq!(json(home, &["settings", "embedder", "--url", "http://example.com"])["code"], "invalid");
    assert!(text(home, &["settings", "set", "summaries", "off"]).ends_with("summaries: off\n"));
    assert!(text(home, &["settings", "set", "summaries", "on"]).ends_with("summaries: on\n"));
}

#[test]
fn memory_and_skills_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada", "--memory-updates", "auto", "--reflect-every", "5"]);
    assert_eq!(json(home, &["bot", "show", "ada"])["bot"]["reflect_every"], 5);
    // Without a persona or memory there is still how any bot works, the skills every bot begins with, and its tools.
    let bare = text(home, &["bot", "context", "ada"]);
    // And who it is, even if only by its name.
    assert!(bare.starts_with("# How you work") && bare.contains("# Tools in Nightherd"), "{bare}");
    assert!(bare.contains("\n\n# Who you are\n\nYou are ada.\n\nYour character shapes") && bare.contains("\n\n# Skills\n") && bare.contains("\n## Core, by Nightherd\n"), "{bare}");
    assert_eq!(json(home, &["bot", "show", "ada"])["bot"]["packs"], json!(["core"]));
    // As before there was that pack, once the person switches it off: no word of skills.
    text(home, &["bot", "update", "ada", "--packs="]);
    let bare = text(home, &["bot", "context", "ada"]);
    assert!(bare.contains("# Tools in Nightherd") && !bare.contains("# Skills"), "{bare}");
    assert_eq!(json(home, &["bot", "show", "ada"])["bot"].get("packs"), None);
    text(home, &["soul", "write", "ada", "You are Ada."]);
    text(home, &["memory", "propose", "ada", "--add", "--summary", "--summary=why"]);
    assert_eq!(json(home, &["memory", "show", "ada"])["text"], "- --summary\n");
    let skill = "---\nname: diff\ndescription: Read a diff\n---\nLook.\n";
    let mut child = bin(home).args(["skill", "propose", "ada", "diff", "-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(skill.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    let line = String::from_utf8(output.stdout).unwrap();
    assert!(line.contains("\tpending\tskill:diff\tby ada"), "{line}");
    let id = line.split('\t').next().unwrap();
    assert!(text(home, &["change", "show", "ada", id]).contains("Before:\n(no file)"));
    assert!(text(home, &["change", "list", "ada", "--pending"]).starts_with(id));
    text(home, &["change", "approve", "ada", id]);
    assert_eq!(text(home, &["skill", "list", "ada"]), "diff\tRead a diff\n");
    assert!(text(home, &["skill", "show", "ada", "diff"]).contains("Look."));
    assert!(text(home, &["bot", "context", "ada"]).contains("You are Ada."));
    // The note is a fact now, and is forgotten as one.
    let note = json(home, &["memory", "show", "ada"])["facts"][0]["id"].as_str().unwrap().to_owned();
    assert_eq!(text(home, &["know", "forget", &note]), format!("forgot {note}\n"));
    assert_eq!(text(home, &["memory", "show", "ada"]), "(empty)\n");
    assert_eq!(json(home, &["memory", "propose", "ada", "--add", "password: hunter2hunter2"])["code"], "refused");
    // A whole page is no longer taken from a bot.
    assert_eq!(json(home, &["memory", "propose", "ada", "a page"])["code"], "invalid");
    for wrong in [&["memory", "write", "ada"][..], &["skill", "write", "ada", "x"], &["change", "undo", "ada"], &["soul"], &["skill", "eat", "ada"]] {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }

    // The person's shared skills, which every bot has beside its own.
    assert_eq!(text(home, &["skill", "shared", "list"]), "no shared skills\n");
    let ours = "---\nname: greet\ndescription: Say hello our way\n---\nWave.\n";
    assert!(text(home, &["skill", "shared", "write", "greet", "--", ours]).starts_with("added the shared skill greet, at "));
    assert!(text(home, &["skill", "shared", "write", "greet", "--", &ours.replace("Wave", "Bow")]).starts_with("changed the shared skill greet"));
    assert_eq!(text(home, &["skill", "shared", "list"]), "greet\tSay hello our way\n");
    assert!(text(home, &["skill", "shared", "show", "greet"]).contains("Bow."));
    assert_eq!(text(home, &["skill", "list", "ada"]), "diff\tRead a diff\ngreet\tSay hello our way\t(shared)\n");
    assert!(text(home, &["skill", "show", "ada", "greet"]).contains("Bow."));
    // A skill that a bot suggested, accepted for all bots; and a bot's own, made a shared one.
    let other = skill.replace("diff", "review");
    let line = text(home, &["skill", "propose", "ada", "review", "--", &other]);
    let id = line.split('\t').next().unwrap();
    assert!(text(home, &["change", "approve", "ada", id, "--shared"]).contains("\tshared\tskill:review\tby ada"));
    assert_eq!(text(home, &["skill", "shared", "list"]), "greet\tSay hello our way\nreview\tRead a review\n");
    let moved = text(home, &["skill", "share", "ada", "diff"]);
    assert!(moved.starts_with("diff is a shared skill of all bots now, at ") && moved.ends_with("its own was removed\n"), "{moved}");
    assert_eq!(text(home, &["skill", "list", "ada"]).lines().filter(|line| line.ends_with("\t(shared)")).count(), 3);
    assert_eq!(text(home, &["skill", "shared", "delete", "greet"]), "deleted the shared skill greet\n");
    assert_eq!(json(home, &["skill", "shared", "show", "greet"])["code"], "not_found");
    for wrong in [&["skill", "shared"][..], &["skill", "shared", "eat"], &["skill", "shared", "write", "x"], &["skill", "share", "ada"]] {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }
}

/// What the daemon's tools answer a bot, one after the other: the text, and whether it is an error.
fn tools(home: &Path, bot: &str, calls: &[(&str, Value)]) -> Vec<(String, bool)> {
    let mut mcp = bin(home).args(["mcp", bot]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = mcp.stdin.take().unwrap();
    for (id, (name, arguments)) in calls.iter().enumerate() {
        let params = json!({"name": name, "arguments": arguments});
        writeln!(input, "{}", json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})).unwrap();
    }
    drop(input);
    let output = String::from_utf8(mcp.wait_with_output().unwrap().stdout).unwrap();
    let answers = output.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["result"].clone());
    answers.map(|result| (result["content"][0]["text"].as_str().unwrap().to_owned(), result["isError"] == true)).collect()
}

#[test]
fn harnesses_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let added = home.join(".shared").join("harnesses");
    std::fs::create_dir_all(&added).unwrap();
    std::fs::write(added.join("mine.json"), r#"{"name":"Mine","argv":["mine"]}"#).unwrap();
    std::fs::write(added.join("bad.json"), "{}").unwrap();
    let list = text(home, &["harness", "list"]);
    for line in ["claude\tClaude Code\tclaude-stream-json\tlive\n", "amp\tAmp\tterminal\tunverified\n", "\nmine\tMine\tterminal\tunverified\n", "\nbad\tcannot be used: "] {
        assert!(list.contains(line), "{line:?} in {list}");
    }
    let body = json(home, &["harness", "list"]);
    // claude would look at a message only between tools, so it is stopped for one.
    assert_eq!(body["harnesses"][0]["capabilities"]["steer"], "interrupt_and_redirect");
    assert_eq!(body["harnesses"].as_array().unwrap().last().unwrap()["capabilities"], Value::Null);
    assert_eq!(body["problems"][0]["id"], "bad");
    for wrong in [&["harness"][..], &["harness", "list", "claude"], &["harness", "eat"]] {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }
}

#[test]
fn the_library_from_the_command_line_and_over_mcp() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let list = text(home, &["library", "list"]);
    assert!(list.contains("pstack\t56 skills\tLauren Tan (poteto) (MIT)\t") && list.lines().count() == 4 && list.starts_with("core\t12 skills\tNightherd (Apache-2.0)\t"), "{list}");
    let shown = text(home, &["library", "show", "pstack"]);
    assert!(shown.contains("license: MIT\n") && shown.contains("\ninterrogate\t"), "{shown}");
    assert!(text(home, &["library", "show", "pstack", "--file", "LICENSE"]).contains("Lauren Tan"));
    assert!(text(home, &["library", "show", "grok-build", "goal"]).contains("# Goal"));
    assert_eq!(json(home, &["library", "show", "nope"])["code"], "not_found");
    for wrong in [&["library"][..], &["library", "show"], &["library", "show", "pstack", "how", "why"], &["library", "eat"]] {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }

    text(home, &["bot", "create", "ada", "--packs", "pstack, everyday"]);
    assert_eq!(json(home, &["bot", "show", "ada"])["bot"]["packs"], json!(["pstack", "everyday"]));
    let skills = text(home, &["skill", "list", "ada"]);
    assert!(skills.contains("(from everyday)\n") && skills.contains("(from pstack, only when asked for)\n"), "{skills}");
    let lead = text(home, &["skill", "show", "ada", "poteto-mode"]);
    assert!(lead.starts_with("# Reading pstack") && lead.contains("# Poteto mode") && lead.contains("Files beside it:\n"), "{lead}");
    assert!(text(home, &["skill", "show", "ada", "poteto-mode", "--file", "playbooks/babysit.md"]).starts_with("### Babysit"));
    text(home, &["bot", "update", "ada", "--packs", ""]);
    assert_eq!(text(home, &["skill", "list", "ada"]), "no skills\n");
    text(home, &["bot", "update", "ada", "--packs=pstack"]);

    assert!(text(home, &["settings", "set", "coding-packs", "pstack", "grok-build"]).contains("\ncoding-packs: pstack, grok-build\n"));
    assert_eq!(json(home, &["settings", "set", "coding-packs", "everyday"])["code"], "invalid");
    assert!(text(home, &["settings", "set", "coding-packs", "none"]).contains("\ncoding-packs: none\n"));

    let instructions = "# Notes\n\nOne line for each change.\n---\nNo names.";
    let said = tools(home, "ada", &[
        ("read_skill", json!({"name": "poteto-mode"})),
        ("read_skill", json!({"name": "poteto-mode", "file": "playbooks/babysit.md"})),
        ("read_skill", json!({"name": "poteto-mode", "file": "nope.md"})),
        ("propose_skill", json!({"name": "notes", "description": "Write \"release\"\nnotes: short", "instructions": instructions, "why": "Asked for twice"})),
        ("propose_skill", json!({"name": "Not So", "description": "x", "instructions": "y"})),
    ]);
    assert_eq!(said.iter().map(|(_, failed)| *failed).collect::<Vec<_>>(), [false, false, true, false, true], "{said:?}");
    assert!(said[0].0.starts_with("# Reading pstack"), "{}", said[0].0);
    let files = said[0].0.rsplit_once("which you get with `file`: ").unwrap().1;
    assert!(files.contains("playbooks/babysit.md, ") && files.contains("scripts/worktree-audit.sh"), "{files}");
    assert!(said[1].0.starts_with("### Babysit") && !said[1].0.contains("Files beside it"), "{}", said[1].0);
    let change = text(home, &["change", "list", "ada", "--pending"]);
    assert!(change.contains("\tpending\tskill:notes\tby ada") && change.lines().count() == 1, "{change}");
    text(home, &["change", "approve", "ada", change.split('\t').next().unwrap()]);
    assert!(text(home, &["skill", "list", "ada"]).starts_with("notes\tWrite \"release\" notes: short\n"));
    assert!(text(home, &["skill", "show", "ada", "notes"]).ends_with(&format!("---\n\n{instructions}\n")));
}

#[test]
fn subagents_from_the_command_line_and_over_mcp() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    let started = json(home, &["task", "start", "Look here", "--bot", "ada", "--client-id", "k", "--", "agent", "-x"]);
    let id = started["task"]["id"].as_str().unwrap().to_owned();
    assert_eq!(started["task"]["argv"], json!(["agent", "-x"]));
    assert_eq!(json(home, &["task", "start", "Look here", "--bot=ada", "--client-id", "k"])["duplicate"], true);
    assert!(text(home, &["task", "list"]).contains("starting\tLook here"));
    assert_eq!(json(home, &["task", "stop", &id])["task"]["state"], "stopped");
    assert_eq!(text(home, &["task", "list"]), "no subagents\n");
    assert_eq!(json(home, &["task", "list", "--all"])["tasks"].as_array().unwrap().len(), 1);

    let mut mcp = bin(home).args(["mcp", "ada"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut input = mcp.stdin.take().unwrap();
    for message in [
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "task", "arguments": {"prompt": "Dig", "description": "Digging"}}}),
    ] {
        writeln!(input, "{message}").unwrap();
    }
    drop(input);
    let output = String::from_utf8(mcp.wait_with_output().unwrap().stdout).unwrap();
    let answers: Vec<Value> = output.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(answers.iter().map(|a| &a["id"]).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(answers[1]["result"]["isError"], false, "{output}");
    assert!(text(home, &["task", "list"]).contains("starting\tDigging"));
    // As the window writes it: a text that looks like an option is none.
    assert!(json(home, &["task", "start", "--bot", "ada", " --look"])["task"]["text"].as_str().unwrap().contains("--look"));
}

#[test]
fn wrong_usage_exits_2_and_failures_exit_1() {
    let tmp = tempfile::tempdir().unwrap();
    for args in [
        &["dance"][..],
        &["bot"],
        &["bot", "dance"],
        &["bot", "create"],
        &["bot", "show", "a", "b"],
        &["bot", "create", "a", "--nope"],
        &["bot", "create", "a", "--label", "x"],
        &["send", "a"],
        &["send", "a", "hi", "--from", "b"],
        &["dm", "a", "hi"],
        &["history", "a", "--limit", "x"],
        &["send", "a", "hi", "--hop", "1"],
        &["room"],
        &["room", "dance"],
        &["room", "create"],
        &["room", "join", "r"],
        &["room", "send", "r"],
        &["room", "send", "r", "hi", "--hop", "x"],
        &["room", "send", "r", "hi", "--now"],
        &["room", "update", "r", "--member", "a"],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(json(tmp.path(), args)["code"], "usage", "{args:?}");
    }
    let output = run(tmp.path(), &["bot", "show", "nobody"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no bot \"nobody\""));
    assert_eq!(json(tmp.path(), &["bot", "show", "nobody"])["code"], "not_found");
    assert_eq!(json(tmp.path(), &["status"])["code"], "not_running");
}

/// The same commands give the same answers whoever runs them.
fn drive(home: &Path) {
    let created = json(
        home,
        &[
            "bot", "create", "ada", "--name", "Ada", "--model", "opus", "--cwd", "work", "--label",
            "team=x", "--driver", "terminal",
        ],
    );
    let bot = &created["bot"];
    assert_eq!((&bot["id"], &bot["name"]), (&json!("ada"), &json!("Ada")));
    assert_eq!(bot["driver"], "terminal");
    assert_eq!(text(home, &["approval", "list"]), "nothing waits to be allowed\n");
    // Relative to where the command ran. macOS names its temp folder twice.
    let cwd = Path::new(bot["working_directory"].as_str().unwrap());
    assert!(cwd.is_absolute() && cwd.ends_with("work"), "{cwd:?}");
    for file in ["bot.json", "SOUL.md", "MEMORY.md", "skills"] {
        assert!(home.join("ada").join(file).exists(), "{file}");
    }
    let custom = json(home, &["bot", "create", "bob", "--harness", "mine", "--", "my-agent", "--json"]);
    assert_eq!(custom["bot"]["command"], json!(["my-agent", "--json"]));
    let updated = json(home, &["bot", "update", "ada", "--model", "", "--label", "team="]);
    assert!(updated["bot"].get("model").is_none() && updated["bot"].get("labels").is_none());
    assert_eq!(json(home, &["bot", "show", "ada"])["bot"]["name"], "Ada");

    let first = json(home, &["send", "ada", "hello", "--client-id", "k1"]);
    assert_eq!((&first["duplicate"], &first["message"]["state"]), (&json!(false), &json!("queued")));
    let again = json(home, &["send", "ada", "hello", "--client-id", "k1"]);
    assert_eq!(again["duplicate"], true);
    assert_eq!(again["message"]["message_id"], first["message"]["message_id"]);
    let dm = json(home, &["dm", "ada", "--from", "bob", "--", "--dashes"]);
    assert_eq!(dm["message"]["text"], "--dashes");

    let queue = json(home, &["queue", "list", "--bot", "ada"]);
    assert_eq!(queue["messages"].as_array().unwrap().len(), 2);
    let flushed = json(home, &["queue", "flush", "--bot", "ada"]);
    // The daemon's own loop may be looking at the same moment.
    let outcome = flushed["results"][0]["outcome"].as_str().unwrap();
    assert!(["core_unavailable", "busy"].contains(&outcome), "{flushed}");
    let history = json(home, &["history", "ada"]);
    assert_eq!(history["entries"].as_array().unwrap().len(), 2);
    assert_eq!(history["entries"][0]["event"], "queued");
    assert_eq!(json(home, &["history", "bob"])["entries"][0]["event"], "sent");
    assert_eq!(json(home, &["core", "status"])["core"]["state"], "unavailable");
    assert_eq!(json(home, &["bot", "start", "ada"])["code"], "core_unavailable");

    assert!(text(home, &["bot", "list"]).contains("ada\tAda\tclaude\t2 queued"));
    assert!(text(home, &["queue", "list"]).contains("hello"));
    assert!(text(home, &["history", "ada"]).contains("user -> ada: hello"));

    drive_answers(home);
    drive_choices(home);
    drive_rooms(home);
    assert_eq!(json(home, &["bot", "delete", "bob"])["deleted"], "bob");
    let bots = json(home, &["bot", "list"]);
    assert_eq!(bots["bots"].as_array().unwrap().len(), 1);
}

/// As the harnesses run it at the end of a turn.
fn drive_answers(home: &Path) {
    let quiet = |output: Output| {
        assert!(output.status.success() && output.stdout.is_empty(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let codex = r#"{"type":"agent-turn-complete","turn-id":"7","last-assistant-message":"From codex"}"#;
    for _ in 0..2 {
        assert_eq!(quiet(run(home, &["hook", "codex", "ada", codex])), "");
    }
    let mut claude = bin(home);
    let mut claude = claude.args(["hook", "claude", "ada"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let input = json!({"hook_event_name": "Stop", "last_assistant_message": "From **claude**\n한글"}).to_string();
    claude.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    assert_eq!(quiet(claude.wait_with_output().unwrap()), "");
    text(home, &["reply", "ada", "--", "--by hand"]);
    let history = json(home, &["history", "ada"]);
    let entries = history["entries"].as_array().unwrap().iter();
    let said: Vec<_> = entries.filter(|e| e["event"] == "replied").map(|e| &e["message"]["text"]).collect();
    assert_eq!(said, ["From codex", "From **claude**\n한글", "--by hand"]);
    assert!(text(home, &["history", "ada"]).contains("ada -> user: From codex"));
    // A harness must not fail over it.
    assert!(quiet(run(home, &["hook", "codex", "gone", codex])).contains("not recorded"));
    assert!(quiet(run(home, &["hook", "codex", "ada", "oops"])).contains("not JSON"));
}

/// As a bot asks, in one way or another, and the person answers. For bob, whose queue nobody looks at.
fn drive_choices(home: &Path) {
    let asked = |id: &str| json(home, &["choice", "list", "--bot", "bob"])["choices"].as_array().unwrap().iter().any(|asked| asked["id"] == id);
    let id = text(home, &["choice", "ask", "bob", "Which name?", "--option", "Noa", "--option=Night Owl"]);
    let id = id.trim();
    let list = text(home, &["choice", "list"]);
    assert_eq!(list, format!("{id}\tbob\tWhich name?\n  A. Noa\n  B. Night Owl\n"));
    assert!(text(home, &["overview"]).contains("choice\tbob\tWhich name?"));
    assert_eq!(json(home, &["choice", "answer", id, "C"])["code"], "invalid");
    assert!(text(home, &["choice", "answer", id, "b"]).contains(" to bob queued"));
    assert!(text(home, &["choice", "answer", id, "B"]).contains("(sent before)"));
    assert!(text(home, &["history", "bob"]).contains("user -> bob: Night Owl"));

    let options = json!([{"label": "Red", "description": "loud"}, {"label": "Blue"}]);
    let given = json!({"question": "Which colors?", "options": options, "several": true});
    let (shown, failed) = tools(home, "bob", &[("ask_person", given)]).remove(0);
    assert!(!failed && shown.contains("end your turn"), "{shown}");
    let list = text(home, &["choice", "list", "--bot=bob"]);
    assert!(list.contains("(more than one can be picked)\n  A. Red: loud\n  B. Blue\n"), "{list}");
    let id = list.split('\t').next().unwrap();
    text(home, &["choice", "answer", id, "a", "b"]);
    assert!(tools(home, "bob", &[("ask_person", json!({"question": "Which?", "options": ["one"]}))])[0].1);

    // claude's own way to ask. What it prints keeps that out of the terminal; nothing leaves it there.
    let claude = |bot: &str, options: Value| {
        let mut hook = bin(home).args(["hook", "claude", bot]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let questions = json!([{"question": "Go on?", "header": "Go", "options": options, "multiSelect": false}]);
        let input = json!({"hook_event_name": "PreToolUse", "tool_name": "AskUserQuestion", "tool_use_id": "toolu_1", "tool_input": {"questions": questions}});
        hook.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        let output = hook.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        (String::from_utf8(output.stdout).unwrap(), String::from_utf8(output.stderr).unwrap())
    };
    for _ in 0..2 {
        let (said, _) = claude("bob", json!([{"label": "Yes", "description": "now"}, {"label": "No", "description": ""}]));
        let said = serde_json::from_str::<Value>(&said).unwrap()["hookSpecificOutput"].clone();
        assert_eq!((&said["hookEventName"], &said["permissionDecision"]), (&json!("PreToolUse"), &json!("deny")));
        assert!(said["permissionDecisionReason"].as_str().unwrap().contains("reaches you as a message"), "{said}");
    }
    assert!(asked("claude-toolu_1"));
    text(home, &["choice", "skip", "claude-toolu_1", "--bot", "bob"]);
    assert!(!asked("claude-toolu_1") && text(home, &["choice", "list"]).starts_with("nothing"));
    for (bot, options) in [("bob", json!([{"label": "Yes"}])), ("gone", json!([{"label": "Yes"}, {"label": "No"}]))] {
        let (said, complaint) = claude(bot, options);
        assert!(said.is_empty() && complaint.contains("not recorded"), "{said}{complaint}");
    }
    for wrong in [&["choice"][..], &["choice", "ask", "bob"], &["choice", "answer", "x"], &["choice", "answer", "x", "yes"], &["choice", "eat"]] {
        assert_eq!(run(home, wrong).status.code(), Some(2), "{wrong:?}");
    }
}

/// Leaves ada's queue as it was: what the room queued is taken back.
fn drive_rooms(home: &Path) {
    text(home, &["bot", "create", "cy"]);
    let created = json(home, &[
        "room", "create", "design", "--name", "Design", "--member", "ada,bob", "--member", "cy",
        "--default-host", "bob", "--max-hops", "2", "--max-replies", "9",
    ]);
    let room = &created["room"];
    assert_eq!(room["members"], json!(["ada", "bob", "cy"]));
    assert_eq!((&room["default_host"], &room["max_hops"]), (&json!("bob"), &json!(2)));
    assert_eq!(room["max_replies_per_turn"], 9);
    let updated = json(home, &["room", "update", "design", "--default-host", "", "--max-replies", "4"]);
    assert!(updated["room"].get("default_host").is_none());
    assert_eq!(json(home, &["room", "leave", "design", "cy"])["room"]["members"], json!(["ada", "bob"]));
    json(home, &["room", "add-member", "design", "cy"]);
    json(home, &["room", "remove-member", "design", "cy"]);
    assert_eq!(json(home, &["room", "join", "design", "nobody"])["code"], "not_found");

    let first = json(home, &["room", "send", "design", "@bob hi", "--client-id", "k"]);
    assert_eq!(first["routed"][0]["bot"], "bob");
    let turn = first["message"]["turn_id"].as_str().unwrap();
    assert_eq!(json(home, &["room", "send", "design", "@bob hi", "--client-id", "k"])["duplicate"], true);
    let reply = json(home, &[
        "room", "send", "design", "--from", "bob", "--hop", "1", "--turn-id", turn, "--", "@ada @zed over to you",
    ]);
    assert_eq!((&reply["message"]["hop"], &reply["message"]["turn_id"]), (&json!(1), &json!(turn)));
    let blocked = json(home, &["room", "send", "design", "@bob", "--from", "ada", "--hop", "2"]);
    assert_eq!(blocked["blocked"][0]["reason"], "hop_limit");
    assert_eq!(json(home, &["room", "send", "design", "hi", "--from", "cy"])["code"], "invalid");
    let said = text(home, &["room", "send", "design", "@zed?"]);
    assert!(said.contains("to nobody") && said.contains("@zed is not a member"), "{said}");

    let history = json(home, &["room", "history", "design", "--limit", "3"]);
    assert_eq!(history["messages"].as_array().unwrap().len(), 3);
    assert_eq!(history["messages"][0]["message_id"], reply["message"]["message_id"]);
    let words = text(home, &["room", "history", "design"]);
    assert!(words.contains("bob: @ada @zed over to you\tto ada queued"), "{words}");
    assert!(words.contains("to bob blocked (hop_limit)"), "{words}");
    assert!(text(home, &["room", "list"]).contains("design\tDesign\tada, bob"));
    assert!(text(home, &["room", "show", "design"]).contains("max_replies_per_turn: 4"));
    assert_eq!(json(home, &["room", "list"])["rooms"][0]["message_count"], 4);

    assert_eq!(json(home, &["room", "stop", "design", "ada"])["cancelled"].as_array().unwrap().len(), 1);
    assert_eq!(json(home, &["room", "delete", "design"])["deleted"], "design");
    assert_eq!(text(home, &["room", "list"]).lines().count(), 1);
    assert_eq!(json(home, &["room", "show", "design"])["code"], "not_found");
    // Nothing of cy's waits or runs. Whether its terminal is at something, only core could say.
    let stopped = json(home, &["bot", "stop", "cy"]);
    assert_eq!((&stopped["bot"], &stopped["messages"], &stopped["tasks"]), (&json!("cy"), &json!(0), &json!(0)), "{stopped}");
    assert_eq!(json(home, &["bot", "stop", "nobody"])["code"], "not_found");
    assert_eq!(run(home, &["bot", "interrupt"]).status.code(), Some(2));
    text(home, &["bot", "delete", "cy"]);
}

#[test]
fn commands_work_without_a_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    drive(tmp.path());
    let output = run(tmp.path(), &["send", "ada", "more"]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("no daemon runs"));
}

#[test]
fn commands_go_through_a_running_daemon_and_outlive_it() {
    let tmp = tempfile::tempdir().unwrap();
    let daemon = Daemon::start(tmp.path());
    drive(tmp.path());

    let output = run(tmp.path(), &["status"]);
    assert!(output.status.success(), "{output:?}");
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(status["ok"], true);
    assert_eq!(status["pid"], daemon.0.id());
    assert_eq!(status["home"], tmp.path().to_string_lossy().as_ref());
    assert!(status["version"].is_string() && status["endpoint"].is_string());
    assert_eq!((&status["bots"], &status["queue"]["queued"]), (&json!(1), &json!(2)));
    let second = run(tmp.path(), &["serve"]);
    assert_eq!(second.status.code(), Some(1));

    drop(daemon); // killed: no chance to tidy up
    assert_eq!(json(tmp.path(), &["queue", "list"])["messages"].as_array().unwrap().len(), 2);
    let _daemon = Daemon::start(tmp.path());
    assert_eq!(json(tmp.path(), &["queue", "list"])["messages"][0]["text"], "hello");
}

#[test]
fn routines_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    text(tmp.path(), &["bot", "create", "ada"]);
    let made = json(tmp.path(), &[
        "routine", "create", "ada", "Look at CI", "--when", "weekdays 09:00", "--tz", "Asia/Seoul", "--quiet", "--cooldown", "5m", "--no-notify",
    ]);
    let routine = &made["routine"];
    assert_eq!((&routine["state"], &routine["cooldown_s"], &routine["quiet"], &routine["notify"]), (&json!("active"), &json!(300), &json!(true), &json!(false)));
    let id = routine["id"].as_str().unwrap();
    assert!(text(tmp.path(), &["routine", "list"]).contains("\tada\tactive\tweekdays 09:00\tLook at CI\tnext 20"));
    text(tmp.path(), &["routine", "pause", id]);
    text(tmp.path(), &["routine", "update", id, "--no-quiet", "--check", "exit 1"]);
    let shown = text(tmp.path(), &["routine", "show", id]);
    assert!(shown.contains("state: paused") && shown.contains("quiet: false") && shown.contains("check: exit 1") && shown.ends_with("no runs yet\n"), "{shown}");
    let proposed = text(tmp.path(), &["routine", "propose", "ada", "Again", "--when", "on done of bob"]);
    assert!(proposed.contains("\tproposed\ton done of bob\t"), "{proposed}");
    assert!(text(tmp.path(), &["routine", "notices"]).starts_with("proposed\tada\tAgain"));
    assert_eq!(text(tmp.path(), &["routine", "preview", "on done"]), "when it happens\n");
    assert_eq!(json(tmp.path(), &["routine", "create", "ada", "x", "--when", "soon"])["code"], "invalid");
    assert_eq!(json(tmp.path(), &["routine", "create", "ada", "x"])["code"], "usage");
    assert!(text(tmp.path(), &["routine", "delete", id]).starts_with("deleted r-"));
}

#[test]
fn an_end_a_place_and_events_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    // Quiet and in a session of its own unless said otherwise; an end and a place are kept.
    let made = json(home, &[
        "routine", "create", "ada", "Sum up the day", "--when", "0 18 * * 1-5", "--tz", "UTC", "--expires-at", "2099-01-31", "--max-runs", "3", "--no-fresh",
    ]);
    let routine = &made["routine"];
    assert_eq!((&routine["quiet"], &routine["fresh"], &routine["max_runs"], &routine["lifetime"], &routine["runs_left"]), (&json!(true), &json!(false), &json!(3), &json!("bounded"), &json!(3)), "{routine}");
    assert_eq!(routine["expires_at"], "2099-01-31", "{routine}");
    let id = routine["id"].as_str().unwrap();
    assert_eq!(json(home, &["routine", "create", "ada", "x", "--when", "every 1h", "--deliver-to", "room:none"])["code"], "not_found");
    // One command for every change.
    assert_eq!(json(home, &["routine", "change", id, "--pause"])["routine"]["state"], "paused");
    assert_eq!(json(home, &["routine", "change", id, "--resume"])["routine"]["state"], "active");
    let changed = json(home, &["routine", "change", id, "--max-runs", "0", "--no-quiet"]);
    assert_eq!((changed["routine"].get("max_runs"), &changed["routine"]["quiet"]), (None, &json!(false)), "{changed}");
    assert_eq!(json(home, &["routine", "change", id, "--pause", "--quiet"])["code"], "invalid");
    // Once: kept as the moment it stands for.
    let once = text(home, &["routine", "preview", "in 20m"]);
    assert!(once.contains("once"), "{once}");

    // What a routine can follow, and an event from outside by hand.
    let listed = text(home, &["trigger", "list"]);
    assert!(listed.contains("schedule	every <length> | @every <length>	") && listed.contains("external	on github.pr_opened"), "{listed}");
    let waits = json(home, &["routine", "create", "ada", "Look at it", "--when", "on github.pr_opened repo=me/app", "--debounce", "10s", "--no-fresh"]);
    assert_eq!((&waits["routine"]["trigger"]["debounce_s"], &waits["routine"]["cooldown_s"]), (&json!(10), &json!(60)), "{waits}");
    let event = ["trigger", "emit", "github", "pr_opened", "--id", "pr-17", "--json", r#"{"repo":"me/app","title":"Fix the build"}"#];
    let recorded = text(home, &event);
    assert!(recorded.starts_with("recorded ") && recorded.contains("\tfor "), "{recorded}");
    assert_eq!(text(home, &event), "known already; nothing was recorded\n");
    assert_eq!(json(home, &["trigger", "emit", "github", "pr_opened", "--json", "no"])["code"], "usage");
    assert_eq!(json(home, &["trigger", "explode"])["code"], "usage");
    assert!(text(home, &["routine", "change", id, "--delete"]).starts_with("deleted r-"));
}

#[test]
fn how_far_a_bot_goes_and_the_look_at_everything_from_the_command_line() {
    let (tmp, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let home = tmp.path();
    let dir = work.path().to_str().unwrap();
    text(home, &["bot", "create", "ada", "--autonomy", "edits", "--cwd", dir, "--about", "Reads the logs", "--color", "teal"]);
    let shown = text(home, &["bot", "show", "ada"]);
    assert!(shown.contains("autonomy: edits") && shown.contains("about: Reads the logs") && shown.contains("color: teal"), "{shown}");
    text(home, &["bot", "update", "ada", "--autonomy", "ask", "--about", ""]);
    let shown = text(home, &["bot", "show", "ada"]);
    assert!(shown.contains("autonomy: ask") && !shown.contains("about:"), "{shown}");
    assert_eq!(json(home, &["bot", "update", "ada", "--autonomy", "auto", "--cwd", ""])["code"], "invalid");

    // How it looks is the app's: what this build has never heard of is kept, but only a word.
    text(home, &["bot", "update", "ada", "--shape", "drop"]);
    assert!(text(home, &["bot", "show", "ada"]).contains("shape: drop"));
    assert!(std::fs::read_to_string(home.join("ada/bot.json")).unwrap().contains(r#""shape": "drop""#));
    assert_eq!(json(home, &["bot", "update", "ada", "--shape", "comet"])["bot"]["shape"], "comet");
    assert_eq!(json(home, &["bot", "update", "ada", "--shape", "../drop"])["code"], "invalid");
    let cleared = json(home, &["bot", "update", "ada", "--shape", ""]);
    assert!(cleared["bot"].get("shape").is_none() && cleared["bot"]["color"] == "teal", "{cleared}");
    assert_eq!(json(home, &["bot", "create", "bob", "--shape", "star"])["bot"]["shape"], "star");
    text(home, &["bot", "delete", "bob"]);

    assert_eq!(text(home, &["overview"]), "ada\tada\tnothing said yet\n");
    text(home, &["send", "ada", "Read the logs"]);
    text(home, &["routine", "propose", "ada", "Look at CI", "--when", "daily 09:00", "--name", "CI"]);
    let look = text(home, &["overview"]);
    assert!(look.starts_with("ada\tada\tuser: Read the logs\n") && look.contains("\nwaits for you\t") && look.contains("\troutine\tada\tCI\tLook at CI"), "{look}");
    assert_eq!(text(home, &["activity"]), "nothing yet\n");
    text(home, &["memory", "propose", "ada", "--add", "CI is slow", "--summary", "CI"]);
    // What it saves by itself is told as done. Before Phase 20 it waited for the person.
    let done = json(home, &["activity", "--bot", "ada", "--limit", "5"])["activity"].clone();
    assert_eq!((done.as_array().unwrap().len(), &done[0]["kind"], &done[0]["text"]), (1, &json!("fact"), &json!("CI is slow")));

    assert!(text(home, &["settings", "show"]).starts_with("keep-awake: off\nprimary: none\ncoding-agent: none"));
    assert_eq!(json(home, &["settings", "set", "volume", "11"])["code"], "usage");
    assert_eq!(json(home, &["settings", "set", "keep-awake", "maybe"])["code"], "invalid");
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        assert!(text(home, &["settings", "set", "keep-awake", "working"]).starts_with("keep-awake: working\n"));
        assert_eq!(json(home, &["settings", "show"])["settings"]["keep_awake"], "working");
    }
    text(home, &["settings", "set", "primary", "ada"]);
    text(home, &["settings", "set", "coding-agent", "grok"]);
    text(home, &["settings", "set", "coding-autonomy", "edits"]);
    let shown = text(home, &["settings", "set", "projects", dir, "/nowhere"]);
    assert!(shown.ends_with(&format!("primary: ada\ncoding-agent: grok\nprojects: {dir}\n          /nowhere\ncoding-autonomy: edits\ncoding-packs: none\ncoding-cloud: off\ncoding-cloud-public: none\nsubagents: auto\nembedder: none (search goes by words)\nsummaries: on\n")), "{shown}");
    // How the jobs that bots hand over run (Phase 23).
    assert!(text(home, &["settings", "set", "subagents", "terminal"]).contains("\nsubagents: terminal\n"));
    assert_eq!(json(home, &["settings", "set", "subagents", "sometimes"])["code"], "invalid");
    assert!(text(home, &["settings", "set", "subagents", "auto"]).contains("\nsubagents: auto\n"));
    assert!(text(home, &["settings", "set", "coding-cloud", "on"]).contains("\ncoding-cloud: on\n"));
    assert_eq!(json(home, &["settings", "set", "coding-cloud", "perhaps"])["code"], "usage");
    assert!(text(home, &["bot", "list"]).contains("the main bot"));
    assert_eq!(json(home, &["settings", "set", "projects", home.to_str().unwrap()])["code"], "invalid");
    assert_eq!(json(home, &["settings", "set", "primary", "nobody"])["code"], "not_found");
    assert_eq!(json(home, &["settings", "set", "projects"])["code"], "usage");
    for name in ["primary", "coding-agent", "projects"] {
        text(home, &["settings", "set", name, "none"]);
    }
    let coding = json(home, &["settings", "show"])["settings"].clone();
    assert_eq!((&coding["primary"], coding["coding"].get("agent"), &coding["coding"]["projects"]), (&Value::Null, None, &json!([])));
}

#[test]
fn bots_ask_each_other_and_hand_over_coding_work_from_the_command_line() {
    let (tmp, app) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let home = tmp.path();
    for bot in ["ada", "bob"] {
        text(home, &["bot", "create", bot]);
    }
    let asked = json(home, &["dm", "bob", "Ready?", "--from", "ada", "--ask"])["message"].clone();
    assert_eq!((&asked["kind"], &asked["trail"]["chain"]), (&json!("question"), &json!(1)));
    assert_eq!(json(home, &["dm", "bob", "psst", "--from", "ada"])["message"]["kind"], "dm");
    text(home, &["reply", "bob", "Yes", "--answers", asked["message_id"].as_str().unwrap()]);
    let back = json(home, &["queue", "list", "--bot", "ada"])["messages"].clone();
    assert_eq!((back.as_array().unwrap().len(), &back[0]["kind"]), (1, &json!("answer")));
    assert!(back[0]["text"].as_str().unwrap().contains("\"answer\": \"Yes\""), "{back}");

    text(home, &["settings", "set", "coding-agent", "codex"]);
    let task = json(home, &["task", "start", "Fix it", "--bot", "ada", "--coding", "--cwd", app.path().to_str().unwrap()])["task"].clone();
    assert_eq!((&task["harness"], &task["coding"]), (&json!("codex"), &json!(true)));
    let task = json(home, &["task", "start", "Look", "--bot", "ada"])["task"].clone();
    assert_eq!((&task["harness"], &task["coding"]), (&json!("claude"), &json!(false)));
}

/// Never with the real launchctl or systemctl, and never in the real home.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn autostart_tells_the_system_and_takes_it_back() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let tool = home.join("tool");
    std::fs::write(&tool, "#!/bin/sh\necho \"$*\" >>\"$(dirname \"$0\")/told\"\n[ ! -e \"$(dirname \"$0\")/broken\" ] || { echo 'Bootstrap failed: 5' >&2; exit 5; }\n").unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = |args: &[&str]| {
        let mut command = bin(home);
        command.env("HOME", home).env_remove("XDG_CONFIG_HOME").env("HERDR_BOT_SERVICE_TOOL", &tool).env("HC_SESSION", "test");
        let output = command.arg("--json").args(args).output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let status = |answer: &Value| answer["autostart"]["enabled"].clone();
    assert_eq!(status(&run(&["autostart", "status"])), false);
    let printed = run(&["autostart", "on", "--print"]);
    let (path, text) = (printed["files"][0]["path"].as_str().unwrap(), printed["files"].to_string());
    assert!(text.contains("ensure") && text.contains("HC_SESSION") && text.contains("PATH"), "{text}");
    assert!(!Path::new(path).exists() && !home.join("told").exists(), "only printed");

    std::fs::write(home.join("broken"), "").unwrap();
    let failed = run(&["autostart", "on"]);
    assert!(failed["error"].as_str().unwrap().contains("Bootstrap failed: 5"), "{failed}");
    assert_eq!(status(&run(&["autostart", "status"])), false);
    std::fs::remove_file(home.join("broken")).unwrap();

    assert_eq!(status(&run(&["autostart", "on"])), true);
    // Again, e.g. after an update moved the program.
    assert_eq!(status(&run(&["autostart", "on"])), true);
    assert!(Path::new(path).starts_with(home) && Path::new(path).is_file(), "{path}");
    assert_eq!(run(&["overview"])["autostart"]["enabled"], true);
    assert_eq!(status(&run(&["autostart", "off"])), false);
    assert_eq!(status(&run(&["autostart", "off"])), false);
    let told = std::fs::read_to_string(home.join("told")).unwrap();
    let on = if cfg!(target_os = "macos") { "bootstrap gui/" } else { "--user enable --now " };
    assert!(told.contains(on) && told.contains("dev.nightherd.botd-"), "{told}");
}

#[test]
fn text_can_come_from_standard_input() {
    let tmp = tempfile::tempdir().unwrap();
    text(tmp.path(), &["bot", "create", "ada"]);
    let mut child = bin(tmp.path())
        .args(["send", "ada", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"one\ntwo\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let sent: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(sent["message"]["text"], "one\ntwo");
}

/// What the person does in a browser that was handed over, from the command
/// line: each thing in the daemon's words, and what is typed never as an argument.
#[test]
fn a_handover_is_acted_in_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    text(tmp.path(), &["bot", "create", "ada"]);
    for args in [
        &["browser", "act"][..],
        &["browser", "act", "ada"],
        &["browser", "act", "ada", "dance"],
        &["browser", "act", "ada", "click"],
        &["browser", "act", "ada", "click", "10"],
        &["browser", "act", "ada", "click", "ten", "20"],
        &["browser", "act", "ada", "click", "10", "20", "30"],
        &["browser", "act", "ada", "key"],
        &["browser", "act", "ada", "scroll", "down"],
        &["browser", "act", "ada", "refresh", "now"],
        &["browser", "act", "ada", "refresh", "--submit"],
        // What is typed is no argument.
        &["browser", "act", "ada", "type", "hunter2"],
        &["browser", "act", "ada", "click", "10", "20", "--handoff", "x"],
    ] {
        let output = run(tmp.path(), args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(json(tmp.path(), args)["code"], "usage", "{args:?}");
    }
    // A browser lives in the daemon: without one each of them says so, and is no wrong usage.
    for args in [
        &["browser", "act", "ada", "click", "10", "20.5"][..],
        &["browser", "act", "ada", "key", "Enter"],
        &["browser", "act", "ada", "scroll", "-300"],
        &["browser", "act", "ada", "refresh"],
    ] {
        assert_eq!(json(tmp.path(), args)["code"], "not_running", "{args:?}");
    }
    // What is typed comes from standard input, and gets as far as the daemon that is not there.
    let mut child = bin(tmp.path())
        .args(["--json", "browser", "act", "ada", "type", "--submit"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"hunter2\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let answer: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["code"], "not_running", "{answer}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("hunter2"));
    // Or from a handoff, which is gone once it was taken; one that is not there is said.
    let handoff = json(tmp.path(), &["vault", "handoff"]);
    std::fs::write(handoff["path"].as_str().unwrap(), "hunter2").unwrap();
    let id = handoff["id"].as_str().unwrap();
    let typed = json(tmp.path(), &["browser", "act", "ada", "type", "--handoff", id]);
    assert_eq!(typed["code"], "not_running", "{typed}");
    assert!(!Path::new(handoff["path"].as_str().unwrap()).exists());
    let again = json(tmp.path(), &["browser", "act", "ada", "type", "--handoff", id]);
    assert_eq!(again["code"], "not_found", "{again}");
}

#[test]
fn concurrent_commands_without_a_daemon_lose_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    text(tmp.path(), &["bot", "create", "ada"]);
    let children: Vec<Child> = (0..8)
        .map(|i| {
            let mut command = bin(tmp.path());
            command.args(["send", "ada", &format!("m{i}")]);
            command.stdout(Stdio::null()).stderr(Stdio::null());
            command.spawn().unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let queue = json(tmp.path(), &["queue", "list"]);
    assert_eq!(queue["messages"].as_array().unwrap().len(), 8);
}

#[test]
fn core_ensure_prints_the_command_and_fails_clearly_without_hc() {
    let tmp = tempfile::tempdir().unwrap();
    let printed = json(tmp.path(), &["core", "ensure", "--print"]);
    let command: Vec<&str> = printed["command"]
        .as_array()
        .unwrap()
        .iter()
        .map(|arg| arg.as_str().unwrap())
        .collect();
    assert_eq!(command[..5], ["hc", "run", "--json", "--bg", "--keep"]);
    assert_eq!(*command.last().unwrap(), "serve");
    let home = tmp.path().to_string_lossy();
    assert!(command.windows(2).any(|w| w == ["--home", &home]), "{command:?}");
    assert!(text(tmp.path(), &["core", "ensure", "--print"]).starts_with("hc run --json"));
    assert_eq!(json(tmp.path(), &["core", "ensure"])["code"], "core_unavailable");
}

/// The whole path through the program: `serve` finds the bot's terminal with
/// hc and sends to it once it is idle. The hc is a script.
#[cfg(unix)]
#[test]
fn a_daemon_delivers_through_hc() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let hc = tmp.path().join("hc");
    let script = r#"#!/bin/sh
dir=$(dirname "$0")
case "$1" in
  --version) echo "hc 0.1.23" ;;
  server) echo '{}' ;;
  ls) printf '{"terminals":[{"address":"t1","state":"live","status":"%s"}]}\n' "$(cat "$dir/word")" ;;
  send) for last; do :; done; printf '%s\n' "$last" >>"$dir/got"; echo working >"$dir/word"; echo '{"turn":1}' ;;
esac
"#;
    std::fs::write(&hc, script).unwrap();
    std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(tmp.path().join("word"), "blocked").unwrap();
    text(
        tmp.path(),
        &["bot", "create", "ada", "--driver", "terminal"],
    );
    text(tmp.path(), &["send", "ada", "do it"]);
    let mut serve = bin(tmp.path());
    let serve = serve.args(["--hc", hc.to_str().unwrap(), "serve"]).stderr(Stdio::null());
    let _daemon = Daemon(serve.spawn().unwrap());
    thread::sleep(Duration::from_millis(500));
    assert!(!tmp.path().join("got").exists());
    std::fs::write(tmp.path().join("word"), "idle").unwrap();
    let start = Instant::now();
    while json(tmp.path(), &["queue", "list", "--all"])["messages"][0]["state"] != "delivered" {
        assert!(start.elapsed() < Duration::from_secs(20));
        thread::sleep(Duration::from_millis(100));
    }
    // A terminal that was there before is told how a bot works with its first message.
    let got = std::fs::read_to_string(tmp.path().join("got")).unwrap();
    // Not typed: it is in a file, and the terminal is told to read that.
    let told = tmp.path().join(".state").join("context").join("ada.md");
    let intro = format!("[nightherd] Who you are, what you remember and which skills you have:\n\nRead the file {} before you go on.", told.display());
    assert!(got.starts_with(&intro), "{got}");
    assert!(std::fs::read_to_string(&told).unwrap().starts_with("# How you work\n"));
    assert!(got.ends_with("\n\n[nightherd] The message:\n\ndo it\n"), "{got}");
}

#[cfg(unix)]
#[test]
fn a_job_for_the_cloud_is_handed_over_once() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (home, bin) = (tmp.path().join("home"), tmp.path().join("bin"));
    for dir in [&home, &bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    text(&home, &["bot", "create", "ada"]);
    // Recorded as if its branch was on GitHub.
    let start = || {
        let id = json(&home, &["task", "start", "Fix the login", "--bot", "ada"])["task"]["id"].as_str().unwrap().to_owned();
        let log = home.join(".state/tasks/ada.jsonl");
        let lines = std::fs::read_to_string(&log).unwrap();
        let mut line: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
        line["seq"] = json!(line["seq"].as_u64().unwrap() + 1);
        line["task"]["argv"] = json!(["claude", "--cloud"]);
        line["task"]["cloud"] = json!({"from_branch": "main", "from_commit": "0"});
        std::fs::write(&log, format!("{lines}{line}\n")).unwrap();
        id
    };
    let hand_over = |id: &str, script: &str| {
        let claude = bin.join("claude");
        std::fs::write(&claude, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
        command.args(["--home", home.to_str().unwrap(), "task", "hand-over", id]).env("PATH", format!("{}:/usr/bin:/bin", bin.display()));
        command.output().unwrap()
    };
    let id = start();
    let out = hand_over(&id, "printf '%s|' \"$@\"");
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success() && said.starts_with("--cloud|You do one job") && said.contains("Fix the login"), "{said}");
    assert_eq!(json(&home, &["task", "show", &id])["task"]["cloud"]["handed"], true);
    assert!(!hand_over(&id, "echo again").status.success());

    let id = start();
    let out = hand_over(&id, "exit 1");
    assert!(!out.status.success());
    let task = json(&home, &["task", "show", &id])["task"].clone();
    assert!(task["state"] == "failed" && task["error"].as_str().unwrap().contains("did not start a session"), "{task}");
}

#[test]
fn a_bot_runs_the_daemons_tools_from_its_shell() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada", "--driver", "terminal", "--memory-updates", "auto"]);
    text(home, &["bot", "create", "bob", "--driver", "terminal", "--about", "finds papers"]);
    let exit = |args: &[&str]| run(home, args).status.code();

    // The same tools as by MCP, and the one for the answer of a turn.
    let list = text(home, &["tool", "list"]);
    assert!(list.contains("ask_bot\tbot question\tAsk another of the person's bots"), "{list}");
    assert!(list.contains("\ncheck_subagent\t[id]\t") && list.contains("\nreply\ttext\t"), "{list}");
    let listed = json(home, &["tool", "list"]);
    assert_eq!(listed["tools"].as_array().unwrap().len(), list.lines().count());
    assert_eq!(listed["tools"][0]["inputSchema"]["required"], json!(["prompt", "description"]));
    assert_eq!(json(home, &["tool", "list"]), listed);
    let also = run(home, &["tool", "list", "--json"]);
    assert_eq!(serde_json::from_slice::<Value>(&also.stdout).unwrap(), listed);

    // With words, with JSON, and with JSON from standard input.
    assert_eq!(text(home, &["tool", "remember", "fact=Likes tea = green", "--bot", "ada"]), "Remembered as f-1.\n");
    assert_eq!(json(home, &["memory", "show", "ada"])["text"], "- Likes tea = green\n");
    assert_eq!(text(home, &["tool", "list_bots", "--bot", "ada"]), "bob\tname: bob; is for: finds papers\n");
    let asked = text(home, &["tool", "ask_bot", "--json", r#"{"bot":"bob","question":"Anything new?"}"#, "--bot=ada"]);
    assert!(asked.starts_with("Asked bob."), "{asked}");
    let waits = &json(home, &["queue", "list", "--bot", "bob"])["messages"][0];
    assert_eq!((&waits["from"], &waits["kind"], &waits["text"]), (&json!("ada"), &json!("question"), &json!("Anything new?")));
    let mut piped = bin(home);
    piped.args(["tool", "remember", "--json", "-", "--bot", "ada"]).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut piped = piped.spawn().unwrap();
    piped.stdin.take().unwrap().write_all(br#"{"fact": "--json"}"#).unwrap();
    assert_eq!(piped.wait_with_output().unwrap().stdout, b"Remembered as f-2.\n");
    let shown = json(home, &["tool", "list_bots", "--bot", "ada"]);
    assert_eq!((&shown["tool"], &shown["result"]["bots"][1]["id"]), (&json!("list_bots"), &json!("bob")));
    assert!(shown["text"].as_str().unwrap().starts_with("bob\t"));

    // What is wrong with a call is said before anything is asked.
    let wrong: [&[&str]; 8] = [
        &["tool"],
        &["tool", "nope", "--bot", "ada"],
        &["tool", "task", "prompt=x", "--bot", "ada"],
        &["tool", "remember", "note=x", "--bot", "ada"],
        &["tool", "remember", "--json", "[1]", "--bot", "ada"],
        &["tool", "remember", "--json", "{}", "fact=x", "--bot", "ada"],
        &["tool", "remember", "fact=x", "--robot", "ada"],
        // It is a bot that runs these, and nobody says which.
        &["tool", "remember", "fact=x"],
    ];
    for args in wrong {
        assert_eq!(exit(args), Some(2), "{args:?}");
    }
    let unknown = run(home, &["tool", "remember", "fact=x", "--bot", "eve"]);
    assert_eq!(unknown.status.code(), Some(1), "{unknown:?}");

    // What says it is of a session that is over is not the person, and no bot either.
    let mut over = bin(home);
    over.env("HERDR_BOT_SESSION", "session:ada:0123").env("HERDR_BOT_ENDPOINT", home.join("gone.sock"));
    let over = over.args(["tool", "remember", "fact=x", "--bot", "bob"]).output().unwrap();
    assert_eq!(over.status.code(), Some(1), "{over:?}");
    assert!(String::from_utf8_lossy(&over.stderr).contains("session that is over"), "{over:?}");

    // The same through a daemon, which sees for itself that this is no bot's process.
    let _daemon = Daemon::start(home);
    assert_eq!(text(home, &["tool", "remember", "fact=Daily", "--bot", "ada"]), "Remembered as f-3.\n");
    // And what is the person's alone is still theirs there.
    assert!(text(home, &["bot", "update", "ada", "--about", "x"]).starts_with("updated ada"));
    text(home, &["soul", "write", "ada", "You are Ada."]);
    assert_eq!(json(home, &["soul", "show", "ada"])["text"], "You are Ada.");
}

/// The real `tool` command, run as a bot in a terminal would run it, through a
/// daemon that asks (a stand-in for) herdr-core whose terminal that is.
#[cfg(unix)]
#[test]
fn a_tool_that_a_bot_in_a_terminal_runs_is_in_its_chat() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let (home, hc) = (tmp.path(), tmp.path().join("hc"));
    // t1 is the terminal of ada. Nothing else is known there.
    let script = r#"#!/bin/sh
case "$1" in
  --version) echo "hc 0.1.23" ;;
  server) echo '{}' ;;
  ls) echo '{"terminals":[{"address":"t1","state":"live","status":"working","labels":{"herdr.bot":"ada"}}]}' ;;
  get) for last; do :; done
    case "$last" in
      t1) echo '{"address":"t1","state":"live","status":"working","labels":{"herdr.bot":"ada"}}' ;;
      *) echo '{"error":{"kind":"not_found","message":"no such terminal"}}'; exit 1 ;;
    esac ;;
esac
"#;
    std::fs::write(&hc, script).unwrap();
    std::fs::set_permissions(&hc, std::fs::Permissions::from_mode(0o755)).unwrap();
    text(home, &["bot", "create", "ada", "--driver", "terminal"]);
    text(home, &["bot", "create", "bob", "--driver", "terminal", "--about", "finds papers"]);
    let mut serve = bin(home);
    let serve = serve.args(["--hc", hc.to_str().unwrap(), "serve"]).stderr(Stdio::null());
    let _daemon = Daemon(serve.spawn().unwrap());
    let start = Instant::now();
    while !ipc::daemon_running(&BotHome::at(home).unwrap()) {
        assert!(start.elapsed() < Duration::from_secs(10), "daemon did not start");
        thread::sleep(Duration::from_millis(20));
    }
    let tools = |home: &Path| -> Vec<Value> {
        let shown = json(home, &["timeline", "bot:ada"]);
        let entries = shown["entries"].as_array().unwrap().iter();
        entries.filter(|entry| entry["kind"] == "tool").cloned().collect()
    };

    // The bot itself, from its terminal: nobody names it.
    let mut own = bin(home);
    let own = own.env("HC_TERMINAL_ID", "t1").args(["tool", "list_bots"]).output().unwrap();
    assert!(own.status.success(), "{own:?}");
    assert_eq!(String::from_utf8_lossy(&own.stdout), "bob\tname: bob; is for: finds papers\n");
    let used = tools(home);
    assert_eq!(used.len(), 1, "{used:?}");
    let (entry, body) = (&used[0], &used[0]["body"]);
    assert_eq!((&entry["author"], &entry["conv"]), (&json!("bot:ada"), &json!("bot:ada")));
    assert_eq!((&body["name"], &body["status"], &body["via"]), (&json!("list_bots"), &json!("done"), &json!("daemon")));
    assert!(body["output"].as_str().unwrap().starts_with("bob\t"), "{body}");
    assert!(body["duration_ms"].is_u64(), "{body}");

    // One that fails is there as failed, with what the bot was told.
    let mut wrong = bin(home);
    let wrong = wrong.env("HC_TERMINAL_ID", "t1").args(["tool", "ask_bot", "bot=nobody", "question=Hi"]).output().unwrap();
    assert!(!wrong.status.success(), "{wrong:?}");
    let used = tools(home);
    assert_eq!(used.len(), 2, "{used:?}");
    assert_eq!((&used[1]["body"]["name"], &used[1]["body"]["status"]), (&json!("ask_bot"), &json!("failed")));
    assert_eq!(used[1]["body"]["input"], json!({ "bot": "nobody", "question": "Hi" }));

    // What the person runs for the bot is not what the bot did, and its answer is no tool.
    text(home, &["tool", "list_bots", "--bot", "ada"]);
    let mut answer = bin(home);
    let answer = answer.env("HC_TERMINAL_ID", "t1").args(["tool", "reply", "text=Done."]).output().unwrap();
    assert!(answer.status.success(), "{answer:?}");
    assert_eq!(tools(home).len(), 2);
    // A message of the person's keeps the key its window gave it, so that a chat knows its own.
    text(home, &["send", "ada", "--client-id", "app-1", "--", "Hi"]);
    let shown = json(home, &["timeline", "bot:ada"]);
    let mine = shown["entries"].as_array().unwrap().iter().find(|entry| entry["author"] == "user").unwrap();
    assert_eq!((&mine["body"]["text"], &mine["body"]["client_id"]), (&json!("Hi"), &json!("app-1")));
    // Those who follow the chat were told of each.
    let events = json(home, &["events", "--cursor", &format!("{}-0", json(home, &["events"])["cursor"].as_str().unwrap().rsplit_once('-').unwrap().0), "--wait", "0"]);
    let told = events["events"].as_array().unwrap().iter();
    assert_eq!(told.filter(|event| event["type"] == "entry" && event["entry"]["kind"] == "tool").count(), 2, "{events}");
}

#[test]
fn a_bot_hands_in_the_answer_of_its_turn() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada", "--driver", "terminal"]);
    let said = text(home, &["reply", "Done.", "--bot", "ada"]);
    assert!(said.starts_with("Taken as your answer for this turn."), "{said}");
    // The way a harness's hook records one is as it was.
    let id = text(home, &["reply", "ada", "--", "--by hand"]);
    assert!(id.starts_with("m-"), "{id}");
    let history = json(home, &["history", "ada"]);
    let replies: Vec<_> = history["entries"].as_array().unwrap().iter().map(|entry| &entry["message"]).collect();
    assert_eq!(replies.len(), 2, "{history}");
    assert_eq!((&replies[0]["kind"], &replies[0]["text"]), (&json!("reply"), &json!("Done.")));
    assert_eq!(replies[1]["text"], "--by hand");
    assert_eq!(text(home, &["tool", "reply", "text=Again.", "--bot", "ada"]), said);
    // Nobody says whose answer it is.
    assert_eq!(run(home, &["reply", "Done."]).status.code(), Some(2));
    assert_eq!(run(home, &["reply", "ada", "Done.", "--bot", "ada"]).status.code(), Some(2));
    let help = text(home, &["--help"]);
    for line in ["reply <text>", "tool list", "tool <name> [--json '<arguments>' | <argument>=<value>...]"] {
        assert!(help.contains(line), "{line}");
    }
}

/// A command that reads `input` from standard input.
#[test]
fn a_draft_for_an_app_shows_all_that_goes_with_it_and_loses_what_is_taken_out() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    assert!(text(home, &["--help"]).contains("[--without <name>[,<name>]]"));
    text(home, &["bot", "create", "ada"]);
    let made = tools(home, "ada", &[("draft", json!({"kind": "email", "target": "Jane Doe <jane@example.com>", "title": "Friday", "body": "See you at ten."}))]);
    assert!(!made[0].1, "{made:?}");
    // As a draft is that a bot made with Gmail's own tool for drafts.
    let path = home.join(".state/drafts.jsonl");
    let lines = std::fs::read_to_string(&path).unwrap();
    let mut draft: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
    let id = draft["id"].as_str().unwrap().to_owned();
    draft["connector"] = json!({"plugin": "gmail", "tool": "send_message", "args": {"cc": ["lee@example.com", "kim@example.com"], "bcc": "boss@example.com", "replyToMessageId": "m-17", "includeSignature": false}});
    std::fs::write(&path, format!("{lines}{draft}\n")).unwrap();

    let shown = text(home, &["draft", "show", &id]);
    for line in ["via: gmail", "with cc: lee@example.com, kim@example.com", "with bcc: boss@example.com", "with replyToMessageId: m-17", "with includeSignature: false"] {
        assert!(shown.lines().any(|one| one == line), "{line}: {shown}");
    }
    assert!(shown.ends_with("\nSee you at ten.\n"), "{shown}");
    let refused = json(home, &["draft", "edit", &id, "--without", "attachments"]);
    assert_eq!((&refused["ok"], &refused["code"]), (&json!(false), &json!("invalid")));
    let edited = json(home, &["draft", "edit", &id, "--without", "bcc, replyToMessageId"]);
    assert_eq!(edited["draft"]["connector"]["args"], json!({"cc": ["lee@example.com", "kim@example.com"], "includeSignature": false}));
    let shown = text(home, &["draft", "show", &id]);
    assert!(shown.contains("with cc: ") && !shown.contains("bcc") && !shown.contains("m-17"), "{shown}");
}

fn fed(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = bin(home).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn the_vault_the_record_and_drafts_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let help = text(home, &["--help"]);
    for word in ["vault list", "vault set <name>", "vault delete <name>", "draft list", "draft send <id>", "draft done <id>", "draft discard <id>", "audit [--bot", "--keep-secret"] {
        assert!(help.contains(word), "{word}");
    }
    text(home, &["bot", "create", "ada"]);
    // Put together here, so that no scanner takes this file for a leak.
    let token = format!("ghp_{}", "b2".repeat(18));

    // A secret comes from standard input, and no command says it back.
    assert_eq!(text(home, &["vault", "list"]), "no secrets\nkept in: file\n");
    let stored = fed(home, &["vault", "set", "github.token"], &format!("{token}\n"));
    assert!(stored.status.success(), "{stored:?}");
    assert_eq!(String::from_utf8_lossy(&stored.stdout), "stored github.token in the vault (file)\n");
    let listed = text(home, &["vault", "list"]);
    assert_eq!(listed, "github.token\nkept in: file\n");
    assert_eq!(json(home, &["vault", "list"])["names"], json!(["github.token"]));
    // Not as a word on the command line, where other programs see it.
    let worded = run(home, &["vault", "set", "other", &token]);
    assert_eq!(worded.status.code(), Some(2), "{worded:?}");
    let empty = fed(home, &["vault", "set", "other"], "\n");
    assert_eq!(empty.status.code(), Some(1), "{empty:?}");
    assert_eq!(run(home, &["vault", "set", "no good"]).status.code(), Some(1));
    for args in [&["vault", "show", "github.token"][..], &["vault", "get", "github.token"], &["vault"]] {
        assert_eq!(run(home, args).status.code(), Some(2), "{args:?}");
    }
    // The file it is in cannot be read as it is, and is the person's alone.
    let kept = std::fs::read(home.join(".state/vault/secrets.enc")).unwrap();
    assert!(!String::from_utf8_lossy(&kept).contains(&token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for file in ["secrets.enc", "key"] {
            let mode = std::fs::metadata(home.join(".state/vault").join(file)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
    }

    // A message with a secret in it is held back, unless it is meant.
    let text_of = format!("deploy with {token}");
    let held = json(home, &["send", "ada", &text_of]);
    assert_eq!((&held["ok"], &held["code"]), (&json!(false), &json!("secret_found")));
    assert!(!held.to_string().contains(&token), "{held}");
    assert_eq!(json(home, &["queue", "list", "--bot", "ada"])["messages"], json!([]));
    let sent = json(home, &["send", "ada", &text_of, "--keep-secret"]);
    assert_eq!(sent["ok"], true, "{sent}");
    let shown = text(home, &["timeline", "bot:ada"]);
    assert!(shown.contains("[hidden: github_token]") && !shown.contains(&token), "{shown}");

    // Drafts: a bot's tool makes one, the person settles it.
    let made = tools(home, "ada", &[("draft", json!({"kind": "email", "target": "mina@example.com", "title": "Friday", "body": "See you at ten."}))]);
    assert!(!made[0].1 && made[0].0.contains("d-"), "{made:?}");
    let drafts = json(home, &["draft", "list"])["drafts"].clone();
    let id = drafts[0]["id"].as_str().unwrap().to_owned();
    assert_eq!((&drafts[0]["state"], &drafts[0]["kind"]), (&json!("pending"), &json!("email")));
    let line = text(home, &["draft", "list"]);
    assert!(line.contains(&id) && line.contains("\tada\t") && line.contains("pending") && line.contains("Friday"), "{line}");
    let edited = fed(home, &["draft", "edit", &id, "--body", "-"], "See you at eleven.\n");
    assert!(edited.status.success(), "{edited:?}");
    assert!(text(home, &["draft", "show", &id]).ends_with("\nSee you at eleven.\n"));
    let unsent = json(home, &["draft", "send", &id]);
    assert_eq!((&unsent["ok"], &unsent["code"]), (&json!(false), &json!("no_backend")));
    assert_eq!(json(home, &["draft", "done", &id])["draft"]["state"], "sent");
    assert!(text(home, &["draft", "done", &id]).contains("(it was already)"));
    assert_eq!(json(home, &["draft", "discard", &id])["code"], "conflict");
    assert_eq!(text(home, &["draft", "list"]), "no drafts\n");
    assert!(text(home, &["draft", "list", "--all"]).contains("sent"));
    assert_eq!(run(home, &["draft"]).status.code(), Some(2));
    assert_eq!(run(home, &["draft", "burn", &id]).status.code(), Some(2));

    // The record has all of it, by name and never by value.
    assert!(text(home, &["vault", "delete", "github.token"]).contains("deleted github.token"));
    assert_eq!(json(home, &["vault", "delete", "github.token"])["code"], "not_found");
    let record = text(home, &["audit"]);
    for part in ["person\t\tsecret\tset\tgithub.token", "secret\tdeleted\tgithub.token", "person\t@ada\tdraft\tmarked_sent", "person\t@ada\tpermission\tcreated"] {
        assert!(record.contains(part), "{part}: {record}");
    }
    assert!(!record.contains(&token) && !record.contains("eleven"), "{record}");
    assert_eq!(json(home, &["audit", "--bot", "ada", "--limit", "1"])["records"].as_array().unwrap().len(), 1);
    assert_eq!(run(home, &["audit", "--limit", "many"]).status.code(), Some(2));

    // A bot is refused all of it, and that is on record too.
    let as_bot = |args: &[&str]| {
        let output = bin(home).env("HERDR_BOT_SESSION", "s-0123456789a-0123456789abcdef").arg("--json").args(args).output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
    };
    for args in [&["vault", "list"][..], &["audit"], &["draft", "done", &id]] {
        assert_eq!(as_bot(args)["ok"], false, "{args:?}");
    }
}

#[test]
fn a_window_hands_a_secret_to_the_vault_through_a_private_file() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    assert!(text(home, &["--help"]).contains("vault handoff"));
    text(home, &["bot", "create", "ada"]);
    // Put together here, so that no scanner takes this file for a leak.
    let token = format!("ghp_{}", "c3".repeat(18));

    // An empty file that is the person's alone, in the vault's own folder.
    let handed = json(home, &["vault", "handoff"]);
    let (id, path) = (handed["id"].as_str().unwrap().to_owned(), std::path::PathBuf::from(handed["path"].as_str().unwrap()));
    assert!(path.starts_with(home.join(".state/vault/handoff")) && path.ends_with(&id), "{handed}");
    assert_eq!(std::fs::read(&path).unwrap(), b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
    }
    // The value goes into the file, and the command names only the secret and the handoff.
    std::fs::write(&path, &token).unwrap();
    let stored = json(home, &["vault", "set", "github.token", "--handoff", &id]);
    assert_eq!((&stored["ok"], &stored["name"], &stored["backend"]), (&json!(true), &json!("github.token"), &json!("file")), "{stored}");
    assert!(!stored.to_string().contains(&token) && !path.exists());
    assert_eq!(json(home, &["vault", "list"])["names"], json!(["github.token"]));
    // It is taken once.
    assert_eq!(json(home, &["vault", "set", "github.token", "--handoff", &id])["code"], "not_found");
    assert_eq!(json(home, &["vault", "set", "x", "--handoff", "../key"])["code"], "invalid");
    // One with nothing in it stores nothing, and is gone.
    let empty = json(home, &["vault", "handoff"]);
    assert_eq!(json(home, &["vault", "set", "other", "--handoff", empty["id"].as_str().unwrap()])["code"], "invalid");
    assert!(!std::path::Path::new(empty["path"].as_str().unwrap()).exists());
    assert_eq!(json(home, &["vault", "list"])["names"], json!(["github.token"]));
    // One that is not needed after all is removed with what was written.
    let dropped = json(home, &["vault", "handoff"]);
    std::fs::write(dropped["path"].as_str().unwrap(), "typed").unwrap();
    assert_eq!(json(home, &["vault", "handoff", "--cancel", dropped["id"].as_str().unwrap()])["cancelled"], true);
    assert!(!std::path::Path::new(dropped["path"].as_str().unwrap()).exists());
    assert_eq!(json(home, &["vault", "handoff", "--cancel", dropped["id"].as_str().unwrap()])["cancelled"], false);

    // A message that was held back: its secret goes into the vault, and the rest comes back to be sent.
    let message = json(home, &["vault", "handoff"]);
    std::fs::write(message["path"].as_str().unwrap(), format!("deploy with {token} today")).unwrap();
    let lifted = json(home, &["vault", "set", "deploy.token", "--handoff", message["id"].as_str().unwrap(), "--from-message"]);
    assert_eq!(lifted["rest"], "deploy with [in the vault: deploy.token] today", "{lifted}");
    assert!(!lifted.to_string().contains(&token));
    assert_eq!(json(home, &["send", "ada", lifted["rest"].as_str().unwrap()])["ok"], true);
    let plain = json(home, &["vault", "handoff"]);
    std::fs::write(plain["path"].as_str().unwrap(), "nothing to hide").unwrap();
    assert_eq!(json(home, &["vault", "set", "none", "--handoff", plain["id"].as_str().unwrap(), "--from-message"])["code"], "no_secret");
    assert_eq!(run(home, &["vault", "set", "none", "--from-message"]).status.code(), Some(2));
    assert_eq!(json(home, &["vault", "list"])["names"], json!(["deploy.token", "github.token"]));

    // The record has the names, and a bot gets no handoff.
    let record = text(home, &["audit"]);
    assert!(record.contains("secret\tset\tgithub.token") && record.contains("secret\tset\tdeploy.token") && !record.contains(&token), "{record}");
    let as_bot = |args: &[&str]| {
        let output = bin(home).env("HERDR_BOT_SESSION", "s-0123456789a-0123456789abcdef").arg("--json").args(args).output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
    };
    let waiting = json(home, &["vault", "handoff"]);
    std::fs::write(waiting["path"].as_str().unwrap(), "the person's").unwrap();
    for args in [&["vault", "handoff"][..], &["vault", "set", "mine", "--handoff", waiting["id"].as_str().unwrap()], &["vault", "handoff", "--cancel", waiting["id"].as_str().unwrap()]] {
        assert_eq!(as_bot(args)["ok"], false, "{args:?}");
    }
    assert_eq!(std::fs::read(waiting["path"].as_str().unwrap()).unwrap(), b"the person's");
    let files = std::fs::read_dir(home.join(".state/vault/handoff")).unwrap().count();
    assert_eq!(files, 1);
}

#[test]
fn the_rules_of_the_safety_review_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let help = text(home, &["--help"]);
    for word in ["review rules", "review add allow|ask|deny", "review remove <id>", "balanced"] {
        assert!(help.contains(word), "{word}");
    }
    text(home, &["bot", "create", "ada"]);
    let shown = json(home, &["bot", "show", "ada"]);
    assert_eq!((&shown["bot"]["autonomy"], &shown["bot"]["reviewed_by"]), (&json!("balanced"), &json!("daemon")));
    // In a terminal its program asks by itself, and says here that nothing else looks.
    text(home, &["bot", "create", "tess", "--driver", "terminal"]);
    assert_eq!(json(home, &["bot", "show", "tess"])["bot"]["reviewed_by"], "tools_only");
    assert!(text(home, &["bot", "show", "tess"]).contains("tools_only"));

    assert_eq!(text(home, &["review", "rules"]), "no rules: the safety review decides by itself\n");
    let added = json(home, &["review", "add", "allow", "--tool", "Bash", "--command", "make *", "--note", "builds"]);
    let id = added["rule"]["id"].as_str().unwrap().to_owned();
    assert!(text(home, &["review", "add", "deny", "--path", "kept", "--bot", "ada"]).starts_with("added r-"));
    let rules = json(home, &["review", "rules"]);
    assert_eq!(rules["rules"].as_array().unwrap().len(), 2, "{rules}");
    // A folder is where the command was run, and the file is the person's.
    assert_eq!(rules["rules"][1]["path"], json!(home.join("kept")));
    assert_eq!(rules["path"], json!(home.join(".shared").join("review-rules.json")));
    let listed = text(home, &["review", "list"]);
    assert!(listed.contains(&format!("{id}\tallow\tBash\tmake *\t(builds)")) && listed.contains("\tfor ada"), "{listed}");
    assert!(text(home, &["review", "remove", &id]).starts_with(&format!("removed {id}\t")));
    assert_eq!(json(home, &["review", "remove", &id])["code"], "not_found");
    assert_eq!(json(home, &["review", "add", "allow"])["code"], "invalid");
    assert_eq!(json(home, &["review", "add", "allow", "--bot", "nobody", "--tool", "Bash"])["code"], "not_found");
    for args in [&["review"][..], &["review", "add"], &["review", "add", "perhaps", "--tool", "Bash"], &["review", "burn"], &["review", "remove"]] {
        assert_eq!(run(home, args).status.code(), Some(2), "{args:?}");
    }

    // A bot is refused all of it.
    let as_bot = |args: &[&str]| {
        let output = bin(home).env("HERDR_BOT_SESSION", "s-0123456789a-0123456789abcdef").arg("--json").args(args).output().unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}: {output:?}"))
    };
    for args in [&["review", "rules"][..], &["review", "add", "allow", "--tool", "*"], &["review", "remove", "r-1"]] {
        assert_eq!(as_bot(args)["ok"], false, "{args:?}");
    }
    assert_eq!(json(home, &["review", "rules"])["rules"].as_array().unwrap().len(), 1);
    let record = text(home, &["audit"]);
    assert!(record.contains("permission\tcreated\treview rule ") && record.contains("permission\tdeleted\treview rule "), "{record}");
}

/// `compact` shortens logs and removes the files that nothing names, and
/// says what came of it.
#[test]
fn logs_are_compacted_from_the_command_line() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    text(home, &["bot", "create", "ada"]);
    for n in 0..3 {
        text(home, &["send", "ada", &format!("message {n}")]);
    }
    let lost = home.join("lost.txt");
    std::fs::write(&lost, "never sent").unwrap();
    let added = json(home, &["blob", "add", lost.to_str().unwrap()]);
    assert!(added["blob"]["id"].is_string(), "{added}");

    // Nothing is long or old enough by itself.
    let said = text(home, &["compact"]);
    assert!(said.contains("no log needed compacting") && said.contains("too new"), "{said}");
    let unknown = json(home, &["compact", "--bot", "nobody"]);
    assert_eq!(unknown["ok"], false, "{unknown}");

    let forced = json(home, &["compact", "--bot", "ada", "--force"]);
    assert_eq!((&forced["forced"], &forced["reclaimed_files"]), (&json!(true), &json!(1)), "{forced}");
    assert!(forced["logs"].as_array().unwrap().iter().all(|log| log["id"] == "ada"), "{forced}");
    // What waits for the bot is all there still.
    let queue = json(home, &["queue", "list", "--bot", "ada"]);
    assert_eq!(queue["messages"].as_array().unwrap().len(), 3, "{queue}");
    let said = text(home, &["compact", "--force"]);
    assert!(said.contains("no files of chats to remove") && said.contains("reclaimed: "), "{said}");
}
