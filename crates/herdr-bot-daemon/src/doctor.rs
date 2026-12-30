//! `doctor`: one look at everything the bots need, with what to do about
//! what is wrong.
//!
//! A report is a list of checks, each `ok`, `warn` or `fail`, and the worst
//! of them is the report's own status. `fail` means that something the
//! person set up cannot work as it is; `warn` that something is missing or
//! waits which they may not need. A check says what it found in a line
//! (`summary`), more where there is more (`detail`), and what to run or
//! change (`fix`).
//!
//! This file is what a check concludes from what was found, and how a
//! report is shown. The finding is `service::observe`'s, in the daemon or
//! in a command that stands in for it, so the report is the same with and
//! without a daemon, except for the check of the daemon itself. Only
//! [`home`] looks for itself: it is also what there is to say when the
//! home cannot be opened at all ([`unopened`]).
//!
//! Nothing here reads the text of a message or the value of a secret.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::VERSION;
use crate::blobs::size;
use crate::paths::BotHome;

/// So much in files of chats that nothing names is worth a word.
pub const UNREFERENCED_BYTES: u64 = 64 * 1024 * 1024;
/// A message that is still queued after this did not just arrive.
pub const STUCK_QUEUED_MS: u64 = 60 * 60 * 1000;
/// What waits for the person longer than this may have been forgotten.
pub const STUCK_WAITING_MS: u64 = 24 * 60 * 60 * 1000;

/// What is said of Windows wherever a check is about it.
pub const WINDOWS_UNVERIFIED: &str =
    "On Windows this is built but not yet verified on a real Windows machine.";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

impl Status {
    /// As a line of the report begins.
    pub fn tag(self) -> &'static str {
        match self {
            Status::Ok => "[OK]",
            Status::Warn => "[WARN]",
            Status::Fail => "[FAIL]",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    /// Stable, for programs: `daemon`, `home`, `core`, `harnesses`,
    /// `browser`, `vault`, `storage`, `background`, `remote`, `links`, `bots`.
    pub id: String,
    pub name: String,
    pub status: Status,
    pub summary: String,
    pub detail: Option<String>,
    pub fix: Option<String>,
}

impl Check {
    fn new(id: &str, name: &str, status: Status, summary: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            status,
            summary: summary.into(),
            detail: None,
            fix: None,
        }
    }

    pub fn ok(id: &str, name: &str, summary: impl Into<String>) -> Self {
        Self::new(id, name, Status::Ok, summary)
    }

    pub fn warn(id: &str, name: &str, summary: impl Into<String>) -> Self {
        Self::new(id, name, Status::Warn, summary)
    }

    pub fn fail(id: &str, name: &str, summary: impl Into<String>) -> Self {
        Self::new(id, name, Status::Fail, summary)
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        self.detail = Some(detail).filter(|detail| !detail.is_empty());
        self
    }

    pub fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

/// What `doctor.run` answers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// The worst of the checks.
    pub status: Status,
    pub checked_at: String,
    /// Of the program that looked.
    pub version: String,
    pub home: PathBuf,
    pub checks: Vec<Check>,
}

impl Report {
    pub fn new(home: &BotHome, checked_at: String, checks: Vec<Check>) -> Self {
        let worst = checks.iter().map(|check| check.status).max();
        Self {
            status: worst.unwrap_or(Status::Ok),
            checked_at,
            version: VERSION.into(),
            home: home.root().to_owned(),
            checks,
        }
    }

    pub fn check(&self, id: &str) -> Option<&Check> {
        self.checks.iter().find(|check| check.id == id)
    }
}

/// The report in lines, for a terminal.
pub fn render(report: &Report) -> String {
    let mut lines = Vec::new();
    for check in &report.checks {
        lines.push(format!(
            "{} {}: {}",
            check.status.tag(),
            check.name,
            check.summary
        ));
        for line in check.detail.iter().flat_map(|detail| detail.lines()) {
            lines.push(format!("       {line}"));
        }
        if let Some(fix) = &check.fix {
            lines.push(format!("       fix: {fix}"));
        }
    }
    let count = |status| {
        report
            .checks
            .iter()
            .filter(|check| check.status == status)
            .count()
    };
    let (warned, failed) = (count(Status::Warn), count(Status::Fail));
    lines.push(String::new());
    lines.push(match report.status {
        Status::Ok => format!("all {} checks passed", report.checks.len()),
        Status::Warn => format!("{warned} to look at, nothing broken"),
        Status::Fail => format!("{failed} broken, {warned} to look at"),
    });
    lines.join("\n")
}

/// The report when the home could not be opened: what is known without it.
/// `error` is why, in the words of whoever tried.
pub fn unopened(home: &BotHome, checked_at: String, error: &str) -> Report {
    let mut found = self::home(home);
    if found.status == Status::Ok {
        found = Check::fail(HOME.0, HOME.1, "it is there, but could not be opened").detail(error);
    }
    Report::new(home, checked_at, vec![daemon(None), found])
}

/// The report when there is no home yet: nothing was ever set up.
pub fn without_home(home: &BotHome, checked_at: String) -> Report {
    Report::new(home, checked_at, vec![daemon(None), self::home(home)])
}

// The checks

/// A daemon that serves, if one does: its process and how long it has run.
pub struct Daemon {
    pub pid: u32,
    pub uptime_ms: u64,
}

