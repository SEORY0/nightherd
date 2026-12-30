//! Signing in to a service in the person's browser: OAuth 2.0 with an
//! authorization code and PKCE, as MCP has it (2025-06-18, Authorization).
//!
//! 1. Where to sign in is found from the server: its protected resource
//!    metadata (RFC 9728) names an authorization server, whose metadata
//!    (RFC 8414, or OpenID Connect discovery) names the endpoints. A built-in
//!    plugin may say the endpoints itself.
//! 2. A client is registered there if the server does that (RFC 7591), or
//!    the person gives the id of one they made.
//! 3. The browser is sent to the authorization endpoint with a challenge
//!    (S256) and a state. It comes back to a listener on this machine, which
//!    is there for this one sign-in.
//! 4. The code is exchanged for tokens at the token endpoint, and a refresh
//!    token later for new ones.
//!
//! Nothing here keeps or prints a token, a code or a client secret: they are
//! handed back to the caller, who puts them into the vault. An error says
//! which step failed and the service's own word for why (`invalid_grant`),
//! never what was sent or answered.
//!
//! An endpoint that a server names is used only when it is `https`, or on
//! this machine when the server is too: nothing is sent in the clear over a
//! network, wherever a server points.

use ring::digest::{SHA256, digest};
use serde_json::{Value, json};
use std::fmt;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use reqwest::Url;

use crate::random;

/// The path of the redirect on this machine.
pub const CALLBACK: &str = "/callback";
/// How long the person has to finish in the browser.
pub const SIGN_IN_WAIT: Duration = Duration::from_secs(10 * 60);
/// Says not to open a browser, in the environment of the daemon or a command.
pub const NO_BROWSER_VARIABLE: &str = "NIGHTHERD_NO_BROWSER";
const REQUEST_WAIT: Duration = Duration::from_secs(20);
/// What a metadata document or a token answer may be, at most.
const MAX_ANSWER_BYTES: usize = 256 * 1024;
/// What is read of the browser's request.
const MAX_HEAD_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OauthError {
    /// A server cannot be reached.
    Unreachable(String),
    /// No answer in time, or the person did not finish in time.
    Timeout,
    /// The service said no, with its own word for why.
    Refused(String),
    /// What a server answered is not what the protocol has.
    Protocol(String),
    /// The sign-in was called off.
    Cancelled,
}

impl OauthError {
    pub fn code(&self) -> &'static str {
        match self {
            OauthError::Unreachable(_) => "unreachable",
            OauthError::Timeout => "timeout",
            OauthError::Refused(_) => "refused",
            OauthError::Protocol(_) => "protocol",
            OauthError::Cancelled => "cancelled",
        }
    }
}

impl fmt::Display for OauthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            OauthError::Unreachable(why) => write!(f, "the sign-in cannot be reached: {why}"),
            OauthError::Timeout => write!(f, "the sign-in was not finished in time"),
            OauthError::Refused(why) => write!(f, "the service refused the sign-in ({why})"),
            OauthError::Protocol(why) => write!(f, "the sign-in did not go as OAuth does: {why}"),
            OauthError::Cancelled => write!(f, "the sign-in was called off"),
        }
    }
}

/// A word of a service for what went wrong, as far as it can be shown:
/// `invalid_grant`. Never a sentence, which may repeat what was sent.
fn word(text: &str) -> String {
    let word: String = text
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || "_.-".contains(*c))
        .take(60)
        .collect();
    match word.is_empty() {
        true => "no reason given".into(),
        false => word,
    }
}

/// Where a sign-in happens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub issuer: Option<String>,
    pub authorization: String,
    pub token: String,
    /// Where a client is registered, if the server does that.
    pub registration: Option<String>,
}

/// What the token endpoint gave.
#[derive(Clone, PartialEq, Eq)]
pub struct Tokens {
    pub access: String,
    pub refresh: Option<String>,
    /// For how many seconds the access token is good, if the service says.
    pub expires_in: Option<u64>,
}

