//! Local JSON control endpoint: one request line, one response line. What the
//! operations do is in `service`.
//!
//! Unix uses a domain socket. Windows prefers a named pipe and falls back to
//! localhost TCP with the chosen port written next to the bot home.
//!
//! Who asks is part of each request ([`Peer`]). The control endpoint is the
//! person's, and says which process is at its other end where the system
//! tells. A bot that runs in a session of the daemon's has an endpoint of its
//! own ([`SessionEndpoint`]): whatever arrives there is that bot's.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use crate::core::CoreClient;
use crate::paths::BotHome;
use crate::service::{Service, ServiceOptions};

/// What a process of a bot's session has in its environment: where its own
/// endpoint is. Commands and the MCP server ask there instead of at the home's.
pub const ENDPOINT_VARIABLE: &str = "HERDR_BOT_ENDPOINT";

/// Who a request comes from, as far as the way it came says so.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Peer {
    /// This process itself: a command that runs without a daemon.
    #[default]
    Local,
    /// The control endpoint. With the calling process and what started it, the
    /// nearest first, where the system tells: empty when that process was gone
    /// already. `None` where it does not tell.
    Control(Option<Vec<u32>>),
    /// The endpoint of a bot's session, and the key of that session.
    Session { bot: String, key: String },
}

/// Far above the largest message; a longer request is cut off and refused.
const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
/// How long a starting daemon waits for the store. A command that runs without
/// a daemon owns it to its end, which can take several slow hc calls.
pub const STORE_WAIT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Endpoint {
    Unix(PathBuf),
    #[cfg(windows)]
    NamedPipe(String),
    #[cfg(windows)]
    Localhost(u16),
}

impl Endpoint {
    pub fn for_home(home: &BotHome) -> Self {
        #[cfg(unix)]
        {
            Endpoint::Unix(home.socket_path())
        }
        #[cfg(windows)]
        {
            if let Some(port) = read_port_file(home) {
                Endpoint::Localhost(port)
            } else {
                Endpoint::NamedPipe(home.pipe_name())
            }
        }
    }

    pub fn display(&self) -> String {
        match self {
            Endpoint::Unix(path) => path.display().to_string(),
            #[cfg(windows)]
            Endpoint::NamedPipe(name) => name.clone(),
            #[cfg(windows)]
            Endpoint::Localhost(port) => format!("127.0.0.1:{port}"),
        }
    }
}

/// `{"op":"bot.show","id":"demo"}`: the operation, and its parameters beside it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub op: String,
    #[serde(flatten)]
    pub params: Map<String, Value>,
}

impl Request {
    pub fn new(op: impl Into<String>) -> Self {
        Self {
            op: op.into(),
            params: Map::new(),
        }
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.params.insert(key.into(), value.into());
        self
    }

