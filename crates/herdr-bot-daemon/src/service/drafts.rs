//! Drafts: the operations (see `drafts` for what a draft is).
//!
//! A bot makes drafts, with the `draft` tool, and sees its own. Sending,
//! changing, marking as done and discarding are the person's alone. Sending
//! and discarding can be asked for twice: the second time says `duplicate`
//! and does nothing. A draft that is `unsure` may have gone out, so it is
//! sent again only when the person says `again`.
//!
//! What waits in a channel's outbox is in the same list, and settled by the
//! same operations, which do what `channel.approve` and `channel.reject` do.
//!
//! A draft for a connected app (a mail for Gmail, a message for Slack) is
//! made with `draft` and its `app`, or by the app's own tool for drafts,
//! which the broker turns into a draft here (see `connectors::builtin`).
//! When the person sends it, the daemon calls the app's tool that sends,
//! with the draft as they last changed it, once: the draft is `sending`
//! from before the call, and then `sent`, `failed` when the app refused it
//! or was not reached, or `unsure` when nobody can tell. No bot can make
//! that call: the tool is of grade `send`, and sending is the person's.

use serde_json::{Value, json};

use super::connectors::{Reached, builtin_of, shown};
use super::{Params, Reply, Service, ServiceError, USER};
use crate::audit;
use crate::channels::store::OutState;
use crate::config::BotConfig;
use crate::connectors::builtin::{self, Sender};
use crate::connectors::{Plugin, result};
use crate::core::{BOT_LABEL, TASK_LABEL};
use crate::drafts::{self, Draft, DraftState, Link, NewDraft};
use crate::guard::{self, Risk};
use crate::registry;

const DEFAULT_DRAFTS: usize = 50;

fn conflict(draft: &Draft, what: &str) -> ServiceError {
    ServiceError::new(
        "conflict",
        format!("it is {} and cannot be {what}", draft.state.word()),
    )
}

/// Why a draft should be looked at twice.
fn warning(body: &str, outside: bool) -> Option<String> {
    let mut found = guard::scan(body);
    found.retain(|f| f.risk == Risk::Secret);
    let mut said = Vec::new();
    if !found.is_empty() {
        said.push(format!(
            "it may have a secret in it: {}",
            guard::describe(&found)
        ));
    }
    if outside {
        said.push("it was made after something from outside was read".into());
    }
    (!said.is_empty()).then(|| said.join("; "))
}

/// What the app's tool that sends is called with: what was kept of the
/// draft tool's arguments, and the draft as it is now.
fn sender_arguments(sender: &Sender, draft: &Draft, link: &Link) -> Result<Value, ServiceError> {
    let mut args = link.args.clone();
    let target = draft.target.trim();
    if target.is_empty() {
        let error = format!(
            "the draft does not say where it goes. Say so first: draft edit {} --target <where>",
            draft.id
        );
        return Err(ServiceError::new("invalid", error));
    }
    let target = match sender.target_list {
        true => {
            let all = target.split([',', ';', ' ']);
            json!(all.map(str::trim).filter(|one| !one.is_empty()).collect::<Vec<_>>())
        }
        false => json!(target),
    };
    args.insert(sender.target.into(), target);
    if let Some(title) = sender.title {
        args.insert(title.into(), json!(draft.title));
    }
    args.insert(sender.body.into(), json!(draft.body));
    Ok(Value::Object(args))
}

impl Service {
    /// The bot that asks, if a bot does. A subagent has no drafts.
    fn drafting(&self, params: &Params) -> Result<Option<String>, ServiceError> {
        match self.owner(params)? {
            Some((TASK_LABEL, _)) => Err(ServiceError::new(
                "not_allowed",
                "a subagent has no drafts; say in your report what should be sent",
            )),
            Some((BOT_LABEL, bot)) => Ok(Some(bot)),
            _ => Ok(None),
        }
    }

    /// The draft with this id, wherever it is kept. `true` for one of a channel's outbox.
    fn draft(&self, id: &str) -> Result<(Draft, bool), ServiceError> {
        let store = self.store();
        if let Ok(out) = store.channels.out(id) {
            return Ok((drafts::of_outgoing(out), true));
        }
        Ok((store.drafts.get(id)?.clone(), false))
    }

