//! The person's rules for the safety review (see `review`), the move of the
//! bots from before it to `balanced`, and the review of the daemon's own
//! tools where a bot in a terminal calls them from its answers.
//!
//! The rules are the person's alone: a bot can neither read nor change them
//! through the daemon. What the review does with a harness's request is in
//! `sessions`.

use serde_json::{Value, json};

use super::{Params, Reply, Service, ServiceError, to_json};
use crate::audit;
use crate::config::{Autonomy, BotConfig, Driver};
use crate::registry;
use crate::review::{self, Asked, Outcome, Places, Rule, RuleAction};
use crate::settings::Settings;
use crate::time;

impl Service {
    /// The person's rules, in the order they were added. With `problem` when
    /// the file cannot be read: then nothing is allowed by itself.
    pub(super) fn review_rules(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let path = review::rules_path(&self.home);
        match review::load(&self.home) {
            Ok(rules) => Ok(json!({ "rules": to_json(&rules)?, "path": path, "problem": null })),
            Err(e) => Ok(json!({ "rules": [], "path": path, "problem": e.to_string() })),
        }
    }

    pub(super) fn review_add(&self, params: Params) -> Reply {
        params.only(&["action", "tool", "command", "path", "bot", "note", "caller"])?;
        self.person_only(&params)?;
        let Some(action) = params.optional::<RuleAction>("action")? else {
            return Err(ServiceError::new(
                "invalid",
                "a rule says allow, ask or deny",
            ));
        };
        let text = |name: &str| -> Result<Option<String>, ServiceError> {
            let value = params.optional::<String>(name)?;
            Ok(value
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty()))
        };
        let rule = Rule {
            id: format!("r-{}", &crate::random::token()?[..8]),
            action,
            tool: text("tool")?,
            command: text("command")?,
            path: params.optional("path")?,
            bot: text("bot")?,
            note: text("note")?,
            created: Some(time::rfc3339(self.now())),
        };
        rule.validate()?;
        if let Some(bot) = &rule.bot {
            registry::load(&self.home, bot)?;
        }
        // Held, so that two changes at once do not lose one.
        let _store = self.store();
        let mut rules = review::load(&self.home)?;
        rules.push(rule.clone());
        review::save(&self.home, &rules)?;
        let summary = format!(
            "review rule {}: {} {}",
            rule.id,
            word(rule.action),
            rule.line()
        );
        self.audited(
            audit::PERSON,
            rule.bot.as_deref(),
            "permission",
            summary,
            "created",
        );
        Ok(json!({ "rule": to_json(&rule)? }))
    }

    pub(super) fn review_remove(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let _store = self.store();
        let mut rules = review::load(&self.home)?;
        let Some(place) = rules.iter().position(|rule| rule.id == id) else {
            return Err(ServiceError::new(
                "not_found",
                format!("no review rule {id:?}"),
            ));
        };
        let rule = rules.remove(place);
        review::save(&self.home, &rules)?;
        let summary = format!(
            "review rule {}: {} {}",
            rule.id,
            word(rule.action),
            rule.line()
        );
        self.audited(
            audit::PERSON,
            rule.bot.as_deref(),
            "permission",
            summary,
            "deleted",
        );
        Ok(json!({ "removed": to_json(&rule)? }))
    }

    /// Who looks at what a bot is about to do (see `BotConfig::reviewed_by`),
    /// also for one whose driver its next start decides.
    pub(super) fn reviewed_by(&self, config: &BotConfig) -> &'static str {
        if config.driver.is_some() {
            return config.reviewed_by();
        }
        let driver = self
            .harnesses()
            .map_or(Driver::Terminal, |known| config.default_driver(&known));
        BotConfig {
            driver: Some(driver),
            ..config.clone()
        }
        .reviewed_by()
    }

    /// Bots from before there was `balanced` have `ask` only because every
    /// bot began with it. Each is moved once, and told so in its chat; `edits`
    /// and `auto` were chosen and stay. From then on its file says that its
    /// autonomy is settled, so an `ask` that the person picks later is kept.
    pub(super) fn autonomy_recover(&self) {
        let Ok((bots, _)) = registry::list(&self.home) else {
            return;
        };
        for mut config in bots.into_iter().filter(|config| !config.autonomy_settled) {
            // Without a word in its file, it had `ask` as well: that was what
            // nothing said meant.
            let moved = !config.autonomy.loose();
            if moved {
                config.autonomy = Autonomy::Balanced;
            }
            config.autonomy_settled = true;
            let now = self.now();
            let mut store = self.store();
            if let Err(e) = registry::update(&self.home, config.clone(), now) {
                eprintln!(
                    "nightherd-botd: cannot settle the autonomy of {}: {e}",
                    config.id
                );
                continue;
            }
            if !moved {
                continue;
            }
            let text = format!(
                "[nightherd] {} now works with balanced autonomy: it changes files in its folder without asking, a safety review \
                 looks at what else it wants to do, and deleting, sending or buying still waits for you. In a terminal its own program \
                 keeps asking as before. To have it ask about everything again: {} bot update {} --autonomy ask",
                config.name,
                self.command(),
                config.id
            );
            if let Err(e) = store.notice(&config.id, &format!("balanced-{}", config.id), &text, now)
            {
                eprintln!(
                    "nightherd-botd: cannot tell of the autonomy of {}: {e}",
                    config.id
                );
            }
            drop(store);
            self.audited(
                audit::DAEMON,
                Some(&config.id),
                "permission",
                "autonomy ask -> balanced (the new default)",
                "changed",
            );
        }
    }

    /// Whether a bot in a terminal may call one of the daemon's tools that
    /// needs approval from a block in its answer: what a rule of the person's
    /// allows, for a balanced bot. There is no card to wait at there and no
    /// time for a model, so what the review would ask about is not run, and
    /// the bot is told why.
    pub(super) fn block_reviewed(
        &self,
        config: &BotConfig,
        tool: &str,
        arguments: &Value,
    ) -> Result<(), String> {
        const NEEDS: &str =
            "it cannot be called from an answer. Only tools that need no approval can";
        if config.autonomy != Autonomy::Balanced {
            return Err(NEEDS.into());
        }
        let bot = config.id.as_str();
        let cwd = match &config.working_directory {
            Some(dir) => dir.clone(),
            None => self.home.bot(bot).map_err(|e| e.to_string())?.dir,
        };
        let places = Places::of(&self.home, bot).map_err(|e| e.to_string())?;
        let name = format!("mcp__herdr__{tool}");
        // Also what a page said in this turn (see `browser`).
        let outside = self.store().outside(bot);
        let outside = outside || self.page_seen(bot);
        let asked = Asked {
            bot,
            tool: &name,
            args: arguments,
            cwd: &cwd,
            places: &places,
            autonomy: config.autonomy,
            outside,
            coding: Settings::load(&self.home)
                .is_ok_and(|settings| settings.coding.agent.is_some()),
        };
        let verdict = review::decide(&asked, &review::load(&self.home));
        let (outcome, said) = match verdict.outcome {
            Outcome::Allow => ("allowed", Ok(())),
            Outcome::Deny => ("denied", Err(format!("refused: {}", verdict.reason))),
            Outcome::Ask => (
                "asked",
                Err(format!(
                    "it needs the person's approval, which a tool in an answer cannot wait for. {} Ask the person",
                    verdict.reason
                )),
            ),
            Outcome::Review => (
                "asked",
                Err(format!(
                    "{NEEDS}, unless a rule of the person's allows it. Ask the person"
                )),
            ),
        };
        let reason = if verdict.reason.is_empty() {
            "not reviewed in a terminal"
        } else {
            &verdict.reason
        };
        let summary = format!(
            "{tool}, from its answer in a terminal ({}: {reason})",
            verdict.by.word()
        );
        self.audited(audit::DAEMON, Some(bot), "review", summary, outcome);
        said
    }
}

fn word(action: RuleAction) -> &'static str {
    match action {
        RuleAction::Allow => "allow",
        RuleAction::Ask => "ask",
        RuleAction::Deny => "deny",
    }
}