// Not `Debug` by derive: a token is never written out, even by mistake.
impl fmt::Debug for Tokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Tokens(expires_in: {:?})", self.expires_in)
    }
}

/// A client that a server registered.
#[derive(Clone, PartialEq, Eq)]
pub struct Registered {
    pub id: String,
    pub secret: Option<String>,
}

/// Whether `url` may be asked, given where the server itself is: `https`,
/// or this machine when the server is on this machine.
pub fn allowed(url: &str, server: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    let server = Url::parse(server).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return None;
    }
    match parsed.scheme() {
        "https" => Some(parsed),
        "http" if super::is_loopback(&parsed) && super::is_loopback(&server) => Some(parsed),
        _ => None,
    }
}

fn client(url: &Url) -> Result<reqwest::blocking::Client, OauthError> {
    // Nothing is followed elsewhere: what is sent here goes where it was meant to.
    let mut builder = reqwest::blocking::Client::builder()
        .timeout(REQUEST_WAIT)
        .redirect(reqwest::redirect::Policy::none());
    if super::is_loopback(url) {
        builder = builder.no_proxy();
    }
    builder
        .build()
        .map_err(|e| OauthError::Unreachable(e.without_url().to_string()))
}

fn unreachable(error: reqwest::Error) -> OauthError {
    match error.is_timeout() {
        true => OauthError::Timeout,
        false => OauthError::Unreachable(short(&error.without_url().to_string())),
    }
}

fn short(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(200)
        .collect();
    line.trim().to_owned()
}

