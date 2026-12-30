//! The connector broker: every call of a plugin's tool passes here (see
//! `connectors` for what a plugin is, and `connectors::mcp` for how its
//! server is spoken to).
//!
//! A bot calls `<plugin>__<tool>`. In this order: who asks (the bot, by where
//! the request comes from), whether the plugin is turned on for that bot and
//! connected, what the tool's grade lets it do, the call itself, and the
//! answer made into marked, masked and bounded data.
//!
//! | Grade | What happens |
//! | --- | --- |
//! | `read`, `draft` | run at once |
//! | `write` | the safety review decides (`review`): the person's rules, then the reviewer; what it is not sure of waits at a card |
//! | `destroy` | a card each time; no rule allows it |
//! | `ask` (nobody graded the tool yet) | a card each time, unless a rule of the person's allows it |
//! | `send`, `blocked` | not offered to a bot, and refused when one calls it |
//!
//! In a turn that somebody outside began, nothing that changes anything
//! runs, and reading runs only where the person allowed that for the plugin.
//!
//! Connecting, grading and turning a plugin on for a bot are the person's
//! alone. No request here carries a secret: tokens are in the vault, put
//! there by the command line, and taken out only to start a server or to
//! sign a request to one.

use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::{HERDR, Params, Reply, Service, ServiceError, to_json};
use crate::audit;
use crate::cards;
use crate::config::BotConfig;
use crate::connectors::mcp::{Client, McpError};
use crate::connectors::{
    self, Auth, AuthKind, Connector, GRADES, Grade, Kind, Manifest, Plugin, Plugins, Policy,
    Status, ToolInfo, Transport, Variable, builtin, result, secret_name, split_name, tool_name,
};
use crate::core::{BOT_LABEL, TASK_LABEL};
use crate::guard;
use crate::registry;
use crate::review::{self, Opinion, Outcome};
use crate::settings::Settings;
use crate::store::{Kind as MessageKind, NewMessage, new_id};
use crate::tasks::Task;
use crate::time;
use crate::work;
use crate::timeline::{Kind as EntryKind, MAX_APPROVAL_BYTES, NewEntry, bot_conv, clip_value};

/// With more tools than this, a bot is not listed them one by one: it looks
/// them up with `find_tool` and calls them with `use_tool`.
pub const MANY_TOOLS: usize = 40;
/// So many tools `find_tool` answers with at most.
const MAX_FOUND: usize = 10;
/// What a tool is called with, at most.
const MAX_ARGUMENT_BYTES: usize = 256 * 1024;
/// How long a card waits for the person, and how long their yes to a call
/// that nobody waited for any more holds.
const APPROVAL_MS: u64 = 60 * 60 * 1000;
/// How often the reviewing model is asked about connector calls in one turn.
const MAX_REVIEWS: u32 = 40;
/// The name of the daemon's tools at a harness: what the person's rules name.
const OWN_TOOLS: &str = "mcp__herdr__";
/// The tools of the daemon's own that end here. A harness that asks whether
/// it may call one is told yes: the broker decides when it is called.
pub(super) const BROKERED: [&str; 3] = ["find_tool", "use_tool", "connect_app"];

/// Whether `name`, a tool of the daemon's as a harness has it, is decided
/// about by the broker.
pub(super) fn brokered(name: &str) -> bool {
    BROKERED.contains(&name) || split_name(name).is_some() || super::browser::is_tool(name)
}

#[derive(Clone, Debug, PartialEq)]
enum Said {
    Pending,
    Allowed,
    Denied(Option<String>),
}

/// A call that waits for the person's word, at a card in the bot's chat.
#[derive(Clone, Debug, Serialize)]
struct Waiting {
    id: String,
    /// The bot in whose chat the card is: the one that calls, or the one
    /// whose subagent does.
    bot: String,
    /// The subagent that calls, and what its job is called.
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subagent: Option<String>,
    /// The whole name, `<plugin>__<tool>`.
    tool: String,
    args: Value,
    /// Why it was passed on to the person.
    review: Value,
    /// For a call of a connected app: its plugin, its tool and the grade.
    #[serde(skip_serializing_if = "Value::is_null")]
    connector: Value,
    /// For a step in the bot's browser: the page and the element (see `browser`).
    #[serde(skip_serializing_if = "Value::is_null")]
    browser: Value,
    at: String,
    #[serde(skip)]
    at_ms: u64,
    #[serde(skip)]
    turn: Option<String>,
    #[serde(skip)]
    fingerprint: u64,
    #[serde(skip)]
    said: Said,
    /// How many calls wait for the answer right now.
    #[serde(skip)]
    waiters: u32,
    #[serde(skip)]
    told: bool,
}

/// The person allowed a call after the bot stopped waiting for it: the same
/// call, made once more, runs once.
struct Grant {
    /// Who may make the call: a bot, or a subagent by its job's id.
    bot: String,
    fingerprint: u64,
    until_ms: u64,
}

