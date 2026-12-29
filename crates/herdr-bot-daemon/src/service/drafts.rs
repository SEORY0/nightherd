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

use serde_json::{Value, json};

use super::{Params, Reply, Service, ServiceError, USER};
use crate::audit;
use crate::channels::store::OutState;
use crate::core::{BOT_LABEL, TASK_LABEL};
use crate::drafts::{self, Draft, DraftState, NewDraft};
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
        let mut store = self.store();
        let outside = bot.as_ref().is_some_and(|bot| store.outside(bot));
        let key = params.optional::<String>("client_id")?;
        let new = NewDraft {
            key: key.map(|key| format!("{}:{key}", bot.as_deref().unwrap_or(USER))),
            kind: params.optional("kind")?.unwrap_or_else(|| "message".into()),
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
        if !channel {
            let error = format!(
                "nothing here can send a draft of kind {} yet: connected apps come later. Send it yourself, then mark it: draft done {id}",
                draft.kind
            );
            return Err(ServiceError::new("no_backend", error));
        }
        let sent = self.approve_out(&id)?;
        Ok(json!({ "draft": self.draft(&id)?.0, "duplicate": false, "message": sent["message"] }))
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
