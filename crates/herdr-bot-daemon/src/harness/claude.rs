//! Claude Code, as `claude -p` with JSON in both directions.
//!
//! Beside messages it takes `control_request`s, as the Agent SDK sends them:
//! `initialize` says early whether it can work at all, `interrupt` ends a turn and
//! leaves the session, `stop_task` ends what runs in the background. It asks the
//! same way whether it may use a tool (`--permission-prompt-tool stdio`). All of
//! this was tried with claude 2.1.355. A signal is no way to stop a turn: SIGINT
//! ends the process with it.
//!
//! A message to one at work stops its turn and begins the next. By itself claude
//! reads such a message only after the tool it is using, and while it writes
//! not before its answer is finished, which is not what "now" means to the
//! person who wrote it.
//!
//! `-p` asks nobody whether a folder is trusted. So only the person's own settings
//! apply, and only the MCP servers it is given: a project's hooks and servers
//! would run unseen. Without `--bare`, which cannot use a subscription.

use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::child::{Child, GRACE, Outbox, command, outbox};
use super::tracker::Tracker;
use super::*;
use crate::config::Autonomy;
use crate::files::write_atomic;
use crate::store::create_private_dir;

const PROTOCOL: [&str; 13] = [
    "-p",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--replay-user-messages",
    "--permission-prompt-tool",
    "stdio",
    "--setting-sources",
    "user",
    "--strict-mcp-config",
];

/// Whether claude finds the tools of MCP servers by a search of its own
/// before it can call them (`true`, `auto`, `false`).
const TOOL_SEARCH: &str = "ENABLE_TOOL_SEARCH";

/// What a claude that runs this daemon leaves in the environment. With these the
/// new one would take itself for a part of it.
pub(crate) const NOT_INHERITED: [&str; 9] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
];

/// Its tool for a question to the person.
const ASKS: &str = "AskUserQuestion";
const INITIALIZE: &str = "initialize";

pub struct ClaudeAdapter;

fn capabilities() -> Capabilities {
    Capabilities {
        streaming: true,
        tool_events: true,
        images: ImageInput::Inline,
        steer: Steer::InterruptAndRedirect,
        approvals: Approvals::Inline,
        resume: Resume::Native,
        tools: ToolAccess::Mcp,
        status: StatusSource::Reported,
        input_ack: true,
    }
}

impl HarnessAdapter for ClaudeAdapter {
    fn capabilities(&self) -> Capabilities {
        capabilities()
    }

    fn open(
        &self,
        spec: &SessionSpec,
        events: Sender<HarnessEvent>,
    ) -> Result<Box<dyn Session>, HarnessError> {
        let id = spec.resume.clone().unwrap_or_else(random_uuid);
        let mut command = command(&argv(spec, &id)?, spec.env.get("PATH").map(String::as_str))?;
        command.current_dir(&spec.cwd);
        for name in NOT_INHERITED {
            command.env_remove(name);
        }
        // claude may hold back what the tools of an MCP server take until it
        // has searched for them. The daemon's are few and named in the bot's
        // prompt, so a bot calls one straight away, and that first call
        // fails. They are declared in full, unless whoever started the daemon
        // or the bot's own environment says otherwise.
        if std::env::var_os(TOOL_SEARCH).is_none() {
            command.env(TOOL_SEARCH, "false");
        }
        command.envs(&spec.env);

        let (ready, opened) = channel();
        let (out, lines) = outbox();
        let shared = Arc::new(Shared {
            tracker: Tracker::new(events),
            out,
            requests: AtomicU64::new(0),
            state: Mutex::new(State {
                ready: Some(ready),
                resumed: spec.resume.is_some(),
                // What a resumed session took before is in its first sum.
                cost: spec.resume.is_none().then_some(0.0),
                ..State::default()
            }),
        });
        let (reader, ender) = (shared.clone(), shared.clone());
        let child = Child::spawn(
            command,
            lines,
            move |message| reader.receive(message),
            move |code, said| ender.exited(code, &said),
        )?;
        shared.control(INITIALIZE, json!({ "subtype": "initialize" }));
        match opened.recv_timeout(START_WAIT) {
            Ok(Ok(())) => Ok(Box::new(ClaudeSession { shared, child, id })),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(HarnessError::Start("it does not answer".into())),
        }
    }
}

