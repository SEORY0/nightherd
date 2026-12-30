//! The gateway for the person's other devices, as the service runs it (see
//! `gateway`): turning it on and off while the daemon runs, pairing and
//! revoking devices, webhooks, and what a paired device asks for.
//!
//! Everything here that changes who gets in is the person's, at the
//! desktop: a bot is refused, and none of it is on the list of what a
//! device may ask (`gateway::allowlist`). No code, token or secret is
//! written to the record or printed by the daemon.

use std::net::SocketAddr;

use super::*;
use crate::audit;
use crate::gateway::assets;
use crate::gateway::devices::{Device, Devices, PAIRING_TTL_MS};
use crate::gateway::hooks::{Webhook, Webhooks};
use crate::gateway::http::{EventBatch, GatewayHandle, Handlers, HookCall, Options, Parts};
use crate::gateway::push::{PushKeys, PushSubscriptions};
use crate::gateway::read::ReadCursors;
use crate::schedule::{WEBHOOK, WEBHOOK_EVENT};
use crate::settings::{self, RemoteSettings};

/// What the record calls all of this.
const KIND: &str = "remote";

/// The files of the gateway, read once.
struct Stores {
    devices: Arc<Devices>,
    webhooks: Arc<Webhooks>,
    read: ReadCursors,
    push: PushSubscriptions,
}

/// The gateway of this service: its files, and the server while it runs.
#[derive(Default)]
pub(super) struct Remote {
    stores: Mutex<Option<Arc<Stores>>>,
    /// Held while the gateway is started or stopped, so that two requests
    /// never do both at once. Never taken while the store is held.
    gateway: Mutex<Option<GatewayHandle>>,
}

fn gone() -> Response {
    Response::err("not_ready", "the daemon is stopping")
}

/// The address as a browser writes it.
fn base_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

impl Service {
    fn remote_stores(&self) -> Result<Arc<Stores>, ServiceError> {
        let mut stores = self.remote.stores.lock().unwrap();
        if let Some(stores) = &*stores {
            return Ok(stores.clone());
        }
        let opened = Arc::new(Stores {
            devices: Arc::new(Devices::open(&self.home)?),
            webhooks: Arc::new(Webhooks::open(&self.home)?),
            read: ReadCursors::open(&self.home)?,
            push: PushSubscriptions::open(&self.home)?,
        });
        *stores = Some(opened.clone());
        Ok(opened)
    }

    fn remote_settings(&self) -> Result<RemoteSettings, ServiceError> {
        Ok(Settings::load(&self.home)?.remote)
    }

    fn remote_save(&self, remote: &RemoteSettings) -> Result<(), ServiceError> {
        // Like every change to the settings: read, changed and written with the store held.
        let _store = self.store();
        let mut settings = Settings::load(&self.home)?;
        settings.remote = remote.clone();
        Ok(settings.save(&self.home)?)
    }

    // The server

    /// Starts the gateway if the person turned it on. For the daemon, once
    /// it serves; a gateway that cannot start does not keep the daemon from
    /// doing everything else.
    pub fn remote_start(&self) {
        let started = (|| {
            let remote = self.remote_settings()?;
            if !remote.enabled {
                return Ok(None);
            }
            let mut gateway = self.remote.gateway.lock().unwrap();
            if gateway.is_none() {
                *gateway = Some(self.gateway_open(&remote)?);
            }
            Ok::<_, ServiceError>(gateway.as_ref().map(GatewayHandle::addr))
        })();
        match started {
            Ok(Some(addr)) => eprintln!(
                "nightherd-botd: the remote gateway listens on {}",
                base_url(addr)
            ),
            Ok(None) => {}
            Err(e) => eprintln!(
                "nightherd-botd: the remote gateway did not start: {}",
                e.message
            ),
        }
    }

    /// Stops the gateway, if it runs: no socket and no thread of it is left
    /// when this returns. The settings stay as they are.
    pub fn remote_stop(&self) {
        let stopped = self.remote.gateway.lock().unwrap().take();
        if let Some(mut gateway) = stopped {
            gateway.stop();
        }
    }

    /// Where the gateway listens right now, if it runs.
    pub fn remote_addr(&self) -> Option<SocketAddr> {
        self.remote
            .gateway
            .lock()
            .unwrap()
            .as_ref()
            .map(GatewayHandle::addr)
    }