/// The body of an answer as JSON, if it is that and not too long.
fn body(response: reqwest::blocking::Response) -> Option<Value> {
    let mut bytes = Vec::new();
    response
        .take(MAX_ANSWER_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_ANSWER_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// A JSON document at `url`, if there is one.
fn document(url: &Url) -> Result<Option<Value>, OauthError> {
    let response = client(url)?
        .get(url.clone())
        .header("Accept", "application/json")
        .send()
        .map_err(unreachable)?;
    if !response.status().is_success() {
        return Ok(None);
    }
    Ok(body(response).filter(Value::is_object))
}

/// `https://host[:port]`.
fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

fn same(a: &str, b: &str) -> bool {
    a.trim_end_matches('/') == b.trim_end_matches('/')
}

/// The address of the metadata that the server names when it is asked
/// without a token: `WWW-Authenticate: Bearer resource_metadata="..."`.
fn named_metadata(server: &Url) -> Option<String> {
    let hello = json!({
        "jsonrpc": "2.0", "id": 0, "method": "initialize",
        "params": { "protocolVersion": super::mcp::PROTOCOL, "capabilities": {}, "clientInfo": { "name": "nightherd", "version": crate::VERSION } },
    });
    let response = client(server)
        .ok()?
        .post(server.clone())
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .body(hello.to_string())
        .send()
        .ok()?;
    if response.status().as_u16() != 401 {
        return None;
    }
    let said = response.headers().get("www-authenticate")?.to_str().ok()?;
    let rest = &said[said.find("resource_metadata=")? + "resource_metadata=".len()..];
    let value = match rest.strip_prefix('"') {
        Some(quoted) => quoted.split('"').next()?,
        None => rest.split([',', ' ']).next()?,
    };
    Some(value.to_owned())
}

/// Finds where to sign in for the MCP server at `server`.
pub fn discover(server: &str) -> Result<Endpoints, OauthError> {
    let bad = || OauthError::Protocol("the server's address cannot be read".into());
    let resource = Url::parse(server).map_err(|_| bad())?;
    let root = origin(&resource);
    let path = resource.path().trim_end_matches('/');
    // 1. The server's own word for where its metadata is, then the usual places.
    let mut places = Vec::new();
    if let Some(named) = named_metadata(&resource) {
        // Only at the server itself: nobody else speaks for it.
        if let Some(url) = allowed(&named, server).filter(|url| origin(url) == root) {
            places.push(url);
        }
    }
    for place in [
        format!("{root}/.well-known/oauth-protected-resource{path}"),
        format!("{root}/.well-known/oauth-protected-resource"),
    ] {
        places.extend(Url::parse(&place));
    }
    let mut issuer = None;
    for place in places {
        let Some(found) = document(&place)? else {
            continue;
        };
        // It has to be about this server.
        let about = found["resource"].as_str().unwrap_or_default();
        let fits = Url::parse(about).is_ok_and(|about| {
            origin(&about) == root
                && resource
                    .path()
                    .starts_with(about.path().trim_end_matches('/'))
        });
        if !fits {
            return Err(OauthError::Protocol(
                "the server's metadata is about another server".into(),
            ));
        }
        let Some(named) = found["authorization_servers"][0].as_str() else {
            return Err(OauthError::Protocol(
                "the server's metadata names no authorization server".into(),
            ));
        };
        issuer = Some(named.to_owned());
        break;
    }
    // A server of before that metadata is its own authorization server.
    let issuer = issuer.unwrap_or_else(|| root.clone());
    let Some(at) = allowed(&issuer, server) else {
        return Err(OauthError::Protocol(
            "the authorization server is not reached by https".into(),
        ));
    };
    // 2. The authorization server's metadata.
    let (base, tail) = (origin(&at), at.path().trim_end_matches('/').to_owned());
    let places = match tail.is_empty() {
        true => vec![
            format!("{base}/.well-known/oauth-authorization-server"),
            format!("{base}/.well-known/openid-configuration"),
        ],
        false => vec![
            format!("{base}/.well-known/oauth-authorization-server{tail}"),
            format!("{base}/.well-known/openid-configuration{tail}"),
            format!("{base}{tail}/.well-known/openid-configuration"),
        ],
    };
    for place in places {
        let Some(found) = Url::parse(&place)
            .ok()
            .map(|url| document(&url))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        if !found["issuer"]
            .as_str()
            .is_some_and(|named| same(named, &issuer))
        {
            return Err(OauthError::Protocol(
                "the authorization server's metadata is another server's".into(),
            ));
        }
        let methods = found["code_challenge_methods_supported"].as_array();
        if !methods.is_some_and(|methods| methods.iter().any(|method| method == "S256")) {
            return Err(OauthError::Protocol(
                "the authorization server does not say that it takes PKCE (S256)".into(),
            ));
        }
        let endpoint = |name: &str| -> Result<Option<String>, OauthError> {
            let Some(url) = found[name].as_str() else {
                return Ok(None);
            };
            match allowed(url, server) {
                Some(url) => Ok(Some(url.to_string())),
                None => Err(OauthError::Protocol(format!(
                    "the {name} of the authorization server is not reached by https"
                ))),
            }
        };
        let (Some(authorization), Some(token)) = (
            endpoint("authorization_endpoint")?,
            endpoint("token_endpoint")?,
        ) else {
            return Err(OauthError::Protocol(
                "the authorization server's metadata lacks its endpoints".into(),
            ));
        };
        return Ok(Endpoints {
            issuer: Some(issuer),
            authorization,
            token,
            registration: endpoint("registration_endpoint")?,
        });
    }
    Err(OauthError::Protocol(
        "the server does not say where to sign in (no OAuth metadata)".into(),
    ))
}

/// Registers this program as a public client that comes back to `redirect`.
pub fn register(endpoint: &str, redirect: &str) -> Result<Registered, OauthError> {
    let url = Url::parse(endpoint)
        .map_err(|_| OauthError::Protocol("no registration endpoint".into()))?;
    let asked = json!({
        "client_name": "Nightherd",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
        "application_type": "native",
    });
    let response = client(&url)?
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .body(asked.to_string())
        .send()
        .map_err(unreachable)?;
    let ok = response.status().is_success();
    let said = body(response).unwrap_or(Value::Null);
    if !ok {
        return Err(OauthError::Refused(format!(
            "registering a client: {}",
            word(said["error"].as_str().unwrap_or_default())
        )));
    }
    let Some(id) = said["client_id"].as_str().filter(|id| !id.is_empty()) else {
        return Err(OauthError::Protocol(
            "the server registered no client".into(),
        ));
    };
    Ok(Registered {
        id: id.to_owned(),
        secret: said["client_secret"]
            .as_str()
            .filter(|secret| !secret.is_empty())
            .map(str::to_owned),
    })
}

const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Base64 for URLs, without padding (RFC 4648, 5).
pub fn base64url(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .fold(0u32, |n, byte| (n << 8) | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for place in 0..=chunk.len() {
            text.push(LETTERS[(n >> (18 - 6 * place)) as usize & 63] as char);
        }
    }
    text
}

/// What one sign-in is proved with: a verifier that only this process
/// knows, and a state that the browser brings back.
pub struct Proof {
    pub verifier: String,
    pub state: String,
}

impl Proof {
    pub fn new() -> io::Result<Self> {
        let mut bytes = [0u8; 32];
        random::fill(&mut bytes)?;
        Ok(Self {
            verifier: base64url(&bytes),
            state: random::token()?,
        })
    }

    /// The S256 challenge of the verifier.
    pub fn challenge(&self) -> String {
        base64url(digest(&SHA256, self.verifier.as_bytes()).as_ref())
    }
}

/// What the address the browser is sent to is made of.
pub struct Ask<'a> {
    pub endpoint: &'a str,
    pub client_id: &'a str,
    pub redirect: &'a str,
    pub scopes: &'a [String],
    /// The server the token is for, where requests say that.
    pub resource: Option<&'a str>,
    pub params: &'a [(String, String)],
}

/// The address the person's browser is sent to.
pub fn authorization_url(ask: &Ask, proof: &Proof) -> Result<String, OauthError> {
    let mut url = Url::parse(ask.endpoint)
        .map_err(|_| OauthError::Protocol("the authorization endpoint is no address".into()))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", ask.client_id)
            .append_pair("redirect_uri", ask.redirect)
            .append_pair("state", &proof.state)
            .append_pair("code_challenge", &proof.challenge())
            .append_pair("code_challenge_method", "S256");
        if !ask.scopes.is_empty() {
            query.append_pair("scope", &ask.scopes.join(" "));
        }
        if let Some(resource) = ask.resource {
            query.append_pair("resource", resource);
        }
        for (name, value) in ask.params {
            query.append_pair(name, value);
        }
    }
    Ok(url.to_string())
}