fn argv(spec: &SessionSpec, id: &str) -> Result<Vec<String>, HarnessError> {
    let mut argv = spec.argv.clone();
    argv.extend(spec.args.iter().cloned());
    argv.extend(PROTOCOL.map(String::from));
    let mut option = |name: &str, value: &str| argv.extend([name.into(), value.into()]);
    // The same modes as in a terminal (`config::autonomy_args`). A balanced bot
    // runs in claude's own default mode: it asks, and the daemon answers what
    // its review is sure of (see `review`).
    match spec.autonomy {
        Autonomy::Ask | Autonomy::Balanced => {}
        Autonomy::Edits => option("--permission-mode", "acceptEdits"),
        Autonomy::Auto => option("--permission-mode", "auto"),
    }
    if let Some(model) = &spec.model {
        option("--model", model);
    }
    if let Some(prompt) = &spec.prompt {
        option(
            "--append-system-prompt-file",
            &prompt.file.to_string_lossy(),
        );
    }
    if let Some(server) = &spec.mcp {
        // A file, since everybody can read the arguments of a process.
        create_private_dir(&spec.files)?;
        let path = spec.files.join(format!("{}.mcp.json", spec.bot));
        let run = json!({ "command": server.command, "args": server.args, "env": server.env });
        let config = json!({ "mcpServers": { &server.name: run } });
        write_atomic(&path, format!("{config:#}\n").as_bytes())?;
        option("--mcp-config", &path.to_string_lossy());
    }
    if spec.resume.is_some() {
        option("--resume", id);
        // It would go on with the prompt of its first start, not with today's.
        option("--system-prompt-snapshot", "off");
    } else {
        option("--session-id", id);
    }
    Ok(argv)
}

/// A tool it asks about.
struct Ask {
    id: String,
    input: Value,
    question: bool,
}

struct Shared {
    tracker: Tracker<Ask>,
    out: Outbox,
    requests: AtomicU64,
    /// Held before the tracker's state, never after it.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    ready: Option<Sender<Result<(), HarnessError>>>,
    /// Why it gave up before it began.
    failure: Option<HarnessError>,
    resumed: bool,
    /// Ids of messages by the UUIDs they were sent with, until they are accepted.
    sent: HashMap<String, String>,
    /// Whether anything was said yet: only then there is something to resume.
    begun: bool,
    /// Turns it began by itself, such as when something in the background ended.
    own_turns: u64,
    /// What the session took so far.
    cost: Option<f64>,
    /// The message being written, and those that came in pieces.
    message: String,
    streamed: HashSet<String>,
    /// The parts of text in it, by their place.
    texts: HashMap<u64, String>,
}

impl Shared {
    fn control(&self, id: &str, request: Value) {
        self.out
            .send(&json!({ "type": "control_request", "request_id": id, "request": request }));
    }

    /// With images, the message is blocks: the images, then the text.
    fn write(&self, message_id: &str, text: &str, images: &[Value]) {
        let content = match images {
            [] => json!(text),
            _ => {
                let mut blocks = images.to_vec();
                blocks.push(json!({ "type": "text", "text": text }));
                Value::Array(blocks)
            }
        };
        let uuid = message_uuid(message_id);
        self.state
            .lock()
            .unwrap()
            .sent
            .insert(uuid.clone(), message_id.into());
        self.out.send(&json!({
            "type": "user",
            "uuid": uuid,
            "message": { "role": "user", "content": content },
            "parent_tool_use_id": null,
        }));
    }

    fn receive(&self, message: Value) {
        let mut state = self.state.lock().unwrap();
        // What a subagent does is part of the tool call that runs it.
        let own = message["parent_tool_use_id"].is_null();
        match message["type"].as_str().unwrap_or_default() {
            "stream_event" if own => self.streamed(&mut state, &message["event"]),
            "assistant" if own => self.assistant(&mut state, &message),
            "user" if message["isReplay"] == true => {
                self.accepted(&mut state, message["uuid"].as_str().unwrap_or_default());
            }
            "user" if own => self.tool_results(&message["message"]["content"]),
            "command_lifecycle" => self.lifecycle(&mut state, &message),
            "system" => self.system(&message),
            "control_request" => self.asked(&message),
            "control_cancel_request" => {
                self.tracker
                    .withdraw(message["request_id"].as_str().unwrap_or_default());
            }
            "control_response" => self.answered(&mut state, &message["response"]),
            "result" => self.result(&mut state, &message),
            _ => {}
        }
    }