    /// Prepares something to go out. Nothing is sent: the person does that.
    pub(super) fn draft_create(&self, params: Params) -> Reply {
        params.only(&[
            "bot",
            "kind",
            "app",
            "target",
            "title",
            "body",
            "client_id",
            "caller",
        ])?;
        let own = self.drafting(&params)?;
        let bot = match (params.optional::<String>("bot")?, own) {
            (Some(bot), Some(own)) if bot != own => {
                return Err(ServiceError::new(
                    "not_allowed",
                    format!("{own} can only draft as itself"),
                ));
            }
            (Some(bot), _) | (None, Some(bot)) => Some(bot),
            (None, None) => None,
        };
        if let Some(bot) = &bot {
            registry::load(&self.home, bot)?;
        }
        let body = params.text("body")?;
        let turn = bot.as_ref().and_then(|bot| self.active_turn(bot));
        let kind = params.optional::<String>("kind")?;
        let app = params.optional::<String>("app")?;
        let connector = self.draft_link(bot.as_deref(), app.as_deref(), kind.as_deref())?;
        let kind = match &connector {
            Some(link) => builtin::sender(&link.plugin).map(|sender| sender.kind.to_owned()),
            None => kind,
        };
        let mut store = self.store();
        let outside = bot.as_ref().is_some_and(|bot| store.outside(bot));
        let key = params.optional::<String>("client_id")?;
        let new = NewDraft {
            key: key.map(|key| format!("{}:{key}", bot.as_deref().unwrap_or(USER))),
            kind: kind.unwrap_or_else(|| "message".into()),
            connector,
            target: params.optional("target")?.unwrap_or_default(),
            title: params.optional("title")?.unwrap_or_default(),
            warning: warning(&body, outside),
            body,
            bot,
            turn,
        };
        let (draft, duplicate) = store.drafts.create(new, self.now())?;
        Ok(json!({ "draft": draft, "duplicate": duplicate }))
    }