    /// How long a client waits. Operations that go through core can take as
    /// long as a person's unsent draft holds a delivery.
    fn timeout(&self) -> Duration {
        let core = matches!(
            self.op.as_str(),
            "bot.start"
                | "bot.status"
                | "bot.delete"
                // They return once the work has stopped.
                | "bot.stop"
                | "bot.interrupt"
                | "queue.flush"
                // A message into work under way waits for the work to take it,
                // or stops it first; a word to stop returns once all has stopped.
                | "message.send"
                | "room.member.stop"
                | "core.status"
                // A draft for a connected app is sent by a call to that app's server.
                | "draft.send"
                // Whose terminal asks.
                | "task.start"
                | "task.stop"
                | "soul.write"
                | "memory.write"
                | "know.save"
                | "know.correct"
                | "know.forget"
                | "know.history"
                | "know.list"
                | "know.accept"
                | "skill.write"
                | "skill.delete"
                | "skill.share"
                | "skill.shared.write"
                | "skill.shared.delete"
                | "change.approve"
                | "change.reject"
                | "change.undo"
                | "choice.answer"
                | "choice.skip"
                // They return once the gateway took its last request.
                | "remote.enable"
                | "remote.disable"
        );
        // A connector's server may take a while to start and to answer, and a
        // call may wait for the person at a card (see `service::connectors`).
        if self.op.starts_with("connector.") {
            let waits = matches!(self.op.as_str(), "connector.use" | "connector.call" | "connector.connect" | "connector.tools" | "connector.signin" | "connector.signin.status");
            return Duration::from_secs(if waits { 300 } else { 30 });
        }
        // A page may take a while to load, and a step in a browser may wait
        // for the person at a card (see `service::browser`).
        if self.op.starts_with("browser.") {
            let quick = matches!(self.op.as_str(), "browser.status" | "browser.history" | "browser.downloads");
            return Duration::from_secs(if quick { 30 } else { 300 });
        }
        if self.op == "events.since" {
            // It answers when something happens, or after the wait it was asked for.
            let wait = self.params.get("wait_ms").and_then(Value::as_u64);
            let wait = wait.map_or(crate::events::MAX_WAIT, Duration::from_millis);
            return wait.min(crate::events::MAX_WAIT) + Duration::from_secs(10);
        }
        // Going on with a turn delivers a message, as `deliver` does.
        if core || self.op == "turn.continue" || self.params.get("deliver") == Some(&Value::Bool(true)) {
            Duration::from_secs(180)
        } else {
            Duration::from_secs(10)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// A stable word for the error, e.g. `not_found`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(flatten)]
    pub body: Value,
}

impl Response {
    pub fn ok(body: Value) -> Self {
        Self {
            ok: true,
            error: None,
            code: None,
            body,
        }
    }

    pub fn err(code: &str, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
            code: Some(code.into()),
            body: json!({}),
        }
    }
}

pub fn parse_request(line: &str) -> Result<Request, String> {
    let value: Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("bad request: {e}"))?;
    if value.get("op").is_some() {
        return serde_json::from_value(value).map_err(|e| format!("bad request: {e}"));
    }
    for op in ["ping", "status"] {
        if value.get(op).is_some() {
            return Ok(Request::new(op));
        }
    }
    Err("bad request: expected {\"op\":\"ping\"} or another op".into())
}

/// Opens the store of `home` and serves it until `stop`.
pub fn serve(
    home: &BotHome,
    core: Arc<dyn CoreClient>,
    stop: Arc<AtomicBool>,
) -> io::Result<()> {
    home.ensure()?;
    if daemon_running(home) {
        return Err(already_serving(home));
    }
    let service = open_when_free(home, core, &stop, STORE_WAIT)?;
    serve_service(Arc::new(service), stop)
}

/// Opens the store once its owner is done, unless that is another daemon.
fn open_when_free(
    home: &BotHome,
    core: Arc<dyn CoreClient>,
    stop: &AtomicBool,
    wait: Duration,
) -> io::Result<Service> {
    let deadline = Instant::now() + wait;
    loop {
        let options = ServiceOptions {
            lock_wait: Duration::from_secs(1).min(wait),
            notify: Some(Box::new(crate::notify::show)),
            awake: Some(keep_awake()),
            vault: crate::vault::Choice::Auto,
            reviewer: crate::review::installed(),
            scribe: crate::summaries::installed(),
            ..Default::default()
        };
        match Service::open(home, core.clone(), options) {
            Err(e) if e.kind() == io::ErrorKind::ResourceBusy => {
                if daemon_running(home) {
                    return Err(already_serving(home));
                }
                if Instant::now() >= deadline || stop.load(Ordering::Relaxed) {
                    return Err(e);
                }
            }
            opened => return opened,
        }
    }
}

/// Answers requests and delivers queued messages until `stop`.
pub fn serve_service(service: Arc<Service>, stop: Arc<AtomicBool>) -> io::Result<()> {
    // From here on its sessions get endpoints of their own.
    service.served();
    let ended = Arc::new(AtomicBool::new(false));
    let flusher = {
        let (service, ended) = (service.clone(), ended.clone());
        std::thread::Builder::new()
            .name("nightherd-botd-flush".into())
            .spawn(move || service.run_flusher(&ended))?
    };
    // The gateway for the person's other devices, if they turned it on.
    service.remote_start();
    #[cfg(unix)]
    let result = serve_unix(&service, stop);
    #[cfg(windows)]
    let result = serve_windows(&service, stop);
    // No socket and no thread of it outlives the daemon.
    service.remote_stop();
    ended.store(true, Ordering::Relaxed);
    let _ = flusher.join();
    result
}