    /// It took a message in: now, or as the beginning of its next turn.
    fn accepted(&self, state: &mut State, uuid: &str) {
        let Some(id) = state.sent.remove(uuid) else {
            return;
        };
        state.begun = true;
        self.tracker.change(|now| now.queued.remove(uuid));
        // Busy means that it became part of the turn under way.
        let _ = self.tracker.begin(&id);
        self.tracker.accepted(&id);
    }

    fn lifecycle(&self, state: &mut State, message: &Value) {
        let uuid = message["command_uuid"].as_str().unwrap_or_default();
        match message["state"].as_str() {
            Some("started") => self.accepted(state, uuid),
            Some("cancelled") => self.cancelled(state, uuid),
            _ => {}
        }
    }

    /// It will not look at a message that it had not begun with.
    fn cancelled(&self, state: &mut State, uuid: &str) {
        let Some(id) = state.sent.remove(uuid) else {
            return;
        };
        self.tracker.change(|now| now.queued.remove(uuid));
        if self.tracker.state().turn.as_ref() == Some(&id) {
            self.tracker.end(Outcome::Interrupted);
        }
    }

    fn own_turn(&self, state: &mut State) {
        if self.tracker.state().turn.is_none() {
            state.own_turns += 1;
            let _ = self.tracker.begin(&format!("turn-{}", state.own_turns));
        }
    }

