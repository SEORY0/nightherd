//! Starting the daemon when the person logs in, by the system's own means: an
//! agent of launchd on macOS, a timer of the person's systemd on Linux, a
//! task of the Task Scheduler on Windows. The first two run `core ensure` then
//! and every few minutes, which does nothing while the daemon is up. What
//! routines do at which time stays the daemon's business.
//!
//! Windows: `schtasks /Create /TN NightherdBotd-<home> /SC ONLOGON /TR <script>`,
//! where the script is `<home>/.state/autostart/NightherdBotd-<home>.cmd`. It
//! sets what the daemon needs of the environment and runs `core ensure`, so
//! that nothing of that has to be quoted for the scheduler. The task runs at
//! logon only: it does not look again every few minutes as the other two do.
//! **This is unverified on a real Windows**: the commands are built and
//! tested here, but were never run against the Task Scheduler. In particular
//! `schtasks` may refuse a logon task to an account that is not an
//! administrator; what it says is passed on as it is.

use serde::Serialize;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::files::write_atomic;
use crate::paths::BotHome;
use crate::process;

/// How often it looks whether the daemon is still up.
const EVERY_S: u32 = 300;
const TOOL_TIMEOUT: Duration = Duration::from_secs(20);
/// Used instead of launchctl or systemctl, for tests.
const TOOL_VAR: &str = "HERDR_BOT_SERVICE_TOOL";
/// Which core the terminals are in, when it is not the usual one, and where
/// programs are found: the system starts it with a short PATH.
const PASSED_ON: [&str; 4] = ["PATH", "HC_SESSION", "XDG_STATE_HOME", "HERDR_BOT_HC"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
    /// Whether this system has a way that is built.
    pub supported: bool,
    pub enabled: bool,
    /// The file that says so.
    pub path: Option<PathBuf>,
}

/// What the system is to run, and how it is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The first one is what `status` looks for.
    pub files: Vec<(PathBuf, String)>,
    /// Each may fail: there may be nothing to turn off yet.
    pub before: Vec<Vec<String>>,
    pub enable: Vec<Vec<String>>,
}

/// The systems there is a way for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Os {
    Mac,
    Linux,
    Windows,
    Other,
}

const fn os() -> Os {
    if cfg!(target_os = "macos") {
        Os::Mac
    } else if cfg!(target_os = "linux") {
        Os::Linux
    } else if cfg!(target_os = "windows") {
        Os::Windows
    } else {
        Os::Other
    }
}

pub fn status(home: &BotHome) -> Status {
    let path = files(os(), home).into_iter().next();
    // On Windows the script alone starts nothing: the scheduler has to know of the task.
    let enabled = path.as_ref().is_some_and(|path| path.is_file()) && registered(home) != Some(false);
    Status { supported: path.is_some(), enabled, path }
}

/// `exe` and `hc` are the ones to run at login.
pub fn plan(home: &BotHome, exe: &Path, hc: Option<&Path>) -> io::Result<Plan> {
    let vars: Vec<_> = PASSED_ON.iter().filter_map(|name| Some((*name, env::var(name).ok().filter(|v| !v.is_empty())?))).collect();
    plan_on(os(), home, exe, hc, &vars)
}

fn plan_on(os: Os, home: &BotHome, exe: &Path, hc: Option<&Path>, vars: &[(&str, String)]) -> io::Result<Plan> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut argv = vec![text(exe), "--home".into(), text(home.root())];
    if let Some(hc) = hc {
        argv.extend(["--hc".into(), text(hc)]);
    }
    argv.extend(["core", "ensure"].map(String::from));
    let mut paths = files(os, home).into_iter();
    let name = name(home);
    match os {
        Os::Mac => {
            let path = paths.next().ok_or_else(no_home)?;
            let domain = format!("gui/{}", uid());
            Ok(Plan {
                before: vec![words(&["bootout", &format!("{domain}/{name}")]), words(&["enable", &format!("{domain}/{name}")])],
                enable: vec![words(&["bootstrap", &domain, &text(&path)])],
                files: vec![(path, plist(&name, &argv, vars))],
            })
        }
        Os::Linux => {
            let (timer, service) = paths.next().zip(paths.next()).ok_or_else(no_home)?;
            let unit = format!("{name}.timer");
            Ok(Plan {
                files: vec![(timer, timer_unit()), (service, service_unit(&argv, vars))],
                before: vec![],
                enable: vec![words(&["--user", "daemon-reload"]), words(&["--user", "enable", "--now", &unit])],
            })
        }
        // Unverified on a real Windows (see the top of this file).
        Os::Windows => {
            let script = paths.next().ok_or_else(no_home)?;
            Ok(Plan {
                before: vec![],
                enable: vec![schtasks_create(&task(home), &script)],
                files: vec![(script, task_script(&argv, vars))],
            })
        }
        Os::Other => Err(io::Error::new(io::ErrorKind::Unsupported, "starting at login is not built for this system yet; run nightherd-botd core ensure from its own startup folder")),
    }
}