    /// A gateway at the address of these settings, answered by this service.
    /// Only a daemon has one: a command that stands in for it ends at once.
    fn gateway_open(&self, remote: &RemoteSettings) -> Result<GatewayHandle, ServiceError> {
        let Some(me) = self.me.get().cloned() else {
            return Err(ServiceError::new(
                "not_ready",
                "only a running daemon has a gateway: start nightherd-botd serve",
            ));
        };
        let addr = remote.addr()?;
        let stores = self.remote_stores()?;
        let parts = Parts {
            home: self.home.clone(),
            devices: stores.devices.clone(),
            webhooks: stores.webhooks.clone(),
            vault: crate::vault::Vault::new(&self.home, self.options.vault),
        };
        let (api, events, hook, paired) = (me.clone(), me.clone(), me.clone(), me);
        let handlers = Handlers {
            api: Box::new(move |op, params, device| match api.upgrade() {
                Some(service) => service.remote_api(op, &params, device),
                None => gone(),
            }),
            events: Box::new(move |cursor, wait, _device| {
                let Some(service) = events.upgrade() else {
                    return EventBatch::default();
                };
                let batch = service.events.since(cursor, None, wait, || service.pump());
                EventBatch {
                    cursor: batch.cursor,
                    events: batch.events,
                    reset: batch.reset,
                }
            }),
            hook: Box::new(move |call| match hook.upgrade() {
                Some(service) => service.remote_hook(call),
                None => gone(),
            }),
            asset: Box::new(assets::asset),
            paired: Box::new(move |device| {
                if let Some(service) = paired.upgrade() {
                    let summary = format!("device paired: {} ({})", device.name, device.id);
                    service.audited(audit::DAEMON, None, KIND, summary, "paired");
                }
            }),
        };
        let options = Options {
            hooks_enabled: remote.hooks_enabled,
            ..Options::new(addr)
        };
        GatewayHandle::start(options, parts, handlers).map_err(|e| {
            let code = match e.kind() {
                io::ErrorKind::InvalidInput => "invalid",
                io::ErrorKind::AddrInUse | io::ErrorKind::AddrNotAvailable => "busy",
                _ => "io",
            };
            ServiceError::new(code, format!("the gateway cannot listen on {addr}: {e}"))
        })
    }

    /// What `remote.status` says, with the gateway as the caller holds it.
    fn remote_state(&self, gateway: &Option<GatewayHandle>, remote: &RemoteSettings) -> Reply {
        let addr = gateway.as_ref().map(GatewayHandle::addr);
        let devices = self.remote_stores()?.devices.list_devices();
        Ok(json!({
            "enabled": remote.enabled,
            "running": addr.is_some(),
            "bind": remote.bind,
            // The one it got, where any free one was asked for.
            "port": addr.map_or(remote.port, |addr| addr.port()),
            "url": addr.map(base_url),
            "tailscale_ip": settings::tailscale_ip(),
            "hooks_enabled": remote.hooks_enabled,
            "devices_count": devices.iter().filter(|device| device.active()).count(),
        }))
    }

    // What the person does at the desktop

    pub(super) fn remote_status(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let remote = self.remote_settings()?;
        let gateway = self.remote.gateway.lock().unwrap();
        self.remote_state(&gateway, &remote)
    }