    fn streamed(&self, state: &mut State, event: &Value) {
        let place = event["index"].as_u64().unwrap_or_default();
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                self.own_turn(state);
                state.message = event["message"]["id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                state.streamed.insert(state.message.clone());
                state.texts.clear();
            }
            "content_block_start" if event["content_block"]["type"] == "text" => {
                let part = format!("{}:{place}", state.message);
                state.texts.insert(place, part);
            }
            "content_block_delta" if event["delta"]["type"] == "text_delta" => {
                if let (Some(part), Some(text)) =
                    (state.texts.get(&place), event["delta"]["text"].as_str())
                {
                    self.tracker.delta(part, text);
                }
            }
            "content_block_stop" => {
                if let Some(part) = state.texts.remove(&place) {
                    self.tracker.text_done(&part, None);
                }
            }
            _ => {}
        }
    }

    /// Each block of a message once more, whole.
    fn assistant(&self, state: &mut State, message: &Value) {
        // An error in the place of an answer. The turn's result has it too.
        if !message["error"].is_null() {
            return;
        }
        self.own_turn(state);
        let id = message["message"]["id"].as_str().unwrap_or_default();
        let blocks = message["message"]["content"].as_array();
        for (place, block) in blocks.into_iter().flatten().enumerate() {
            match block["type"].as_str() {
                Some("tool_use") => self.tracker.tool_started(
                    block["id"].as_str().unwrap_or_default(),
                    block["name"].as_str().unwrap_or_default(),
                    block["input"].clone(),
                ),
                Some("text") if !state.streamed.contains(id) => {
                    let uuid = message["uuid"].as_str().unwrap_or(id);
                    self.tracker
                        .text_done(&format!("{uuid}:{place}"), block["text"].as_str());
                }
                _ => {}
            }
        }
    }

    fn tool_results(&self, content: &Value) {
        let results = content.as_array().into_iter().flatten();
        for result in results.filter(|block| block["type"] == "tool_result") {
            self.tracker.tool_done(
                result["tool_use_id"].as_str().unwrap_or_default(),
                result["is_error"] != true,
                &plain_text(&result["content"]),
            );
        }
    }

    fn system(&self, message: &Value) {
        match message["subtype"].as_str().unwrap_or_default() {
            "background_tasks_changed" => {
                let tasks = message["tasks"].as_array().into_iter().flatten();
                let ids = tasks.filter_map(|task| task["task_id"].as_str().map(str::to_owned));
                self.tracker.change(|now| now.background = ids.collect());
            }
            "api_retry" => {
                let why = message["error"].as_str().unwrap_or("unknown");
                let attempt = &message["attempt"];
                self.tracker
                    .note(format!("trying again after an error ({why}), {attempt}"));
            }
            "status" if message["status"] == "compacting" => {
                self.tracker.note("shortening the conversation".into());
            }
            "compact_boundary" => self.tracker.compacted(),
            _ => {}
        }
    }

    fn asked(&self, message: &Value) {
        let id = message["request_id"].as_str().unwrap_or_default();
        let request = &message["request"];
        if request["subtype"] != "can_use_tool" {
            let error = format!("{} is not supported", request["subtype"]);
            let refusal = json!({ "subtype": "error", "request_id": id, "error": error });
            self.out
                .send(&json!({ "type": "control_response", "response": refusal }));
            return;
        }
        let tool = request["tool_name"].as_str().unwrap_or_default();
        let input = &request["input"];
        let questions = input["questions"].as_array().filter(|_| tool == ASKS);
        let event = match questions {
            Some(questions) => HarnessEvent::QuestionAsked {
                req: id.into(),
                questions: questions.clone(),
            },
            None => HarnessEvent::ApprovalRequested {
                req: id.into(),
                tool: tool.into(),
                args: input.clone(),
                reason: ["decision_reason", "description"]
                    .iter()
                    .find_map(|key| request[*key].as_str())
                    .map(str::to_owned),
            },
        };
        let ask = Ask {
            id: id.into(),
            input: input.clone(),
            question: questions.is_some(),
        };
        self.tracker.ask(id, ask, event);
    }

    fn answered(&self, state: &mut State, response: &Value) {
        if response["request_id"] == INITIALIZE
            && let Some(ready) = state.ready.take()
        {
            let _ = ready.send(match response["error"].as_str() {
                Some(error) => Err(HarnessError::Start(error.into())),
                None => Ok(()),
            });
        }
    }

    fn result(&self, state: &mut State, result: &Value) {
        let errors = result["errors"].as_array().into_iter().flatten();
        let errors: Vec<_> = errors.filter_map(Value::as_str).collect();
        let why = match errors[..] {
            [] => result["result"].as_str().unwrap_or("unknown error").into(),
            _ => errors.join("\n"),
        };
        if state.ready.is_some() {
            let missing = result["startup_failure_reason"] == "resume_target_not_found";
            state.failure = Some(match missing {
                true => HarnessError::CannotResume(why),
                false => HarnessError::Start(why),
            });
            return;
        }
        // A turn of its own may end just as a message comes in, whose turn is the next.
        let next = self.tracker.state().turn.clone();
        let next = next.is_some_and(|turn| state.sent.contains_key(&message_uuid(&turn)));
        if next && result["origin"].is_object() {
            return;
        }
        let usage = &result["usage"];
        let tokens = |name: &str| usage[name].as_u64().unwrap_or_default();
        let input = tokens("input_tokens")
            + tokens("cache_creation_input_tokens")
            + tokens("cache_read_input_tokens");
        let total = result["total_cost_usd"].as_f64();
        let cost = total
            .zip(state.cost)
            .map(|(total, before)| (total - before).max(0.0));
        state.cost = total.or(state.cost);
        self.tracker.usage(input, tokens("output_tokens"), cost);
        let aborted = result["terminal_reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("aborted"));
        self.tracker.end(match () {
            _ if aborted => Outcome::Interrupted,
            _ if result["is_error"] == true || result["subtype"] != "success" => {
                Outcome::Failed(why)
            }
            _ => Outcome::Completed,
        });
        state.streamed.clear();
    }

    fn exited(&self, code: Option<i32>, said: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(ready) = state.ready.take() {
            let failure = state.failure.take();
            let _ = ready.send(Err(failure.unwrap_or_else(|| {
                HarnessError::Start(match said {
                    "" => format!("it ended with {code:?}"),
                    said => said.into(),
                })
            })));
        }
        drop(state);
        self.tracker.exited(code, said);
    }
}

struct ClaudeSession {
    shared: Arc<Shared>,
    child: Child,
    id: String,
}

