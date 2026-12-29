//! Codex, as `codex app-server`: JSON-RPC over its standard streams.
//!
//! Only what its stable schema has (codex 0.180) is used. Settings go with the
//! thread instead of the command line, so nobody reads them from the process list.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::child::{Child, GRACE, command, outbox};
use super::rpc::{Incoming, Rpc, key};
use super::tracker::Tracker;
use super::*;
use crate::config::Autonomy;

/// How long it may take to say whether a message still fits into its turn.
const STEER_WAIT: Duration = Duration::from_secs(10);

/// How long after that the end of the turn may take to arrive.
const TURN_END_WAIT: Duration = Duration::from_secs(1);

pub struct CodexAdapter;

fn capabilities() -> Capabilities {
    Capabilities {
        streaming: true,
        tool_events: true,
        // `localImage` of its input: it reads the file itself.
        images: ImageInput::Inline,
        steer: Steer::Native,
        approvals: Approvals::Inline,
        resume: Resume::Native,
        tools: ToolAccess::Mcp,
        status: StatusSource::Reported,
        input_ack: true,
    }
}

impl HarnessAdapter for CodexAdapter {
    fn capabilities(&self) -> Capabilities {
        capabilities()
    }

    fn open(
        &self,
        spec: &SessionSpec,
        events: Sender<HarnessEvent>,
    ) -> Result<Box<dyn Session>, HarnessError> {
        let argv: Vec<_> = spec.argv.iter().chain(&spec.args).cloned().collect();
        let mut command = command(&argv, spec.env.get("PATH").map(String::as_str))?;
        command.current_dir(&spec.cwd).envs(&spec.env);

        let (out, lines) = outbox();
        let shared = Arc::new(Shared {
            tracker: Tracker::new(events),
            rpc: Rpc::new(out),
            state: Mutex::default(),
        });
        let (reader, ender) = (shared.clone(), shared.clone());
        let child = Child::spawn(
            command,
            lines,
            move |message| reader.receive(message),
            move |code, said| {
                // First the turn, which then ends with the reason.
                let why = ender.tracker.exited(code, &said);
                ender.rpc.closed(&why);
            },
        )?;

        let client =
            json!({ "name": "nightherd", "title": "Nightherd", "version": crate::VERSION });
        let rpc = &shared.rpc;
        rpc.call("initialize", json!({ "clientInfo": client }), START_WAIT)?;
        rpc.notify("initialized", json!({}));
        let mut thread = thread_params(spec);
        let opened = match &spec.resume {
            Some(id) => {
                thread["threadId"] = json!(id);
                thread["excludeTurns"] = json!(true);
                rpc.call("thread/resume", thread, START_WAIT)
                    .map_err(|e| HarnessError::CannotResume(e.message))?
            }
            None => rpc.call("thread/start", thread, START_WAIT)?,
        };
        let id = opened["thread"]["id"].as_str().unwrap_or_default();
        if id.is_empty() {
            return Err(HarnessError::Start("it opened no thread".into()));
        }
        {
            let mut state = shared.state.lock().unwrap();
            state.thread = id.into();
            state.begun = spec.resume.is_some();
        }
        Ok(Box::new(CodexSession { shared, child }))
    }
}

fn thread_params(spec: &SessionSpec) -> Value {
    let mut params = json!({ "cwd": spec.cwd, "approvalsReviewer": "user" });
    if let Some(model) = &spec.model {
        params["model"] = json!(model);
    }
    if let Some(prompt) = &spec.prompt {
        params["developerInstructions"] = json!(prompt.text);
    }
    // The same as in a terminal (`config::autonomy_args`). Without an order its own
    // settings hold, which by default only let it read in a folder that is new to it.
    match spec.autonomy {
        Autonomy::Ask => {}
        // It asks before all that is not known to be harmless, and the daemon
        // answers what its review is sure of (see `review`).
        Autonomy::Balanced => {
            params["sandbox"] = json!("workspace-write");
            params["approvalPolicy"] = json!("untrusted");
        }
        Autonomy::Edits | Autonomy::Auto => {
            params["sandbox"] = json!("workspace-write");
            params["approvalPolicy"] = json!("on-request");
        }
    }
    if spec.autonomy == Autonomy::Auto {
        params["approvalsReviewer"] = json!("auto_review");
    }
    if let Some(server) = &spec.mcp {
        let run = json!({ "command": server.command, "args": server.args, "env": server.env });
        params["config"] = json!({ format!("mcp_servers.{}", server.name): run });
    }
    params
}

