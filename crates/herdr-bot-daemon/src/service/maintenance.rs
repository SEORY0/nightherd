//! Looking after what the daemon keeps: the logs of conversations are made
//! shorter once they grew long (see `compact`), and the files of chats that
//! nothing names any more are removed (see `Blobs::gc`).
//!
//! The daemon does both now and then by itself, and only to logs that are
//! over the limits of its policy. `maintenance.compact` does it when the
//! person asks, which is `nightherd-botd compact`.

use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use super::{Params, Reply, Service};
use crate::blobs::{self, GcReport};
use crate::registry;
use crate::store::Store;

/// What under `.state` is not read for the names of blobs: the blobs
/// themselves, what is encrypted, what is on its way out, what is made
/// from the timelines and can be made again, and what others wrote
/// (connectors' plugins and the packs of skills), which names no chat's file.
const NOT_READ: [&str; 8] = [
    "blobs", "vault", "trash", "ep", "lock", "search", "plugins", "library",
];
/// Deeper than anything the daemon writes.
const DEEPEST: usize = 16;
/// The copies that bots were given, under `inbox/<bot>/`.
const COPIES: &str = "files";
/// Under `browser/<bot>/`: Chrome's own files, and what a bot downloaded.
const BROWSERS_OWN: [&str; 2] = ["profile", "downloads"];

impl Service {
    /// `maintenance.compact`: compacts the logs now, of one bot or of all
    /// bots and rooms, and removes the files that nothing names any more.
    /// `force` takes logs under the policy's limits as well, and files
    /// however new they are. The person's alone.
    pub(super) fn maintenance_compact(&self, params: Params) -> Reply {
        params.only(&["bot", "force", "caller"])?;
        self.person_only(&params)?;
        let bot = params.optional::<String>("bot")?;
        if let Some(bot) = &bot {
            registry::load(&self.home, bot)?;
        }
        let force = params.has("force") && params.flag("force")?;
        Ok(self.compact_now(bot.as_deref(), force))
    }

    /// Compacts and cleans up, and says what came of it. Nothing that fails
    /// keeps the rest from being done: it is told under `problems`.
    pub fn compact_now(&self, only: Option<&str>, force: bool) -> Value {
        let policy = &self.options.compact;
        let now = self.now();
        let mut store = self.store();
        let (logs, mut problems) = store.compact(only, now, policy, force);
        // With the store held: no message is written while its files are looked for.
        let min_age = if force {
            Duration::ZERO
        } else {
            policy.blob_min_age
        };
        let cleaned = match self.blob_refs(&store) {
            Ok(referenced) => self.blobs().gc(&referenced, min_age),
            Err(e) => Err(e),
        };
        drop(store);
        let cleaned = cleaned.unwrap_or_else(|e| {
            problems.push(format!("the files of chats were left as they are: {e}"));
            GcReport::default()
        });
        let from_logs: u64 = logs.iter().map(|log| log.reclaimed()).sum();
        if !logs.is_empty() || cleaned.files() > 0 {
            // What a search found in the lines that went is made anew from what is left.
            self.background_soon();
        }
        json!({
            "logs": logs,
            "blobs": cleaned,
            "reclaimed_bytes": from_logs + cleaned.bytes(),
            "reclaimed_files": cleaned.files(),
            "forced": force,
            "problems": problems,
        })
    }

    /// Every blob that something still names: all that is written under
    /// `.state` (the logs and timelines, rooms, channels, drafts, jobs,
    /// routines, what the browsers did), and what the browsers that run now
    /// show. Fails rather than leave a file out: what is not in the set is
    /// removed.
    pub(super) fn blob_refs(&self, _held: &Store) -> io::Result<HashSet<String>> {
        let mut found = HashSet::new();
        let state = self.home.state_dir();
        for entry in fs::read_dir(&state)? {
            let entry = entry?;
            let name = entry.file_name();
            if NOT_READ.iter().any(|skipped| name == *skipped) {
                continue;
            }
            names_under(&entry.path(), 0, &mut found)?;
        }
        // A picture of a page that was taken a moment ago is in no chat yet.
        if let Ok((bots, _)) = registry::list(&self.home) {
            for bot in bots {
                let Ok(status) = self.browser.status(&bot.id) else {
                    continue;
                };
                found.extend(status.last_screenshot);
                found.extend(status.handover.map(|handover| handover.screenshot_blob));
            }
        }
        Ok(found)
    }

    /// Now and then, on a thread of its own: no delivery waits for it longer
    /// than one log takes.
    pub(super) fn maintenance_tend(self: &Arc<Self>) {
        // Only the daemon: a command that stands in for it is over in a moment.
        if !self.options.sessions {
            return;
        }
        let policy = &self.options.compact;
        let now = self.now();
        let due = self.maintenance_due_ms.load(Ordering::Relaxed);
        if due == 0 {
            let first = now.saturating_add(policy.first_after.as_millis() as u64);
            self.maintenance_due_ms
                .store(first.max(1), Ordering::Relaxed);
            return;
        }
        if now < due || self.maintaining.swap(true, Ordering::Relaxed) {
            return;
        }
        let next = now.saturating_add(policy.every.as_millis() as u64);
        self.maintenance_due_ms
            .store(next.max(1), Ordering::Relaxed);
        let service = Arc::clone(self);
        let work = thread::Builder::new()
            .name("nightherd-botd-maintenance".into())
            .spawn(move || {
                // Cleared however the work ends, a panic included, so that
                // later ticks are not skipped until the daemon restarts.
                let _done = Done(&service);
                let came = service.compact_now(None, false);
                for problem in came["problems"].as_array().into_iter().flatten() {
                    eprintln!(
                        "nightherd-botd: maintenance: {}",
                        problem.as_str().unwrap_or_default()
                    );
                }
            });
        if let Err(e) = work {
            self.maintaining.store(false, Ordering::Relaxed);
            eprintln!("nightherd-botd: cannot start the maintenance: {e}");
        }
    }
}

/// Clears `maintaining` when the maintenance thread ends, however it ends.
struct Done<'a>(&'a Service);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.maintaining.store(false, Ordering::Relaxed);
    }
}

/// Reads every file under `path` for the names of blobs. Links are not
/// followed, and the folders that hold no text of the daemon's are left out.
fn names_under(path: &Path, depth: usize, found: &mut HashSet<String>) -> io::Result<()> {
    let kind = match fs::symlink_metadata(path) {
        // Gone since it was listed: a temporary file of a write, say.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        kind => kind?,
    };
    if kind.is_file() {
        return match blobs::ids_in_file(path, found) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            read => read,
        };
    }
    if !kind.is_dir() {
        return Ok(());
    }
    if depth > DEEPEST {
        // Not read is not known: nothing is removed then.
        let why = format!("{} is too deep to be read", path.display());
        return Err(io::Error::other(why));
    }
    let entries = match fs::read_dir(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        // `inbox/<bot>/files`, `browser/<bot>/profile` and `browser/<bot>/downloads`.
        if depth == 1 && (name == COPIES || BROWSERS_OWN.iter().any(|own| name == *own)) {
            continue;
        }
        names_under(&entry.path(), depth + 1, found)?;
    }
    Ok(())
}
