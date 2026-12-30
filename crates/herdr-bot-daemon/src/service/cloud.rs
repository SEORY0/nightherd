//! Coding work in the cloud (see [`crate::cloud`]): handing it over in a
//! terminal, and looking on GitHub for what came of it.

use serde_json::{Value, json};
use std::path::Path;

use super::subagents::{GONE_MS, clip};
use super::{Params, Reply, Service, ServiceError};
use crate::cloud::{self, Cloud, Report};
use crate::core::TASK_LABEL;
use crate::settings::Settings;
use crate::store::Trail;
use crate::tasks::{Task, TaskState};
use crate::time;

/// A look at GitHub costs a request or two.
const LOOK_MS: u64 = 60_000;
/// After so long without a report nobody expects one any more.
const OPEN_MS: u64 = 24 * 60 * 60 * 1_000;
const MAX_REPORT_BYTES: usize = 100_000;
/// The person finds every session here.
pub(super) const SESSIONS: &str = "https://claude.ai/code";

impl Service {
    /// Whether this may go to the cloud, and what it would start from.
    /// It asks GitHub, so nobody may hold the store meanwhile.
    pub(super) fn to_cloud(&self, dir: Option<&Path>, by_bot: bool, trail: &Trail) -> Result<Cloud, ServiceError> {
        let no = |error: &str| Err(ServiceError::new("not_allowed", error));
        let Some(dir) = dir else {
            return Err(ServiceError::new("invalid", "work in the cloud needs the folder of a project"));
        };
        if by_bot {
            let coding = Settings::load(&self.home)?.coding;
            if !coding.cloud {
                return no("the person did not allow bots to use the cloud; they can with nightherd-botd settings set coding-cloud on");
            }
            if !coding.is_project(dir) {
                return no("bots may use the cloud only for the person's projects");
            }
            // Nobody is asked anything there.
            if trail.outside {
                return no("this began with a message from outside; the person has to hand it to the cloud");
            }
        }
        // A public repository is refused, whoever asks: everybody could read what the session pushes.
        let named = Settings::load(&self.home)?.coding.cloud_public;
        let may_go = |url: &str| cloud::may_go(url, &named, &self.options.cloud_visibility);
        cloud::prepare(dir, &self.options.cloud_remote, &may_go).map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => ServiceError::new("not_allowed", e.to_string()),
            _ => e.into(),
        })
    }

    /// What the terminal of the job runs, told once: a second run would be a second session.
    pub(super) fn task_hand_over(&self, params: Params) -> Reply {
        params.only(&["id"])?;
        let id = params.text("id")?;
        let mut store = self.store();
        let task = store.tasks.get(&id)?.clone();
        let Some(cloud) = &task.cloud else {
            return Err(ServiceError::new("invalid", "this job is not for the cloud"));
        };
        if !task.state.open() || cloud.begun {
            return Err(ServiceError::new("refused", "this job is over, or was handed over already"));
        }
        self.update(&mut store, &id, |cloud| cloud.begun = true)?;
        let mut argv = task.argv.clone();
        argv.push(brief(&task));
        Ok(json!({ "argv": argv }))
    }

    /// How that ended: with `failed`, there is no session.
    pub(super) fn task_handed_over(&self, params: Params) -> Reply {
        params.only(&["id", "failed"])?;
        let id = params.text("id")?;
        match params.optional::<String>("failed")? {
            Some(error) => drop(self.finish(&id, TaskState::Failed, None, Some(error), true)?),
            None => self.update(&mut self.store(), &id, |cloud| cloud.handed = true)?,
        }
        Ok(json!({ "id": id }))
    }

    /// Whether `claude` has said by now that the session is there.
    fn handed(&self, id: &str) -> Result<bool, ServiceError> {
        Ok(self.store().tasks.get(id)?.cloud.as_ref().is_some_and(|cloud| cloud.handed))
    }

    fn update(&self, store: &mut crate::store::Store, id: &str, change: impl FnOnce(&mut Cloud)) -> Result<(), ServiceError> {
        store.tasks.change(id, self.now(), |t| {
            if let Some(cloud) = &mut t.cloud {
                change(cloud);
            }
        })?;
        Ok(())
    }

    /// Looks whether it was handed over, and now and then whether its report is there.
    pub(super) fn follow_cloud(&self, task: &Task, cloud: &Cloud) -> Result<(), ServiceError> {
        // Without `claude` having run there is nothing to look for.
        if !cloud.begun {
            if self.core.find(TASK_LABEL, &task.id)?.is_none() && self.lasted(&task.id, "gone", GONE_MS) {
                self.finish(&task.id, TaskState::Failed, None, Some("its program ended before it was handed to the cloud".into()), true)?;
            }
            return Ok(());
        }
        let now = self.now();
        {
            let mut looks = self.cloud_looks.lock().unwrap();
            if looks.get(&task.id).is_some_and(|last| now.saturating_sub(*last) < LOOK_MS) {
                return Ok(());
            }
            looks.insert(task.id.clone(), now);
        }
        let mut known = cloud.clone();
        let looked = cloud::look(&task.working_directory, &mut known, &task.id);
        let error = match looked {
            Ok(Some(found)) => {
                let (report, unverified) = match found.report {
                    Report::Read(report) => (report, false),
                    Report::Unreadable(why) => (unread(&found.branch, &why), true),
                };
                self.update(&mut self.store(), &task.id, |cloud| {
                    cloud.branch = Some(found.branch);
                    cloud.commit = Some(found.commit);
                    cloud.handed = true;
                    cloud.unverified = unverified;
                    // Nothing is opened with it any more.
                    cloud.key = String::new();
                })?;
                self.finish(&task.id, TaskState::Done, Some(clip(report, MAX_REPORT_BYTES)), None, true)?;
                self.cloud_looks.lock().unwrap().remove(&task.id);
                return Ok(());
            }
            Ok(None) if now.saturating_sub(time::parse(&task.created_at).unwrap_or(0)) >= OPEN_MS => {
                let error = format!("no report from the cloud within a day. The session may still be there: {SESSIONS}");
                self.finish(&task.id, TaskState::Failed, None, Some(error), true)?;
                self.cloud_looks.lock().unwrap().remove(&task.id);
                return Ok(());
            }
            // Looked up in this order: before the terminal ends, it says whether the session is there.
            Ok(None) if !cloud.handed && self.core.find(TASK_LABEL, &task.id)?.is_none() && !self.handed(&task.id)? => {
                Some("its terminal ended before claude said that the session is there; its report is looked for all the same".into())
            }
            Ok(None) => None,
            // Offline, say. It goes on in the cloud all the same.
            Err(e) => Some(clip(format!("cannot look for its report just now: {e}"), 500)),
        };
        if error != task.error || known.seen != cloud.seen {
            let mut store = self.store();
            if store.tasks.get(&task.id)?.state.open() {
                store.tasks.change(&task.id, now, |t| {
                    t.error = error;
                    if let Some(cloud) = &mut t.cloud {
                        cloud.seen = known.seen;
                    }
                })?;
            }
        }
        Ok(())
    }
}

