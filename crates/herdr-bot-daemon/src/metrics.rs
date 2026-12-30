//! How much the bots were used: a summary for the person, made on this
//! machine from what the daemon keeps anyway and sent nowhere.
//!
//! It is counts and sizes only. No text of a message, no argument of a
//! tool, no address of a page and no name of a secret is read into it: a
//! bot is named by its id, and everything else is a number.
//!
//! The counts are of a window of days that ends now ([`Window`]); the sizes
//! are of what is on the disk now, whenever it was written. What a
//! compaction removed (see `compact`) is not counted any more, which only
//! matters for a window longer than what compaction keeps (30 days).
//!
//! [`Collector`] is given what there is, piece by piece, by
//! `service::observe`, and adds it up. `metrics.summary` is the operation,
//! and `nightherd-botd metrics` the command.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::audit::Record;
use crate::browser::Visit;
use crate::drafts::{Draft, DraftState};
use crate::routines::{Run, RunState};
use crate::tasks::Task;
use crate::time;
use crate::timeline::{Entry, Kind};

/// The window when none is asked for.
pub const DEFAULT_DAYS: u32 = 7;
/// A longer one is cut down to this.
pub const MAX_DAYS: u32 = 3_650;
/// Deeper than anything under `.state`, a browser's profile included.
const DEEPEST: usize = 32;

const DAY_MS: u64 = 24 * 60 * 60 * 1000;

/// The days that are counted: from `since_ms` (included) to `until_ms` (included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub days: u32,
    pub since_ms: u64,
    pub until_ms: u64,
}

impl Window {
    /// The last `days` days before `now`. At least one, at most [`MAX_DAYS`].
    pub fn ending(now: u64, days: u32) -> Self {
        let days = days.clamp(1, MAX_DAYS);
        Self {
            days,
            since_ms: now.saturating_sub(u64::from(days) * DAY_MS),
            until_ms: now,
        }
    }

    /// Whether a time as the daemon writes it is in the window. One that
    /// cannot be read is not.
    pub fn has(&self, at: &str) -> bool {
        time::parse(at).is_some_and(|at| self.since_ms <= at && at <= self.until_ms)
    }
}

/// What one bot did in the window, and what it takes up on the disk now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BotUsage {
    pub bot: String,
    /// Turns that ended, however they ended.
    pub turns: u64,
    /// Messages to it in its own chat: the person's, what others wrote, and
    /// those of rooms that were passed on to it.
    pub messages_sent: u64,
    /// What it said in its own chat.
    pub messages_replied: u64,
    pub tool_calls: u64,
    /// Jobs it handed to subagents.
    pub subagent_runs: u64,
    /// Runs of its routines that began.
    pub routine_runs: u64,
    pub routine_failures: u64,
    /// Pages its browser opened.
    pub browser_visits: u64,
    pub browser_screenshots: u64,
    /// Times its browser was handed to the person.
    pub browser_handovers: u64,
    /// Its log and the timeline of its chat, now.
    pub log_bytes: u64,
    /// Its browser's profile, downloads and history, now.
    pub profile_bytes: u64,
}

/// What bots asked to be allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approvals {
    /// Cards that asked, or what was decided if that is more: an approval
    /// in a terminal has no card.
    pub asked: u64,
    pub approved: u64,
    pub denied: u64,
    /// Nobody answered before the turn or the daemon ended.
    pub timed_out: u64,
}

/// What bots prepared for the person to send.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drafts {
    pub sent: u64,
    pub discarded: u64,
    /// Still the person's to decide, or on its way.
    pub pending: u64,
}

/// All bots together, and what belongs to no single bot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub turns: u64,
    pub messages_sent: u64,
    pub messages_replied: u64,
    /// Messages in rooms, whoever wrote them.
    pub room_messages: u64,
    pub tool_calls: u64,
    pub subagent_runs: u64,
    pub routine_runs: u64,
    pub routine_failures: u64,
    pub browser_visits: u64,
    pub browser_screenshots: u64,
    pub browser_handovers: u64,
    pub approvals: Approvals,
    pub drafts: Drafts,
    /// All logs, timelines and transcripts of rooms, now.
    pub log_bytes: u64,
    /// The files of all chats, now.
    pub blob_bytes: u64,
    /// All browsers' profiles, downloads and histories, now.
    pub browser_bytes: u64,
}