pub fn enable(plan: &Plan) -> io::Result<()> {
    enable_with(&program(os()), plan)
}

fn enable_with(program: &OsStr, plan: &Plan) -> io::Result<()> {
    for (path, text) in &plan.files {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        write_atomic(path, text.as_bytes())?;
    }
    for args in &plan.before {
        let _ = tool(program, args);
    }
    let told = plan.enable.iter().try_for_each(|args| tool(program, args));
    if told.is_err() {
        // On again only when the system knows of it.
        for (path, _) in &plan.files {
            let _ = fs::remove_file(path);
        }
    }
    told
}

/// Leaves a running daemon alone.
pub fn disable(home: &BotHome) -> io::Result<()> {
    disable_on(os(), &program(os()), home)
}

fn disable_on(os: Os, program: &OsStr, home: &BotHome) -> io::Result<()> {
    let name = name(home);
    let off = match os {
        Os::Mac => words(&["bootout", &format!("gui/{}/{name}", uid())]),
        Os::Windows => schtasks_delete(&task(home)),
        _ => words(&["--user", "disable", "--now", &format!("{name}.timer")]),
    };
    // It may be off already. Without the file it is so after the next login.
    let _ = tool(program, &off);
    for path in files(os, home) {
        match fs::remove_file(path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    if os == Os::Linux {
        let _ = tool(program, &words(&["--user", "daemon-reload"]));
    }
    Ok(())
}

/// Whether the system itself knows of what `status` finds the file of. Only
/// asked where a file alone does not start anything: on Windows, where the
/// task is the scheduler's. None where there is nothing to ask.
pub fn registered(home: &BotHome) -> Option<bool> {
    (os() == Os::Windows).then(|| tool(&program(Os::Windows), &schtasks_query(&task(home))).is_ok())
}

/// One for each home, like the daemon's own terminal.
fn name(home: &BotHome) -> String {
    format!("dev.nightherd.botd-{}", home.instance_id())
}

/// The name of the task on Windows: one for each home as well.
fn task(home: &BotHome) -> String {
    format!("NightherdBotd-{}", home.instance_id())
}

fn files(os: Os, home: &BotHome) -> Vec<PathBuf> {
    let name = name(home);
    let user = env::var_os("HOME").filter(|home| !home.is_empty()).map(PathBuf::from);
    match os {
        Os::Mac => user.map(|user| user.join("Library/LaunchAgents").join(format!("{name}.plist"))).into_iter().collect(),
        Os::Linux => {
            let config = env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()).map(PathBuf::from);
            let units = config.or(user.map(|user| user.join(".config"))).map(|dir| dir.join("systemd/user"));
            units.into_iter().flat_map(|dir| ["timer", "service"].map(|kind| dir.join(format!("{name}.{kind}")))).collect()
        }
        // With the daemon's own files: Windows has no folder of the person's for such scripts.
        Os::Windows => vec![home.state_dir().join("autostart").join(format!("{}.cmd", task(home)))],
        Os::Other => Vec::new(),
    }
}

/// The system's tool, or what stands in for it in tests.
fn program(os: Os) -> OsString {
    let named = env::var_os(TOOL_VAR).filter(|v| !v.is_empty());
    named.unwrap_or_else(|| {
        match os {
            Os::Mac => "launchctl",
            Os::Windows => "schtasks",
            _ => "systemctl",
        }
        .into()
    })
}

fn tool(program: &OsStr, args: &[String]) -> io::Result<()> {
    let out = process::run(Command::new(program).args(args), TOOL_TIMEOUT)?;
    if out.success {
        return Ok(());
    }
    let said = [out.stderr.trim(), out.stdout.trim()].into_iter().find(|text| !text.is_empty()).unwrap_or("it did not say why").to_owned();
    Err(io::Error::other(format!("{} {}: {said}", program.to_string_lossy(), args.join(" "))))
}

/// `schtasks /Create`: a task that runs the script when the person logs on,
/// with their own rights, replacing one of the same name. The script's path
/// is quoted for the scheduler, which splits what it runs at spaces.
fn schtasks_create(task: &str, script: &Path) -> Vec<String> {
    let run = format!("\"{}\"", script.to_string_lossy());
    words(&["/Create", "/TN", task, "/SC", "ONLOGON", "/TR", &run, "/RL", "LIMITED", "/F"])
}

fn schtasks_delete(task: &str) -> Vec<String> {
    words(&["/Delete", "/TN", task, "/F"])
}

fn schtasks_query(task: &str) -> Vec<String> {
    words(&["/Query", "/TN", task])
}

/// What the task runs: a script for `cmd.exe` that sets the variables and
/// starts `core ensure`. Each word is quoted, and a percent sign is doubled,
/// which is how a script writes one. A name of a file on Windows has no
/// quotation mark in it; one in a variable's value is left out.
fn task_script(argv: &[String], vars: &[(&str, String)]) -> String {
    let plain = |text: &str| text.replace('%', "%%").replace(['"', '\r', '\n'], "");
    let mut lines = vec!["@echo off".to_owned(), "rem Starts the Nightherd bots at logon. Written by nightherd-botd autostart on.".to_owned()];
    lines.extend(vars.iter().map(|(key, value)| format!("set \"{key}={}\"", plain(value))));
    lines.push(argv.iter().map(|arg| format!("\"{}\"", plain(arg))).collect::<Vec<_>>().join(" "));
    lines.iter().map(|line| format!("{line}\r\n")).collect()
}

/// `AbandonProcessGroup`: launchd would end core and the daemon with the command that started them.
fn plist(name: &str, argv: &[String], vars: &[(&str, String)]) -> String {
    let string = |text: &str| format!("<string>{}</string>", escaped(text));
    let args: String = argv.iter().map(|arg| format!("\t\t{}\n", string(arg))).collect();
    let vars: String = vars.iter().map(|(key, value)| format!("\t\t<key>{key}</key>\n\t\t{}\n", string(value))).collect();
    let vars = if vars.is_empty() { vars } else { format!("\t<key>EnvironmentVariables</key>\n\t<dict>\n{vars}\t</dict>\n") };
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \t<key>Label</key>\n\t{}\n\
         \t<key>ProgramArguments</key>\n\t<array>\n{args}\t</array>\n{vars}\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>StartInterval</key>\n\t<integer>{EVERY_S}</integer>\n\
         \t<key>AbandonProcessGroup</key>\n\t<true/>\n\
         \t<key>ProcessType</key>\n\t<string>Background</string>\n\
         </dict>\n</plist>\n",
        string(name)
    )
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// `KillMode=process`: systemd, too, would end what the command started.
fn service_unit(argv: &[String], vars: &[(&str, String)]) -> String {
    let argv: Vec<_> = argv.iter().map(|arg| unit_word(arg)).collect();
    let vars: String = vars.iter().map(|(key, value)| format!("Environment={}\n", unit_word(&format!("{key}={value}")))).collect();
    format!("[Unit]\nDescription=Starts the Nightherd bots\n\n[Service]\nType=oneshot\nKillMode=process\n{vars}ExecStart={}\n", argv.join(" "))
}

fn timer_unit() -> String {
    format!("[Unit]\nDescription=Keeps the Nightherd bots up\n\n[Timer]\nOnStartupSec=10\nOnUnitInactiveSec={EVERY_S}\n\n[Install]\nWantedBy=timers.target\n")
}

fn unit_word(word: &str) -> String {
    format!("\"{}\"", word.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%").replace('$', "$$"))
}

fn words(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| word.to_string()).collect()
}

fn no_home() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "cannot start at login: HOME is not set")
}