/// What is told in place of a report when the mark of a job is there without one that opens.
fn unread(branch: &str, why: &str) -> String {
    format!(
        "The job is marked as done on the branch {branch}, but there is no report that can be read: {why}. Anybody who can push to the \
         repository could have made that mark, so look at the branch before you rely on it."
    )
}

/// What the session reads. It cannot ask back, and its machine is not this one.
fn brief(task: &Task) -> String {
    let none = Cloud::default();
    let cloud = task.cloud.as_ref().unwrap_or(&none);
    let (from, id) = (cloud.from_branch.as_str(), task.id.as_str());
    let (file, bound) = (cloud::report_path(id), format!("nightherd-report:{id}:{}", cloud.nonce));
    let mark = cloud::mark_message(id, &cloud.nonce);
    let vars = format!("NH_KEY={} NH_AAD='{bound}'", cloud.key);
    format!(
        "You do one job in this repository, from the branch {from}, in the cloud. Nobody watches or answers questions: where something \
         is open, choose what is safest and say so in the report. Do not merge anything, and do not push to {from}.\n\n\
         The job:\n\n{}\n\n\
         When you are done, or cannot go on:\n\
         1. Commit your changes to a branch whose name begins with claude/.\n\
         2. Write your report to a file outside the repository, such as /tmp/report.md: a first line that sums it up, then what you \
         changed, how you tested it and what is left open. The report must never be in the repository in plain words: not in a file, \
         not in a commit message, not in a branch name. Others can read the repository.\n\
         3. Encrypt the report into {file} with one of these two commands, whichever runs (AES-256-GCM; the file is base64 of 12 \
         random bytes, the ciphertext and the tag):\n\n\
         {vars} node -e '{NODE}' /tmp/report.md {file}\n\n\
         {vars} python3 -c '{PYTHON}' /tmp/report.md {file}\n\n\
         The key in these commands is for this job only. Do not write it into any file, commit or message.\n\
         4. Commit {file} alone, in one last commit, whose message is exactly these lines and nothing else:\n\n{mark}\n\n\
         5. Push the branch, and delete /tmp/report.md. Do this also when there was nothing to change: the report reaches nobody \
         otherwise. If neither command runs, make the last commit empty (git commit --allow-empty) with the same message, and push.",
        task.text
    )
}

/// What encrypts the report where node is: as [`cloud::open_report`] reads it.
const NODE: &str = "const c=require(\"crypto\"),f=require(\"fs\"),p=require(\"path\");const iv=c.randomBytes(12);\
const e=c.createCipheriv(\"aes-256-gcm\",Buffer.from(process.env.NH_KEY,\"hex\"),iv);e.setAAD(Buffer.from(process.env.NH_AAD));\
const b=Buffer.concat([e.update(f.readFileSync(process.argv[1])),e.final()]);f.mkdirSync(p.dirname(process.argv[2]),{recursive:true});\
f.writeFileSync(process.argv[2],Buffer.concat([iv,b,e.getAuthTag()]).toString(\"base64\")+\"\\n\")";

/// The same where python has `cryptography`.
const PYTHON: &str = "import os,sys,base64;from cryptography.hazmat.primitives.ciphers.aead import AESGCM;iv=os.urandom(12);\
ct=AESGCM(bytes.fromhex(os.environ[\"NH_KEY\"])).encrypt(iv,open(sys.argv[1],\"rb\").read(),os.environ[\"NH_AAD\"].encode());\
os.makedirs(os.path.dirname(sys.argv[2]),exist_ok=True);open(sys.argv[2],\"w\").write(base64.b64encode(iv+ct).decode()+\"\\n\")";

/// For the bot, with the end of the job: where the work is.
pub(super) fn place(cloud: &Cloud) -> Value {
    let mut place = json!({ "branch": cloud.branch, "commit": cloud.commit, "started_from": cloud.from_branch, "without_uncommitted_changes": cloud.uncommitted });
    if cloud.unverified {
        place["report_unverified"] = json!(true);
    }
    place
}