pub fn daemon(serving: Option<Daemon>) -> Check {
    let (id, name) = ("daemon", "Daemon");
    match serving {
        Some(daemon) => Check::ok(
            id,
            name,
            format!(
                "running, version {VERSION}, pid {}, up {}",
                daemon.pid,
                lasting(daemon.uptime_ms)
            ),
        ),
        None => Check::warn(id, name, "not running")
            .detail("Bots answer, routines run and channels are read only while it runs.")
            .fix("nightherd-botd core ensure (and `nightherd-botd autostart on` to have it start at login)"),
    }
}

/// `3d 4h`, `4h 5m`, `5m`, `12s`.
pub fn lasting(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, hours, minutes) = (seconds / 86_400, seconds / 3600 % 24, seconds / 60 % 60);
    match (days, hours, minutes) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, _) => format!("{minutes}m"),
        (0, _, _) => format!("{hours}h {minutes}m"),
        _ => format!("{days}d {hours}h"),
    }
}

const HOME: (&str, &str) = ("home", "Home and permissions");

/// The bot home: there, a folder, the person's alone, and writable. Looks
/// for itself, and leaves nothing behind.
pub fn home(home: &BotHome) -> Check {
    let (id, name) = HOME;
    let root = home.root();
    let found = match fs::metadata(root) {
        Ok(found) => found,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Check::warn(id, name, format!("{} is not there yet", root.display()))
                .detail("It is made with the first bot.")
                .fix("nightherd-botd bot create <id>");
        }
        Err(e) => {
            return Check::fail(id, name, format!("{} cannot be read", root.display()))
                .detail(e.to_string());
        }
    };
    if !found.is_dir() {
        return Check::fail(id, name, format!("{} is not a folder", root.display()))
            .fix("move that file away, or name another home with --home or HERDR_BOT_HOME");
    }
    // What the daemon writes there needs no more than a file that comes and goes.
    let probe = root.join(format!(".doctor-{}.tmp", std::process::id()));
    let written = fs::write(&probe, b"").and_then(|()| fs::remove_file(&probe));
    if let Err(e) = written {
        let _ = fs::remove_file(&probe);
        return Check::fail(id, name, format!("{} cannot be written to", root.display()))
            .detail(e.to_string())
            .fix(format!(
                "make it yours and writable (chmod u+rwx {})",
                root.display()
            ));
    }
    let state = home.state_dir();
    let open = open_to_others(&state);
    if !open.is_empty() {
        let fix = open
            .iter()
            .map(|path| format!("chmod -R go-rwx {}", path.display()));
        return Check::warn(
            id,
            name,
            "others on this machine can read what the daemon keeps",
        )
        .detail(
            open.iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .fix(fix.collect::<Vec<_>>().join("; "));
    }
    let private = if cfg!(unix) {
        "writable, its state is private to you"
    } else {
        "writable"
    };
    Check::ok(id, name, format!("{}: {private}", root.display()))
}

/// The folders of the daemon's own that others can get into: transcripts,
/// timelines and the vault are made for the account alone (`0700`).
#[cfg(unix)]
fn open_to_others(state: &Path) -> Vec<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let folders = [
        state.to_owned(),
        state.join("messages"),
        state.join("timeline"),
        state.join("rooms"),
        state.join("vault"),
    ];
    let open = |path: &PathBuf| {
        fs::symlink_metadata(path).is_ok_and(|found| found.is_dir() && found.mode() & 0o077 != 0)
    };
    folders.into_iter().filter(open).collect()
}

/// Windows keeps a profile's folders from other accounts by itself.
#[cfg(not(unix))]
fn open_to_others(_state: &Path) -> Vec<PathBuf> {
    Vec::new()
}

/// herdr-core: what `core.probe` said, and the bots that need it.
pub fn core(found: Result<(PathBuf, String), String>, terminal_bots: &[String]) -> Check {
    let (id, name) = ("core", "herdr-core");
    match found {
        Ok((hc, version)) => Check::ok(id, name, format!("{version} at {}", hc.display())),
        Err(error) => {
            let fix = "install herdr-core, or name its hc with --hc or HERDR_BOT_HC";
            if terminal_bots.is_empty() {
                Check::warn(id, name, "not reachable")
                    .detail(format!(
                        "{error}\nBots in terminals and `nightherd-botd core ensure` need it; bots in sessions of the daemon do not."
                    ))
                    .fix(fix)
            } else {
                Check::fail(id, name, "not reachable, and bots run in its terminals")
                    .detail(format!(
                        "{error}\nin terminals: {}",
                        terminal_bots.join(", ")
                    ))
                    .fix(fix)
            }
        }
    }
}

/// A harness of the registry, or a program of the person's own that a bot runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    /// The harness's id, or the program's name for a bot's own command.
    pub id: String,
    pub program: String,
    pub found: Option<PathBuf>,
    /// The bots that are run by it.
    pub bots: Vec<String>,
}

