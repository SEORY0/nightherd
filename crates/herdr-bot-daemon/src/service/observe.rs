//! Looking at the daemon itself: `doctor.run` finds what the checks of
//! `doctor` conclude from, and `metrics.summary` hands `metrics` what there
//! is to count.
//!
//! Both only look. Both are the person's alone: a report names folders and
//! what is connected, and neither is for a paired device (see
//! `gateway::allowlist`). A command that stands in for the daemon answers
//! them the same way from the files, and says that no daemon runs.

use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;

use super::{Params, Reply, Service, ServiceError, to_json};
use crate::browser::cdp;
use crate::compact;
use crate::config::{BotConfig, Driver};
use crate::doctor::{self, Check, Report};
use crate::metrics::{self, Collector, Window};
use crate::registry;
use crate::settings::Settings;
use crate::store::State;
use crate::time;
use crate::timeline::{bot_conv, room_conv};
use crate::{autostart, awake};

/// A message that failed longer ago than this is history, not a problem.
const FAILED_LATELY_MS: u64 = 24 * 60 * 60 * 1000;
/// More lines of a browser's history than it ever keeps.
const ALL_VISITS: usize = 1_000_000;

impl Service {
    /// `doctor.run`: everything the bots need, checked. The person's alone.
    pub(super) fn doctor_run(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        to_json(&self.doctor())
    }

    /// `metrics.summary`: how much the bots were used in the last `days`
    /// days (7 unless said), in counts and sizes. The person's alone.
    pub(super) fn metrics_summary(&self, params: Params) -> Reply {
        params.only(&["days", "caller"])?;
        self.person_only(&params)?;
        let days = params
            .optional::<u32>("days")?
            .unwrap_or(metrics::DEFAULT_DAYS);
        if !(1..=metrics::MAX_DAYS).contains(&days) {
            let error = format!("days is 1 to {}, not {days}", metrics::MAX_DAYS);
            return Err(ServiceError::new("invalid", error));
        }
        to_json(&self.metrics(days)?)
    }

    /// The report. Nothing that cannot be found out keeps the rest from
    /// being checked: it is what that check says.
    pub fn doctor(&self) -> Report {
        let (bots, invalid) = match registry::list(&self.home) {
            Ok((bots, problems)) => (bots, problems),
            Err(e) => (
                Vec::new(),
                vec![registry::Problem {
                    id: "bots".into(),
                    error: e.to_string(),
                }],
            ),
        };
        let served = self.me.get().is_some();
        let serving = served.then(|| doctor::Daemon {
            pid: std::process::id(),
            uptime_ms: self.now().saturating_sub(self.opened_ms),
        });
        let checks = vec![
            doctor::daemon(serving),
            doctor::home(&self.home),
            self.check_core(&bots),
            self.check_harnesses(&bots),
            self.check_browser(&bots),
            self.check_vault(),
            doctor::storage(&self.storage_found()),
            self.check_background(),
            self.check_remote(served),
            self.check_links(served),
            self.check_bots(&bots, invalid),
        ];
        Report::new(&self.home, time::rfc3339(self.now()), checks)
    }

    fn check_core(&self, bots: &[BotConfig]) -> Check {
        let known = self.harnesses().unwrap_or_default();
        let in_terminal = |bot: &&BotConfig| {
            bot.driver.unwrap_or_else(|| bot.default_driver(&known)) == Driver::Terminal
        };
        let terminal_bots: Vec<String> = bots
            .iter()
            .filter(in_terminal)
            .map(|bot| bot.id.clone())
            .collect();
        let found = self.probe_core();
        let core = match (found["hc"].as_str(), found["version"].as_str()) {
            (Some(hc), Some(version)) => Ok((hc.into(), version.to_owned())),
            _ => Err(found["error"]
                .as_str()
                .unwrap_or("herdr-core did not answer")
                .to_owned()),
        };
        doctor::core(core, &terminal_bots)
    }

    fn check_harnesses(&self, bots: &[BotConfig]) -> Check {
        let (known, problems) = match (self.options.harnesses)(&self.home) {
            Ok(found) => found,
            Err(e) => {
                return Check::fail("harnesses", "Harnesses", "the harnesses cannot be listed")
                    .detail(e.to_string());
            }
        };
        let path = std::env::var_os("PATH");
        let find = |program: &str| doctor::find_program(program, path.as_deref());
        let own = |bot: &&BotConfig| bot.command.as_ref().is_some_and(|argv| !argv.is_empty());
        let mut programs: Vec<doctor::Program> = known
            .iter()
            .map(|harness| {
                let program = harness.argv.first().cloned().unwrap_or_default();
                let uses = |bot: &&BotConfig| bot.harness == harness.id && !own(bot);
                doctor::Program {
                    id: harness.id.clone(),
                    found: find(&program),
                    program,
                    bots: bots.iter().filter(uses).map(|bot| bot.id.clone()).collect(),
                }
            })
            .collect();
        for bot in bots {
            // A program of the person's own, or a harness that is no longer known.
            let program = match &bot.command {
                Some(argv) if !argv.is_empty() => argv[0].clone(),
                _ if known.iter().any(|harness| harness.id == bot.harness) => continue,
                _ => bot.harness.clone(),
            };
            let name = Path::new(&program)
                .file_name()
                .map_or(program.clone(), |name| name.to_string_lossy().into_owned());
            match programs.iter_mut().find(|one| one.program == program) {
                Some(one) => one.bots.push(bot.id.clone()),
                None => programs.push(doctor::Program {
                    id: name,
                    found: find(&program),
                    program,
                    bots: vec![bot.id.clone()],
                }),
            }
        }
        let problems: Vec<String> = problems
            .iter()
            .map(|problem| format!("{}: {}", problem.id, problem.error))
            .collect();
        doctor::harnesses(&programs, &problems)
    }

