//! Any agent that speaks the Agent Client Protocol, version 1: JSON-RPC over its
//! standard streams.
//!
//! What such an agent can do it says when it starts. It has no word for "add this
//! to what you are doing", so a message to one at work stops it and begins a turn.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::child::{Child, GRACE, command, outbox};
use super::rpc::{Incoming, Rpc, RpcError, key};
use super::tracker::Tracker;
use super::*;
use crate::config::Autonomy;

const VERSION: u64 = 1;
const AUTH_REQUIRED: i64 = -32000;

pub struct AcpAdapter {
    /// Ways to sign in that need nobody, such as with a token that is already
    /// there. The first one that the agent offers is used.
    pub sign_in: Vec<String>,
}

impl HarnessAdapter for AcpAdapter {
    fn capabilities(&self) -> Capabilities {
        capabilities(&json!({ "loadSession": true, "promptCapabilities": { "image": true } }))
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

        let rpc = &shared.rpc;
        let hello = json!({
            "protocolVersion": VERSION,
            // With `compaction` it says when it made the conversation shorter.
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false,
                "session": { "compaction": {} },
            },
            "clientInfo": { "name": "nightherd", "title": "Nightherd", "version": crate::VERSION },
        });
        let agent = rpc.call("initialize", hello, START_WAIT)?;
        if agent["protocolVersion"] != VERSION {
            return Err(HarnessError::Start(format!(
                "it speaks version {} of ACP, not {VERSION}",
                agent["protocolVersion"]
            )));
        }
        let can = &agent["agentCapabilities"];
        self.authenticate(rpc, &agent)?;
        let session = open_session(&shared, spec, can)?;
        let id = match &spec.resume {
            Some(id) => id.clone(),
            None => session["sessionId"].as_str().unwrap_or_default().to_owned(),
        };
        if id.is_empty() {
            return Err(HarnessError::Start("it opened no session".into()));
        }
        {
            let mut state = shared.state.lock().unwrap();
            state.session = id.clone();
            state.begun = spec.resume.is_some();
            state.servers = spec.mcp.iter().map(|server| server.name.clone()).collect();
            // One that is resumed has it already.
            let prompt = spec.prompt.as_ref().filter(|_| spec.resume.is_none());
            state.prompt = prompt.map(|prompt| prompt.text.clone());
        }
        if let Some(model) = &spec.model {
            choose_model(&shared, &id, &session, model)?;
        }
        if let Some((method, params)) = autonomy_request(&session, spec.autonomy) {
            let mut params = params;
            params["sessionId"] = json!(id);
            rpc.call(method, params, START_WAIT)?;
        }
        Ok(Box::new(AcpSession {
            capabilities: capabilities(can),
            shared,
            child,
        }))
    }
}

impl AcpAdapter {
    fn authenticate(&self, rpc: &Rpc, agent: &Value) -> Result<(), HarnessError> {
        let offered = agent["authMethods"].as_array().cloned().unwrap_or_default();
        let fitting = self
            .sign_in
            .iter()
            .filter(|id| offered.iter().any(|method| method["id"] == **id));
        let mut failed = None;
        for method in fitting {
            // Without `headless` one could open a browser.
            let params = json!({ "methodId": method, "_meta": { "headless": true } });
            match rpc.call("authenticate", params, START_WAIT) {
                Ok(_) => return Ok(()),
                Err(error) => failed = Some(error.message),
            }
        }
        match failed {
            None => Ok(()),
            Some(why) => Err(HarnessError::Start(sign_in_first(&why))),
        }
    }
}

