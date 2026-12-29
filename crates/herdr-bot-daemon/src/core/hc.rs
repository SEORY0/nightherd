//! herdr-core through its `hc` command line. Everything that knows hc's
//! arguments, JSON and error kinds is in this file.
//!
//! | Call | Command |
//! | --- | --- |
//! | probe | `hc --version`, `hc server status --json` |
//! | find | `hc ls --json --label <key>=<value>` |
//! | get | `hc get --json <terminal>` |
//! | start | `hc run --json --bg [--keep] --no-parent --no-notify --cwd <dir> --label ... -- <argv>`, |
//! | | or with `--parent <terminal> [--outlive-parent]` |
//! | send | `hc send --json [--if idle] -- <terminal> <text>` |
//! | kill | `hc kill --json <terminal>` |
//! | read | `hc read --json --lines <n> <terminal>` |
//! | keys | `hc keys --json <terminal> <key>...` |
//! | interrupt | `hc interrupt --json --timeout <s> <terminal>` |
//! | wait | `hc wait --json [--output <text>] --timeout <s> <terminal>` |
//! | put | `hc put --json <terminal> <file>` |
//! | processes | `hc ls --json`, or the first line of `hc events --json` |
//! | watch | `hc events --json` |
//!
//! The app supports cores down to 0.1.11. One that lacks a command answers
//! with an error that is no JSON, which is a plain failure here: whoever asked
//! does without.

use serde_json::Value;
use std::env;
use std::ffi::{OsStr, OsString};
use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use super::{
    CoreClient, CoreError, CoreEvent, CoreInfo, Interrupted, Launch, Report, Screen, Seen, Status, Terminal, TerminalRecord, Waited,
    is_bare_shell,
};
use crate::process::{self, Output};

/// Long enough for hc to start a stopped core.
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// hc holds a send for up to 60 s while a person has an unsent draft.
const SEND_TIMEOUT: Duration = Duration::from_secs(100);

/// Finds hc when first needed, so installing it later works without a restart.
pub struct HcCli {
    configured: Option<PathBuf>,
    found: Mutex<Option<CoreInfo>>,
}

impl HcCli {
    /// `configured` is used alone when given; otherwise hc is looked for on
    /// PATH and in the usual install places, like the desktop app does.
    pub fn new(configured: Option<PathBuf>) -> Self {
        Self {
            configured,
            found: Mutex::new(None),
        }
    }

    /// Uses `$HERDR_BOT_HC` when set.
    pub fn from_env() -> Self {
        let configured = env::var_os("HERDR_BOT_HC").filter(|v| !v.is_empty());
        Self::new(configured.map(PathBuf::from))
    }

    pub fn locate(&self) -> Result<CoreInfo, CoreError> {
        let mut found = self.found.lock().unwrap();
        if let Some(info) = found.as_ref().filter(|info| info.hc.is_file()) {
            return Ok(info.clone());
        }
        let candidates = match &self.configured {
            Some(path) => vec![path.clone()],
            None => candidates(),
        };
        *found = candidates.into_iter().find_map(|hc| {
            // Some window managers ship an unrelated `hc`.
            let out = run(&hc, &["--version".into()], CALL_TIMEOUT).ok()?;
            let version = out.stdout.trim().to_owned();
            (out.success && version.starts_with("hc ")).then_some(CoreInfo { hc, version })
        });
        found.clone().ok_or_else(|| {
            CoreError::Unavailable(match &self.configured {
                Some(path) => format!("{} is not herdr-core", path.display()),
                None => "herdr-core (hc) is not installed; set HERDR_BOT_HC if it is".into(),
            })
        })
    }

    fn call(&self, args: Vec<OsString>, timeout: Duration) -> Result<Value, CoreError> {
        let hc = self.locate()?.hc;
        match run(&hc, &args, timeout) {
            Ok(out) if out.success => serde_json::from_str(&out.stdout)
                .map_err(|e| CoreError::Failed(format!("hc answered something unexpected: {e}"))),
            Ok(out) => Err(refusal(&out.stderr)),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                Err(CoreError::Failed("hc did not answer in time".into()))
            }
            Err(e) => Err(CoreError::Unavailable(format!("cannot run hc: {e}"))),
        }
    }
}

