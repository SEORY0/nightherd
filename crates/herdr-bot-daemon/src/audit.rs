//! What was decided, changed and refused, for the person to look back at:
//! `<home>/.state/audit.jsonl`, one JSON line each.
//!
//! A line says when, who (`actor`), about which bot if any, what kind of thing
//! (`kind`), what in a few words (`summary`), and how it went (`outcome`). It
//! never has a secret's value: secrets are named, and every summary goes
//! through the guard's mask before it is written.
//!
//! The file does not grow without end. Beyond [`MAX_BYTES`] it becomes
//! `audit.1.jsonl`, in place of the one before, and a new one begins: so
//! between one and two times that much is kept.
//!
//! Only the process that owns the store writes it (see `service`).

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::files::{append_line, read_lines};
use crate::guard;
use crate::paths::BotHome;
use crate::store::create_private_dir;
use crate::vault;

/// Beyond this the file is put aside and begun anew.
pub const MAX_BYTES: u64 = 1024 * 1024;
/// A summary is a line, not a report.
const MAX_SUMMARY_CHARS: usize = 400;
const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 5_000;

/// Who did it, when it was nobody else.
pub const PERSON: &str = "person";
pub const DAEMON: &str = "daemon";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub at: String,
    /// `person`, `daemon`, `bot:<id>` or `task:<id>`.
    pub actor: String,
    /// The bot it is about, if it is about one.
    pub bot: Option<String>,
    /// `approval`, `permission`, `routine`, `secret`, `draft`, `refused`, `settings`.
    pub kind: String,
    pub summary: String,
    /// How it went: `allowed`, `denied`, `changed`, `created`, `sent`, `refused`...
    pub outcome: String,
}

/// The record of one home.
pub struct Audit {
    dir: PathBuf,
    /// One writer at a time, so that no line is put aside half written.
    writing: Mutex<()>,
}

impl Audit {
    pub fn new(home: &BotHome) -> Self {
        Self {
            dir: home.state_dir(),
            writing: Mutex::default(),
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("audit.jsonl")
    }

    fn older(&self) -> PathBuf {
        self.dir.join("audit.1.jsonl")
    }

    /// Adds a line. What looks like a secret in the summary is masked first.
    pub fn add(&self, mut record: Record) -> io::Result<()> {
        record.summary = clean(&record.summary);
        let _writing = self.writing.lock().unwrap();
        create_private_dir(&self.dir)?;
        let file = self.file();
        if fs::metadata(&file).is_ok_and(|file| file.len() > MAX_BYTES) {
            // Windows does not rename over a file that is there.
            let _ = fs::remove_file(self.older());
            fs::rename(&file, self.older())?;
        }
        append_line(&file, &serde_json::to_vec(&record)?)
    }

    /// The latest first. `bot`: only what is about that bot.
    pub fn list(&self, bot: Option<&str>, limit: Option<usize>) -> io::Result<Vec<Record>> {
        let limit = limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
        let _writing = self.writing.lock().unwrap();
        let mut all = Vec::new();
        for file in [self.older(), self.file()] {
            read_lines(&file, |line| {
                let record: Record = serde_json::from_slice(line)?;
                if bot.is_none_or(|bot| record.bot.as_deref() == Some(bot)) {
                    all.push(record);
                }
                Ok(())
            })?;
        }
        all.reverse();
        all.truncate(limit);
        Ok(all)
    }

    /// Every line that is kept, the oldest first: for counting (see `metrics`).
    pub fn all(&self) -> io::Result<Vec<Record>> {
        let _writing = self.writing.lock().unwrap();
        let mut all = Vec::new();
        for file in [self.older(), self.file()] {
            read_lines(&file, |line| {
                all.push(serde_json::from_slice(line)?);
                Ok(())
            })?;
        }
        Ok(all)
    }

    /// Takes in the refusals that were kept in a file of their own before
    /// there was this record, and removes that file.
    pub fn fold_refused(&self) -> io::Result<()> {
        let old = self.dir.join("refused.jsonl");
        if !old.exists() {
            return Ok(());
        }
        let mut records = Vec::new();
        read_lines(&old, |line| {
            let line: serde_json::Value = serde_json::from_slice(line)?;
            let word = |key: &str| line[key].as_str().unwrap_or_default().to_owned();
            let who = word("who");
            records.push(Record {
                at: word("at"),
                actor: actor_of(&who),
                bot: Some(who),
                kind: "refused".into(),
                summary: format!("{}: {}", word("op"), word("why")),
                outcome: "refused".into(),
            });
            Ok(())
        })?;
        for record in records {
            self.add(record)?;
        }
        fs::remove_file(old)
    }
}

/// Who a refusal from before this record was for: only an id was kept. A
/// subagent's is `s-<time>-<random>` (see `store::new_id`), which a bot could
/// be called too, but hardly is.
fn actor_of(who: &str) -> String {
    let parts: Vec<_> = who.split('-').collect();
    let hex =
        |part: &str, len: usize| part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit());
    match parts[..] {
        ["s", time, random] if hex(time, 11) && hex(random, 16) => format!("task:{who}"),
        _ => format!("bot:{who}"),
    }
}