    /// Drafts and what waits in the channels' outboxes, the oldest first. A bot
    /// gets its own.
    pub(super) fn draft_list(&self, params: Params) -> Reply {
        params.only(&["bot", "kind", "all", "limit", "caller"])?;
        let bot = match self.drafting(&params)? {
            Some(own) => Some(own),
            None => params.optional::<String>("bot")?,
        };
        let kind = params.optional::<String>("kind")?;
        let (all, limit) = (
            params.flag("all")?,
            params.optional("limit")?.unwrap_or(DEFAULT_DRAFTS),
        );
        let store = self.store();
        // Of the outboxes only what the person was or is asked about: an
        // answer that went out by itself was never a draft.
        let asked = store.channels.outgoing().filter(|out| {
            out.reason.is_some() || out.shown || super::channels::for_the_person(out)
        });
        let mut drafts: Vec<Draft> = store
            .drafts
            .all()
            .cloned()
            .chain(asked.map(drafts::of_outgoing))
            .collect();
        drafts.retain(|draft| {
            (all || !draft.state.settled())
                && bot
                    .as_ref()
                    .is_none_or(|bot| draft.bot.as_ref() == Some(bot))
                && kind.as_ref().is_none_or(|kind| *kind == draft.kind)
        });
        drafts.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.id.cmp(&b.id)));
        let more = drafts.len() > limit;
        drafts.truncate(limit);
        Ok(json!({ "drafts": drafts, "more": more }))
    }

    pub(super) fn draft_show(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        let own = self.drafting(&params)?;
        let (draft, _) = self.draft(&params.text("id")?)?;
        if own.is_some() && draft.bot != own {
            return Err(ServiceError::new(
                "not_allowed",
                "a bot sees only its own drafts",
            ));
        }
        Ok(json!({ "draft": draft }))
    }

    /// The person changes a draft that waits for them. Of a channel's, the text.
    pub(super) fn draft_edit(&self, params: Params) -> Reply {
        params.only(&["id", "target", "title", "body", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let target = params.optional::<String>("target")?;
        let title = params.optional::<String>("title")?;
        let body = params.optional::<String>("body")?;
        if target.is_none() && title.is_none() && body.is_none() {
            return Err(ServiceError::new(
                "invalid",
                "say what to change: target, title or body",
            ));
        }
        let (draft, channel) = self.draft(&id)?;
        if draft.state != DraftState::Pending {
            return Err(conflict(&draft, "changed"));
        }
        let mut store = self.store();
        let draft = if channel {
            if target.is_some() || title.is_some() {
                return Err(ServiceError::new(
                    "invalid",
                    "of a draft for a channel only the body can be changed",
                ));
            }
            let body = body.unwrap_or_default();
            crate::store::validate_text(&body)?;
            if body.trim().is_empty() {
                return Err(ServiceError::new("invalid", "a message needs some text"));
            }
            let out = store.channels.change(&id, self.now(), |out| {
                if out.state == OutState::Waiting {
                    out.text = body;
                }
            })?;
            drafts::of_outgoing(&out)
        } else {
            let outside = draft
                .warning
                .as_ref()
                .is_some_and(|warning| warning.contains("from outside"));
            store.drafts.change(&id, self.now(), |draft| {
                if let Some(target) = target {
                    draft.target = target;
                }
                if let Some(title) = title {
                    draft.title = title;
                }
                if let Some(body) = body {
                    draft.warning = warning(&body, outside);
                    draft.body = body;
                }
            })?
        };
        drop(store);
        self.audited(
            audit::PERSON,
            draft.bot.as_deref(),
            "draft",
            format!("{} draft {} changed", draft.kind, draft.id),
            "edited",
        );
        Ok(json!({ "draft": draft }))
    }

    /// The person sends it. Only they can, and twice is once.
    pub(super) fn draft_send(&self, params: Params) -> Reply {
        params.only(&["id", "again", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let again = params.flag("again")?;
        let (draft, channel) = self.draft(&id)?;
        match draft.state {
            DraftState::Sent | DraftState::Sending => {
                return Ok(json!({ "draft": draft, "duplicate": true }));
            }
            DraftState::Discarded => return Err(conflict(&draft, "sent")),
            DraftState::Unsure if !again => {
                let error = "it may have gone out already, and nobody can tell. Look where it was to go; to send it once more all the same, say again (draft send <id> --again)";
                return Err(ServiceError::new("unsure", error));
            }
            DraftState::Pending | DraftState::Failed | DraftState::Unsure => {}
        }
        if let Some(link) = draft.connector.clone().filter(|_| !channel) {
            return self.draft_send_with(draft, &link);
        }
        if !channel {
            let error = format!(
                "nothing here sends a draft of kind {}: no connected app is named for it. Send it yourself, then mark it: draft done {id}",
                draft.kind
            );
            return Err(ServiceError::new("no_backend", error));
        }
        let sent = self.approve_out(&id)?;
        Ok(json!({ "draft": self.draft(&id)?.0, "duplicate": false, "message": sent["message"] }))
    }

    /// The app that sends a draft, if one is named or goes without saying:
    /// `app`, or the one connected app of the bot that sends drafts of `kind`.
    fn draft_link(
        &self,
        bot: Option<&str>,
        app: Option<&str>,
        kind: Option<&str>,
    ) -> Result<Option<Link>, ServiceError> {
        let named = app.map(|app| app.trim().to_lowercase());
        let id = match &named {
            Some(app) => app.as_str(),
            None => match kind.and_then(builtin::sender_of_kind) {
                Some(id) => id,
                None => return Ok(None),
            },
        };
        let plugin = self.plugin(id).ok();
        let sender = plugin
            .as_ref()
            .and_then(|plugin| builtin_of(plugin))
            .and_then(builtin::sender);
        let on = match bot {
            Some(bot) => crate::registry::load(&self.home, bot)?
                .plugins
                .iter()
                .any(|plugin| plugin == id),
            None => true,
        };
        match (plugin, sender, named.is_some()) {
            (Some(plugin), Some(sender), true) if on => Ok(Some(Link {
                plugin: plugin.id().to_owned(),
                tool: sender.send_tool.to_owned(),
                args: Default::default(),
            })),
            // Not said: only where it is plain which app is meant and that it can send.
            (Some(plugin), Some(sender), false) if on && plugin.usable() => Ok(Some(Link {
                plugin: plugin.id().to_owned(),
                tool: sender.send_tool.to_owned(),
                args: Default::default(),
            })),
            (_, _, false) => Ok(None),
            (Some(_), Some(_), true) => Err(ServiceError::new(
                "not_allowed",
                format!("the app {id:?} is not turned on for you. Ask the person with connect_app, or draft it without an app"),
            )),
            _ => Err(ServiceError::new(
                "invalid",
                format!("no app {id:?} sends drafts: gmail sends a mail, slack a Slack message. Leave app out for anything else"),
            )),
        }
    }

    /// A bot called an app's own tool for drafts: the draft is made here,
    /// for the person to send, and the app is asked nothing.
    pub(super) fn connector_draft(
        &self,
        config: &BotConfig,
        plugin: &Plugin,
        sender: &Sender,
        args: &Value,
        turn: Option<String>,
        outside: bool,
    ) -> Reply {
        let name = &plugin.manifest.name;
        let given = args.as_object().cloned().unwrap_or_default();
        let mut carried = serde_json::Map::new();
        for (key, value) in &given {
            let own = key == sender.target || key == sender.body || sender.title == Some(key.as_str());
            if own || value.is_null() {
                continue;
            }
            if sender.refused.contains(&key.as_str()) || !sender.carried.contains(&key.as_str()) {
                let error = format!(
                    "a draft for {name} is what the person reads on a card and sends as it is: plain text in {}, without {key}. Leave {key} out, or say in the text what should be added",
                    sender.body
                );
                return Err(ServiceError::new("invalid", error));
            }
            carried.insert(key.clone(), value.clone());
        }
        let text = |value: &Value| match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Array(all) => {
                let all: Vec<_> = all.iter().filter_map(Value::as_str).map(str::trim).collect();
                all.join(", ")
            }
            _ => String::new(),
        };
        let body = given.get(sender.body).and_then(Value::as_str).unwrap_or_default().to_owned();
        if body.trim().is_empty() {
            let error = format!("a draft needs its text, in {}", sender.body);
            return Err(ServiceError::new("invalid", error));
        }
        let bot = config.id.clone();
        let link = Link {
            plugin: plugin.id().to_owned(),
            tool: sender.send_tool.to_owned(),
            args: carried,
        };
        // The same call again in the same turn is the same draft.
        let call = crate::review::fingerprint(sender.draft_tool, args);
        let new = NewDraft {
            key: Some(format!("{bot}:{}:{call:x}", turn.as_deref().unwrap_or("-"))),
            bot: Some(bot),
            kind: sender.kind.to_owned(),
            target: given.get(sender.target).map(text).unwrap_or_default(),
            title: sender.title.and_then(|title| given.get(title)).map(text).unwrap_or_default(),
            warning: warning(&body, outside),
            body,
            turn,
            connector: Some(link),
        };
        let (draft, duplicate) = self.store().drafts.create(new, self.now())?;
        let said = format!(
            "Drafted as {}, in Nightherd and not in {name}. Nothing was sent: the person sees it in their chat with you, may change it, and sends              it with {name} themselves. Tell them in a line what it is, and go on without waiting for that.",
            draft.id
        );
        Ok(json!({
            "source": "nightherd", "tool": sender.draft_tool, "draft": draft.id, "duplicate": duplicate,
            "content": [{ "type": "text", "text": said }],
        }))
    }

    /// Sends a draft with the app it names: one call of the app's tool
    /// that sends. Only for the person, who was checked before.
    fn draft_send_with(&self, draft: Draft, link: &Link) -> Reply {
        let id = draft.id.clone();
        let stays = "nothing was sent and the draft stays as it is";
        let plugin = self.plugin(&link.plugin).ok();
        let sender = plugin
            .as_ref()
            .and_then(|plugin| builtin_of(plugin))
            .and_then(builtin::sender);
        let (Some(plugin), Some(sender)) = (plugin, sender) else {
            let error = format!(
                "the app {:?} that was to send it is not there any more, so {stays}. Send it yourself and mark it (draft done {id}), or discard it",
                link.plugin
            );
            return Err(ServiceError::new("not_connected", error));
        };
        let name = plugin.manifest.name.clone();
        if !plugin.status.connected {
            let error = format!(
                "{name} is not connected, so {stays}. Connect it (connector connect {}) and send the draft again",
                plugin.id()
            );
            return Err(ServiceError::new("not_connected", error));
        }
        if plugin.needs_signin() {
            let error = format!(
                "{name} has to be signed in to again, so {stays}. Sign in (connector connect {}) and send the draft again",
                plugin.id()
            );
            return Err(ServiceError::new("needs_signin", error));
        }
        // From here on it is on its way: whoever asks meanwhile, or again, sends nothing.
        let draft = {
            let mut store = self.store();
            let now = store.drafts.get(&id)?.clone();
            match now.state {
                DraftState::Sent | DraftState::Sending => {
                    return Ok(json!({ "draft": now, "duplicate": true }));
                }
                DraftState::Discarded => return Err(conflict(&now, "sent")),
                DraftState::Pending | DraftState::Failed | DraftState::Unsure => {}
            }
            let args = sender_arguments(&sender, &now, link)?;
            let draft = store.drafts.change(&id, self.now(), |draft| {
                draft.state = DraftState::Sending;
                draft.outcome = None;
            })?;
            (draft, args)
        };
        let (draft, args) = draft;
        let called = self.connector_call_server(&plugin, sender.send_tool, &args, true);
        let (state, outcome, error) = match called {
            Ok(answer) => {
                let answer = result::clean(plugin.id(), sender.send_tool, &answer);
                match answer["is_error"] == true {
                    false => (DraftState::Sent, format!("sent with {name}"), None),
                    true => {
                        let said = answer["content"][0]["text"].as_str().unwrap_or("no reason given");
                        let said: String = shown(said).chars().take(300).collect();
                        (DraftState::Failed, format!("{name} did not send it: {said}"), Some("send_failed"))
                    }
                }
            }
            Err(Reached::No(e)) => (DraftState::Failed, format!("not sent: {}", shown(&e.message)), Some("send_failed")),
            Err(Reached::Maybe(e)) => {
                let why = shown(&format!("{name} may or may not have sent it ({e})"));
                (DraftState::Unsure, why, Some("unsure"))
            }
        };
        let draft = self.store().drafts.change(&draft.id, self.now(), |draft| {
            draft.state = state;
            draft.outcome = Some(outcome.clone());
        })?;
        self.audited(
            audit::PERSON,
            draft.bot.as_deref(),
            "draft",
            format!("{} with {}", self.draft_line(&draft), plugin.id()),
            state.word(),
        );
        match error {
            None => Ok(json!({ "draft": draft, "duplicate": false })),
            Some("unsure") => Err(ServiceError::new(
                "unsure",
                format!("{outcome}. Look in {name} before you send it once more (draft send {id} --again)"),
            )),
            Some(code) => Err(ServiceError::new(code, format!("{outcome}. The draft is kept; send it again when that is put right"))),
        }
    }

    /// The person sent it themselves, where nothing here could.
    pub(super) fn draft_done(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let (draft, channel) = self.draft(&id)?;
        if channel {
            return Err(ServiceError::new(
                "invalid",
                "a draft for a channel is sent from here: draft send",
            ));
        }
        match draft.state {
            DraftState::Sent => return Ok(json!({ "draft": draft, "duplicate": true })),
            DraftState::Discarded | DraftState::Sending => {
                return Err(conflict(&draft, "marked as sent"));
            }
            DraftState::Pending | DraftState::Failed | DraftState::Unsure => {}
        }
        let draft = self.store().drafts.change(&id, self.now(), |draft| {
            draft.state = DraftState::Sent;
            draft.outcome = Some("sent by the person, outside Nightherd".into());
        })?;
        self.audited(
            audit::PERSON,
            draft.bot.as_deref(),
            "draft",
            self.draft_line(&draft),
            "marked_sent",
        );
        Ok(json!({ "draft": draft, "duplicate": false }))
    }

    /// The person does not want it sent. Twice is once.
    pub(super) fn draft_discard(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let (draft, channel) = self.draft(&id)?;
        if draft.state == DraftState::Discarded {
            return Ok(json!({ "draft": draft, "duplicate": true }));
        }
        if channel {
            let rejected = self.reject_out(&id)?;
            return Ok(
                json!({ "draft": self.draft(&id)?.0, "duplicate": false, "message": rejected["message"] }),
            );
        }
        if draft.state == DraftState::Sent {
            return Err(conflict(&draft, "discarded"));
        }
        let draft = self.store().drafts.change(&id, self.now(), |draft| {
            draft.state = DraftState::Discarded;
            draft.outcome = Some("discarded by the person".into());
        })?;
        self.audited(
            audit::PERSON,
            draft.bot.as_deref(),
            "draft",
            self.draft_line(&draft),
            "discarded",
        );
        Ok(json!({ "draft": draft, "duplicate": false }))
    }

    /// A draft in a line of the record: what it is and where it goes, never what it says.
    pub(super) fn draft_line(&self, draft: &Draft) -> String {
        let to = if draft.target.is_empty() {
            String::new()
        } else {
            format!(" to {}", draft.target)
        };
        format!("{} draft {}{to}", draft.kind, draft.id)
    }

    /// For `overview`: drafts the person has to look at. Those of channels
    /// are there already, as `outgoing`.
    pub(super) fn drafts_waiting(&self, store: &crate::store::Store) -> Vec<Value> {
        let waiting = store.drafts.all().filter(|draft| draft.state.waits());
        let waiting = waiting.map(|draft| {
            json!({
                "kind": "draft", "id": draft.id, "bot": draft.bot, "title": draft.title, "text": crate::store::preview(&draft.body),
                "draft_kind": draft.kind, "target": draft.target, "state": draft.state, "at": draft.created,
            })
        });
        waiting.collect()
    }
}