pub fn daemon_running(home: &BotHome) -> bool {
    call(home, &Request::new("ping")).is_ok()
}

fn keep_awake() -> crate::service::Hold {
    let awake = crate::awake::Awake::default();
    Box::new(move |on| awake.hold(on))
}

fn already_serving(home: &BotHome) -> io::Error {
    io::Error::new(
        io::ErrorKind::AddrInUse,
        format!("{} is already serving", Endpoint::for_home(home).display()),
    )
}

/// Whether a failed [`call`] means that no daemon got the request.
pub fn nobody_listens(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

#[cfg(windows)]
fn read_port_file(home: &BotHome) -> Option<u16> {
    std::fs::read_to_string(home.port_path())
        .ok()
        .and_then(|text| text.trim().parse().ok())
}

pub fn call(home: &BotHome, request: &Request) -> io::Result<Response> {
    let line = serde_json::to_string(request)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    answer(call_raw(home, &line, request.timeout())?)
}

/// The same at the endpoint of a bot's session, by the address that
/// [`SessionEndpoint::address`] gave.
pub fn call_session(address: &str, request: &Request) -> io::Result<Response> {
    let line = serde_json::to_string(request)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    #[cfg(unix)]
    let reply = call_unix(std::path::Path::new(address), &line, request.timeout())?;
    #[cfg(windows)]
    let reply = call_named_pipe(address, &line, request.timeout())?;
    answer(reply)
}

fn answer(reply: String) -> io::Result<Response> {
    if reply.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the daemon closed the connection without an answer",
        ));
    }
    serde_json::from_str(&reply).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn call_raw(home: &BotHome, line: &str, timeout: Duration) -> io::Result<String> {
    #[cfg(unix)]
    {
        call_unix(&home.socket_path(), line, timeout)
    }
    #[cfg(windows)]
    {
        call_windows(home, line, timeout)
    }
}

#[cfg(unix)]
fn call_unix(path: &std::path::Path, line: &str, timeout: Duration) -> io::Result<String> {
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    writeln!(stream, "{line}")?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply)
}

fn serve_connection<S: io::Read + Write>(stream: &mut S, service: &Arc<Service>, peer: &Peer) {
    let mut reader = BufReader::new(io::Read::take(stream, MAX_REQUEST_BYTES));
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let response = match parse_request(&line) {
        Ok(request) => service.handle_served_from(&request, peer),
        Err(error) => Response::err("bad_request", error),
    };
    let stream = reader.into_inner().into_inner();
    let _ = writeln!(
        stream,
        "{}",
        serde_json::to_string(&response).unwrap_or_else(|_| "{\"ok\":false}".into())
    );
    let _ = stream.flush();
}

#[cfg(unix)]
fn serve_unix(service: &Arc<Service>, stop: Arc<AtomicBool>) -> io::Result<()> {
    use std::os::unix::net::{UnixListener, UnixStream};

    let path = service.home().socket_path();
    if UnixStream::connect(&path).is_ok() {
        return Err(already_serving(service.home()));
    }
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    eprintln!("nightherd-botd {} serving {}", crate::VERSION, path.display());
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                // macOS accepted sockets inherit the listener's nonblocking flag.
                let _ = stream.set_nonblocking(false);
                let service = service.clone();
                // Looked up now: once it has its answer the caller may be gone.
                let peer = Peer::Control(crate::peer::of_socket(&stream).map(crate::peer::ancestors));
                std::thread::spawn(move || serve_connection(&mut stream, &service, &peer));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e),
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// A bot's own endpoint, for as long as its session lives: a socket in a
/// private folder of the home on Unix, a named pipe on Windows. Every request
/// that arrives there is the bot's, whatever it says of itself. Dropping it
/// closes it.
pub struct SessionEndpoint {
    address: String,
    stop: Arc<AtomicBool>,
}

