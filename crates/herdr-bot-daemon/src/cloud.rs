//! Coding work in a cloud session of Claude Code, which goes on while this
//! machine is off. Experimental, and off unless the person turns it on
//! (`settings set coding-cloud on`).
//!
//! `claude --cloud` starts a session from what is on GitHub, and says nothing
//! more to a program: neither how it goes nor what came of it. So the session
//! is told to push one last commit that marks the job as done, and the daemon
//! looks for that commit with git. That costs no tokens, and works just as
//! well when the machine was off for days.
//!
//! What goes into the repository, and what does not (design, section 7.6):
//!
//! - The message of that commit is the mark and nothing else: `Nightherd-Job:
//!   <id>` and `Nightherd-Nonce: <nonce>`, a random number of this job. The
//!   report is never in a commit message, and whatever else a message says is
//!   not read as one.
//! - The report itself is in the commit as `.nightherd/report-<id>.enc`:
//!   AES-256-GCM under a key that was made for this job alone, bound to the
//!   job's id and nonce. The key is in the brief that the session gets and in
//!   the daemon's own record of the job, and nowhere in the repository.
//! - A public repository is refused: everybody could read what the session
//!   pushes. The person can allow one by name
//!   (`settings set coding-cloud-public <owner>/<repo>`). A repository whose
//!   visibility cannot be found out counts as public.
//!
//! **What the mark does not prove.** Once it is pushed, the mark is as
//! readable as the repository: whoever can push there can copy it into a
//! commit of their own, before or after the session's. So a mark says that
//! somebody with push access says the job is done, no more. The report is
//! better off, since it cannot be read or made without the job's key: one
//! that opens was written by somebody who had the brief. But the key is in
//! the hands of the session, on machines that are not this one, and the
//! daemon cannot tell what else was pushed to the branch, or by whom. A job
//! whose mark is there without a report that opens is told as such, with the
//! advice to look at the branch before relying on it.

use serde::{Deserialize, Serialize};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::process;
use crate::random;

/// Where sessions may push: the names of all their branches begin like this.
const BRANCHES: &str = "refs/heads/claude/";
/// Before the job's id, in a line of its own in the message of the last commit.
pub const MARK: &str = "Nightherd-Job: ";
/// Before the job's nonce, in the line after it.
pub const NONCE_MARK: &str = "Nightherd-Nonce: ";
/// The folder in the repository that the encrypted report is in.
pub const REPORT_DIR: &str = ".nightherd";
/// More than this is no report: as base64, with the nonce and the tag.
const MAX_SEALED_BYTES: usize = 400_000;
/// 256 bits, as the hex digits that the brief gives the session.
const KEY_HEX: usize = 64;
const REMOTE: &str = "origin";
const LOCAL: Duration = Duration::from_secs(10);
const NETWORK: Duration = Duration::from_secs(30);
/// Commits on top of the report, such as from a review afterwards, that do not hide it.
const DEPTH: &str = "-50";

/// What a job in the cloud began with, and what is known of it since.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cloud {
    /// The branch and commit on GitHub that it starts from.
    pub from_branch: String,
    pub from_commit: String,
    /// There were changes here that it does not have.
    #[serde(default)]
    pub uncommitted: bool,
    /// `claude` was run for it. Never twice: that would be two sessions.
    #[serde(default)]
    pub begun: bool,
    /// `claude` ended well, so the session is there.
    #[serde(default)]
    pub handed: bool,
    /// The branches of sessions as last seen, each with its commit.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub seen: BTreeMap<String, String>,
    /// The branch and commit with its report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// The random number that the mark of this job carries. Empty for a job
    /// from before marks had one: its report is still the commit's message.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nonce: String,
    /// The key that its report is encrypted with, as hex. Only in the
    /// daemon's record and in the brief: never told to who asks about the job.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    /// The mark was found, but no report that opens with the job's key:
    /// nothing says that the session itself made the mark.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified: bool,
}