    fn check_browser(&self, bots: &[BotConfig]) -> Check {
        let named = self.options.browser.chrome.clone();
        let chrome = named
            .filter(|named| named.is_file())
            .or_else(cdp::find_chrome);
        let runs = |bot: &&BotConfig| {
            self.browser
                .status(&bot.id)
                .is_ok_and(|status| status.running)
        };
        doctor::browser(chrome, bots.iter().filter(runs).count())
    }

    fn check_vault(&self) -> Check {
        let Some(backend) = self.vault.peek() else {
            return doctor::vault(None, Ok(0));
        };
        let names = self.vault.names().map(|names| names.len());
        doctor::vault(Some(backend.word()), names.map_err(|e| e.to_string()))
    }

    fn storage_found(&self) -> doctor::Storage {
        let state = self.home.state_dir();
        let logs = ["messages", "timeline", "rooms"];
        let mut long_logs = Vec::new();
        for dir in logs {
            let Ok(entries) = fs::read_dir(state.join(dir)) else {
                continue;
            };
            let mut paths: Vec<_> = entries.flatten().map(|entry| entry.path()).collect();
            paths.sort();
            for path in paths {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if name.ends_with(".jsonl") && compact::over(&path, &self.options.compact) {
                    long_logs.push((format!("{dir}/{name}"), metrics::file_bytes(&path)));
                }
            }
        }
        // With the store held, as when they are removed: nothing is written meanwhile.
        let unreferenced = {
            let store = self.store();
            self.blob_refs(&store)
                .and_then(|named| self.blobs().unreferenced(&named))
                .map_err(|e| e.to_string())
        };
        doctor::Storage {
            log_bytes: logs
                .iter()
                .map(|dir| metrics::dir_bytes(&state.join(dir)))
                .sum(),
            blob_bytes: metrics::dir_bytes(&state.join("blobs")),
            browser_bytes: metrics::dir_bytes(&state.join("browser")),
            long_logs,
            unreferenced,
        }
    }

    fn check_background(&self) -> Check {
        let autostart = autostart::status(&self.home);
        let keep_awake = Settings::load(&self.home)
            .ok()
            .and_then(|settings| to_json(&settings.keep_awake).ok())
            .and_then(|word| word.as_str().map(str::to_owned));
        doctor::background(&doctor::Background {
            autostart_supported: autostart.supported,
            autostart_enabled: autostart.enabled,
            awake_supported: awake::SUPPORTED,
            keep_awake: keep_awake.unwrap_or_else(|| "off".into()),
            awake_failed: self.awake_failed.load(Ordering::Relaxed),
            windows: cfg!(windows),
        })
    }

    fn check_remote(&self, served: bool) -> Check {
        let none = Map::new();
        let found = match self.remote_status(Params::own(&none)) {
            Ok(found) => found,
            Err(e) => {
                return Check::fail("remote", "Remote gateway", "its settings cannot be read")
                    .detail(e.message)
                    .fix("see `nightherd-botd remote status`");
            }
        };
        doctor::remote(&doctor::Remote {
            enabled: found["enabled"] == true,
            running: found["running"] == true,
            served,
            bind: found["bind"].as_str().unwrap_or_default().to_owned(),
            port: found["port"].as_u64().unwrap_or_default() as u16,
            tailscale_ip: found["tailscale_ip"].as_str().map(str::to_owned),
            devices: found["devices_count"].as_u64().unwrap_or_default() as usize,
        })
    }