// The way back

/// The listener the browser comes back to. On this machine only, and there
/// only as long as one sign-in lasts.
pub struct Loopback {
    listeners: Vec<TcpListener>,
    port: u16,
}

const DONE_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Nightherd</title>\
<body style=\"font-family: system-ui, sans-serif; margin: 4em auto; max-width: 30em\">\
<h1>Back to Nightherd</h1><p>The browser's part of the sign-in is done. You can close this tab: Nightherd shows whether it is connected.</p>";
const FAILED_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Nightherd</title>\
<body style=\"font-family: system-ui, sans-serif; margin: 4em auto; max-width: 30em\">\
<h1>Not signed in</h1><p>The sign-in was not finished. Go back to Nightherd and try again.</p>";
const OTHER_PAGE: &str = "<!doctype html><meta charset=\"utf-8\"><title>Nightherd</title>\
<body style=\"font-family: system-ui, sans-serif; margin: 4em auto; max-width: 30em\">\
<h1>Not this sign-in</h1><p>This is not the sign-in that Nightherd waits for.</p>";

fn page(stream: &mut TcpStream, status: &str, page: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let _ = stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(page.as_bytes()));
    let _ = stream.flush();
}

/// Whether two texts are the same, in a time that does not tell where they differ.
fn equal(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |all, (a, b)| all | (a ^ b))
            == 0
}