/// One line without anything that looks like a secret, or is one of the vault's.
fn clean(summary: &str) -> String {
    let line = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = vault::hide(&guard::mask(&line));
    match line.char_indices().nth(MAX_SUMMARY_CHARS) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(bot: Option<&str>, summary: &str) -> Record {
        Record {
            at: "2026-12-22T00:00:00.000Z".into(),
            actor: PERSON.into(),
            bot: bot.map(str::to_owned),
            kind: "approval".into(),
            summary: summary.into(),
            outcome: "allowed".into(),
        }
    }

    fn audit() -> (tempfile::TempDir, Audit) {
        let tmp = tempfile::tempdir().unwrap();
        let audit = Audit::new(&BotHome::at(tmp.path()).unwrap());
        (tmp, audit)
    }

    #[test]
    fn lines_come_back_latest_first_and_by_bot() {
        let (_tmp, audit) = audit();
        assert!(audit.list(None, None).unwrap().is_empty());
        audit.add(record(Some("ada"), "first")).unwrap();
        audit.add(record(Some("bo"), "second")).unwrap();
        audit.add(record(None, "third")).unwrap();
        let all = audit.list(None, None).unwrap();
        let summaries: Vec<_> = all.iter().map(|r| r.summary.as_str()).collect();
        assert_eq!(summaries, ["third", "second", "first"]);
        assert_eq!(audit.list(Some("ada"), None).unwrap().len(), 1);
        assert_eq!(audit.list(None, Some(2)).unwrap().len(), 2);
    }

    #[test]
    fn a_secret_in_a_summary_is_never_written() {
        let (tmp, audit) = audit();
        let key = format!("sk-{}", "abc123".repeat(5));
        audit
            .add(record(Some("ada"), &format!("Bash: curl -H\n{key}")))
            .unwrap();
        let text = fs::read_to_string(tmp.path().join(".state/audit.jsonl")).unwrap();
        assert!(!text.contains(&key), "{text}");
        assert!(text.contains("Bash: curl -H [hidden: api_key]"), "{text}");
        audit.add(record(None, &"long ".repeat(200))).unwrap();
        let long = &audit.list(None, Some(1)).unwrap()[0].summary;
        assert_eq!(long.chars().count(), MAX_SUMMARY_CHARS + 1);
    }

    #[test]
    fn the_file_is_put_aside_once_and_both_are_read() {
        let (tmp, audit) = audit();
        let state = tmp.path().join(".state");
        fs::create_dir_all(&state).unwrap();
        // Just beyond the limit, with whole lines.
        let line = serde_json::to_string(&record(Some("ada"), &"x".repeat(300))).unwrap();
        let many = (MAX_BYTES as usize / (line.len() + 1)) + 1;
        fs::write(state.join("audit.jsonl"), format!("{line}\n").repeat(many)).unwrap();
        audit.add(record(Some("ada"), "after")).unwrap();
        assert!(fs::metadata(state.join("audit.jsonl")).unwrap().len() < 1024);
        assert!(fs::metadata(state.join("audit.1.jsonl")).unwrap().len() > MAX_BYTES);
        let all = audit.list(Some("ada"), Some(MAX_LIMIT)).unwrap();
        assert_eq!(all[0].summary, "after");
        assert_eq!(all.len(), many + 1);
        // The one before the one before is gone.
        fs::write(state.join("audit.jsonl"), format!("{line}\n").repeat(many)).unwrap();
        audit.add(record(None, "again")).unwrap();
        assert_eq!(audit.list(None, Some(MAX_LIMIT)).unwrap().len(), many + 1);
    }

    #[test]
    fn refusals_from_before_are_taken_in() {
        let (tmp, audit) = audit();
        let state = tmp.path().join(".state");
        fs::create_dir_all(&state).unwrap();
        let old = r#"{"at":"2026-12-01T00:00:00.000Z","who":"ada","op":"approval.decide","why":"only the person can do this"}
{"at":"2026-12-02T00:00:00.000Z","who":"s-1a29b0c3c00-93081b56cf213e0c","op":"dm","why":"not as another"}
"#;
        fs::write(state.join("refused.jsonl"), old).unwrap();
        audit.fold_refused().unwrap();
        audit.fold_refused().unwrap();
        assert!(!state.join("refused.jsonl").exists());
        let all = audit.list(None, None).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].actor.as_str(), all[0].kind.as_str()),
            ("task:s-1a29b0c3c00-93081b56cf213e0c", "refused")
        );
        assert_eq!(
            all[1].summary,
            "approval.decide: only the person can do this"
        );
        assert_eq!(all[1].bot.as_deref(), Some("ada"));
    }
}
