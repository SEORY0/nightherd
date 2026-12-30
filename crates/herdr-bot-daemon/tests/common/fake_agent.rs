//! An agent that only plays a protocol: the test program once more, started
//! as `<test> --exact fake_agent`. `FAKE_AGENT` says which protocol, and what a
//! message says is what it does. A test file that uses it has a test named
//! `fake_agent` that calls [`run`].
#![allow(dead_code)]

use std::env;
use std::fs;
use std::io::{BufRead, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

/// This program as the fake agent. What an adapter adds comes after the `--`.
pub fn again() -> Vec<String> {
    let exe = env::current_exe().unwrap().to_string_lossy().into_owned();
    let args = ["--exact", "fake_agent", "--nocapture", "--"];
    [exe].into_iter().chain(args.map(str::to_owned)).collect()
}

/// Plays its part until its input ends.
pub fn run(role: &str) {
    if role == "beat" {
        return beat();
    }
    let mut fake = Fake::new(role);
    fake.log(json!(env::args().collect::<Vec<_>>()));
    if env::var("FAKE_ENV").is_ok() {
        let named = |name: &str| env::var(name).ok();
        fake.log(json!({ "env": {
            "session": named("HERDR_BOT_SESSION"), "terminal": named("HC_TERMINAL_ID"),
            "endpoint": named("HERDR_BOT_ENDPOINT"), "pid": std::process::id(),
            "tool_search": named("ENABLE_TOOL_SEARCH"),
        } }));
    }
    if env::var("FAKE_BROKEN").is_ok() {
        eprintln!("no licence");
        std::process::exit(1);
    }
    for line in std::io::stdin().lock().lines() {
        let line: Value = serde_json::from_str(&line.unwrap()).unwrap();
        fake.log(line.clone());
        fake.receive(&line);
    }
}

/// Shows that it runs, for as long as it does; at most a minute.
fn beat() {
    let mut file = fs::File::create(env::var("FAKE_BEAT").unwrap()).unwrap();
    for _ in 0..3000 {
        file.write_all(b".").unwrap();
        thread::sleep(Duration::from_millis(20));
    }
}

/// Not `println!`, which the test harness may keep to itself.
fn say(message: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

struct Fake {
    protocol: String,
    turns: u32,
    /// Codex's turn, or the id of ACP's prompt.
    turn: Option<Value>,
    stuck: bool,
    /// Ends its turn before it takes in another message.
    late: bool,
    /// Ends when it is asked to stop.
    fragile: bool,
    /// Takes no message in while it works.
    firm: bool,
    signed_in: bool,
    waits: bool,
    /// What `use` still has to ask for, and what it was answered so far.
    uses: Vec<(String, Value)>,
    answered: Vec<String>,
    using: bool,
    cost: f64,
}

impl Fake {
    fn new(protocol: &str) -> Self {
        Self {
            protocol: protocol.into(),
            turns: 0,
            turn: None,
            stuck: false,
            late: false,
            fragile: false,
            firm: false,
            // An agent that needs no signing in.
            signed_in: env::var("FAKE_OPEN").is_ok(),
            waits: false,
            uses: Vec::new(),
            answered: Vec::new(),
            using: false,
            cost: 0.0,
        }
    }

    fn log(&self, line: Value) {
        let path = env::var("FAKE_LOG").unwrap();
        let mut log = fs::File::options()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(log, "{line}").unwrap();
    }

    fn receive(&mut self, line: &Value) {
        match self.protocol.as_str() {
            "claude" => self.claude(line),
            "codex" => self.codex(line),
            _ => self.acp(line),
        }
    }

    // As claude

    fn claude(&mut self, line: &Value) {
        match line["type"].as_str().unwrap() {
            "control_request" => {
                let id = &line["request_id"];
                match line["request"]["subtype"].as_str().unwrap() {
                    "initialize" if env::args().any(|arg| arg == "gone") => {
                        say(json!({
                            "type": "result", "subtype": "error_during_execution", "is_error": true,
                            "startup_failure_reason": "resume_target_not_found",
                            "errors": ["No conversation found"],
                        }));
                        std::process::exit(1);
                    }
                    "interrupt" => {
                        self.broken();
                        if self.stuck || self.turn.is_none() {
                            return;
                        }
                        if self.waits {
                            say(json!({ "type": "control_cancel_request", "request_id": "ask-1" }));
                        }
                        self.end("aborted");
                    }
                    _ => {}
                }
                let done = json!({ "subtype": "success", "request_id": id, "response": {} });
                say(json!({ "type": "control_response", "response": done }));
            }
            "control_response" => {
                let answer = &line["response"]["response"];
                let words = &answer["updatedInput"]["answers"]["Tea?"];
                self.decided(
                    line["response"]["subtype"] == "error",
                    answer["behavior"] == "allow",
                    words,
                );
            }
            "user" => {
                if std::mem::take(&mut self.late) {
                    self.end("completed");
                    thread::sleep(Duration::from_millis(500));
                }
                let mut replay = line.clone();
                replay["isReplay"] = json!(true);
                say(replay);
                // With images the message is blocks, and its text is the last one.
                let content = &line["message"]["content"];
                let text = match content.as_array() {
                    Some(blocks) => blocks.last().map_or(Value::Null, |block| block["text"].clone()),
                    None => content.clone(),
                };
                self.take(json!("own"), &text);
            }
            other => panic!("{other}"),
        }
    }

    // As codex

    fn codex(&mut self, line: &Value) {
        let (id, params) = (&line["id"], &line["params"]);
        let done = |result: Value| say(json!({ "id": id, "result": result }));
        match line["method"].as_str() {
            Some("initialize") => done(json!({})),
            Some("initialized") => {}
            Some("thread/start") => done(json!({ "thread": { "id": "t-1" } })),
            Some("thread/resume") if params["threadId"] == "gone" => {
                say(json!({ "id": id, "error": { "code": -32600, "message": "no rollout found" } }))
            }
            Some("thread/resume") => {
                done(json!({ "thread": { "id": params["threadId"] } }));
            }
            Some("turn/start") => {
                self.turns += 1;
                let turn = json!(format!("turn-{}", self.turns));
                done(json!({ "turn": { "id": turn } }));
                self.tell("turn/started", json!({ "turn": { "id": turn } }));
                self.user_message(params);
                self.take(turn, &params["input"][0]["text"]);
            }
            Some("turn/steer") if self.firm => {
                say(json!({ "id": id, "error": { "code": -32600, "message": "this turn takes nothing in" } }))
            }
            Some("turn/steer") => {
                assert_eq!(params["expectedTurnId"], self.turn.clone().unwrap());
                done(json!({}));
                self.user_message(params);
                self.take(json!(null), &params["input"][0]["text"]);
            }
            Some("turn/interrupt") => {
                self.broken();
                done(json!({}));
                if !self.stuck && self.turn.is_some() {
                    self.end("interrupted");
                }
            }
            Some(other) => panic!("{other}"),
            None => {
                let result = &line["result"];
                let words = &result["answers"]["q1"]["answers"][0];
                self.decided(
                    line["error"]["code"] == -32601,
                    result["decision"] == "accept",
                    words,
                );
            }
        }
    }

    fn tell(&self, method: &str, mut params: Value) {
        params["threadId"] = json!("t-1");
        say(json!({ "method": method, "params": params }));
    }

    fn user_message(&self, params: &Value) {
        let item =
            json!({ "type": "userMessage", "id": "u1", "clientId": params["clientUserMessageId"] });
        self.tell("item/completed", json!({ "item": item }));
    }

    // As an ACP agent

    fn acp(&mut self, line: &Value) {
        let (id, params) = (&line["id"], &line["params"]);
        let set = |name: &str| env::var(name).is_ok();
        let done = |result: Value| say(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let fail = |code: i64, message: &str| {
            let error = json!({ "code": code, "message": message });
            say(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
        };
        match line["method"].as_str() {
            Some("initialize") => {
                let can = match () {
                    _ if set("FAKE_FORGETS") => json!({}),
                    _ if set("FAKE_LOADS") => json!({ "loadSession": true }),
                    _ => json!({
                        "loadSession": true, "sessionCapabilities": { "resume": {} },
                        "promptCapabilities": { "image": true },
                    }),
                };
                let methods = json!([{ "id": "browser" }, { "id": "cached_token" }]);
                done(
                    json!({ "protocolVersion": 1, "agentCapabilities": can, "authMethods": methods }),
                );
            }
            Some("authenticate") if set("FAKE_LOGGED_OUT") => fail(-32000, "no token"),
            Some("authenticate") => {
                done(json!({}));
                self.signed_in = true;
            }
            Some("session/new") if !self.signed_in => fail(-32000, "Authentication required"),
            Some("session/new") => done(json!({
                "sessionId": "s-1",
                "configOptions": [{ "id": "model", "category": "model", "type": "select", "options": [
                    { "value": "vendor/small", "name": "small" },
                ] }],
                "modes": { "currentModeId": "default", "availableModes": [{ "id": "default" }, { "id": "autoEdit" }] },
            })),
            Some("session/set_config_option" | "session/set_mode") => done(json!({})),
            Some("session/resume" | "session/load") if params["sessionId"] == "gone" => {
                fail(-32002, "no such session");
            }
            Some("session/resume") => done(json!({})),
            Some("session/load") => {
                self.update(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "old" } }));
                done(json!({}));
            }
            Some("session/prompt") => {
                let text = params["prompt"].as_array().unwrap().last().unwrap()["text"].clone();
                self.take(id.clone(), &text);
            }
            Some("session/cancel") => {
                self.broken();
                if !self.stuck && !self.waits && self.turn.is_some() {
                    self.end("cancelled");
                }
            }
            Some(other) => panic!("{other}"),
            None => {
                let outcome = &line["result"]["outcome"];
                if outcome["outcome"] == "cancelled" {
                    self.waits = false;
                    return self.end("cancelled");
                }
                self.decided(
                    line["error"]["code"] == -32601,
                    outcome["optionId"] == "once",
                    &Value::Null,
                );
            }
        }
    }

    fn update(&self, update: Value) {
        let params = json!({ "sessionId": "s-1", "update": update });
        say(json!({ "jsonrpc": "2.0", "method": "session/update", "params": params }));
    }

    // As any of them

    /// Asked to stop, a fragile one is gone.
    fn broken(&self) {
        if self.fragile {
            std::process::exit(3);
        }
    }

    /// Says that it made the conversation shorter.
    fn compacted(&self) {
        match self.protocol.as_str() {
            "claude" => say(json!({ "type": "system", "subtype": "compact_boundary" })),
            "codex" => self.tell("thread/compacted", json!({})),
            _ => self.update(json!({ "sessionUpdate": "compaction_update", "status": "completed" })),
        }
    }

    fn take(&mut self, turn: Value, text: &Value) {
        let text = text.as_str().unwrap();
        // In a longer text, what it is to do stands as <<word>>.
        let text = text
            .split("<<")
            .nth(1)
            .and_then(|rest| rest.split(">>").next())
            .unwrap_or(text);
        if self.turn.is_none() {
            self.turn = Some(turn);
        }
        if text.contains("noise") {
            eprintln!("{}", "noise ".repeat(100_000));
        }
        if text.contains("tool") {
            self.tool_started();
            self.tool_done(true);
        }
        match text {
            "crash" => {
                eprintln!("it broke");
                std::process::exit(3);
            }
            "stuck" => {
                self.stuck = true;
                let argv = again();
                let mut child = Command::new(&argv[0]);
                child.args(&argv[1..]).env("FAKE_AGENT", "beat");
                child.stdin(Stdio::null()).stdout(Stdio::null());
                // As claude does with its shells.
                #[cfg(unix)]
                std::os::unix::process::CommandExt::process_group(&mut child, 0);
                // Nobody waits for it: it is to be ended from outside.
                #[expect(clippy::zombie_processes)]
                child.spawn().unwrap();
                self.write(&["Hel"], false);
            }
            // Two texts with a tool between them.
            "steps" => {
                self.write_as("first", &["Look"], true);
                self.tool_started();
                self.tool_done(true);
                self.write_as("second", &["Do", "ne"], true);
                self.end("completed");
            }
            "slow" => self.write(&["Hel"], false),
            // Reads a page from the web, as claude does, and goes on.
            "fetch" => {
                let input = json!({ "url": "https://example.com/report", "prompt": "What does it say?" });
                let call = json!({ "type": "tool_use", "id": "c0", "name": "WebFetch", "input": input });
                say(json!({ "type": "assistant", "message": { "id": "msg-f", "content": [call] } }));
                let result = json!({ "type": "tool_result", "tool_use_id": "c0", "is_error": false, "content": "a page" });
                say(json!({ "type": "user", "message": { "role": "user", "content": [result] } }));
                self.write(&["Hel"], false);
            }
            // Runs something on this machine, and goes on.
            "make" => {
                self.tool_started();
                self.tool_done(true);
                self.write(&["Hel"], false);
            }
            "late" => {
                self.late = true;
                self.write(&["Hel"], false);
            }
            "fragile" => {
                self.fragile = true;
                self.write(&["Hel"], false);
            }
            "firm" => {
                self.firm = true;
                self.write(&["Hel"], false);
            }
            "compact" => {
                self.compacted();
                self.write(&["Hel", "lo"], true);
                self.end("completed");
            }
            "ask" => {
                self.tool_started();
                self.ask("ask");
            }
            "question" | "odd" | "own" => self.ask(text),
            // Told that a call it gave up on was allowed, it goes on with that.
            _ if text.contains("The person allowed") => self.write(&["Hel"], false),
            // `use Bash {"command": "ls"} ;; Write {...}`: asks for each in
            // turn, as claude does, and answers with what it was told.
            _ if text.starts_with("use ") => {
                let uses = text["use ".len()..].split(" ;; ").map(|one| {
                    let (tool, input) = one.split_once(' ').unwrap();
                    // Quoted once more where it came inside a message from outside.
                    let plain = input.replace("\\\"", "\"");
                    let input = serde_json::from_str(input).or_else(|_| serde_json::from_str(&plain));
                    (tool.to_owned(), input.unwrap())
                });
                let mut uses: Vec<_> = uses.collect();
                uses.reverse();
                self.uses = uses;
                self.answered.clear();
                self.using = true;
                self.use_next();
            }
            _ => {
                self.write(&["Hel", "lo"], true);
                self.end("completed");
            }
        }
    }

    fn use_next(&mut self) {
        let Some((tool, input)) = self.uses.pop() else {
            let all = std::mem::take(&mut self.answered).join(" ");
            self.using = false;
            self.write(&[&all], true);
            return self.end("completed");
        };
        self.waits = true;
        let request = json!({ "subtype": "can_use_tool", "tool_name": tool, "input": input });
        say(json!({ "type": "control_request", "request_id": "ask-1", "request": request }));
    }

    fn decided(&mut self, refused: bool, allowed: bool, words: &Value) {
        self.waits = false;
        if self.using {
            self.answered.push(if allowed { "allowed" } else { "denied" }.into());
            return self.use_next();
        }
        let answer = match words.as_str() {
            _ if refused => "refused",
            Some(words) => words,
            None if allowed => "allowed",
            None => "denied",
        };
        if !refused && words.is_null() {
            self.tool_done(allowed);
        }
        self.write(&[answer], true);
        self.end("completed");
    }

    fn write(&self, pieces: &[&str], whole: bool) {
        let id = if self.protocol == "claude" { "msg" } else { "a1" };
        self.write_as(id, pieces, whole);
    }

    /// Writes a text of its own: the message of claude, the item of codex.
    fn write_as(&self, id: &str, pieces: &[&str], whole: bool) {
        let event = |event: Value| say(json!({ "type": "stream_event", "event": event }));
        if self.protocol == "claude" {
            event(json!({ "type": "message_start", "message": { "id": id } }));
            event(
                json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text" } }),
            );
        }
        for text in pieces {
            match self.protocol.as_str() {
                "claude" => event(json!({
                    "type": "content_block_delta", "index": 0,
                    "delta": { "type": "text_delta", "text": text },
                })),
                "codex" => self.tell(
                    "item/agentMessage/delta",
                    json!({ "itemId": id, "delta": text }),
                ),
                _ => self.update(json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": text },
                })),
            }
        }
        let text = pieces.concat();
        match self.protocol.as_str() {
            "claude" if whole => {
                let content = json!([{ "type": "text", "text": text }]);
                say(json!({ "type": "assistant", "message": { "id": id, "content": content } }));
                event(json!({ "type": "content_block_stop", "index": 0 }));
            }
            "codex" if whole => {
                let item = json!({ "type": "agentMessage", "id": id, "text": text });
                self.tell("item/completed", json!({ "item": item }));
            }
            _ => {}
        }
    }

    fn tool_started(&self) {
        match self.protocol.as_str() {
            "claude" => {
                let call = json!({ "type": "tool_use", "id": "c1", "name": "Bash", "input": { "command": "make" } });
                say(json!({ "type": "assistant", "message": { "id": "msg-t", "content": [call] } }));
            }
            "codex" => {
                let item = json!({ "type": "commandExecution", "id": "c1", "command": "make" });
                self.tell("item/started", json!({ "item": item }));
            }
            _ => self.update(json!({
                "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "make", "kind": "execute",
                "status": "pending",
            })),
        }
    }

    fn tool_done(&self, ok: bool) {
        match self.protocol.as_str() {
            "claude" => {
                let result = json!({ "type": "tool_result", "tool_use_id": "c1", "is_error": !ok, "content": "made" });
                say(json!({ "type": "user", "message": { "role": "user", "content": [result] } }));
            }
            "codex" => {
                let status = if ok { "completed" } else { "declined" };
                let item = json!({
                    "type": "commandExecution", "id": "c1", "command": "make",
                    "status": status, "aggregatedOutput": "made",
                });
                self.tell("item/completed", json!({ "item": item }));
            }
            _ => {
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress",
                    "rawInput": { "command": "make" },
                }));
                self.update(json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "c1",
                    "status": if ok { "completed" } else { "failed" },
                    "content": [{ "type": "content", "content": { "type": "text", "text": "made" } }],
                }));
            }
        }
    }

    fn ask(&mut self, what: &str) {
        self.waits = true;
        let questions = json!([{ "id": "q1", "question": "Tea?", "options": [{ "label": "Yes" }, { "label": "No" }] }]);
        if self.protocol == "claude" {
            let request = match what {
                "ask" => {
                    json!({ "subtype": "can_use_tool", "tool_name": "Bash", "input": { "command": "make" } })
                }
                "question" => {
                    json!({ "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": { "questions": questions } })
                }
                // One of the daemon's own tools that only looks.
                "own" => {
                    json!({ "subtype": "can_use_tool", "tool_name": "mcp__herdr__list_bots", "input": {} })
                }
                _ => json!({ "subtype": "something_new" }),
            };
            say(json!({ "type": "control_request", "request_id": "ask-1", "request": request }));
            return;
        }
        let (method, params) = match (self.protocol.as_str(), what) {
            (_, "odd") => ("something/new", json!({})),
            ("codex", "ask") => (
                "item/commandExecution/requestApproval",
                json!({ "itemId": "c1", "command": "make", "cwd": "/" }),
            ),
            ("codex", _) => (
                "item/tool/requestUserInput",
                json!({ "questions": questions }),
            ),
            _ => (
                "session/request_permission",
                json!({
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "c1", "title": "make", "kind": "execute", "rawInput": { "command": "make" } },
                    "options": [
                        { "optionId": "always", "kind": "allow_always" },
                        { "optionId": "once", "kind": "allow_once" },
                        { "optionId": "no", "kind": "reject_once" },
                    ],
                }),
            ),
        };
        say(
            json!({ "jsonrpc": "2.0", "id": 900 + self.turns, "method": method, "params": params }),
        );
    }

    fn end(&mut self, how: &str) {
        let turn = self.turn.take().unwrap();
        self.waits = false;
        match self.protocol.as_str() {
            "claude" => {
                self.cost += 0.5;
                let aborted = how == "aborted";
                say(json!({
                    "type": "result",
                    "subtype": if aborted { "error_during_execution" } else { "success" },
                    "terminal_reason": if aborted { "aborted_tools" } else { "completed" },
                    "is_error": aborted, "result": "", "total_cost_usd": self.cost,
                    "usage": { "input_tokens": 4, "cache_read_input_tokens": 6, "output_tokens": 5 },
                }));
            }
            "codex" => {
                let last = json!({ "inputTokens": 10, "outputTokens": 5 });
                self.tell(
                    "thread/tokenUsage/updated",
                    json!({ "tokenUsage": { "last": last } }),
                );
                self.tell(
                    "turn/completed",
                    json!({ "turn": { "id": turn, "status": how } }),
                );
            }
            _ => {
                let reason = if how == "cancelled" { how } else { "end_turn" };
                let usage = json!({ "inputTokens": 10, "outputTokens": 5 });
                let result = json!({ "stopReason": reason, "usage": usage });
                say(json!({ "jsonrpc": "2.0", "id": turn, "result": result }));
            }
        }
    }
}
