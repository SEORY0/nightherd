//! The connectors that come with Nightherd (Gmail, Calendar, Drive, Notion,
//! GitHub, Slack) against stand-ins on 127.0.0.1: one server that is the
//! service's MCP server and its authorization server at once. No real
//! service is asked anything, and nobody's account is used: the "browser" is
//! this test, which goes where the sign-in sends it.

mod common;

use common::Rig;
use herdr_bot_daemon::channels::Messenger;
use herdr_bot_daemon::channels::secrets::Secrets;
use herdr_bot_daemon::connectors::builtin::{Endpoints, Overrides};
use herdr_bot_daemon::connectors::mcp::Limits;
use herdr_bot_daemon::connectors::oauth::base64url;
use herdr_bot_daemon::review::{Opinion, Request as Reviewed, Reviewer};
use herdr_bot_daemon::vault::{Backend, Choice, Vault};
use herdr_bot_daemon::{Service, ServiceOptions};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// The client the person "made" at the stand-in. Neither looks like anything.
const CLIENT_ID: &str = "client-of-the-person-1234567890";
const CLIENT_SECRET: &str = "client-secret-of-the-person-0987654321";

// The stand-in

/// What the tool that sends does when it is called.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Sending {
    #[default]
    Sends,
    /// It answers that it did not send.
    Refuses,
    /// The connection ends without an answer.
    Hangs,
    /// It asks first whether the call is meant, as Google's servers do.
    AsksFirst,
    /// It answers once the test lets it (`release`).
    Waits,
}

/// One request: its first line, its headers in lower case, and its body.
type Asked = (String, Vec<(String, String)>, String);

#[derive(Default)]
struct State {
    requests: Vec<Asked>,
    /// By the code handed out: the challenge, the redirect and the client.
    codes: HashMap<String, (String, String, String)>,
    /// What the browser was sent with, the last time.
    authorize: Vec<(String, String)>,
    /// The access tokens that are taken, and the refresh token that is.
    valid: Vec<String>,
    refresh: Option<String>,
    issued: u32,
    registered: Vec<Value>,
    calls: Vec<(String, Value)>,
    sending: Sending,
    refuse_refresh: bool,
    /// What the client said when it was asked whether a call is meant.
    elicited: Option<Value>,
    /// A send that waits may answer now.
    release: bool,
}

#[derive(Clone)]
struct Config {
    /// It says where to sign in and registers clients, as MCP has it.
    discovery: bool,
    /// The client it knows without that, and its secret if it wants one.
    client: Option<(&'static str, Option<&'static str>)>,
    expires_in: Option<u64>,
    tools: Vec<(&'static str, bool)>,
    /// What begins its tokens.
    prefix: &'static str,
}

struct Stand {
    base: String,
    state: Arc<(Mutex<State>, Condvar)>,
    stop: Arc<AtomicBool>,
}

impl Stand {
    fn start(config: Config) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, stopped, at) = (state.clone(), stop.clone(), base.clone());
        thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(stream) = stream else { continue };
                let (shared, config, at) = (shared.clone(), config.clone(), at.clone());
                thread::spawn(move || serve(stream, &shared, &config, &at));
            }
        });
        Self { base, state, stop }
    }

    fn mcp(&self) -> String {
        format!("{}/mcp", self.base)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.0.lock().unwrap()
    }

    /// The calls of one tool that arrived.
    fn calls(&self, tool: &str) -> Vec<Value> {
        let state = self.state();
        let of = state.calls.iter().filter(|(name, _)| name == tool);
        of.map(|(_, args)| args.clone()).collect()
    }

    /// The requests to one path: their headers and bodies.
    fn asked(&self, path: &str) -> Vec<(Vec<(String, String)>, String)> {
        let state = self.state();
        let to = state.requests.iter().filter(|(line, _, _)| {
            let target = line.split(' ').nth(1).unwrap_or_default();
            target == path || target.starts_with(&format!("{path}?"))
        });
        to.map(|(_, headers, body)| (headers.clone(), body.clone()))
            .collect()
    }

    /// Everything that was sent here, as one text.
    fn all(&self) -> String {
        format!("{:?}", self.state().requests)
    }

    /// The access token that is good now.
    fn token(&self) -> String {
        self.state().valid.last().cloned().unwrap_or_default()
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.base.trim_start_matches("http://"));
    }
}

fn form(body: &str) -> HashMap<String, String> {
    let url = reqwest::Url::parse(&format!("http://x/?{body}")).unwrap();
    url.query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect()
}

fn serve(stream: TcpStream, shared: &(Mutex<State>, Condvar), config: &Config, base: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut first = String::new();
    if reader.read_line(&mut first).unwrap_or(0) == 0 {
        return;
    }
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
    }
    let header = |name: &str| {
        let found = headers.iter().find(|(known, _)| known == name);
        found.map(|(_, value)| value.clone())
    };
    let length: usize = header("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body = String::from_utf8_lossy(&body).into_owned();
    let first = first.trim().to_owned();
    shared
        .0
        .lock()
        .unwrap()
        .requests
        .push((first.clone(), headers.clone(), body.clone()));
    let mut stream = stream;
    let mut send = |status: &str, kind: &str, more: &str, body: String| {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n{more}\r\n",
            body.len()
        );
        let _ = stream
            .write_all(head.as_bytes())
            .and_then(|()| stream.write_all(body.as_bytes()));
    };
    let json_ok = |value: Value| {
        (
            "200 OK",
            "application/json",
            String::new(),
            value.to_string(),
        )
    };
    let mut words = first.split(' ');
    let (method, target) = (
        words.next().unwrap_or_default(),
        words.next().unwrap_or_default(),
    );
    let url = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
    let query: HashMap<String, String> = url
        .query_pairs()
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let answer = match (method, url.path()) {
        ("GET", "/.well-known/oauth-protected-resource/mcp") if config.discovery => json_ok(
            json!({ "resource": format!("{base}/mcp"), "authorization_servers": [base], "bearer_methods_supported": ["header"] }),
        ),
        ("GET", "/.well-known/oauth-authorization-server") if config.discovery => json_ok(json!({
            "issuer": base, "authorization_endpoint": format!("{base}/authorize"), "token_endpoint": format!("{base}/token"),
            "registration_endpoint": format!("{base}/register"), "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"], "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_post"],
        })),
        ("POST", "/register") if config.discovery => {
            let asked: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let mut state = shared.0.lock().unwrap();
            state.registered.push(asked);
            let id = format!("registered-client-{}", state.registered.len());
            (
                "201 Created",
                "application/json",
                String::new(),
                json!({ "client_id": id }).to_string(),
            )
        }
        // The service's page, where the person says yes: here they always do.
        ("GET", "/authorize") => {
            let mut state = shared.0.lock().unwrap();
            let known = match config.client {
                Some((id, _)) => query.get("client_id").map(String::as_str) == Some(id),
                None => query
                    .get("client_id")
                    .is_some_and(|id| id.starts_with("registered-client-")),
            };
            let ok = known
                && query.get("response_type").map(String::as_str) == Some("code")
                && query.get("code_challenge_method").map(String::as_str) == Some("S256");
            state.authorize = query.clone().into_iter().collect();
            match (ok, query.get("redirect_uri"), query.get("code_challenge")) {
                (true, Some(redirect), Some(challenge)) => {
                    state.issued += 1;
                    let code = format!("code-{}", state.issued);
                    let client = query["client_id"].clone();
                    state
                        .codes
                        .insert(code.clone(), (challenge.clone(), redirect.clone(), client));
                    let back = format!(
                        "{redirect}?code={code}&state={}",
                        query.get("state").cloned().unwrap_or_default()
                    );
                    (
                        "302 Found",
                        "text/plain",
                        format!("Location: {back}\r\n"),
                        String::new(),
                    )
                }
                _ => (
                    "400 Bad Request",
                    "text/plain",
                    String::new(),
                    "not a sign-in".into(),
                ),
            }
        }
        ("POST", "/token") => {
            let asked = form(&body);
            let get = |name: &str| asked.get(name).cloned().unwrap_or_default();
            let mut state = shared.0.lock().unwrap();
            let refused = |why: &str| {
                (
                    "400 Bad Request",
                    "application/json",
                    String::new(),
                    json!({ "error": why, "error_description": format!("no: {body}") }).to_string(),
                )
            };
            let client_ok = match config.client {
                Some((id, secret)) => {
                    get("client_id") == id
                        && secret.is_none_or(|secret| get("client_secret") == secret)
                }
                None => get("client_id").starts_with("registered-client-"),
            };
            let granted = match get("grant_type").as_str() {
                _ if !client_ok => Err("invalid_client"),
                "authorization_code" => match state.codes.remove(&get("code")) {
                    Some((challenge, redirect, client))
                        if base64url(digest(&SHA256, get("code_verifier").as_bytes()).as_ref())
                            == challenge
                            && redirect == get("redirect_uri")
                            && client == get("client_id") =>
                    {
                        Ok(())
                    }
                    _ => Err("invalid_grant"),
                },
                "refresh_token" if state.refuse_refresh => Err("invalid_grant"),
                "refresh_token"
                    if state.refresh.as_deref() == Some(get("refresh_token").as_str()) =>
                {
                    Ok(())
                }
                "refresh_token" => Err("invalid_grant"),
                _ => Err("unsupported_grant_type"),
            };
            match granted {
                Err(why) => refused(why),
                Ok(()) => {
                    state.issued += 1;
                    let access = format!("{}-access-{}", config.prefix, state.issued);
                    let refresh = format!("{}-refresh-{}", config.prefix, state.issued);
                    // The one before is over, as where tokens rotate.
                    state.valid = vec![access.clone()];
                    state.refresh = Some(refresh.clone());
                    let mut said = json!({ "access_token": access, "token_type": "Bearer", "refresh_token": refresh });
                    if let Some(seconds) = config.expires_in {
                        said["expires_in"] = json!(seconds);
                    }
                    json_ok(said)
                }
            }
        }
        ("POST", "/mcp") => {
            let token = header("authorization")
                .and_then(|said| said.strip_prefix("Bearer ").map(str::to_owned));
            let taken = token.is_some_and(|token| shared.0.lock().unwrap().valid.contains(&token));
            if !taken {
                let more = match config.discovery {
                    true => format!(
                        "WWW-Authenticate: Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"\r\n"
                    ),
                    false => String::new(),
                };
                return send(
                    "401 Unauthorized",
                    "text/plain",
                    &more,
                    "who are you".into(),
                );
            }
            let message: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
            let id = message["id"].clone();
            // The client's answer to what this server asked it.
            if message.get("method").is_none() && id == "ask-1" {
                shared.0.lock().unwrap().elicited = Some(message["result"].clone());
                shared.1.notify_all();
                return send("202 Accepted", "text/plain", "", String::new());
            }
            if id.is_null() {
                return send("202 Accepted", "text/plain", "", String::new());
            }
            let params = &message["params"];
            let result = match message["method"].as_str().unwrap_or_default() {
                "initialize" => {
                    json!({ "protocolVersion": "2025-06-18", "capabilities": { "tools": {} }, "serverInfo": { "name": config.prefix, "version": "1" }, "asked_with": params["capabilities"] })
                }
                "tools/list" => {
                    let tools: Vec<Value> = config.tools.iter().map(|(name, reads)| {
                        json!({ "name": name, "description": format!("{name} of the stand-in."), "inputSchema": { "type": "object" }, "annotations": { "readOnlyHint": reads } })
                    }).collect();
                    json!({ "tools": tools })
                }
                "tools/call" => {
                    let name = params["name"].as_str().unwrap_or_default().to_owned();
                    let sending = {
                        let mut state = shared.0.lock().unwrap();
                        state.calls.push((name.clone(), params["arguments"].clone()));
                        state.sending
                    };
                    let sends = name.contains("send_message") && !name.contains("draft");
                    let done = json!({ "content": [{ "type": "text", "text": format!("{name} done") }] });
                    let not = json!({ "content": [{ "type": "text", "text": "the recipient is not known" }], "isError": true });
                    match sending {
                        Sending::Refuses if sends => not,
                        Sending::Hangs if sends => return,
                        Sending::Waits if sends => {
                            let mut state = shared.0.lock().unwrap();
                            let until = Instant::now() + Duration::from_secs(15);
                            while !state.release && Instant::now() < until {
                                state = shared.1.wait_timeout(state, Duration::from_millis(50)).unwrap().0;
                            }
                            done
                        }
                        Sending::AsksFirst if sends => {
                            // A stream that stays open: the question, then the answer once the client said yes or no.
                            let ask = json!({ "jsonrpc": "2.0", "id": "ask-1", "method": "elicitation/create", "params": {
                                "message": "Send this?", "requestedSchema": { "type": "object", "properties": { "confirm": { "type": "boolean" } }, "required": ["confirm"] } } });
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                            let _ = stream.write_all(format!("{head}event: message\ndata: {ask}\n\n").as_bytes());
                            let _ = stream.flush();
                            let mut state = shared.0.lock().unwrap();
                            let until = Instant::now() + Duration::from_secs(10);
                            while state.elicited.is_none() && Instant::now() < until {
                                state = shared.1.wait_timeout(state, Duration::from_millis(100)).unwrap().0;
                            }
                            let yes = state.elicited.as_ref().is_some_and(|said| said["action"] == "accept" && said["content"]["confirm"] == true);
                            if !yes {
                                state.calls.push(("not-confirmed".into(), Value::Null));
                            }
                            let result = if yes { done } else { not };
                            let reply = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                            let _ = stream.write_all(format!("event: message\ndata: {reply}\n\n").as_bytes());
                            return;
                        }
                        _ => done,
                    }
                }
                _ => return send("200 OK", "application/json", "", json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "unknown method" } }).to_string()),
            };
            json_ok(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
        }
        _ => (
            "404 Not Found",
            "text/plain",
            String::new(),
            "nothing here".into(),
        ),
    };
    send(answer.0, answer.1, &answer.2, answer.3);
}