/// The harnesses: which are installed, and whether every bot's is.
/// `problems` are the files of the person's own harnesses that cannot be used.
pub fn harnesses(programs: &[Program], problems: &[String]) -> Check {
    let (id, name) = ("harnesses", "Harnesses");
    let installed: Vec<&Program> = programs
        .iter()
        .filter(|program| program.found.is_some())
        .collect();
    let missing: Vec<&Program> = programs
        .iter()
        .filter(|program| program.found.is_none())
        .collect();
    let needed: Vec<&Program> = missing
        .iter()
        .copied()
        .filter(|program| !program.bots.is_empty())
        .collect();
    let line = |program: &&Program| {
        let place = program
            .found
            .as_ref()
            .map_or("not found".to_owned(), |found| found.display().to_string());
        let bots = match program.bots.is_empty() {
            true => String::new(),
            false => format!(" (bots: {})", program.bots.join(", ")),
        };
        format!("{}: {place}{bots}", program.id)
    };
    let mut detail: Vec<String> = installed.iter().chain(&needed).map(line).collect();
    let unused: Vec<&str> = missing
        .iter()
        .filter(|program| program.bots.is_empty())
        .map(|program| program.id.as_str())
        .collect();
    if !unused.is_empty() {
        detail.push(format!("not installed: {}", unused.join(", ")));
    }
    detail.extend(
        problems
            .iter()
            .map(|problem| format!("cannot be used: {problem}")),
    );
    let ids = |programs: &[&Program]| {
        programs
            .iter()
            .map(|program| program.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let check = if !needed.is_empty() {
        let bots: Vec<&str> = needed
            .iter()
            .flat_map(|program| program.bots.iter().map(String::as_str))
            .collect();
        Check::fail(
            id,
            name,
            format!("{} not on the PATH, needed by {}", ids(&needed), bots.join(", ")),
        )
        .fix(format!(
            "install {} so that it is on the PATH of the daemon, or give those bots another harness (nightherd-botd bot update <id> --harness <name>)",
            ids(&needed)
        ))
    } else if installed.is_empty() {
        Check::warn(id, name, "none is installed")
            .fix("install claude, codex or another agent program of `nightherd-botd harness list`")
    } else if !problems.is_empty() {
        Check::warn(
            id,
            name,
            format!(
                "installed: {}; {} of your own cannot be used",
                ids(&installed),
                problems.len()
            ),
        )
        .fix("see `nightherd-botd harness list` for what is wrong with each file")
    } else {
        Check::ok(id, name, format!("installed: {}", ids(&installed)))
    };
    check.detail(detail.join("\n"))
}

/// Where a program is: as it is named if that is a path, else the first on
/// `path` (the value of `PATH`). On Windows also with the usual endings.
pub fn find_program(program: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    let endings: &[&str] = if cfg!(windows) {
        &["", ".exe", ".cmd", ".bat", ".com"]
    } else {
        &[""]
    };
    let runs = |found: &PathBuf| {
        let Ok(file) = fs::metadata(found) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.is_file() && file.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            file.is_file()
        }
    };
    let with_endings = |base: PathBuf| {
        endings.iter().map(move |ending| {
            let mut name = base.clone().into_os_string();
            name.push(ending);
            PathBuf::from(name)
        })
    };
    if program.is_empty() {
        return None;
    }
    if Path::new(program).components().count() > 1 {
        return with_endings(PathBuf::from(program)).find(runs);
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| with_endings(dir.join(program)))
        .find(runs)
}

/// The bots' browser: a Chrome to run, and how many run now.
pub fn browser(chrome: Option<PathBuf>, active: usize) -> Check {
    let (id, name) = ("browser", "Browser");
    match chrome {
        Some(chrome) => Check::ok(id, name, format!("{}, {active} open now", chrome.display())),
        None => Check::warn(id, name, "no Chrome or Chromium found")
            .detail("Bots cannot open pages, and nothing else is affected.")
            .fix("install Google Chrome or Chromium, or name one with NIGHTHERD_CHROME_BIN"),
    }
}

/// The vault: where the secrets are, and whether they can be listed.
/// `backend` is none while nothing was ever kept: it is decided at the first use.
pub fn vault(backend: Option<&str>, names: Result<usize, String>) -> Check {
    let (id, name) = ("vault", "Vault");
    let place = match backend {
        None => {
            return Check::ok(
                id,
                name,
                "not used yet; where secrets go is decided when the first is kept",
            );
        }
        Some("file") => "an encrypted file in the home".to_owned(),
        Some("keychain") => "the macOS keychain".to_owned(),
        Some("secret-service") => "the system's Secret Service".to_owned(),
        Some("credential-manager") => {
            format!("the Windows Credential Manager. {WINDOWS_UNVERIFIED}")
        }
        Some(other) => other.to_owned(),
    };
    match names {
        Ok(count) => Check::ok(id, name, format!("{count} secrets in {place}")),
        Err(error) => Check::fail(id, name, format!("cannot be read ({place})"))
            .detail(error)
            .fix("see `nightherd-botd vault list`; a vault file that was changed or lost its key has to be removed and its secrets stored again"),
    }
}

/// What the daemon keeps on the disk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Storage {
    /// Logs of bots, timelines and transcripts of rooms.
    pub log_bytes: u64,
    pub blob_bytes: u64,
    /// Profiles, downloads and histories of the bots' browsers.
    pub browser_bytes: u64,
    /// Logs over what compaction lets them grow to: which, and how long.
    pub long_logs: Vec<(String, u64)>,
    /// Files of chats that nothing names: how many and how much, or why
    /// that could not be found out.
    pub unreferenced: Result<(u64, u64), String>,
}