/// What a session left on GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub branch: String,
    pub commit: String,
    pub report: Report,
}

/// The report of a job whose mark was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Report {
    /// It opened with the job's key (or, for a job from before there were keys, was the commit's message).
    Read(String),
    /// There is none that opens, and why.
    Unreadable(String),
}

/// Whether everybody can read a repository.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Visibility {
    Private,
    Public,
    /// It could not be found out, and why.
    Unknown(String),
}

/// `owner/repo` of a remote on GitHub, in lower case. None for anything else.
pub fn repo_of(url: &str) -> Option<String> {
    if !on_github(url) {
        return None;
    }
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    // After the host: a slash, or the colon of `git@github.com:owner/repo`. A port is no owner.
    let path = match rest.split_once('/') {
        Some((host, path)) if !host.contains(':') || url.contains("://") => path,
        _ => rest.split_once(':')?.1,
    };
    let mut parts = path.trim_matches('/').split('/');
    let (owner, repo) = (parts.next()?, parts.next()?);
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let name = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    (parts.next().is_none() && name(owner) && name(repo)).then(|| format!("{owner}/{repo}").to_ascii_lowercase())
}

/// Asks GitHub, as anybody, whether the repository of a remote can be read
/// by everybody. What nobody can see without signing in is private; what
/// cannot be asked is unknown, which counts as public where it matters.
pub fn visibility(url: &str) -> Visibility {
    let Some(repo) = repo_of(url) else {
        return Visibility::Unknown("it is not the address of a repository on github.com".into());
    };
    let client = reqwest::blocking::Client::builder().timeout(NETWORK).user_agent("nightherd-botd").build();
    let asked = client.and_then(|client| client.get(format!("https://api.github.com/repos/{repo}")).header("Accept", "application/vnd.github+json").send());
    let answer = match asked {
        Ok(answer) => answer,
        Err(e) => return Visibility::Unknown(format!("GitHub could not be asked: {}", e.without_url())),
    };
    match answer.status().as_u16() {
        // Not there for somebody who is not signed in.
        404 => Visibility::Private,
        200 => match answer.text().ok().and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok()) {
            Some(repo) if repo["private"] == true => Visibility::Private,
            Some(repo) if repo["private"] == false => Visibility::Public,
            _ => Visibility::Unknown("GitHub's answer does not say".into()),
        },
        status => Visibility::Unknown(format!("GitHub answered {status}")),
    }
}

/// Whether work for the repository of a remote may go to the cloud: only a
/// private one, or one that the person allowed by name (`owner/repo`).
/// Otherwise why not, for the person to read.
pub fn may_go(url: &str, allowed: &[String], visibility: &dyn Fn(&str) -> Visibility) -> Result<(), String> {
    let repo = repo_of(url);
    if repo.as_ref().is_some_and(|repo| allowed.iter().any(|allowed| allowed.eq_ignore_ascii_case(repo))) {
        return Ok(());
    }
    let name = repo.unwrap_or_else(|| url.to_owned());
    let how = "allow it by name with nightherd-botd settings set coding-cloud-public <owner>/<repo>";
    match visibility(url) {
        Visibility::Private => Ok(()),
        Visibility::Public => Err(format!(
            "{name} is a public repository: everybody could read what a session in the cloud pushes there. Work in the cloud is only for private ones, unless you {how}"
        )),
        Visibility::Unknown(why) => Err(format!(
            "whether {name} is a private repository could not be found out ({why}), so it is taken for a public one, where work in the cloud is not allowed. If you are sure, {how}"
        )),
    }
}

/// A nonce and a key for a new job, as hex: 128 and 256 random bits.
pub fn secrets() -> io::Result<(String, String)> {
    let mut key = [0u8; KEY_HEX / 2];
    random::fill(&mut key)?;
    Ok((random::token()?, hex(&key)))
}

/// Where in the repository the report of a job is.
pub fn report_path(id: &str) -> String {
    format!("{REPORT_DIR}/report-{id}.enc")
}