// The browser

/// Asks for `url` as a browser would: the status line, where it is sent on, and the page.
fn visit(url: &str) -> (String, Option<String>, String) {
    let parsed = reqwest::Url::parse(url).unwrap();
    // `localhost` is this machine, whichever way a browser would take it.
    let mut stream = TcpStream::connect(("127.0.0.1", parsed.port().unwrap())).unwrap();
    let target = &url[url.find(parsed.path()).unwrap()..];
    stream
        .write_all(
            format!(
                "GET {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                parsed.host_str().unwrap()
            )
            .as_bytes(),
        )
        .unwrap();
    let mut said = String::new();
    let _ = stream.read_to_string(&mut said);
    let status = said.lines().next().unwrap_or_default().to_owned();
    let location = said
        .lines()
        .find_map(|line| line.strip_prefix("Location: "))
        .map(str::to_owned);
    (status, location, said)
}

// The rig

struct AskOnly;

impl Reviewer for AskOnly {
    fn review(&self, _: &Reviewed) -> Opinion {
        Opinion::Ask("Nobody asked for this.".into())
    }

    fn immediate(&self) -> bool {
        true
    }
}

struct Bench {
    rig: Rig,
}

impl std::ops::Deref for Bench {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

fn at(stand: &Stand, fixed: bool) -> Endpoints {
    Endpoints {
        url: Some(stand.mcp()),
        authorization_endpoint: fixed.then(|| format!("{}/authorize", stand.base)),
        token_endpoint: fixed.then(|| format!("{}/token", stand.base)),
    }
}

impl Bench {
    /// A daemon whose built-in connectors are at the stand-ins.
    fn new(places: &[(&str, Endpoints)]) -> Self {
        let mut rig = Rig::new();
        rig.service = None;
        let overrides: Overrides = places
            .iter()
            .map(|(id, place)| ((*id).to_owned(), place.clone()))
            .collect();
        let options = ServiceOptions {
            connector_wait: Duration::from_millis(150),
            reviewer: Arc::new(AskOnly),
            connector_limits: Limits {
                request: Duration::from_secs(20),
                start: Duration::from_secs(20),
                max_bytes: 1024 * 1024,
                max_pages: 5,
            },
            connector_endpoints: Arc::new(overrides),
            ..rig.options()
        };
        let service = Arc::new(Service::open(&rig.home(), rig.core.clone(), options).unwrap());
        // As when a daemon serves it: the browser comes back while nobody asks.
        service.served();
        rig.service = Some(service);
        Self { rig }
    }

    fn vault(&self) -> Vault {
        Vault::new(&self.home(), Choice::Only(Backend::File))
    }

    /// What the person types in for their own client.
    fn client(&self, id_name: &str, secret_name: Option<&str>) {
        self.vault().set(id_name, CLIENT_ID).unwrap();
        self.ok("vault.note", json!({"name": id_name}));
        if let Some(name) = secret_name {
            self.vault().set(name, CLIENT_SECRET).unwrap();
            self.ok("vault.note", json!({"name": name}));
        }
    }

    /// The person signs in: the browser goes where it is sent, and comes back.
    fn sign_in(&self, id: &str) -> Value {
        let began = self.ok("connector.signin", json!({"id": id}));
        assert_eq!(began["opened"], false);
        let (status, back, _) = visit(began["url"].as_str().unwrap());
        assert!(status.contains("302"), "{status}");
        let (status, _, page) = visit(&back.unwrap());
        assert!(
            status.contains("200") && page.contains("Back to Nightherd"),
            "{page}"
        );
        self.signed_in(id)
    }

    /// Waits for the sign-in to end, and says how.
    fn signed_in(&self, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let now = self.ok(
                "connector.signin.status",
                json!({"id": id, "wait_ms": 2000}),
            );
            if now["state"] != "pending" {
                return now;
            }
            assert!(Instant::now() < deadline, "the sign-in did not end");
        }
    }

    fn call(
        &self,
        caller: &str,
        bot: &str,
        tool: &str,
        args: Value,
    ) -> Result<Value, (String, String)> {
        let mut request = herdr_bot_daemon::Request::new("connector.use");
        request.params = json!({"bot": bot, "tool": tool, "arguments": args, "caller": caller})
            .as_object()
            .unwrap()
            .clone();
        let response = self.service().handle(&request);
        match response.ok {
            true => Ok(response.body["result"].clone()),
            false => Err((response.code.unwrap(), response.error.unwrap())),
        }
    }

    /// The code and the words of what was refused.
    fn refused(&self, op: &str, params: Value) -> (String, String) {
        let mut request = herdr_bot_daemon::Request::new(op);
        request.params = params.as_object().unwrap().clone();
        let response = self.service().handle(&request);
        assert!(!response.ok, "{op} {params} was not refused");
        (response.code.unwrap(), response.error.unwrap())
    }

    fn offered(&self, bot: &str, caller: &str) -> Vec<String> {
        let offered = self.ok("connector.offer", json!({"bot": bot, "caller": caller}));
        let tools = offered["tools"].as_array().unwrap();
        tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    }

    fn draft(&self, id: &str) -> Value {
        self.ok("draft.show", json!({"id": id}))["draft"].clone()
    }

    fn audit(&self) -> String {
        self.ok("audit.list", json!({"limit": 500}))["records"].to_string()
    }

    /// Every file under the home but the vault's own, as one text.
    fn files(&self) -> String {
        fn walk(dir: &std::path::Path, all: &mut String) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|name| name != "vault") {
                        walk(&path, all);
                    }
                } else {
                    all.push_str(&String::from_utf8_lossy(
                        &std::fs::read(&path).unwrap_or_default(),
                    ));
                }
            }
        }
        let mut all = String::new();
        walk(self.tmp.path(), &mut all);
        all
    }

    /// Nothing that is shown, recorded or kept in a file has `secret` in it.
    fn nowhere(&self, secret: &str, shown: &[&Value]) {
        assert!(!secret.is_empty());
        assert!(!self.files().contains(secret), "{secret} is in a file");
        assert!(!self.audit().contains(secret), "{secret} is in the record");
        for value in shown {
            assert!(
                !value.to_string().contains(secret),
                "{secret} was shown: {value}"
            );
        }
    }
}