impl SessionEndpoint {
    /// `name` tells it from every other one, and cannot be guessed. `service`
    /// answers the requests for as long as it is there.
    pub fn open(home: &BotHome, service: Weak<Service>, bot: &str, key: &str, name: &str) -> io::Result<Self> {
        let peer = Peer::Session { bot: bot.to_owned(), key: key.to_owned() };
        let stop = Arc::new(AtomicBool::new(false));
        #[cfg(unix)]
        let address = {
            use std::os::unix::net::UnixListener;

            // Short: a socket's path has to fit in about a hundred bytes.
            let dir = home.state_dir().join("ep");
            crate::store::create_private_dir(&dir)?;
            let path = dir.join(format!("{name}.sock"));
            let listener = UnixListener::bind(&path)?;
            listener.set_nonblocking(true)?;
            let (stop, gone) = (stop.clone(), path.clone());
            std::thread::Builder::new().name("nightherd-botd-session".into()).spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let Some(service) = service.upgrade() else { break };
                            let peer = peer.clone();
                            std::thread::spawn(move || serve_connection(&mut stream, &service, &peer));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(25)),
                        Err(_) => break,
                    }
                }
                let _ = std::fs::remove_file(gone);
            })?;
            path.to_string_lossy().into_owned()
        };
        #[cfg(windows)]
        let address = {
            use std::os::windows::io::{FromRawHandle, IntoRawHandle};

            let address = format!("{}-{name}", home.pipe_name());
            let wide_name = wide(&address);
            // The first instance is made here, so that a name that is taken fails now.
            let first = create_named_pipe_instance(&wide_name, true)?;
            // A handle is no `Send`; a file is.
            let first = unsafe { std::fs::File::from_raw_handle(first as _) };
            wake_pipe_on_stop(address.clone(), stop.clone());
            let stop = stop.clone();
            let each: PipeClients = Arc::new(move |mut file: std::fs::File| {
                if let Some(service) = service.upgrade() {
                    serve_connection(&mut file, &service, &peer);
                }
                file
            });
            std::thread::Builder::new().name("nightherd-botd-session".into()).spawn(move || {
                let _ = pipe_loop(first.into_raw_handle() as _, &wide_name, &stop, &each);
            })?;
            address
        };
        Ok(Self { address, stop })
    }

    /// What [`call_session`] takes, and [`ENDPOINT_VARIABLE`] holds.
    pub fn address(&self) -> &str {
        &self.address
    }
}

impl Drop for SessionEndpoint {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // At once, not when its thread looks next: nobody finds it any more.
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.address);
    }
}

#[cfg(windows)]
fn serve_windows(service: &Arc<Service>, stop: Arc<AtomicBool>) -> io::Result<()> {
    let home = service.home();
    if daemon_running(home) {
        return Err(already_serving(home));
    }
    let _ = std::fs::remove_file(home.port_path());
    let started = Arc::new(AtomicBool::new(false));
    match serve_named_pipe(service, stop.clone(), started.clone()) {
        Ok(()) => Ok(()),
        Err(pipe_error) if pipe_error.kind() == io::ErrorKind::AddrInUse => Err(pipe_error),
        Err(pipe_error) if started.load(Ordering::Relaxed) => Err(pipe_error),
        Err(pipe_error) => {
            eprintln!(
                "nightherd-botd: named pipe unavailable ({pipe_error}); falling back to localhost"
            );
            serve_localhost(service, stop)
        }
    }
}

#[cfg(windows)]
fn serve_localhost(service: &Arc<Service>, stop: Arc<AtomicBool>) -> io::Result<()> {
    let home = service.home();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    std::fs::write(home.port_path(), format!("{port}\n"))?;
    eprintln!("nightherd-botd {} serving 127.0.0.1:{port}", crate::VERSION);
    let result = loop {
        if stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let service = service.clone();
                // TCP does not say which process connected.
                std::thread::spawn(move || serve_connection(&mut stream, &service, &Peer::Control(None)));
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => break Err(e),
        }
    };
    let _ = std::fs::remove_file(home.port_path());
    result
}