impl Session for ClaudeSession {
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
        // Read before the turn begins: one that cannot be read begins none.
        let images = images.iter().map(image_block).collect::<Result<Vec<_>, _>>()?;
        // The next turn belongs to a message that came too late for the last one.
        if !self.shared.tracker.state().queued.is_empty() {
            return Err(HarnessError::Busy);
        }
        self.shared.tracker.begin(message_id)?;
        self.shared.write(message_id, text, &images);
        Ok(())
    }

    /// Stops the turn under way, and begins one with the message.
    fn steer_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        match self.interrupt(REDIRECT_WAIT)? {
            Stopped::Idle => self.send_with(message_id, text, images),
            Stopped::Turn => self.send_with(message_id, &format!("{REDIRECTED}\n\n{text}"), images),
            Stopped::Killed => Err(HarnessError::Exited),
        }
    }

    fn interrupt(&self, deadline: Duration) -> Result<Stopped, HarnessError> {
        let shared = &self.shared;
        shared.tracker.interrupt(&self.child, deadline, || {
            let n = shared.requests.fetch_add(1, Ordering::Relaxed);
            let stop = json!({ "subtype": "interrupt", "cancel_queued": true });
            shared.control(&format!("interrupt-{n}"), stop);
            let background = shared.tracker.state().background.clone();
            for task in background {
                let stop = json!({ "subtype": "stop_task", "task_id": task });
                shared.control(&format!("stop-{n}-{task}"), stop);
            }
        })
    }

    fn decide(&self, req: &str, decision: Decision) -> Result<(), HarnessError> {
        let response = self.shared.tracker.decide(req, |ask| {
            let answer = match decision {
                Decision::Allow if ask.question => {
                    return Err(HarnessError::Invalid("a question needs an answer".into()));
                }
                Decision::Allow => json!({ "behavior": "allow", "updatedInput": ask.input }),
                Decision::Answer(answers) if ask.question => {
                    let mut input = ask.input.clone();
                    input["answers"] = answers.into_iter().map(|(q, a)| (q, picked(a))).collect();
                    json!({ "behavior": "allow", "updatedInput": input })
                }
                Decision::Answer(_) => {
                    return Err(HarnessError::Invalid("this is no question".into()));
                }
                Decision::Deny { reason } => {
                    let reason = reason.unwrap_or_else(|| "The person said no.".into());
                    json!({ "behavior": "deny", "message": reason })
                }
            };
            Ok(json!({ "subtype": "success", "request_id": ask.id, "response": answer }))
        })?;
        self.shared
            .out
            .send(&json!({ "type": "control_response", "response": response }));
        Ok(())
    }

    fn status(&self) -> SessionStatus {
        self.shared.tracker.state().status
    }

    fn handle(&self) -> Option<String> {
        let state = self.shared.state.lock().unwrap();
        (state.begun || state.resumed).then(|| self.id.clone())
    }

    fn pid(&self) -> Option<u32> {
        Some(self.child.pid())
    }

    fn close(&self) -> Result<(), HarnessError> {
        self.shared.out.close();
        // At work it would first finish its turn.
        if self.shared.tracker.state().at_rest() && self.child.wait(GRACE) {
            return Ok(());
        }
        match self.child.stop(GRACE) {
            true => Ok(()),
            false => Err(HarnessError::StillRunning),
        }
    }
}

/// An image as a block of a message, as the Messages API has it.
fn image_block(image: &Image) -> Result<Value, HarnessError> {
    let source = json!({ "type": "base64", "media_type": image.mime, "data": image.encoded()? });
    Ok(json!({ "type": "image", "source": source }))
}

/// It takes several answers to a question as one text.
fn picked(answer: Value) -> Value {
    match answer {
        Value::Array(all) => {
            let all: Vec<_> = all.iter().filter_map(Value::as_str).collect();
            all.join(", ").into()
        }
        answer => answer,
    }
}

/// The UUID a message is sent with, always the same for the same message: claude
/// keeps it in its transcript, where it can be looked for after a crash.
pub fn message_uuid(message_id: &str) -> String {
    // FNV-1a. It only has to tell the messages of one conversation apart.
    let mut hash = 0x6c62272e07bb014262b821756295c58d_u128;
    for byte in message_id.bytes() {
        hash = (hash ^ u128::from(byte)).wrapping_mul(0x0000000001000000000000000000013b);
    }
    uuid(hash, 8)
}

fn random_uuid() -> String {
    use std::hash::{BuildHasher, Hasher, RandomState};
    let random = || u128::from(RandomState::new().build_hasher().finish());
    uuid(random() << 64 | random(), 4)
}

fn uuid(bits: u128, version: u128) -> String {
    let bits = bits & !(0xf << 76) & !(0x3 << 62) | version << 76 | 0x2 << 62;
    let hex = format!("{bits:032x}");
    [
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..],
    ]
    .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_always_has_the_same_uuid() {
        let uuid = message_uuid("m-019b0000000-0123456789abcdef");
        assert_eq!(uuid, message_uuid("m-019b0000000-0123456789abcdef"));
        assert_ne!(uuid, message_uuid("m-019b0000000-0123456789abcdee"));
        let parts: Vec<_> = uuid.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert!(uuid[14..].starts_with('8') && "89ab".contains(&uuid[19..20]));
        assert!(random_uuid()[14..].starts_with('4'));
        assert_ne!(random_uuid(), random_uuid());
    }
}