/// What the cipher binds a report to, so that one job's report is no other's.
fn bound_to(id: &str, nonce: &str) -> String {
    format!("nightherd-report:{id}:{nonce}")
}

/// Encrypts a report as the session is told to: base64 of 12 random bytes,
/// the ciphertext and the 16 bytes of the tag.
pub fn seal_report(key: &str, id: &str, nonce: &str, report: &str) -> io::Result<String> {
    let mut iv = [0u8; NONCE_LEN];
    random::fill(&mut iv)?;
    let mut data = report.as_bytes().to_vec();
    let sealed = cipher(key)?.seal_in_place_append_tag(Nonce::assume_unique_for_key(iv), Aad::from(bound_to(id, nonce).as_bytes()), &mut data);
    sealed.map_err(|_| io::Error::other("the report could not be encrypted"))?;
    Ok(crate::blobs::base64(&[&iv[..], &data].concat()))
}

/// Opens what [`seal_report`], or the session, made. An error says why it
/// does not open: it is not for this job, was changed, or is no report at all.
pub fn open_report(key: &str, id: &str, nonce: &str, sealed: &str) -> io::Result<String> {
    let bad = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_owned());
    if sealed.len() > MAX_SEALED_BYTES {
        return Err(bad("it is too long for a report"));
    }
    let mut data = crate::browser::base64_decode(sealed.trim()).map_err(|_| bad("it is not base64"))?;
    if data.len() < NONCE_LEN + AES_256_GCM.tag_len() {
        return Err(bad("it is too short for an encrypted report"));
    }
    let text = data.split_off(NONCE_LEN);
    let iv = Nonce::try_assume_unique_for_key(&data).map_err(|_| bad("it has no nonce"))?;
    let mut text = text;
    let opened = cipher(key)?.open_in_place(iv, Aad::from(bound_to(id, nonce).as_bytes()), &mut text);
    let opened = opened.map_err(|_| bad("it does not open with the key of this job: it is of another job, or was changed"))?;
    String::from_utf8(opened.to_vec()).map_err(|_| bad("it is no text"))
}

fn cipher(key: &str) -> io::Result<LessSafeKey> {
    let bad = || io::Error::new(io::ErrorKind::InvalidInput, "the job has no key for its report");
    let key = unhex(key).filter(|key| key.len() == KEY_HEX / 2).ok_or_else(bad)?;
    UnboundKey::new(&AES_256_GCM, &key).map(LessSafeKey::new).map_err(|_| bad())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if !digits.len().is_multiple_of(2) {
        return None;
    }
    digits.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()).collect()
}

/// Whether the message of a commit has the mark of this job: its id, and in
/// another line its nonce. Compared in full and without stopping early.
pub fn marked(message: &str, id: &str, nonce: &str) -> bool {
    let has = |mark: &str, value: &str| message.lines().any(|line| line.trim().strip_prefix(mark).is_some_and(|rest| same(rest.trim(), value)));
    !id.is_empty() && !nonce.is_empty() && has(MARK, id) && has(NONCE_MARK, nonce)
}

/// Whether two texts are the same, in a time that does not say where they differ.
fn same(one: &str, other: &str) -> bool {
    one.len() == other.len() && one.bytes().zip(other.bytes()).fold(0, |differ, (a, b)| differ | (a ^ b)) == 0
}

/// The message that the session is told to give its last commit: the mark, and nothing of the report.
pub fn mark_message(id: &str, nonce: &str) -> String {
    format!("Nightherd job complete\n\n{MARK}{id}\n{NONCE_MARK}{nonce}")
}

/// Whether a remote is on GitHub, the only place sessions push to.
pub fn on_github(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = rest.split('/').next().unwrap_or_default();
    let host = host.rsplit_once('@').map_or(host, |(_, host)| host);
    let host = host.split(':').next().unwrap_or_default();
    ["github.com", "ssh.github.com", "www.github.com"].contains(&host.to_ascii_lowercase().as_str())
}