pub fn storage(found: &Storage) -> Check {
    let (id, name) = ("storage", "Storage");
    let summary = format!(
        "logs {}, files of chats {}, browser profiles {}",
        size(found.log_bytes),
        size(found.blob_bytes),
        size(found.browser_bytes)
    );
    let mut detail = Vec::new();
    for (log, bytes) in &found.long_logs {
        detail.push(format!("{log} is {} and due for compaction", size(*bytes)));
    }
    let large = match &found.unreferenced {
        Ok((files, bytes)) if *bytes >= UNREFERENCED_BYTES => {
            detail.push(format!(
                "{files} files of chats ({}) that nothing names any more",
                size(*bytes)
            ));
            true
        }
        Ok((files, bytes)) => {
            if *files > 0 {
                detail.push(format!(
                    "{files} files of chats ({}) that nothing names any more; the daemon removes them by itself",
                    size(*bytes)
                ));
            }
            false
        }
        Err(error) => {
            detail.push(format!(
                "which files of chats are still named could not be found out: {error}"
            ));
            false
        }
    };
    let check = if found.long_logs.is_empty() && !large {
        Check::ok(id, name, summary)
    } else {
        Check::warn(id, name, summary).fix(
            "nightherd-botd compact (the daemon does it by itself every few hours while it runs)",
        )
    };
    check.detail(detail.join("\n"))
}

/// Starting at login and staying awake.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Background {
    pub autostart_supported: bool,
    pub autostart_enabled: bool,
    pub awake_supported: bool,
    /// `off`, `working` or `always`.
    pub keep_awake: String,
    /// The daemon tried to keep the machine awake and could not.
    pub awake_failed: bool,
    /// Whether this is Windows, said and not asked for the tests' sake.
    pub windows: bool,
}

pub fn background(found: &Background) -> Check {
    let (id, name) = ("background", "Autostart and keep-awake");
    let autostart = match (found.autostart_supported, found.autostart_enabled) {
        (false, _) => "autostart not built for this system",
        (_, true) => "autostart on",
        (_, false) => "autostart off",
    };
    let awake = match (found.awake_supported, found.keep_awake.as_str()) {
        (false, _) => "keep-awake not built for this system".to_owned(),
        (_, "off") => "keep-awake off".to_owned(),
        (_, how) => format!("keep-awake {how}"),
    };
    let summary = format!("{autostart}, {awake}");
    let mut detail = Vec::new();
    if found.windows {
        detail.push(WINDOWS_UNVERIFIED.to_owned());
    }
    let check = if found.awake_failed {
        detail.push("The machine could not be kept awake when the daemon last tried.".into());
        Check::warn(id, name, summary).fix(
            "see the daemon's output for why, or turn it off: nightherd-botd settings set keep-awake off",
        )
    } else if found.autostart_supported && !found.autostart_enabled {
        detail.push(
            "After a restart of the machine the daemon runs only once the app is opened.".into(),
        );
        Check::ok(id, name, summary).fix("nightherd-botd autostart on")
    } else {
        Check::ok(id, name, summary)
    };
    check.detail(detail.join("\n"))
}

/// The gateway for the person's other devices.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remote {
    pub enabled: bool,
    /// It listens now.
    pub running: bool,
    /// A daemon serves: only then can it listen at all.
    pub served: bool,
    pub bind: String,
    pub port: u16,
    pub tailscale_ip: Option<String>,
    pub devices: usize,
}

pub fn remote(found: &Remote) -> Check {
    let (id, name) = ("remote", "Remote gateway");
    let tailnet = match &found.tailscale_ip {
        Some(ip) => format!("tailnet address {ip}"),
        None => "no tailnet address (Tailscale is not up)".to_owned(),
    };
    let devices = format!("{} paired devices", found.devices);
    if !found.enabled {
        return Check::ok(id, name, format!("off, {devices}")).detail(format!(
            "{tailnet}\nturn it on with: nightherd-botd remote on"
        ));
    }
    let at = format!("{}:{}", found.bind, found.port);
    let over_tailnet = found.bind.starts_with("100.");
    if found.served && !found.running {
        return Check::fail(id, name, format!("on, but not listening at {at}"))
            .detail(tailnet)
            .fix("nightherd-botd remote on --bind <an address this machine has now>, or `nightherd-botd remote off`");
    }
    if over_tailnet && found.tailscale_ip.is_none() {
        return Check::warn(id, name, format!("on at {at}, but Tailscale is not up"))
            .detail(devices)
            .fix("start Tailscale (tailscale up), or bind another private address: nightherd-botd remote on --bind <ip>");
    }
    let listens = match found.running {
        true => "listening",
        false => "listens once the daemon runs",
    };
    Check::ok(id, name, format!("on at {at}, {listens}, {devices}")).detail(tailnet)
}

/// Messengers and connected apps.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Links {
    pub channels: usize,
    pub channels_connected: usize,
    /// A connection that is refused or keeps failing: its id and why.
    pub channel_errors: Vec<(String, String)>,
    pub connectors: usize,
    pub connectors_connected: usize,
    /// Apps whose sign-in ran out.
    pub needs_signin: Vec<String>,
    /// An app that could not be reached, or whose files cannot be used: its id and why.
    pub connector_errors: Vec<(String, String)>,
    /// A daemon serves: only then is a messenger connected at all.
    pub served: bool,
}