impl Loopback {
    /// Listens on `port` of this machine, or on any free one for 0.
    pub fn bind(port: u16) -> io::Result<Self> {
        let first = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
        let port = first.local_addr()?.port();
        let mut listeners = vec![first];
        // A browser may take `localhost` for the other loopback address.
        listeners.extend(TcpListener::bind(SocketAddr::from((
            Ipv6Addr::LOCALHOST,
            port,
        ))));
        for listener in &listeners {
            listener.set_nonblocking(true)?;
        }
        Ok(Self { listeners, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The address the service sends the browser back to.
    pub fn redirect(&self, host: &str) -> String {
        format!("http://{host}:{}{CALLBACK}", self.port)
    }

    /// Waits for the browser to come back with the code of the sign-in that
    /// has `state`. Whatever else arrives is turned away and waited past.
    pub fn wait(
        &self,
        state: &str,
        until: Instant,
        cancelled: &AtomicBool,
    ) -> Result<String, OauthError> {
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(OauthError::Cancelled);
            }
            if Instant::now() >= until {
                return Err(OauthError::Timeout);
            }
            let mut any = false;
            for listener in &self.listeners {
                let Ok((mut stream, _)) = listener.accept() else {
                    continue;
                };
                any = true;
                if let Some(answer) = came_back(&mut stream, state) {
                    return answer;
                }
            }
            if !any {
                std::thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

/// Reads what the browser asks and answers it. Some when the sign-in is
/// decided by it: with the code, or with why there is none.
fn came_back(stream: &mut TcpStream, state: &str) -> Option<Result<String, OauthError>> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok()?;
    let mut head = Vec::new();
    let mut chunk = [0u8; 1024];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") && head.len() < MAX_HEAD_BYTES {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => head.extend_from_slice(&chunk[..n]),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut first = head.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (
        first.next().unwrap_or_default(),
        first.next().unwrap_or_default(),
    );
    let asked = Url::parse(&format!("http://localhost{target}")).ok();
    let Some(asked) = asked.filter(|asked| method == "GET" && asked.path() == CALLBACK) else {
        page(stream, "404 Not Found", OTHER_PAGE);
        return None;
    };
    let value = |name: &str| {
        asked
            .query_pairs()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.into_owned())
    };
    // Only the browser that was sent out knows the state.
    if !value("state").is_some_and(|given| equal(&given, state)) {
        page(stream, "400 Bad Request", OTHER_PAGE);
        return None;
    }
    if let Some(error) = value("error") {
        page(stream, "200 OK", FAILED_PAGE);
        return Some(Err(OauthError::Refused(word(&error))));
    }
    match value("code").filter(|code| !code.is_empty()) {
        Some(code) => {
            page(stream, "200 OK", DONE_PAGE);
            Some(Ok(code))
        }
        None => {
            page(stream, "400 Bad Request", FAILED_PAGE);
            Some(Err(OauthError::Protocol(
                "the service sent no code back".into(),
            )))
        }
    }
}

// The token endpoint

/// Sends `form` to the token endpoint and reads the tokens it answers with.
fn tokens(endpoint: &str, form: &[(&str, &str)]) -> Result<Tokens, OauthError> {
    let url = Url::parse(endpoint)
        .map_err(|_| OauthError::Protocol("the token endpoint is no address".into()))?;
    let response = client(&url)?
        .post(url)
        .header("Accept", "application/json")
        .form(form)
        .send()
        .map_err(unreachable)?;
    let status = response.status();
    if status.is_redirection() {
        return Err(OauthError::Protocol(
            "the token endpoint sends the request elsewhere".into(),
        ));
    }
    let said = body(response).unwrap_or(Value::Null);
    // Slack answers 200 with `ok: false`.
    if let Some(error) = said["error"].as_str() {
        return Err(OauthError::Refused(word(error)));
    }
    if !status.is_success() || said["ok"] == false {
        return Err(OauthError::Refused(format!(
            "it answered {}",
            status.as_u16()
        )));
    }
    // As OAuth has it, or under `authed_user` as Slack's older answers have it.
    let field = |name: &str| match &said[name] {
        Value::Null => said["authed_user"][name].clone(),
        value => value.clone(),
    };
    let Some(access) = field("access_token")
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
    else {
        return Err(OauthError::Protocol(
            "the token endpoint gave no access token".into(),
        ));
    };
    let kind = field("token_type");
    if kind
        .as_str()
        .is_some_and(|kind| !kind.eq_ignore_ascii_case("bearer") && kind != "user")
    {
        return Err(OauthError::Protocol(
            "the token is not a bearer token".into(),
        ));
    }
    Ok(Tokens {
        access,
        refresh: field("refresh_token")
            .as_str()
            .filter(|token| !token.is_empty())
            .map(str::to_owned),
        expires_in: field("expires_in").as_u64().filter(|seconds| *seconds > 0),
    })
}

/// The client as the token endpoint is told of it.
pub struct ClientAt<'a> {
    pub endpoint: &'a str,
    pub id: &'a str,
    /// In the body of the request (`client_secret_post`), if there is one.
    pub secret: Option<&'a str>,
    pub resource: Option<&'a str>,
}

impl ClientAt<'_> {
    fn form<'a>(&'a self, mut form: Vec<(&'a str, &'a str)>) -> Vec<(&'a str, &'a str)> {
        form.push(("client_id", self.id));
        if let Some(secret) = self.secret {
            form.push(("client_secret", secret));
        }
        if let Some(resource) = self.resource {
            form.push(("resource", resource));
        }
        form
    }

    /// Exchanges the code the browser came back with.
    pub fn exchange(
        &self,
        code: &str,
        redirect: &str,
        proof: &Proof,
    ) -> Result<Tokens, OauthError> {
        let form = self.form(vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect),
            ("code_verifier", &proof.verifier),
        ]);
        tokens(self.endpoint, &form)
    }

    /// New tokens for a refresh token.
    pub fn refresh(&self, refresh: &str) -> Result<Tokens, OauthError> {
        let form = self.form(vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
        ]);
        tokens(self.endpoint, &form)
    }
}

