//! A service over a scratch home and a core in memory, with a clock tests move.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use herdr_bot_daemon::core::Status;
use herdr_bot_daemon::core::memory::MemoryCore;
use herdr_bot_daemon::search::embed::Embedder;
use herdr_bot_daemon::service::RetryPolicy;
use herdr_bot_daemon::summaries::{Nobody, Scribe};
use herdr_bot_daemon::{BotHome, Request, Service, ServiceOptions};
use serde_json::{Value, json};

/// The harnesses as they are, but none verified to run without a terminal:
/// the bots of these tests stay in terminals unless they are told otherwise.
pub fn in_terminals() -> herdr_bot_daemon::service::Harnesses {
    use herdr_bot_daemon::harness::registry::{self, Verification};
    Box::new(|home| {
        let (mut harnesses, problems) = registry::list(home)?;
        for harness in &mut harnesses {
            if harness.verified == Verification::Live {
                harness.verified = Verification::ProtocolOnly;
            }
        }
        Ok((harnesses, problems))
    })
}

/// What a bot reads of what was typed to it: a terminal is not typed what its
/// bot is told about itself, but the name of a file with it, which the bot
/// reads. That file's text stands here in place of the line that names it.
pub fn as_read(typed: &str) -> String {
    let Some((before, rest)) = typed.split_once("Read the file ") else {
        return typed.to_owned();
    };
    let Some((path, after)) = rest.split_once(" before you go on.") else {
        return typed.to_owned();
    };
    let text = std::fs::read_to_string(path).unwrap();
    format!("{before}{}{after}", text.trim_end())
}

/// A scribe of the tests: it answers what it was told to, in that order,
/// and keeps what it was asked. With nothing left to answer it fails.
#[derive(Default)]
pub struct Scripted {
    pub answers: Mutex<VecDeque<String>>,
    /// The instructions and the input of each question.
    pub asked: Mutex<Vec<(String, String)>>,
    /// What happens once while it writes its next answer, if a test says so.
    pub during: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Scripted {
    pub fn answer(&self, text: impl Into<String>) {
        self.answers.lock().unwrap().push_back(text.into());
    }

    /// Has `happen` take place while the next answer is written.
    pub fn during(&self, happen: impl FnOnce() + Send + 'static) {
        *self.during.lock().unwrap() = Some(Box::new(happen));
    }

    pub fn asked(&self) -> Vec<(String, String)> {
        self.asked.lock().unwrap().clone()
    }
}

impl Scribe for Scripted {
    fn write(&self, instructions: &str, input: &str) -> std::io::Result<String> {
        self.asked.lock().unwrap().push((instructions.to_owned(), input.to_owned()));
        let during = self.during.lock().unwrap().take();
        if let Some(during) = during {
            during();
        }
        let answer = self.answers.lock().unwrap().pop_front();
        answer.ok_or_else(|| std::io::Error::other("nothing to answer"))
    }
}

pub struct Rig {
    pub tmp: tempfile::TempDir,
    pub core: Arc<MemoryCore>,
    pub clock: Arc<AtomicU64>,
    pub service: Option<Arc<Service>>,
    /// Who writes summaries and looks back for memory: nobody unless a test says so.
    pub scribe: Option<Arc<Scripted>>,
    /// What search goes by besides words: nothing unless a test says so.
    pub embedder: Option<Arc<dyn Embedder>>,
}

impl Rig {
    pub fn new() -> Self {
        let mut rig = Self {
            tmp: tempfile::tempdir().unwrap(),
            core: Arc::default(),
            // 2026-12-22T00:00:00Z
            clock: Arc::new(AtomicU64::new(1_797_897_600_000)),
            service: None,
            scribe: None,
            embedder: None,
        };
        rig.restart();
        rig
    }

    /// One whose background work is written by a scribe of the test's.
    pub fn with_scribe() -> (Self, Arc<Scripted>) {
        let mut rig = Self::new();
        let scribe = Arc::new(Scripted::default());
        rig.scribe = Some(scribe.clone());
        rig.restart();
        (rig, scribe)
    }