/// `can` is what the agent says of itself.
fn capabilities(can: &Value) -> Capabilities {
    Capabilities {
        streaming: true,
        tool_events: true,
        images: match can["promptCapabilities"]["image"] == true {
            true => ImageInput::Inline,
            false => ImageInput::FilePath,
        },
        steer: Steer::InterruptAndRedirect,
        approvals: Approvals::Inline,
        resume: match resumes(can) || can["loadSession"] == true {
            true => Resume::Native,
            false => Resume::Summary,
        },
        tools: ToolAccess::Mcp,
        status: StatusSource::Reported,
        // Only the first sign of work says that a message arrived.
        input_ack: false,
    }
}

fn resumes(can: &Value) -> bool {
    can["sessionCapabilities"]["resume"].is_object()
}

fn open_session(shared: &Shared, spec: &SessionSpec, can: &Value) -> Result<Value, HarnessError> {
    let servers: Vec<_> = spec.mcp.iter().map(mcp_server).collect();
    let mut params = json!({ "cwd": spec.cwd, "mcpServers": servers });
    let Some(id) = &spec.resume else {
        return shared
            .rpc
            .call("session/new", params, START_WAIT)
            .map_err(refused);
    };
    let method = match () {
        _ if resumes(can) => "session/resume",
        _ if can["loadSession"] == true => "session/load",
        _ => return Err(HarnessError::CannotResume("the agent has no way to".into())),
    };
    params["sessionId"] = json!(id);
    // Loading repeats the whole conversation, which is in the chat already. No
    // session is known yet, so none of that is listened to.
    shared
        .rpc
        .call(method, params, START_WAIT)
        .map_err(|e| match e.code {
            AUTH_REQUIRED => refused(e),
            _ => HarnessError::CannotResume(e.message),
        })
}

fn refused(error: RpcError) -> HarnessError {
    HarnessError::Start(refused_text(error))
}

fn mcp_server(server: &McpServer) -> Value {
    let env: Vec<_> = server
        .env
        .iter()
        .map(|(name, value)| json!({ "name": name, "value": value }))
        .collect();
    json!({ "name": server.name, "command": server.command, "args": server.args, "env": env })
}

/// The setting of a session for `category`, and the values it can have.
fn setting<'a>(session: &'a Value, category: &str) -> Option<(&'a Value, Vec<&'a Value>)> {
    let options = session["configOptions"].as_array()?;
    let option = options
        .iter()
        .find(|option| option["category"] == category && option["type"] == "select")?;
    let mut values = Vec::new();
    // They may be in groups.
    for value in option["options"].as_array().into_iter().flatten() {
        match value["options"].as_array() {
            Some(group) => values.extend(group),
            None => values.push(value),
        }
    }
    Some((&option["id"], values))
}

fn choose_model(
    shared: &Shared,
    id: &str,
    session: &Value,
    model: &str,
) -> Result<(), HarnessError> {
    let Some((config, values)) = setting(session, "model") else {
        shared.tracker.note(format!(
            "the agent has no choice of models, so {model:?} is not used"
        ));
        return Ok(());
    };
    let value = values
        .iter()
        .find(|value| value["value"] == model || value["name"] == model);
    let Some(value) = value else {
        return Err(HarnessError::Invalid(format!(
            "the agent has no model {model:?}"
        )));
    };
    let params = json!({ "sessionId": id, "configId": config, "value": value["value"] });
    shared
        .rpc
        .call("session/set_config_option", params, START_WAIT)?;
    Ok(())
}

/// How to have it ask less, if it has a mode for that. Otherwise it asks as it does
/// by itself. A mode that approves everything is never chosen.
fn autonomy_request(session: &Value, autonomy: Autonomy) -> Option<(&'static str, Value)> {
    let wanted: &[&str] = match autonomy {
        // Balanced: it asks as it does by itself, and the daemon's review answers.
        Autonomy::Ask | Autonomy::Balanced => return None,
        Autonomy::Edits => &["acceptedits", "autoedit"],
        Autonomy::Auto => &["auto"],
    };
    let fits = |id: &Value| {
        let id = id.as_str().unwrap_or_default().to_ascii_lowercase();
        // `auto-edit`, `auto_edit` and `autoEdit` are the same; some ids are URLs.
        let word = id.rsplit(['#', '/']).next().unwrap_or_default();
        wanted.contains(&word.replace(['-', '_'], "").as_str())
    };
    if let Some((config, values)) = setting(session, "mode") {
        let value = values.iter().find(|value| fits(&value["value"]))?;
        let params = json!({ "configId": config, "value": value["value"] });
        return Some(("session/set_config_option", params));
    }
    let modes = session["modes"]["availableModes"].as_array()?;
    let mode = modes.iter().find(|mode| fits(&mode["id"]))?;
    Some(("session/set_mode", json!({ "modeId": mode["id"] })))
}