/// Whether a browser is opened at all here.
pub fn browser_allowed() -> bool {
    std::env::var_os(NO_BROWSER_VARIABLE).is_none_or(|value| value.is_empty() || value == "0")
}

/// Opens `url` in the person's browser. The address is one argument of the
/// system's opener, and is one that this program made.
pub fn open_browser(url: &str) -> io::Result<()> {
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.chars().any(|c| c.is_control() || c == '"')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not an address for a browser",
        ));
    }
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = std::process::Command::new("/usr/bin/open");
        command.arg(url);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = std::process::Command::new("rundll32.exe");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    use std::process::Stdio;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = command.spawn()?;
    // Not waited for where the opener stays; reaped so that nothing is left behind.
    std::thread::spawn(move || drop(child.wait()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_challenge_is_the_one_of_the_rfc() {
        // RFC 4648, 10, and RFC 7636, appendix B.
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
        let proof = Proof {
            verifier: "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk".into(),
            state: "s".into(),
        };
        assert_eq!(
            proof.challenge(),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let (a, b) = (Proof::new().unwrap(), Proof::new().unwrap());
        assert_eq!(a.verifier.len(), 43);
        assert!(a.verifier != b.verifier && a.state != b.state);
    }

    #[test]
    fn the_browser_is_sent_with_a_challenge_and_never_with_the_verifier() {
        let proof = Proof::new().unwrap();
        let scopes = vec!["a".to_owned(), "b:c".to_owned()];
        let params = vec![("access_type".to_owned(), "offline".to_owned())];
        let ask = Ask {
            endpoint: "https://accounts.example/o/auth?x=1",
            client_id: "client 1",
            redirect: "http://127.0.0.1:4/callback",
            scopes: &scopes,
            resource: Some("https://mcp.example/mcp"),
            params: &params,
        };
        let url = authorization_url(&ask, &proof).unwrap();
        let parsed = Url::parse(&url).unwrap();
        let value = |name: &str| {
            parsed
                .query_pairs()
                .find(|(known, _)| known == name)
                .map(|(_, value)| value.into_owned())
        };
        assert_eq!(value("x").as_deref(), Some("1"));
        assert_eq!(value("response_type").as_deref(), Some("code"));
        assert_eq!(value("client_id").as_deref(), Some("client 1"));
        assert_eq!(
            value("redirect_uri").as_deref(),
            Some("http://127.0.0.1:4/callback")
        );
        assert_eq!(value("scope").as_deref(), Some("a b:c"));
        assert_eq!(value("code_challenge"), Some(proof.challenge()));
        assert_eq!(value("code_challenge_method").as_deref(), Some("S256"));
        assert_eq!(value("state"), Some(proof.state.clone()));
        assert_eq!(
            value("resource").as_deref(),
            Some("https://mcp.example/mcp")
        );
        assert_eq!(value("access_type").as_deref(), Some("offline"));
        assert!(!url.contains(&proof.verifier));
    }

    #[test]
    fn only_https_or_this_machine_for_a_server_on_this_machine() {
        let far = "https://mcp.example/mcp";
        let near = "http://127.0.0.1:9/mcp";
        assert!(allowed("https://auth.example/token", far).is_some());
        assert!(allowed("http://auth.example/token", far).is_none());
        assert!(allowed("http://127.0.0.1:9/token", far).is_none());
        assert!(allowed("http://127.0.0.1:9/token", near).is_some());
        assert!(allowed("http://auth.example/token", near).is_none());
        assert!(allowed("https://me:pw@auth.example/token", far).is_none());
        assert!(allowed("file:///etc/passwd", near).is_none());
    }

    fn get(port: u16, target: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
            .unwrap();
        let mut said = String::new();
        let _ = stream.read_to_string(&mut said);
        said
    }

    #[test]
    fn only_the_browser_that_was_sent_out_brings_the_code() {
        let loopback = Loopback::bind(0).unwrap();
        let port = loopback.port();
        assert_eq!(
            loopback.redirect("127.0.0.1"),
            format!("http://127.0.0.1:{port}/callback")
        );
        let asking = std::thread::spawn(move || {
            // Another path, no state, another state: none of them ends the wait.
            assert!(get(port, "/").starts_with("HTTP/1.1 404"));
            assert!(get(port, "/callback?code=stolen").starts_with("HTTP/1.1 400"));
            assert!(get(port, "/callback?code=stolen&state=guess").starts_with("HTTP/1.1 400"));
            let said = get(port, "/callback?state=the-state&code=the%20code");
            assert!(said.starts_with("HTTP/1.1 200") && said.contains("Back to Nightherd"));
            assert!(!said.contains("the code"));
        });
        let cancelled = AtomicBool::new(false);
        let code = loopback.wait(
            "the-state",
            Instant::now() + Duration::from_secs(20),
            &cancelled,
        );
        assert_eq!(code, Ok("the code".to_owned()));
        asking.join().unwrap();

        // The service's no, a wait that runs out, and one that is called off.
        let asking = std::thread::spawn(move || {
            get(
                port,
                "/callback?state=s2&error=access_denied&error_description=secret+words",
            )
        });
        let refused = loopback.wait("s2", Instant::now() + Duration::from_secs(20), &cancelled);
        assert_eq!(refused, Err(OauthError::Refused("access_denied".into())));
        assert!(asking.join().unwrap().contains("Not signed in"));
        assert_eq!(
            loopback.wait("s3", Instant::now(), &cancelled),
            Err(OauthError::Timeout)
        );
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            loopback.wait("s3", Instant::now() + Duration::from_secs(20), &cancelled),
            Err(OauthError::Cancelled)
        );
        // Gone with the sign-in.
        drop(loopback);
        // A program that another test starts just now has the listener too, until it is
        // the program it was started as: the port is closed a moment later then.
        let closed = Instant::now() + Duration::from_secs(5);
        while TcpStream::connect(("127.0.0.1", port)).is_ok() {
            assert!(Instant::now() < closed, "the port is still open");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_word_of_a_service_is_one_word() {
        assert_eq!(word("invalid_grant"), "invalid_grant");
        assert_eq!(
            word("invalid_grant: the code xoxp-123 is used"),
            "invalid_grant"
        );
        assert_eq!(word(""), "no reason given");
    }
}