/// Whether a session can start with what is in `dir`: it gets what is on
/// GitHub, not what is here. `allowed` says whether the remote is a place
/// sessions push to, and `may_go` whether its repository may be worked on
/// there (see [`may_go`]), or why not.
pub fn prepare(dir: &Path, allowed: &dyn Fn(&str) -> bool, may_go: &dyn Fn(&str) -> Result<(), String>) -> io::Result<Cloud> {
    let invalid = |error: String| io::Error::new(io::ErrorKind::InvalidInput, error);
    let place = dir.display();
    let commit = git(dir, &["rev-parse", "--verify", "HEAD"], LOCAL)
        .map_err(|e| invalid(format!("{place} is no git repository with a commit, so the cloud cannot work on it: {e}")))?;
    let branch = git(dir, &["symbolic-ref", "--quiet", "--short", "HEAD"], LOCAL)
        .map_err(|_| invalid(format!("{place} is on no branch; check one out that is on GitHub")))?;
    let url = git(dir, &["remote", "get-url", REMOTE], LOCAL).unwrap_or_default();
    if !allowed(url.trim()) {
        return Err(invalid(format!("the remote {REMOTE} of {place} is not on github.com, and the cloud works only with that")));
    }
    // Before anything else is asked of it: a public repository is not worked on there.
    may_go(url.trim()).map_err(|why| io::Error::new(io::ErrorKind::PermissionDenied, why))?;
    let (commit, branch) = (commit.trim().to_owned(), branch.trim().to_owned());
    let own = format!("refs/heads/{branch}");
    let mut refs = remote_refs(dir, &[&own, &format!("{BRANCHES}*")])?;
    if refs.get(&own) != Some(&commit) {
        let how = if refs.contains_key(&own) { "is not at the same commit on GitHub" } else { "is not on GitHub" };
        return Err(invalid(format!("the branch {branch} of {place} {how}; push it (or pull) first, for the cloud gets only what is there")));
    }
    refs.retain(|name, _| name.starts_with(BRANCHES));
    let uncommitted = !git(dir, &["status", "--porcelain"], LOCAL)?.trim().is_empty();
    let (nonce, key) = secrets()?;
    Ok(Cloud { from_branch: branch, from_commit: commit, uncommitted, seen: refs, nonce, key, ..Default::default() })
}

/// Looks for the mark of job `id` in branches that changed since the last
/// look, and remembers them in `cloud`. With the mark comes the report, as
/// far as there is one that opens with the job's key. A commit whose report
/// opens counts before one that has only the mark.
pub fn look(dir: &Path, cloud: &mut Cloud, id: &str) -> io::Result<Option<Found>> {
    let refs = remote_refs(dir, &[&format!("{BRANCHES}*")])?;
    let new: Vec<_> = refs.iter().filter(|(name, commit)| cloud.seen.get(*name) != Some(commit)).collect();
    if !new.is_empty() {
        let mut args: Vec<_> = ["fetch", "--quiet", "--no-tags", "--no-write-fetch-head", REMOTE].map(String::from).into();
        // Where `git fetch` puts them anyway.
        args.extend(new.iter().map(|(name, _)| format!("+{name}:refs/remotes/{REMOTE}/{}", short(name))));
        git(dir, &args.iter().map(String::as_str).collect::<Vec<_>>(), NETWORK)?;
    }
    let mut unread: Option<Found> = None;
    for (name, tip) in new {
        let commits = git(dir, &["log", DEPTH, "--format=%H%x1f%B%x1e", tip, &format!("^{}", cloud.from_commit)], LOCAL)?;
        for (commit, message) in commits.split('\x1e').filter_map(|entry| entry.trim_start().split_once('\x1f')) {
            let found = |report: Report| Found { branch: short(name).to_owned(), commit: commit.to_owned(), report };
            // A job from before marks had a nonce: its report is the message, as it was told to write it.
            if cloud.nonce.is_empty() {
                if let Some(report) = report(message, id) {
                    return Ok(Some(found(Report::Read(report))));
                }
                continue;
            }
            if !marked(message, id, &cloud.nonce) {
                continue;
            }
            let sealed = git(dir, &["show", &format!("{commit}:{}", report_path(id))], LOCAL);
            let opened = sealed.map_err(|_| "the commit has no report".to_owned()).and_then(|sealed| open_report(&cloud.key, id, &cloud.nonce, &sealed).map_err(|e| e.to_string()));
            match opened {
                Ok(report) => {
                    let report = report.trim();
                    let report = if report.is_empty() { "(It ended without a word.)" } else { report };
                    return Ok(Some(found(Report::Read(report.to_owned()))));
                }
                Err(why) => drop(unread.get_or_insert(found(Report::Unreadable(why)))),
            }
        }
    }
    if unread.is_some() {
        return Ok(unread);
    }
    cloud.seen = refs;
    Ok(None)
}