/// Something it asks for, by the way it wants to be answered.
struct Ask {
    id: Value,
    kind: AskKind,
}

enum AskKind {
    /// A command, or a change of files.
    Action,
    /// Its sandbox should let more through: what is granted has to be repeated.
    Permissions(Value),
    /// A tool of an MCP server.
    Tool,
    /// The ids of its questions, by their text.
    Questions(Vec<(String, String)>),
}

struct Shared {
    tracker: Tracker<Ask>,
    rpc: Rpc,
    /// Held before the tracker's state, never after it.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    thread: String,
    /// Its own id of the turn under way.
    turn: Option<String>,
    /// The one before.
    ended: String,
    /// Whether anything was said yet: only then there is something to resume.
    begun: bool,
    /// What the turn took so far: it is told after each call of the model.
    used: (u64, u64),
    /// The files a change is about, which a request for it leaves out.
    changes: HashMap<String, Value>,
}

impl Shared {
    fn receive(self: &Arc<Self>, message: Value) {
        match self.rpc.receive(message) {
            Some(Incoming::Request { id, method, params }) => self.asked(id, &method, &params),
            Some(Incoming::Notification { method, params }) => self.told(&method, &params),
            None => {}
        }
    }

    fn told(&self, method: &str, params: &Value) {
        let mut state = self.state.lock().unwrap();
        // Its subagents have threads of their own.
        if params["threadId"]
            .as_str()
            .is_some_and(|id| id != state.thread)
        {
            return;
        }
        match method {
            "turn/started" => {
                let turn = params["turn"]["id"].as_str().unwrap_or_default();
                self.turn_started(&mut state, turn);
            }
            "item/started" => self.item_started(&mut state, &params["item"]),
            "item/completed" => self.item_completed(&mut state, &params["item"]),
            "item/agentMessage/delta" => {
                if let (Some(item), Some(text)) =
                    (params["itemId"].as_str(), params["delta"].as_str())
                {
                    self.tracker.delta(item, text);
                }
            }
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                let tokens = |name: &str| last[name].as_u64().unwrap_or_default();
                state.used.0 += tokens("inputTokens");
                state.used.1 += tokens("outputTokens");
            }
            "error" if params["willRetry"] == true => {
                let error = params["error"]["message"].as_str().unwrap_or_default();
                self.tracker
                    .note(format!("trying again after an error: {error}"));
            }
            "serverRequest/resolved" => self.tracker.withdraw(&key(&params["requestId"])),
            "thread/compacted" => self.tracker.compacted(),
            "turn/completed" => self.turn_completed(&mut state, &params["turn"]),
            _ => {}
        }
    }

    fn turn_started(&self, state: &mut State, turn: &str) {
        // It is told twice, and the second time may be late.
        if state.turn.as_deref() == Some(turn) || state.ended == turn {
            return;
        }
        state.turn = Some(turn.into());
        state.used = (0, 0);
        state.changes.clear();
        // Busy means that a message of ours began it. Otherwise it did so itself.
        let _ = self.tracker.begin(turn);
    }

    fn turn_completed(&self, state: &mut State, turn: &Value) {
        if state.turn.is_none() || state.turn.as_deref() != turn["id"].as_str() {
            return;
        }
        state.ended = state.turn.take().unwrap_or_default();
        let (input, output) = std::mem::take(&mut state.used);
        if input + output > 0 {
            self.tracker.usage(input, output, None);
        }
        // What was given to it too late for this turn is not in another one either.
        self.tracker.change(|now| now.queued.clear());
        self.tracker.end(match turn["status"].as_str() {
            Some("completed") => Outcome::Completed,
            Some("interrupted") => Outcome::Interrupted,
            _ => Outcome::Failed(
                turn["error"]["message"]
                    .as_str()
                    .filter(|message| !message.is_empty())
                    .unwrap_or("codex gives no reason")
                    .into(),
            ),
        });
    }

    fn item_started(&self, state: &mut State, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        if item["type"] == "fileChange" {
            state.changes.insert(id.into(), item["changes"].clone());
        }
        if let Some((name, args)) = tool(item) {
            self.tracker.tool_started(id, &name, args);
        }
    }

    fn item_completed(&self, state: &mut State, item: &Value) {
        let id = item["id"].as_str().unwrap_or_default();
        match item["type"].as_str().unwrap_or_default() {
            "agentMessage" => self.tracker.text_done(id, item["text"].as_str()),
            "userMessage" => {
                state.begun = true;
                if let Some(message) = item["clientId"].as_str() {
                    self.tracker.change(|now| now.queued.remove(message));
                    self.tracker.accepted(message);
                }
            }
            _ => {
                if let Some((name, args)) = tool(item) {
                    self.tracker.tool_started(id, &name, args);
                    let status = item["status"].as_str().unwrap_or("completed");
                    self.tracker
                        .tool_done(id, status == "completed", &output(item));
                }
            }
        }
    }

    fn asked(&self, id: Value, method: &str, params: &Value) {
        let req = key(&id);
        let reason = params["reason"].as_str().map(str::to_owned);
        let approval = |tool: &str, args: Value, reason| HarnessEvent::ApprovalRequested {
            req: req.clone(),
            tool: tool.into(),
            args,
            reason,
        };
        let (kind, event) = match method {
            "item/commandExecution/requestApproval" => {
                let mut args = json!({ "command": params["command"], "cwd": params["cwd"] });
                if !params["networkApprovalContext"].is_null() {
                    args["network"] = params["networkApprovalContext"].clone();
                }
                (AskKind::Action, approval("command", args, reason))
            }
            "item/fileChange/requestApproval" => {
                let item = params["itemId"].as_str().unwrap_or_default();
                let changes = self.state.lock().unwrap().changes.get(item).cloned();
                let mut args = json!({ "changes": changes });
                if !params["grantRoot"].is_null() {
                    args["all_below"] = params["grantRoot"].clone();
                }
                (AskKind::Action, approval("file_change", args, reason))
            }
            "item/permissions/requestApproval" => {
                let wanted = params["permissions"].clone();
                let event = approval("permissions", wanted.clone(), reason);
                (AskKind::Permissions(wanted), event)
            }
            "mcpServer/elicitation/request"
                if params["_meta"]["codex_approval_kind"] == "mcp_tool_call" =>
            {
                let name = |value: &Value| value.as_str().unwrap_or_default().to_owned();
                let (server, about) = (name(&params["serverName"]), &params["_meta"]);
                let tool = format!("mcp__{server}__{}", name(&about["tool_name"]));
                let reason = params["message"].as_str().map(str::to_owned);
                let event = approval(&tool, about["tool_params"].clone(), reason);
                (AskKind::Tool, event)
            }
            // A server wants to have a form filled in. Nobody here can show it.
            "mcpServer/elicitation/request" => {
                self.rpc.answer(&id, json!({ "action": "decline" }));
                return;
            }
            "item/tool/requestUserInput" => {
                let questions = params["questions"].as_array().cloned().unwrap_or_default();
                let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
                let ids = questions
                    .iter()
                    .map(|q| (text(&q["question"]), text(&q["id"])));
                let kind = AskKind::Questions(ids.collect());
                let event = HarnessEvent::QuestionAsked {
                    req: req.clone(),
                    questions,
                };
                (kind, event)
            }
            _ => {
                self.rpc.refuse(&id, method);
                return;
            }
        };
        self.tracker.ask(&req, Ask { id, kind }, event);
    }
}

