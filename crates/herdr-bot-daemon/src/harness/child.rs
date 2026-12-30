//! A harness as a child process that is spoken to in lines of JSON.
//!
//! It never outlives the daemon: it has a process group (a job on Windows) of
//! its own, all of which ends with [`Child`], and also when the daemon is killed.
//! Its tools may have put themselves in groups of their own, so on Unix what it
//! started is looked up as well.

use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use crate::process::hide_console;

/// How much of what it says on stderr is kept, for when it fails.
const STDERR_BYTES: usize = 4096;
/// How long a process that was asked to end has before it is made to.
pub const GRACE: Duration = Duration::from_secs(2);
/// How long what it wrote last may take to arrive after it ended.
const DRAIN: Duration = Duration::from_secs(2);

enum Line {
    Text(Vec<u8>),
    Close,
}

/// What goes to the harness. Writing never waits for it to read.
pub struct Outbox(Sender<Line>);

/// The other end of an [`Outbox`], for [`Child::spawn`].
pub struct Lines(Receiver<Line>);

pub fn outbox() -> (Outbox, Lines) {
    let (sender, receiver) = channel();
    (Outbox(sender), Lines(receiver))
}

impl Outbox {
    pub fn send(&self, message: &Value) {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        // When nobody takes it the process has ended, which its reader reports.
        let _ = self.0.send(Line::Text(line));
    }

    /// Ends its input, after what was sent before.
    pub fn close(&self) {
        let _ = self.0.send(Line::Close);
    }
}

#[derive(Default)]
struct Exit {
    ended: Mutex<Option<Option<i32>>>,
    changed: Condvar,
}

pub struct Child {
    group: Arc<group::Group>,
    exit: Arc<Exit>,
    pid: u32,
}

impl Child {
    /// Starts it. `on_message` gets each line of JSON it writes, and `on_exit`
    /// after the last of them its exit code and the end of its stderr.
    pub fn spawn(
        command: Command,
        lines: Lines,
        on_message: impl FnMut(Value) + Send + 'static,
        on_exit: impl FnOnce(Option<i32>, String) + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn_bounded(command, lines, usize::MAX, on_message, on_exit)
    }

    /// The same for a program that is not trusted to keep its lines short,
    /// such as an MCP server of the person's: a line of more than `most`
    /// bytes is not kept. `on_message` gets [`too_long`] in its place.
    pub fn spawn_bounded(
        mut command: Command,
        lines: Lines,
        most: usize,
        mut on_message: impl FnMut(Value) + Send + 'static,
        on_exit: impl FnOnce(Option<i32>, String) + Send + 'static,
    ) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        hide_console(&mut command);
        let (mut process, group) = group::spawn(&mut command)?;
        let pid = process.id();
        let group = Arc::new(group);
        let stdin = process.stdin.take().expect("piped");
        let stdout = process.stdout.take().expect("piped");
        let stderr = process.stderr.take().expect("piped");
        let exit = Arc::new(Exit::default());

        {
            let group = group.clone();
            thread::spawn(move || {
                write_lines(stdin, lines);
                group.input_closed();
            });
        }
        let said = Arc::new(Mutex::new(VecDeque::new()));
        let (drained, all_read) = channel::<()>();
        {
            let (said, drained) = (said.clone(), drained.clone());
            thread::spawn(move || {
                keep_tail(stderr, &said);
                drop(drained);
            });
        }
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            while let Ok(Some(whole)) = read_line(&mut reader, &mut line, most) {
                if !whole {
                    on_message(too_long());
                // Anything else is chatter, such as a notice of an update.
                } else if let Ok(message @ Value::Object(_)) = serde_json::from_slice(&line) {
                    on_message(message);
                }
                line.clear();
            }
            drop(drained);
        });
        {
            let (group, exit) = (group.clone(), exit.clone());
            thread::spawn(move || {
                let code = group.wait(process);
                // Nobody sends anything: this waits for both readers to go.
                let _ = all_read.recv_timeout(DRAIN);
                let said: Vec<u8> = said.lock().unwrap().iter().copied().collect();
                on_exit(code, String::from_utf8_lossy(&said).trim().to_owned());
                *exit.ended.lock().unwrap() = Some(code);
                exit.changed.notify_all();
            });
        }
        Ok(Self { group, exit, pid })
    }

    /// The process that was started. What it starts descends from it.
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Whether it ended within `timeout`, and all it wrote was read.
    pub fn wait(&self, timeout: Duration) -> bool {
        let ended = self.exit.ended.lock().unwrap();
        let waited = self
            .exit
            .changed
            .wait_timeout_while(ended, timeout, |ended| ended.is_none());
        waited.unwrap().0.is_some()
    }

    /// Ends it with all that it started, by force after `grace`. False when
    /// something may still run.
    pub fn stop(&self, grace: Duration) -> bool {
        if self.exit.ended.lock().unwrap().is_some() {
            return true;
        }
        let gone = self.group.end(grace);
        self.wait(DRAIN + Duration::from_secs(1)) && gone
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop(Duration::from_millis(500));
    }
}

