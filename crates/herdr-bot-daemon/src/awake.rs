//! Keeping the machine from falling asleep by itself, with the system's own
//! tool. The tool ends with the daemon, however that ends. Closing the lid
//! still puts a laptop to sleep.
//!
//! macOS: `caffeinate`. Linux: `systemd-inhibit`. Windows: a hidden
//! PowerShell that calls `SetThreadExecutionState(ES_CONTINUOUS |
//! ES_SYSTEM_REQUIRED)` and then waits for the daemon to end; the system
//! takes the request back when that PowerShell ends, however it does.
//! **The Windows way is unverified on a real Windows**: the command is built
//! and tested here, but was never run there.

use std::io;
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;

/// Whether this system has such a tool.
pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "linux", target_os = "windows"));

#[derive(Default)]
pub struct Awake(Mutex<Option<Child>>);

impl Awake {
    /// Can be asked for the same thing again and again.
    pub fn hold(&self, on: bool) -> io::Result<()> {
        let mut tool = self.0.lock().unwrap();
        if let Some(running) = tool.as_mut()
            && running.try_wait()?.is_some()
        {
            *tool = None;
        }
        match (on, tool.as_mut()) {
            (true, None) => *tool = Some(start(command(std::process::id()))?),
            (false, Some(running)) => {
                end(running)?;
                *tool = None;
            }
            _ => {}
        }
        Ok(())
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        let _ = self.hold(false);
    }
}

/// Runs until the program `pid` ends.
fn command(pid: u32) -> Command {
    let (program, args) = if cfg!(target_os = "macos") {
        mac(pid)
    } else if cfg!(target_os = "windows") {
        windows(pid)
    } else {
        linux(pid)
    };
    let mut command = Command::new(program);
    command.args(args);
    command
}

fn mac(pid: u32) -> (&'static str, Vec<String>) {
    ("caffeinate", vec!["-i".into(), "-w".into(), pid.to_string()])
}

fn linux(pid: u32) -> (&'static str, Vec<String>) {
    let args = ["--what=idle:sleep", "--who=Nightherd", "--why=Bots are working", "tail", "--pid", &pid.to_string(), "-f", "/dev/null"];
    ("systemd-inhibit", args.map(String::from).into())
}

/// `ES_CONTINUOUS | ES_SYSTEM_REQUIRED`: the system stays awake until the
/// thread that asked says otherwise, or ends. As a decimal number: PowerShell
/// reads `0x80000001` as a negative one, which is no `uint`.
const ES_AWAKE: u32 = 0x8000_0000 | 0x0000_0001;
const ES_CONTINUOUS: u32 = 0x8000_0000;

/// Unverified on a real Windows (see the top of this file).
fn windows(pid: u32) -> (&'static str, Vec<String>) {
    let script = format!(
        "$api = Add-Type -Name Power -Namespace Nightherd -PassThru -MemberDefinition \
         '[DllImport(\"kernel32.dll\")] public static extern uint SetThreadExecutionState(uint esFlags);'; \
         [void]$api::SetThreadExecutionState([uint32]{ES_AWAKE}); \
         try {{ Wait-Process -Id {pid} -ErrorAction SilentlyContinue }} \
         finally {{ [void]$api::SetThreadExecutionState([uint32]{ES_CONTINUOUS}) }}"
    );
    let args = ["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script];
    ("powershell.exe", args.map(String::from).into())
}

fn start(mut command: Command) -> io::Result<Child> {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // With what it starts, to end all of it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    // `CREATE_NO_WINDOW`: no console appears for it.
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut command, 0x0800_0000);
    command.spawn()
}

fn end(tool: &mut Child) -> io::Result<()> {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(tool.id() as i32), libc::SIGTERM);
    }
    #[cfg(not(unix))]
    tool.kill()?;
    tool.wait().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_system_has_its_tool_and_it_waits_for_the_daemon() {
        assert_eq!(mac(42), ("caffeinate", vec!["-i".to_owned(), "-w".into(), "42".into()]));
        let (program, args) = linux(42);
        assert_eq!(program, "systemd-inhibit");
        assert_eq!(&args[3..], ["tail", "--pid", "42", "-f", "/dev/null"]);
        let (program, args) = windows(42);
        assert_eq!(program, "powershell.exe");
        assert_eq!(&args[..5], ["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command"]);
        let script = &args[5];
        // Awake while it waits for the daemon, and let go when that is over.
        for part in [
            "SetThreadExecutionState(uint esFlags)",
            "SetThreadExecutionState([uint32]2147483649)",
            "Wait-Process -Id 42 -ErrorAction SilentlyContinue",
            "finally { [void]$api::SetThreadExecutionState([uint32]2147483648) }",
        ] {
            assert!(script.contains(part), "{part}\n{script}");
        }
        assert!(!script.contains('\n') && args.len() == 6);
        // The tool of this system is the one that is run.
        let built = command(42);
        let expected = if cfg!(target_os = "macos") { "caffeinate" } else if cfg!(target_os = "windows") { "powershell.exe" } else { "systemd-inhibit" };
        assert_eq!(built.get_program(), expected);
        assert_eq!(SUPPORTED, cfg!(any(target_os = "macos", target_os = "linux", target_os = "windows")));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn holds_once_and_lets_go() {
        let awake = Awake::default();
        let id = |awake: &Awake| awake.0.lock().unwrap().as_ref().map(Child::id);
        awake.hold(false).unwrap();
        assert_eq!(id(&awake), None);
        awake.hold(true).unwrap();
        let first = id(&awake);
        awake.hold(true).unwrap();
        assert!(first.is_some() && id(&awake) == first);
        awake.hold(false).unwrap();
        assert_eq!(id(&awake), None);
        // Gone, not only forgotten.
        assert_eq!(unsafe { libc::kill(first.unwrap() as i32, 0) }, -1);
    }
}