fn uid() -> u32 {
    #[cfg(unix)]
    return unsafe { libc::getuid() };
    #[cfg(not(unix))]
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv() -> Vec<String> {
        words(&["/opt/a & b/nightherd-botd", "--home", "/h/50% \"x\"", "core", "ensure"])
    }

    #[test]
    fn the_agent_of_launchd_keeps_what_it_started() {
        let text = plist("dev.nightherd.botd-1", &argv(), &[("HC_SESSION", "s<1>".into())]);
        for part in [
            "<string>/opt/a &amp; b/nightherd-botd</string>",
            "<key>HC_SESSION</key>\n\t\t<string>s&lt;1&gt;</string>",
            "<key>AbandonProcessGroup</key>\n\t<true/>",
            "<key>RunAtLoad</key>\n\t<true/>",
            "<integer>300</integer>",
        ] {
            assert!(text.contains(part), "{part}\n{text}");
        }
        assert!(!plist("x", &argv(), &[]).contains("EnvironmentVariables"));
        #[cfg(target_os = "macos")]
        {
            let tmp = tempfile::tempdir().unwrap();
            let file = tmp.path().join("a.plist");
            fs::write(&file, &text).unwrap();
            let out = process::run(Command::new("plutil").arg("-lint").arg(&file), TOOL_TIMEOUT).unwrap();
            assert!(out.success, "{}{}", out.stdout, out.stderr);
        }
    }

    #[test]
    fn the_units_of_systemd_quote_what_they_run() {
        let text = service_unit(&argv(), &[("HC_SESSION", "s".into())]);
        assert!(text.contains(r#"ExecStart="/opt/a & b/nightherd-botd" "--home" "/h/50%% \"x\"" "core" "ensure""#), "{text}");
        assert!(text.contains("Environment=\"HC_SESSION=s\"") && text.contains("KillMode=process"), "{text}");
        assert!(timer_unit().contains("OnUnitInactiveSec=300"));
    }
    /// A program that notes what it was run with in `log`, and fails when told `/Query` of a task that is not there.
    #[cfg(unix)]
    fn stand_in(dir: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (program, log) = (dir.join("schtasks"), dir.join("log"));
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\n[ \"$1\" = /Fail ] && exit 1\nexit 0\n", log.display());
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        (program, log)
    }

    #[test]
    fn the_task_of_windows_runs_a_script_that_quotes_what_it_runs() {
        let script = Path::new(r"C:\Users\Me Too\nightherd\.state\autostart\NightherdBotd-1.cmd");
        assert_eq!(
            schtasks_create("NightherdBotd-1", script),
            words(&["/Create", "/TN", "NightherdBotd-1", "/SC", "ONLOGON", "/TR", r#""C:\Users\Me Too\nightherd\.state\autostart\NightherdBotd-1.cmd""#, "/RL", "LIMITED", "/F"])
        );
        assert_eq!(schtasks_delete("NightherdBotd-1"), words(&["/Delete", "/TN", "NightherdBotd-1", "/F"]));
        assert_eq!(schtasks_query("NightherdBotd-1"), words(&["/Query", "/TN", "NightherdBotd-1"]));
        let argv = words(&[r"C:\Program Files\Nightherd\nightherd-botd.exe", "--home", r"C:\Users\Me\50% done", "core", "ensure"]);
        let text = task_script(&argv, &[("HC_SESSION", "s 1".into()), ("PATH", r#"C:\a;"C:\b c""#.into())]);
        assert_eq!(
            text,
            "@echo off\r\n\
             rem Starts the Nightherd bots at logon. Written by nightherd-botd autostart on.\r\n\
             set \"HC_SESSION=s 1\"\r\n\
             set \"PATH=C:\\a;C:\\b c\"\r\n\
             \"C:\\Program Files\\Nightherd\\nightherd-botd.exe\" \"--home\" \"C:\\Users\\Me\\50%% done\" \"core\" \"ensure\"\r\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn windows_is_turned_on_and_off_through_the_scheduler() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(&tmp.path().join("home")).unwrap();
        home.ensure().unwrap();
        let (program, log) = stand_in(tmp.path());
        let said = || fs::read_to_string(&log).unwrap_or_default();
        let plan = plan_on(Os::Windows, &home, Path::new("/opt/nightherd-botd"), Some(Path::new("/opt/hc")), &[("HC_SESSION", "s".into())]).unwrap();
        let task = task(&home);
        let script = home.state_dir().join("autostart").join(format!("{task}.cmd"));
        assert!(task.starts_with("NightherdBotd-") && plan.before.is_empty());
        assert_eq!(plan.files.len(), 1);
        assert_eq!(plan.files[0].0, script);
        assert!(plan.files[0].1.contains("\"/opt/nightherd-botd\" \"--home\"") && plan.files[0].1.ends_with("\"--hc\" \"/opt/hc\" \"core\" \"ensure\"\r\n"));
        assert_eq!(files(Os::Windows, &home), std::slice::from_ref(&script));
        // On: the script is written and the scheduler is told of it.
        enable_with(program.as_os_str(), &plan).unwrap();
        assert!(script.is_file());
        assert_eq!(said().trim(), format!("/Create /TN {task} /SC ONLOGON /TR \"{}\" /RL LIMITED /F", script.display()));
        // Off: the task is deleted and the script is gone. Twice is once.
        disable_on(Os::Windows, program.as_os_str(), &home).unwrap();
        disable_on(Os::Windows, program.as_os_str(), &home).unwrap();
        assert!(!script.exists());
        assert_eq!(said().lines().filter(|line| *line == format!("/Delete /TN {task} /F")).count(), 2);
        // A scheduler that refuses leaves nothing behind that would say it is on.
        let refused = Plan { enable: vec![words(&["/Fail"])], ..plan };
        let error = enable_with(program.as_os_str(), &refused).unwrap_err();
        assert!(error.to_string().contains("/Fail"), "{error}");
        assert!(!script.exists());
    }

}