/// A request for permission, and what can be answered.
struct Ask {
    id: Value,
    options: Value,
}

struct Shared {
    tracker: Tracker<Ask>,
    rpc: Rpc,
    /// Held before the tracker's state, never after it.
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Empty until it is open.
    session: String,
    /// What the agent has yet to be told of itself.
    prompt: Option<String>,
    /// Whether anything was said yet: only then there is something to resume.
    begun: bool,
    /// The message that nothing was heard of since.
    unheard: Option<String>,
    /// Counts the parts of text, for agents that give them no ids.
    parts: u64,
    /// The one being written.
    part: String,
    /// Tools it announced and has not used yet: more about them may follow.
    announced: HashMap<String, Value>,
    /// The names of the MCP servers it was given.
    servers: Vec<String>,
}

impl Shared {
    fn receive(&self, message: Value) {
        match self.rpc.receive(message) {
            Some(Incoming::Notification { method, params }) if method == "session/update" => {
                let mut state = self.state.lock().unwrap();
                if !state.session.is_empty() && params["sessionId"] == state.session {
                    self.update(&mut state, &params["update"]);
                }
            }
            Some(Incoming::Request { id, method, params })
                if method == "session/request_permission" =>
            {
                self.asked(id, &params);
            }
            Some(Incoming::Request { id, method, .. }) => self.rpc.refuse(&id, &method),
            _ => {}
        }
    }

    /// The agent did something with the last message, so it has it.
    fn heard(&self, state: &mut State) {
        if let Some(message) = state.unheard.take() {
            state.begun = true;
            state.prompt = None;
            self.tracker.accepted(&message);
        }
    }