/// What an item says of the use of a tool: its name, and what it was given.
fn tool(item: &Value) -> Option<(String, Value)> {
    let text = |name: &str| item[name].as_str().unwrap_or_default();
    Some(match text("type") {
        "commandExecution" => (
            "command".into(),
            json!({ "command": item["command"], "cwd": item["cwd"] }),
        ),
        "fileChange" => ("file_change".into(), json!({ "changes": item["changes"] })),
        "mcpToolCall" => (
            format!("mcp__{}__{}", text("server"), text("tool")),
            item["arguments"].clone(),
        ),
        "dynamicToolCall" => (text("tool").into(), item["arguments"].clone()),
        "collabAgentToolCall" => (text("tool").into(), json!({ "prompt": item["prompt"] })),
        "webSearch" => ("web_search".into(), json!({ "query": item["query"] })),
        "imageView" => ("view_image".into(), json!({ "path": item["path"] })),
        "imageGeneration" => (
            "generate_image".into(),
            json!({ "prompt": item["revisedPrompt"] }),
        ),
        _ => return None,
    })
}

fn output(item: &Value) -> String {
    if let Some(error) = item["error"]["message"].as_str() {
        return error.into();
    }
    match item["type"].as_str() {
        Some("commandExecution") => plain_text(&item["aggregatedOutput"]),
        Some("mcpToolCall") => plain_text(&item["result"]["content"]),
        Some("dynamicToolCall") => plain_text(&item["contentItems"]),
        _ => String::new(),
    }
}