#[cfg(windows)]
fn call_windows(home: &BotHome, line: &str, timeout: Duration) -> io::Result<String> {
    match call_named_pipe(&home.pipe_name(), line, timeout) {
        Ok(reply) => Ok(reply),
        // The daemon has the request: asking again elsewhere could repeat it.
        Err(pipe_error) if pipe_error.kind() == io::ErrorKind::TimedOut => Err(pipe_error),
        Err(pipe_error) => {
            let Some(port) = read_port_file(home) else {
                return Err(pipe_error);
            };
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
            stream.set_read_timeout(Some(timeout))?;
            stream.set_write_timeout(Some(Duration::from_secs(3)))?;
            writeln!(stream, "{line}")?;
            let mut reply = String::new();
            BufReader::new(stream).read_line(&mut reply)?;
            Ok(reply)
        }
    }
}

#[cfg(windows)]
fn create_named_pipe_instance(
    name: &[u16],
    first: bool,
) -> io::Result<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::Pipes::{
        CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };

    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let handle = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let err = io::Error::last_os_error();
        if first && matches!(err.raw_os_error(), Some(5 | 231)) {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "nightherd-botd is already serving this home",
            ));
        }
        return Err(err);
    }
    Ok(handle)
}

/// What is done with each client of a pipe. It gives the pipe back, to be
/// flushed and closed.
#[cfg(windows)]
type PipeClients = Arc<dyn Fn(std::fs::File) -> std::fs::File + Send + Sync>;

#[cfg(windows)]
fn serve_named_pipe_client(file: std::fs::File, each: &PipeClients) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::FlushFileBuffers;
    use windows_sys::Win32::System::Pipes::DisconnectNamedPipe;

    let file = each(file);
    let handle = file.as_raw_handle();
    // Wait until the client has read the reply; otherwise Windows reports
    // ERROR_PIPE_NOT_CONNECTED (233) on the next request.
    unsafe {
        FlushFileBuffers(handle as _);
        DisconnectNamedPipe(handle as _);
    }
    drop(file);
}

#[cfg(windows)]
fn serve_named_pipe(
    service: &Arc<Service>,
    stop: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
) -> io::Result<()> {
    let home = service.home();
    let name = wide(&home.pipe_name());
    wake_pipe_on_stop(home.pipe_name(), stop.clone());
    let handle = create_named_pipe_instance(&name, true)?;
    started.store(true, Ordering::Relaxed);
    eprintln!("nightherd-botd {} serving {}", crate::VERSION, home.pipe_name());
    let service = service.clone();
    let each: PipeClients = Arc::new(move |mut file: std::fs::File| {
        // Looked up now: once it has its answer the caller may be gone.
        let peer = Peer::Control(crate::peer::of_pipe(&file).map(crate::peer::ancestors));
        serve_connection(&mut file, &service, &peer);
        file
    });
    pipe_loop(handle, &name, &stop, &each)
}

/// Takes the clients of a pipe one after the other, from its first instance
/// on, until `stop`.
#[cfg(windows)]
fn pipe_loop(
    mut handle: windows_sys::Win32::Foundation::HANDLE,
    name: &[u16],
    stop: &AtomicBool,
    each: &PipeClients,
) -> io::Result<()> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, DisconnectNamedPipe};

    loop {
        if stop.load(Ordering::Relaxed) {
            unsafe { CloseHandle(handle) };
            return Ok(());
        }
        let connected = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        if connected == 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                // ERROR_PIPE_CONNECTED: a client arrived between create and connect.
                Some(535) => {}
                // ERROR_NO_DATA: a client connected and closed before ConnectNamedPipe.
                Some(232) => {
                    unsafe { DisconnectNamedPipe(handle) };
                    continue;
                }
                _ => {
                    unsafe { CloseHandle(handle) };
                    if stop.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    return Err(err);
                }
            }
        }
        if stop.load(Ordering::Relaxed) {
            unsafe { CloseHandle(handle) };
            return Ok(());
        }
        // Create the next listener while this connected instance is still open,
        // so a fast worker cannot drop the last pipe name.
        let next = match create_named_pipe_instance(name, false) {
            Ok(next) => next,
            Err(err) => {
                let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
                serve_named_pipe_client(file, each);
                return Err(err);
            }
        };
        let each = each.clone();
        let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        std::thread::spawn(move || serve_named_pipe_client(file, &each));
        handle = next;
    }
}