    fn update(&self, state: &mut State, update: &Value) {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                self.heard(state);
                let id = update["messageId"].as_str();
                if state.part.is_empty() || id.is_some_and(|id| id != state.part) {
                    self.text_done(state);
                    state.parts += 1;
                    state.part = match id {
                        Some(id) => id.into(),
                        None => format!("part-{}", state.parts),
                    };
                }
                if let Some(text) = update["content"]["text"].as_str() {
                    self.tracker.delta(&state.part, text);
                }
            }
            "agent_thought_chunk" | "plan" => self.heard(state),
            "tool_call" => {
                self.heard(state);
                self.text_done(state);
                let id = update["toolCallId"].as_str().unwrap_or_default();
                state.announced.insert(id.into(), update.clone());
                if !matches!(update["status"].as_str(), None | Some("pending")) {
                    self.tool_update(state, update);
                }
            }
            "tool_call_update" => self.tool_update(state, update),
            "compaction_update" if update["status"] == "completed" => self.tracker.compacted(),
            _ => {}
        }
    }

    fn text_done(&self, state: &mut State) {
        state.part.clear();
        self.tracker.all_text_done();
    }

    /// Says that a tool is used, with all that is known of it by now.
    fn tool_started(&self, state: &mut State, update: &Value) {
        let id = update["toolCallId"].as_str().unwrap_or_default();
        let Some(mut call) = state.announced.remove(id) else {
            return;
        };
        for key in ["name", "title", "kind", "rawInput"] {
            if !update[key].is_null() {
                call[key] = update[key].clone();
            }
        }
        self.tracker
            .tool_started(id, &tool_name(&call), args(&call));
    }

    fn tool_update(&self, state: &mut State, update: &Value) {
        self.tool_started(state, update);
        let status = update["status"].as_str().unwrap_or_default();
        if !["completed", "failed"].contains(&status) {
            return;
        }
        let blocks = update["content"].as_array().into_iter().flatten();
        let texts = blocks.filter_map(|block| block["content"]["text"].as_str());
        let mut output = texts.collect::<Vec<_>>().join("\n");
        if output.is_empty() {
            output = match &update["rawOutput"] {
                Value::Null => String::new(),
                Value::String(text) => text.clone(),
                raw => raw["output"]
                    .as_str()
                    .map_or_else(|| raw.to_string(), str::to_owned),
            };
        }
        let id = update["toolCallId"].as_str().unwrap_or_default();
        self.tracker.tool_done(id, status == "completed", &output);
    }

    fn asked(&self, id: Value, params: &Value) {
        let mut state = self.state.lock().unwrap();
        self.heard(&mut state);
        // What it said of the call before, and what it says now.
        let asked = &params["toolCall"];
        let id_of_call = asked["toolCallId"].as_str().unwrap_or_default();
        let mut call = state.announced.get(id_of_call).cloned().unwrap_or_else(|| json!({}));
        for key in ["toolCallId", "name", "title", "kind", "rawInput"] {
            if !asked[key].is_null() {
                call[key] = asked[key].clone();
            }
        }
        let call = &call;
        self.tool_started(&mut state, asked);
        // Too late: the turn it belongs to was stopped.
        if self.tracker.state().turn.is_none() {
            self.rpc.answer(&id, cancelled());
            return;
        }
        let req = key(&id);
        let event = HarnessEvent::ApprovalRequested {
            req: req.clone(),
            tool: mcp_tool(call, &state.servers).unwrap_or_else(|| tool_name(call)),
            args: args(call),
            reason: call["title"].as_str().map(str::to_owned),
        };
        let options = params["options"].clone();
        self.tracker.ask(&req, Ask { id, options }, event);
    }

    fn turn_ended(&self, answer: Result<Value, RpcError>) {
        let mut state = self.state.lock().unwrap();
        if answer.is_ok() {
            self.heard(&mut state);
        }
        state.unheard = None;
        state.part.clear();
        state.announced.clear();
        let outcome = match answer {
            Err(error) => Outcome::Failed(refused_text(error)),
            Ok(result) => {
                let tokens = |name: &str| result["usage"][name].as_u64().unwrap_or_default();
                let (input, output) = (tokens("inputTokens"), tokens("outputTokens"));
                if input + output > 0 {
                    self.tracker.usage(input, output, None);
                }
                match result["stopReason"].as_str().unwrap_or_default() {
                    "end_turn" => Outcome::Completed,
                    "cancelled" => Outcome::Interrupted,
                    "refusal" => Outcome::Failed("the agent refused to go on".into()),
                    "max_tokens" => Outcome::Failed("the answer became too long".into()),
                    "max_turn_requests" => {
                        Outcome::Failed("the turn took more steps than allowed".into())
                    }
                    other => Outcome::Failed(format!("the turn ended with {other:?}")),
                }
            }
        };
        self.tracker.end(outcome);
    }
}

fn refused_text(error: RpcError) -> String {
    match error.code {
        AUTH_REQUIRED => sign_in_first(&error.message),
        _ => error.message,
    }
}

fn sign_in_first(why: &str) -> String {
    format!("sign in to it in a terminal first ({why})")
}

fn cancelled() -> Value {
    json!({ "outcome": { "outcome": "cancelled" } })
}

/// The kind of a tool says more than its title, which is often what it is given.
fn tool_name(call: &Value) -> String {
    let name = ["name", "kind", "title"]
        .iter()
        .find_map(|key| call[*key].as_str());
    name.unwrap_or("tool").into()
}

