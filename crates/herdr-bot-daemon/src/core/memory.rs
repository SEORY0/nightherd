//! A core in memory, for tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use super::{
    CoreClient, CoreError, CoreEvent, CoreInfo, Interrupted, Launch, Report, Screen, Status, Terminal, TerminalRecord, Waited,
    is_bare_shell,
};

#[derive(Default)]
pub struct MemoryCore {
    state: Mutex<MemoryState>,
}

#[derive(Default)]
pub struct MemoryState {
    pub terminals: BTreeMap<String, MemoryTerminal>,
    pub started: usize,
    /// Every call fails as it does without hc.
    pub down: bool,
    /// Errors for the next sends, first one first.
    pub send_errors: Vec<CoreError>,
    pub start_error: Option<CoreError>,
    /// What the next look of `watch` passes on.
    pub events: Vec<CoreEvent>,
    /// The processes of terminals, by their addresses, for those that have one.
    pub pids: BTreeMap<String, u32>,
    /// Files put beside terminals: the terminal and the file.
    pub puts: Vec<(String, PathBuf)>,
    /// This core is an older one, which has only what the daemon always used.
    pub old: bool,
}

pub struct MemoryTerminal {
    pub launch: Launch,
    pub status: Status,
    pub received: Vec<String>,
    pub parent: Option<String>,
    /// What it shows. What is typed in is echoed here, as a terminal does.
    pub screen: String,
    /// What its program says of its work, for one that reports.
    pub report: Report,
    /// The keys pressed in it, each call's together.
    pub keys: Vec<Vec<String>>,
    /// How often its stop key was pressed.
    pub interrupts: usize,
    /// What pressing the stop key comes to. `Stopped` also ends the turn of a
    /// program that reports, and `Exited` ends the terminal.
    pub on_interrupt: Interrupted,
    /// Keys that stop its work, for a program that has some of its own.
    pub stops_on: Vec<String>,
    /// What it prints once it has stopped.
    pub when_stopped: String,
}

impl MemoryTerminal {
    /// One that shows nothing yet, and reports nothing but `status`.
    pub fn new(launch: Launch, status: Status) -> Self {
        Self {
            parent: launch.parent.clone(),
            launch,
            status,
            received: Vec::new(),
            screen: String::new(),
            report: Report::default(),
            keys: Vec::new(),
            interrupts: 0,
            on_interrupt: Interrupted::Unknown,
            stops_on: Vec::new(),
            when_stopped: String::new(),
        }
    }
}

impl MemoryCore {
    pub fn state(&self) -> MutexGuard<'_, MemoryState> {
        self.state.lock().unwrap()
    }

    pub fn set_status(&self, address: &str, status: Status) {
        self.state().terminals.get_mut(address).unwrap().status = status;
    }

    /// What a reboot does to a kept terminal: a shell is there instead of the program.
    pub fn lose_program(&self, address: &str) {
        let mut state = self.state();
        let terminal = state.terminals.get_mut(address).unwrap();
        terminal.launch.argv = vec!["/bin/zsh".into(), "-l".into()];
        terminal.status = Status::Unknown;
    }

    pub fn received(&self, address: &str) -> Vec<String> {
        self.state().terminals[address].received.clone()
    }

    /// The program writes something to its screen.
    pub fn print(&self, address: &str, text: &str) {
        self.state().terminals.get_mut(address).unwrap().screen.push_str(text);
    }

    /// The program says more of its work than the word.
    pub fn report(&self, address: &str, status: Status, report: Report) {
        let mut state = self.state();
        let terminal = state.terminals.get_mut(address).unwrap();
        terminal.status = status;
        terminal.report = Report { reported: true, ..report };
    }

    fn missing(old: bool, what: &str) -> Result<(), CoreError> {
        match old {
            true => Err(CoreError::Failed(format!("hc failed: error: unrecognized subcommand '{what}'"))),
            false => Ok(()),
        }
    }

    fn up(&self) -> Result<MutexGuard<'_, MemoryState>, CoreError> {
        let state = self.state();
        if state.down {
            return Err(CoreError::Unavailable("core is down".into()));
        }
        Ok(state)
    }
}

impl CoreClient for MemoryCore {
    fn probe(&self) -> Result<CoreInfo, CoreError> {
        self.up().map(|_| CoreInfo {
            hc: PathBuf::from("memory"),
            version: "hc 0.0.0".into(),
        })
    }

    fn find(&self, label: &str, value: &str) -> Result<Option<Terminal>, CoreError> {
        let state = self.up()?;
        let mut terminals = state.terminals.iter();
        let found = terminals
            .find(|(_, t)| t.launch.labels.get(label).is_some_and(|v| v == value))
            .map(|(address, t)| Terminal {
                address: address.clone(),
                status: t.status,
            });
        Ok(found)
    }

    fn get(&self, address: &str) -> Result<Option<TerminalRecord>, CoreError> {
        let state = self.up()?;
        Ok(state.terminals.get(address).map(|t| TerminalRecord {
            labels: t.launch.labels.clone(),
            parent: t.parent.clone(),
            bare_shell: is_bare_shell(&t.launch.argv),
            status: t.status,
            report: Report { reported: t.report.reported || t.status != Status::Unknown, ..t.report.clone() },
        }))
    }