pub fn links(found: &Links) -> Check {
    let (id, name) = ("links", "Channels and connectors");
    let channels = match found.served {
        true => format!(
            "{} of {} channels connected",
            found.channels_connected, found.channels
        ),
        false => format!(
            "{} channels (connected while the daemon runs)",
            found.channels
        ),
    };
    let summary = format!(
        "{channels}, {} of {} connectors connected",
        found.connectors_connected, found.connectors
    );
    let mut detail = Vec::new();
    let mut fixes = Vec::new();
    for (channel, error) in &found.channel_errors {
        detail.push(format!("channel {channel}: {error}"));
    }
    if !found.channel_errors.is_empty() {
        fixes.push("nightherd-botd channel list, then connect again with a token that works: nightherd-botd channel connect <messenger> <id>");
    }
    for app in &found.needs_signin {
        detail.push(format!("connector {app}: its sign-in ran out"));
    }
    if !found.needs_signin.is_empty() {
        fixes.push("sign in again: nightherd-botd connector signin <id>, or the Connectors page of the app");
    }
    for (app, error) in &found.connector_errors {
        detail.push(format!("connector {app}: {error}"));
    }
    if !found.connector_errors.is_empty() {
        fixes.push("nightherd-botd connector show <id>, then `nightherd-botd connector connect <id>` once what it needs is there");
    }
    let check = match detail.is_empty() {
        true => Check::ok(id, name, summary),
        false => Check::warn(id, name, summary).fix(fixes.join("; ")),
    };
    check.detail(detail.join("\n"))
}

/// The bots themselves.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bots {
    pub count: usize,
    /// A `bot.json` that cannot be read: the bot and why.
    pub invalid: Vec<(String, String)>,
    /// A folder to work in that is not there: the bot and the folder.
    pub missing_cwd: Vec<(String, PathBuf)>,
    /// Messages that were given up: the bot and how many.
    pub failed: Vec<(String, usize)>,
    /// Messages queued for longer than [`STUCK_QUEUED_MS`]: the bot and how many.
    pub stuck: Vec<(String, usize)>,
    /// What waits for the person for longer than [`STUCK_WAITING_MS`]:
    /// the kind (`approval`, `choice`, `draft`...) and how many.
    pub waiting: Vec<(String, usize)>,
}