    pub fn home(&self) -> BotHome {
        BotHome::at(self.tmp.path()).unwrap()
    }

    pub fn restart(&mut self) {
        self.service = None;
        let service = Service::open(&self.home(), self.core.clone(), self.options());
        self.service = Some(Arc::new(service.unwrap()));
    }

    pub fn options(&self) -> ServiceOptions {
        let clock = self.clock.clone();
        ServiceOptions {
            retry: RetryPolicy { max_attempts: 3, base_ms: 100, max_ms: 150, defer_ms: 50 },
            flush_interval: Duration::from_millis(10),
            clock: Box::new(move || clock.load(Ordering::Relaxed)),
            // The tests' GitHub is a folder.
            cloud_remote: Box::new(|url| std::path::Path::new(url).is_dir()),
            // A folder whose name says so stands for a public repository, and one for a repository that cannot be looked up.
            cloud_visibility: Box::new(|url| match url {
                url if url.contains("public") => herdr_bot_daemon::cloud::Visibility::Public,
                url if url.contains("unknown") => herdr_bot_daemon::cloud::Visibility::Unknown("GitHub could not be asked".into()),
                _ => herdr_bot_daemon::cloud::Visibility::Private,
            }),
            harnesses: in_terminals(),
            scribe: match &self.scribe {
                Some(scribe) => scribe.clone(),
                None => Arc::new(Nobody),
            },
            embedder: self.embedder.clone(),
            ..Default::default()
        }
    }

    pub fn advance(&self, ms: u64) {
        self.clock.fetch_add(ms, Ordering::Relaxed);
    }

    pub fn service(&self) -> &Arc<Service> {
        self.service.as_ref().unwrap()
    }

    /// The body, or the error's code.
    pub fn ask(&self, op: &str, params: Value) -> Result<Value, String> {
        let mut request = Request::new(op);
        request.params = params.as_object().unwrap().clone();
        let response = self.service().handle(&request);
        if response.ok { Ok(response.body) } else { Err(response.code.unwrap()) }
    }

    pub fn ok(&self, op: &str, params: Value) -> Value {
        let mut request = Request::new(op);
        request.params = params.as_object().unwrap().clone();
        let response = self.service().handle(&request);
        assert!(response.ok, "{op} {params}: {:?}", response.error);
        response.body
    }

    /// A bot with a running, idle terminal; returns its address.
    pub fn bot(&self, id: &str, settings: Value) -> String {
        let mut params = settings;
        params["id"] = json!(id);
        self.ok("bot.create", params);
        self.start(id)
    }

    pub fn start(&self, id: &str) -> String {
        let started = self.ok("bot.start", json!({"id": id, "restart": true}));
        let address = started["terminal"]["address"].as_str().unwrap().to_owned();
        self.core.set_status(&address, Status::Idle);
        address
    }

    /// Sends one message and delivers it, as one turn of the bot; returns what it reads.
    pub fn say(&self, bot: &str, address: &str, text: &str) -> String {
        self.ok("message.send", json!({"bot": bot, "text": text}));
        self.deliver(bot, address)
    }

    /// Types the bot's next message in and lets the turn end. Returns it as the
    /// bot reads it (see [`as_read`]).
    pub fn deliver(&self, bot: &str, address: &str) -> String {
        self.core.set_status(address, Status::Idle);
        let flushed = json!(self.service().flush_bot(bot, true).unwrap());
        assert_eq!(flushed["outcome"], "delivered", "{flushed}");
        self.core.set_status(address, Status::Idle);
        as_read(&self.core.received(address).pop().unwrap())
    }

    pub fn write(&self, path: impl AsRef<Path>, text: &str) {
        let path = self.tmp.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn read(&self, path: impl AsRef<Path>) -> String {
        std::fs::read_to_string(self.tmp.path().join(path)).unwrap()
    }
}