impl HcCli {
    /// All terminals as `hc events --json` shows them when it begins: its first line.
    fn snapshot(&self) -> Result<Value, CoreError> {
        let hc = self.locate()?.hc;
        let unavailable = |e: io::Error| CoreError::Unavailable(format!("cannot run hc: {e}"));
        let mut command = command(&hc, &["events".into(), "--json".into()]);
        process::hide_console(&mut command);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(unavailable)?;
        let mut lines = BufReader::new(child.stdout.take().expect("it is piped")).lines();
        // On a thread, so that an hc that says nothing is ended instead of waited for.
        let (sender, first) = std::sync::mpsc::channel();
        std::thread::spawn(move || drop(sender.send(lines.next())));
        let line = first.recv_timeout(CALL_TIMEOUT);
        let _ = child.kill();
        let _ = child.wait();
        let line = line.ok().flatten().and_then(Result::ok);
        let line = line.ok_or_else(|| CoreError::Failed("hc events said nothing".into()))?;
        serde_json::from_str(&line).map_err(|e| CoreError::Failed(format!("hc answered something unexpected: {e}")))
    }
}

impl CoreClient for HcCli {
    fn probe(&self) -> Result<CoreInfo, CoreError> {
        let info = self.locate()?;
        self.call(
            ["server", "status", "--json"].map(OsString::from).into(),
            CALL_TIMEOUT,
        )?;
        Ok(info)
    }

    fn find(&self, label: &str, value: &str) -> Result<Option<Terminal>, CoreError> {
        let args = ["ls", "--json", "--label", &format!("{label}={value}")];
        let list = self.call(args.map(OsString::from).into(), CALL_TIMEOUT)?;
        Ok(first_terminal(&list))
    }