/// A tool of an MCP server that the session was given, under the name that
/// claude and codex have for it: `mcp__<server>__<tool>`. ACP has no field for
/// it, and each agent writes it its own way into the name or the title. Only
/// those ways count that leave nothing over, and only for a call that is not
/// one of the agent's own kinds, such as running a command.
fn mcp_tool(call: &Value, servers: &[String]) -> Option<String> {
    let own_kind = call["kind"].as_str().is_some_and(|kind| kind != "other");
    if own_kind {
        return None;
    }
    let names = ["name", "title"].into_iter().filter_map(|key| call[key].as_str());
    names
        .flat_map(|name| servers.iter().map(move |server| (name.trim(), server)))
        .find_map(|(name, server)| {
            let tool = name
                .strip_prefix(&format!("mcp__{server}__"))
                .or_else(|| ["__", "_", ".", "/", ":"].iter().find_map(|between| name.strip_prefix(&format!("{server}{between}"))))
                .or_else(|| name.strip_suffix(&format!(" ({server} MCP Server)")))
                .or_else(|| name.strip_suffix(&format!(" ({server})")))?;
            let tool = tool.trim_start();
            let plain = !tool.is_empty() && tool.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            plain.then(|| format!("mcp__{server}__{tool}"))
        })
}

fn args(call: &Value) -> Value {
    match &call["rawInput"] {
        Value::Null => json!({ "title": call["title"] }),
        input => input.clone(),
    }
}

struct AcpSession {
    capabilities: Capabilities,
    shared: Arc<Shared>,
    child: Child,
}

impl Session for AcpSession {
    fn capabilities(&self) -> Capabilities {
        self.capabilities.clone()
    }

    fn send(&self, message_id: &str, text: &str) -> Result<(), HarnessError> {
        self.send_with(message_id, text, &[])
    }

    fn steer(&self, message_id: &str, text: &str) -> Result<(), HarnessError> {
        self.steer_with(message_id, text, &[])
    }