    /// Turns the gateway on, at the address the person names or the one it
    /// had. In a running daemon it listens when this returns; an address it
    /// cannot have, or settings that cannot be written, leave everything as
    /// it was.
    pub(super) fn remote_enable(&self, params: Params) -> Reply {
        params.only(&["bind", "port", "hooks_enabled", "caller"])?;
        self.person_only(&params)?;
        let before = self.remote_settings()?;
        let mut remote = RemoteSettings {
            enabled: true,
            ..before.clone()
        };
        if let Some(bind) = params.optional::<String>("bind")? {
            remote.bind = bind.trim().to_owned();
        }
        if let Some(port) = params.optional("port")? {
            remote.port = port;
        }
        if let Some(hooks) = params.optional("hooks_enabled")? {
            remote.hooks_enabled = hooks;
        }
        // Never every address of the machine, and never a public one.
        remote.validate()?;
        let mut gateway = self.remote.gateway.lock().unwrap();
        let ran = gateway.is_some();
        let changes = self.me.get().is_some() && !(ran && remote == before);
        if changes {
            if let Some(mut old) = gateway.take() {
                old.stop();
            }
            match self.gateway_open(&remote) {
                Ok(started) => *gateway = Some(started),
                Err(e) => {
                    self.gateway_as_before(&mut gateway, ran, &before);
                    return Err(e);
                }
            }
        }
        if let Err(e) = self.remote_save(&remote) {
            // What runs is what the settings say, and they still say what
            // they did.
            if changes {
                self.gateway_as_before(&mut gateway, ran, &before);
            }
            return Err(e);
        }
        let hooks = if remote.hooks_enabled {
            ", with webhooks"
        } else {
            ""
        };
        self.audited(
            audit::PERSON,
            None,
            KIND,
            format!("remote access on at {}:{}{hooks}", remote.bind, remote.port),
            "enabled",
        );
        let mut state = self.remote_state(&gateway, &remote)?;
        if gateway.is_none() {
            state["note"] =
                json!("the daemon starts the gateway when it next runs (nightherd-botd serve)");
        }
        Ok(state)
    }

    /// Undoes a change that did not hold: stops what was started in its
    /// place and starts again what ran before, with the settings that are
    /// still the saved ones. Nothing runs if nothing ran.
    fn gateway_as_before(
        &self,
        gateway: &mut Option<GatewayHandle>,
        ran: bool,
        before: &RemoteSettings,
    ) {
        if let Some(mut new) = gateway.take() {
            new.stop();
        }
        if ran && before.enabled {
            match self.gateway_open(before) {
                Ok(old) => *gateway = Some(old),
                Err(e) => eprintln!(
                    "nightherd-botd: cannot start the gateway again as it was: {}",
                    e.message
                ),
            }
        }
    }

    /// Turns it off: nothing listens when this returns, and a code that
    /// waited for its device is worth nothing. Devices stay paired.
    pub(super) fn remote_disable(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let remote = RemoteSettings {
            enabled: false,
            ..self.remote_settings()?
        };
        let mut gateway = self.remote.gateway.lock().unwrap();
        if let Some(mut running) = gateway.take() {
            running.stop();
        }
        self.remote_stores()?.devices.cancel_pairing();
        self.remote_save(&remote)?;
        self.audited(audit::PERSON, None, KIND, "remote access off", "disabled");
        self.remote_state(&gateway, &remote)
    }

    /// A code for one device, shown once. It is kept in memory alone, so
    /// only a daemon whose gateway runs can give one.
    pub(super) fn remote_pair_start(&self, params: Params) -> Reply {
        params.only(&["name", "ttl_s", "caller"])?;
        self.person_only(&params)?;
        let Some(addr) = self.remote_addr() else {
            return Err(ServiceError::new(
                "not_ready",
                "remote access is off: turn it on first (nightherd-botd remote on)",
            ));
        };
        let name = params.optional::<String>("name")?;
        let ttl_ms = params
            .optional::<u64>("ttl_s")?
            .map_or(PAIRING_TTL_MS, |s| s.saturating_mul(1000));
        // The gateway's own clock: it is what the code is checked against.
        let pairing =
            self.remote_stores()?
                .devices
                .start_pairing(name.as_deref(), ttl_ms, time::now_ms())?;
        self.audited(
            audit::PERSON,
            None,
            KIND,
            "pairing code made for a new device",
            "created",
        );
        let url = format!("{}/?pair={}", base_url(addr), pairing.code);
        Ok(json!({ "code": pairing.code, "url": url, "expires_at": pairing.expires_at }))
    }

    /// Takes back the codes that wait, when the person closes the dialog.
    pub(super) fn remote_pair_cancel(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        self.remote_stores()?.devices.cancel_pairing();
        Ok(json!({}))
    }

    /// The devices, the revoked ones too. Never the hash of a token.
    pub(super) fn remote_device_list(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let devices = self.remote_stores()?.devices.list_devices();
        Ok(json!({ "devices": devices.iter().map(Device::shown).collect::<Vec<_>>() }))
    }