pub fn bots(found: &Bots) -> Check {
    let (id, name) = ("bots", "Bots");
    let mut detail = Vec::new();
    let mut fixes = Vec::new();
    for (bot, error) in &found.invalid {
        detail.push(format!("{bot}: its bot.json cannot be used: {error}"));
    }
    if !found.invalid.is_empty() {
        fixes.push("correct that bot.json, or make the bot anew".to_owned());
    }
    for (bot, cwd) in &found.missing_cwd {
        detail.push(format!(
            "{bot}: the folder it works in is gone: {}",
            cwd.display()
        ));
    }
    if !found.missing_cwd.is_empty() {
        fixes.push(
            "nightherd-botd bot update <id> --cwd <folder> (an empty --cwd: its own folder)"
                .to_owned(),
        );
    }
    let broken = !detail.is_empty();
    for (bot, count) in &found.failed {
        detail.push(format!("{bot}: {count} messages were given up"));
    }
    for (bot, count) in &found.stuck {
        detail.push(format!(
            "{bot}: {count} messages queued for more than an hour"
        ));
    }
    if !found.failed.is_empty() || !found.stuck.is_empty() {
        fixes.push("nightherd-botd queue list --bot <id> says why; `nightherd-botd queue flush` tries again now".to_owned());
    }
    for (kind, count) in &found.waiting {
        detail.push(format!(
            "{count} of kind {kind} wait for you for more than a day"
        ));
    }
    if !found.waiting.is_empty() {
        fixes.push("nightherd-botd overview lists what waits for you".to_owned());
    }
    let summary = match found.count {
        0 => "none yet".to_owned(),
        1 => "1 bot".to_owned(),
        count => format!("{count} bots"),
    };
    let check = if broken {
        Check::fail(id, name, format!("{summary}, some cannot run"))
    } else if !detail.is_empty() {
        Check::warn(id, name, format!("{summary}, something is stuck or waits"))
    } else if found.count == 0 {
        return Check::ok(id, name, summary).fix("nightherd-botd bot create <id>");
    } else {
        return Check::ok(id, name, summary);
    };
    check.detail(detail.join("\n")).fix(fixes.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(root: &Path) -> BotHome {
        BotHome::at(root).unwrap()
    }

    #[test]
    fn a_report_is_as_bad_as_its_worst_check() {
        let tmp = tempfile::tempdir().unwrap();
        let home = at(tmp.path());
        let report = |checks| Report::new(&home, "2026-12-22T00:00:00.000Z".into(), checks);
        assert_eq!(report(vec![]).status, Status::Ok);
        let ok = Check::ok("a", "A", "fine");
        let warn = Check::warn("b", "B", "hm").fix("do this");
        let fail = Check::fail("c", "C", "broken").detail("line one\nline two");
        assert_eq!(report(vec![ok.clone()]).status, Status::Ok);
        assert_eq!(report(vec![ok.clone(), warn.clone()]).status, Status::Warn);
        let all = report(vec![fail, ok, warn]);
        assert_eq!(all.status, Status::Fail);
        assert_eq!(all.check("b").unwrap().fix.as_deref(), Some("do this"));
        assert!(all.check("z").is_none());

        let shown = render(&all);
        let lines: Vec<&str> = shown.lines().collect();
        assert_eq!(
            lines,
            [
                "[FAIL] C: broken",
                "       line one",
                "       line two",
                "[OK] A: fine",
                "[WARN] B: hm",
                "       fix: do this",
                "",
                "1 broken, 1 to look at",
            ]
        );
        // As programs read it.
        let json = serde_json::to_value(&all).unwrap();
        assert_eq!(json["status"], "fail");
        assert_eq!(json["checks"][1]["status"], "ok");
        assert_eq!(json["checks"][1]["detail"], serde_json::Value::Null);
        assert_eq!(json["checks"][2]["fix"], "do this");
        assert_eq!(serde_json::from_value::<Report>(json).unwrap(), all);
    }

    #[test]
    fn the_daemon_runs_or_says_how_to_start_it() {
        let runs = daemon(Some(Daemon {
            pid: 42,
            uptime_ms: 3 * 3_600_000 + 5 * 60_000,
        }));
        assert_eq!(runs.status, Status::Ok);
        assert!(runs.summary.contains("pid 42") && runs.summary.contains("up 3h 5m"));
        assert!(runs.summary.contains(VERSION));
        let not = daemon(None);
        assert_eq!(
            (not.status, not.summary.as_str()),
            (Status::Warn, "not running")
        );
        assert!(not.fix.unwrap().contains("nightherd-botd core ensure"));
        assert_eq!(
            [0, 12_000, 60_000, 3_600_000, 90_000_000].map(lasting),
            ["0s", "12s", "1m", "1h 0m", "1d 1h"]
        );
    }

    #[test]
    fn the_home_is_there_private_and_writable() {
        let tmp = tempfile::tempdir().unwrap();
        // Not there yet: nothing is made by looking.
        let nowhere = at(&tmp.path().join("bots"));
        let found = home(&nowhere);
        assert_eq!(found.status, Status::Warn, "{found:?}");
        assert!(!nowhere.root().exists());
        let report = without_home(&nowhere, "now".into());
        assert_eq!(report.status, Status::Warn);
        assert_eq!(
            report
                .checks
                .iter()
                .map(|check| check.id.as_str())
                .collect::<Vec<_>>(),
            ["daemon", "home"]
        );

        // A file where the home should be.
        let file = tmp.path().join("file");
        fs::write(&file, "").unwrap();
        assert_eq!(home(&at(&file)).status, Status::Fail);

        let there = at(tmp.path());
        crate::store::create_private_dir(&there.state_dir().join("messages")).unwrap();
        let found = home(&there);
        assert_eq!(found.status, Status::Ok, "{found:?}");
        // The file it tried to write is gone again.
        let left: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert!(
            left.iter()
                .all(|name| !name.to_string_lossy().contains("doctor")),
            "{left:?}"
        );

        // It is there and fine, and still could not be opened.
        let report = unopened(&there, "now".into(), "another nightherd-botd is using it");
        let found = report.check("home").unwrap();
        assert_eq!(found.status, Status::Fail);
        assert!(
            found
                .detail
                .as_ref()
                .unwrap()
                .contains("another nightherd-botd")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_home_that_others_can_read_or_that_cannot_be_written_is_told() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let there = at(tmp.path());
        let messages = there.state_dir().join("messages");
        crate::store::create_private_dir(&messages).unwrap();
        fs::set_permissions(&messages, fs::Permissions::from_mode(0o755)).unwrap();
        let found = home(&there);
        assert_eq!(found.status, Status::Warn, "{found:?}");
        assert!(
            found.detail.as_ref().unwrap().ends_with("messages"),
            "{found:?}"
        );
        assert!(
            found.fix.as_ref().unwrap().starts_with("chmod -R go-rwx "),
            "{found:?}"
        );
        fs::set_permissions(&messages, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(home(&there).status, Status::Ok);

        // Root writes anywhere: nothing to see then.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o500)).unwrap();
        let found = home(&there);
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(found.status, Status::Fail, "{found:?}");
        assert!(found.summary.contains("cannot be written"), "{found:?}");
    }

    #[test]
    fn core_matters_as_much_as_bots_need_it() {
        let found = core(Ok(("/usr/bin/hc".into(), "hc 1.2.3".into())), &[]);
        assert_eq!(found.status, Status::Ok);
        assert_eq!(found.summary, "hc 1.2.3 at /usr/bin/hc");
        let none = core(Err("no hc".into()), &[]);
        assert_eq!(none.status, Status::Warn);
        let needed = core(Err("no hc".into()), &["ada".into(), "bob".into()]);
        assert_eq!(needed.status, Status::Fail);
        assert!(needed.detail.unwrap().contains("in terminals: ada, bob"));
        assert!(needed.fix.unwrap().contains("HERDR_BOT_HC"));
    }

    fn program(id: &str, found: bool, bots: &[&str]) -> Program {
        Program {
            id: id.into(),
            program: id.into(),
            found: found.then(|| PathBuf::from(format!("/usr/bin/{id}"))),
            bots: bots.iter().map(|bot| bot.to_string()).collect(),
        }
    }

    #[test]
    fn harnesses_are_listed_with_the_bots_that_use_them() {
        let all = [
            program("claude", true, &["ada"]),
            program("codex", true, &[]),
            program("opencode", false, &[]),
            program("grok", false, &[]),
        ];
        let found = harnesses(&all, &[]);
        assert_eq!(found.status, Status::Ok, "{found:?}");
        assert_eq!(found.summary, "installed: claude, codex");
        assert_eq!(
            found.detail.as_deref(),
            Some(
                "claude: /usr/bin/claude (bots: ada)\ncodex: /usr/bin/codex\nnot installed: opencode, grok"
            )
        );

        // A bot whose program is not there cannot run.
        let all = [
            program("claude", true, &[]),
            program("grok", false, &["bob", "cy"]),
        ];
        let found = harnesses(&all, &[]);
        assert_eq!(found.status, Status::Fail, "{found:?}");
        assert_eq!(found.summary, "grok not on the PATH, needed by bob, cy");
        assert!(
            found
                .detail
                .as_ref()
                .unwrap()
                .contains("grok: not found (bots: bob, cy)")
        );
        assert!(found.fix.as_ref().unwrap().contains("install grok"));

        let none = harnesses(&[program("claude", false, &[])], &[]);
        assert_eq!(
            (none.status, none.summary.as_str()),
            (Status::Warn, "none is installed")
        );
        let own = harnesses(&[program("claude", true, &[])], &["mine: not JSON".into()]);
        assert_eq!(own.status, Status::Warn);
        assert!(
            own.detail
                .unwrap()
                .contains("cannot be used: mine: not JSON")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_program_is_found_on_the_path_when_it_can_be_run() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let (first, second) = (tmp.path().join("first"), tmp.path().join("second"));
        for dir in [&first, &second] {
            fs::create_dir_all(dir).unwrap();
        }
        let tool = second.join("tool");
        fs::write(&tool, "#!/bin/sh\n").unwrap();
        fs::write(first.join("tool"), "not a program").unwrap();
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(first.join("folder")).unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(find_program("tool", Some(&path)), Some(tool.clone()));
        assert_eq!(find_program("other", Some(&path)), None);
        assert_eq!(find_program("folder", Some(&path)), None);
        assert_eq!(find_program("tool", None), None);
        assert_eq!(find_program("", Some(&path)), None);
        // A path is taken as it is, whatever the PATH.
        assert_eq!(find_program(tool.to_str().unwrap(), None), Some(tool));
        let missing = second.join("nothing");
        assert_eq!(find_program(missing.to_str().unwrap(), Some(&path)), None);
    }

    #[test]
    fn the_browser_and_the_vault_say_what_there_is() {
        let found = browser(Some("/usr/bin/chromium".into()), 2);
        assert_eq!(
            (found.status, found.summary.as_str()),
            (Status::Ok, "/usr/bin/chromium, 2 open now")
        );
        let none = browser(None, 0);
        assert_eq!(none.status, Status::Warn);
        assert!(none.fix.unwrap().contains("NIGHTHERD_CHROME_BIN"));

        assert_eq!(vault(None, Ok(0)).status, Status::Ok);
        let file = vault(Some("file"), Ok(3));
        assert_eq!(
            (file.status, file.summary.as_str()),
            (Status::Ok, "3 secrets in an encrypted file in the home")
        );
        assert!(
            vault(Some("keychain"), Ok(1))
                .summary
                .contains("macOS keychain")
        );
        assert!(
            vault(Some("credential-manager"), Ok(1))
                .summary
                .contains("not yet verified")
        );
        let broken = vault(Some("file"), Err("it was changed, or its key was".into()));
        assert_eq!(broken.status, Status::Fail);
        assert_eq!(
            broken.detail.as_deref(),
            Some("it was changed, or its key was")
        );
    }

    #[test]
    fn storage_warns_of_long_logs_and_of_files_that_nothing_names() {
        let fine = Storage {
            log_bytes: 2048,
            blob_bytes: 3 * 1024 * 1024,
            browser_bytes: 0,
            long_logs: Vec::new(),
            unreferenced: Ok((0, 0)),
        };
        let found = storage(&fine);
        assert_eq!(found.status, Status::Ok, "{found:?}");
        assert!(
            found.summary.starts_with("logs ") && found.fix.is_none() && found.detail.is_none(),
            "{found:?}"
        );

        // A few that the daemon will remove are nothing to do anything about.
        let few = Storage {
            unreferenced: Ok((2, 4096)),
            ..fine.clone()
        };
        let found = storage(&few);
        assert_eq!(found.status, Status::Ok);
        assert!(found.detail.unwrap().contains("2 files of chats"));

        let long = Storage {
            long_logs: vec![("messages/ada.jsonl".into(), 5 * 1024 * 1024)],
            ..fine.clone()
        };
        let found = storage(&long);
        assert_eq!(found.status, Status::Warn);
        assert!(
            found
                .detail
                .as_ref()
                .unwrap()
                .contains("messages/ada.jsonl is "),
            "{found:?}"
        );
        assert!(
            found
                .fix
                .as_ref()
                .unwrap()
                .starts_with("nightherd-botd compact"),
            "{found:?}"
        );

        let large = Storage {
            unreferenced: Ok((900, UNREFERENCED_BYTES)),
            ..fine.clone()
        };
        let found = storage(&large);
        assert_eq!(found.status, Status::Warn);
        assert!(found.fix.unwrap().starts_with("nightherd-botd compact"));

        let unknown = Storage {
            unreferenced: Err("permission denied".into()),
            ..fine
        };
        let found = storage(&unknown);
        assert_eq!(found.status, Status::Ok);
        assert!(found.detail.unwrap().contains("permission denied"));
    }

    #[test]
    fn the_background_says_what_is_on_and_that_windows_is_unverified() {
        let on = Background {
            autostart_supported: true,
            autostart_enabled: true,
            awake_supported: true,
            keep_awake: "working".into(),
            awake_failed: false,
            windows: false,
        };
        let found = background(&on);
        assert_eq!(
            (found.status, found.summary.as_str()),
            (Status::Ok, "autostart on, keep-awake working")
        );
        assert!(found.detail.is_none() && found.fix.is_none());

        let off = Background {
            autostart_enabled: false,
            keep_awake: "off".into(),
            ..on.clone()
        };
        let found = background(&off);
        assert_eq!(
            (found.status, found.summary.as_str()),
            (Status::Ok, "autostart off, keep-awake off")
        );
        assert_eq!(found.fix.as_deref(), Some("nightherd-botd autostart on"));

        let windows = background(&Background {
            windows: true,
            ..on.clone()
        });
        assert_eq!(windows.status, Status::Ok);
        assert_eq!(windows.detail.as_deref(), Some(WINDOWS_UNVERIFIED));

        let failed = background(&Background {
            awake_failed: true,
            ..on.clone()
        });
        assert_eq!(failed.status, Status::Warn);
        let none = background(&Background {
            autostart_supported: false,
            awake_supported: false,
            ..on
        });
        assert_eq!(
            none.summary,
            "autostart not built for this system, keep-awake not built for this system"
        );
    }

    #[test]
    fn the_gateway_is_off_listening_or_broken() {
        let off = Remote {
            bind: "127.0.0.1".into(),
            port: 7420,
            ..Remote::default()
        };
        let found = remote(&off);
        assert_eq!(
            (found.status, found.summary.as_str()),
            (Status::Ok, "off, 0 paired devices")
        );
        assert!(found.detail.unwrap().contains("no tailnet address"));

        let on = Remote {
            enabled: true,
            running: true,
            served: true,
            devices: 2,
            tailscale_ip: Some("100.64.0.7".into()),
            ..off.clone()
        };
        let found = remote(&on);
        assert_eq!(found.status, Status::Ok);
        assert_eq!(
            found.summary,
            "on at 127.0.0.1:7420, listening, 2 paired devices"
        );
        assert_eq!(found.detail.as_deref(), Some("tailnet address 100.64.0.7"));

        // Without a daemon nothing listens, and nothing is wrong with that.
        let waits = remote(&Remote {
            running: false,
            served: false,
            ..on.clone()
        });
        assert_eq!(waits.status, Status::Ok);
        assert!(waits.summary.contains("listens once the daemon runs"));

        let dead = remote(&Remote {
            running: false,
            ..on.clone()
        });
        assert_eq!(dead.status, Status::Fail);
        assert!(
            dead.fix
                .unwrap()
                .contains("nightherd-botd remote on --bind")
        );

        let down = remote(&Remote {
            bind: "100.64.0.7".into(),
            tailscale_ip: None,
            ..on
        });
        assert_eq!(down.status, Status::Warn);
        assert!(down.summary.contains("Tailscale is not up"));
    }

    #[test]
    fn links_warn_of_errors_and_of_sign_ins_that_ran_out() {
        let fine = Links {
            channels: 2,
            channels_connected: 2,
            connectors: 3,
            connectors_connected: 1,
            served: true,
            ..Links::default()
        };
        let found = links(&fine);
        assert_eq!(found.status, Status::Ok);
        assert_eq!(
            found.summary,
            "2 of 2 channels connected, 1 of 3 connectors connected"
        );
        let offline = links(&Links {
            served: false,
            channels_connected: 0,
            ..fine.clone()
        });
        assert_eq!(offline.status, Status::Ok);
        assert!(
            offline
                .summary
                .starts_with("2 channels (connected while the daemon runs)")
        );

        let broken = Links {
            channel_errors: vec![("slack".into(), "invalid_auth".into())],
            needs_signin: vec!["gmail".into()],
            connector_errors: vec![("notion".into(), "401".into())],
            ..fine
        };
        let found = links(&broken);
        assert_eq!(found.status, Status::Warn);
        assert_eq!(
            found.detail.as_deref(),
            Some(
                "channel slack: invalid_auth\nconnector gmail: its sign-in ran out\nconnector notion: 401"
            )
        );
        let fix = found.fix.unwrap();
        assert!(
            fix.contains("channel connect")
                && fix.contains("connector signin")
                && fix.contains("connector connect"),
            "{fix}"
        );
    }

    #[test]
    fn bots_fail_when_they_cannot_run_and_warn_when_something_is_stuck() {
        let none = bots(&Bots::default());
        assert_eq!(
            (none.status, none.summary.as_str()),
            (Status::Ok, "none yet")
        );
        let fine = Bots {
            count: 3,
            ..Bots::default()
        };
        let found = bots(&fine);
        assert_eq!(
            (found.status, found.summary.as_str(), found.fix),
            (Status::Ok, "3 bots", None)
        );

        let stuck = Bots {
            failed: vec![("ada".into(), 2)],
            stuck: vec![("bob".into(), 1)],
            waiting: vec![("approval".into(), 4)],
            ..fine.clone()
        };
        let found = bots(&stuck);
        assert_eq!(found.status, Status::Warn);
        assert_eq!(
            found.detail.as_deref(),
            Some(
                "ada: 2 messages were given up\nbob: 1 messages queued for more than an hour\n4 of kind approval wait for you for more than a day"
            )
        );
        let fix = found.fix.unwrap();
        assert!(
            fix.contains("queue list") && fix.contains("overview"),
            "{fix}"
        );

        let broken = Bots {
            invalid: vec![("cy".into(), "expected value at line 1".into())],
            missing_cwd: vec![("ada".into(), "/gone/project".into())],
            ..stuck
        };
        let found = bots(&broken);
        assert_eq!(found.status, Status::Fail);
        let detail = found.detail.unwrap();
        assert!(
            detail.contains("cy: its bot.json cannot be used") && detail.contains("/gone/project"),
            "{detail}"
        );
        assert!(found.fix.unwrap().contains("--cwd"));
    }
}