    fn send_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        // Only an agent that said so takes `image` blocks.
        if !images.is_empty() && self.capabilities.images != ImageInput::Inline {
            return Err(takes_no_images());
        }
        let images = images.iter().map(|image| {
            Ok(json!({ "type": "image", "mimeType": image.mime, "data": image.encoded()? }))
        });
        let images = images.collect::<Result<Vec<_>, HarnessError>>()?;
        let mut state = self.shared.state.lock().unwrap();
        self.shared.tracker.begin(message_id)?;
        state.unheard = Some(message_id.into());
        let block = |text: &str| json!({ "type": "text", "text": text });
        let mut prompt: Vec<_> = state.prompt.iter().map(|prompt| block(prompt)).collect();
        prompt.extend(images);
        prompt.push(block(text));
        let params = json!({ "sessionId": state.session, "prompt": prompt });
        drop(state);
        let shared = self.shared.clone();
        self.shared
            .rpc
            .request("session/prompt", params, move |answer| {
                shared.turn_ended(answer)
            });
        Ok(())
    }

    fn steer_with(&self, message_id: &str, text: &str, images: &[Image]) -> Result<(), HarnessError> {
        match self.interrupt(REDIRECT_WAIT)? {
            Stopped::Idle => self.send_with(message_id, text, images),
            Stopped::Turn => self.send_with(message_id, &format!("{REDIRECTED}\n\n{text}"), images),
            Stopped::Killed => Err(HarnessError::Exited),
        }
    }

    fn interrupt(&self, deadline: Duration) -> Result<Stopped, HarnessError> {
        let shared = &self.shared;
        let session = shared.state.lock().unwrap().session.clone();
        shared.tracker.interrupt(&self.child, deadline, || {
            shared
                .rpc
                .notify("session/cancel", json!({ "sessionId": session }));
            // The protocol wants these answered, too.
            for ask in shared.tracker.take_waiting() {
                shared.rpc.answer(&ask.id, cancelled());
            }
        })
    }

    fn decide(&self, req: &str, decision: Decision) -> Result<(), HarnessError> {
        let (id, outcome) = self.shared.tracker.decide(req, |ask| {
            let option = |kind: &str| {
                let options = ask.options.as_array().into_iter().flatten();
                let mut fitting = options.filter(|option| option["kind"] == kind);
                fitting.next().map(|option| option["optionId"].clone())
            };
            let picked = match decision {
                // One that holds for more than this request is not what the person said.
                Decision::Allow => Some(option("allow_once").ok_or_else(|| {
                    HarnessError::Invalid("the agent cannot be allowed this just once".into())
                })?),
                Decision::Deny { .. } => option("reject_once"),
                Decision::Answer(_) => {
                    return Err(HarnessError::Invalid("this is no question".into()));
                }
            };
            let outcome = match picked {
                Some(id) => json!({ "outcome": { "outcome": "selected", "optionId": id } }),
                None => cancelled(),
            };
            Ok((ask.id.clone(), outcome))
        })?;
        self.shared.rpc.answer(&id, outcome);
        Ok(())
    }

    fn status(&self) -> SessionStatus {
        self.shared.tracker.state().status
    }

    fn handle(&self) -> Option<String> {
        let state = self.shared.state.lock().unwrap();
        state.begun.then(|| state.session.clone())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn less_asking_needs_a_mode_for_it() {
        let modes = |ids: &[&str]| {
            let modes: Vec<_> = ids.iter().map(|id| json!({ "id": id })).collect();
            json!({ "modes": { "availableModes": modes } })
        };
        let gemini = modes(&["default", "autoEdit", "yolo", "plan"]);
        let chosen = |session, autonomy| {
            autonomy_request(session, autonomy).map(|(_, params)| params["modeId"].clone())
        };
        assert_eq!(chosen(&gemini, Autonomy::Ask), None);
        assert_eq!(chosen(&gemini, Autonomy::Edits), Some(json!("autoEdit")));
        assert_eq!(chosen(&gemini, Autonomy::Auto), None);
        let bypassing = modes(&["bypassPermissions", "agent"]);
        assert_eq!(chosen(&bypassing, Autonomy::Edits), None);
        let config = json!({ "configOptions": [
            { "id": "how", "category": "mode", "type": "select", "options": [
                { "group": "g", "options": [{ "value": "accept-edits", "name": "Edits" }] },
            ] },
        ] });
        let (method, params) = autonomy_request(&config, Autonomy::Edits).unwrap();
        assert_eq!(method, "session/set_config_option");
        assert_eq!(
            params,
            json!({ "configId": "how", "value": "accept-edits" })
        );
    }

    #[test]
    fn a_tool_of_the_daemon_is_known_by_each_agents_name_for_it() {
        let servers = ["herdr".to_owned()];
        let named = |call: Value| mcp_tool(&call, &servers);
        let own = Some("mcp__herdr__read_skill".to_owned());
        for name in ["mcp__herdr__read_skill", "herdr_read_skill", "herdr__read_skill", "herdr.read_skill", "herdr/read_skill", "herdr: read_skill"] {
            assert_eq!(named(json!({ "name": name })), own, "{name}");
            assert_eq!(named(json!({ "title": name, "kind": "other" })), own, "{name}");
        }
        assert_eq!(named(json!({ "title": "read_skill (herdr MCP Server)" })), own);
        // A command is no tool of the daemon's, whatever it is called.
        assert_eq!(named(json!({ "title": "herdr_read_skill", "kind": "execute" })), None);
        for other in ["herdr_read_skill --force", "read_skill", "x_herdr_read_skill", "herdr_", "other_read_skill"] {
            assert_eq!(named(json!({ "title": other })), None, "{other}");
        }
    }
}