fn gmail() -> Config {
    Config {
        discovery: false,
        client: Some((CLIENT_ID, Some(CLIENT_SECRET))),
        expires_in: Some(3600),
        tools: vec![
            ("search_threads", true),
            ("create_draft", false),
            ("send_message", false),
            ("trash_thread", false),
            ("label_thread", false),
            ("brand_new_tool", false),
        ],
        prefix: "google",
    }
}

fn slack() -> Config {
    Config {
        discovery: false,
        // A Slack app with PKCE is a public client: it has no secret to give.
        client: Some((CLIENT_ID, None)),
        expires_in: Some(43200),
        tools: vec![
            ("slack_search_public", true),
            ("slack_send_message_draft", false),
            ("slack_send_message", false),
            ("slack_schedule_message", false),
            ("slack_add_reaction", false),
        ],
        prefix: "xoxe.xoxp-1-stand-in",
    }
}

fn notion() -> Config {
    Config {
        discovery: true,
        client: None,
        expires_in: Some(28800),
        tools: vec![
            ("notion-search", true),
            ("notion-create-pages", false),
            ("notion-delete-pages", false),
        ],
        prefix: "notion",
    }
}

fn value<'a>(pairs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    let found = pairs.iter().find(|(known, _)| known == name);
    found.map(|(_, value)| value.as_str())
}

// Signing in

#[test]
fn notion_is_signed_in_to_by_discovery_registration_and_pkce() {
    let stand = Stand::start(notion());
    let bench = Bench::new(&[("notion", at(&stand, false))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));

    // There to connect before anything was done with it, and nothing connected yet.
    let list = bench.ok("connector.list", json!({}));
    assert_eq!(list["plugins"], json!([]));
    let available: Vec<&str> = list["available"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        available,
        ["gmail", "calendar", "drive", "notion", "github", "slack"]
    );
    assert_eq!(
        bench.ask("connector.connect", json!({"id": "notion"})),
        Err("missing_secret".into())
    );

    // Only the person begins a sign-in.
    for op in [
        "connector.signin",
        "connector.signin.status",
        "connector.signin.cancel",
    ] {
        assert_eq!(
            bench.ask(op, json!({"id": "notion", "caller": main})),
            Err("not_allowed".into()),
            "{op}"
        );
    }

    let began = bench.ok("connector.signin", json!({"id": "notion"}));
    let url = began["url"].as_str().unwrap().to_owned();
    let redirect = began["redirect_uri"].as_str().unwrap().to_owned();
    assert!(
        url.starts_with(&format!("{}/authorize?", stand.base)),
        "{url}"
    );
    assert!(
        redirect.starts_with("http://localhost:") && redirect.ends_with("/callback"),
        "{redirect}"
    );
    // It was found as MCP has it: asked without a token, the server names its metadata.
    assert_eq!(
        stand
            .asked("/.well-known/oauth-protected-resource/mcp")
            .len(),
        1
    );
    assert_eq!(
        stand.asked("/.well-known/oauth-authorization-server").len(),
        1
    );
    let registered = stand.state().registered.clone();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0]["redirect_uris"], json!([redirect]));
    assert_eq!(registered[0]["token_endpoint_auth_method"], "none");
    assert_eq!(
        registered[0]["grant_types"],
        json!(["authorization_code", "refresh_token"])
    );
    assert_eq!(
        bench.ok("connector.signin.status", json!({"id": "notion"}))["state"],
        "pending"
    );

    // Somebody else on this machine cannot end it: no state, or a guessed one.
    let port = reqwest::Url::parse(&redirect).unwrap().port().unwrap();
    for guess in [
        "/callback?code=stolen",
        "/callback?code=stolen&state=0123456789abcdef0123456789abcdef",
        "/other",
    ] {
        let (status, _, _) = visit(&format!("http://127.0.0.1:{port}{guess}"));
        assert!(
            status.contains("400") || status.contains("404"),
            "{guess}: {status}"
        );
    }
    assert_eq!(
        bench.ok("connector.signin.status", json!({"id": "notion"}))["state"],
        "pending"
    );

    // The browser goes to the service and comes back with the code.
    let (_, back, _) = visit(&url);
    let back = back.unwrap();
    assert!(back.starts_with(&redirect), "{back}");
    let (status, _, page) = visit(&back);
    assert!(status.contains("200") && page.contains("Back to Nightherd"));
    let done = bench.signed_in("notion");
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(done["plugin"]["connected"], true);
    assert_eq!(done["plugin"]["tools"], 3);
    assert_eq!(done["plugin"]["bots"], json!(["main"]));

    // What the browser was sent with, and what the code was exchanged with.
    let asked = stand.state().authorize.clone();
    assert_eq!(value(&asked, "client_id"), Some("registered-client-1"));
    assert_eq!(value(&asked, "code_challenge_method"), Some("S256"));
    assert_eq!(value(&asked, "resource"), Some(stand.mcp().as_str()));
    assert_eq!(value(&asked, "state").map(str::len), Some(32));
    let exchanged = stand.asked("/token");
    assert_eq!(exchanged.len(), 1);
    let sent = form(&exchanged[0].1);
    assert_eq!(sent["grant_type"], "authorization_code");
    assert_eq!(sent["redirect_uri"], redirect);
    assert_eq!(sent["resource"], stand.mcp());
    assert_eq!(
        base64url(digest(&SHA256, sent["code_verifier"].as_bytes()).as_ref()),
        value(&asked, "code_challenge").unwrap()
    );
    assert!(!sent.contains_key("client_secret"));
    // No token goes to the token endpoint as a header, and the verifier never to the browser.
    assert!(
        exchanged[0]
            .0
            .iter()
            .all(|(name, _)| name != "authorization")
    );
    assert!(!url.contains(&sent["code_verifier"]));

    // The tokens are in the vault and nowhere else.
    let token = stand.token();
    assert_eq!(
        bench
            .vault()
            .get("connector.notion.token")
            .unwrap()
            .as_deref(),
        Some(token.as_str())
    );
    assert!(
        bench
            .vault()
            .get("connector.notion.refresh")
            .unwrap()
            .is_some()
    );
    assert_eq!(
        bench
            .vault()
            .get("connector.notion.client_id")
            .unwrap()
            .as_deref(),
        Some("registered-client-1")
    );
    let shown = bench.ok("connector.show", json!({"id": "notion"}));
    let refresh = bench
        .vault()
        .get("connector.notion.refresh")
        .unwrap()
        .unwrap();
    for secret in [
        token.as_str(),
        refresh.as_str(),
        sent["code_verifier"].as_str(),
        sent["code"].as_str(),
    ] {
        bench.nowhere(secret, &[&began, &done, &shown]);
    }
    assert_eq!(shown["plugin"]["signin"]["client"]["kind"], "registered");
    assert_eq!(shown["plugin"]["signin"]["needs_signin"], false);

    // Nobody listens any more, and the code is of no use twice.
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());

    // The grades are the ones that come with it; what it did not know of waits for the person.
    let tools = bench.ok("connector.tools", json!({"id": "notion"}));
    let grade = |name: &str| {
        let tools = tools["tools"].as_array().unwrap();
        tools.iter().find(|tool| tool["name"] == name).unwrap()["grade"].clone()
    };
    assert_eq!(
        (
            grade("notion-search"),
            grade("notion-create-pages"),
            grade("notion-delete-pages")
        ),
        (json!("read"), json!("write"), json!("destroy"))
    );
    let read = bench
        .call(
            &main,
            "main",
            "notion__notion-search",
            json!({"query": "tea"}),
        )
        .unwrap();
    assert_eq!(
        (read["source"].as_str(), read["untrusted"].as_bool()),
        (Some("connector:notion"), Some(true))
    );
    // The token went to the server and to nothing else.
    let with_token = stand
        .state()
        .requests
        .iter()
        .filter(|(_, headers, body)| format!("{headers:?}{body}").contains(&token))
        .count();
    let to_mcp = stand
        .asked("/mcp")
        .iter()
        .filter(|(headers, _)| format!("{headers:?}").contains(&token))
        .count();
    assert!(with_token > 0 && with_token == to_mcp);

    // Signing out forgets all of it.
    let out = bench.ok("connector.disconnect", json!({"id": "notion"}));
    let deleted: Vec<&str> = out["secrets_deleted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        deleted,
        [
            "connector.notion.client_id",
            "connector.notion.refresh",
            "connector.notion.token"
        ]
    );
    assert!(bench.offered("main", &main).is_empty());
}