    /// The program reports nothing until a test says so.
    fn start(&self, launch: &Launch) -> Result<String, CoreError> {
        let mut state = self.up()?;
        if let Some(error) = state.start_error.clone() {
            return Err(error);
        }
        state.started += 1;
        let address = format!("t{}", state.started);
        let terminal = MemoryTerminal::new(launch.clone(), Status::Unknown);
        state.terminals.insert(address.clone(), terminal);
        Ok(address)
    }

    /// A prompt starts a turn, as an agent's would. As hc: whoever took the
    /// program for idle is refused when it is not, a blocked one takes
    /// nothing, and one that says nothing of itself goes on saying nothing.
    fn send(&self, terminal: &Terminal, text: &str) -> Result<(), CoreError> {
        let mut state = self.up()?;
        if !state.send_errors.is_empty() {
            return Err(state.send_errors.remove(0));
        }
        let target = state
            .terminals
            .get_mut(&terminal.address)
            .ok_or_else(|| CoreError::NotReady("no such terminal".into()))?;
        let mismatch = terminal.status == Status::Idle && target.status != Status::Idle;
        if mismatch || matches!(target.status, Status::Blocked | Status::Error) {
            return Err(CoreError::NotReady("busy".into()));
        }
        target.received.push(text.to_owned());
        target.screen.push_str(&format!("{text}\n"));
        if target.status != Status::Unknown {
            target.status = Status::Working;
        }
        Ok(())
    }

    fn read(&self, address: &str, _lines: usize) -> Result<Screen, CoreError> {
        let state = self.up()?;
        Self::missing(state.old, "read")?;
        let terminal = state.terminals.get(address);
        let terminal = terminal.ok_or_else(|| CoreError::NotReady("no such terminal".into()))?;
        Ok(Screen { text: terminal.screen.clone(), complete: true })
    }

    fn keys(&self, address: &str, keys: &[String]) -> Result<(), CoreError> {
        let mut state = self.up()?;
        Self::missing(state.old, "keys")?;
        let terminal = state.terminals.get_mut(address);
        let terminal = terminal.ok_or_else(|| CoreError::NotReady("no such terminal".into()))?;
        terminal.keys.push(keys.to_vec());
        if keys.iter().any(|key| terminal.stops_on.contains(key)) {
            let said = terminal.when_stopped.clone();
            terminal.screen.push_str(&said);
            if terminal.status == Status::Working {
                terminal.status = Status::Idle;
            }
        }
        Ok(())
    }

    fn interrupt(&self, address: &str, _timeout: Duration) -> Result<Interrupted, CoreError> {
        let mut state = self.up()?;
        Self::missing(state.old, "interrupt")?;
        let terminal = state.terminals.get_mut(address);
        let terminal = terminal.ok_or_else(|| CoreError::NotReady("no such terminal".into()))?;
        terminal.interrupts += 1;
        let outcome = terminal.on_interrupt;
        match outcome {
            Interrupted::Stopped => {
                let said = terminal.when_stopped.clone();
                terminal.screen.push_str(&said);
                if terminal.status == Status::Working {
                    terminal.status = Status::Idle;
                }
            }
            Interrupted::Exited => drop(state.terminals.remove(address)),
            Interrupted::StillWorking | Interrupted::Unknown => {}
        }
        Ok(outcome)
    }

    /// Never waits: it says how things stand.
    fn wait(&self, address: &str, output: Option<&str>, _timeout: Duration) -> Result<Waited, CoreError> {
        let state = self.up()?;
        Self::missing(state.old, "wait")?;
        let Some(terminal) = state.terminals.get(address) else {
            return Ok(Waited { ended: true, reason: "exit".into(), status: Status::Unknown });
        };
        let status = terminal.status;
        if output.is_some_and(|output| terminal.screen.contains(output)) {
            return Ok(Waited { ended: true, reason: "output".into(), status });
        }
        let stopped = status != Status::Working && status != Status::Unknown;
        let reason = if stopped { "status" } else { "timeout" };
        Ok(Waited { ended: stopped, reason: reason.into(), status })
    }

    /// The file stays where it is: this core is on the same machine.
    fn put(&self, address: &str, file: &Path) -> Result<PathBuf, CoreError> {
        let mut state = self.up()?;
        Self::missing(state.old, "put")?;
        if !state.terminals.contains_key(address) {
            return Err(CoreError::NotReady("no such terminal".into()));
        }
        state.puts.push((address.to_owned(), file.to_path_buf()));
        Ok(file.to_path_buf())
    }

    fn kill(&self, address: &str) -> Result<(), CoreError> {
        let mut state = self.up()?;
        let mut ended = vec![address.to_owned()];
        while let Some(address) = ended.pop() {
            state.terminals.remove(&address);
            let children = state.terminals.iter().filter(|(_, t)| t.parent.as_ref() == Some(&address) && !t.launch.outlive_parent);
            ended.extend(children.map(|(address, _)| address.clone()));
        }
        Ok(())
    }

    fn processes(&self) -> Result<Vec<super::Process>, CoreError> {
        let state = self.up()?;
        let known = state.pids.iter().filter_map(|(address, pid)| Some((*pid, state.terminals.get(address)?.launch.labels.clone())));
        Ok(known.collect())
    }

    fn watch(&self, each: &mut dyn FnMut(Option<CoreEvent>) -> bool) -> Result<(), CoreError> {
        loop {
            let events = std::mem::take(&mut self.up()?.events);
            for event in events.into_iter().map(Some).chain([None]) {
                if !each(event) {
                    return Ok(());
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}