/// What stands for a line that was longer than allowed.
pub fn too_long() -> Value {
    serde_json::json!({ TOO_LONG: true })
}

/// Whether `message` is [`too_long`].
pub fn is_too_long(message: &Value) -> bool {
    message[TOO_LONG] == true
}

const TOO_LONG: &str = "nightherd_line_too_long";

/// Reads one line into `line`: `Some(true)` for a whole one, `Some(false)`
/// for one of more than `most` bytes, of which nothing is kept, and `None`
/// at the end.
fn read_line(reader: &mut impl BufRead, line: &mut Vec<u8>, most: usize) -> io::Result<Option<bool>> {
    let (mut any, mut whole) = (false, true);
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(any.then_some(whole));
        }
        any = true;
        let (taken, ended) = match buffer.iter().position(|byte| *byte == b'\n') {
            Some(at) => (at + 1, true),
            None => (buffer.len(), false),
        };
        if whole && line.len().saturating_add(taken) <= most {
            line.extend_from_slice(&buffer[..taken]);
        } else {
            whole = false;
            line.clear();
        }
        reader.consume(taken);
        if ended {
            return Ok(Some(whole));
        }
    }
}

fn write_lines(mut stdin: ChildStdin, lines: Lines) {
    while let Ok(Line::Text(line)) = lines.0.recv() {
        if stdin.write_all(&line).and_then(|()| stdin.flush()).is_err() {
            break;
        }
    }
}

/// Reads to the end, so that the pipe never fills up, and keeps the last of it.
fn keep_tail(mut pipe: impl Read, tail: &Mutex<VecDeque<u8>>) {
    let mut buffer = [0; 4096];
    while let Ok(n @ 1..) = pipe.read(&mut buffer) {
        let mut tail = tail.lock().unwrap();
        tail.extend(&buffer[..n]);
        let over = tail.len().saturating_sub(STDERR_BYTES);
        tail.drain(..over);
    }
}

/// A command for an argv. `path` is the `PATH` it is started with, if that is not the daemon's.
pub fn command(argv: &[String], path: Option<&str>) -> io::Result<Command> {
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "there is no program to start",
        ));
    };
    let mut command = Command::new(find(program, path));
    command.args(args);
    // The daemon's own terminal, if it runs in one. The harness is in none, and
    // with this what it starts would pass for the daemon, which no bot is.
    command.env_remove("HC_TERMINAL_ID");
    // Tokens that the daemon was started with, or has from the vault, are not a bot's.
    crate::vault::scrub(&mut command);
    Ok(command)
}

/// On Windows npm installs programs as `.cmd` files, which a bare name does not find.
#[cfg(windows)]
fn find(program: &str, path: Option<&str>) -> std::path::PathBuf {
    let bare = Path::new(program);
    if bare.extension().is_some() || bare.components().count() > 1 {
        return bare.into();
    }
    let path = path.map(Into::into).or_else(|| std::env::var_os("PATH"));
    let path = path.unwrap_or_default();
    let mut places = std::env::split_paths(&path)
        .flat_map(|dir| ["exe", "cmd", "bat"].map(|ext| dir.join(program).with_extension(ext)));
    places
        .find(|place| place.is_file())
        .unwrap_or_else(|| bare.into())
}

