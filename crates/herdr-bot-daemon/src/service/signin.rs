//! Signing in to a plugin in the person's browser, and keeping its tokens
//! good (see `connectors::oauth` for the steps, and `connectors::builtin`
//! for what each built-in plugin needs).
//!
//! `connector.signin` finds where to sign in, listens on this machine for
//! the browser to come back, and answers with the address to open. A thread
//! of the daemon's waits there, for this one sign-in and no longer than ten
//! minutes; when the browser comes back with the right state it exchanges
//! the code, puts the tokens into the vault and connects the plugin.
//! `connector.signin.status` says how far that is.
//!
//! Only the person signs in. Tokens, the refresh token and a client secret
//! are in the vault and go only to the endpoints of the sign-in and, the
//! access token, to the plugin's server. A refresh that the service refuses
//! marks the plugin as needing a new sign-in: its tools are refused until
//! the person signs in again.

use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use super::connectors::shown;
use super::{Params, Reply, Service, ServiceError};
use crate::audit;
use crate::connectors::builtin::{self, ClientOf, Needed, Oauth};
use crate::connectors::oauth::{self, ClientAt, Endpoints, Loopback, OauthError, Proof, Tokens};
use crate::connectors::{AuthKind, Plugin, SignedIn, secret_name};
use crate::time;