/// What `metrics.summary` answers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub days: u32,
    pub since: String,
    pub until: String,
    /// By id.
    pub bots: Vec<BotUsage>,
    pub totals: Totals,
}

/// Adds up what it is given.
pub struct Collector {
    window: Window,
    bots: BTreeMap<String, BotUsage>,
    room_messages: u64,
    /// Cards that asked for an approval.
    cards: u64,
    approvals: Approvals,
    drafts: Drafts,
    storage: (u64, u64, u64),
}

impl Collector {
    /// For these bots: what is given for another one counts for nobody.
    pub fn new<'a>(window: Window, bots: impl IntoIterator<Item = &'a str>) -> Self {
        let of = |bot: &str| BotUsage {
            bot: bot.to_owned(),
            ..BotUsage::default()
        };
        Self {
            window,
            bots: bots
                .into_iter()
                .map(|bot| (bot.to_owned(), of(bot)))
                .collect(),
            room_messages: 0,
            cards: 0,
            approvals: Approvals::default(),
            drafts: Drafts::default(),
            storage: (0, 0, 0),
        }
    }

    pub fn window(&self) -> Window {
        self.window
    }

    fn bot(&mut self, bot: &str, at: &str) -> Option<&mut BotUsage> {
        match self.window.has(at) {
            true => self.bots.get_mut(bot),
            false => None,
        }
    }

    /// An entry of the timeline of `bot`'s own chat. Only its kind, its
    /// author and its state are looked at.
    pub fn entry(&mut self, bot: &str, entry: &Entry) {
        if !self.window.has(&entry.at) {
            return;
        }
        if entry.kind == Kind::Approval {
            self.cards += 1;
            if entry.body["state"] == "expired" {
                self.approvals.timed_out += 1;
            }
        }
        let Some(usage) = self.bots.get_mut(bot) else {
            return;
        };
        let own = entry.author.strip_prefix("bot:") == Some(bot);
        match entry.kind {
            Kind::Text if own => usage.messages_replied += 1,
            Kind::Text if entry.author != "system" => usage.messages_sent += 1,
            Kind::Tool => usage.tool_calls += 1,
            Kind::System if entry.body["type"] == "turn" => usage.turns += 1,
            _ => {}
        }
    }

    /// An entry of a room's timeline.
    pub fn room_entry(&mut self, entry: &Entry) {
        if entry.kind == Kind::Text && self.window.has(&entry.at) {
            self.room_messages += 1;
        }
    }

    /// A job that a bot handed to a subagent.
    pub fn task(&mut self, task: &Task) {
        if let Some(usage) = self.bot(&task.bot, &task.created_at) {
            usage.subagent_runs += 1;
        }
    }

    /// A run of a routine. One that never began is not counted.
    pub fn run(&mut self, run: &Run) {
        if matches!(run.state, RunState::Due | RunState::Skipped) {
            return;
        }
        if let Some(usage) = self.bot(&run.bot, &run.created_at) {
            usage.routine_runs += 1;
            usage.routine_failures += u64::from(run.state == RunState::Failed);
        }
    }

    /// A line of the history of `bot`'s browser. Only what was done is
    /// looked at, never where.
    pub fn visit(&mut self, bot: &str, visit: &Visit) {
        let Some(usage) = self.bot(bot, &visit.at) else {
            return;
        };
        match visit.action.as_str() {
            "open" => usage.browser_visits += 1,
            "screenshot" => usage.browser_screenshots += 1,
            "handover_start" => usage.browser_handovers += 1,
            _ => {}
        }
    }

    /// A line of the audit record: what the person decided about an approval.
    pub fn audit(&mut self, record: &Record) {
        if record.kind != "approval" || !self.window.has(&record.at) {
            return;
        }
        match record.outcome.as_str() {
            "allowed" => self.approvals.approved += 1,
            "denied" => self.approvals.denied += 1,
            _ => {}
        }
    }

    pub fn draft(&mut self, draft: &Draft) {
        if !self.window.has(&draft.created) {
            return;
        }
        match draft.state {
            DraftState::Sent => self.drafts.sent += 1,
            DraftState::Discarded => self.drafts.discarded += 1,
            _ => self.drafts.pending += 1,
        }
    }

    /// What a bot takes up on the disk now.
    pub fn bot_bytes(&mut self, bot: &str, log: u64, profile: u64) {
        if let Some(usage) = self.bots.get_mut(bot) {
            usage.log_bytes = log;
            usage.profile_bytes = profile;
        }
    }

    /// What everything takes up on the disk now: logs, files of chats, browsers.
    pub fn storage(&mut self, logs: u64, blobs: u64, browsers: u64) {
        self.storage = (logs, blobs, browsers);
    }

    pub fn finish(self) -> Summary {
        let bots: Vec<BotUsage> = self.bots.into_values().collect();
        let sum = |of: fn(&BotUsage) -> u64| bots.iter().map(of).sum::<u64>();
        let decided = self.approvals.approved + self.approvals.denied + self.approvals.timed_out;
        let totals = Totals {
            turns: sum(|bot| bot.turns),
            messages_sent: sum(|bot| bot.messages_sent),
            messages_replied: sum(|bot| bot.messages_replied),
            room_messages: self.room_messages,
            tool_calls: sum(|bot| bot.tool_calls),
            subagent_runs: sum(|bot| bot.subagent_runs),
            routine_runs: sum(|bot| bot.routine_runs),
            routine_failures: sum(|bot| bot.routine_failures),
            browser_visits: sum(|bot| bot.browser_visits),
            browser_screenshots: sum(|bot| bot.browser_screenshots),
            browser_handovers: sum(|bot| bot.browser_handovers),
            approvals: Approvals {
                asked: self.cards.max(decided),
                ..self.approvals
            },
            drafts: self.drafts,
            log_bytes: self.storage.0,
            blob_bytes: self.storage.1,
            browser_bytes: self.storage.2,
        };
        Summary {
            days: self.window.days,
            since: time::rfc3339(self.window.since_ms),
            until: time::rfc3339(self.window.until_ms),
            bots,
            totals,
        }
    }
}