    /// Shuts a device out: its next request is refused, its stream of
    /// events ends, and nothing is pushed to it any more.
    pub(super) fn remote_device_revoke(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let stores = self.remote_stores()?;
        let Some(device) = stores.devices.revoke_device(&id, time::now_ms())? else {
            return Err(ServiceError::new("not_found", format!("no device {id:?}")));
        };
        if let Err(e) = stores.push.forget_device(&device.id) {
            eprintln!(
                "nightherd-botd: cannot forget where device {} was told: {e}",
                device.id
            );
        }
        self.audited(
            audit::PERSON,
            None,
            KIND,
            format!("device revoked: {} ({})", device.name, device.id),
            "revoked",
        );
        Ok(json!({ "device": device.shown() }))
    }

    /// Where a webhook is called: at the gateway if it runs, else where it
    /// would. None when the settings name no address it may have.
    fn webhook_url(&self, webhook: &Webhook) -> Option<String> {
        let addr = self
            .remote_addr()
            .or_else(|| self.remote_settings().ok()?.addr().ok())?;
        Some(format!("{}/hooks/{}", base_url(addr), webhook.id))
    }

    fn webhook_json(&self, webhook: &Webhook) -> Value {
        json!({
            "id": webhook.id,
            "name": webhook.name,
            "url": self.webhook_url(webhook),
            "created_at": webhook.created_at,
            "last_received_at": webhook.last_received_at,
        })
    }

    /// A new webhook. Its secret is in the answer this once; afterwards
    /// only the vault has it.
    pub(super) fn webhook_create(&self, params: Params) -> Reply {
        params.only(&["name", "caller"])?;
        self.person_only(&params)?;
        let name = params.text("name")?;
        let created =
            self.remote_stores()?
                .webhooks
                .create_webhook(&self.vault, &name, time::now_ms())?;
        let webhook = &created.webhook;
        self.audited(
            audit::PERSON,
            None,
            KIND,
            format!("webhook created: {} ({})", webhook.name, webhook.id),
            "created",
        );
        let remote = self.remote_settings()?;
        let mut answer = json!({ "webhook": self.webhook_json(webhook), "url": self.webhook_url(webhook), "secret": created.secret });
        if !(remote.enabled && remote.hooks_enabled) {
            answer["note"] = json!(
                "calls are taken once remote access is on with webhooks (nightherd-botd remote on --hooks)"
            );
        }
        Ok(answer)
    }

    /// The webhooks. Never their secrets.
    pub(super) fn webhook_list(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let webhooks = self.remote_stores()?.webhooks.list();
        let remote = self.remote_settings()?;
        Ok(json!({
            "webhooks": webhooks.iter().map(|webhook| self.webhook_json(webhook)).collect::<Vec<_>>(),
            "hooks_enabled": remote.enabled && remote.hooks_enabled,
        }))
    }

    pub(super) fn webhook_delete(&self, params: Params) -> Reply {
        params.only(&["id", "caller"])?;
        self.person_only(&params)?;
        let id = params.text("id")?;
        let stores = self.remote_stores()?;
        let known = stores.webhooks.get(&id);
        if !stores.webhooks.delete_webhook(&self.vault, &id)? {
            return Err(ServiceError::new("not_found", format!("no webhook {id:?}")));
        }
        let name = known.map(|webhook| webhook.name).unwrap_or_default();
        self.audited(
            audit::PERSON,
            None,
            KIND,
            format!("webhook deleted: {name} ({id})"),
            "deleted",
        );
        Ok(json!({ "deleted": id }))
    }

    /// Where devices want to be told that a bot waits: whose, and since
    /// when. Not the addresses or the keys.
    pub(super) fn push_list(&self, params: Params) -> Reply {
        params.only(&["caller"])?;
        self.person_only(&params)?;
        let subscriptions = self.remote_stores()?.push.list();
        Ok(
            json!({ "subscriptions": subscriptions.iter().map(|one| one.shown()).collect::<Vec<_>>() }),
        )
    }

    // What the gateway asks for

    /// Answers a device. The gateway let the operation through its
    /// allowlist already and took out what would say who asks; here the
    /// device counts as the person, as it is one of theirs.
    fn remote_api(&self, op: &str, params: &Value, device: &Device) -> Response {
        let empty = Map::new();
        let params = params.as_object().unwrap_or(&empty);
        match op {
            "remote.read_list" | "remote.read_set" | "push.subscribe" | "push.unsubscribe" => {
                respond(self.remote_own(op, Params::own(params), device))
            }
            _ => {
                let mut request = Request::new(op);
                request.params = params.clone();
                let response = self.handle(&request);
                if op == "approval.decide" && response.ok {
                    let id = params.get("id").and_then(Value::as_str).unwrap_or_default();
                    let outcome = if params.get("allow") == Some(&json!(true)) {
                        "allowed"
                    } else {
                        "denied"
                    };
                    let summary = format!(
                        "approval {id} decided from device {} ({})",
                        device.name, device.id
                    );
                    self.audited(audit::PERSON, None, KIND, summary, outcome);
                }
                response
            }
        }
    }