#[cfg(not(windows))]
fn find<'a>(program: &'a str, _path: Option<&str>) -> &'a Path {
    Path::new(program)
}

#[cfg(unix)]
mod group {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt;
    use std::process::Child as Process;
    use std::time::Instant;

    /// Waits for the end of its input, which is the daemon's, and then ends
    /// process group `$1` and what the process started outside of it. Its output is
    /// the input of the harness: many end by themselves without one, and nobody
    /// could tell any more what they had started. A line says to let go of it.
    /// No `--` before a group: dash takes it for a process.
    const GUARD: &str = r#"
trap '' HUP INT TERM
while read -r _; do exec >&-; done
tree=$(ps -A -o pid= -o ppid= | awk -v root="$1" '
    { parent[$1] = $2 }
    END { for (pid in parent) {
        p = pid
        while (p in parent && p != root) p = parent[p]
        if (p == root) print pid
    } }')
kill -TERM "-$1"
sleep 2
kill -KILL "-$1"
[ -z "$tree" ] || kill -KILL $tree
"#;

    /// A process id, and when it started: ids are used again.
    type Id = (i32, String);

    pub struct Group {
        id: i32,
        /// Until it is reaped nobody else can have its id.
        alive: Mutex<bool>,
        guard: Mutex<Option<Process>>,
    }

    pub fn spawn(command: &mut Command) -> io::Result<(Process, Group)> {
        let process = command.process_group(0).spawn()?;
        let input = process.stdin.as_ref().expect("piped").as_fd();
        let input = input
            .try_clone_to_owned()
            .map_or(Stdio::null(), Stdio::from);
        let id = process.id() as i32;
        let guard = Command::new("/bin/sh")
            .args(["-c", GUARD, "nightherd-guard", &id.to_string()])
            .stdin(Stdio::piped())
            .stdout(input)
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let group = Group {
            id,
            alive: Mutex::new(true),
            // Without it only a daemon that is killed leaves something behind.
            guard: Mutex::new(guard.ok()),
        };
        Ok((process, group))
    }

    impl Group {
        /// Waits for its end, and ends what is left of its group.
        pub fn wait(&self, mut process: Process) -> Option<i32> {
            loop {
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                let flags = libc::WEXITED | libc::WNOWAIT;
                let waited = unsafe {
                    libc::waitid(libc::P_PID, self.id as libc::id_t, info.as_mut_ptr(), flags)
                };
                let error = io::Error::last_os_error();
                if waited == 0 || error.kind() != io::ErrorKind::Interrupted {
                    break;
                }
            }
            let mut alive = self.alive.lock().unwrap();
            self.signal(libc::SIGKILL);
            if let Some(mut guard) = self.guard.lock().unwrap().take() {
                let _ = guard.kill();
                let _ = guard.wait();
            }
            let status = process.wait();
            *alive = false;
            status.ok().and_then(|status| status.code())
        }

        /// The harness is to see the end of its input, too.
        pub fn input_closed(&self) {
            if let Some(guard) = self.guard.lock().unwrap().as_mut()
                && let Some(told) = guard.stdin.as_mut()
            {
                let _ = told.write_all(b"\n");
            }
        }

        pub fn end(&self, grace: Duration) -> bool {
            let started = {
                let alive = self.alive.lock().unwrap();
                if !*alive {
                    return true;
                }
                let started = self.descendants();
                self.signal(libc::SIGTERM);
                started
            };
            let end = Instant::now() + grace;
            while Instant::now() < end && *self.alive.lock().unwrap() {
                thread::sleep(Duration::from_millis(20));
            }
            {
                let alive = self.alive.lock().unwrap();
                if *alive {
                    self.signal(libc::SIGKILL);
                }
            }
            // Its tools may take a moment longer than it does.
            let end = Instant::now() + Duration::from_secs(1);
            loop {
                let left: Vec<_> = running()
                    .into_keys()
                    .filter(|id| started.contains(id))
                    .collect();
                if left.is_empty() {
                    return true;
                }
                if Instant::now() >= end {
                    return false;
                }
                for (pid, _) in left {
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                thread::sleep(Duration::from_millis(50));
            }
        }

        fn signal(&self, signal: i32) {
            unsafe { libc::kill(-self.id, signal) };
        }

        fn descendants(&self) -> HashSet<Id> {
            let running = running();
            let mut pids = HashSet::from([self.id]);
            loop {
                let before = pids.len();
                let children = running.iter().filter(|(_, parent)| pids.contains(parent));
                let children: Vec<_> = children.map(|((pid, _), _)| *pid).collect();
                pids.extend(children);
                if pids.len() == before {
                    break;
                }
            }
            running
                .into_keys()
                .filter(|(pid, _)| *pid != self.id && pids.contains(pid))
                .collect()
        }
    }

    /// Every process by id and start, with its parent. Empty when there is no `ps`.
    fn running() -> HashMap<Id, i32> {
        let mut ps = Command::new("ps");
        // One option each: BSD takes everything after a `=` for the heading.
        ps.args([
            "-A", "-o", "pid=", "-o", "ppid=", "-o", "stat=", "-o", "lstart=",
        ]);
        ps.env("LC_ALL", "C");
        let Ok(out) = crate::process::run(&mut ps, Duration::from_secs(5)) else {
            return HashMap::new();
        };
        let read = |line: &str| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let parent = words.next()?.parse().ok()?;
            // A zombie runs no more; its parent has yet to notice.
            let running = !words.next()?.starts_with('Z');
            let start = words.collect::<Vec<_>>().join(" ");
            running.then_some(((pid, start), parent))
        };
        out.stdout.lines().filter_map(read).collect()
    }
}

#[cfg(windows)]
mod group {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child as Process;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};