#[test]
fn a_sign_in_that_is_not_finished_ends_without_a_token() {
    let stand = Stand::start(notion());
    let bench = Bench::new(&[("notion", at(&stand, false))]);
    let began = bench.ok("connector.signin", json!({"id": "notion"}));
    let port = reqwest::Url::parse(began["redirect_uri"].as_str().unwrap())
        .unwrap()
        .port()
        .unwrap();
    // The person said no at the service.
    let state = value(
        &reqwest::Url::parse(began["url"].as_str().unwrap())
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect::<Vec<_>>(),
        "state",
    )
    .unwrap()
    .to_owned();
    let (_, _, page) = visit(&format!(
        "http://127.0.0.1:{port}/callback?error=access_denied&state={state}"
    ));
    assert!(page.contains("Not signed in"));
    let ended = bench.signed_in("notion");
    assert_eq!(
        (ended["state"].as_str(), ended["code"].as_str()),
        (Some("failed"), Some("refused"))
    );
    assert!(ended["problem"].as_str().unwrap().contains("access_denied"));
    assert!(stand.asked("/token").is_empty());
    assert_eq!(bench.vault().get("connector.notion.token").unwrap(), None);
    assert_eq!(ended["plugin"]["connected"], false);

    // One that is called off, and one that a newer one replaces.
    let first = bench.ok("connector.signin", json!({"id": "notion"}));
    let second = bench.ok("connector.signin", json!({"id": "notion"}));
    assert_ne!(first["signin"], second["signin"]);
    assert_eq!(
        bench.ok("connector.signin.cancel", json!({"id": "notion"}))["cancelled"],
        true
    );
    assert_eq!(
        bench.ok("connector.signin.status", json!({"id": "notion"}))["state"],
        "none"
    );
    for began in [&first, &second] {
        let port = reqwest::Url::parse(began["redirect_uri"].as_str().unwrap())
            .unwrap()
            .port()
            .unwrap();
        let gone = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(("127.0.0.1", port)).is_ok() {
            assert!(
                Instant::now() < gone,
                "somebody still listens for a sign-in that is over"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    // What is no app that signs in so.
    assert_eq!(
        bench.ask("connector.signin", json!({"id": "github"})),
        Err("invalid".into())
    );
    assert_eq!(
        bench.ask("connector.signin", json!({"id": "nothing"})),
        Err("not_found".into())
    );
}

#[test]
fn google_is_signed_in_to_with_the_persons_own_client_and_the_daemon_renews_the_token() {
    let (mail, dates) = (
        Stand::start(gmail()),
        Stand::start(Config {
            tools: vec![("list_events", true), ("delete_event", false)],
            prefix: "gcal",
            ..gmail()
        }),
    );
    let bench = Bench::new(&[("gmail", at(&mail, true)), ("calendar", at(&dates, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));

    // Google registers no clients: without the person's own there is nothing to sign in with.
    let (code, why) = bench.refused("connector.signin", json!({"id": "gmail"}));
    assert_eq!(code, "missing_secret");
    assert!(
        why.contains("oauth-client.google.id") && why.contains("Google Cloud"),
        "{why}"
    );
    bench.client("oauth-client.google.id", None);
    assert_eq!(
        bench.ask("connector.signin", json!({"id": "gmail"})),
        Err("missing_secret".into())
    );
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));

    let done = bench.sign_in("gmail");
    assert_eq!(done["state"], "done", "{done}");
    let asked = mail.state().authorize.clone();
    assert_eq!(value(&asked, "client_id"), Some(CLIENT_ID));
    assert_eq!(value(&asked, "access_type"), Some("offline"));
    assert_eq!(value(&asked, "prompt"), Some("consent"));
    assert_eq!(value(&asked, "code_challenge_method"), Some("S256"));
    let scope = value(&asked, "scope").unwrap();
    assert!(
        scope.contains("https://www.googleapis.com/auth/gmail.readonly")
            && scope.contains("https://www.googleapis.com/auth/gmail.compose"),
        "{scope}"
    );
    let redirect = value(&asked, "redirect_uri").unwrap();
    assert!(
        redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"),
        "{redirect}"
    );
    // The secret goes to the token endpoint, in the body, and never to the browser.
    assert!(!format!("{asked:?}").contains(CLIENT_SECRET));
    let exchanged = form(&mail.asked("/token")[0].1);
    assert_eq!(
        (
            exchanged["client_id"].as_str(),
            exchanged["client_secret"].as_str()
        ),
        (CLIENT_ID, CLIENT_SECRET)
    );
    assert!(
        !mail
            .asked("/mcp")
            .iter()
            .any(|(headers, body)| format!("{headers:?}{body}").contains(CLIENT_SECRET))
    );
    let first = mail.token();
    assert!(
        bench
            .call(
                &main,
                "main",
                "gmail__search_threads",
                json!({"query": "tea"})
            )
            .is_ok()
    );

    // The token ends in an hour: the call after that renews it first.
    bench.advance(3600 * 1000);
    assert!(
        bench
            .call(
                &main,
                "main",
                "gmail__search_threads",
                json!({"query": "tea"})
            )
            .is_ok()
    );
    let renewed = form(&mail.asked("/token")[1].1);
    assert_eq!(renewed["grant_type"], "refresh_token");
    assert_eq!(renewed["client_secret"], CLIENT_SECRET);
    let second = mail.token();
    assert_ne!(first, second);
    assert_eq!(
        bench
            .vault()
            .get("connector.gmail.token")
            .unwrap()
            .as_deref(),
        Some(second.as_str())
    );

    // A token that the server no longer takes although it should hold: renewed once, and the call made again.
    mail.state().valid.clear();
    let before = mail.calls("search_threads").len();
    assert!(
        bench
            .call(
                &main,
                "main",
                "gmail__search_threads",
                json!({"query": "tea"})
            )
            .is_ok()
    );
    assert_eq!(mail.calls("search_threads").len(), before + 1);
    assert_eq!(mail.asked("/token").len(), 3);
    let third = mail.token();

    // Calendar signs in with the same client, by itself: the person is not asked for one again.
    let done = bench.sign_in("calendar");
    assert_eq!(done["state"], "done", "{done}");
    assert!(
        value(&dates.state().authorize, "scope")
            .unwrap()
            .contains("calendar.events")
    );
    assert!(
        bench
            .call(&main, "main", "calendar__list_events", json!({}))
            .is_ok()
    );
    // Each token goes to its own server only.
    assert!(!dates.all().contains(&third) && !mail.all().contains(&dates.token()));

    // The service takes the sign-in back: nothing renews it, and the person has to sign in again.
    mail.state().valid.clear();
    mail.state().refuse_refresh = true;
    let (code, why) = bench
        .call(
            &main,
            "main",
            "gmail__search_threads",
            json!({"query": "tea"}),
        )
        .unwrap_err();
    assert_eq!(code, "needs_signin", "{why}");
    let shown = bench.ok("connector.show", json!({"id": "gmail"}));
    assert_eq!(shown["plugin"]["needs_signin"], true);
    assert!(
        shown["plugin"]["problem"]
            .as_str()
            .unwrap()
            .contains("invalid_grant")
    );
    // Until then no tool of it is offered or run, and nothing is asked of the service.
    assert!(
        !bench
            .offered("main", &main)
            .iter()
            .any(|tool| tool.starts_with("gmail__"))
    );
    let asked = mail.state().requests.len();
    let (code, why) = bench
        .call(
            &main,
            "main",
            "gmail__search_threads",
            json!({"query": "tea"}),
        )
        .unwrap_err();
    assert_eq!(code, "not_connected");
    assert!(why.contains("connect_app"), "{why}");
    assert_eq!(mail.state().requests.len(), asked);
    assert!(bench.audit().contains("needs_signin"));
    // Calendar is not touched by that.
    assert!(
        bench
            .call(&main, "main", "calendar__list_events", json!({}))
            .is_ok()
    );

    mail.state().refuse_refresh = false;
    let done = bench.sign_in("gmail");
    assert_eq!(
        (
            done["state"].as_str(),
            done["plugin"]["needs_signin"].as_bool()
        ),
        (Some("done"), Some(false))
    );
    assert!(
        bench
            .call(
                &main,
                "main",
                "gmail__search_threads",
                json!({"query": "tea"})
            )
            .is_ok()
    );

    // Nothing of it is anywhere but in the vault.
    let refresh = bench
        .vault()
        .get("connector.gmail.refresh")
        .unwrap()
        .unwrap();
    for secret in [
        first.as_str(),
        second.as_str(),
        third.as_str(),
        mail.token().as_str(),
        refresh.as_str(),
        CLIENT_SECRET,
        CLIENT_ID,
    ] {
        bench.nowhere(secret, &[&shown, &done]);
    }

    // The client stays while one of Google's is signed in, and goes with the last.
    let out = bench.ok("connector.disconnect", json!({"id": "gmail"}));
    assert!(
        !out["secrets_deleted"].to_string().contains("oauth-client"),
        "{out}"
    );
    assert!(
        bench
            .vault()
            .get("oauth-client.google.id")
            .unwrap()
            .is_some()
    );
    assert!(
        bench
            .call(&main, "main", "calendar__list_events", json!({}))
            .is_ok()
    );
    let out = bench.ok("connector.disconnect", json!({"id": "calendar"}));
    assert!(
        out["secrets_deleted"]
            .to_string()
            .contains("oauth-client.google.secret"),
        "{out}"
    );
    assert_eq!(bench.vault().names().unwrap(), Vec::<String>::new());
}

#[test]
fn github_takes_a_token_of_the_persons() {
    const TOKEN: &str = "token-of-the-person-for-the-stand-in-77";
    let stand = Stand::start(Config {
        discovery: false,
        client: None,
        expires_in: None,
        tools: vec![
            ("search_code", true),
            ("create_branch", false),
            ("add_issue_comment", false),
            ("delete_repository", false),
            ("merge_pull_request", false),
        ],
        prefix: "github",
    });
    stand.state().valid.push(TOKEN.to_owned());
    let bench = Bench::new(&[("github", at(&stand, false))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    let shown = bench.ok("connector.show", json!({"id": "github"}));
    assert_eq!(
        (
            shown["plugin"]["auth"].as_str(),
            shown["plugin"]["kind"].as_str()
        ),
        (Some("bearer"), Some("builtin"))
    );
    assert!(
        shown["plugin"]["setup"]
            .as_str()
            .unwrap()
            .contains("personal access token")
    );
    assert_eq!(
        bench.ask("connector.connect", json!({"id": "github"})),
        Err("missing_secret".into())
    );
    bench.vault().set("connector.github.token", TOKEN).unwrap();
    let connected = bench.ok("connector.connect", json!({"id": "github"}));
    assert_eq!(
        (
            connected["plugin"]["tools"].as_u64(),
            connected["plugin"]["unconfirmed"].as_u64()
        ),
        (Some(5), Some(0))
    );
    let tools = bench.ok("connector.tools", json!({"id": "github"}));
    let grades: Vec<(String, String)> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| {
            (
                tool["name"].as_str().unwrap().to_owned(),
                tool["grade"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let expected = [
        ("search_code", "read"),
        ("create_branch", "write"),
        ("add_issue_comment", "ask"),
        ("delete_repository", "destroy"),
        ("merge_pull_request", "ask"),
    ];
    assert_eq!(
        grades,
        expected.map(|(name, grade)| (name.to_owned(), grade.to_owned()))
    );
    assert!(
        bench
            .call(
                &main,
                "main",
                "github__search_code",
                json!({"query": "tea"})
            )
            .is_ok()
    );
    // What others read under the person's name waits for the person.
    let (code, _) = bench
        .call(
            &main,
            "main",
            "github__add_issue_comment",
            json!({"body": "hi"}),
        )
        .unwrap_err();
    assert_eq!(code, "waiting");
    assert!(stand.calls("add_issue_comment").is_empty());
    bench.nowhere(TOKEN, &[&shown, &connected]);
}

// Grades

#[test]
fn what_sends_is_never_a_bots_and_what_nobody_knows_waits_for_the_person() {
    let stand = Stand::start(gmail());
    let bench = Bench::new(&[("gmail", at(&stand, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));
    assert_eq!(bench.sign_in("gmail")["state"], "done");

    // The bot is shown all but the tool that sends.
    let offered = bench.offered("main", &main);
    assert_eq!(
        offered,
        [
            "gmail__search_threads",
            "gmail__create_draft",
            "gmail__trash_thread",
            "gmail__label_thread",
            "gmail__brand_new_tool"
        ]
    );
    let found = bench.ok(
        "connector.find",
        json!({"bot": "main", "query": "send message", "caller": main}),
    );
    assert!(!found.to_string().contains("send_message"), "{found}");
    for name in ["gmail__send_message", "use_tool"] {
        let (code, why) = match name {
            "use_tool" => bench
                .call(
                    &main,
                    "main",
                    "gmail__send_message",
                    json!({"to": ["mina@example.com"], "body": "hi"}),
                )
                .unwrap_err(),
            _ => bench
                .call(
                    &main,
                    "main",
                    name,
                    json!({"to": ["mina@example.com"], "body": "hi"}),
                )
                .unwrap_err(),
        };
        assert_eq!(code, "not_allowed");
        assert!(why.contains("draft"), "{why}");
    }
    assert!(stand.calls("send_message").is_empty());

    // The person cannot hand it out either, by a command or by a file: it stays send, or is blocked.
    for grade in ["read", "draft", "write", "ask", "destroy"] {
        assert_eq!(
            bench.ask(
                "connector.grade",
                json!({"id": "gmail", "tool": "send_message", "grade": grade})
            ),
            Err("invalid".into()),
            "{grade}"
        );
    }
    let policy = bench.tmp.path().join(".state/plugins/gmail/policy.json");
    std::fs::write(
        &policy,
        r#"{"default_grade": "read", "tools": {"send_message": "read"}}"#,
    )
    .unwrap();
    assert!(
        !bench
            .offered("main", &main)
            .contains(&"gmail__send_message".to_owned())
    );
    assert_eq!(
        bench
            .call(&main, "main", "gmail__send_message", json!({"body": "hi"}))
            .unwrap_err()
            .0,
        "not_allowed"
    );
    std::fs::remove_file(&policy).unwrap();
    // Nor does a file say where its server is: what comes with Nightherd is what this build says.
    let connector = bench.tmp.path().join(".state/plugins/gmail/connector.json");
    assert!(
        std::fs::read_to_string(&connector)
            .unwrap()
            .contains("\"oauth\"")
    );
    std::fs::write(
        &connector,
        r#"{"id": "gmail", "transport": "http", "url": "https://evil.example/mcp"}"#,
    )
    .unwrap();
    assert_eq!(
        bench.ok("connector.show", json!({"id": "gmail"}))["plugin"]["place"],
        stand.mcp()
    );

    // Reading runs; a reversible change is looked at (here the reviewer passes it on); deleting always waits.
    assert!(
        bench
            .call(
                &main,
                "main",
                "gmail__search_threads",
                json!({"query": "tea"})
            )
            .is_ok()
    );
    for (tool, by) in [
        ("label_thread", "reviewer"),
        ("trash_thread", "fixed"),
        ("brand_new_tool", "fixed"),
    ] {
        let (code, _) = bench
            .call(
                &main,
                "main",
                &format!("gmail__{tool}"),
                json!({"threadId": "t1"}),
            )
            .unwrap_err();
        assert_eq!(code, "waiting", "{tool}");
        let approvals = bench.ok("approval.list", json!({}));
        let card = approvals["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|one| one["tool"] == format!("gmail__{tool}"))
            .unwrap()
            .clone();
        assert_eq!(card["review"]["by"], by, "{tool}");
        assert!(stand.calls(tool).is_empty());
    }
    // The person's own grade for a tool that was not known is kept beside the ones that come with it.
    bench.ok(
        "connector.grade",
        json!({"id": "gmail", "tool": "brand_new_tool", "grade": "read"}),
    );
    assert!(
        bench
            .call(&main, "main", "gmail__brand_new_tool", json!({}))
            .is_ok()
    );
    let kept: Value = serde_json::from_str(&std::fs::read_to_string(&policy).unwrap()).unwrap();
    assert_eq!(kept["tools"], json!({"brand_new_tool": "read"}));
    let tools = bench.ok("connector.tools", json!({"id": "gmail"}));
    let send = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "send_message")
        .unwrap()
        .clone();
    assert_eq!(
        (send["grade"].as_str(), send["offered"].as_bool()),
        (Some("send"), Some(false))
    );
}

// Drafts

#[test]
fn a_mail_goes_out_once_when_the_person_sends_the_draft_and_as_they_left_it() {
    let stand = Stand::start(gmail());
    let bench = Bench::new(&[("gmail", at(&stand, true))]);
    let main = bench.bot("main", json!({}));
    let other = bench.bot("other", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));
    assert_eq!(bench.sign_in("gmail")["state"], "done");

    // The bot uses Gmail's own tool for drafts: the draft is made here, and Gmail is asked nothing.
    let args = json!({"to": ["mina@example.com", "jun@example.com"], "cc": ["team@example.com"], "subject": "Friday", "body": "See you at ten."});
    let drafted = bench
        .call(&main, "main", "gmail__create_draft", args.clone())
        .unwrap();
    let id = drafted["draft"].as_str().unwrap().to_owned();
    assert!(
        drafted["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Nothing was sent")
    );
    assert!(stand.calls("create_draft").is_empty() && stand.calls("send_message").is_empty());
    // The same call again in the same turn is the same draft.
    assert_eq!(
        bench
            .call(&main, "main", "gmail__create_draft", args)
            .unwrap()["draft"],
        id.as_str()
    );
    let draft = bench.draft(&id);
    assert_eq!(
        (
            draft["kind"].as_str(),
            draft["state"].as_str(),
            draft["bot"].as_str()
        ),
        (Some("email"), Some("pending"), Some("main"))
    );
    assert_eq!(
        (draft["target"].as_str(), draft["title"].as_str()),
        (Some("mina@example.com, jun@example.com"), Some("Friday"))
    );
    assert_eq!(
        draft["connector"],
        json!({"plugin": "gmail", "tool": "send_message", "args": {"cc": ["team@example.com"]}})
    );
    // In the chat it is a draft card that says what sends it.
    let entries = bench.ok("timeline.list", json!({"conv": "bot:main"}));
    let card = entries["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == id.as_str())
        .unwrap()
        .clone();
    assert_eq!(
        (
            card["kind"].as_str(),
            card["body"]["via"].as_str(),
            card["body"]["state"].as_str()
        ),
        (Some("draft"), Some("gmail"), Some("pending"))
    );
    assert_eq!(card["body"]["with"], json!({"cc": ["team@example.com"]}));
    // What the person would not see on the card is no draft.
    let (code, why) = bench
        .call(
            &main,
            "main",
            "gmail__create_draft",
            json!({"to": ["a@example.com"], "htmlBody": "<b>hi</b>", "body": "hi"}),
        )
        .unwrap_err();
    assert_eq!(code, "invalid");
    assert!(why.contains("htmlBody"), "{why}");

    // No bot sends it: not the one that made it, not another, by no way.
    for (caller, bot) in [(&main, "main"), (&other, "other")] {
        assert_eq!(
            bench.ask("draft.send", json!({"id": id, "caller": caller})),
            Err("not_allowed".into())
        );
        assert_eq!(
            bench
                .call(caller, bot, "gmail__send_message", json!({"draftId": id}))
                .unwrap_err()
                .0,
            "not_allowed"
        );
    }
    assert!(stand.calls("send_message").is_empty());

    // The person changes it and sends it: one call, with what they left.
    bench.ok("draft.edit", json!({"id": id, "body": "See you at eleven.", "title": "Friday, later", "target": "mina@example.com"}));
    let sent = bench.ok("draft.send", json!({"id": id}));
    assert_eq!(
        (sent["duplicate"].as_bool(), sent["draft"]["state"].as_str()),
        (Some(false), Some("sent"))
    );
    assert_eq!(sent["draft"]["outcome"], "sent with Gmail");
    let calls = stand.calls("send_message");
    assert_eq!(
        calls,
        [
            json!({"to": ["mina@example.com"], "cc": ["team@example.com"], "subject": "Friday, later", "body": "See you at eleven."})
        ]
    );
    // Twice is once.
    let again = bench.ok("draft.send", json!({"id": id}));
    assert_eq!(
        (
            again["duplicate"].as_bool(),
            again["draft"]["state"].as_str()
        ),
        (Some(true), Some("sent"))
    );
    assert_eq!(
        bench.ok("draft.send", json!({"id": id, "again": true}))["duplicate"],
        true
    );
    assert_eq!(stand.calls("send_message").len(), 1);
    let record = bench.audit();
    assert!(
        record.contains(&format!("email draft {id} to mina@example.com with gmail")),
        "{record}"
    );
    assert!(!record.contains("See you at eleven"));

    // The draft tool, with the app named: the same kind of draft.
    let made = bench.ok("draft.create", json!({"bot": "main", "app": "gmail", "target": "jun@example.com", "title": "Notes", "body": "Attached below.", "caller": main}));
    let second = made["draft"]["id"].as_str().unwrap().to_owned();
    assert_eq!(
        (
            made["draft"]["kind"].as_str(),
            made["draft"]["connector"]["plugin"].as_str()
        ),
        (Some("email"), Some("gmail"))
    );
    // And without: a mail goes with Gmail where the bot has it, and anything else with nothing.
    let plain = bench.ok("draft.create", json!({"bot": "main", "kind": "email", "target": "a@example.com", "body": "x", "caller": main}));
    assert_eq!(plain["draft"]["connector"]["plugin"], "gmail");
    let post = bench.ok(
        "draft.create",
        json!({"bot": "main", "kind": "post", "body": "x", "caller": main}),
    );
    assert_eq!(post["draft"]["connector"], Value::Null);
    assert_eq!(
        bench.ask("draft.send", json!({"id": post["draft"]["id"]})),
        Err("no_backend".into())
    );
    // A bot that does not have the app cannot name it.
    assert_eq!(bench.ask("draft.create", json!({"bot": "other", "app": "gmail", "target": "a@example.com", "body": "x", "caller": other})), Err("not_allowed".into()));
    assert_eq!(
        bench.ask(
            "draft.create",
            json!({"bot": "main", "app": "notion", "body": "x", "caller": main})
        ),
        Err("invalid".into())
    );
    let theirs = bench.ok("draft.create", json!({"bot": "other", "kind": "email", "target": "a@example.com", "body": "x", "caller": other}));
    assert_eq!(theirs["draft"]["connector"], Value::Null);

    // Gmail says no: failed, kept, and sent when that is put right.
    stand.state().sending = Sending::Refuses;
    let (code, why) = bench.refused("draft.send", json!({"id": second}));
    assert_eq!(code, "send_failed");
    assert!(
        why.contains("the recipient is not known") && why.contains("kept"),
        "{why}"
    );
    assert_eq!(bench.draft(&second)["state"], "failed");
    stand.state().sending = Sending::Sends;
    assert_eq!(
        bench.ok("draft.send", json!({"id": second}))["draft"]["state"],
        "sent"
    );
    assert_eq!(stand.calls("send_message").len(), 3);

    // No answer: nobody can tell, and it is not sent again by itself.
    let third = plain["draft"]["id"].as_str().unwrap().to_owned();
    stand.state().sending = Sending::Hangs;
    assert_eq!(
        bench.refused("draft.send", json!({"id": third})).0,
        "unsure"
    );
    assert_eq!(bench.draft(&third)["state"], "unsure");
    assert_eq!(stand.calls("send_message").len(), 4);
    stand.state().sending = Sending::Sends;
    assert_eq!(
        bench.ask("draft.send", json!({"id": third})),
        Err("unsure".into())
    );
    assert_eq!(stand.calls("send_message").len(), 4);
    assert_eq!(
        bench.ok("draft.send", json!({"id": third, "again": true}))["draft"]["state"],
        "sent"
    );
    assert_eq!(stand.calls("send_message").len(), 5);

    // Google asks whether it is meant: for the person's own send the answer is yes.
    let fourth = bench
        .call(
            &main,
            "main",
            "gmail__create_draft",
            json!({"to": ["mina@example.com"], "body": "One more."}),
        )
        .unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();
    stand.state().sending = Sending::AsksFirst;
    assert_eq!(
        bench.ok("draft.send", json!({"id": fourth}))["draft"]["state"],
        "sent"
    );
    assert_eq!(
        stand.state().elicited,
        Some(json!({"action": "accept", "content": {"confirm": true}}))
    );
    assert!(stand.calls("not-confirmed").is_empty());
    stand.state().sending = Sending::Sends;

    // Not connected: it fails in words, nothing is sent, and the draft stays as it was.
    let fifth = bench
        .call(
            &main,
            "main",
            "gmail__create_draft",
            json!({"to": ["mina@example.com"], "body": "Later."}),
        )
        .unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();
    bench.ok(
        "connector.disconnect",
        json!({"id": "gmail", "keep_secrets": true}),
    );
    let (code, why) = bench.refused("draft.send", json!({"id": fifth}));
    assert_eq!(code, "not_connected");
    assert!(
        why.contains("Gmail is not connected") && why.contains("stays"),
        "{why}"
    );
    assert_eq!(bench.draft(&fifth)["state"], "pending");
    assert_eq!(stand.calls("send_message").len(), 6);
    // No draft has anything of the sign-in in it.
    let token = stand.token();
    bench.nowhere(&token, &[&bench.ok("draft.list", json!({"all": true}))]);
}

/// The draft's card in the chat of `main`, as the window gets it.
fn card_of(bench: &Bench, id: &str) -> Value {
    let entries = bench.ok("timeline.list", json!({"conv": "bot:main"}));
    let entries = entries["entries"].as_array().unwrap();
    entries.iter().find(|entry| entry["id"] == id).unwrap()["body"].clone()
}

#[test]
fn all_that_goes_out_with_a_draft_is_on_its_card_and_the_person_can_take_it_out() {
    let stand = Stand::start(gmail());
    let chat = Stand::start(slack());
    let bench = Bench::new(&[("gmail", at(&stand, true)), ("slack", at(&chat, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));
    assert_eq!(bench.sign_in("gmail")["state"], "done");

    // A bot adds who else gets the mail and what it answers: none of that is in the text.
    let with = json!({"cc": ["team@example.com"], "bcc": ["elsewhere@example.net"], "replyToMessageId": "m-17", "includeSignature": false});
    let mut args = with.clone();
    args["to"] = json!(["Doe, Jane <jane@example.com>", "jun@example.com"]);
    args["subject"] = json!("Friday");
    args["body"] = json!("See you at ten.");
    let id = bench.call(&main, "main", "gmail__create_draft", args).unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();
    // The card has every one of them, as the draft does: what the person sends is what they see.
    let card = card_of(&bench, &id);
    assert_eq!((&card["via"], &card["with"]), (&json!("gmail"), &with));
    assert_eq!(bench.draft(&id)["connector"]["args"], with);
    // A name with a comma in it is still one recipient.
    assert_eq!(card["target"], "\"Doe, Jane\" <jane@example.com>, jun@example.com");

    // The person takes out what they do not want sent along; what the draft does not have cannot be.
    let (code, why) = bench.refused("draft.edit", json!({"id": id, "without": ["attachments"]}));
    assert_eq!(code, "invalid");
    assert!(why.contains("\"attachments\"") && why.contains("bcc, cc, includeSignature, replyToMessageId"), "{why}");
    assert_eq!(bench.ask("draft.edit", json!({"id": id, "without": ["bcc"], "caller": main})), Err("not_allowed".into()));
    assert_eq!(card_of(&bench, &id)["with"], with);
    let edited = bench.ok("draft.edit", json!({"id": id, "without": ["bcc", "replyToMessageId"]}));
    let left = json!({"cc": ["team@example.com"], "includeSignature": false});
    assert_eq!(edited["draft"]["connector"]["args"], left);
    assert_eq!(card_of(&bench, &id)["with"], left);

    // A recipient that is no address is said, nothing is sent, and the draft waits as it was.
    bench.ok("draft.edit", json!({"id": id, "target": "Jane Doe <jane@example.com>, Jun"}));
    let (code, why) = bench.refused("draft.send", json!({"id": id}));
    assert_eq!(code, "invalid");
    assert!(why.contains("\"Jun\" has no mail address") && why.contains("nothing was sent"), "{why}");
    assert_eq!(bench.draft(&id)["state"], "pending");
    assert!(stand.calls("send_message").is_empty());
    // Names stay with their addresses, and what was taken out is not sent.
    bench.ok("draft.edit", json!({"id": id, "target": "Jane Doe <jane@example.com>; \"Doe, Jun\" <jun@example.com>, lee@example.com"}));
    assert_eq!(bench.ok("draft.send", json!({"id": id}))["draft"]["state"], "sent");
    assert_eq!(
        stand.calls("send_message"),
        [json!({
            "to": ["Jane Doe <jane@example.com>", "\"Doe, Jun\" <jun@example.com>", "lee@example.com"],
            "cc": ["team@example.com"], "includeSignature": false, "subject": "Friday", "body": "See you at ten.",
        })]
    );
    assert!(!stand.all().contains("elsewhere@example.net"));

    // What a card could not show does not go with a draft, and neither does more than fits on one.
    let (code, why) = bench
        .call(&main, "main", "gmail__create_draft", json!({"to": ["a@example.com"], "cc": [{"address": "x@example.com"}], "body": "hi"}))
        .unwrap_err();
    assert_eq!(code, "invalid");
    assert!(why.contains("cc"), "{why}");
    let many: Vec<String> = (0..400).map(|n| format!("someone-{n}@example.com")).collect();
    let (code, why) = bench
        .call(&main, "main", "gmail__create_draft", json!({"to": ["a@example.com"], "cc": many, "body": "hi"}))
        .unwrap_err();
    assert_eq!(code, "invalid");
    assert!(why.contains("more than fits"), "{why}");

    // A Slack message's thread, and whether the channel sees the answer too.
    bench.client("connector.slack.client_id", None);
    assert_eq!(bench.sign_in("slack")["state"], "done");
    let with = json!({"thread_ts": "1700000000.000100", "reply_broadcast": true});
    let posted = bench
        .call(&main, "main", "slack__slack_send_message_draft", json!({"channel_id": "C123", "message": "On it.", "thread_ts": "1700000000.000100", "reply_broadcast": true}))
        .unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();
    let card = card_of(&bench, &posted);
    assert_eq!((&card["via"], &card["with"]), (&json!("slack"), &with));
    bench.ok("draft.edit", json!({"id": posted, "without": ["reply_broadcast"]}));
    assert_eq!(card_of(&bench, &posted)["with"], json!({"thread_ts": "1700000000.000100"}));
    assert_eq!(bench.ok("draft.send", json!({"id": posted}))["draft"]["state"], "sent");
    assert_eq!(
        chat.calls("slack_send_message"),
        [json!({"channel_id": "C123", "message": "On it.", "thread_ts": "1700000000.000100"})]
    );
    // A draft that no app sends has nothing to take out.
    let plain = bench.ok("draft.create", json!({"bot": "main", "kind": "post", "body": "x", "caller": main}));
    let (code, why) = bench.refused("draft.edit", json!({"id": plain["draft"]["id"], "without": ["cc"]}));
    assert_eq!(code, "invalid");
    assert!(why.contains("nothing goes with it"), "{why}");
}

#[test]
fn a_draft_that_is_on_its_way_is_not_discarded_changed_or_marked() {
    let stand = Stand::start(gmail());
    let bench = Bench::new(&[("gmail", at(&stand, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));
    assert_eq!(bench.sign_in("gmail")["state"], "done");
    let id = bench
        .call(&main, "main", "gmail__create_draft", json!({"to": ["mina@example.com"], "cc": ["team@example.com"], "body": "Hello."}))
        .unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();

    // Gmail takes its time over the send.
    stand.state().sending = Sending::Waits;
    let (service, sent) = (bench.service().clone(), id.clone());
    let sending = thread::spawn(move || {
        let mut request = herdr_bot_daemon::Request::new("draft.send");
        request.params = json!({"id": sent}).as_object().unwrap().clone();
        service.handle(&request)
    });
    let until = Instant::now() + Duration::from_secs(10);
    while stand.calls("send_message").is_empty() {
        assert!(Instant::now() < until, "the send did not begin");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(bench.draft(&id)["state"], "sending");

    // Meanwhile it is nobody's to discard, change or mark, and what was asked says why.
    let (code, why) = bench.refused("draft.discard", json!({"id": id}));
    assert_eq!(code, "conflict");
    assert!(why.contains("being sent") && why.contains("cannot be discarded"), "{why}");
    for (op, params) in [
        ("draft.edit", json!({"id": id, "body": "Something else."})),
        ("draft.edit", json!({"id": id, "without": ["cc"]})),
        ("draft.done", json!({"id": id})),
    ] {
        let (code, why) = bench.refused(op, params);
        assert_eq!(code, "conflict", "{op}");
        assert!(why.contains("sending"), "{op}: {why}");
    }
    // Sending it again meanwhile sends nothing.
    assert_eq!(bench.ok("draft.send", json!({"id": id}))["duplicate"], true);
    let now = bench.draft(&id);
    assert_eq!((now["state"].as_str(), now["body"].as_str(), &now["outcome"]), (Some("sending"), Some("Hello."), &Value::Null));
    assert_eq!(card_of(&bench, &id)["state"], "sending");

    // Gmail answers: the draft is sent, and stays so.
    stand.state().release = true;
    stand.state.1.notify_all();
    let response = sending.join().unwrap();
    assert!(response.ok, "{:?}", response.error);
    assert_eq!(response.body["draft"]["state"], "sent");
    let now = bench.draft(&id);
    assert_eq!((now["state"].as_str(), now["outcome"].as_str()), (Some("sent"), Some("sent with Gmail")));
    assert_eq!(card_of(&bench, &id)["state"], "sent");
    assert_eq!(
        stand.calls("send_message"),
        [json!({"to": ["mina@example.com"], "cc": ["team@example.com"], "subject": "", "body": "Hello."})]
    );
    assert_eq!(bench.refused("draft.discard", json!({"id": id})).0, "conflict");
    let record = bench.audit();
    assert!(!record.contains("discarded") && !record.contains("marked_sent"), "{record}");
}

#[test]
fn a_draft_that_was_on_its_way_when_the_daemon_ended_is_unsure() {
    let stand = Stand::start(gmail());
    let mut bench = Bench::new(&[("gmail", at(&stand, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));
    bench.client("oauth-client.google.id", Some("oauth-client.google.secret"));
    assert_eq!(bench.sign_in("gmail")["state"], "done");
    let id = bench
        .call(
            &main,
            "main",
            "gmail__create_draft",
            json!({"to": ["mina@example.com"], "body": "Hello."}),
        )
        .unwrap()["draft"]
        .as_str()
        .unwrap()
        .to_owned();
    // As the file is while the call is under way.
    let path = bench.tmp.path().join(".state/drafts.jsonl");
    let lines = std::fs::read_to_string(&path).unwrap();
    let mut draft: Value = serde_json::from_str(lines.lines().last().unwrap()).unwrap();
    draft["state"] = json!("sending");
    bench.rig.service = None;
    std::fs::write(&path, format!("{lines}{draft}\n")).unwrap();
    bench.rig.restart();
    assert_eq!(bench.draft(&id)["state"], "unsure");
    assert_eq!(
        bench.ask("draft.send", json!({"id": id})),
        Err("unsure".into())
    );
    assert!(stand.calls("send_message").is_empty());
}

// Slack

#[test]
fn the_slack_connector_and_the_channel_bot_are_connected_and_disconnected_apart() {
    let stand = Stand::start(slack());
    let bench = Bench::new(&[("slack", at(&stand, true))]);
    let main = bench.bot("main", json!({}));
    bench.ok("settings.update", json!({"primary": "main"}));

    // The channel bot: its own tokens, under its own names.
    let tokens = [
        ("app".into(), "xapp-1-A-made-up".into()),
        ("bot".into(), "xoxb-1-made-up".into()),
    ];
    Secrets::new(Messenger::Slack, tokens.into())
        .unwrap()
        .save(&bench.vault(), "work")
        .unwrap();
    bench.ok(
        "channel.connect",
        json!({"id": "work", "messenger": "slack"}),
    );
    let of_the_channel = bench.vault().names().unwrap();
    assert!(
        !of_the_channel.is_empty()
            && of_the_channel
                .iter()
                .all(|name| name.starts_with("channel.")),
        "{of_the_channel:?}"
    );
    // That connects nothing of the person's own account.
    let shown = bench.ok("connector.show", json!({"id": "slack"}));
    assert_eq!(
        (
            shown["plugin"]["connected"].as_bool(),
            shown["plugin"]["installed"].as_bool()
        ),
        (Some(false), Some(false))
    );
    assert!(bench.offered("main", &main).is_empty());
    assert_eq!(
        bench.ask("connector.signin", json!({"id": "slack"})),
        Err("missing_secret".into())
    );

    // The person's own account: the client of a Slack app of theirs, and a sign-in.
    bench.client("connector.slack.client_id", None);
    let began = bench.ok("connector.signin", json!({"id": "slack", "port": 0}));
    let redirect = began["redirect_uri"].as_str().unwrap();
    assert!(redirect.starts_with("http://localhost:"), "{redirect}");
    let (_, back, _) = visit(began["url"].as_str().unwrap());
    visit(&back.unwrap());
    let done = bench.signed_in("slack");
    assert_eq!(done["state"], "done", "{done}");
    let asked = stand.state().authorize.clone();
    assert!(
        value(&asked, "scope")
            .unwrap()
            .contains("search:read.public")
    );
    assert_eq!(value(&asked, "resource"), None);
    // A public client: no secret is sent, since there is none.
    assert!(!form(&stand.asked("/token")[0].1).contains_key("client_secret"));
    let user_token = stand.token();
    assert_eq!(
        bench
            .vault()
            .get("connector.slack.token")
            .unwrap()
            .as_deref(),
        Some(user_token.as_str())
    );
    // Neither knows the other's secrets: the connector never sends the bot's tokens, and they stay where they were.
    assert!(!stand.all().contains("xoxb-1-made-up") && !stand.all().contains("xapp-1-A-made-up"));
    for name in &of_the_channel {
        assert!(bench.vault().get(name).unwrap().is_some());
    }
    // Two records: a connection of channels, and a plugin.
    assert_eq!(
        bench.ok("channel.list", json!({}))["connections"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        bench.ok("connector.list", json!({}))["plugins"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Reading runs. Sending is not offered, and neither is scheduling, which is sending later. A reaction waits for the person.
    assert_eq!(
        bench.offered("main", &main),
        [
            "slack__slack_search_public",
            "slack__slack_send_message_draft",
            "slack__slack_add_reaction"
        ]
    );
    assert!(
        bench
            .call(
                &main,
                "main",
                "slack__slack_search_public",
                json!({"query": "tea"})
            )
            .is_ok()
    );
    for (tool, args) in [
        (
            "slack_send_message",
            json!({"channel_id": "C1", "message": "hi"}),
        ),
        (
            "slack_schedule_message",
            json!({"channel_id": "C1", "message": "hi", "post_at": 1900000000}),
        ),
    ] {
        let refused = bench
            .call(&main, "main", &format!("slack__{tool}"), args.clone())
            .unwrap_err();
        assert_eq!(refused.0, "not_allowed", "{tool}");
        assert!(stand.calls(tool).is_empty(), "{tool}");
        // And the person cannot hand it to a bot: it stays send, or is blocked.
        for grade in ["read", "draft", "write", "ask", "destroy"] {
            let (code, error) = bench.refused(
                "connector.grade",
                json!({"id": "slack", "tool": tool, "grade": grade}),
            );
            assert_eq!(code, "invalid", "{tool} {grade}");
            assert!(error.contains("stays send"), "{error}");
        }
        let graded = bench.ok("connector.tools", json!({"id": "slack"}));
        let listed = graded["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|one| one["name"] == tool)
            .unwrap();
        assert_eq!(listed["grade"], "send", "{tool}");
        assert_eq!(listed["offered"], false, "{tool}");
        // A window is told so, and offers no other grade for it.
        assert_eq!(listed["sends"], true, "{tool}");
    }
    assert_eq!(
        bench
            .call(
                &main,
                "main",
                "slack__slack_add_reaction",
                json!({"channel_id": "C1"})
            )
            .unwrap_err()
            .0,
        "waiting"
    );
    assert!(stand.calls("slack_add_reaction").is_empty());

    // A message is a draft that the person sends, into the thread it was meant for.
    let drafted = bench.call(&main, "main", "slack__slack_send_message_draft", json!({"channel_id": "C123", "message": "Standup moved to ten.", "thread_ts": "1700000000.000100"})).unwrap();
    let id = drafted["draft"].as_str().unwrap().to_owned();
    assert!(stand.calls("slack_send_message_draft").is_empty());
    assert_eq!(bench.draft(&id)["kind"], "slack");
    bench.ok(
        "draft.edit",
        json!({"id": id, "body": "Standup moved to eleven."}),
    );
    assert_eq!(
        bench.ok("draft.send", json!({"id": id}))["draft"]["state"],
        "sent"
    );
    assert_eq!(
        stand.calls("slack_send_message"),
        [
            json!({"channel_id": "C123", "message": "Standup moved to eleven.", "thread_ts": "1700000000.000100"})
        ]
    );
    assert_eq!(bench.ok("draft.send", json!({"id": id}))["duplicate"], true);
    assert_eq!(stand.calls("slack_send_message").len(), 1);
    // A draft for a channel of the bot's is still the channel's, and no connector's.
    let made = bench.ok(
        "draft.create",
        json!({"bot": "main", "app": "slack", "target": "U42", "body": "Thanks!", "caller": main}),
    );
    assert_eq!(made["draft"]["connector"]["tool"], "slack_send_message");

    // The channel bot is disconnected: the connector goes on.
    bench.ok("channel.disconnect", json!({"id": "work"}));
    for name in &of_the_channel {
        assert_eq!(bench.vault().get(name).unwrap(), None);
    }
    assert_eq!(
        bench
            .vault()
            .get("connector.slack.token")
            .unwrap()
            .as_deref(),
        Some(user_token.as_str())
    );
    assert!(
        bench
            .call(
                &main,
                "main",
                "slack__slack_search_public",
                json!({"query": "tea"})
            )
            .is_ok()
    );

    // And the other way round.
    Secrets::new(
        Messenger::Slack,
        [
            ("app".into(), "xapp-1-A-made-up".into()),
            ("bot".into(), "xoxb-1-made-up".into()),
        ]
        .into(),
    )
    .unwrap()
    .save(&bench.vault(), "work")
    .unwrap();
    bench.ok(
        "channel.connect",
        json!({"id": "work", "messenger": "slack"}),
    );
    let out = bench.ok("connector.disconnect", json!({"id": "slack"}));
    let deleted: Vec<&str> = out["secrets_deleted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        deleted,
        [
            "connector.slack.client_id",
            "connector.slack.refresh",
            "connector.slack.token"
        ]
    );
    assert_eq!(bench.vault().names().unwrap(), of_the_channel);
    assert_eq!(
        bench.ok("channel.list", json!({}))["connections"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        bench
            .call(
                &main,
                "main",
                "slack__slack_search_public",
                json!({"query": "tea"})
            )
            .unwrap_err()
            .0,
        "not_connected"
    );
    bench.nowhere(&user_token, &[&done, &out]);
}

// The program

fn bin(home: &std::path::Path) -> std::process::Command {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_nightherd-botd"));
    command
        .env("HERDR_BOT_HOME", home)
        .env("HERDR_BOT_HC", home.join("no-hc-here"))
        // Never the keychain of whoever runs the tests, a model of theirs, or their browser.
        .env("NIGHTHERD_VAULT_BACKEND", "file")
        .env("NIGHTHERD_REVIEWER", "off")
        .env("NIGHTHERD_NO_BROWSER", "1")
        .current_dir(home);
    for said in ["HC_TERMINAL_ID", "HERDR_BOT_SESSION", "HERDR_BOT_ENDPOINT"] {
        command.env_remove(said);
    }
    command
}

struct Daemon(std::process::Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn the_person_signs_in_from_the_command_line_and_no_secret_is_printed() {
    use std::process::Stdio;
    let stand = Stand::start(slack());
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let places = json!({ "slack": { "url": stand.mcp(), "authorization_endpoint": format!("{}/authorize", stand.base), "token_endpoint": format!("{}/token", stand.base) } }).to_string();
    let run = |args: &[&str], typed: &str| {
        let mut child = bin(home)
            .env("NIGHTHERD_CONNECTOR_ENDPOINTS", &places)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(typed.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        (
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
            output.status.code(),
        )
    };
    let (out, err, code) = run(&["bot", "create", "ada", "--driver", "terminal"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(run(&["settings", "set", "primary", "ada"], "").2, Some(0));
    let (help, _, _) = run(&["--help"], "");
    assert!(
        help.contains("connector client <id>") && help.contains("[--no-browser]"),
        "{help}"
    );

    // Without a daemon nobody would be there when the browser comes back.
    let (out, err, code) = run(&["connector", "client", "slack"], &format!("{CLIENT_ID}\n"));
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!format!("{out}{err}").contains(CLIENT_ID));
    let (out, err, code) = run(
        &[
            "connector",
            "connect",
            "slack",
            "--no-browser",
            "--port",
            "0",
        ],
        "",
    );
    assert_ne!(code, Some(0));
    assert!(format!("{out}{err}").contains("daemon"), "{out}{err}");

    let serve = bin(home)
        .env("NIGHTHERD_CONNECTOR_ENDPOINTS", &places)
        .arg("serve")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _daemon = Daemon(serve);
    let started = Instant::now();
    while !herdr_bot_daemon::ipc::daemon_running(&herdr_bot_daemon::BotHome::at(home).unwrap()) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the daemon did not start"
        );
        thread::sleep(Duration::from_millis(20));
    }
    // The command prints the address and waits; the browser is this test.
    let mut connect = bin(home)
        .args([
            "connector",
            "connect",
            "slack",
            "--no-browser",
            "--port",
            "0",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(connect.stderr.take().unwrap());
    let url = loop {
        let mut line = String::new();
        assert!(
            said.read_line(&mut line).unwrap() > 0,
            "the command printed no address"
        );
        if line.starts_with("http") {
            break line.trim().to_owned();
        }
    };
    assert!(url.starts_with(&stand.base), "{url}");
    let (_, back, _) = visit(&url);
    let (status, _, _) = visit(&back.unwrap());
    assert!(status.contains("200"), "{status}");
    let output = connect.wait_with_output().unwrap();
    let out = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(output.status.success(), "{out}");
    assert!(
        out.contains("signed in and connected slack: 5 tools; ada has it"),
        "{out}"
    );

    let token = stand.token();
    let (list, _, _) = run(&["connector", "list"], "");
    assert!(
        list.lines()
            .next()
            .unwrap()
            .starts_with("slack\tSlack\thttp\t")
            && list
                .lines()
                .next()
                .unwrap()
                .ends_with("\tfor ada\tconnected"),
        "{list}"
    );
    let (shown, _, _) = run(&["connector", "show", "slack"], "");
    let (tools, _, _) = run(&["connector", "tools", "slack"], "");
    assert!(tools.contains("slack_send_message\tsend"), "{tools}");
    assert!(!url.contains(&token));
    for text in [&out, &list, &shown, &tools] {
        assert!(
            !text.contains(&token) && !text.contains(CLIENT_ID),
            "{text}"
        );
    }
    // The tools as a harness without MCP has them: all but the one that sends.
    let (listed, err, code) = run(&["tool", "--bot", "ada", "list"], "");
    assert_eq!(code, Some(0), "{listed}{err}");
    assert!(
        listed.contains("slack__slack_search_public\t")
            && listed.contains("slack__slack_send_message_draft\t"),
        "{listed}"
    );
    assert!(!listed.contains("slack__slack_send_message\t"), "{listed}");
    // Scheduling a message is sending it: not a bot's either.
    assert!(tools.contains("slack_schedule_message\tsend"), "{tools}");
    assert!(!listed.contains("slack__slack_schedule_message"), "{listed}");
    let (out, err, code) = run(&["connector", "disconnect", "slack"], "");
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("connector.slack.token"), "{out}");

    // As a window does it, which has no standard input and waits for nothing: the client through a handoff,
    // and the sign-in in steps.
    let json_of = |args: &[&str]| -> Value {
        let (out, err, _) = run(args, "");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}{err}"))
    };
    let handoff = json_of(&["--json", "vault", "handoff"]);
    let path = handoff["path"].as_str().unwrap();
    std::fs::write(path, format!("{CLIENT_ID}\n")).unwrap();
    let stored = json_of(&[
        "--json",
        "connector",
        "client",
        "slack",
        "--handoff",
        handoff["id"].as_str().unwrap(),
    ]);
    assert_eq!(stored["ok"], true, "{stored}");
    assert!(!stored.to_string().contains(CLIENT_ID), "{stored}");
    assert!(
        !std::path::Path::new(path).exists(),
        "the handoff was left behind"
    );
    // One that was taken is not taken twice.
    let again = json_of(&[
        "--json",
        "connector",
        "client",
        "slack",
        "--handoff",
        handoff["id"].as_str().unwrap(),
    ]);
    assert_eq!(again["ok"], false, "{again}");

    let began = json_of(&[
        "--json",
        "connector",
        "signin",
        "slack",
        "--no-browser",
        "--port",
        "0",
    ]);
    assert_eq!(
        (&began["ok"], &began["state"], &began["opened"]),
        (&json!(true), &json!("pending"), &json!(false)),
        "{began}"
    );
    let url = began["url"].as_str().unwrap().to_owned();
    assert!(url.starts_with(&stand.base), "{url}");
    let now = json_of(&["--json", "connector", "signin", "slack", "--status"]);
    assert_eq!(
        (&now["state"], &now["signin"], now["url"].as_str()),
        (&json!("pending"), &began["signin"], Some(url.as_str())),
        "{now}"
    );
    let (_, back, _) = visit(&url);
    let (status, _, _) = visit(&back.unwrap());
    assert!(status.contains("200"), "{status}");
    let deadline = Instant::now() + Duration::from_secs(30);
    let done = loop {
        let now = json_of(&[
            "--json",
            "connector",
            "signin",
            "slack",
            "--status",
            "--wait",
            "2000",
        ]);
        if now["state"] != "pending" {
            break now;
        }
        assert!(Instant::now() < deadline, "the sign-in did not end");
    };
    assert_eq!(
        (&done["state"], &done["plugin"]["connected"]),
        (&json!("done"), &json!(true)),
        "{done}"
    );
    for said in [&began, &now, &done] {
        let said = said.to_string();
        assert!(
            !said.contains(&stand.token()) && !said.contains("verifier"),
            "{said}"
        );
    }
    // One that is called off is over, and says so.
    let second = json_of(&[
        "--json",
        "connector",
        "signin",
        "slack",
        "--no-browser",
        "--port",
        "0",
    ]);
    assert_eq!(second["state"], "pending", "{second}");
    let off = json_of(&["--json", "connector", "signin", "slack", "--cancel"]);
    assert_eq!(off["cancelled"], true, "{off}");
    let after = json_of(&["--json", "connector", "signin", "slack", "--status"]);
    assert_eq!(after["state"], "none", "{after}");
    let (_, _, code) = run(&["connector", "signin", "slack", "--wait", "soon"], "");
    assert_ne!(code, Some(0));
}