    fn get(&self, address: &str) -> Result<Option<TerminalRecord>, CoreError> {
        let args = ["get", "--json", address].map(OsString::from);
        match self.call(args.into(), CALL_TIMEOUT) {
            Ok(terminal) => Ok(Some(record(&terminal))),
            // The kind that `not_found` has here.
            Err(CoreError::NotReady(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn start(&self, launch: &Launch) -> Result<String, CoreError> {
        let started = self.call(run_args(launch), CALL_TIMEOUT)?;
        let address = started["address"].as_str().map(str::to_owned);
        address.ok_or_else(|| CoreError::Failed("hc run gave no address".into()))
    }

    fn send(&self, terminal: &Terminal, text: &str) -> Result<(), CoreError> {
        self.call(send_args(terminal, text), SEND_TIMEOUT).map(drop)
    }

    fn kill(&self, address: &str) -> Result<(), CoreError> {
        let args = ["kill", "--json", address].map(OsString::from);
        self.call(args.into(), CALL_TIMEOUT).map(drop)
    }

    fn processes(&self) -> Result<Vec<super::Process>, CoreError> {
        let list = self.call(["ls", "--json"].map(OsString::from).into(), CALL_TIMEOUT)?;
        let known = processes(&list);
        if !known.is_empty() || list["terminals"].as_array().is_none_or(Vec::is_empty) {
            return Ok(known);
        }
        // The list of 0.1.23 has neither processes nor labels. What `events`
        // begins with has both, for all terminals at once.
        Ok(processes(&self.snapshot()?))
    }

    fn read(&self, address: &str, lines: usize) -> Result<Screen, CoreError> {
        let lines = lines.to_string();
        let args = ["read", "--json", "--lines", &lines, address].map(OsString::from);
        let read = self.call(args.into(), CALL_TIMEOUT)?;
        let text = read["text"].as_str().map(str::to_owned);
        let text = text.ok_or_else(|| CoreError::Failed("hc read gave no text".into()))?;
        Ok(Screen { text, complete: read["complete"] != false })
    }

    fn keys(&self, address: &str, keys: &[String]) -> Result<(), CoreError> {
        let mut args: Vec<OsString> = ["keys", "--json", "--", address].map(OsString::from).into();
        args.extend(keys.iter().map(OsString::from));
        self.call(args, CALL_TIMEOUT).map(drop)
    }

    fn interrupt(&self, address: &str, timeout: Duration) -> Result<Interrupted, CoreError> {
        let seconds = timeout.as_secs().max(1).to_string();
        let args = ["interrupt", "--json", "--timeout", &seconds, address].map(OsString::from);
        let done = self.call(args.into(), timeout + CALL_TIMEOUT)?;
        Ok(interrupted(&done))
    }

    fn wait(&self, address: &str, output: Option<&str>, timeout: Duration) -> Result<Waited, CoreError> {
        let seconds = timeout.as_secs().max(1).to_string();
        let mut args = vec!["wait", "--json", "--timeout", &seconds];
        if let Some(output) = output {
            args.extend(["--output", output]);
        }
        args.push(address);
        let args = args.into_iter().map(OsString::from).collect();
        let waited = self.call(args, timeout + CALL_TIMEOUT)?;
        Ok(Waited {
            ended: waited["ended"] == true,
            reason: waited["reason"].as_str().unwrap_or_default().to_owned(),
            status: Status::from_word(waited["status"].as_str()),
        })
    }

    fn put(&self, address: &str, file: &Path) -> Result<PathBuf, CoreError> {
        let args = ["put".into(), "--json".into(), address.into(), file.as_os_str().to_owned()];
        let put = self.call(args.into(), SEND_TIMEOUT)?;
        let path = put["path"].as_str().map(PathBuf::from);
        path.ok_or_else(|| CoreError::Failed("hc put did not say where the file is".into()))
    }

    fn watch(&self, each: &mut dyn FnMut(Option<CoreEvent>) -> bool) -> Result<(), CoreError> {
        let hc = self.locate()?.hc;
        let unavailable = |e: io::Error| CoreError::Unavailable(format!("cannot run hc: {e}"));
        let mut command = command(&hc, &["events".into(), "--json".into()]);
        process::hide_console(&mut command);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = command.spawn().map_err(unavailable)?;
        let lines = BufReader::new(child.stdout.take().expect("it is piped")).lines();
        // A heartbeat every 15 s gives `each` its chance to end this.
        for line in lines.map_while(Result::ok) {
            if !each(event(&line)) {
                break;
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        Ok(())
    }
}

/// `hc run` for a launch. `--no-parent`: started from the daemon's own
/// terminal, bots would otherwise end with it.
pub fn run_args(launch: &Launch) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["run", "--json", "--bg"].map(OsString::from).into();
    if launch.keep {
        args.push("--keep".into());
    }
    match &launch.parent {
        Some(parent) => {
            args.extend(["--parent".into(), parent.into()]);
            if launch.outlive_parent {
                args.push("--outlive-parent".into());
            }
        }
        None => args.push("--no-parent".into()),
    }
    args.extend(["--no-notify".into(), "--cwd".into(), launch.cwd.clone().into()]);
    for (key, value) in &launch.labels {
        args.extend(["--label".into(), format!("{key}={value}").into()]);
    }
    args.push("--".into());
    args.extend(launch.argv.iter().map(OsString::from));
    args
}

/// Core checks `--if idle` when it types, after waiting out a person's draft.
/// It has no such check for `done`, so there only `blocked` is refused.
fn send_args(terminal: &Terminal, text: &str) -> Vec<OsString> {
    let mut args = vec!["send", "--json"];
    if terminal.status == Status::Idle {
        args.extend(["--if", "idle"]);
    }
    args.extend(["--", &terminal.address, text]);
    args.into_iter().map(OsString::from).collect()
}

/// The first live terminal of `hc ls --json` on this machine (others are `machine/t7`).
fn first_terminal(list: &Value) -> Option<Terminal> {
    let mut terminals = list["terminals"].as_array()?.iter();
    terminals.find_map(|t| {
        let address = t["address"].as_str().filter(|a| !a.contains('/'))?;
        // `ls` gives the word alone; full records have an object.
        let word = t["status"].as_str().or_else(|| t["status"]["state"].as_str());
        (t["state"] == "live").then(|| Terminal {
            address: address.to_owned(),
            status: Status::from_word(word),
        })
    })
}

/// The live terminals of `hc ls --json` that say which process they run, with their labels.
fn processes(list: &Value) -> Vec<super::Process> {
    let terminals = list["terminals"].as_array().into_iter().flatten();
    // Those of other machines are `machine/t7`, and their processes are not here.
    let here = |t: &&Value| t["address"].as_str().is_some_and(|address| !address.contains('/'));
    let live = terminals.filter(|t| t["state"] == "live").filter(here);
    live.filter_map(|t| {
        let pid = u32::try_from(t["pid"].as_u64()?).ok().filter(|pid| *pid > 1)?;
        let labels = t["labels"].as_object()?.iter();
        Some((pid, labels.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()))
    })
    .collect()
}

/// What `hc interrupt --json` says came of it. A word nobody knows is no proof that it stopped.
fn interrupted(done: &Value) -> Interrupted {
    match done["outcome"].as_str() {
        Some("stopped") => Interrupted::Stopped,
        Some("exited") => Interrupted::Exited,
        Some("still_working") => Interrupted::StillWorking,
        _ => Interrupted::Unknown,
    }
}

/// What a terminal's record says of its program's work. The status is a word
/// alone in older cores, and an object with more in newer ones.
fn report(terminal: &Value) -> (Status, Report) {
    let status = &terminal["status"];
    let word = status.as_str().or_else(|| status["state"].as_str());
    let text = |value: &Value| value.as_str().map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned);
    let report = Report {
        // Older cores do not say whether it ever reported: a word is proof enough.
        reported: terminal["reported"].as_bool().unwrap_or(word.is_some()),
        kind: text(&status["kind"]),
        progress: status["progress"].as_u64().map(|progress| progress.min(100) as u8),
        // The program's own word for what it is at, else what it named its window.
        title: text(&status["title"]).or_else(|| text(&terminal["title"])),
        msg: text(&status["msg"]),
        pid: terminal["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok()).filter(|pid| *pid > 1),
    };
    (Status::from_word(word), report)
}

/// The parts of `hc get --json` that say whose a terminal is, and what it is at.
fn record(terminal: &Value) -> TerminalRecord {
    let labels = terminal["labels"].as_object().into_iter().flatten();
    let argv = terminal["argv"].as_array().into_iter().flatten();
    let argv: Vec<_> = argv.filter_map(|arg| arg.as_str().map(str::to_owned)).collect();
    let (status, report) = report(terminal);
    TerminalRecord {
        labels: labels.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect(),
        parent: terminal["parent"].as_str().map(str::to_owned),
        bare_shell: is_bare_shell(&argv) && terminal["foreground"]["pid"] == terminal["pid"],
        status,
        report,
    }
}

/// hc's `{"error":{"kind","message","hint"}}` on stderr.
fn refusal(stderr: &str) -> CoreError {
    let error = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|v| v.get("error").cloned())
        .unwrap_or_default();
    let message = match (error["message"].as_str(), error["hint"].as_str()) {
        (Some(message), Some(hint)) if !hint.is_empty() => format!("{message} ({hint})"),
        (Some(message), _) => message.to_owned(),
        _ => format!("hc failed: {}", stderr.trim()),
    };
    match error["kind"].as_str() {
        Some("unavailable" | "needs_update") => CoreError::Unavailable(message),
        Some("blocked" | "status_mismatch" | "finished" | "not_found") => {
            CoreError::NotReady(message)
        }
        _ => CoreError::Failed(message),
    }
}

/// Where the desktop app looks too (src/core_bin.rs).
fn candidates() -> Vec<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let names = ["herdr-core", "hc"].map(|name| format!("{name}{}", env::consts::EXE_SUFFIX));
    env::split_paths(&path)
        .chain(usual_dirs())
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.each_ref().map(|name| dir.join(name)))
        .filter(|path| path.is_file())
        .collect()
}

/// Where a person's programs get installed, besides the system's folders.
fn usual_dirs() -> Vec<PathBuf> {
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    let home = home.map(PathBuf::from).unwrap_or_default();
    let mut dirs = Vec::new();
    if cfg!(windows) {
        let local = env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let local = local.unwrap_or_else(|| home.join("AppData/Local"));
        dirs.push(local.join("Programs/herdr-core"));
    } else {
        dirs.extend([
            home.join(".local/bin"),
            "/opt/homebrew/bin".into(),
            "/usr/local/bin".into(),
            home.join(".local/share/mise/shims"),
            home.join(".nix-profile/bin"),
            "/run/current-system/sw/bin".into(),
        ]);
        if cfg!(target_os = "macos") {
            dirs.push(home.join(".local/share/herdr-core/current/Contents/MacOS"));
        }
    }
    dirs.push(home.join(".cargo/bin"));
    dirs
}

/// `path` with those of `dirs` after it that are there and not on it yet.
fn longer_path(path: &OsStr, dirs: Vec<PathBuf>) -> Option<OsString> {
    let mut all: Vec<PathBuf> = env::split_paths(path).collect();
    for dir in dirs {
        if dir.is_absolute() && !all.contains(&dir) && dir.is_dir() {
            all.push(dir);
        }
    }
    env::join_paths(all).ok()
}

/// Runs hc to its end, or ends it after `timeout`.
fn run(hc: &Path, args: &[OsString], timeout: Duration) -> io::Result<Output> {
    process::run(&mut command(hc, args), timeout)
}

fn command(hc: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(hc);
    // Inside a core terminal hc would tag messages as coming from the daemon's.
    command.args(args).env_remove("HC_TERMINAL_ID");
    // A core that this starts gives every terminal its PATH, which at login is
    // little more than the system's folders: claude and codex are not in those.
    if let Some(path) = longer_path(&env::var_os("PATH").unwrap_or_default(), usual_dirs()) {
        command.env("PATH", path);
    }
    command
}

/// One line of `hc events --json`: first a snapshot, then JSON-RPC notifications.
fn event(line: &str) -> Option<CoreEvent> {
    let line: Value = serde_json::from_str(line).ok()?;
    let params = &line["params"];
    let labels = |v: &Value| {
        let labels = v.as_object().into_iter().flatten();
        labels.filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect::<BTreeMap<_, _>>()
    };
    let word = |v: &Value| Status::from_word(v.as_str().or_else(|| v["state"].as_str()));
    let seen = |t: &Value| {
        let address = t["address"].as_str()?.to_owned();
        Some(Seen { address, status: word(&t["status"]), labels: labels(&t["labels"]) })
    };
    // Also after hc could not keep up.
    let snapshot = if line["method"] == "missed" { &params["terminals"] } else { &line["terminals"] };
    if let Some(terminals) = snapshot.as_array() {
        let live = terminals.iter().filter(|t| t["state"] == "live");
        return Some(CoreEvent::Snapshot(live.filter_map(seen).collect()));
    }
    if line["method"] != "event" {
        return None;
    }
    let (address, data) = (params["terminal"].as_str()?.to_owned(), &params["data"]);
    Some(match params["type"].as_str()? {
        "created" | "restarted" => CoreEvent::Started(seen(data)?),
        "status" => CoreEvent::Status { address, status: word(&data["status"]) },
        "labels" => CoreEvent::Labels { address, labels: labels(&data["labels"]) },
        "finished" | "lost" => CoreEvent::Exited {
            address,
            reason: data["reason"].as_str().unwrap_or("exited").to_owned(),
            exit_code: data["exit_code"].as_i64(),
        },
        "removed" => CoreEvent::Removed { address },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::time::Instant;
    use serde_json::json;

    fn terminal(status: Status) -> Terminal {
        Terminal {
            address: "t7".into(),
            status,
        }
    }

    #[test]
    fn a_short_path_gets_the_usual_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let [first, there, missing] = ["first", "there", "missing"].map(|name| tmp.path().join(name));
        std::fs::create_dir(&there).unwrap();
        let path = env::join_paths([&first]).unwrap();
        let longer = longer_path(&path, vec![there.clone(), first.clone(), missing, "relative".into()]).unwrap();
        assert_eq!(env::split_paths(&longer).collect::<Vec<_>>(), [first, there]);
    }

    #[test]
    fn events_are_read_as_hc_writes_them() {
        let snapshot = r#"{"seq":3,"terminals":[{"address":"t1","state":"live","status":{"state":"working"},"labels":{"ci":"main"}},{"address":"t2","state":"finished"}]}"#;
        let t1 = Seen { address: "t1".into(), status: Status::Working, labels: [("ci".to_owned(), "main".to_owned())].into() };
        assert_eq!(event(snapshot), Some(CoreEvent::Snapshot(vec![t1])));
        let missed = r#"{"jsonrpc":"2.0","method":"missed","params":{"seq":9,"terminals":[]}}"#;
        assert_eq!(event(missed), Some(CoreEvent::Snapshot(vec![])));
        let of = |kind: &str, data: &str| {
            event(&format!(r#"{{"jsonrpc":"2.0","method":"event","params":{{"type":"{kind}","terminal":"t1","data":{data},"seq":4}}}}"#))
        };
        let address = || "t1".to_owned();
        assert_eq!(of("status", r#"{"status":{"state":"done"},"reported":true}"#), Some(CoreEvent::Status { address: address(), status: Status::Done }));
        assert_eq!(of("status", r#"{"status":null}"#), Some(CoreEvent::Status { address: address(), status: Status::Unknown }));
        assert_eq!(of("labels", r#"{"labels":{"ci":"red"}}"#), Some(CoreEvent::Labels { address: address(), labels: [("ci".to_owned(), "red".to_owned())].into() }));
        let exited = CoreEvent::Exited { address: address(), reason: "exited".into(), exit_code: Some(2) };
        assert_eq!(of("finished", r#"{"reason":"exited","exit_code":2,"signal":null}"#), Some(exited));
        assert_eq!(of("removed", "{}"), Some(CoreEvent::Removed { address: address() }));
        let started = Seen { address: address(), status: Status::Unknown, labels: BTreeMap::new() };
        assert_eq!(of("created", r#"{"address":"t1","state":"live"}"#), Some(CoreEvent::Started(started)));
        assert_eq!((of("title", "{}"), event(r#"{"method":"heartbeat","params":{"seq":4}}"#), event("oops")), (None, None, None));
    }

    #[test]
    fn a_shell_in_place_of_a_lost_program_is_told_from_one_at_work() {
        let bare = |argv: &[&str], foreground: u32| {
            record(&json!({"argv": argv, "pid": 7, "foreground": {"argv": argv, "pid": foreground}, "labels": {"herdr.bot": "a"}})).bare_shell
        };
        // As hc shows a kept terminal after a restart.
        assert!(bare(&["/bin/zsh", "-l"], 7));
        assert!(bare(&["-zsh"], 7) && bare(&["C:\\Windows\\System32\\cmd.exe"], 7));
        assert!(!bare(&["/bin/zsh", "-l"], 8), "something runs in it");
        assert!(!bare(&["claude"], 7) && !bare(&["bash", "agent.sh"], 7) && !bare(&[], 7));
    }

    #[test]
    fn run_args_keep_the_terminal_and_cut_the_parent() {
        let launch = Launch {
            argv: vec!["claude".into(), "--model".into(), "opus".into()],
            cwd: "/work".into(),
            labels: [("herdr.bot".to_owned(), "a".to_owned())].into(),
            keep: true,
            ..Default::default()
        };
        assert_eq!(
            run_args(&launch),
            [
                "run", "--json", "--bg", "--keep", "--no-parent", "--no-notify", "--cwd", "/work",
                "--label", "herdr.bot=a", "--", "claude", "--model", "opus"
            ]
        );
        let mut child = Launch { parent: Some("t3".into()), keep: false, labels: Default::default(), ..launch };
        assert_eq!(run_args(&child)[..8], ["run", "--json", "--bg", "--parent", "t3", "--no-notify", "--cwd", "/work"]);
        child.outlive_parent = true;
        assert_eq!(run_args(&child)[3..6], ["--parent", "t3", "--outlive-parent"]);
    }

    #[test]
    fn send_guards_idle_and_passes_text_verbatim() {
        assert_eq!(
            send_args(&terminal(Status::Idle), "--force\nx"),
            ["send", "--json", "--if", "idle", "--", "t7", "--force\nx"]
        );
        assert_eq!(
            send_args(&terminal(Status::Done), "hi"),
            ["send", "--json", "--", "t7", "hi"]
        );
    }

    #[test]
    fn ls_picks_a_live_terminal_here() {
        let list = json!({"terminals": [
            {"address": "vps/t1", "state": "live", "status": "idle"},
            {"address": "t2", "state": "finished"},
            {"address": "t7", "state": "live", "status": "idle"},
        ], "hidden_finished": 0});
        assert_eq!(first_terminal(&list), Some(terminal(Status::Idle)));
        let silent = json!({"terminals": [{"address": "t7", "state": "live"}]});
        assert_eq!(first_terminal(&silent), Some(terminal(Status::Unknown)));
        let record = json!({"terminals": [
            {"address": "t7", "state": "live", "status": {"state": "blocked"}}
        ]});
        assert_eq!(first_terminal(&record), Some(terminal(Status::Blocked)));
        assert_eq!(first_terminal(&json!({"terminals": []})), None);
    }

    #[test]
    fn error_kinds_say_whether_to_wait_or_count_a_failure() {
        let error = |kind: &str| {
            refusal(&json!({"error": {"kind": kind, "message": "m", "hint": "h"}}).to_string())
        };
        assert_eq!(error("blocked"), CoreError::NotReady("m (h)".into()));
        assert_eq!(error("status_mismatch"), CoreError::NotReady("m (h)".into()));
        assert_eq!(error("unavailable"), CoreError::Unavailable("m (h)".into()));
        assert_eq!(error("spawn_failed"), CoreError::Failed("m (h)".into()));
        assert_eq!(
            refusal("boom\n"),
            CoreError::Failed("hc failed: boom".into())
        );
    }

    #[test]
    fn a_missing_hc_is_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let hc = HcCli::new(Some(tmp.path().join("hc")));
        assert!(matches!(hc.probe(), Err(CoreError::Unavailable(_))));
        let found = hc.find("herdr.bot", "a");
        assert!(matches!(found, Err(CoreError::Unavailable(_))));
    }

    /// The process plumbing, against a script that answers as hc does.
    #[cfg(unix)]
    #[test]
    fn talks_to_an_hc_process() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("hc");
        let script = r#"#!/bin/sh
printf '%s\n' "$@" >>"$0.log"
case "$1" in
  --version) echo "hc 0.1.23" ;;
  server) echo '{"pid":1}' ;;
  ls) echo '{"terminals":[{"address":"t3","state":"live","status":"idle"}]}' ;;
  run) echo '{"address":"t4","state":"live"}' ;;
  send) echo '{"error":{"kind":"blocked","message":"t3 is blocked","hint":""}}' >&2; exit 9 ;;
  read) printf '%s\n' '{"complete":true,"how":"history","text":"ready\n> hi"}' ;;
  keys) echo '{"status":null,"turn":0}' ;;
  interrupt) echo '{"key":"ctrl+c","outcome":"unknown"}' ;;
  wait) echo '{"children":[],"ended":true,"reason":"status","status":"idle","terminal":"t3","turn":1}' ;;
  put) echo '{"bytes":3,"path":"/core/files/t3/note.txt"}' ;;
  events) echo '{"seq":1,"terminals":[{"address":"t3","state":"live","pid":4242,"labels":{"herdr.bot":"a"}}]}'; sleep 5 ;;
  resume) echo "error: unrecognized subcommand 'resume'" >&2; exit 2 ;;
esac
"#;
        // Copied by another process: a write handle here could leak into a
        // child of a parallel test, and running the script would fail as busy.
        let source = tmp.path().join("source");
        std::fs::write(&source, script).unwrap();
        let copy = Command::new("cp").args([&source, &path]).status();
        assert!(copy.unwrap().success());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let hc = HcCli::new(Some(path.clone()));
        assert_eq!(hc.probe().unwrap().version, "hc 0.1.23");
        let found = hc.find("herdr.bot", "a").unwrap().unwrap();
        assert_eq!(found.address, "t3");
        let launch = Launch {
            argv: vec!["claude".into()],
            cwd: "/".into(),
            ..Default::default()
        };
        assert_eq!(hc.start(&launch).unwrap(), "t4");
        assert_eq!(
            hc.send(&found, "hello there"),
            Err(CoreError::NotReady("t3 is blocked".into()))
        );
        let log = std::fs::read_to_string(tmp.path().join("hc.log")).unwrap();
        assert!(log.contains("--label\nherdr.bot=a\n"), "{log}");
        assert!(log.ends_with("--if\nidle\n--\nt3\nhello there\n"), "{log}");

        // What a terminal shows, keys, the stop key, a wait and a file beside it.
        assert_eq!(hc.read("t3", 40).unwrap(), Screen { text: "ready\n> hi".into(), complete: true });
        hc.keys("t3", &["esc".into(), "ctrl+c".into()]).unwrap();
        assert_eq!(hc.interrupt("t3", Duration::from_secs(3)).unwrap(), Interrupted::Unknown);
        let waited = hc.wait("t3", Some("> "), Duration::from_secs(2)).unwrap();
        assert_eq!((waited.ended, waited.reason.as_str(), waited.status), (true, "status", Status::Idle));
        assert_eq!(hc.put("t3", Path::new("/tmp/note.txt")).unwrap(), PathBuf::from("/core/files/t3/note.txt"));
        // The list has no processes, so they are taken from what `events` begins with.
        assert_eq!(hc.processes().unwrap(), [(4242, [("herdr.bot".to_owned(), "a".to_owned())].into())]);
        let log = std::fs::read_to_string(tmp.path().join("hc.log")).unwrap();
        for line in [
            "read\n--json\n--lines\n40\nt3\n",
            "keys\n--json\n--\nt3\nesc\nctrl+c\n",
            "interrupt\n--json\n--timeout\n3\nt3\n",
            "wait\n--json\n--timeout\n2\n--output\n> \nt3\n",
            "put\n--json\nt3\n/tmp/note.txt\n",
        ] {
            assert!(log.contains(line), "{line:?} is not in {log}");
        }
        // A command that this core does not have is a failure, and nothing worse.
        let missing = hc.call(vec!["resume".into()], CALL_TIMEOUT);
        assert!(matches!(missing, Err(CoreError::Failed(_))), "{missing:?}");
    }

    #[test]
    fn a_terminals_record_says_what_its_program_is_at() {
        // As hc 0.1.23 shows a program that reports.
        let blocked = json!({"address": "t3", "pid": 204284, "reported": true, "title": "", "labels": {"herdr.bot": "a"},
            "status": {"app": "fake", "state": "blocked", "kind": "permission", "msg": "May I run make?", "progress": 40, "title": "Building"}});
        let record = record(&blocked);
        assert_eq!(record.status, Status::Blocked);
        let report = Report { reported: true, kind: Some("permission".into()), progress: Some(40), title: Some("Building".into()),
            msg: Some("May I run make?".into()), pid: Some(204284) };
        assert_eq!(record.report, report);
        // One that says nothing, and what an older core shows of one that does.
        let silent = super::record(&json!({"address": "t1", "pid": 7, "reported": false, "status": null, "title": "vim"}));
        assert_eq!((silent.status, silent.report.reported, silent.report.title.as_deref()), (Status::Unknown, false, Some("vim")));
        let old = super::record(&json!({"address": "t1", "status": "working"}));
        assert_eq!((old.status, old.report.reported, old.report.pid), (Status::Working, true, None));
        for (word, outcome) in [("stopped", Interrupted::Stopped), ("exited", Interrupted::Exited), ("still_working", Interrupted::StillWorking),
            ("unknown", Interrupted::Unknown), ("something-new", Interrupted::Unknown)] {
            assert_eq!(interrupted(&json!({"key": "esc", "outcome": word})), outcome);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_hanging_process_is_ended() {
        let started = Instant::now();
        let args = ["10".into()];
        let result = run(Path::new("/bin/sleep"), &args, Duration::from_millis(50));
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