    // Declared here since windows-sys has them behind a feature of their own.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> HANDLE;
        fn SetInformationJobObject(
            job: HANDLE,
            class: i32,
            info: *const c_void,
            length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: HANDLE, process: HANDLE) -> i32;
        fn TerminateJobObject(job: HANDLE, code: u32) -> i32;
    }

    const EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        process_time: i64,
        job_time: i64,
        flags: u32,
        minimum_working_set: usize,
        maximum_working_set: usize,
        active_processes: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        process_memory: usize,
        job_memory: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    /// A job ends all its processes when its last handle closes, so also with the daemon.
    pub struct Group {
        job: HANDLE,
        ended: Mutex<bool>,
        changed: Condvar,
    }

    // The handle is only used with calls that any thread may make.
    unsafe impl Send for Group {}
    unsafe impl Sync for Group {}

    pub fn spawn(command: &mut Command) -> io::Result<(Process, Group)> {
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let group = Group {
            job,
            ended: Mutex::new(false),
            changed: Condvar::new(),
        };
        let mut limits = ExtendedLimits::default();
        limits.basic.flags = LIMIT_KILL_ON_JOB_CLOSE;
        let length = std::mem::size_of::<ExtendedLimits>() as u32;
        let info = (&raw const limits).cast();
        if unsafe { SetInformationJobObject(job, EXTENDED_LIMIT_INFORMATION, info, length) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut process = command.spawn()?;
        // What it starts from now on is in the job too. It has hardly begun by then.
        if unsafe { AssignProcessToJobObject(job, process.as_raw_handle()) } == 0 {
            let error = io::Error::last_os_error();
            let _ = process.kill();
            return Err(error);
        }
        Ok((process, group))
    }

    impl Group {
        pub fn wait(&self, mut process: Process) -> Option<i32> {
            let status = process.wait();
            unsafe { TerminateJobObject(self.job, 1) };
            *self.ended.lock().unwrap() = true;
            self.changed.notify_all();
            status.ok().and_then(|status| status.code())
        }

        pub fn input_closed(&self) {}

        /// There is no polite way to ask for it here but the end of its input.
        pub fn end(&self, _grace: Duration) -> bool {
            unsafe { TerminateJobObject(self.job, 1) };
            let ended = self.ended.lock().unwrap();
            let waited = self
                .changed
                .wait_timeout_while(ended, Duration::from_secs(5), |ended| !*ended);
            *waited.unwrap().0
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.job) };
        }
    }
}