    /// The operations that only the gateway has: they are about the device
    /// that asks.
    fn remote_own(&self, op: &str, params: Params, device: &Device) -> Reply {
        let stores = self.remote_stores()?;
        match op {
            "remote.read_list" => {
                params.only(&[])?;
                // What was read at the desktop is read here too.
                let (seen, _) = self.timeline.marks(&self.convs());
                let mut read: BTreeMap<String, Value> = BTreeMap::new();
                for (conv, cursor) in stores.read.get_all() {
                    read.insert(
                        conv,
                        json!({ "cursor": cursor.cursor, "updated_at": cursor.updated_at }),
                    );
                }
                for (conv, seq) in seen {
                    if read
                        .get(&conv)
                        .and_then(|known| known["cursor"].as_u64())
                        .is_none_or(|known| known < seq)
                    {
                        read.insert(conv, json!({ "cursor": seq, "updated_at": Value::Null }));
                    }
                }
                Ok(json!({ "read": read }))
            }
            "remote.read_set" => {
                params.only(&["conv", "cursor"])?;
                let conv = params.text("conv")?;
                let Some(cursor) = params.optional::<u64>("cursor")? else {
                    return Err(ServiceError::new("invalid", "missing \"cursor\""));
                };
                if !self.convs().contains(&conv) {
                    return Err(ServiceError::new(
                        "not_found",
                        format!("no conversation {conv:?}: it is bot:<id> or room:<id>"),
                    ));
                }
                let read = stores.read.set(&conv, cursor, time::now_ms())?;
                // And at the desktop, which goes by the timeline's own mark.
                if let Err(e) = self.timeline.see(&conv, Some(read.cursor), &self.at()) {
                    eprintln!("nightherd-botd: cannot mark {conv} as read: {e}");
                }
                Ok(json!({ "conv": conv, "cursor": read.cursor, "updated_at": read.updated_at }))
            }
            "push.subscribe" => {
                params.only(&["endpoint", "keys"])?;
                let endpoint = params.text("endpoint")?;
                let Some(keys) = params.optional::<PushKeys>("keys")? else {
                    return Err(ServiceError::new("invalid", "missing \"keys\""));
                };
                let subscription =
                    stores
                        .push
                        .subscribe(&device.id, &endpoint, keys, time::now_ms())?;
                Ok(json!({ "subscription": subscription.shown() }))
            }
            "push.unsubscribe" => {
                params.only(&["endpoint"])?;
                let removed = stores
                    .push
                    .unsubscribe(&device.id, &params.text("endpoint")?)?;
                Ok(json!({ "removed": removed }))
            }
            other => Err(ServiceError::new(
                "unknown_op",
                format!("unknown op {other:?}"),
            )),
        }
    }

    /// A signed call to a webhook: recorded once in the inbox of events,
    /// and gathered for the routines that wait for it (`on webhook <name>`).
    /// The same signed body again is the same event, whatever its headers
    /// say: only the body is signed, so only the body can tell one call
    /// from another. What it carries is data from outside.
    fn remote_hook(&self, call: &HookCall) -> Response {
        // An id of one webhook is never another's.
        let ext_id = format!("wh:{}:{}", call.webhook.id, call.digest);
        let mut payload = match &call.payload {
            Value::Object(fields) => fields.clone(),
            _ => Map::new(),
        };
        // Which webhook it was is the daemon's word, not the caller's.
        payload.insert("name".into(), json!(call.webhook.name));
        match self.take_event(WEBHOOK, WEBHOOK_EVENT, Some(ext_id), Value::Object(payload)) {
            Ok((Some(_), routines)) => {
                Response::ok(json!({ "duplicate": false, "routines": routines.len() }))
            }
            Ok((None, _)) => Response::ok(json!({ "duplicate": true, "routines": 0 })),
            Err(e) => Response::err(e.code, e.message),
        }
    }
}
