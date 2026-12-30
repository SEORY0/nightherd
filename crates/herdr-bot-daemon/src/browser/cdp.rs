//! Chrome, started for one bot and driven over the Chrome DevTools
//! Protocol: a WebSocket to the page, on this machine only.
//!
//! The browser listens on 127.0.0.1 and nowhere else, at a port that it
//! picks itself. It is asked for its page over plain HTTP, without any
//! proxy, and spoken to over a socket to the same address.

use std::fs;
use std::io::{self, Read};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

use crate::process::hide_console;

/// Names a Chrome or Chromium to use, before any that is looked for.
pub const CHROME_BIN_VAR: &str = "NIGHTHERD_CHROME_BIN";
/// Set to `1`: Chrome is started without its own sandbox right away (Linux).
pub const NO_SANDBOX_VAR: &str = "NIGHTHERD_CHROME_NO_SANDBOX";

/// How long Chrome has to come up and name its page.
const START: Duration = Duration::from_secs(15);
/// How long an answer is waited for, unless the caller says otherwise.
const ANSWER: Duration = Duration::from_secs(20);
/// How long one read of the socket waits before the time is looked at again.
const TICK: Duration = Duration::from_millis(250);
/// A screenshot of a large page is one message.
const MAX_MESSAGE_BYTES: usize = 96 << 20;
/// How much of what Chrome says of itself as it starts is kept.
const MAX_SAID_BYTES: usize = 16 << 10;
/// How long what a Chrome that ended said is waited for.
const SAID_WAIT: Duration = Duration::from_millis(500);
/// The file in the profile where Chrome writes the port it listens on.
const PORT_FILE: &str = "DevToolsActivePort";

/// The Chrome or Chromium of this machine: the one that
/// `NIGHTHERD_CHROME_BIN` names, or the first that is found on the PATH
/// or where the system keeps it.
pub fn find_chrome() -> Option<PathBuf> {
    if let Some(named) = std::env::var_os(CHROME_BIN_VAR).filter(|named| !named.is_empty()) {
        let named = PathBuf::from(named);
        return named.is_file().then_some(named);
    }
    let names: &[&str] = if cfg!(windows) {
        &["chrome.exe", "chromium.exe", "msedge.exe"]
    } else {
        &[
            "google-chrome",
            "google-chrome-stable",
            "chromium",
            "chromium-browser",
        ]
    };
    let on_path = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
            .find(|found| found.is_file())
    });
    on_path.or_else(|| usual_places().into_iter().find(|found| found.is_file()))
}

