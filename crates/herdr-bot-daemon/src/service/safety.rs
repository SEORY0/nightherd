//! The record of what was decided and changed (see `audit`), and the vault's
//! names (see `vault`). All of it is the person's: a bot can look at neither.
//!
//! No value of a secret passes here. The command line puts a secret into the
//! vault itself and only says that it did (`vault.note`); the daemon takes
//! secrets out where it uses them, and writes down their names.

use serde_json::json;

use super::{Params, Reply, Service, ServiceError, to_json};
use crate::audit::{self, Record};
use crate::channels::secrets;
use crate::core::TASK_LABEL;
use crate::time;
use crate::vault::validate_name;

impl Service {
    /// Who asks, as the record names them.
    pub(super) fn actor(&self, params: &Params) -> String {
        match self.owner(params) {
            Ok(Some((TASK_LABEL, id))) => format!("task:{id}"),
            Ok(Some((_, id))) => format!("bot:{id}"),
            Ok(None) => audit::PERSON.into(),
            // Its program ended before anybody could tell whose it is.
            Err(_) => "unknown".into(),
        }
    }

    /// Writes a line of the record. Not being able to changes nothing about
    /// what it is a record of.
    pub(super) fn audited(
        &self,
        actor: &str,
        bot: Option<&str>,
        kind: &str,
        summary: impl Into<String>,
        outcome: &str,
    ) {
        let record = Record {
            at: time::rfc3339(self.now()),
            actor: actor.to_owned(),
            bot: bot.map(str::to_owned),
            kind: kind.to_owned(),
            summary: summary.into(),
            outcome: outcome.to_owned(),
        };
        if let Err(e) = self.audit.add(record) {
            eprintln!("nightherd-botd: cannot write the audit record: {e}");
        }
    }

    /// What the daemon finds of earlier versions when it opens a home: the
    /// refusals that had a file of their own, and tokens that were in files.
    pub(super) fn safety_recover(&self) {
        if let Err(e) = self.audit.fold_refused() {
            eprintln!(
                "nightherd-botd: cannot take the earlier refusals into the audit record: {e}"
            );
        }
        self.sweep_handoffs();
        self.learn_secrets();
        // Looked at first, so that a home without such files never asks for a vault.
        if !self.home.state_dir().join("secrets").is_dir() {
            return;
        }
        let moved = secrets::migrate(&self.home, &self.vault);
        if !moved.is_empty() {
            self.audited(
                audit::DAEMON,
                None,
                "secret",
                format!(
                    "moved from token files into the vault: {}",
                    moved.join(", ")
                ),
                "set",
            );
        }
    }

    /// Secrets that another process put into the vault, such as `vault set`
    /// and `channel connect` of the command line, are hidden in chats and kept
    /// out of a bot's environment only once this process has read them.
    /// A home without a vault is not asked for one. Only the daemon that
    /// serves reads what the system keeps: a command that stands in for it
    /// (no sessions) ends with its answer, and reads the file at most.
    fn learn_secrets(&self) {
        if let Err(e) = self.vault.learn(self.options.sessions) {
            eprintln!("nightherd-botd: cannot read the vault to hide its secrets: {e}");
        }
    }

    /// Removes what a window began to hand to the vault and never finished
    /// (see `vault::handoff`). Without such files the vault is not asked.
    fn sweep_handoffs(&self) {
        if !self.home.state_dir().join("vault/handoff").is_dir() {
            return;
        }
        if let Err(e) = self.vault.handoff_sweep(crate::vault::HANDOFF_AGE) {
            eprintln!("nightherd-botd: cannot remove what was left of handing a secret over: {e}");
        }
    }

    /// The record, the latest first.
    pub(super) fn audit_list(&self, params: Params) -> Reply {
        params.only(&["bot", "limit", "caller"])?;
        self.person_only(&params)?;
        let bot = params.optional::<String>("bot")?;
        if let Some(bot) = &bot {
            crate::paths::validate_bot_id(bot)?;
        }
        let records = self.audit.list(bot.as_deref(), params.optional("limit")?)?;
        Ok(json!({ "records": to_json(&records)? }))
    }

    /// The names of the secrets, and where they are kept. Never a value.
    pub(super) fn vault_list(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        self.sweep_handoffs();
        let names = self.vault.names()?;
        Ok(json!({ "names": names, "backend": self.vault.backend()?.word() }))
    }

    /// The command line put a secret into the vault: its name goes on record.
    pub(super) fn vault_note(&self, params: Params) -> Reply {
        params.only(&["name", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        validate_name(&name)?;
        // Only what is there: the record says nothing that did not happen.
        if !self.vault.names()?.contains(&name) {
            return Err(ServiceError::new(
                "not_found",
                format!("no secret {name:?} in the vault"),
            ));
        }
        // Read here, so that this process hides it from now on: it was
        // stored by the command line, which is another process. Not by a
        // command that stands in for the daemon: it ends with this answer.
        if self.options.sessions
            && let Err(e) = self.vault.get(&name)
        {
            eprintln!("nightherd-botd: cannot read the secret {name:?} to hide it: {e}");
        }
        self.audited(audit::PERSON, None, "secret", name.clone(), "set");
        Ok(json!({ "name": name, "backend": self.vault.backend()?.word() }))
    }

    pub(super) fn vault_delete(&self, params: Params) -> Reply {
        params.only(&["name", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        if !self.vault.delete(&name)? {
            return Err(ServiceError::new(
                "not_found",
                format!("no secret {name:?} in the vault"),
            ));
        }
        self.audited(audit::PERSON, None, "secret", name.clone(), "deleted");
        Ok(json!({ "deleted": name }))
    }

    /// A change to how far a bot may go, for the record: what was and what is.
    pub(super) fn note_permissions(
        &self,
        actor: &str,
        before: Option<&crate::BotConfig>,
        after: &crate::BotConfig,
    ) {
        let word = |value: serde_json::Value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned)
        };
        let of = |config: &crate::BotConfig| {
            [
                ("autonomy", word(json!(config.autonomy))),
                ("driver", word(json!(config.driver))),
                ("harness", config.harness.clone()),
                ("command", word(json!(config.command.is_some()))),
                (
                    "working_directory",
                    config
                        .working_directory
                        .as_ref()
                        .map_or("none".into(), |dir| dir.display().to_string()),
                ),
                ("memory_updates", word(json!(config.memory_updates))),
                ("reply_tools", config.reply_tools.to_string()),
                ("packs", config.packs.join(",")),
            ]
        };
        let now = of(after);
        match before.map(of) {
            None => {
                let said = now
                    .iter()
                    .take(3)
                    .map(|(name, value)| format!("{name} {value}"))
                    .collect::<Vec<_>>();
                self.audited(
                    actor,
                    Some(&after.id),
                    "permission",
                    format!("created with {}", said.join(", ")),
                    "created",
                );
            }
            Some(was) => {
                let changed = was.iter().zip(&now).filter(|(was, now)| was.1 != now.1);
                let said: Vec<_> = changed
                    .map(|(was, now)| format!("{} {} -> {}", now.0, was.1, now.1))
                    .collect();
                if !said.is_empty() {
                    self.audited(
                        actor,
                        Some(&after.id),
                        "permission",
                        said.join(", "),
                        "changed",
                    );
                }
            }
        }
    }
}