/// How long a file is. One that is not there, or is no plain file, has nothing.
pub fn file_bytes(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(found) if found.is_file() => found.len(),
        _ => 0,
    }
}

/// How much the plain files under a folder come to. Links are not
/// followed, and what cannot be read counts as nothing: a size is to be
/// told, not to be relied on.
pub fn dir_bytes(path: &Path) -> u64 {
    under(path, 0)
}

fn under(path: &Path, depth: usize) -> u64 {
    let Ok(found) = fs::symlink_metadata(path) else {
        return 0;
    };
    if found.is_file() {
        return found.len();
    }
    if !found.is_dir() || depth > DEEPEST {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| under(&entry.path(), depth + 1))
        .sum()
}

/// A summary in lines, for a terminal.
pub fn render(summary: &Summary) -> String {
    let size = crate::blobs::size;
    let totals = &summary.totals;
    let mut lines = vec![
        format!(
            "the last {} days ({} to {})",
            summary.days,
            &summary.since[..10.min(summary.since.len())],
            &summary.until[..10.min(summary.until.len())],
        ),
        format!(
            "turns: {}   messages: {} to bots, {} from bots, {} in rooms   tool calls: {}",
            totals.turns,
            totals.messages_sent,
            totals.messages_replied,
            totals.room_messages,
            totals.tool_calls
        ),
        format!(
            "approvals: {} asked, {} approved, {} denied, {} timed out",
            totals.approvals.asked,
            totals.approvals.approved,
            totals.approvals.denied,
            totals.approvals.timed_out
        ),
        format!(
            "drafts: {} sent, {} discarded, {} pending",
            totals.drafts.sent, totals.drafts.discarded, totals.drafts.pending
        ),
        format!(
            "subagent runs: {}   routine runs: {} ({} failed)",
            totals.subagent_runs, totals.routine_runs, totals.routine_failures
        ),
        format!(
            "browser: {} pages, {} screenshots, {} handovers",
            totals.browser_visits, totals.browser_screenshots, totals.browser_handovers
        ),
        format!(
            "on disk now: logs {}, files of chats {}, browsers {}",
            size(totals.log_bytes),
            size(totals.blob_bytes),
            size(totals.browser_bytes)
        ),
    ];
    if summary.bots.is_empty() {
        lines.push("no bots".into());
        return lines.join("\n");
    }
    lines.push(String::new());
    lines.push(
        "bot\tturns\tsent\treplied\ttools\tsubagents\troutines\tfailed\tpages\tshots\thandovers\tlogs\tbrowser"
            .into(),
    );
    for bot in &summary.bots {
        lines.push(format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            bot.bot,
            bot.turns,
            bot.messages_sent,
            bot.messages_replied,
            bot.tool_calls,
            bot.subagent_runs,
            bot.routine_runs,
            bot.routine_failures,
            bot.browser_visits,
            bot.browser_screenshots,
            bot.browser_handovers,
            size(bot.log_bytes),
            size(bot.profile_bytes),
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    /// 2026-12-22T00:00:00Z
    const NOW: u64 = 1_797_897_600_000;

    fn at(days_ago: u64) -> String {
        time::rfc3339(NOW - days_ago * DAY_MS)
    }

    fn entry(author: &str, kind: Kind, body: Value, days_ago: u64) -> Entry {
        Entry {
            seq: 1,
            id: "e-1".into(),
            conv: "bot:ada".into(),
            at: at(days_ago),
            author: author.into(),
            kind,
            turn: None,
            reply_to: None,
            body,
            updated_at: None,
        }
    }

    fn record(kind: &str, outcome: &str, days_ago: u64) -> Record {
        Record {
            at: at(days_ago),
            actor: "person".into(),
            bot: Some("ada".into()),
            kind: kind.into(),
            summary: "Bash: rm -rf /secret/place".into(),
            outcome: outcome.into(),
        }
    }

    fn visit(action: &str, days_ago: u64) -> Visit {
        Visit {
            at: at(days_ago),
            url: "https://bank.example/account?token=hunter2".into(),
            domain: "bank.example".into(),
            title: "My account".into(),
            action: action.into(),
            screenshot_blob: None,
        }
    }

    #[test]
    fn the_window_is_the_last_days_and_takes_both_ends() {
        let window = Window::ending(NOW, 7);
        assert_eq!(
            (window.days, window.since_ms, window.until_ms),
            (7, NOW - 7 * DAY_MS, NOW)
        );
        assert!(window.has(&at(0)) && window.has(&at(3)) && window.has(&at(7)));
        assert!(!window.has(&at(8)));
        assert!(!window.has(&time::rfc3339(NOW + 1)));
        assert!(!window.has("yesterday") && !window.has(""));
        // Never no days, and never more than there is a use for.
        assert_eq!(Window::ending(NOW, 0).days, 1);
        assert_eq!(Window::ending(NOW, u32::MAX).days, MAX_DAYS);
        assert_eq!(Window::ending(5, 7).since_ms, 0);
    }

    #[test]
    fn entries_count_for_their_bot_and_only_in_the_window() {
        let mut all = Collector::new(Window::ending(NOW, 7), ["ada", "bob"]);
        let said = json!({"text": "the password is hunter2"});
        for days_ago in [1, 2, 30] {
            all.entry("ada", &entry("user", Kind::Text, said.clone(), days_ago));
        }
        all.entry("ada", &entry("bot:ada", Kind::Text, said.clone(), 1));
        all.entry("ada", &entry("bot:bob", Kind::Text, said.clone(), 1));
        all.entry("ada", &entry("system", Kind::Text, said.clone(), 1));
        all.entry(
            "ada",
            &entry("bot:ada", Kind::Tool, json!({"tool": "Bash"}), 1),
        );
        all.entry(
            "ada",
            &entry("bot:ada", Kind::Tool, json!({"tool": "Bash"}), 9),
        );
        let turn = json!({"type": "turn", "outcome": "completed"});
        all.entry("ada", &entry("system", Kind::System, turn.clone(), 0));
        all.entry(
            "ada",
            &entry("system", Kind::System, json!({"type": "notice"}), 0),
        );
        all.entry("bob", &entry("user", Kind::Text, said.clone(), 6));
        all.entry("bob", &entry("system", Kind::System, turn, 6));
        // Nobody's: a bot that is gone.
        all.entry("zed", &entry("user", Kind::Text, said.clone(), 1));
        all.room_entry(&entry("bot:ada", Kind::Text, said.clone(), 1));
        all.room_entry(&entry("user", Kind::Text, said, 40));

        let summary = all.finish();
        let [ada, bob] = &summary.bots[..] else {
            panic!("{summary:?}")
        };
        assert_eq!((ada.bot.as_str(), bob.bot.as_str()), ("ada", "bob"));
        assert_eq!(
            (
                ada.messages_sent,
                ada.messages_replied,
                ada.tool_calls,
                ada.turns
            ),
            (3, 1, 1, 1)
        );
        assert_eq!(
            (
                bob.messages_sent,
                bob.messages_replied,
                bob.tool_calls,
                bob.turns
            ),
            (1, 0, 0, 1)
        );
        let totals = &summary.totals;
        assert_eq!(
            (totals.messages_sent, totals.messages_replied, totals.turns),
            (4, 1, 2)
        );
        assert_eq!((totals.tool_calls, totals.room_messages), (1, 1));
        assert_eq!((summary.days, summary.until.as_str()), (7, at(0).as_str()));
    }

    #[test]
    fn jobs_runs_and_pages_count_for_their_bot() {
        let mut all = Collector::new(Window::ending(NOW, 7), ["ada", "bob"]);
        for (action, days_ago) in [
            ("open", 1),
            ("open", 2),
            ("open", 20),
            ("click", 1),
            ("screenshot", 1),
            ("handover_start", 1),
            ("handover_done", 1),
        ] {
            all.visit("ada", &visit(action, days_ago));
        }
        all.visit("bob", &visit("open", 3));
        all.visit("zed", &visit("open", 3));
        let run = |bot: &str, state: &str, days_ago: u64| -> Run {
            serde_json::from_value(json!({
                "id": "x", "routine": "r", "bot": bot, "cause": "schedule", "due_at": at(days_ago),
                "state": state, "attempt": 1, "count": 0, "created_at": at(days_ago), "updated_at": at(days_ago),
            }))
            .unwrap()
        };
        for (state, days_ago) in [
            ("done", 1),
            ("failed", 2),
            ("running", 0),
            ("skipped", 1),
            ("due", 0),
            ("failed", 10),
        ] {
            all.run(&run("ada", state, days_ago));
        }
        all.run(&run("bob", "failed", 1));

        let summary = all.finish();
        let (ada, bob) = (&summary.bots[0], &summary.bots[1]);
        assert_eq!(
            (
                ada.browser_visits,
                ada.browser_screenshots,
                ada.browser_handovers
            ),
            (2, 1, 1)
        );
        assert_eq!((ada.routine_runs, ada.routine_failures), (3, 1));
        assert_eq!(
            (bob.browser_visits, bob.routine_runs, bob.routine_failures),
            (1, 1, 1)
        );
        let totals = &summary.totals;
        assert_eq!(
            (
                totals.browser_visits,
                totals.routine_runs,
                totals.routine_failures
            ),
            (3, 4, 2)
        );
    }

    #[test]
    fn approvals_are_counted_from_the_audit_record_and_the_cards() {
        let mut all = Collector::new(Window::ending(NOW, 7), ["ada"]);
        for (kind, outcome, days_ago) in [
            ("approval", "allowed", 1),
            ("approval", "allowed", 2),
            ("approval", "denied", 3),
            // Too old, and not the person's decisions.
            ("approval", "allowed", 8),
            ("review", "allowed", 1),
            ("review", "asked", 1),
            ("draft", "sent", 1),
            ("approval", "expired", 1),
        ] {
            all.audit(&record(kind, outcome, days_ago));
        }
        let card = |state: &str, days_ago: u64| {
            entry(
                "bot:ada",
                Kind::Approval,
                json!({"tool": "Bash", "state": state}),
                days_ago,
            )
        };
        all.entry("ada", &card("allowed", 1));
        all.entry("ada", &card("expired", 1));
        all.entry("ada", &card("expired", 12));
        let approvals = all.finish().totals.approvals;
        // Two cards, but four decisions: one of them was in a terminal.
        assert_eq!(
            approvals,
            Approvals {
                asked: 4,
                approved: 2,
                denied: 1,
                timed_out: 1
            }
        );

        let mut all = Collector::new(Window::ending(NOW, 7), ["ada"]);
        for _ in 0..3 {
            all.entry("ada", &card("pending", 0));
        }
        all.audit(&record("approval", "denied", 0));
        let approvals = all.finish().totals.approvals;
        assert_eq!(
            (approvals.asked, approvals.approved, approvals.denied),
            (3, 0, 1)
        );
    }

    #[test]
    fn drafts_are_counted_by_how_they_ended() {
        let mut all = Collector::new(Window::ending(NOW, 7), ["ada"]);
        let draft = |state: &str, days_ago: u64| -> Draft {
            serde_json::from_value(json!({
                "id": "d-1", "bot": "ada", "kind": "email", "target": "someone@example.com",
                "title": "Offer", "body": "Dear ...", "state": state, "outcome": null,
                "created": at(days_ago), "updated": at(days_ago),
            }))
            .unwrap()
        };
        for (state, days_ago) in [
            ("sent", 1),
            ("sent", 2),
            ("discarded", 1),
            ("pending", 0),
            ("failed", 0),
            ("unsure", 3),
            ("sent", 9),
        ] {
            all.draft(&draft(state, days_ago));
        }
        assert_eq!(
            all.finish().totals.drafts,
            Drafts {
                sent: 2,
                discarded: 1,
                pending: 3
            }
        );
    }

    #[test]
    fn sizes_are_of_plain_files_and_follow_no_link() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(
            (
                dir_bytes(&root.join("none")),
                file_bytes(&root.join("none"))
            ),
            (0, 0)
        );
        fs::create_dir_all(root.join("logs/deep/er")).unwrap();
        fs::write(root.join("logs/a.jsonl"), [b'a'; 100]).unwrap();
        fs::write(root.join("logs/deep/b.jsonl"), [b'b'; 20]).unwrap();
        fs::write(root.join("logs/deep/er/c"), [b'c'; 3]).unwrap();
        fs::write(root.join("outside"), [b'o'; 1000]).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("outside"), root.join("logs/link")).unwrap();
            std::os::unix::fs::symlink(root, root.join("logs/deep/loop")).unwrap();
        }
        assert_eq!(dir_bytes(&root.join("logs")), 123);
        assert_eq!(dir_bytes(&root.join("logs/a.jsonl")), 100);
        assert_eq!(file_bytes(&root.join("logs/a.jsonl")), 100);
        assert_eq!(file_bytes(&root.join("logs")), 0);

        let mut all = Collector::new(Window::ending(NOW, 7), ["ada"]);
        all.bot_bytes("ada", 120, 4096);
        all.bot_bytes("zed", 1, 1);
        all.storage(123, 2048, 4096);
        let summary = all.finish();
        assert_eq!(
            (summary.bots[0].log_bytes, summary.bots[0].profile_bytes),
            (120, 4096)
        );
        let totals = &summary.totals;
        assert_eq!(
            (totals.log_bytes, totals.blob_bytes, totals.browser_bytes),
            (123, 2048, 4096)
        );
    }

    #[test]
    fn a_summary_has_numbers_and_ids_only() {
        let mut all = Collector::new(Window::ending(NOW, 7), ["ada"]);
        let said =
            json!({"text": "the password is hunter2", "args": {"command": "rm -rf /secret/place"}});
        all.entry("ada", &entry("user", Kind::Text, said.clone(), 1));
        all.entry("ada", &entry("bot:ada", Kind::Tool, said, 1));
        all.visit("ada", &visit("open", 1));
        all.audit(&record("approval", "allowed", 1));
        let summary = all.finish();
        let written = serde_json::to_string(&summary).unwrap() + &render(&summary);
        for private in ["hunter2", "secret", "bank.example", "My account", "Bash"] {
            assert!(!written.contains(private), "{private}: {written}");
        }
        // Every value is a number, but the bot's id and the two ends of the window.
        fn check(value: &Value, key: &str) {
            match value {
                Value::Object(fields) => fields.iter().for_each(|(key, value)| check(value, key)),
                Value::Array(items) => items.iter().for_each(|item| check(item, key)),
                Value::String(_) => assert!(["bot", "since", "until"].contains(&key), "{key}"),
                other => assert!(other.is_u64(), "{key}: {other}"),
            }
        }
        check(&serde_json::to_value(&summary).unwrap(), "");
        let shown = render(&summary);
        assert!(
            shown.contains("the last 7 days (2026-12-15 to 2026-12-22)"),
            "{shown}"
        );
        assert!(
            shown.contains("approvals: 1 asked, 1 approved, 0 denied, 0 timed out"),
            "{shown}"
        );
        assert!(shown.contains("\nada\t0\t1\t0\t1\t"), "{shown}");
    }
}