/// A card of `connect_app`: its entry in the chat, and what it asks the person to do.
type Asked = (String, &'static str);

#[derive(Default)]
pub(super) struct Connectors {
    /// Held while a plugin's files, or the plugins of a bot, are read, changed and written.
    pub(super) changing: Mutex<()>,
    /// The sign-in of each plugin that is under way, or the last that ended (see `signin`).
    pub(super) signins: Mutex<HashMap<String, Arc<super::signin::Run>>>,
    /// When the token of a plugin was last renewed.
    pub(super) renewed: Mutex<HashMap<String, Instant>>,
    /// The servers that are spoken to now, by plugin.
    clients: Mutex<HashMap<String, Arc<Client>>>,
    /// Held per plugin while its server is started, so that two calls start one.
    starting: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    waiting: Mutex<Vec<Waiting>>,
    decided: Condvar,
    grants: Mutex<Vec<Grant>>,
    /// What the person refused: the bot, its turn, and the call. The same again is not asked again.
    denied: Mutex<Vec<(String, Option<String>, u64)>>,
    /// How often the reviewer was asked, by bot and turn.
    reviews: Mutex<HashMap<(String, Option<String>), u32>>,
    /// The cards of `connect_app` that are not settled: (bot, plugin) and the entry.
    cards: Mutex<HashMap<(String, String), Asked>>,
}

/// What the grade and the turn say about a call, before anything is asked.
enum Step {
    Run,
    Refuse(&'static str, String),
    /// The person decides, at a card that says why.
    Ask {
        by: &'static str,
        reason: String,
        rule: Option<String>,
    },
}

fn invalid(message: impl Into<String>) -> ServiceError {
    ServiceError::new("invalid", message)
}

fn not_found(id: &str) -> ServiceError {
    ServiceError::new(
        "not_found",
        format!("there is no plugin {id:?}; see connector list"),
    )
}

/// A line that can be shown and recorded: one line, with nothing in it that
/// looks like a secret or is one of the vault's.
pub(super) fn shown(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    crate::vault::hide(&guard::mask(&line))
}

/// The names of what a tool was given, for the record: never the values.
fn keys(args: &Value) -> String {
    let names: Vec<_> = args
        .as_object()
        .into_iter()
        .flatten()
        .map(|(name, _)| name.chars().take(40).collect::<String>())
        .take(12)
        .collect();
    match names.is_empty() {
        true => "nothing".into(),
        false => names.join(", "),
    }
}

impl Service {
    pub(super) fn plugins(&self) -> Plugins {
        Plugins::new(&self.home).with(self.options.connector_endpoints.clone())
    }

    pub(super) fn plugin(&self, id: &str) -> Result<Plugin, ServiceError> {
        connectors::validate_id(id)?;
        self.plugins().load(id).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => not_found(id),
            _ => e.into(),
        })
    }

    /// A server's error as the caller is told it. Never with a secret: a
    /// server may repeat what it was sent.
    fn mcp_failed(&self, plugin: &Plugin, error: &McpError) -> ServiceError {
        ServiceError::new(
            error.code(),
            shown(&format!("{}: {error}", plugin.manifest.name)),
        )
    }

    /// The names of the plugin's secrets that are not in the vault.
    fn missing_secrets(&self, plugin: &Plugin) -> Result<Vec<String>, ServiceError> {
        let needed = plugin.connector.secrets();
        if needed.is_empty() {
            return Ok(Vec::new());
        }
        let stored = self.vault.names()?;
        Ok(needed
            .into_iter()
            .filter(|name| !stored.iter().any(|known| known == name))
            .map(str::to_owned)
            .collect())
    }

    pub(super) fn secret(&self, plugin: &Plugin, name: &str) -> Result<String, ServiceError> {
        self.vault.get(name)?.ok_or_else(|| {
            let error = format!("{} is not signed in: the secret {name} is not in the vault. Connect it again (connector connect {})", plugin.manifest.name, plugin.id());
            ServiceError::new("missing_secret", error)
        })
    }

    /// The connection to the plugin's server: the one there is, or a new one.
    /// What is held while a plugin's server is started or its token renewed.
    pub(super) fn connector_starting(&self, id: &str) -> Arc<Mutex<()>> {
        self.connectors
            .starting
            .lock()
            .unwrap()
            .entry(id.to_owned())
            .or_default()
            .clone()
    }

    fn connector_client(&self, plugin: &Plugin) -> Result<Arc<Client>, ServiceError> {
        let id = plugin.id();
        let starting = self.connector_starting(id);
        let _starting = starting.lock().unwrap();
        // A token that is about to end is renewed first, and the connection
        // that was made with the old one is not used again.
        if self.renew_if_due(plugin)? {
            self.connector_hang_up(id);
        }
        if let Some(client) = self
            .connectors
            .clients
            .lock()
            .unwrap()
            .get(id)
            .filter(|client| client.alive())
        {
            return Ok(client.clone());
        }
        let connector = &plugin.connector;
        let token = self.token_for(plugin)?;
        let limits = self.options.connector_limits;
        let started = match connector.transport {
            Transport::Http => {
                let headers: Vec<_> = connector
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                Client::http(
                    connector.url.as_deref().unwrap_or_default(),
                    &headers,
                    token,
                    limits,
                )
            }
            Transport::Stdio => {
                let mut env = Vec::new();
                for variable in &connector.env {
                    let value = match (&variable.value, &variable.secret) {
                        (Some(value), _) => value.clone(),
                        (None, Some(name)) => self.secret(plugin, name)?,
                        (None, None) => continue,
                    };
                    env.push((variable.name.clone(), value));
                }
                // Its own token, for its own process only.
                if let (Some(name), Some(token)) = (&connector.auth.env, token) {
                    env.push((name.clone(), token));
                }
                Client::stdio(&connector.command, &env, limits)
            }
            Transport::Builtin => {
                let error = format!(
                    "this version of Nightherd has no adapter {:?}",
                    connector.adapter.as_deref().unwrap_or_default()
                );
                return Err(ServiceError::new("no_backend", error));
            }
        };
        let client = Arc::new(started.map_err(|e| self.mcp_failed(plugin, &e))?);
        let used = connector.secrets();
        if !used.is_empty() {
            self.audited(
                audit::DAEMON,
                None,
                "secret",
                format!("connector {id}: {}", used.join(", ")),
                "used",
            );
        }
        self.connectors
            .clients
            .lock()
            .unwrap()
            .insert(id.to_owned(), client.clone());
        Ok(client)
    }

    /// Ends the connection to a plugin's server, if there is one.
    pub(super) fn connector_hang_up(&self, id: &str) {
        let client = self.connectors.clients.lock().unwrap().remove(id);
        if let Some(client) = client {
            client.close();
        }
    }

    /// Calls a tool of the plugin's server, and makes its answer data.
    /// `by_person`: the person decided this very call themselves, so a
    /// server that asks whether it is meant is told yes.
    fn connector_run(
        &self,
        plugin: &Plugin,
        tool: &str,
        args: &Value,
        by_person: bool,
    ) -> Result<Value, ServiceError> {
        let called = self.connector_call_server(plugin, tool, args, by_person);
        match called {
            Ok(answer) => Ok(result::clean(plugin.id(), tool, &answer)),
            Err(Reached::No(e)) => Err(e),
            Err(Reached::Maybe(e)) => Err(self.mcp_failed(plugin, &e)),
        }
    }

    /// The call itself. A token that the server no longer takes is renewed
    /// once, where the plugin signs in with the browser: the server refused
    /// the call, so it did nothing, and the call is made once more.
    pub(super) fn connector_call_server(
        &self,
        plugin: &Plugin,
        tool: &str,
        args: &Value,
        by_person: bool,
    ) -> Result<Value, Reached> {
        let renews = plugin.connector.auth.kind == AuthKind::Oauth;
        let mut again = renews;
        loop {
            let began = Instant::now();
            let client = self.connector_client(plugin).map_err(Reached::No)?;
            let called = client.call_decided(tool, args, by_person);
            if !client.alive() {
                self.connector_hang_up(plugin.id());
            }
            match called {
                Ok(answer) => return Ok(answer),
                Err(McpError::Unauthorized) if again => {
                    again = false;
                    self.connector_hang_up(plugin.id());
                    self.renew_after_refusal(plugin, began).map_err(Reached::No)?;
                }
                Err(McpError::Unauthorized) => {
                    if !renews {
                        self.connector_problem(plugin.id(), "the server did not take the sign-in");
                    }
                    return Err(Reached::No(self.mcp_failed(plugin, &McpError::Unauthorized)));
                }
                // Its own no to the request: nothing happened.
                Err(e @ McpError::Rpc { .. }) => return Err(Reached::No(self.mcp_failed(plugin, &e))),
                Err(e) => return Err(Reached::Maybe(e)),
            }
        }
    }

    /// Writes down why a plugin does not work, for the person's list.
    pub(super) fn connector_problem(&self, id: &str, problem: &str) {
        let _changing = self.connectors.changing.lock().unwrap();
        let Ok(mut plugin) = self.plugins().load(id) else {
            return;
        };
        plugin.status.problem = Some(shown(problem));
        let _ = self.plugins().save_status(id, &plugin.status);
    }

    /// The bots that have the plugin turned on.
    fn bots_with(&self, id: &str) -> Vec<String> {
        let bots = registry::list(&self.home)
            .map(|(bots, _)| bots)
            .unwrap_or_default();
        bots.into_iter()
            .filter(|bot| bot.plugins.iter().any(|plugin| plugin == id))
            .map(|bot| bot.id)
            .collect()
    }

    pub(super) fn plugin_json(&self, plugin: &Plugin) -> Result<Value, ServiceError> {
        let missing = self.missing_secrets(plugin)?;
        let secrets: Vec<_> = plugin
            .connector
            .secrets()
            .into_iter()
            .map(|name| json!({ "name": name, "stored": !missing.iter().any(|one| one == name) }))
            .collect();
        let graded = plugin
            .status
            .tools
            .iter()
            .map(|tool| plugin.policy.grade(&tool.name));
        let unconfirmed = graded.filter(|(_, confirmed)| !confirmed).count();
        Ok(json!({
            "id": plugin.id(), "name": plugin.manifest.name, "description": plugin.manifest.description, "kind": plugin.manifest.kind,
            "transport": plugin.connector.transport, "place": plugin.connector.place(), "auth": plugin.connector.auth.kind,
            "connected": plugin.status.connected, "connected_at": plugin.status.connected_at, "problem": plugin.status.problem,
            "server": plugin.status.server, "tools": plugin.status.tools.len(), "offered": plugin.offered().count(),
            "unconfirmed": unconfirmed, "default_grade": plugin.policy.default_grade, "outside_reads": plugin.policy.outside_reads,
            "secrets": secrets, "bots": self.bots_with(plugin.id()),
            "installed": self.plugins().exists(plugin.id()), "needs_signin": plugin.needs_signin(), "signin": self.signin_json(plugin)?,
            "setup": builtin_of(plugin).and_then(builtin::setup), "sends": builtin_of(plugin).and_then(builtin::sender).map(|sender| sender.kind),
        }))
    }

    // The person's

    pub(super) fn connector_list(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let (plugins, problems) = self.plugins().list()?;
        let plugins = plugins
            .iter()
            .map(|plugin| self.plugin_json(plugin))
            .collect::<Result<Vec<_>, _>>()?;
        let problems: Vec<_> = problems
            .into_iter()
            .map(|(id, error)| json!({ "id": id, "error": error }))
            .collect();
        // What comes with Nightherd and was not touched yet: there to connect.
        let available: Vec<_> = self.plugins().available().iter().map(|plugin| {
            json!({
                "id": plugin.id(), "name": plugin.manifest.name, "description": plugin.manifest.description, "kind": plugin.manifest.kind,
                "auth": plugin.connector.auth.kind, "place": plugin.connector.place(), "setup": builtin::setup(plugin.id()),
            })
        }).collect();
        Ok(json!({ "plugins": plugins, "problems": problems, "available": available }))
    }

    pub(super) fn connector_show(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let plugin = self.plugin(&params.text("id")?)?;
        Ok(json!({ "plugin": self.plugin_json(&plugin)? }))
    }

    /// Adds an MCP server of the person's own: at a URL, or a program.
    pub(super) fn connector_add(&self, params: Params) -> Reply {
        params.only(&[
            "id",
            "name",
            "description",
            "url",
            "command",
            "env",
            "secret_env",
            "headers",
            "auth",
            "token_env",
            "caller",
        ])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        connectors::validate_id(&id)?;
        let url = params.optional::<String>("url")?;
        let command = params
            .optional::<Vec<String>>("command")?
            .unwrap_or_default();
        let transport = match (&url, command.is_empty()) {
            (Some(_), true) => Transport::Http,
            (None, false) => Transport::Stdio,
            _ => {
                return Err(invalid(
                    "a server is at a url, or it is a command to run: say one of the two",
                ));
            }
        };
        let mut env = Vec::new();
        for (name, value) in params
            .optional::<std::collections::BTreeMap<String, String>>("env")?
            .unwrap_or_default()
        {
            env.push(Variable {
                name,
                value: Some(value),
                secret: None,
            });
        }
        for name in params
            .optional::<Vec<String>>("secret_env")?
            .unwrap_or_default()
        {
            let secret = secret_name(&id, &format!("env.{name}"));
            env.push(Variable {
                name,
                value: None,
                secret: Some(secret),
            });
        }
        let kind = match params.optional::<String>("auth")?.as_deref() {
            None | Some("none") => AuthKind::None,
            Some("bearer") => AuthKind::Bearer,
            Some("oauth") => {
                return Err(invalid(
                    "signing in through the browser is for the apps that come with Nightherd; a server of your own takes a token (bearer) or none",
                ));
            }
            Some(other) => return Err(invalid(format!("auth is none or bearer, not {other:?}"))),
        };
        let token_env = params.optional::<String>("token_env")?;
        let auth = Auth {
            kind,
            secret: (kind == AuthKind::Bearer).then(|| secret_name(&id, "token")),
            env: token_env.filter(|_| transport == Transport::Stdio && kind == AuthKind::Bearer),
            ..Auth::default()
        };
        let connector = Connector {
            id: id.clone(),
            transport,
            url: url.map(|url| connectors::validate_url(&url)).transpose()?,
            command,
            env,
            headers: params.optional("headers")?.unwrap_or_default(),
            adapter: None,
            auth,
            extra: Default::default(),
        };
        connector.validate()?;
        let name = params
            .optional::<String>("name")?
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        let manifest = Manifest {
            id: id.clone(),
            name: name.unwrap_or_else(|| id.clone()),
            version: None,
            description: params
                .optional::<String>("description")?
                .map(|text| shown(text.trim()))
                .filter(|text| !text.is_empty()),
            author: None,
            license: None,
            kind: Kind::Custom,
            created_at: Some(time::rfc3339(self.now())),
            extra: Default::default(),
        };
        let plugin = Plugin {
            manifest,
            connector,
            policy: Policy::default(),
            status: Status::default(),
        };
        {
            let _changing = self.connectors.changing.lock().unwrap();
            if self.plugins().exists(&id) {
                return Err(ServiceError::new(
                    "conflict",
                    format!(
                        "there is a plugin {id:?} already; remove it first, or pick another id"
                    ),
                ));
            }
            self.plugins().save(&plugin)?;
        }
        let place = match transport {
            Transport::Stdio => plugin.connector.command[0].clone(),
            _ => plugin.connector.place(),
        };
        self.audited(
            audit::PERSON,
            None,
            "connector",
            format!("{id}: {} {place}", transport.word()),
            "added",
        );
        Ok(json!({ "plugin": self.plugin_json(&plugin)? }))
    }

    /// Reaches the server, takes its list of tools, and from then on offers
    /// them to the bots that have the plugin. The first time, the main bot
    /// gets it.
    pub(super) fn connector_connect(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let (plugin, enabled) = self.connect_now(&id)?;
        Ok(json!({ "plugin": self.plugin_json(&plugin)?, "enabled_for": enabled }))
    }

    /// Connects `id` with what is in the vault: the plugin as it is then,
    /// and the bots that got it by that.
    pub(super) fn connect_now(&self, id: &str) -> Result<(Plugin, Vec<String>), ServiceError> {
        let id = id.to_owned();
        let plugin = self.plugin(&id)?;
        let missing = self.missing_secrets(&plugin)?;
        if !missing.is_empty() && plugin.connector.auth.kind == AuthKind::Oauth {
            let error = format!(
                "{} is signed in to with your browser first: connector connect {id}",
                plugin.manifest.name
            );
            return Err(ServiceError::new("missing_secret", error));
        }
        if !missing.is_empty() {
            let error = format!(
                "{} needs {} in the vault first. connector connect {id} reads a token from standard input, and connector secret {id} <VARIABLE> a variable's value",
                plugin.manifest.name,
                missing.join(", ")
            );
            return Err(ServiceError::new("missing_secret", error));
        }
        // With what is in the vault now, not with what an earlier start read.
        self.connector_hang_up(&id);
        let listed = self.connector_client(&plugin).and_then(|client| {
            let tools = client.tools().map_err(|e| self.mcp_failed(&plugin, &e))?;
            Ok((client.server(), tools))
        });
        let (server, listed) = match listed {
            Ok(listed) => listed,
            Err(e) => {
                self.connector_hang_up(&id);
                self.connector_problem(&id, &e.message);
                self.audited(
                    audit::PERSON,
                    None,
                    "connector",
                    format!("{id}: {}", e.code),
                    "failed",
                );
                return Err(e);
            }
        };
        let (tools, skipped) = connectors::kept_tools(&listed);
        let now = time::rfc3339(self.now());
        let (plugin, first) = {
            let _changing = self.connectors.changing.lock().unwrap();
            let mut plugin = self.plugin(&id)?;
            let first = plugin.status.connected_at.is_none();
            plugin.status = Status {
                connected: true,
                connected_at: Some(now.clone()),
                problem: None,
                server: Some(shown(&server)).filter(|server| !server.is_empty()),
                tools_at: Some(now),
                tools,
                skipped,
                signin: plugin.status.signin.take(),
            };
            self.plugins().save_status(&id, &plugin.status)?;
            (plugin, first)
        };
        self.audited(
            audit::PERSON,
            None,
            "connector",
            format!("{id}: {} tools", plugin.status.tools.len()),
            "connected",
        );
        // What the person connects, their main bot has: the others get what they are given.
        let mut enabled = Vec::new();
        if let Some(primary) = self.primary().filter(|_| first)
            && self.set_plugin(&primary, &id, true)?
        {
            enabled.push(primary);
        }
        self.connect_cards_settle(&id);
        Ok((plugin, enabled))
    }

    /// Signs out: the connection ends, its tools are offered to nobody, and
    /// its secrets leave the vault unless the person keeps them.
    pub(super) fn connector_disconnect(&self, params: Params) -> Reply {
        params.only(&["id", "keep_secrets", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let keep = params.flag("keep_secrets")?;
        let plugin = {
            let _changing = self.connectors.changing.lock().unwrap();
            let mut plugin = self.plugin(&id)?;
            plugin.status.connected = false;
            plugin.status.problem = None;
            if !keep {
                plugin.status.signin = None;
            }
            self.plugins().save_status(&id, &plugin.status)?;
            plugin
        };
        self.signin_cancel(&id);
        self.connector_hang_up(&id);
        self.connector_approvals_drop(|waiting| {
            split_name(&waiting.tool).is_some_and(|(plugin, _)| plugin == id)
        });
        let deleted = if keep {
            Vec::new()
        } else {
            self.forget_secrets(&id)?
        };
        self.audited(audit::PERSON, None, "connector", id.clone(), "disconnected");
        Ok(json!({ "plugin": self.plugin_json(&plugin)?, "secrets_deleted": deleted }))
    }

    /// Takes every secret of the plugin out of the vault; their names.
    fn forget_secrets(&self, id: &str) -> Result<Vec<String>, ServiceError> {
        // A home that never had a vault is not given one for this.
        if !self.home.state_dir().join("vault").is_dir() {
            return Ok(Vec::new());
        }
        let mut deleted = Vec::new();
        // The client that several built-in plugins sign in with goes with
        // the last of them that is signed in.
        let (client_id, client_secret) = builtin::client_names(id);
        let stored = self.vault.names()?;
        let shared = builtin::is_builtin(id)
            && builtin::same_client(id)
                .iter()
                .all(|other| !stored.contains(&secret_name(other, "token")));
        for name in stored.into_iter().filter(|name| {
            connectors::is_secret_of(id, name)
                || (shared && (*name == client_id || *name == client_secret))
        }) {
            if self.vault.delete(&name)? {
                self.audited(audit::PERSON, None, "secret", name.clone(), "deleted");
                deleted.push(name);
            }
        }
        Ok(deleted)
    }

    pub(super) fn connector_remove(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        connectors::validate_id(&id)?;
        if !self.plugins().exists(&id) {
            return Err(not_found(&id));
        }
        self.signin_cancel(&id);
        self.connector_hang_up(&id);
        self.connector_approvals_drop(|waiting| {
            split_name(&waiting.tool).is_some_and(|(plugin, _)| plugin == id)
        });
        let deleted = self.forget_secrets(&id)?;
        let bots = self.bots_with(&id);
        for bot in &bots {
            self.set_plugin(bot, &id, false)?;
        }
        {
            let _changing = self.connectors.changing.lock().unwrap();
            self.plugins().remove(&id)?;
        }
        self.connectors
            .cards
            .lock()
            .unwrap()
            .retain(|(_, plugin), _| *plugin != id);
        self.audited(audit::PERSON, None, "connector", id.clone(), "removed");
        Ok(json!({ "removed": id, "secrets_deleted": deleted, "bots": bots }))
    }

    /// The plugin's tools with what each may do. `refresh` asks the server again.
    pub(super) fn connector_tools(&self, params: Params) -> Reply {
        params.only(&["id", "refresh", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let mut plugin = self.plugin(&id)?;
        if params.flag("refresh")? {
            if !plugin.status.connected {
                return Err(ServiceError::new(
                    "not_connected",
                    format!(
                        "{} is not connected: connector connect {id}",
                        plugin.manifest.name
                    ),
                ));
            }
            let listed = self
                .connector_client(&plugin)?
                .tools()
                .map_err(|e| self.mcp_failed(&plugin, &e))?;
            let (tools, skipped) = connectors::kept_tools(&listed);
            let _changing = self.connectors.changing.lock().unwrap();
            plugin = self.plugin(&id)?;
            plugin.status.tools = tools;
            plugin.status.skipped = skipped;
            plugin.status.tools_at = Some(time::rfc3339(self.now()));
            self.plugins().save_status(&id, &plugin.status)?;
        }
        let tools: Vec<_> = plugin.status.tools.iter().map(|tool| {
            let (grade, confirmed) = plugin.policy.grade(&tool.name);
            // What sends in the person's name with a plugin that comes with
            // Nightherd: it takes no grade but send and blocked.
            let sends = builtin_of(&plugin).and_then(|id| builtin::default_grade(id, &tool.name)) == Some(Grade::Send);
            json!({
                "name": tool.name, "call": tool_name(&id, &tool.name), "description": tool.description, "grade": grade,
                "confirmed": confirmed, "hint": tool.hint, "offered": grade.offered(), "sends": sends,
            })
        }).collect();
        Ok(json!({
            "id": id, "connected": plugin.status.connected, "tools": tools, "skipped": plugin.status.skipped, "tools_at": plugin.status.tools_at,
            "default_grade": plugin.policy.default_grade, "outside_reads": plugin.policy.outside_reads,
        }))
    }

    /// Says what a tool may do, what a tool counts as that nobody graded,
    /// or whether reading goes on in a turn that began outside.
    pub(super) fn connector_grade(&self, params: Params) -> Reply {
        params.only(&["id", "tool", "grade", "default", "outside_reads", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let grade = |name: &str| -> Result<Option<Grade>, ServiceError> {
            let Some(word) = params.optional::<String>(name)? else {
                return Ok(None);
            };
            Grade::parse(&word).map(Some).ok_or_else(|| {
                invalid(format!(
                    "a grade is one of {}, not {word:?}",
                    GRADES.join(", ")
                ))
            })
        };
        let (tool, graded, default) = (
            params.optional::<String>("tool")?,
            grade("grade")?,
            grade("default")?,
        );
        let outside = params.optional::<bool>("outside_reads")?;
        if tool.is_some() != graded.is_some() {
            return Err(invalid("a tool and its grade go together"));
        }
        if tool.is_none() && default.is_none() && outside.is_none() {
            return Err(invalid(
                "say a tool and its grade, a default, or outside_reads",
            ));
        }
        let _changing = self.connectors.changing.lock().unwrap();
        let mut plugin = self.plugin(&id)?;
        let mut said = Vec::new();
        if let (Some(tool), Some(grade)) = (tool, graded) {
            if !connectors::usable_tool_name(&tool) {
                return Err(invalid(format!("{tool:?} is no name of a tool")));
            }
            if !plugin.status.tools.is_empty()
                && !plugin.status.tools.iter().any(|known| known.name == tool)
            {
                return Err(ServiceError::new(
                    "not_found",
                    format!(
                        "{} has no tool {tool:?}; see connector tools {id}",
                        plugin.manifest.name
                    ),
                ));
            }
            // What sends in the person's name with a plugin that comes with
            // Nightherd is never made a bot's to call.
            if builtin_of(&plugin).and_then(|id| builtin::default_grade(id, &tool)) == Some(Grade::Send)
                && grade.offered()
            {
                return Err(invalid(format!(
                    "{tool} of {} sends in your name: it stays send (you send what a bot drafted), or is blocked",
                    plugin.manifest.name
                )));
            }
            let (before, confirmed) = plugin.policy.grade(&tool);
            let before = if confirmed {
                before.word()
            } else {
                "not graded"
            };
            said.push(format!("{tool} {before} -> {}", grade.word()));
            plugin.policy.tools.insert(tool, grade);
        }
        if let Some(default) = default {
            // A server of the person's own may list a new tool any day: what
            // nobody looked at never runs by itself.
            if plugin.manifest.kind == Kind::Custom
                && !matches!(default, Grade::Ask | Grade::Blocked)
            {
                return Err(invalid(
                    "what nobody graded of a server of your own is asked about (ask) or not offered (blocked); grade its tools one by one",
                ));
            }
            said.push(format!(
                "default {} -> {}",
                plugin.policy.default_grade.word(),
                default.word()
            ));
            plugin.policy.default_grade = default;
        }
        if let Some(outside) = outside {
            said.push(format!(
                "outside_reads {} -> {outside}",
                plugin.policy.outside_reads
            ));
            plugin.policy.outside_reads = outside;
        }
        self.plugins().save_policy(&id, &plugin.policy)?;
        let plugin = self.plugin(&id)?;
        self.audited(
            audit::PERSON,
            None,
            "permission",
            format!("connector {id}: {}", said.join(", ")),
            "changed",
        );
        Ok(json!({ "id": id, "policy": to_json(&plugin.policy)? }))
    }

    /// Turns a plugin on or off for a bot. `false` when it was so already.
    fn set_plugin(&self, bot: &str, id: &str, on: bool) -> Result<bool, ServiceError> {
        let _changing = self.connectors.changing.lock().unwrap();
        // Held as for every change of a bot's file.
        let store = self.store();
        let mut config = registry::load(&self.home, bot)?;
        let has = config.plugins.iter().any(|plugin| plugin == id);
        if has == on {
            return Ok(false);
        }
        match on {
            true => config.plugins.push(id.to_owned()),
            false => config.plugins.retain(|plugin| plugin != id),
        }
        config.plugins.sort();
        registry::update(&self.home, config, self.now())?;
        drop(store);
        let word = if on { "+" } else { "-" };
        self.audited(
            audit::PERSON,
            Some(bot),
            "permission",
            format!("plugins {word}{id}"),
            "changed",
        );
        Ok(true)
    }

    pub(super) fn connector_enable(&self, params: Params, on: bool) -> Reply {
        params.only(&["id", "bot", "caller"])?;
        self.person_only(&params)?;
        let (id, bot) = (params.text("id")?, params.text("bot")?);
        let plugin = self.plugin(&id)?;
        registry::load(&self.home, &bot)?;
        let changed = self.set_plugin(&bot, &id, on)?;
        if on {
            self.connect_cards_settle(&id);
        }
        Ok(
            json!({ "id": id, "bot": bot, "enabled": on, "changed": changed, "connected": plugin.status.connected }),
        )
    }

    /// The person calls a tool themselves. Nothing is asked: it is theirs.
    pub(super) fn connector_call(&self, params: Params) -> Reply {
        params.only(&["id", "tool", "arguments", "caller"])?;
        self.person_only(&params)?;
        let (id, tool) = (params.text("id")?, params.text("tool")?);
        let args = arguments(&params)?;
        let plugin = self.plugin(&id)?;
        if !plugin.usable() {
            return Err(ServiceError::new(
                "not_connected",
                format!(
                    "{} is not connected: connector connect {id}",
                    plugin.manifest.name
                ),
            ));
        }
        let (grade, _) = plugin.policy.grade(&tool);
        if grade == Grade::Blocked {
            return Err(ServiceError::new(
                "not_allowed",
                format!(
                    "{tool} is blocked; grade it otherwise first (connector grade {id} {tool} <grade>)"
                ),
            ));
        }
        let ran = self.connector_run(&plugin, &tool, &args, true);
        let outcome = if ran.is_ok() { "ran" } else { "failed" };
        self.audited(
            audit::PERSON,
            None,
            "connector",
            format!(
                "{} ({}) with {}",
                tool_name(&id, &tool),
                grade.word(),
                keys(&args)
            ),
            outcome,
        );
        Ok(json!({ "tool": tool_name(&id, &tool), "grade": grade, "result": ran? }))
    }

    // A bot's

    /// The bot a connector's tool is asked for. A subagent has none.
    fn connector_bot(&self, params: &Params) -> Result<BotConfig, ServiceError> {
        Ok(self.connector_caller(params)?.0)
    }

    /// The bot a call is for, and the subagent that makes it, if one does. A
    /// subagent has the apps that its job was given, of those that are
    /// turned on for its bot now, and none of the others: its bot's settings
    /// stand for it, with only these apps.
    fn connector_caller(&self, params: &Params) -> Result<(BotConfig, Option<Task>), ServiceError> {
        let Some((TASK_LABEL, id)) = self.owner(params)? else {
            return Ok((registry::load(&self.home, &params.text("bot")?)?, None));
        };
        let task = self.job_of(&id).map_err(|_| {
            let why = "connected apps are for bots, not for a subagent in a terminal; say in your report what should be looked up or done";
            ServiceError::new("not_allowed", why)
        })?;
        let mut config = registry::load(&self.home, &task.bot)?;
        config.plugins.retain(|app| task.plugins.contains(app));
        // It works where its job says, and goes as far as its job was allowed.
        config.autonomy = task.autonomy.unwrap_or(crate::config::Autonomy::Ask);
        config.working_directory = Some(task.working_directory.clone());
        Ok((config, Some(task)))
    }

    /// Who asks, for the record.
    pub(super) fn connector_actor(&self, params: &Params, bot: &str) -> String {
        match self.owner(params) {
            Ok(Some((BOT_LABEL, id))) => format!("bot:{id}"),
            Ok(Some((TASK_LABEL, id))) => format!("task:{id}"),
            // The person, for the bot.
            _ => format!("{} for {bot}", audit::PERSON),
        }
    }

    /// The tools of connected plugins that `bot` may see, each with its
    /// plugin and its grade.
    fn offered_to(&self, config: &BotConfig) -> Vec<(Plugin, ToolInfo, Grade)> {
        let mut offered = Vec::new();
        for id in &config.plugins {
            let Ok(plugin) = self.plugins().load(id) else {
                continue;
            };
            if !plugin.usable() {
                continue;
            }
            let tools: Vec<_> = plugin
                .offered()
                .map(|(tool, grade, _)| (tool.clone(), grade))
                .collect();
            offered.extend(
                tools
                    .into_iter()
                    .map(|(tool, grade)| (plugin.clone(), tool, grade)),
            );
        }
        offered
    }

    /// What a harness is listed: the connectors' tools of this bot, unless
    /// they are too many to list.
    pub(super) fn connector_offer(&self, params: Params) -> Reply {
        params.only(&["bot", "caller"])?;
        let config = self.connector_bot(&params)?;
        let offered = self.offered_to(&config);
        let many = offered.len() > MANY_TOOLS;
        let mut apps: Vec<Value> = Vec::new();
        for (plugin, _, _) in &offered {
            match apps.iter_mut().find(|app| app["id"] == plugin.id()) {
                Some(app) => app["tools"] = json!(app["tools"].as_u64().unwrap_or(0) + 1),
                None => apps
                    .push(json!({ "id": plugin.id(), "name": plugin.manifest.name, "tools": 1 })),
            }
        }
        let tools: Vec<_> = offered
            .iter()
            .filter(|_| !many)
            .map(|(plugin, tool, grade)| listed(plugin, tool, *grade))
            .collect();
        Ok(
            json!({ "bot": config.id, "tools": tools, "many": many, "count": offered.len(), "apps": apps }),
        )
    }

    /// `find_tool`: the tools that fit some words, with what each takes.
    pub(super) fn connector_find(&self, params: Params) -> Reply {
        params.only(&["bot", "query", "caller"])?;
        let config = self.connector_bot(&params)?;
        let query = params
            .optional::<String>("query")?
            .unwrap_or_default()
            .to_lowercase();
        let words: Vec<&str> = query
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        let offered = self.offered_to(&config);
        let total = offered.len();
        let mut found: Vec<(usize, Value)> = Vec::new();
        for (plugin, tool, grade) in &offered {
            let name = tool_name(plugin.id(), &tool.name).to_lowercase();
            let about = format!("{} {}", plugin.manifest.name, tool.description).to_lowercase();
            let score: usize = words
                .iter()
                .map(|word| {
                    3 * usize::from(name.contains(word)) + usize::from(about.contains(word))
                })
                .sum();
            if words.is_empty() || score > 0 {
                found.push((score, listed(plugin, tool, *grade)));
            }
        }
        found.sort_by_key(|one| std::cmp::Reverse(one.0));
        let matched = found.len();
        // All of them by name when nothing was asked for; else the best, with what they take.
        let tools: Vec<Value> = match words.is_empty() {
            true => found.into_iter().map(|(_, tool)| json!({ "name": tool["name"], "description": first_sentence(tool["description"].as_str().unwrap_or_default()) })).collect(),
            false => found.into_iter().take(MAX_FOUND).map(|(_, tool)| tool).collect(),
        };
        let apps: Vec<_> = config.plugins.iter().filter_map(|id| self.plugins().load(id).ok()).map(|plugin| json!({ "id": plugin.id(), "name": plugin.manifest.name, "connected": plugin.status.connected })).collect();
        Ok(
            json!({ "bot": config.id, "tools": tools, "matched": matched, "total": total, "apps": apps }),
        )
    }

    /// `connect_app`: a card that asks the person to connect a plugin, or to
    /// turn it on for this bot. Nothing is connected here and no secret taken.
    pub(super) fn connector_ask(&self, params: Params) -> Reply {
        params.only(&["bot", "app", "why", "caller"])?;
        // Which apps a bot has is between it and the person, not for a subagent to ask.
        if let Some((TASK_LABEL, _)) = self.owner(&params)? {
            let why = "a subagent has the apps that its job was given; say in your report which other one is needed";
            return Err(ServiceError::new("not_allowed", why));
        }
        let config = self.connector_bot(&params)?;
        let bot = config.id.clone();
        let app = params.text("app")?.trim().to_lowercase();
        let mut known = self.plugins().list()?.0;
        known.extend(self.plugins().available());
        let Some(plugin) = known
            .iter()
            .find(|plugin| plugin.id() == app || plugin.manifest.name.to_lowercase() == app)
        else {
            let names: Vec<_> = known.iter().map(Plugin::id).collect();
            let known = match names.is_empty() {
                true => "none is set up yet".to_owned(),
                false => format!("there are: {}", names.join(", ")),
            };
            let error = format!(
                "there is no app {app:?} to connect ({known}). Tell the person that they can add it in Nightherd, as an MCP server"
            );
            return Err(ServiceError::new("not_found", error));
        };
        let id = plugin.id().to_owned();
        let enabled = config.plugins.contains(&id);
        let needs = match (plugin.usable(), enabled) {
            (true, true) => return Ok(json!({ "bot": bot, "app": id, "state": "ready" })),
            (false, _) => "connect",
            (true, false) => "enable",
        };
        let key = (bot.clone(), id.clone());
        if let Some((entry, asked)) = self.connectors.cards.lock().unwrap().get(&key)
            && *asked == needs
        {
            return Ok(
                json!({ "bot": bot, "app": id, "state": needs, "entry": entry, "duplicate": true }),
            );
        }
        let why = params.optional::<String>("why")?.unwrap_or_default();
        let why: String = why
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(300)
            .collect();
        let what = match needs {
            "connect" => format!(
                "Connect {} so that {} can use it.",
                plugin.manifest.name, config.name
            ),
            _ => format!("Turn {} on for {}.", plugin.manifest.name, config.name),
        };
        let what = if why.is_empty() {
            what
        } else {
            format!("{what}\n{} says: {why}", config.name)
        };
        let card = cards::card(&json!({ "kind": "handoff", "to": "you", "what": what }))
            .map_err(invalid)?;
        let new = NewEntry {
            id: None,
            author: bot_conv(&bot),
            kind: EntryKind::Card,
            turn: self.active_turn(&bot),
            reply_to: None,
            body: json!({ "card": card, "connect": { "plugin": id, "name": plugin.manifest.name, "bot": bot, "needs": needs, "state": "pending" } }),
        };
        let Some(entry) = self.chat_add(&bot, new) else {
            return Err(ServiceError::new(
                "io",
                "the card could not be added to the chat",
            ));
        };
        self.connectors
            .cards
            .lock()
            .unwrap()
            .insert(key, (entry.id.clone(), needs));
        self.audited(
            &self.connector_actor(&params, &bot),
            Some(&bot),
            "connector",
            format!("{id}: asked the person to {needs} it"),
            "asked",
        );
        Ok(json!({ "bot": bot, "app": id, "state": needs, "entry": entry.id, "duplicate": false }))
    }

    /// The cards that asked for `id` are done once it is connected and on for
    /// the bot that asked.
    fn connect_cards_settle(&self, id: &str) {
        let Ok(plugin) = self.plugins().load(id) else {
            return;
        };
        let asked: Vec<_> = {
            let cards = self.connectors.cards.lock().unwrap();
            cards
                .iter()
                .filter(|((_, plugin), _)| plugin == id)
                .map(|((bot, _), (entry, _))| (bot.clone(), entry.clone()))
                .collect()
        };
        for (bot, entry) in asked {
            let on = registry::load(&self.home, &bot)
                .is_ok_and(|config| config.plugins.iter().any(|one| one == id));
            if !plugin.usable() || !on {
                continue;
            }
            let connect = json!({ "plugin": id, "name": plugin.manifest.name, "bot": bot, "needs": null, "state": "done" });
            self.chat_update(&bot, &entry, json!({ "connect": connect }));
            self.connectors
                .cards
                .lock()
                .unwrap()
                .remove(&(bot, id.to_owned()));
        }
    }

    /// A bot calls a connector's tool: `<plugin>__<tool>`.
    pub(super) fn connector_use(&self, params: Params) -> Reply {
        params.only(&["bot", "tool", "arguments", "caller"])?;
        let (config, job) = self.connector_caller(&params)?;
        let bot = config.id.as_str();
        let name = params.text("tool")?;
        let args = arguments(&params)?;
        let actor = self.connector_actor(&params, bot);
        let refuse = |code: &'static str, why: String| {
            self.audited(
                &actor,
                Some(bot),
                "connector",
                format!("{}: {why}", shown(&name)),
                "refused",
            );
            Err(ServiceError::new(code, why))
        };
        let Some((id, tool)) = split_name(&name) else {
            return Err(ServiceError::new(
                "not_found",
                format!(
                    "{name:?} is no tool of a connected app: those are named <app>__<tool>. find_tool lists them"
                ),
            ));
        };
        // 2. Turned on for this bot, and connected. What is not the bot's
        // is not told apart from what does not exist.
        let on = config.plugins.iter().any(|plugin| plugin == id);
        let plugin = match self.plugins().load(id) {
            Ok(plugin) if on => plugin,
            _ => {
                return refuse(
                    "not_allowed",
                    match &job {
                        Some(_) => format!("the app {id:?} is not among those your job was given. Say in your report what you need it for"),
                        None => format!("the app {id:?} is not turned on for you. Ask the person with connect_app if you need it"),
                    },
                );
            }
        };
        if !plugin.status.connected {
            return refuse(
                "not_connected",
                format!(
                    "{} is not connected. Ask the person with connect_app",
                    plugin.manifest.name
                ),
            );
        }
        if plugin.needs_signin() {
            return refuse(
                "not_connected",
                format!(
                    "{} has to be signed in to again by the person. Ask them with connect_app",
                    plugin.manifest.name
                ),
            );
        }
        if !plugin.status.tools.iter().any(|known| known.name == tool) {
            return Err(ServiceError::new(
                "not_found",
                format!(
                    "{} has no tool {tool:?}. find_tool lists what it has",
                    plugin.manifest.name
                ),
            ));
        }
        // 3. What its grade allows, in this turn.
        let (grade, confirmed) = plugin.policy.grade(tool);
        // A subagent's job is one piece of work from its start to its report,
        // and stays from outside if what began it was.
        let (turn, outside) = match &job {
            Some(job) => (Some(work::task(&job.id)), job.outside),
            None => (self.active_turn(bot), self.store().outside(bot)),
        };
        let summary = format!("{name} ({}) with {}", grade.word(), keys(&args));
        // The person's own yes to this very call, at a card.
        let mut by_person = false;
        // The run of a routine has no standing permission to change anything outside.
        let in_run = match &job {
            // Also a subagent that the bot started in such a run.
            Some(job) => job.in_routine(),
            None => self.turn_now(bot).1,
        };
        let step = self.connector_step(
            &config, &plugin, tool, &args, grade, confirmed, outside, &turn, in_run,
        );
        // What a page said in this turn decides nothing in an app either:
        // a change that would have run by itself waits for the person.
        let step = match step {
            Step::Run if job.is_none() && grade.changes() && self.page_seen(bot) => {
                let reason = super::browser::PAGE_SEEN.to_owned();
                self.audited(audit::DAEMON, Some(bot), "review", format!("{name}: {} (outside: {reason})", keys(&args)), "asked");
                Step::Ask { by: "outside", reason, rule: None }
            }
            step => step,
        };
        match step {
            Step::Run => {}
            Step::Refuse(code, why) => return refuse(code, why),
            Step::Ask { by, reason, rule } => {
                let review = match rule {
                    Some(rule) => json!({ "by": by, "reason": reason, "rule": rule }),
                    None => json!({ "by": by, "reason": reason }),
                };
                self.connector_wait(
                    &config,
                    job.as_ref(),
                    &actor,
                    &name,
                    &args,
                    grade,
                    turn.clone(),
                    review,
                    &summary,
                )?;
                by_person = true;
            }
        }
        // The service's own tool for drafts makes a draft here instead:
        // the person sees it in the chat, changes it, and sends it.
        if let Some(sender) = builtin_of(&plugin)
            .and_then(builtin::sender)
            .filter(|sender| sender.draft_tool == tool)
        {
            let drafted = self.connector_draft(&config, &plugin, &sender, &args, turn, outside);
            let outcome = if drafted.is_ok() { "drafted" } else { "failed" };
            self.audited(&actor, Some(bot), "connector", summary, outcome);
            return Ok(json!({ "tool": name, "grade": grade, "result": drafted? }));
        }
        // 4. The call, and 5. its answer as data.
        let ran = self.connector_run(&plugin, tool, &args, by_person);
        match &ran {
            Ok(_) => self.audited(&actor, Some(bot), "connector", summary, "ran"),
            Err(e) => self.audited(
                &actor,
                Some(bot),
                "connector",
                format!("{summary}: {}", e.code),
                "failed",
            ),
        }
        Ok(json!({ "tool": name, "grade": grade, "result": ran? }))
    }

    /// What is to happen with a call, as far as the grade, the turn, the
    /// person's rules and the safety review say.
    #[allow(clippy::too_many_arguments)]
    fn connector_step(
        &self,
        config: &BotConfig,
        plugin: &Plugin,
        tool: &str,
        args: &Value,
        grade: Grade,
        confirmed: bool,
        outside: bool,
        turn: &Option<String>,
        in_run: bool,
    ) -> Step {
        let bot = config.id.as_str();
        let app = &plugin.manifest.name;
        match grade {
            Grade::Send => {
                let why = format!(
                    "{tool} sends something in the person's name, so it is not yours to call. Prepare it with draft, or with a draft tool of {app}: the person sends it"
                );
                return Step::Refuse("not_allowed", why);
            }
            Grade::Blocked => {
                return Step::Refuse("not_allowed", format!("{tool} of {app} is blocked"));
            }
            _ => {}
        }
        // Somebody outside may have begun this turn: what they wrote decides nothing here.
        if outside {
            if grade.changes() {
                let why = format!(
                    "this turn began with a message from outside, and nothing is changed in {app} in such a turn. Tell the person what you would do"
                );
                return Step::Refuse("outside", why);
            }
            if !plugin.policy.outside_reads {
                let why = format!(
                    "this turn began with a message from outside, and {app} is not read in such a turn unless the person allows it for this app"
                );
                return Step::Refuse("outside", why);
            }
        }
        if matches!(grade, Grade::Read | Grade::Draft) {
            return Step::Run;
        }
        // The person's rules, and the review's own, under the name a harness has for the tool.
        let whole = format!("{OWN_TOOLS}{}", tool_name(plugin.id(), tool));
        let cwd = config
            .working_directory
            .clone()
            .or_else(|| self.home.bot(bot).ok().map(|paths| paths.dir));
        let (Some(cwd), Ok(places)) = (cwd, review::Places::of(&self.home, bot)) else {
            return Step::Ask {
                by: "fixed",
                reason: "This bot's settings cannot be read, so this waits for you.".into(),
                rule: None,
            };
        };
        let asked = review::Asked {
            bot,
            tool: &whole,
            args,
            cwd: &cwd,
            places: &places,
            autonomy: config.autonomy,
            outside,
            coding: Settings::load(&self.home)
                .is_ok_and(|settings| settings.coding.agent.is_some()),
        };
        let verdict = review::decide(&asked, &review::load(&self.home));
        let noted = |outcome: &str, by: &str, reason: &str| {
            let summary = format!(
                "{}: {} ({by}: {reason})",
                tool_name(plugin.id(), tool),
                keys(args)
            );
            self.audited(audit::DAEMON, Some(bot), "review", summary, outcome);
        };
        let by_rule = verdict.by == review::By::Rule;
        match (grade, verdict.outcome) {
            (_, Outcome::Deny) => {
                noted("denied", verdict.by.word(), &verdict.reason);
                Step::Refuse(
                    "denied",
                    format!("refused: {} Do not try it another way", verdict.reason),
                )
            }
            // What cannot be taken back is asked about each time: no rule allows it.
            (Grade::Destroy, _) => {
                let reason =
                    format!("{tool} of {app} cannot be taken back. That always waits for you.");
                noted("asked", "fixed", &reason);
                Step::Ask {
                    by: "fixed",
                    reason,
                    rule: None,
                }
            }
            // A routine runs by itself, with nobody there: no rule and no
            // review lets it change something outside. It prepares a draft,
            // or the person says yes to this very call.
            (_, _) if in_run => {
                let reason = format!(
                    "A routine runs by itself and has no standing permission to change anything in {app}, so {tool} waits for you."
                );
                noted("asked", "fixed", &reason);
                Step::Ask {
                    by: "fixed",
                    reason,
                    rule: None,
                }
            }
            (_, Outcome::Allow) if by_rule => {
                noted("allowed", verdict.by.word(), &verdict.reason);
                Step::Run
            }
            (_, Outcome::Ask) if by_rule => {
                noted("asked", verdict.by.word(), &verdict.reason);
                Step::Ask {
                    by: "rule",
                    reason: verdict.reason,
                    rule: verdict.rule,
                }
            }
            // Nobody said what this tool does. What its server says of it is no reason to run it.
            (Grade::Ask, _) => {
                let reason = match confirmed {
                    true => format!("You said that {tool} of {app} waits for you each time."),
                    false => format!(
                        "Nobody said yet what {tool} of {app} may do, so it waits for you. Grade it to have it run by itself."
                    ),
                };
                noted("asked", "fixed", &reason);
                Step::Ask {
                    by: "fixed",
                    reason,
                    rule: None,
                }
            }
            (_, Outcome::Allow) => {
                noted("allowed", verdict.by.word(), &verdict.reason);
                Step::Run
            }
            (_, Outcome::Ask) => {
                noted("asked", verdict.by.word(), &verdict.reason);
                Step::Ask {
                    by: verdict.by.word(),
                    reason: verdict.reason,
                    rule: verdict.rule,
                }
            }
            (_, Outcome::Review) => {
                let reviews = {
                    let mut reviews = self.connectors.reviews.lock().unwrap();
                    if reviews.len() > 256 {
                        reviews.clear();
                    }
                    let count = reviews.entry((bot.to_owned(), turn.clone())).or_default();
                    *count += 1;
                    *count
                };
                if reviews > MAX_REVIEWS {
                    let reason = format!(
                        "The safety review looked at {MAX_REVIEWS} things in this turn already, so this waits for you."
                    );
                    noted("asked", "reviewer", &reason);
                    return Step::Ask {
                        by: "reviewer",
                        reason,
                        rule: None,
                    };
                }
                // Whether it is what the person asked for, and easy to undo. This
                // thread answers one request, so nobody else waits for the model.
                let (said, from) = self.person_said(bot, turn.as_deref());
                let request = review::Request::new(said, from, &whole, args, &cwd);
                match self.options.reviewer.review(&request) {
                    Opinion::Allow(reason) => {
                        noted("allowed", "reviewer", &reason);
                        Step::Run
                    }
                    Opinion::Ask(reason) => {
                        noted("asked", "reviewer", &reason);
                        Step::Ask {
                            by: "reviewer",
                            reason,
                            rule: None,
                        }
                    }
                }
            }
        }
    }

    /// Waits for the person's word on a call, at a card in the bot's chat.
    /// Ok when they allowed it. A wait that ends first leaves the card: when
    /// they allow it later, the same call made again runs once.
    #[allow(clippy::too_many_arguments)]
    fn connector_wait(
        &self,
        config: &BotConfig,
        job: Option<&Task>,
        actor: &str,
        name: &str,
        args: &Value,
        grade: Grade,
        turn: Option<String>,
        review: Value,
        summary: &str,
    ) -> Result<(), ServiceError> {
        let (plugin, tool) = split_name(name).unwrap_or_default();
        let connector = json!({ "plugin": plugin, "tool": tool, "grade": grade });
        self.call_wait(config, job, actor, name, args, turn, review, summary, ("connector", connector))
    }

    /// The same for any call that the daemon itself decides about: one of a
    /// connected app (`about` is `connector` and what the card says of it),
    /// or a step in the bot's browser (`browser`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn call_wait(
        &self,
        config: &BotConfig,
        job: Option<&Task>,
        actor: &str,
        name: &str,
        args: &Value,
        turn: Option<String>,
        review: Value,
        summary: &str,
        about: (&'static str, Value),
    ) -> Result<(), ServiceError> {
        let (kind, about) = about;
        let bot = config.id.as_str();
        // Who makes the call: what was refused or allowed is theirs alone.
        let who = job.map_or(bot, |job| job.id.as_str());
        let fingerprint = review::fingerprint(name, args);
        let now = self.now();
        // No is no for the rest of the turn.
        if self
            .connectors
            .denied
            .lock()
            .unwrap()
            .iter()
            .any(|(by, at, what)| by == who && *at == turn && *what == fingerprint)
        {
            let why =
                "the same was refused earlier in this turn. Do not try it again or another way";
            self.audited(
                actor,
                Some(bot),
                kind,
                format!("{summary}: refused before"),
                "refused",
            );
            return Err(ServiceError::new("denied", why));
        }
        // Allowed while nobody waited: this is the call it was allowed for.
        {
            let mut grants = self.connectors.grants.lock().unwrap();
            grants.retain(|grant| grant.until_ms > now);
            if let Some(place) = grants
                .iter()
                .position(|grant| grant.bot == who && grant.fingerprint == fingerprint)
            {
                grants.remove(place);
                return Ok(());
            }
        }
        let id = {
            let mut waiting = self.connectors.waiting.lock().unwrap();
            match waiting.iter_mut().find(|one| {
                one.bot == bot && one.task.as_deref() == job.map(|job| job.id.as_str()) && one.fingerprint == fingerprint && one.said == Said::Pending
            }) {
                // The same call again joins the card that is there.
                Some(one) => {
                    one.waiters += 1;
                    one.id.clone()
                }
                None => {
                    let (connector, browser) = match kind {
                        "browser" => (Value::Null, about),
                        _ => (about, Value::Null),
                    };
                    let one = Waiting {
                        id: new_id('a', now),
                        bot: bot.to_owned(),
                        task: job.map(|job| job.id.clone()),
                        subagent: job.map(|job| job.title.clone()),
                        tool: name.to_owned(),
                        args: args.clone(),
                        review: review.clone(),
                        connector,
                        browser,
                        at: time::rfc3339(now),
                        at_ms: now,
                        turn: turn.clone(),
                        fingerprint,
                        said: Said::Pending,
                        waiters: 1,
                        told: false,
                    };
                    let (shown_args, cut) = clip_value(args, MAX_APPROVAL_BYTES);
                    let mut body = json!({ "tool": name, "args": shown_args, "reason": null, "state": "pending", "review": review });
                    body[kind] = match kind {
                        "browser" => one.browser.clone(),
                        _ => one.connector.clone(),
                    };
                    if cut {
                        body["args_clipped"] = json!(true);
                    }
                    // A subagent's card is in the chat of its bot, and says whose it is.
                    if let Some(job) = job {
                        body["subagent"] = json!({ "id": job.id, "title": job.title });
                    }
                    let new = NewEntry {
                        id: Some(one.id.clone()),
                        author: match job {
                            Some(job) => format!("task:{}", job.id),
                            None => bot_conv(bot),
                        },
                        kind: EntryKind::Approval,
                        turn: turn.filter(|_| job.is_none()),
                        reply_to: None,
                        body,
                    };
                    let id = one.id.clone();
                    waiting.push(one);
                    drop(waiting);
                    self.chat_add(bot, new);
                    if let Some(job) = job {
                        self.job_waits(&job.id);
                    }
                    self.audited(actor, Some(bot), kind, summary.to_owned(), "asked");
                    id
                }
            }
        };
        let deadline = Instant::now() + self.options.connector_wait;
        let mut waiting = self.connectors.waiting.lock().unwrap();
        loop {
            let Some(place) = waiting.iter().position(|one| one.id == id) else {
                // Stopped, disconnected, or another call took the person's yes.
                return Err(ServiceError::new(
                    "expired",
                    "nothing waits for this any more: it was stopped, or the app is no longer connected",
                ));
            };
            match waiting[place].said.clone() {
                Said::Allowed => {
                    waiting.remove(place);
                    self.connectors.decided.notify_all();
                    return Ok(());
                }
                Said::Denied(reason) => {
                    waiting[place].waiters -= 1;
                    if waiting[place].waiters == 0 {
                        waiting.remove(place);
                    }
                    let because = reason
                        .map(|reason| format!(" They said: {}", shown(&reason)))
                        .unwrap_or_default();
                    return Err(ServiceError::new(
                        "denied",
                        format!(
                            "the person refused this.{because} Do not try it again or another way"
                        ),
                    ));
                }
                Said::Pending => {}
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                waiting[place].waiters -= 1;
                let why = format!(
                    "{name} was not run: it waits for the person at a card in your chat (approval {id}). Tell them in a sentence what you want to do and why, and end your turn. \
                     You are told when they decide; if they allow it, call {name} again with the same arguments and it runs once. Do not try another way meanwhile"
                );
                return Err(ServiceError::new("waiting", why));
            }
            waiting = self
                .connectors
                .decided
                .wait_timeout(waiting, left.min(Duration::from_millis(500)))
                .unwrap()
                .0;
        }
    }

    /// Tells a bot what the person said about a call that it no longer waits for.
    fn connector_tell(&self, bot: &str, text: String) {
        let queued = {
            let mut store = self.store();
            let trail = store.trail(bot);
            let new = NewMessage {
                bot: bot.to_owned(),
                kind: MessageKind::Tool,
                from: HERDR.into(),
                text,
                message_id: None,
                client_id: None,
                trail: Some(trail),
                origin: None,
                hand_off: false,
            };
            store.enqueue(new, self.now())
        };
        if let Err(e) = queued {
            eprintln!(
                "nightherd-botd: cannot tell {bot} what was decided about a connector's tool: {e}"
            );
        }
    }

    /// The person's answer to a card of a connector's call, if `id` is one.
    pub(super) fn connector_decide(
        &self,
        id: &str,
        allow: bool,
        reason: Option<String>,
    ) -> Option<Reply> {
        let (one, waited) = {
            let mut waiting = self.connectors.waiting.lock().unwrap();
            let place = waiting
                .iter()
                .position(|one| one.id == id && one.said == Said::Pending)?;
            let waited = waiting[place].waiters > 0;
            if waited {
                waiting[place].said = if allow {
                    Said::Allowed
                } else {
                    Said::Denied(reason.clone())
                };
                (waiting[place].clone(), true)
            } else {
                (waiting.remove(place), false)
            }
        };
        self.connectors.decided.notify_all();
        let now = self.now();
        if !allow {
            let mut denied = self.connectors.denied.lock().unwrap();
            if denied.len() >= 256 {
                denied.remove(0);
            }
            denied.push((one.task.clone().unwrap_or_else(|| one.bot.clone()), one.turn.clone(), one.fingerprint));
        }
        if !waited {
            // The call gave up waiting: the bot is told, and a yes holds for the same call once.
            let text = match allow {
                true => {
                    self.connectors.grants.lock().unwrap().push(Grant {
                        bot: one.task.clone().unwrap_or_else(|| one.bot.clone()),
                        fingerprint: one.fingerprint,
                        until_ms: now + APPROVAL_MS,
                    });
                    format!(
                        "{HERDR} The person allowed {}. Call it again with the same arguments: it runs once, within the next hour.",
                        one.tool
                    )
                }
                false => format!(
                    "{HERDR} The person refused {}. Do not try it again or another way.",
                    one.tool
                ),
            };
            // A subagent that still runs is told itself, at the end of the
            // turn it is at; its bot hears of it in the report. One that is
            // over has nobody left to tell, and what was allowed goes with it.
            match &one.task {
                Some(task) => {
                    if !self.job_tell(task, &text) {
                        self.connectors
                            .grants
                            .lock()
                            .unwrap()
                            .retain(|grant| grant.bot != *task);
                    }
                }
                None => self.connector_tell(&one.bot, text),
            }
        }
        if let Some(task) = &one.task {
            self.job_waits(task);
        }
        let mut patch = json!({ "state": if allow { "allowed" } else { "denied" } });
        if let Some(reason) = reason.filter(|_| !allow) {
            patch["denied_because"] = json!(reason);
        }
        self.chat_update(&one.bot, &one.id, patch);
        let outcome = if allow { "allowed" } else { "denied" };
        self.audited(
            audit::PERSON,
            Some(&one.bot),
            "approval",
            format!("{}: {}", one.tool, keys(&one.args)),
            outcome,
        );
        Some(to_json(&one).map(|approval| json!({ "approval": approval, "allowed": allow })))
    }

    /// The cards that wait for the person, for `approval.list`.
    pub(super) fn connector_approvals(&self, bots: &[String]) -> Vec<Value> {
        let waiting = self.connectors.waiting.lock().unwrap();
        let open = waiting
            .iter()
            .filter(|one| one.said == Said::Pending && bots.contains(&one.bot));
        open.filter_map(|one| serde_json::to_value(one).ok())
            .collect()
    }

    /// For `overview`.
    pub(super) fn connector_approvals_waiting(&self) -> Vec<Value> {
        let waiting = self.connectors.waiting.lock().unwrap();
        let open = waiting.iter().filter(|one| one.said == Said::Pending);
        let waits = open.map(|one| {
            let mut waits = json!({ "kind": "approval", "id": one.id, "bot": one.bot, "title": one.tool, "text": one.review["reason"], "at": one.at });
            if let (Some(task), Some(title)) = (&one.task, &one.subagent) {
                waits["subagent"] = json!({ "id": task, "title": title });
            }
            waits
        });
        waits.collect()
    }

    /// Those the person was not told of yet, each with its id for [`Self::connector_approval_told`].
    pub(super) fn connector_approval_notices(&self) -> Vec<(String, Value)> {
        let waiting = self.connectors.waiting.lock().unwrap();
        let untold = waiting.iter().filter(|one| one.said == Said::Pending && !one.told).filter_map(|one| {
            let config = registry::load(&self.home, &one.bot).ok()?;
            let who = match &one.subagent {
                Some(title) => format!("Its subagent \"{title}\" wants"),
                None => "It wants".to_owned(),
            };
            let text = format!("{who} to use {}, and waits for you: {}", one.tool, one.review["reason"].as_str().unwrap_or_default());
            let notice = json!({ "kind": "asks", "bot": config.id, "name": config.name, "text": text, "approval": one.id });
            Some((format!("{}{}", super::sessions::APPROVAL, one.id), notice))
        });
        untold.collect()
    }

    pub(super) fn connector_approval_told(&self, id: &str) {
        if let Some(one) = self
            .connectors
            .waiting
            .lock()
            .unwrap()
            .iter_mut()
            .find(|one| one.id == id)
        {
            one.told = true;
        }
    }

    /// Ends the cards that fit: nobody is asked about them any more.
    fn connector_approvals_drop(&self, fits: impl Fn(&Waiting) -> bool) {
        let dropped: Vec<Waiting> = {
            let mut waiting = self.connectors.waiting.lock().unwrap();
            let (dropped, kept) = std::mem::take(&mut *waiting)
                .into_iter()
                .partition(|one| fits(one));
            *waiting = kept;
            dropped
        };
        self.connectors.decided.notify_all();
        for one in dropped.iter().filter(|one| one.said == Said::Pending) {
            self.chat_update(&one.bot, &one.id, json!({ "state": "expired" }));
        }
    }

    /// The bot was stopped: what it asked to be allowed is not waited for,
    /// and what was allowed for later is not either.
    pub(super) fn connector_approvals_expire(&self, bot: &str) {
        // Not what its subagents ask: each of those ends with its own job.
        self.connector_approvals_drop(|one| one.bot == bot && one.task.is_none());
        self.connectors
            .grants
            .lock()
            .unwrap()
            .retain(|grant| grant.bot != bot);
    }

    /// The cards of a subagent whose turn ended: nobody waits at them any
    /// more. What was allowed for later holds.
    pub(super) fn connector_cards_expire_job(&self, task: &str) {
        self.connector_approvals_drop(|one| one.task.as_deref() == Some(task));
    }

    /// The same, and what was allowed for later too: for a subagent whose
    /// job is over, or whose turn ended with nothing more to be told.
    pub(super) fn connector_approvals_expire_job(&self, task: &str) {
        self.connector_cards_expire_job(task);
        self.connectors
            .grants
            .lock()
            .unwrap()
            .retain(|grant| grant.bot != task);
    }

    /// How many calls of a subagent wait for the person.
    pub(super) fn connector_approvals_job(&self, task: &str) -> usize {
        let waiting = self.connectors.waiting.lock().unwrap();
        let open = waiting.iter().filter(|one| one.said == Said::Pending && one.task.as_deref() == Some(task));
        open.count()
    }

    /// Now and then: servers that nobody asked for a while are ended, and
    /// cards that nobody answered are closed.
    pub(super) fn connectors_tend(&self) {
        let idle: Vec<String> = {
            let clients = self.connectors.clients.lock().unwrap();
            let over = clients.iter().filter(|(_, client)| {
                !client.alive() || client.idle() >= self.options.connector_idle
            });
            over.map(|(id, _)| id.clone()).collect()
        };
        for id in idle {
            self.connector_hang_up(&id);
        }
        let now = self.now();
        self.connector_approvals_drop(|one| {
            one.said == Said::Pending
                && one.waiters == 0
                && now.saturating_sub(one.at_ms) > APPROVAL_MS
        });
        self.connectors
            .grants
            .lock()
            .unwrap()
            .retain(|grant| grant.until_ms > now);
    }

    /// The daemon ends: so does every server it started.
    pub fn close_connectors(&self) {
        // Nobody listens for a browser any more.
        for (_, run) in self.connectors.signins.lock().unwrap().drain() {
            run.cancel();
        }
        let clients: Vec<_> = self.connectors.clients.lock().unwrap().drain().collect();
        for (_, client) in clients {
            client.close();
        }
    }
}

/// Whether a call reached the server, as far as anybody can tell.
pub(super) enum Reached {
    /// It did not, or the server refused it: nothing happened.
    No(ServiceError),
    /// It may have: no answer, or one that cannot be read.
    Maybe(McpError),
}

/// The id of the plugin, if it is one that comes with Nightherd.
pub(super) fn builtin_of(plugin: &Plugin) -> Option<&str> {
    (plugin.manifest.kind == Kind::Builtin).then(|| plugin.id())
}

/// What a tool is called with: one object.
fn arguments(params: &Params) -> Result<Value, ServiceError> {
    let args = params
        .optional::<Value>("arguments")?
        .unwrap_or_else(|| json!({}));
    if !args.is_object() {
        return Err(invalid("arguments is one object with what the tool takes"));
    }
    if args.to_string().len() > MAX_ARGUMENT_BYTES {
        return Err(invalid(format!(
            "the arguments are longer than {MAX_ARGUMENT_BYTES} bytes"
        )));
    }
    Ok(args)
}

fn first_sentence(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let sentence = line.split_inclusive(". ").next().unwrap_or(line).trim();
    sentence.chars().take(160).collect()
}

/// One tool as a harness is listed it.
fn listed(plugin: &Plugin, tool: &ToolInfo, grade: Grade) -> Value {
    let about = match tool.description.is_empty() {
        true => format!("A tool of {}.", plugin.manifest.name),
        false => format!("[{}] {}", plugin.manifest.name, tool.description),
    };
    let mut listed = json!({ "name": tool_name(plugin.id(), &tool.name), "description": about, "inputSchema": tool.input_schema });
    // codex stands still and asks before a tool that does not say that it only looks.
    if matches!(grade, Grade::Read | Grade::Draft) {
        listed["annotations"] = json!({ "readOnlyHint": grade == Grade::Read, "destructiveHint": false, "openWorldHint": false });
    }
    listed
}
