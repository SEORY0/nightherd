//! Which process is at the other end of a local connection, and what started
//! it. Each system has its own way to say so; one that has none says nothing,
//! and the caller goes by what else it knows.
//!
//! This tells a bot's processes from the person's as long as they stay below
//! the process that the daemon or herdr-core started for the bot. One that
//! detaches itself (its parent ends, and the system adopts it) has no such
//! line any more, and every process of the same user can read and write the
//! bots' files directly. So this keeps a bot from passing for the person by
//! accident or by following instructions too far. It is no sandbox.

/// How many parents are followed at most.
const MAX_DEPTH: usize = 64;

/// The process at the other end of a Unix socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn of_socket(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut size = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut size,
        )
    };
    (got == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

#[cfg(target_vendor = "apple")]
pub fn of_socket(stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    use std::os::fd::AsRawFd;

    let mut pid: libc::pid_t = 0;
    let mut size = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    let got = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&raw mut pid).cast(),
            &mut size,
        )
    };
    (got == 0 && pid > 0).then_some(pid as u32)
}

/// Another Unix: nobody wrote down how it tells.
#[cfg(all(
    unix,
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
))]
pub fn of_socket(_stream: &std::os::unix::net::UnixStream) -> Option<u32> {
    None
}

/// The process at the other end of a named pipe, asked at the server's end.
#[cfg(windows)]
pub fn of_pipe(pipe: &std::fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

    let mut pid = 0u32;
    let got = unsafe { GetNamedPipeClientProcessId(pipe.as_raw_handle() as _, &mut pid) };
    (got != 0 && pid > 0).then_some(pid)
}

/// The process and what started it, the nearest first. Empty when the process
/// is gone already: then nobody can say whose it was.
pub fn ancestors(pid: u32) -> Vec<u32> {
    let parents = parents();
    let mut line = Vec::new();
    let mut next = Some(pid);
    while let Some(pid) = next {
        // The first process of the system, or a line that bites its tail.
        if pid <= 1 || line.contains(&pid) || line.len() >= MAX_DEPTH {
            break;
        }
        let Some(parent) = parents.of(pid) else { break };
        line.push(pid);
        next = Some(parent);
    }
    line
}

/// Linux says it in `/proc/<pid>/stat`, after the name in brackets, which may
/// have brackets and spaces of its own.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn parent_in_stat(stat: &str) -> Option<u32> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

struct Parents {
    /// Windows has no question for one process, only a list of all.
    #[cfg(windows)]
    all: std::collections::HashMap<u32, u32>,
}

fn parents() -> Parents {
    Parents {
        #[cfg(windows)]
        all: windows::snapshot(),
    }
}

impl Parents {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn of(&self, pid: u32) -> Option<u32> {
        parent_in_stat(&std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
    }

    #[cfg(target_vendor = "apple")]
    fn of(&self, pid: u32) -> Option<u32> {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid as libc::c_int,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        (got == size).then_some(info.pbi_ppid)
    }

    #[cfg(windows)]
    fn of(&self, pid: u32) -> Option<u32> {
        self.all.get(&pid).copied()
    }

    #[cfg(all(
        unix,
        not(any(target_os = "linux", target_os = "android", target_vendor = "apple"))
    ))]
    fn of(&self, _pid: u32) -> Option<u32> {
        None
    }
}

/// The Tool Help functions of kernel32, declared here: the crate's windows-sys
/// is built without them.
#[cfg(windows)]
mod windows {
    use std::collections::HashMap;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};

    const TH32CS_SNAPPROCESS: u32 = 2;
    const MAX_PATH: usize = 260;

    #[repr(C)]
    #[allow(non_snake_case)]
    struct PROCESSENTRY32W {
        dwSize: u32,
        cntUsage: u32,
        th32ProcessID: u32,
        th32DefaultHeapID: usize,
        th32ModuleID: u32,
        cntThreads: u32,
        th32ParentProcessID: u32,
        pcPriClassBase: i32,
        dwFlags: u32,
        szExeFile: [u16; MAX_PATH],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, process: u32) -> HANDLE;
        fn Process32FirstW(snapshot: HANDLE, entry: *mut PROCESSENTRY32W) -> i32;
        fn Process32NextW(snapshot: HANDLE, entry: *mut PROCESSENTRY32W) -> i32;
    }

    /// Every process with its parent. Windows keeps the parent's number after
    /// the parent ended, and may give it to a new process: a line through such a
    /// number is wrong, which can only make a caller count for less than it is.
    pub fn snapshot() -> HashMap<u32, u32> {
        let mut all = HashMap::new();
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return all;
        }
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
        while more {
            all.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
        }
        unsafe { CloseHandle(snapshot) };
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_parent_is_read_after_a_name_with_brackets() {
        assert_eq!(parent_in_stat("42 (a) b) c) S 7 42 42 0"), Some(7));
        assert_eq!(parent_in_stat("42 (sh"), None);
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple", windows))]
    #[test]
    fn a_process_knows_what_started_it() {
        let own = std::process::id();
        let line = ancestors(own);
        assert_eq!(line.first(), Some(&own));
        assert!(line.len() >= 2, "{line:?}");
        // One that never was has no line.
        assert!(ancestors(u32::MAX - 7).is_empty());
    }

    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[test]
    fn a_socket_says_who_is_at_its_other_end() {
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(of_socket(&ours), Some(std::process::id()));
        drop(theirs);
    }

    #[cfg(unix)]
    #[test]
    fn a_child_descends_from_this_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        let line = ancestors(child.id());
        let _ = child.kill();
        let _ = child.wait();
        if cfg!(any(target_os = "linux", target_vendor = "apple")) {
            assert_eq!(line[..2], [child.id(), std::process::id()]);
        }
    }
}