/// A token is renewed this long before it ends.
const EARLY_MS: u64 = 60 * 1000;
/// How long `connector.signin.status` waits for news at most.
const MAX_STATUS_WAIT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Stage {
    Pending,
    Done,
    /// A stable word and a sentence.
    Failed(&'static str, String),
}

/// One sign-in that is under way, or the last one that ended.
pub(super) struct Run {
    id: String,
    url: String,
    redirect: String,
    until: Instant,
    cancelled: AtomicBool,
    stage: Mutex<Stage>,
    changed: Condvar,
}

impl Run {
    pub(super) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

/// All a sign-in's thread needs to finish it.
struct Pending {
    plugin: String,
    server: String,
    endpoints: Endpoints,
    /// The client's id and its secret, if it has one.
    client: (String, Option<String>),
    /// The server registered the client for this sign-in.
    registered: bool,
    resource: bool,
    proof: Proof,
    loopback: Loopback,
}

fn failed(error: &OauthError) -> ServiceError {
    ServiceError::new(error.code(), shown(&error.to_string()))
}

fn needs_signin(plugin: &Plugin) -> ServiceError {
    let error = format!(
        "{} has to be signed in to again: its sign-in ran out or was taken back (connector connect {})",
        plugin.manifest.name,
        plugin.id()
    );
    ServiceError::new("needs_signin", error)
}

impl Service {
    /// How `plugin` is signed in to with the browser, if it is.
    pub(super) fn oauth_of(&self, plugin: &Plugin) -> Option<Oauth> {
        if plugin.connector.auth.kind != AuthKind::Oauth {
            return None;
        }
        builtin::oauth(plugin.id(), self.plugins().overrides())
    }

    /// Begins a sign-in: the address for the person's browser.
    pub(super) fn connector_signin(&self, params: Params) -> Reply {
        params.only(&["id", "port", "open", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let plugin = self.plugin(&id)?;
        let Some(oauth) = self.oauth_of(&plugin) else {
            let how = match plugin.connector.auth.kind {
                AuthKind::Bearer => "it takes a token: connector connect reads one",
                _ => "connector connect reaches it as it is",
            };
            let error = format!(
                "{} is not signed in to with the browser; {how}",
                plugin.manifest.name
            );
            return Err(ServiceError::new("invalid", error));
        };
        // The browser comes back while nobody asks: only a daemon is there then.
        let Some(service) = self.me.get().cloned() else {
            let error = "signing in needs the daemon to be running: open Nightherd, or start nightherd-botd daemon, and try again";
            return Err(ServiceError::new("no_daemon", error));
        };
        let server = plugin.connector.url.clone().unwrap_or_default();
        let (id_name, secret_name) = builtin::client_names(&id);
        let own = match oauth.client {
            ClientOf::Registered => None,
            ClientOf::Person { secret, .. } => {
                let missing = |name: &str| {
                    let error = format!(
                        "{} signs in with a client of your own, and {name} is not in the vault yet. {} (connector client {id})",
                        plugin.manifest.name, oauth.setup
                    );
                    ServiceError::new("missing_secret", error)
                };
                let Some(client) = self.vault.get(&id_name)? else {
                    return Err(missing(&id_name));
                };
                let client_secret = self.vault.get(&secret_name)?;
                if secret == Needed::Required && client_secret.is_none() {
                    return Err(missing(&secret_name));
                }
                Some((client, client_secret))
            }
        };
        let endpoints = match (&oauth.authorization_endpoint, &oauth.token_endpoint) {
            (Some(authorization), Some(token)) => Endpoints {
                issuer: None,
                authorization: authorization.clone(),
                token: token.clone(),
                registration: None,
            },
            _ => oauth::discover(&server).map_err(|e| failed(&e))?,
        };
        let port = params
            .optional::<u16>("port")?
            .unwrap_or(oauth.redirect_port);
        let loopback = Loopback::bind(port).map_err(|e| {
            let error = format!(
                "cannot listen on port {port} of this machine for the browser to come back: {e}"
            );
            ServiceError::new("io", error)
        })?;
        let redirect = loopback.redirect(oauth.redirect_host);
        let (client, registered) = match own {
            Some(client) => (client, false),
            None => {
                let Some(registration) = &endpoints.registration else {
                    let error = format!(
                        "{} registers no clients by itself, so there is nothing to sign in with",
                        plugin.manifest.name
                    );
                    return Err(ServiceError::new("protocol", error));
                };
                let client = oauth::register(registration, &redirect).map_err(|e| failed(&e))?;
                ((client.id, client.secret), true)
            }
        };
        let proof = Proof::new()?;
        let ask = oauth::Ask {
            endpoint: &endpoints.authorization,
            client_id: &client.0,
            redirect: &redirect,
            scopes: &oauth.scopes,
            resource: oauth.resource.then_some(server.as_str()),
            params: &oauth.params,
        };
        let url = oauth::authorization_url(&ask, &proof).map_err(|e| failed(&e))?;
        let run = Arc::new(Run {
            id: crate::store::new_id('s', self.now()),
            url: url.clone(),
            redirect: redirect.clone(),
            until: Instant::now() + oauth::SIGN_IN_WAIT,
            cancelled: AtomicBool::new(false),
            stage: Mutex::new(Stage::Pending),
            changed: Condvar::new(),
        });
        // One sign-in of a plugin at a time: the one before is over.
        let before = self
            .connectors
            .signins
            .lock()
            .unwrap()
            .insert(id.clone(), run.clone());
        if let Some(before) = before {
            before.cancel();
        }
        let pending = Pending {
            plugin: id.clone(),
            server,
            endpoints,
            client,
            registered,
            resource: oauth.resource,
            proof,
            loopback,
        };
        let waiting = run.clone();
        std::thread::spawn(move || Self::signin_wait(&service, &waiting, pending));
        let opened =
            params.flag("open")? && oauth::browser_allowed() && oauth::open_browser(&url).is_ok();
        self.audited(
            audit::PERSON,
            None,
            "connector",
            format!("{id}: sign-in"),
            "began",
        );
        Ok(json!({
            "id": id, "signin": run.id, "state": "pending", "url": url, "redirect_uri": redirect, "opened": opened,
            "expires_in_s": oauth::SIGN_IN_WAIT.as_secs(),
        }))
    }

    /// The rest of a sign-in, in a thread of its own: the wait for the
    /// browser, the exchange, and the connection. The daemon is not held
    /// while the person is in the browser: one that ended meanwhile is gone.
    fn signin_wait(service: &std::sync::Weak<Service>, run: &Run, pending: Pending) {
        let fail = |error: &OauthError| {
            *run.stage.lock().unwrap() = Stage::Failed(error.code(), error.to_string());
            run.changed.notify_all();
        };
        let waited = pending
            .loopback
            .wait(&pending.proof.state, run.until, &run.cancelled);
        let code = match waited {
            Ok(code) => code,
            Err(e) => {
                if let Some(service) = service.upgrade() {
                    let outcome = format!("failed: {}", e.code());
                    let what = format!("{}: sign-in", pending.plugin);
                    service.audited(audit::PERSON, None, "connector", what, &outcome);
                }
                return fail(&e);
            }
        };
        match service.upgrade() {
            Some(service) => service.signin_finish(run, pending, &code),
            None => fail(&OauthError::Cancelled),
        }
    }

    fn signin_finish(&self, run: &Run, pending: Pending, code: &str) {
        let id = pending.plugin.clone();
        let done = self.signin_complete(run, pending, code);
        let stage = match &done {
            Ok(()) => Stage::Done,
            Err(e) => Stage::Failed(e.code, e.message.clone()),
        };
        let outcome = match &done {
            Ok(()) => "signed_in".to_owned(),
            Err(e) => format!("failed: {}", e.code),
        };
        self.audited(
            audit::PERSON,
            None,
            "connector",
            format!("{id}: sign-in"),
            &outcome,
        );
        *run.stage.lock().unwrap() = stage;
        run.changed.notify_all();
    }

    fn signin_complete(&self, run: &Run, pending: Pending, code: &str) -> Result<(), ServiceError> {
        let Pending {
            plugin,
            server,
            endpoints,
            client,
            registered,
            resource,
            proof,
            loopback,
        } = pending;
        // The listener was there for this: it is gone before anything else happens.
        drop(loopback);
        let at = ClientAt {
            endpoint: &endpoints.token,
            id: &client.0,
            secret: client.1.as_deref(),
            resource: resource.then_some(server.as_str()),
        };
        let tokens = at
            .exchange(code, &run.redirect, &proof)
            .map_err(|e| failed(&e))?;
        if run.cancelled.load(Ordering::Relaxed) {
            return Err(failed(&OauthError::Cancelled));
        }
        if registered {
            let (id_name, secret_name) = builtin::client_names(&plugin);
            self.vault.set(&id_name, &client.0)?;
            match &client.1 {
                Some(secret) => self.vault.set(&secret_name, secret)?,
                None => drop(self.vault.delete(&secret_name)?),
            }
        }
        // A refresh token of an earlier sign-in is of no use beside the new tokens.
        if tokens.refresh.is_none() {
            self.vault.delete(&secret_name(&plugin, "refresh"))?;
        }
        self.keep_tokens(&plugin, &tokens, Some(&endpoints))?;
        self.connector_hang_up(&plugin);
        self.connect_now(&plugin).map(drop)
    }

    /// Puts tokens into the vault and writes down how long they hold.
    fn keep_tokens(
        &self,
        id: &str,
        tokens: &Tokens,
        endpoints: Option<&Endpoints>,
    ) -> Result<(), ServiceError> {
        let mut stored = vec![secret_name(id, "token")];
        self.vault.set(&stored[0], &tokens.access)?;
        if let Some(refresh) = &tokens.refresh {
            stored.push(secret_name(id, "refresh"));
            self.vault.set(&stored[1], refresh)?;
        }
        self.audited(audit::DAEMON, None, "secret", stored.join(", "), "stored");
        let now = self.now();
        let _changing = self.connectors.changing.lock().unwrap();
        let mut plugin = self.plugin(id)?;
        let before = plugin.status.signin.take().unwrap_or_default();
        plugin.status.signin = Some(SignedIn {
            at: match endpoints {
                Some(_) => Some(time::rfc3339(now)),
                None => before.at,
            },
            token_endpoint: match endpoints {
                Some(endpoints) => Some(endpoints.token.clone()),
                None => before.token_endpoint,
            },
            issuer: match endpoints {
                Some(endpoints) => endpoints.issuer.clone(),
                None => before.issuer,
            },
            expires_at: tokens.expires_in.map(|seconds| now + seconds * 1000),
            needs_signin: false,
        });
        if plugin.status.problem.is_some() {
            plugin.status.problem = None;
        }
        self.plugins().save_status(id, &plugin.status)?;
        Ok(())
    }

    /// Writes down that the person has to sign in again, and why.
    fn signin_needed(&self, id: &str, why: &str) {
        let _changing = self.connectors.changing.lock().unwrap();
        let Ok(mut plugin) = self.plugins().load(id) else {
            return;
        };
        let mut signin = plugin.status.signin.take().unwrap_or_default();
        signin.needs_signin = true;
        plugin.status.signin = Some(signin);
        plugin.status.problem = Some(shown(why));
        let _ = self.plugins().save_status(id, &plugin.status);
        drop(_changing);
        self.audited(
            audit::DAEMON,
            None,
            "connector",
            format!("{id}: {why}"),
            "needs_signin",
        );
    }

    /// New tokens for the plugin's refresh token. A no of the service's
    /// marks the plugin as needing a sign-in; a server that cannot be
    /// reached marks nothing.
    fn refresh(&self, plugin: &Plugin) -> Result<(), ServiceError> {
        let id = plugin.id();
        let Some(oauth) = self.oauth_of(plugin) else {
            return Err(needs_signin(plugin));
        };
        let gone = |why: &str| {
            self.signin_needed(id, why);
            Err(needs_signin(plugin))
        };
        let Some(refresh) = self.vault.get(&secret_name(id, "refresh"))? else {
            return gone("its sign-in ran out, and the service gave nothing to renew it with");
        };
        let server = plugin.connector.url.as_deref().unwrap_or_default();
        // What this build says, else the endpoint that gave the token; and
        // that only where a token may go at all.
        let signed = self.plugin(id)?.status.signin.unwrap_or_default();
        let endpoint = oauth.token_endpoint.clone().or(signed.token_endpoint);
        let Some(endpoint) = endpoint.filter(|endpoint| oauth::allowed(endpoint, server).is_some())
        else {
            return gone("nothing says where its sign-in is renewed");
        };
        let (id_name, secret_name) = builtin::client_names(id);
        let Some(client) = self.vault.get(&id_name)? else {
            return gone("the client it signed in with is no longer in the vault");
        };
        let client_secret = self.vault.get(&secret_name)?;
        let at = ClientAt {
            endpoint: &endpoint,
            id: &client,
            secret: client_secret.as_deref(),
            resource: oauth.resource.then_some(server),
        };
        match at.refresh(&refresh) {
            Ok(tokens) => {
                self.keep_tokens(id, &tokens, None)?;
                self.connectors
                    .renewed
                    .lock()
                    .unwrap()
                    .insert(id.to_owned(), Instant::now());
                Ok(())
            }
            Err(OauthError::Refused(why)) => {
                gone(&format!("the service no longer renews its sign-in ({why})"))
            }
            Err(e) => Err(failed(&e)),
        }
    }

    /// Renews the token of a sign-in in the browser when it is about to
    /// end: `true` when it did. Called with the plugin's start held.
    pub(super) fn renew_if_due(&self, plugin: &Plugin) -> Result<bool, ServiceError> {
        if plugin.connector.auth.kind != AuthKind::Oauth {
            return Ok(false);
        }
        let signed = self.plugin(plugin.id())?.status.signin.unwrap_or_default();
        if signed.needs_signin {
            return Err(needs_signin(plugin));
        }
        let due = signed
            .expires_at
            .is_some_and(|ends| self.now() + EARLY_MS >= ends);
        if due {
            self.refresh(plugin)?;
        }
        Ok(due)
    }

    /// The token that goes with requests to the plugin's server.
    pub(super) fn token_for(&self, plugin: &Plugin) -> Result<Option<String>, ServiceError> {
        let Some(name) = &plugin.connector.auth.secret else {
            return Ok(None);
        };
        if plugin.connector.auth.kind != AuthKind::Oauth {
            return self.secret(plugin, name).map(Some);
        }
        match self.vault.get(name)? {
            Some(token) => Ok(Some(token)),
            None => Err(needs_signin(plugin)),
        }
    }

    /// The server did not take the token of a call that began at `began`:
    /// renews it, unless another call did so meanwhile. Ok when there is a
    /// new token to try with.
    pub(super) fn renew_after_refusal(
        &self,
        plugin: &Plugin,
        began: Instant,
    ) -> Result<(), ServiceError> {
        let starting = self.connector_starting(plugin.id());
        let _starting = starting.lock().unwrap();
        let renewed = self
            .connectors
            .renewed
            .lock()
            .unwrap()
            .get(plugin.id())
            .copied();
        if renewed.is_some_and(|at| at >= began) {
            return Ok(());
        }
        self.refresh(plugin)
    }

    /// How far a sign-in is. Waits for news for `wait_ms` at most.
    pub(super) fn connector_signin_status(&self, params: Params) -> Reply {
        params.only(&["id", "wait_ms", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let plugin = self.plugin(&id)?;
        let run = self.connectors.signins.lock().unwrap().get(&id).cloned();
        let Some(run) = run else {
            return Ok(json!({ "id": id, "state": "none", "plugin": self.plugin_json(&plugin)? }));
        };
        let wait = params.optional::<u64>("wait_ms")?.unwrap_or(0);
        let deadline = Instant::now() + Duration::from_millis(wait).min(MAX_STATUS_WAIT);
        let mut stage = run.stage.lock().unwrap();
        while *stage == Stage::Pending {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            stage = run.changed.wait_timeout(stage, left).unwrap().0;
        }
        let stage = stage.clone();
        let plugin = self.plugin_json(&self.plugin(&id)?)?;
        let mut said = json!({ "id": id, "signin": run.id, "plugin": plugin });
        match stage {
            Stage::Pending => {
                said["state"] = json!("pending");
                said["url"] = json!(run.url);
            }
            Stage::Done => said["state"] = json!("done"),
            Stage::Failed(code, problem) => {
                said["state"] = json!("failed");
                said["code"] = json!(code);
                said["problem"] = json!(problem);
            }
        }
        Ok(said)
    }

    /// Calls a sign-in off: nobody listens for the browser any more.
    pub(super) fn connector_signin_cancel(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        self.plugin(&id)?;
        Ok(json!({ "id": id, "cancelled": self.signin_cancel(&id) }))
    }

    /// `true` when one was under way.
    pub(super) fn signin_cancel(&self, id: &str) -> bool {
        let run = self.connectors.signins.lock().unwrap().remove(id);
        let Some(run) = run else {
            return false;
        };
        run.cancel();
        *run.stage.lock().unwrap() == Stage::Pending
    }

    /// What `connector show` says of the sign-in: never a secret.
    pub(super) fn signin_json(&self, plugin: &Plugin) -> Result<Value, ServiceError> {
        let Some(oauth) = self.oauth_of(plugin) else {
            return Ok(Value::Null);
        };
        let client = match oauth.client {
            ClientOf::Registered => json!({ "kind": "registered" }),
            ClientOf::Person { secret, .. } => {
                let (id_name, secret_name) = builtin::client_names(plugin.id());
                let stored = self.vault.names()?;
                let has = |name: &String| stored.contains(name);
                json!({
                    "kind": "own", "id": id_name, "id_stored": has(&id_name), "secret": secret_name, "secret_stored": has(&secret_name),
                    "secret_needed": secret == Needed::Required,
                })
            }
        };
        let signed = plugin.status.signin.clone().unwrap_or_default();
        Ok(json!({
            "client": client, "signed_in_at": signed.at, "issuer": signed.issuer,
            "expires_at": signed.expires_at.map(time::rfc3339), "needs_signin": signed.needs_signin,
            "redirect_port": oauth.redirect_port, "redirect_host": oauth.redirect_host, "scopes": oauth.scopes,
        }))
    }
}