/// Where the system keeps a Chrome that is not on the PATH.
fn usual_places() -> Vec<PathBuf> {
    let mut places = Vec::new();
    #[cfg(target_os = "macos")]
    {
        let apps = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Chromium.app/Contents/MacOS/Chromium",
            "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ];
        let home = std::env::var_os("HOME").map(|home| PathBuf::from(home).join("Applications"));
        for folder in std::iter::once(PathBuf::from("/Applications")).chain(home) {
            places.extend(apps.iter().map(|app| folder.join(app)));
        }
    }
    #[cfg(windows)]
    {
        let apps = [
            "Google\\Chrome\\Application\\chrome.exe",
            "Chromium\\Application\\chrome.exe",
            "Microsoft\\Edge\\Application\\msedge.exe",
        ];
        for var in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
            if let Some(folder) = std::env::var_os(var).filter(|folder| !folder.is_empty()) {
                places.extend(apps.iter().map(|app| PathBuf::from(&folder).join(app)));
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    places.extend(
        [
            "/usr/bin/google-chrome",
            "/usr/bin/chromium",
            "/usr/bin/chromium-browser",
            "/snap/bin/chromium",
            "/opt/google/chrome/chrome",
        ]
        .map(PathBuf::from),
    );
    places
}

/// How a Chrome is started.
pub struct Launch<'a> {
    pub bin: &'a Path,
    /// The profile of one bot. Never the person's own.
    pub profile: &'a Path,
    /// With a window on the person's screen, instead of none at all.
    pub headed: bool,
}

/// A Chrome that was started here. It does not outlive this value: when
/// it is dropped, the browser and all it started are killed and waited for.
pub struct ChromeProcess {
    child: Child,
    port: u16,
    sandboxed: bool,
    done: bool,
}

/// Why a Chrome did not come up.
struct Failed {
    error: io::Error,
    /// What it said before it ended by itself, if it did that.
    said: Option<String>,
}

impl From<io::Error> for Failed {
    fn from(error: io::Error) -> Self {
        Self { error, said: None }
    }
}

impl ChromeProcess {
    /// Starts Chrome on the profile and waits until it listens. On Linux,
    /// where Chrome's own sandbox cannot be set up (in a container, as
    /// root), Chrome says so and ends at once: then, and only then, it is
    /// started again without it.
    pub fn spawn(launch: &Launch) -> io::Result<Self> {
        let forced = std::env::var(NO_SANDBOX_VAR).is_ok_and(|set| set == "1");
        Self::spawn_with(launch, cfg!(target_os = "linux") && (forced || is_root()))
    }

    /// `without`: with no sandbox right away.
    fn spawn_with(launch: &Launch, without: bool) -> io::Result<Self> {
        if without {
            return Self::spawn_once(launch, false).map_err(|failed| failed.error);
        }
        match Self::spawn_once(launch, true) {
            // A profile that another Chrome has, or a Chrome that fell over
            // for another reason, is no reason to run pages without the sandbox.
            Err(Failed {
                said: Some(said), ..
            }) if cfg!(target_os = "linux") && sandbox_failed(&said) => {
                Self::spawn_once(launch, false).map_err(|failed| failed.error)
            }
            Err(failed) => Err(failed.error),
            Ok(chrome) => Ok(chrome),
        }
    }

    fn spawn_once(launch: &Launch, sandboxed: bool) -> Result<Self, Failed> {
        fs::create_dir_all(launch.profile)?;
        // Of an earlier run: the port in it is nobody's now.
        let port_file = launch.profile.join(PORT_FILE);
        let _ = fs::remove_file(&port_file);

        let mut command = Command::new(launch.bin);
        command
            .arg(format!("--user-data-dir={}", launch.profile.display()))
            // 0: Chrome picks a free port and writes it into the profile.
            .arg("--remote-debugging-port=0")
            .arg("--remote-debugging-address=127.0.0.1")
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--disable-sync")
            .arg("--disable-component-update")
            .arg("--disable-default-apps")
            .arg("--disable-extensions")
            .arg("--no-service-autorun")
            .arg("--window-size=1280,820");
        // The system's keychain or wallet is the person's: the profile keeps its own.
        if cfg!(target_os = "macos") {
            command.arg("--use-mock-keychain");
        } else if cfg!(unix) {
            command.arg("--password-store=basic");
        }
        if !launch.headed {
            command.arg("--headless=new").arg("--hide-scrollbars");
        }
        if cfg!(target_os = "linux") {
            // A container's /dev/shm is too small for a page.
            command.arg("--disable-dev-shm-usage");
            if !sandboxed {
                command.arg("--no-sandbox");
            }
        }
        command.arg("about:blank");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            // Listened to, for why it ended if it ends before it is ready.
            .stderr(Stdio::piped());
        hide_console(&mut command);
        // A group of its own, so that all it starts can be killed with it.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);

        let mut child = command.spawn().map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("cannot start {}: {e}", launch.bin.display()),
            )
        })?;
        let said = child.stderr.take().map(Said::listen);
        let mut chrome = Self {
            child,
            port: 0,
            sandboxed,
            done: false,
        };
        let deadline = Instant::now() + START;
        loop {
            if let Some(port) = read_port(&port_file) {
                chrome.port = port;
                return Ok(chrome);
            }
            if chrome.exited() {
                let said = said.map(|said| said.all(SAID_WAIT)).unwrap_or_default();
                let last = said
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|line| !line.is_empty());
                let last = last
                    .map(|line| format!(" It said: {}", line.chars().take(300).collect::<String>()))
                    .unwrap_or_default();
                let error = io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    format!(
                        "{} ended before it was ready: another Chrome may be using this profile, or it cannot run here.{last}",
                        launch.bin.display()
                    ),
                );
                return Err(Failed {
                    error,
                    said: Some(said),
                });
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{} did not come up in time", launch.bin.display()),
                )
                .into());
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// The port on 127.0.0.1 where it takes the protocol.
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Whether Chrome's own sandbox is around the pages.
    pub fn sandboxed(&self) -> bool {
        self.sandboxed
    }

    /// Whether it ended by itself.
    pub fn exited(&mut self) -> bool {
        if !self.done && !matches!(self.child.try_wait(), Ok(None)) {
            self.done = true;
        }
        self.done
    }

    /// Waits up to `grace` for it to end by itself, after it was asked to
    /// (so that it writes its cookies down), and kills what is left.
    pub fn stop(&mut self, grace: Duration) {
        let deadline = Instant::now() + grace;
        while !self.exited() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        self.kill();
    }

    /// Asks it to end, as the system asks a program: Chrome closes its
    /// profile in order. Only where there is such a way.
    pub fn ask_to_end(&mut self) {
        #[cfg(unix)]
        if !self.exited() {
            unsafe {
                libc::kill(self.child.id() as i32, libc::SIGTERM);
            }
        }
    }

    fn kill(&mut self) {
        // Once it was waited for, its id may be another program's: nothing is
        // sent to it then. The helpers of a browser that ended go by themselves.
        if self.exited() {
            return;
        }
        // The helpers it started, with it.
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            let mut tree = Command::new("taskkill");
            tree.args(["/T", "/F", "/PID", &self.child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            hide_console(&mut tree);
            let _ = tree.status();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.done = true;
    }
}

impl Drop for ChromeProcess {
    fn drop(&mut self) {
        // Killed and waited for, so that nothing of it is left in the process table.
        self.kill();
    }
}

/// What a Chrome writes to its standard error: the beginning is kept, and
/// the rest is read and dropped for as long as it runs, so that it never
/// waits for somebody to read it.
struct Said {
    kept: Arc<Mutex<Vec<u8>>>,
    reader: thread::JoinHandle<()>,
}

impl Said {
    fn listen(mut from: ChildStderr) -> Self {
        let kept = Arc::new(Mutex::new(Vec::new()));
        let into = kept.clone();
        let reader = thread::spawn(move || {
            let mut buffer = [0_u8; 4096];
            loop {
                match from.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(read) => {
                        let mut kept = into.lock().unwrap_or_else(|e| e.into_inner());
                        let room = MAX_SAID_BYTES.saturating_sub(kept.len());
                        kept.extend_from_slice(&buffer[..read.min(room)]);
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { kept, reader }
    }

    /// What it said, once it ended. Something it started may still hold
    /// the pipe open: that is waited for no longer than `wait`.
    fn all(self, wait: Duration) -> String {
        let deadline = Instant::now() + wait;
        while !self.reader.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
        String::from_utf8_lossy(&kept).into_owned()
    }
}

/// Whether what a Chrome said before it ended tells that it could not set
/// up its sandbox here, as in a container without user namespaces or
/// without its setuid helper. Not when it only found its profile taken.
fn sandbox_failed(said: &str) -> bool {
    let said = said.to_lowercase();
    let taken = [
        "profile appears to be in use",
        "singletonlock",
        "process_singleton",
        "existing browser session",
    ];
    if taken.iter().any(|word| said.contains(word)) {
        return false;
    }
    // "No usable sandbox!", the setuid helper, "Failed to move to new
    // namespace", a clone() that is not permitted, the zygote that needs them.
    ["sandbox", "suid", "namespace", "clone", "zygote"]
        .iter()
        .any(|word| said.contains(word))
}

fn is_root() -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// The port in Chrome's port file: its first line, once the file is whole.
fn read_port(file: &Path) -> Option<u16> {
    let text = fs::read_to_string(file).ok()?;
    let (port, _) = text.split_once('\n')?;
    port.trim().parse().ok().filter(|port| *port != 0)
}

fn local(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

/// The id of the first page that the browser at `port` has open.
fn page_target(port: u16) -> io::Result<String> {
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(io::Error::other)?;
    let deadline = Instant::now() + START;
    let mut last;
    loop {
        let answer = http
            .get(format!("http://127.0.0.1:{port}/json/list"))
            .send()
            .and_then(|answer| answer.error_for_status())
            .and_then(|answer| answer.text());
        match answer.map(|text| serde_json::from_str::<Value>(&text).unwrap_or_default()) {
            Ok(targets) => {
                let page = targets.as_array().and_then(|targets| {
                    targets.iter().find(|target| {
                        target["type"] == "page" && target["webSocketDebuggerUrl"].is_string()
                    })
                });
                // The socket's address is made here from the id: what the
                // answer says of hosts and ports is not gone by.
                let id = page.and_then(|page| page["id"].as_str()).filter(|id| {
                    !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                });
                if let Some(id) = id {
                    return Ok(id.to_owned());
                }
                last = "it has no page open".to_owned();
            }
            Err(e) => last = e.to_string(),
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the browser did not name its page: {last}"),
            ));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// A page of a browser on this machine, spoken to in the DevTools
/// protocol: one question at a time, each waited for.
pub struct CdpClient {
    socket: WebSocket<TcpStream>,
    next: u64,
    broken: bool,
    /// What the page's dialogs said that were closed here, oldest first.
    dialogs: Vec<String>,
}

impl CdpClient {
    /// Connects to the first page of the browser that listens at `port` of 127.0.0.1.
    pub fn connect(port: u16) -> io::Result<Self> {
        let page = page_target(port)?;
        let stream = TcpStream::connect_timeout(&local(port), Duration::from_secs(5))?;
        stream.set_nodelay(true)?;
        stream.set_write_timeout(Some(ANSWER))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_MESSAGE_BYTES));
        // The handshake is a few lines: it is there well within its time.
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let url = format!("ws://127.0.0.1:{port}/devtools/page/{page}");
        let (socket, _) = tungstenite::client::client_with_config(url, stream, Some(config))
            .map_err(|e| io::Error::other(format!("the browser refused the connection: {e}")))?;
        socket.get_ref().set_read_timeout(Some(TICK))?;
        Ok(Self {
            socket,
            next: 1,
            broken: false,
            dialogs: Vec::new(),
        })
    }

    /// Whether the connection is of no use any more: the browser is gone,
    /// or what it sent was not the protocol.
    pub fn broken(&self) -> bool {
        self.broken
    }

    /// What the dialogs said that the page opened and that were closed
    /// here since this was last asked. It is the page's word: untrusted.
    pub fn take_dialogs(&mut self) -> Vec<String> {
        std::mem::take(&mut self.dialogs)
    }

    /// Asks the page to do `method` and waits for its answer, the
    /// `result` of it. What the page tells meanwhile by itself is passed
    /// over, except a dialog (`alert`, `confirm`, `prompt`, "leave
    /// page?"), which is dismissed: a page with one open answers nothing else.
    pub fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.call_within(method, params, ANSWER)
    }

    /// The same, with its own time to wait for the answer.
    pub fn call_within(
        &mut self,
        method: &str,
        params: Value,
        wait: Duration,
    ) -> io::Result<Value> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the browser is gone",
            ));
        }
        let id = self.send(method, params)?;
        let deadline = Instant::now() + wait;
        loop {
            let mut message = self.read(deadline, method)?;
            if message["id"].as_u64() == Some(id) {
                if let Some(error) = message.get("error") {
                    let said = error["message"].as_str().unwrap_or("it failed");
                    return Err(io::Error::other(format!("{method}: {said}")));
                }
                return Ok(message["result"].take());
            }
            if message["method"] == "Page.javascriptDialogOpening" {
                let said = message["params"]["message"].as_str().unwrap_or_default();
                if self.dialogs.len() < 8 {
                    self.dialogs.push(said.chars().take(300).collect());
                }
                // Its answer has an id of its own, and is passed over like any other.
                self.send("Page.handleJavaScriptDialog", json!({ "accept": false }))?;
            }
        }
    }

    fn send(&mut self, method: &str, params: Value) -> io::Result<u64> {
        let id = self.next;
        self.next += 1;
        let question = json!({ "id": id, "method": method, "params": params }).to_string();
        if let Err(e) = self.socket.send(Message::text(question)) {
            self.broken = true;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                format!("the browser is gone: {e}"),
            ));
        }
        Ok(id)
    }

    /// The next message of the page. A late answer breaks nothing: an
    /// answer that comes after its question was given up is passed over
    /// by the next one.
    fn read(&mut self, deadline: Instant, method: &str) -> io::Result<Value> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => {
                    return serde_json::from_str(text.as_str()).map_err(|e| {
                        self.broken = true;
                        io::Error::other(format!("the browser sent what is not JSON: {e}"))
                    });
                }
                Ok(Message::Close(_)) => {
                    self.broken = true;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "the browser closed the connection",
                    ));
                }
                Ok(_) => {}
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{method}: the browser did not answer in time"),
                        ));
                    }
                }
                Err(e) => {
                    self.broken = true;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        format!("the browser is gone: {e}"),
                    ));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_is_read_once_its_line_is_whole() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(PORT_FILE);
        assert_eq!(read_port(&file), None);
        fs::write(&file, "4512").unwrap();
        assert_eq!(read_port(&file), None, "half written");
        fs::write(&file, "45123\n/devtools/browser/abc").unwrap();
        assert_eq!(read_port(&file), Some(45123));
        fs::write(&file, "0\n").unwrap();
        assert_eq!(read_port(&file), None);
        fs::write(&file, "nothing\n").unwrap();
        assert_eq!(read_port(&file), None);
    }

    #[test]
    fn a_program_that_ends_at_once_is_not_a_browser() {
        // Any program that takes Chrome's arguments for unknown ones and ends.
        let Some(bin) = ["/bin/false", "/usr/bin/false"]
            .map(PathBuf::from)
            .into_iter()
            .find(|bin| bin.is_file())
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let launch = Launch {
            bin: &bin,
            profile: &dir.path().join("profile"),
            headed: false,
        };
        let Err(e) = ChromeProcess::spawn(&launch) else {
            panic!("it cannot have come up");
        };
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
    }

    #[test]
    fn only_a_sandbox_that_cannot_be_set_up_is_a_reason_to_go_without() {
        for said in [
            "[1:1:FATAL:zygote_host_impl_linux.cc(128)] No usable sandbox! If you are running on Ubuntu 23.10+ ...",
            "The SUID sandbox helper binary was found, but is not configured correctly.",
            "Failed to move to new namespace: PID namespaces supported, Network namespace supported, but failed: errno = Operation not permitted",
            "[FATAL:credentials.cc] Check failed: . clone() failed: Operation not permitted (1)",
            "No usable user namespace on this kernel",
        ] {
            assert!(sandbox_failed(said), "{said}");
        }
        for said in [
            "",
            "The profile appears to be in use by another Chromium process (4711) on another computer (box). Chromium has locked the profile so that it doesn't get corrupted.",
            "[ERROR:process_singleton_posix.cc(340)] Failed to create /tmp/p/SingletonLock: File exists (17), with the sandbox on",
            "Opening in existing browser session.",
            "Segmentation fault (core dumped)",
            "error while loading shared libraries: libnss3.so: cannot open shared object file",
            "[ERROR:ozone_platform_x11.cc] Missing X server or $DISPLAY",
        ] {
            assert!(!sandbox_failed(said), "{said}");
        }
    }

    /// A program in place of Chrome: it notes how it was started, and
    /// comes up (writes its port and stays) only as `comes_up` says.
    #[cfg(target_os = "linux")]
    fn stand_in(dir: &Path, says: &str, comes_up: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("chrome");
        let script = format!(
            "#!/bin/sh\nmode=sandboxed\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    --no-sandbox) mode=bare ;;\n    --user-data-dir=*) profile=\"${{arg#--user-data-dir=}}\" ;;\n  esac\ndone\necho \"$mode\" >> '{log}'\nif [ \"$mode\" = '{comes_up}' ]; then\n  printf '45123\\n/devtools/browser/x\\n' > \"$profile/{PORT_FILE}\"\n  exec sleep 30\nfi\necho '{says}' >&2\nexit 1\n",
            log = dir.join("starts").display(),
        );
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_chrome_that_ends_is_started_without_its_sandbox_only_when_it_was_the_sandbox() {
        let starts = |dir: &Path| fs::read_to_string(dir.join("starts")).unwrap_or_default();

        // The profile is another Chrome's: it is not started again, and so never without the sandbox.
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profile");
        let said = "The profile appears to be in use by another Chromium process (4711) on another computer (box).";
        let bin = stand_in(dir.path(), said, "bare");
        let launch = Launch {
            bin: &bin,
            profile: &profile,
            headed: false,
        };
        let Err(e) = ChromeProcess::spawn_with(&launch, false) else {
            panic!("it cannot have come up");
        };
        assert_eq!(e.kind(), io::ErrorKind::BrokenPipe, "{e}");
        assert!(
            e.to_string().contains("profile appears to be in use"),
            "{e}"
        );
        assert_eq!(starts(dir.path()), "sandboxed\n");

        // It fell over for a reason of its own: the same.
        let dir = tempfile::tempdir().unwrap();
        let bin = stand_in(dir.path(), "Segmentation fault", "bare");
        let launch = Launch {
            bin: &bin,
            profile: &dir.path().join("profile"),
            headed: false,
        };
        assert!(ChromeProcess::spawn_with(&launch, false).is_err());
        assert_eq!(starts(dir.path()), "sandboxed\n");

        // The sandbox cannot be set up here: once more, without it.
        let dir = tempfile::tempdir().unwrap();
        let bin = stand_in(
            dir.path(),
            "FATAL:zygote_host_impl_linux.cc No usable sandbox!",
            "bare",
        );
        let launch = Launch {
            bin: &bin,
            profile: &dir.path().join("profile"),
            headed: false,
        };
        let chrome = ChromeProcess::spawn_with(&launch, false).unwrap();
        assert!(!chrome.sandboxed());
        assert_eq!(chrome.port(), 45123);
        assert_eq!(starts(dir.path()), "sandboxed\nbare\n");
        drop(chrome);

        // Where it comes up with its sandbox, it has it; and what it goes on to say holds nothing up.
        let dir = tempfile::tempdir().unwrap();
        let bin = stand_in(dir.path(), "", "sandboxed");
        let launch = Launch {
            bin: &bin,
            profile: &dir.path().join("profile"),
            headed: false,
        };
        let chrome = ChromeProcess::spawn_with(&launch, false).unwrap();
        assert!(chrome.sandboxed());
        assert_eq!(starts(dir.path()), "sandboxed\n");
    }

    #[test]
    fn nothing_is_found_where_the_named_one_is_missing() {
        // The variable is read, not set: only what holds without it is looked at.
        if std::env::var_os(CHROME_BIN_VAR).is_none()
            && let Some(found) = find_chrome()
        {
            assert!(found.is_file());
        }
        assert!(usual_places().iter().all(|place| place.is_absolute()));
    }
}
