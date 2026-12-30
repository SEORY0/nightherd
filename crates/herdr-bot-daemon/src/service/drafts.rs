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
//! While it is on its way the draft is nobody's to change, mark or discard,
//! and how the send ended is kept only if the draft is still on its way.
//!
//! What the app's draft tool was given beside the target, the title and the
//! text (a mail's cc and bcc, the message it answers; a Slack message's
//! thread) is kept with the draft and sent along. All of it is on the card
//! (`with` in the entry), and the person can take any of it out.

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

/// What the app's tool that sends is called with: the draft as it is now,
/// and what it still carries of the draft tool's arguments. Both are read
/// from the one `draft`, so that what the person took out a moment ago
/// (`draft edit --without cc`) is not sent all the same.
fn sender_arguments(sender: &Sender, draft: &Draft) -> Result<Value, ServiceError> {
    let Some(link) = &draft.connector else {
        let error = format!(
            "the draft does not name a connected app any more, so nothing was sent. Send it yourself and mark it (draft done {}), or discard it",
            draft.id
        );
        return Err(ServiceError::new("no_backend", error));
    };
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
            let all = recipients(target).map_err(|why| {
                let error = format!(
                    "{why}, so nothing was sent. Put it right first: draft edit {} --target <to>",
                    draft.id
                );
                ServiceError::new("invalid", error)
            })?;
            json!(all)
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

/// The recipients of a mail, out of the line that names them: one for each
/// part between commas or semicolons, as it is written, name and all
/// (`Jane Doe <jane@example.com>`). A comma inside quotes or angle brackets
/// is part of a name or an address. Says why when a part has no address.
fn recipients(line: &str) -> Result<Vec<String>, String> {
    let all = parted(line)?;
    let all: Vec<String> = all.iter().map(|one| one.trim().to_owned()).filter(|one| !one.is_empty()).collect();
    if all.is_empty() {
        return Err("the draft names no recipient".into());
    }
    match all.iter().find(|one| !has_address(one)) {
        None => Ok(all),
        Some(one) => Err(format!(
            "{one:?} has no mail address in it. A recipient is an address (jane@example.com) or a name with the address in angle brackets (Jane Doe <jane@example.com>), with commas between recipients"
        )),
    }
}

/// A line cut at the commas and semicolons that are not inside quotes or
/// angle brackets, each part as it is written. Says why when a quote or a
/// bracket is left open.
fn parted(line: &str) -> Result<Vec<String>, String> {
    let (mut all, mut one) = (Vec::new(), String::new());
    let (mut quoted, mut angle, mut escaped) = (false, false, false);
    for c in line.chars() {
        if matches!(c, ',' | ';') && !quoted && !angle {
            all.push(std::mem::take(&mut one));
            continue;
        }
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' if !angle => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            _ => {}
        }
        one.push(c);
    }
    if quoted || angle {
        let what = if quoted { "a quote" } else { "an angle bracket" };
        return Err(format!("{:?} has {what} that is not closed", one.trim()));
    }
    all.push(one);
    Ok(all)
}

/// Whether one recipient says where the mail goes: a bare address, or a
/// name followed by the address in angle brackets.
fn has_address(one: &str) -> bool {
    let address = |text: &str| {
        let plain = |part: &str| !part.is_empty() && !part.contains(|c: char| c.is_whitespace() || c.is_control() || "<>\"@".contains(c));
        text.split_once('@').is_some_and(|(name, host)| plain(name) && plain(host))
    };
    // The bracket that opens the address is the last one outside quotes.
    let (mut quoted, mut escaped) = (false, false);
    let mut opens = None;
    for (at, c) in one.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '<' if !quoted => opens = Some(at),
            _ => {}
        }
    }
    match opens {
        Some(at) => one[at + 1..].strip_suffix('>').is_some_and(address),
        None => address(one),
    }
}