struct CodexSession {
    shared: Arc<Shared>,
    child: Child,
}

impl CodexSession {
    /// The turn under way, once it is `told`; until then, and at most for `timeout`, waits.
    fn turn(&self, timeout: Duration, told: impl Fn(Option<&str>) -> bool) -> Option<String> {
        let end = Instant::now() + timeout;
        loop {
            let turn = self.shared.state.lock().unwrap().turn.clone();
            let working = self.shared.tracker.state().turn.is_some();
            if !working || told(turn.as_deref()) || Instant::now() >= end {
                return turn;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn thread(&self) -> String {
        self.shared.state.lock().unwrap().thread.clone()
    }
}

/// The text, then each image as a file that it reads itself (`localImage`).
fn input(text: &str, images: &[Image]) -> Value {
    let mut input = vec![json!({ "type": "text", "text": text })];
    let images = images.iter();
    input.extend(images.map(|image| json!({ "type": "localImage", "path": image.path })));
    Value::Array(input)
}

impl Session for CodexSession {
    fn capabilities(&self) -> Capabilities {
        capabilities()
    }

    fn send(&self, message_id: &str, text: &str) -> Result<(), HarnessError> {
        self.send_with(message_id, text, &[])
    }

    fn steer(&self, message_id: &str, text: &str) -> Result<(), HarnessError> {
        self.steer_with(message_id, text, &[])
    }

    fn send_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        self.shared.tracker.begin(message_id)?;
        let params = json!({ "threadId": self.thread(), "input": input(text, images), "clientUserMessageId": message_id });
        let shared = self.shared.clone();
        self.shared
            .rpc
            .request("turn/start", params, move |answer| match answer {
                Ok(started) => {
                    let turn = started["turn"]["id"].as_str().unwrap_or_default();
                    shared.turn_started(&mut shared.state.lock().unwrap(), turn);
                }
                Err(error) => shared.tracker.end(Outcome::Failed(error.message)),
            });
        Ok(())
    }

    fn steer_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        // One that has just begun has yet to say which it is.
        let turn = self.turn(STEER_WAIT, |turn| turn.is_some());
        let Some(turn) = turn else {
            return self.send_with(message_id, text, images);
        };
        self.shared
            .tracker
            .change(|now| now.queued.insert(message_id.into()));
        let params = json!({
            "threadId": self.thread(),
            "expectedTurnId": turn,
            "input": input(text, images),
            "clientUserMessageId": message_id,
        });
        let steered = self.shared.rpc.call("turn/steer", params, STEER_WAIT);
        let Err(error) = steered else { return Ok(()) };
        self.shared
            .tracker
            .change(|now| now.queued.remove(message_id));
        // The turn had just ended, or is about to say so: the message begins the next one.
        let over = |now: Option<&str>| now != Some(turn.as_str());
        if over(self.turn(TURN_END_WAIT, over).as_deref()) {
            return self.send_with(message_id, text, images);
        }
        // It goes on and takes nothing in, as during a review or while it makes
        // its conversation shorter: the person's word still comes first.
        self.shared
            .tracker
            .note(format!("it does not take a message now ({}), so it is stopped", error.message));
        match self.interrupt(REDIRECT_WAIT)? {
            Stopped::Idle => self.send_with(message_id, text, images),
            Stopped::Turn => self.send_with(message_id, &format!("{REDIRECTED}\n\n{text}"), images),
            Stopped::Killed => Err(HarnessError::Exited),
        }
    }

    fn interrupt(&self, deadline: Duration) -> Result<Stopped, HarnessError> {
        let thread = self.thread();
        self.shared.tracker.interrupt(&self.child, deadline, || {
            let turn = self.shared.state.lock().unwrap().turn.clone();
            // While it has yet to say which turn it is, there will be another try.
            if let Some(turn) = turn {
                let params = json!({ "threadId": thread, "turnId": turn });
                self.shared.rpc.request("turn/interrupt", params, |_| ());
            }
        })
    }

    fn decide(&self, req: &str, decision: Decision) -> Result<(), HarnessError> {
        let (id, answer) = self.shared.tracker.decide(req, |ask| {
            let allow = decision == Decision::Allow;
            let answer = match (&ask.kind, &decision) {
                (AskKind::Questions(ids), Decision::Answer(answers)) => {
                    let given = |(question, id): &(String, String)| {
                        let answer = answers.get(question)?;
                        let list = answer.as_array().cloned();
                        let list = list.unwrap_or_else(|| vec![answer.clone()]);
                        Some((id.clone(), json!({ "answers": list })))
                    };
                    json!({ "answers": ids.iter().filter_map(given).collect::<Map<_, _>>() })
                }
                (AskKind::Questions(_), Decision::Deny { .. }) => json!({ "answers": {} }),
                (AskKind::Questions(_), Decision::Allow) => {
                    return Err(HarnessError::Invalid("a question needs an answer".into()));
                }
                (_, Decision::Answer(_)) => {
                    return Err(HarnessError::Invalid("this is no question".into()));
                }
                // For this one time, never for the session.
                (AskKind::Action, _) => {
                    json!({ "decision": if allow { "accept" } else { "decline" } })
                }
                (AskKind::Tool, _) if allow => json!({ "action": "accept", "content": {} }),
                (AskKind::Tool, _) => json!({ "action": "decline" }),
                (AskKind::Permissions(wanted), _) => {
                    let granted = wanted.as_object().filter(|_| allow).cloned();
                    let mut granted = granted.unwrap_or_default();
                    granted.retain(|_, value| !value.is_null());
                    json!({ "permissions": granted, "scope": "turn" })
                }
            };
            Ok((ask.id.clone(), answer))
        })?;
        self.shared.rpc.answer(&id, answer);
        Ok(())
    }

    fn status(&self) -> SessionStatus {
        self.shared.tracker.state().status
    }

    fn handle(&self) -> Option<String> {
        let state = self.shared.state.lock().unwrap();
        state.begun.then(|| state.thread.clone())
    }

    fn pid(&self) -> Option<u32> {
        Some(self.child.pid())
    }

    fn close(&self) -> Result<(), HarnessError> {
        self.shared.rpc.out.close();
        if self.child.wait(GRACE) || self.child.stop(GRACE) {
            return Ok(());
        }
        Err(HarnessError::StillRunning)
    }
}