    fn check_links(&self, served: bool) -> Check {
        let none = Map::new();
        let mut found = doctor::Links {
            served,
            ..doctor::Links::default()
        };
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        let word = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        match self.channel_list(Params::own(&none)) {
            Ok(channels) => {
                for channel in list(&channels["connections"]) {
                    found.channels += 1;
                    found.channels_connected += usize::from(channel["state"] == "connected");
                    let error = channel["error"].as_str().map(str::to_owned);
                    if channel["state"] == "error" || error.is_some() {
                        let why = error.unwrap_or_else(|| "it cannot connect".into());
                        found.channel_errors.push((word(&channel["id"]), why));
                    }
                }
            }
            Err(e) => found.channel_errors.push(("channels".into(), e.message)),
        }
        match self.connector_list(Params::own(&none)) {
            Ok(connectors) => {
                for plugin in list(&connectors["plugins"]) {
                    found.connectors += 1;
                    found.connectors_connected += usize::from(plugin["connected"] == true);
                    if plugin["needs_signin"] == true {
                        found.needs_signin.push(word(&plugin["id"]));
                    } else if let Some(problem) = plugin["problem"].as_str() {
                        let problem = (word(&plugin["id"]), problem.to_owned());
                        found.connector_errors.push(problem);
                    }
                }
                for problem in list(&connectors["problems"]) {
                    let problem = (word(&problem["id"]), word(&problem["error"]));
                    found.connector_errors.push(problem);
                }
            }
            Err(e) => found
                .connector_errors
                .push(("connectors".into(), e.message)),
        }
        doctor::links(&found)
    }

    fn check_bots(&self, bots: &[BotConfig], invalid: Vec<registry::Problem>) -> Check {
        let now = self.now();
        let older =
            |at: &str, than: u64| time::parse(at).is_some_and(|at| now.saturating_sub(at) > than);
        let mut found = doctor::Bots {
            count: bots.len(),
            invalid: invalid
                .into_iter()
                .map(|problem| (problem.id, problem.error))
                .collect(),
            ..doctor::Bots::default()
        };
        for bot in bots {
            if let Some(cwd) = bot.working_directory.as_ref().filter(|cwd| !cwd.is_dir()) {
                found.missing_cwd.push((bot.id.clone(), cwd.clone()));
            }
        }
        let store = self.store();
        for bot in bots {
            let messages = store.messages(&bot.id);
            let failed = |message: &&crate::store::Message| {
                message.state == State::Failed && !older(&message.updated_at, FAILED_LATELY_MS)
            };
            let stuck = |message: &&crate::store::Message| {
                matches!(message.state, State::Queued | State::Delivering)
                    && older(&message.created_at, doctor::STUCK_QUEUED_MS)
            };
            let (failed, stuck) = (
                messages.iter().filter(failed).count(),
                messages.iter().filter(stuck).count(),
            );
            if failed > 0 {
                found.failed.push((bot.id.clone(), failed));
            }
            if stuck > 0 {
                found.stuck.push((bot.id.clone(), stuck));
            }
        }
        let mut waiting: BTreeMap<String, usize> = BTreeMap::new();
        for item in self.waiting(&store) {
            let at = item["at"].as_str().unwrap_or_default();
            if older(at, doctor::STUCK_WAITING_MS) {
                let kind = item["kind"].as_str().unwrap_or("item").to_owned();
                *waiting.entry(kind).or_default() += 1;
            }
        }
        found.waiting = waiting.into_iter().collect();
        doctor::bots(&found)
    }

    /// The summary of the last `days` days.
    pub fn metrics(&self, days: u32) -> Result<metrics::Summary, ServiceError> {
        let window = Window::ending(self.now(), days);
        let (bots, _) = registry::list(&self.home)?;
        let mut all = Collector::new(window, bots.iter().map(|bot| bot.id.as_str()));
        {
            let store = self.store();
            for bot in &bots {
                for entry in self.timeline.entries(&bot_conv(&bot.id))? {
                    all.entry(&bot.id, &entry);
                }
            }
            for room in store.rooms.list() {
                for entry in self.timeline.entries(&room_conv(&room.id))? {
                    all.room_entry(&entry);
                }
            }
            store.tasks.all().for_each(|task| all.task(task));
            store.routines.all_runs().for_each(|run| all.run(run));
            store.drafts.all().for_each(|draft| all.draft(draft));
        }
        for record in self.audit.all()? {
            all.audit(&record);
        }
        let state = self.home.state_dir();
        for bot in &bots {
            // A history that cannot be read counts as none: the rest is still told.
            for visit in self
                .browser
                .history(&bot.id, ALL_VISITS)
                .unwrap_or_default()
            {
                all.visit(&bot.id, &visit);
            }
            let log = state.join("messages").join(format!("{}.jsonl", bot.id));
            let chat = state.join("timeline").join(format!("bot-{}.jsonl", bot.id));
            all.bot_bytes(
                &bot.id,
                metrics::file_bytes(&log) + metrics::file_bytes(&chat),
                metrics::dir_bytes(&state.join("browser").join(&bot.id)),
            );
        }
        let logs = ["messages", "timeline", "rooms"];
        all.storage(
            logs.iter()
                .map(|dir| metrics::dir_bytes(&state.join(dir)))
                .sum(),
            metrics::dir_bytes(&state.join("blobs")),
            metrics::dir_bytes(&state.join("browser")),
        );
        Ok(all.finish())
    }
}