#[cfg(windows)]
fn call_named_pipe(name: &str, line: &str, timeout: Duration) -> io::Result<String> {
    let start = Instant::now();
    loop {
        match call_named_pipe_once(name, line, start + timeout) {
            Ok(reply) => return Ok(reply),
            Err(error)
                if start.elapsed() < Duration::from_secs(3)
                    && matches!(error.raw_os_error(), Some(231 | 233)) =>
            {
                // 231: pipe busy, 233: server disconnected before the reply was read.
                // A missing pipe still fails immediately so fallback and status stay fast.
                if error.raw_os_error() == Some(231) {
                    wait_named_pipe(name, 200);
                } else {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(windows)]
fn call_named_pipe_once(name: &str, line: &str, deadline: Instant) -> io::Result<String> {
    let mut pipe = match PipeClient::open(name, deadline) {
        Ok(pipe) => pipe,
        Err(error) if error.raw_os_error() == Some(231) => {
            wait_named_pipe(name, 3000);
            PipeClient::open(name, deadline)?
        }
        Err(error) => return Err(error),
    };
    writeln!(pipe, "{line}")?;
    let mut reply = String::new();
    BufReader::new(pipe).read_line(&mut reply)?;
    Ok(reply)
}

/// The client's end of the pipe. Pipes have no timeouts of their own, so each
/// read and write is overlapped and canceled at the deadline.
#[cfg(windows)]
struct PipeClient {
    file: std::fs::File,
    deadline: Instant,
}

#[cfg(windows)]
impl PipeClient {
    fn open(name: &str, deadline: Instant) -> io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(name)?;
        Ok(Self { file, deadline })
    }

    /// Runs one ReadFile or WriteFile to its end. It never returns while the
    /// system may still use the buffer or the OVERLAPPED.
    fn transfer(
        &self,
        start: impl FnOnce(
            windows_sys::Win32::Foundation::HANDLE,
            *mut windows_sys::Win32::System::IO::OVERLAPPED,
        ) -> windows_sys::core::BOOL,
    ) -> io::Result<usize> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, WAIT_TIMEOUT};
        use windows_sys::Win32::System::IO::{
            CancelIoEx, GetOverlappedResult, GetOverlappedResultEx, OVERLAPPED,
        };

        let handle = self.file.as_raw_handle() as _;
        // Without an event the waits below use the handle itself, which is
        // enough for one operation at a time.
        let mut state: OVERLAPPED = unsafe { std::mem::zeroed() };
        let overlapped = &raw mut state;
        if start(handle, overlapped) == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(error);
            }
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        let left = left.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        let mut count = 0;
        if unsafe { GetOverlappedResultEx(handle, overlapped, &mut count, left, 0) } != 0 {
            return Ok(count as usize);
        }
        let error = io::Error::last_os_error();
        let code = error.raw_os_error().unwrap_or_default() as u32;
        if code != WAIT_TIMEOUT && code != ERROR_IO_INCOMPLETE {
            return Err(error);
        }
        // It may still finish just before the cancel; otherwise wait for its end.
        let finished = unsafe {
            CancelIoEx(handle, overlapped);
            GetOverlappedResult(handle, overlapped, &mut count, 1)
        };
        if finished != 0 {
            return Ok(count as usize);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "nightherd-botd did not answer in time",
        ))
    }
}

#[cfg(windows)]
impl io::Read for PipeClient {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::ReadFile;

        let length = buffer.len().min(u32::MAX as usize) as u32;
        let read = self.transfer(|handle, overlapped| unsafe {
            ReadFile(
                handle,
                buffer.as_mut_ptr().cast(),
                length,
                std::ptr::null_mut(),
                overlapped,
            )
        });
        match read {
            // The server closed its end.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(0),
            read => read,
        }
    }
}