/// For a job from before marks had a nonce: the message without its mark, if it has the one of this job.
fn report(message: &str, id: &str) -> Option<String> {
    let marks = |line: &str| line.trim().strip_prefix(MARK).is_some_and(|rest| rest.trim() == id);
    message.lines().any(marks).then(|| {
        let text = message.lines().filter(|line| !marks(line)).collect::<Vec<_>>().join("\n");
        let text = text.trim();
        if text.is_empty() { "(It ended without a word.)".into() } else { text.into() }
    })
}

fn short(name: &str) -> &str {
    name.strip_prefix("refs/heads/").unwrap_or(name)
}

fn remote_refs(dir: &Path, patterns: &[&str]) -> io::Result<BTreeMap<String, String>> {
    let out = git(dir, &[&["ls-remote", REMOTE], patterns].concat(), NETWORK)?;
    // A pattern also matches the end of longer names, which `prepare` and `look` then do not ask for.
    let refs = out.lines().filter_map(|line| line.split_once('\t')).map(|(commit, name)| (name.to_owned(), commit.to_owned()));
    Ok(refs.collect())
}

/// Runs git without anybody to answer it.
fn git(dir: &Path, args: &[&str], timeout: Duration) -> io::Result<String> {
    let mut command = Command::new("git");
    command.arg("-C").arg(dir).args(["-c", "gc.auto=0", "-c", "maintenance.auto=false"]).args(args);
    command.env("GIT_TERMINAL_PROMPT", "0").env("GCM_INTERACTIVE", "never").env("GIT_OPTIONAL_LOCKS", "0").env("LC_ALL", "C");
    // Of its own, so that all of it ends with a timeout, and ssh cannot ask in the daemon's terminal.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let out = process::run(&mut command, timeout).map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut => io::Error::new(e.kind(), format!("git {} took too long", args[0])),
        io::ErrorKind::NotFound => io::Error::other("git is not installed"),
        _ => e,
    })?;
    if out.success {
        return Ok(out.stdout);
    }
    let error = out.stderr.lines().find(|line| !line.trim().is_empty()).unwrap_or("no reason given").trim();
    Err(io::Error::other(format!("git {}: {error}", args[0])))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_github_will_do() {
        for url in ["https://github.com/me/app", "https://me:x@github.com/me/app.git", "git@github.com:me/app.git", "ssh://git@ssh.github.com:443/me/app"] {
            assert!(on_github(url), "{url}");
        }
        for url in ["", "/tmp/github.com/app", "https://gitlab.com/me/github.com", "https://github.com.evil.example/x", "git@gitlab.com:me/app"] {
            assert!(!on_github(url), "{url}");
        }
    }

    #[test]
    fn a_report_is_known_by_the_id_of_its_job() {
        let message = "Fixed the login\n\nAll tests pass.\n\nNightherd-Job: s-1\nCo-Authored-By: x\n";
        assert_eq!(report(message, "s-1").unwrap(), "Fixed the login\n\nAll tests pass.\n\nCo-Authored-By: x");
        assert_eq!(report(message, "s-11"), None);
        assert_eq!(report("Nightherd-Job: s-11", "s-1"), None);
        assert_eq!(report("Nightherd-Job: s-1", "s-1").unwrap(), "(It ended without a word.)");
    }
    #[test]
    fn the_cloud_is_off_until_the_person_turns_it_on() {
        use crate::settings::{Coding, Settings};
        assert!(!Coding::default().cloud && Coding::default().cloud_public.is_empty());
        assert!(!Settings::default().coding.cloud);
        // Also for settings that were written before there was such a switch, or that say nothing of it.
        let old: Settings = serde_json::from_str(r#"{"coding": {"agent": "claude", "projects": ["/work/app"]}}"#).unwrap();
        assert!(!old.coding.cloud && old.coding.cloud_public.is_empty());
        let none: Settings = serde_json::from_str("{}").unwrap();
        assert!(!none.coding.cloud);
    }

    #[test]
    fn a_mark_is_known_by_the_id_and_the_nonce_of_its_job() {
        let (nonce, key) = secrets().unwrap();
        assert_eq!((nonce.len(), key.len()), (32, 64));
        assert_ne!(secrets().unwrap(), (nonce.clone(), key));
        let message = mark_message("s-1", &nonce);
        assert_eq!(message, format!("Nightherd job complete\n\nNightherd-Job: s-1\nNightherd-Nonce: {nonce}"));
        assert!(marked(&message, "s-1", &nonce));
        assert!(marked(&format!("anything\n  Nightherd-Nonce: {nonce}  \nCo-Authored-By: x\nNightherd-Job: s-1\n"), "s-1", &nonce));
        // Another job, another nonce, one of the two lines alone, or no nonce at all: not this job's mark.
        let other = "0".repeat(32);
        for (message, id, nonce) in [
            (message.as_str(), "s-11", nonce.as_str()),
            (message.as_str(), "s-1", other.as_str()),
            ("Nightherd-Job: s-1", "s-1", nonce.as_str()),
            (&format!("Nightherd-Nonce: {nonce}"), "s-1", nonce.as_str()),
            (&format!("Nightherd-Job: s-1\nNightherd-Nonce: {nonce}0"), "s-1", nonce.as_str()),
            ("Nightherd-Job: s-1\nNightherd-Nonce: ", "s-1", ""),
            (message.as_str(), "", nonce.as_str()),
        ] {
            assert!(!marked(message, id, nonce), "{message:?} {id:?} {nonce:?}");
        }
    }

    #[test]
    fn a_report_opens_only_with_the_key_of_its_job_and_as_it_was_written() {
        let (nonce, key) = secrets().unwrap();
        let report = "Fixed the login\n\n12 tests pass. 한글도 그대로.";
        let sealed = seal_report(&key, "s-1", &nonce, report).unwrap();
        // Nothing of it can be read in what is pushed, and no two are alike.
        assert!(!sealed.contains("login") && sealed.bytes().all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b)));
        assert_ne!(seal_report(&key, "s-1", &nonce, report).unwrap(), sealed);
        assert_eq!(open_report(&key, "s-1", &nonce, &sealed).unwrap(), report);
        assert_eq!(open_report(&key, "s-1", &nonce, &format!("{sealed}\n")).unwrap(), report);
        assert_eq!(open_report(&key, "s-1", &nonce, &seal_report(&key, "s-1", &nonce, "").unwrap()).unwrap(), "");
        // Another key, another job, another nonce, or a changed byte: it does not open.
        let (other_nonce, other_key) = secrets().unwrap();
        let mut changed = sealed.clone().into_bytes();
        changed[20] = if changed[20] == b'A' { b'B' } else { b'A' };
        let changed = String::from_utf8(changed).unwrap();
        for (key, id, nonce, sealed) in [
            (other_key.as_str(), "s-1", nonce.as_str(), sealed.as_str()),
            (key.as_str(), "s-2", nonce.as_str(), sealed.as_str()),
            (key.as_str(), "s-1", other_nonce.as_str(), sealed.as_str()),
            (key.as_str(), "s-1", nonce.as_str(), changed.as_str()),
            (key.as_str(), "s-1", nonce.as_str(), "Fixed the login, in plain words"),
            (key.as_str(), "s-1", nonce.as_str(), "QUJD"),
            (key.as_str(), "s-1", nonce.as_str(), ""),
            ("", "s-1", nonce.as_str(), sealed.as_str()),
            ("zz", "s-1", nonce.as_str(), sealed.as_str()),
        ] {
            assert!(open_report(key, id, nonce, sealed).is_err(), "{key:?} {id:?} {sealed:?}");
        }
        assert!(open_report(&key, "s-1", &nonce, &"A".repeat(MAX_SEALED_BYTES + 4)).unwrap_err().to_string().contains("too long"));
        assert_eq!(report_path("s-1"), ".nightherd/report-s-1.enc");
    }

    /// What the commands of the brief write (see `service::cloud`): made once with each of them, for a fixed key and nonce.
    #[test]
    fn a_report_that_the_session_encrypted_as_it_was_told_opens_here() {
        let key = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        let nonce = "00112233445566778899aabbccddeeff";
        // The first by node, the second by python's `cryptography`.
        for sealed in [
            "X4+Og38/EDW6jPJvQLMCqPXsBiqPhcF1rRhBOPx/2g1ssb94KF2QF3ynYruNdxVmAM+tRxtJtL/Hn4PU\n",
            "YmZG2XhjS0tx0tUbPkmQxLyyKmTo19hVCz85CvyqracHfyl2nYPDGy7Ntu3nOl18q+S5G3pRvTTBS56j\n",
        ] {
            assert_eq!(open_report(key, "s-7", nonce, sealed).unwrap(), "Fixed the login\n\n12 tests pass.\n");
        }
    }

    #[test]
    fn a_public_repository_is_refused_unless_the_person_named_it() {
        let says = |visibility: Visibility| move |_: &str| visibility.clone();
        let url = "git@github.com:Me/App.git";
        assert_eq!(may_go(url, &[], &says(Visibility::Private)), Ok(()));
        let refused = may_go(url, &[], &says(Visibility::Public)).unwrap_err();
        assert!(refused.starts_with("me/app is a public repository") && refused.contains("settings set coding-cloud-public"), "{refused}");
        // One that cannot be looked up counts as public.
        let unknown = may_go(url, &[], &says(Visibility::Unknown("GitHub answered 403".into()))).unwrap_err();
        assert!(unknown.contains("could not be found out (GitHub answered 403)") && unknown.contains("taken for a public one"), "{unknown}");
        // Allowed by name, however it is written, and then nobody is asked. Another name allows nothing.
        let never = |_: &str| -> Visibility { panic!("an allowed repository is not looked up") };
        assert_eq!(may_go(url, &["me/app".into()], &never), Ok(()));
        assert_eq!(may_go("https://github.com/me/app", &["Me/App".into()], &never), Ok(()));
        assert!(may_go(url, &["me/other".into(), "you/app".into()], &says(Visibility::Public)).is_err());
        // What is not on GitHub has no name to be allowed by.
        assert!(may_go("/tmp/hub.git", &["tmp/hub.git".into()], &says(Visibility::Public)).is_err());
        assert_eq!(visibility("/tmp/hub.git"), Visibility::Unknown("it is not the address of a repository on github.com".into()));

        for (url, repo) in [
            ("https://github.com/me/app", Some("me/app")),
            ("https://me:x@github.com/Me/App.git", Some("me/app")),
            ("git@github.com:me/app.git", Some("me/app")),
            ("ssh://git@ssh.github.com:443/me/my.app/", Some("me/my.app")),
            ("https://github.com/me", None),
            ("https://github.com/me/app/tree/main", None),
            ("https://gitlab.com/me/app", None),
            ("git@github.com:me/a b", None),
            ("", None),
        ] {
            assert_eq!(repo_of(url).as_deref(), repo, "{url}");
        }
    }

}