/// One recipient of a list, so that the line of them reads back as the
/// same list: a name that would be cut in two as it is written (a comma or
/// a semicolon outside quotes, or a quote left open) is put in quotes, and
/// the quotes it has itself are escaped (`"Doe, Jane \"JD\"" <jane@example.com>`).
fn listed(one: &str) -> String {
    let one = one.trim();
    let Some(at) = one.rfind('<') else {
        return one.to_owned();
    };
    let name = one[..at].trim();
    if parted(name).is_ok_and(|parts| parts.len() == 1) {
        return one.to_owned();
    }
    let mut quoted = String::with_capacity(name.len() + 2);
    for c in name.chars() {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    format!("\"{quoted}\" {}", &one[at..])
}

/// Whether a card can show what goes with a draft: a word, a number, yes
/// or no, or a list of words.
fn showable(value: &Value) -> bool {
    match value {
        Value::String(_) | Value::Bool(_) | Value::Number(_) => true,
        Value::Array(all) => all.iter().all(Value::is_string),
        _ => false,
    }
}

/// What goes with a draft beside its target, title and text is at most this long, all of it.
const MAX_CARRIED_BYTES: usize = 4 * 1024;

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
        params.only(&["id", "target", "title", "body", "without", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let target = params.optional::<String>("target")?;
        let title = params.optional::<String>("title")?;
        let body = params.optional::<String>("body")?;
        // What goes with it beside those (a mail's cc, a message's thread), to be taken out.
        let without = params.optional::<Vec<String>>("without")?.unwrap_or_default();
        if target.is_none() && title.is_none() && body.is_none() && without.is_empty() {
            return Err(ServiceError::new(
                "invalid",
                "say what to change: target, title or body, or what to take out (without)",
            ));
        }
        let (draft, channel) = self.draft(&id)?;
        if draft.state != DraftState::Pending {
            return Err(conflict(&draft, "changed"));
        }
        let mut store = self.store();
        let draft = if channel {
            if target.is_some() || title.is_some() || !without.is_empty() {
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
            // As it is now, with the store held: one that began to go out meanwhile stays as it goes.
            let now = store.drafts.get(&id)?;
            if now.state != DraftState::Pending {
                return Err(conflict(now, "changed"));
            }
            let carried = now.connector.as_ref().map(|link| &link.args);
            if let Some(name) = without.iter().find(|name| !carried.is_some_and(|args| args.contains_key(*name))) {
                let has: Vec<&str> = carried.into_iter().flat_map(|args| args.keys()).map(String::as_str).collect();
                let has = match has.is_empty() {
                    true => "nothing goes with it beside its target, title and text".to_owned(),
                    false => format!("what goes with it: {}", has.join(", ")),
                };
                return Err(ServiceError::new("invalid", format!("the draft has no {name:?} to take out; {has}")));
            }
            store.drafts.change(&id, self.now(), |draft| {
                if let Some(link) = &mut draft.connector {
                    link.args.retain(|name, _| !without.contains(name));
                }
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
        if draft.connector.is_some() && !channel {
            return self.draft_send_with(draft);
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
            // The card shows all that goes with a draft, so only what a card can show goes with it.
            if !showable(value) {
                let error = format!("a draft for {name} takes {key} as text, a number, true or false, or a list of texts");
                return Err(ServiceError::new("invalid", error));
            }
            carried.insert(key.clone(), value.clone());
        }
        if Value::Object(carried.clone()).to_string().len() > MAX_CARRIED_BYTES {
            let names: Vec<&str> = carried.keys().map(String::as_str).collect();
            let error = format!(
                "a draft for {name} is read on a card, and {} is more than fits there ({MAX_CARRIED_BYTES} bytes at most). Shorten it, or say in the text who else should get it",
                names.join(", ")
            );
            return Err(ServiceError::new("invalid", error));
        }
        let text = |value: &Value| match value {
            Value::String(text) => text.trim().to_owned(),
            Value::Array(all) => {
                let all: Vec<_> = all.iter().filter_map(Value::as_str).map(listed).collect();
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
    fn draft_send_with(&self, draft: Draft) -> Reply {
        let id = draft.id.clone();
        let stays = "nothing was sent and the draft stays as it is";
        // Which app sends it is said once, when the draft is made. What goes with it can
        // change until it is on its way, so that is read further down, with the store held.
        let app = draft.connector.as_ref().map(|link| link.plugin.clone()).unwrap_or_default();
        let plugin = self.plugin(&app).ok();
        let sender = plugin
            .as_ref()
            .and_then(|plugin| builtin_of(plugin))
            .and_then(builtin::sender);
        let (Some(plugin), Some(sender)) = (plugin, sender) else {
            let error = format!(
                "the app {app:?} that was to send it is not there any more, so {stays}. Send it yourself and mark it (draft done {id}), or discard it"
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
            // The draft as it is now, and nothing of how it was before the store was held:
            // what the person changed or took out in between is what counts.
            if now.connector.as_ref().is_some_and(|link| link.plugin != app) {
                let error = format!("the draft names another app than {name} now, so {stays}. Send it again");
                return Err(ServiceError::new("conflict", error));
            }
            let args = sender_arguments(&sender, &now)?;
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
        // Nothing changes a draft that is on its way, so this is where it ends. Should it be
        // something else by now all the same, that stays: the record still says how the send went.
        let (draft, _) = self.store().drafts.arrived(&draft.id, self.now(), state, &outcome)?;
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
        let draft = {
            let mut store = self.store();
            // With the store held: a send that began meanwhile is not overwritten.
            let now = store.drafts.get(&id)?;
            if !now.state.waits() {
                return Err(conflict(now, "marked as sent"));
            }
            store.drafts.change(&id, self.now(), |draft| {
                draft.state = DraftState::Sent;
                draft.outcome = Some("sent by the person, outside Nightherd".into());
            })?
        };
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
        let draft = {
            let mut store = self.store();
            // With the store held, so that a send and this cannot both have it. One that is on
            // its way may go out whatever is said here: it is settled when the app has answered.
            let now = store.drafts.get(&id)?;
            match now.state {
                DraftState::Discarded => return Ok(json!({ "draft": now, "duplicate": true })),
                DraftState::Sending => {
                    let error = "it is being sent and cannot be discarded any more. Wait for it to end: it is sent then, or it failed and can be discarded";
                    return Err(ServiceError::new("conflict", error));
                }
                DraftState::Sent => return Err(conflict(now, "discarded")),
                DraftState::Pending | DraftState::Failed | DraftState::Unsure => {}
            }
            store.drafts.change(&id, self.now(), |draft| {
                draft.state = DraftState::Discarded;
                draft.outcome = Some("discarded by the person".into());
            })?
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(target: &str) -> Draft {
        mail_with(target, "gmail", json!({}))
    }

    /// A draft for a mail that names the app that sends it, and what goes with it.
    fn mail_with(target: &str, app: &str, carried: Value) -> Draft {
        let link = Link {
            plugin: app.into(),
            tool: "send".into(),
            args: carried.as_object().cloned().unwrap(),
        };
        Draft {
            id: "d-1".into(),
            key: None,
            bot: Some("ada".into()),
            kind: "email".into(),
            target: target.into(),
            title: "Friday".into(),
            body: "See you at ten.".into(),
            state: DraftState::Pending,
            warning: None,
            outcome: None,
            turn: None,
            told: false,
            connector: Some(link),
            created: String::new(),
            updated: String::new(),
        }
    }

    #[test]
    fn recipients_are_split_at_commas_outside_names_and_addresses() {
        let all = |line: &str| recipients(line).unwrap();
        assert_eq!(all("mina@example.com"), ["mina@example.com"]);
        assert_eq!(
            all(" mina@example.com, jun@example.com;lee@example.com ; "),
            ["mina@example.com", "jun@example.com", "lee@example.com"]
        );
        // A name stays with its address, spaces and all.
        assert_eq!(all("Jane Doe <jane@example.com>"), ["Jane Doe <jane@example.com>"]);
        assert_eq!(
            all("Jane Doe <jane@example.com>, jun@example.com; Lee Min <lee@example.com>"),
            ["Jane Doe <jane@example.com>", "jun@example.com", "Lee Min <lee@example.com>"]
        );
        // A comma or a semicolon in quotes is part of the name.
        assert_eq!(
            all(r#""Doe, Jane" <jane@example.com>, "Lee; Min \"Mini\", Dr." <lee@example.com>"#),
            [r#""Doe, Jane" <jane@example.com>"#, r#""Lee; Min \"Mini\", Dr." <lee@example.com>"#]
        );
        assert_eq!(all(r#""a <b>, c" <jane@example.com>"#), [r#""a <b>, c" <jane@example.com>"#]);
        assert_eq!(all("<jane@example.com>"), ["<jane@example.com>"]);
        assert_eq!(all(r#""Jane \"JD" <jane@example.com>"#), [r#""Jane \"JD" <jane@example.com>"#]);
    }

    #[test]
    fn a_recipient_without_an_address_is_refused_in_words() {
        for (line, said) in [
            ("Jane Doe", "\"Jane Doe\" has no mail address"),
            ("mina@example.com, Jane Doe", "\"Jane Doe\" has no mail address"),
            ("Jane Doe <jane>", "has no mail address"),
            ("Jane Doe <>", "has no mail address"),
            ("Jane <jane@example.com> and others", "has no mail address"),
            // Spaces do not part recipients: that is what broke names.
            ("mina@example.com jun@example.com", "with commas between recipients"),
            ("@example.com", "has no mail address"),
            ("mina@", "has no mail address"),
            ("Jane Doe <jane@example.com", "an angle bracket that is not closed"),
            ("\"Doe, Jane <jane@example.com>", "a quote that is not closed"),
            (" , ; ", "names no recipient"),
        ] {
            let why = recipients(line).unwrap_err();
            assert!(why.contains(said), "{line}: {why}");
        }
    }

    #[test]
    fn a_list_of_recipients_reads_back_as_the_same_list() {
        assert_eq!(listed(" Doe, Jane <jane@example.com> "), r#""Doe, Jane" <jane@example.com>"#);
        assert_eq!(listed("Jane Doe <jane@example.com>"), "Jane Doe <jane@example.com>");
        assert_eq!(listed(r#""Doe, Jane" <jane@example.com>"#), r#""Doe, Jane" <jane@example.com>"#);
        let line = [listed("Doe, Jane <jane@example.com>"), listed("jun@example.com")].join(", ");
        assert_eq!(recipients(&line).unwrap(), [r#""Doe, Jane" <jane@example.com>"#, "jun@example.com"]);
    }

    #[test]
    fn a_name_with_a_comma_and_quotes_of_its_own_reads_back_as_one_recipient() {
        for (given, written) in [
            (r#"Doe, Jane "JD" <jane@example.com>"#, r#""Doe, Jane \"JD\"" <jane@example.com>"#),
            (r#"Lee; Min "Mini" <lee@example.com>"#, r#""Lee; Min \"Mini\"" <lee@example.com>"#),
            (r#""Doe" , Jane <jane@example.com>"#, r#""\"Doe\" , Jane" <jane@example.com>"#),
            // A quote left open would take the rest of the line with it.
            (r#"Jane "JD <jane@example.com>"#, r#""Jane \"JD" <jane@example.com>"#),
            (r#"Doe, Jane \ "JD" <jane@example.com>"#, r#""Doe, Jane \\ \"JD\"" <jane@example.com>"#),
            // What reads as one already stays as it is written.
            (r#"Jane "JD" Doe <jane@example.com>"#, r#"Jane "JD" Doe <jane@example.com>"#),
            (r#""Doe, Jane" "JD" <jane@example.com>"#, r#""Doe, Jane" "JD" <jane@example.com>"#),
            (r#""Lee; Min \"Mini\", Dr." <lee@example.com>"#, r#""Lee; Min \"Mini\", Dr." <lee@example.com>"#),
            ("jane@example.com", "jane@example.com"),
        ] {
            assert_eq!(listed(given), written);
            // In a line with others it is still one, and what is written twice does not change.
            let line = [listed("mina@example.com"), listed(given), listed("Jun <jun@example.com>")].join(", ");
            assert_eq!(recipients(&line).unwrap(), ["mina@example.com", written, "Jun <jun@example.com>"], "{given}");
            assert_eq!(listed(written), written);
        }
    }

    #[test]
    fn what_was_taken_out_of_a_draft_is_not_sent() {
        let gmail = builtin::sender("gmail").unwrap();
        let carried = json!({"cc": ["team@example.com"], "bcc": ["boss@example.com"]});
        let mut draft = mail_with("jane@example.com", "gmail", carried);
        let before = sender_arguments(&gmail, &draft).unwrap();
        assert_eq!(before["bcc"], json!(["boss@example.com"]));
        // As `draft edit --without bcc` leaves it: the arguments are those of the draft as it
        // is read, not of a copy from before.
        draft.connector.as_mut().unwrap().args.remove("bcc");
        let after = sender_arguments(&gmail, &draft).unwrap();
        assert_eq!(
            after,
            json!({"to": ["jane@example.com"], "cc": ["team@example.com"], "subject": "Friday", "body": "See you at ten."})
        );
        // One that names no app any more is not sent with what it once carried.
        draft.connector = None;
        let refused = sender_arguments(&gmail, &draft).unwrap_err();
        assert_eq!(refused.code, "no_backend");
        assert!(refused.message.contains("nothing was sent") && refused.message.contains("draft done d-1"), "{}", refused.message);
    }

    #[test]
    fn the_tool_that_sends_gets_the_recipients_with_their_names_and_what_was_kept() {
        let gmail = builtin::sender("gmail").unwrap();
        let carried = json!({"cc": ["team@example.com"]});
        let draft = mail_with("Jane Doe <jane@example.com>; jun@example.com", "gmail", carried);
        let args = sender_arguments(&gmail, &draft).unwrap();
        assert_eq!(
            args,
            json!({"to": ["Jane Doe <jane@example.com>", "jun@example.com"], "cc": ["team@example.com"], "subject": "Friday", "body": "See you at ten."})
        );
        let refused = sender_arguments(&gmail, &mail("Jane Doe, jun@example.com")).unwrap_err();
        assert_eq!(refused.code, "invalid");
        assert!(
            refused.message.contains("\"Jane Doe\" has no mail address") && refused.message.contains("draft edit d-1 --target"),
            "{}",
            refused.message
        );
        // Where a message goes in Slack is one place, as it is written.
        let slack = builtin::sender("slack").unwrap();
        let args = sender_arguments(&slack, &mail_with("C123 456", "slack", json!({}))).unwrap();
        assert_eq!(args, json!({"channel_id": "C123 456", "message": "See you at ten."}));
    }
}