#[cfg(windows)]
impl Write for PipeClient {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        use windows_sys::Win32::Storage::FileSystem::WriteFile;

        let length = buffer.len().min(u32::MAX as usize) as u32;
        self.transfer(|handle, overlapped| unsafe {
            WriteFile(
                handle,
                buffer.as_ptr().cast(),
                length,
                std::ptr::null_mut(),
                overlapped,
            )
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
fn wait_named_pipe(name: &str, timeout_ms: u32) {
    use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
    let wide = wide(name);
    unsafe {
        WaitNamedPipeW(wide.as_ptr(), timeout_ms);
    }
}

#[cfg(windows)]
fn wake_pipe_on_stop(name: String, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name);
    });
}

#[cfg(windows)]
fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::memory::MemoryCore;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    #[test]
    fn parse_request_accepts_op_and_shorthand() {
        assert_eq!(parse_request(r#"{"op":"ping"}"#).unwrap().op, "ping");
        assert_eq!(parse_request(r#"{"ping":true}"#).unwrap().op, "ping");
        assert_eq!(parse_request(r#"{"status":true}"#).unwrap().op, "status");
        let show = parse_request(r#"{"op":"bot.show","id":"a"}"#).unwrap();
        assert_eq!(show, Request::new("bot.show").with("id", "a"));
        for bad in ["not-json", "{}", "[]", r#"{"op":1}"#] {
            assert!(parse_request(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_starting_daemon_waits_for_the_store_but_not_forever() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let core: Arc<dyn CoreClient> = Arc::new(MemoryCore::default());
        let stop = AtomicBool::new(false);
        let command = Service::open(&home, core.clone(), ServiceOptions::default()).unwrap();
        let short = Duration::from_millis(50);
        let refused = open_when_free(&home, core.clone(), &stop, short).err().unwrap();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        let command = thread::spawn(move || {
            // Longer than one round of waiting.
            thread::sleep(Duration::from_millis(1300));
            drop(command);
        });
        assert!(open_when_free(&home, core, &stop, Duration::from_secs(20)).is_ok());
        command.join().unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn a_silent_pipe_server_times_out() {
        let name = format!(r"\\.\pipe\nightherd-botd-test-silent-{}", std::process::id());
        let server = create_named_pipe_instance(&wide(&name), true).unwrap();
        let start = Instant::now();
        let error = call_named_pipe(&name, "{}", Duration::from_millis(200)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5));
        unsafe { windows_sys::Win32::Foundation::CloseHandle(server) };
    }

    #[test]
    fn ping_and_status_round_trip_over_ipc() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::from_vars(Some(tmp.path().to_path_buf()), None, None, None).unwrap();
        home.ensure().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_home = home.clone();
        let server_stop = stop.clone();
        let server = thread::spawn(move || {
            serve(&server_home, Arc::new(MemoryCore::default()), server_stop)
        });

        let start = Instant::now();
        let ping = loop {
            match call(&home, &Request::new("ping")) {
                Ok(response) => break response,
                Err(_) if start.elapsed() < Duration::from_secs(3) => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("daemon did not answer ping: {e}"),
            }
        };
        assert!(ping.ok);
        assert_eq!(ping.body["pong"], true);

        let start = Instant::now();
        let status = loop {
            match call(&home, &Request::new("status")) {
                Ok(response) => break response,
                Err(_) if start.elapsed() < Duration::from_secs(3) => {
                    thread::sleep(Duration::from_millis(20))
                }
                Err(e) => panic!("daemon did not answer status: {e}"),
            }
        };
        assert!(status.ok);
        assert_eq!(status.body["version"], crate::VERSION);
        assert_eq!(status.body["home"], home.root().to_string_lossy().as_ref());

        stop.store(true, Ordering::Relaxed);
        let finished = thread::spawn(move || server.join().unwrap());
        let start = Instant::now();
        while !finished.is_finished() {
            if start.elapsed() > Duration::from_secs(3) {
                panic!("daemon did not stop after the stop flag");
            }
            thread::sleep(Duration::from_millis(20));
        }
        finished.join().unwrap().unwrap();
    }
}
