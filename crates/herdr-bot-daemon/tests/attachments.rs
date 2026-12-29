//! Files and images in chats: the store of blobs, how a message's files
//! reach a bot on each kind of harness, and what a bot puts into its chat
//! with `attach` and `say`. The harnesses are agents that only play their
//! protocols: this test program once more, as [`fake_agent`].

mod common;
#[path = "common/fake_agent.rs"]
mod fake_agent;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::Rig;
use herdr_bot_daemon::blobs::{self, MAX_BLOB_BYTES};
use herdr_bot_daemon::harness::registry;
use herdr_bot_daemon::ipc;
use herdr_bot_daemon::{Request, Response, Service, ServiceOptions};
use serde_json::{Value, json};

const LONG: Duration = Duration::from_secs(20);
/// The start of a PNG: enough to be taken for one.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
const PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUg==";

/// No test but a program: does something only when the daemon runs it.
#[test]
fn fake_agent() {
    if let Ok(role) = std::env::var("FAKE_AGENT") {
        fake_agent::run(&role);
        std::process::exit(0);
    }
}

/// A rig whose harnesses are all the fake agent, playing one protocol.
struct Fakes {
    rig: Rig,
    env: BTreeMap<String, String>,
}

impl std::ops::Deref for Fakes {
    type Target = Rig;
    fn deref(&self) -> &Rig {
        &self.rig
    }
}

impl Fakes {
    fn new(protocol: &str) -> Self {
        let rig = Rig::new();
        let path = |name: &str| rig.tmp.path().join(name).to_string_lossy().into_owned();
        let env = [
            ("FAKE_AGENT", protocol.to_owned()),
            ("FAKE_LOG", path("log")),
            ("FAKE_BEAT", path("beat")),
            ("FAKE_ENV", "1".to_owned()),
        ];
        let mut fakes = Self {
            rig,
            env: env.map(|(k, v)| (k.to_owned(), v)).into(),
        };
        fakes.reopen();
        fakes
    }

    fn with(mut self, name: &str, value: &str) -> Self {
        self.env.insert(name.into(), value.into());
        self.reopen();
        self
    }

    fn reopen(&mut self) {
        let options = ServiceOptions {
            harnesses: Box::new(|home| {
                let (mut harnesses, problems) = registry::list(home)?;
                for harness in &mut harnesses {
                    if let Some(structured) = &mut harness.structured {
                        structured.argv = fake_agent::again();
                        structured.sign_in = vec!["cached_token".into()];
                    }
                }
                Ok((harnesses, problems))
            }),
            session_env: self.env.clone(),
            ..self.rig.options()
        };
        self.rig.service = None;
        let service = Service::open(&self.rig.home(), self.rig.core.clone(), options);
        self.rig.service = Some(Arc::new(service.unwrap()));
    }

    fn until(&self, what: &str, holds: impl Fn() -> bool) {
        let start = Instant::now();
        loop {
            self.service().pump();
            if holds() {
                return;
            }
            assert!(start.elapsed() < LONG, "never: {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn status(&self, bot: &str) -> String {
        let status = self.ok("bot.status", json!({"id": bot}));
        status["session"]["status"].as_str().unwrap().to_owned()
    }

    fn replies(&self, bot: &str) -> usize {
        let entries = self.ok("history.list", json!({"bot": bot, "limit": 200}));
        let entries = entries["entries"].as_array().unwrap().iter();
        entries.filter(|entry| entry["event"] == "replied").count()
    }

    /// Sends a message with files, and waits for the answer to it.
    fn turn(&self, bot: &str, text: &str, files: &[&str]) -> Value {
        let before = self.replies(bot);
        let sent = self.ok(
            "message.send",
            json!({"bot": bot, "text": text, "attachments": files, "deliver": true}),
        );
        assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
        self.until("an answer", || {
            self.replies(bot) > before && self.status(bot) != "working"
        });
        sent
    }

    /// Each line the agents were sent.
    fn log(&self) -> Vec<Value> {
        let log = fs::read_to_string(self.tmp.path().join("log")).unwrap_or_default();
        log.lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The endpoint of the session that was started last.
    fn endpoint(&self) -> String {
        let env = self.log().into_iter().rfind(|line| line["env"].is_object());
        env.unwrap()["env"]["endpoint"].as_str().unwrap().to_owned()
    }
}

/// What a request at a session's endpoint came to.
fn at(address: &str, op: &str, params: Value) -> Response {
    let mut request = Request::new(op);
    request.params = params.as_object().unwrap().clone();
    ipc::call_session(address, &request).unwrap()
}

/// An image and a text beside the home, as the person has them somewhere.
fn files(rig: &Rig) -> (String, String) {
    let dir = rig.tmp.path().join("desk");
    fs::create_dir_all(&dir).unwrap();
    let (png, txt) = (dir.join("shot.png"), dir.join("notes.txt"));
    fs::write(&png, PNG).unwrap();
    fs::write(&txt, "hello\n").unwrap();
    let whole = |path: PathBuf| path.to_string_lossy().into_owned();
    (whole(png), whole(txt))
}

fn timeline(rig: &Rig, bot: &str) -> Vec<Value> {
    let listed = rig.ok("timeline.list", json!({"conv": format!("bot:{bot}")}));
    listed["entries"].as_array().unwrap().clone()
}

/// Where a bot reads a file that was sent to it.
fn given(rig: &Rig, bot: &str, attachment: &Value, name: &str) -> PathBuf {
    let sha256 = attachment["sha256"].as_str().unwrap();
    let state = rig.tmp.path().join(".state");
    let files = state.join("inbox").join(bot).join("files");
    files.join(&sha256[..12]).join(name)
}

#[test]
fn a_file_is_kept_once_by_what_is_in_it() {
    let rig = Rig::new();
    let (png, txt) = files(&rig);
    let first = rig.ok("blob.add", json!({"path": png}))["blob"].clone();
    assert_eq!(
        (&first["name"], &first["mime"], &first["bytes"]),
        (&json!("shot.png"), &json!("image/png"), &json!(PNG.len()))
    );
    let sha256 = first["sha256"].as_str().unwrap();
    assert_eq!(first["id"], format!("b-{sha256}"));
    let path = Path::new(first["path"].as_str().unwrap());
    let kept = rig.tmp.path().join(".state/blobs").join(&sha256[..2]);
    assert_eq!(path, kept.join(sha256));
    assert_eq!(fs::read(path).unwrap(), PNG);

    // The same bytes under another name are the same blob.
    let copy = rig.tmp.path().join("desk/copy.bin");
    fs::copy(&png, &copy).unwrap();
    let second = rig.ok("blob.add", json!({"path": copy, "name": "again.png"}))["blob"].clone();
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["name"], "again.png");
    // By its bytes, whatever its name says.
    assert_eq!(second["mime"], "image/png");
    let files = fs::read_dir(&kept).unwrap().count();
    assert_eq!(files, 2, "the bytes and the note beside them");
    // As it was first added.
    let got = rig.ok("blob.get", json!({"id": first["id"]}))["blob"].clone();
    assert_eq!(got, first);

    let text = rig.ok("blob.add", json!({"path": txt}))["blob"].clone();
    assert_eq!(text["mime"], "text/plain");
    assert_ne!(text["id"], first["id"]);

    // Sent by its id, a blob has the name the message gives it, and its kind
    // goes by that name where the bytes do not say.
    rig.bot("n", json!({}));
    let named = json!([{"id": first["id"], "name": "dir/chart of May.png"}, {"id": text["id"], "name": "table.csv"}]);
    let sent = rig.ok("message.send", json!({"bot": "n", "attachments": named}));
    let sent = &sent["message"]["attachments"];
    assert_eq!(
        (&sent[0]["name"], &sent[0]["mime"], &sent[0]["id"]),
        (&json!("chart of May.png"), &json!("image/png"), &first["id"])
    );
    assert_eq!(
        (&sent[1]["name"], &sent[1]["mime"], &sent[1]["id"]),
        (&json!("table.csv"), &json!("text/csv"), &text["id"])
    );
    let shown = timeline(&rig, "n")[0]["body"]["attachments"].clone();
    assert_eq!(shown[0]["name"], "chart of May.png");
    // Without one it is as it was first added.
    let sent = rig.ok(
        "message.send",
        json!({"bot": "n", "attachments": [first["id"]]}),
    );
    assert_eq!(sent["message"]["attachments"][0]["name"], "shot.png");

    // Only files, of a size, by a whole path.
    let dir = rig.tmp.path().join("desk");
    assert_eq!(
        rig.ask("blob.add", json!({"path": dir})).unwrap_err(),
        "invalid"
    );
    assert_eq!(
        rig.ask("blob.add", json!({"path": "shot.png"}))
            .unwrap_err(),
        "invalid"
    );
    let none = rig.tmp.path().join("desk/none");
    assert_eq!(
        rig.ask("blob.add", json!({"path": none})).unwrap_err(),
        "not_found"
    );
    let big = rig.tmp.path().join("desk/big");
    fs::File::create(&big)
        .unwrap()
        .set_len(MAX_BLOB_BYTES + 1)
        .unwrap();
    assert_eq!(
        rig.ask("blob.add", json!({"path": big})).unwrap_err(),
        "invalid"
    );
    let unknown = format!("b-{}", "0".repeat(64));
    assert_eq!(
        rig.ask("blob.get", json!({"id": unknown})).unwrap_err(),
        "not_found"
    );
    assert_eq!(
        rig.ask("blob.get", json!({"id": "../lock"})).unwrap_err(),
        "invalid"
    );

    // The store is the person's: a bot neither adds to it nor reads from it.
    let address = rig.bot("a", json!({}));
    let asked = json!({"path": png, "caller": address});
    assert_eq!(rig.ask("blob.add", asked).unwrap_err(), "not_allowed");
    let asked = json!({"id": first["id"], "caller": address});
    assert_eq!(rig.ask("blob.get", asked).unwrap_err(), "not_allowed");
    let asked = json!({"bot": "a", "text": "x", "attachments": [png], "caller": address});
    assert_eq!(rig.ask("message.send", asked).unwrap_err(), "not_allowed");
}

#[test]
fn a_bot_in_a_terminal_is_told_where_the_files_are() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    let (png, txt) = files(&rig);

    // A message can be files only.
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "attachments": [png, txt]}),
    );
    let attachments = sent["message"]["attachments"].as_array().unwrap();
    assert_eq!(attachments.len(), 2);
    assert_eq!(sent["message"]["text"], Value::Null);
    let read = rig.deliver("a", &address);
    let image = given(&rig, "a", &attachments[0], "shot.png");
    let notes = given(&rig, "a", &attachments[1], "notes.txt");
    // In a frame of its own, before the message and not in it.
    let told = format!(
        "\nFrom: the person\nAttachments: shot.png (image/png, {} B) at {}; notes.txt (text/plain, 6 B) at {}\n[nightherd] End of context\n\n",
        PNG.len(),
        image.display(),
        notes.display()
    );
    assert!(read.starts_with("[nightherd] Context for this turn\nTime: ") && read.ends_with(&told), "{read}");
    // A terminal is never shown an image: it opens the file.
    assert!(!read.contains("shown to you"), "{read}");
    assert_eq!(fs::read(&image).unwrap(), PNG);
    assert_eq!(fs::read_to_string(&notes).unwrap(), "hello\n");

    // The entry of the message has its files, and so has the queue.
    let entry = timeline(&rig, "a").remove(0);
    assert_eq!(entry["kind"], "text");
    assert_eq!(entry["body"]["attachments"], json!(attachments));
    assert_eq!(entry["body"]["delivery"], "delivered");
    let queued = rig.ok("queue.list", json!({"bot": "a", "all": true}));
    assert_eq!(queued["messages"][0]["attachments"], json!(attachments));

    // With text, by the id of a blob, and the same file twice is once.
    let blob = rig.ok("blob.add", json!({"path": png}))["blob"].clone();
    let files = json!([blob["id"], {"id": blob["id"], "name": "other.png"}, {"path": txt, "name": "read me.txt"}]);
    let sent = rig.ok(
        "message.send",
        json!({"bot": "a", "text": "Look at these", "attachments": files}),
    );
    let attachments = sent["message"]["attachments"].as_array().unwrap();
    let names: Vec<_> = attachments
        .iter()
        .map(|file| file["name"].clone())
        .collect();
    assert_eq!(names, ["shot.png", "read me.txt"]);
    let read = rig.deliver("a", &address);
    let renamed = given(&rig, "a", &attachments[1], "read me.txt");
    assert!(
        read.contains("\nAttachments: shot.png (image/png, ") && read.ends_with("\n[nightherd] End of context\n\nLook at these"),
        "{read}"
    );
    assert!(
        read.contains(&format!("at {}", renamed.display())),
        "{read}"
    );
    assert!(renamed.is_file());

    // After a restart the queue still has them.
    let mut rig = rig;
    rig.restart();
    let queued = rig.ok("queue.list", json!({"bot": "a", "all": true}));
    assert_eq!(queued["messages"][1]["attachments"], json!(attachments));

    // A new terminal is told what was said, with the files that came with it.
    let address = rig.start("a");
    let read = rig.say("a", &address, "And now?");
    assert!(read.contains("This terminal is new"), "{read}");
    assert!(read.contains("[attached: shot.png (image/png"), "{read}");
    assert!(read.contains("read me.txt"), "{read}");

    // Neither text nor files is no message, and too many files are none.
    assert_eq!(
        rig.ask("message.send", json!({"bot": "a"})).unwrap_err(),
        "invalid"
    );
    let nothing = json!({"bot": "a", "text": " ", "attachments": []});
    assert_eq!(rig.ask("message.send", nothing).unwrap_err(), "invalid");
    let many: Vec<String> = (0..11)
        .map(|n| {
            let path = rig.tmp.path().join(format!("desk/{n}.txt"));
            fs::write(&path, format!("{n}")).unwrap();
            path.to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(
        rig.ask("message.send", json!({"bot": "a", "attachments": many}))
            .unwrap_err(),
        "invalid"
    );
    let missing = json!({"bot": "a", "attachments": [rig.tmp.path().join("desk/none")]});
    assert_eq!(rig.ask("message.send", missing).unwrap_err(), "not_found");
    assert_eq!(
        rig.ask(
            "message.send",
            json!({"bot": "a", "attachments": ["shot.png"]})
        )
        .unwrap_err(),
        "invalid"
    );
}

#[test]
fn a_room_passes_the_persons_files_on() {
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.ok(
        "room.create",
        json!({"id": "r", "name": "R", "members": ["a"]}),
    );
    let (png, _) = files(&rig);
    let sent = rig.ok(
        "room.send",
        json!({"room": "r", "text": "@a see this", "attachments": [png]}),
    );
    let attachments = sent["message"]["attachments"].clone();
    assert_eq!(attachments[0]["name"], "shot.png");
    let read = rig.deliver("a", &address);
    let image = given(&rig, "a", &attachments[0], "shot.png");
    assert!(
        read.contains(&format!(
            "\nFrom: the person, in the room\nAttachments: shot.png (image/png, {} B) at {}\n[nightherd] End of context\n\n# Room chat: \"R\"\n",
            PNG.len(),
            image.display()
        )),
        "{read}"
    );
    assert!(image.is_file());
    // In the room's chat, and in the bot's.
    let room = rig.ok("timeline.list", json!({"conv": "room:r"}));
    assert_eq!(room["entries"][0]["body"]["attachments"], attachments);
    assert_eq!(timeline(&rig, "a")[0]["body"]["attachments"], attachments);
    // A bot puts files into its own chat, not into a room.
    let from_bot = json!({"room": "r", "from": "a", "text": "mine", "attachments": [png]});
    assert_eq!(rig.ask("room.send", from_bot).unwrap_err(), "invalid");
}

#[test]
fn claude_is_shown_an_image_and_told_where_other_files_are() {
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let (png, txt) = files(&fakes);
    let sent = fakes.turn("a", "What is this?", &[&png, &txt]);
    let attachments = &sent["message"]["attachments"];

    let said: Vec<_> = fakes
        .log()
        .into_iter()
        .filter(|line| line["type"] == "user")
        .collect();
    let content = said[0]["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2, "{content:?}");
    let source = json!({"type": "base64", "media_type": "image/png", "data": PNG_BASE64});
    assert_eq!(content[0], json!({"type": "image", "source": source}));
    assert_eq!(content[1]["type"], "text");
    let text = content[1]["text"].as_str().unwrap();
    let image = given(&fakes, "a", &attachments[0], "shot.png");
    let notes = given(&fakes, "a", &attachments[1], "notes.txt");
    let line = format!(
        "\nAttachments: shot.png (image/png, {} B) at {}, shown to you as an image; notes.txt (text/plain, 6 B) at {}\n[nightherd] End of context\n\nWhat is this?",
        PNG.len(),
        image.display(),
        notes.display()
    );
    assert!(text.contains(&line), "{text}");
    assert!(image.is_file() && notes.is_file());

    // Without files a message is text, as before.
    fakes.turn("a", "And this?", &[]);
    let said: Vec<_> = fakes
        .log()
        .into_iter()
        .filter(|line| line["type"] == "user")
        .collect();
    let plain = said[1]["message"]["content"].as_str().unwrap();
    assert!(
        plain.ends_with("And this?") && !plain.contains("Attachments:"),
        "{plain}"
    );

    // It may read where its files are, and not where all files are kept.
    let settings = fakes.read(".state/harness/a.session.json");
    assert!(settings.contains("/.state/inbox/a/files/**)"), "{settings}");
    let settings: Value = serde_json::from_str(&settings).unwrap();
    let denied = settings["permissions"]["deny"].to_string();
    assert!(denied.contains("/.state/blobs/**)"), "{denied}");
}

#[test]
fn a_message_into_work_keeps_its_image() {
    // claude's turn is stopped for it, and the next one begins with the image.
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    let (png, _) = files(&fakes);
    fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "<<slow>>", "deliver": true}),
    );
    fakes.until("work", || fakes.status("a") == "working");
    let sent = fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "Use this instead", "attachments": [png]}),
    );
    assert_eq!(sent["delivery"]["outcome"], "delivered", "{sent}");
    fakes.until("its end", || fakes.status("a") == "idle");
    let said: Vec<_> = fakes
        .log()
        .into_iter()
        .filter(|line| line["type"] == "user")
        .collect();
    let content = said[1]["message"]["content"].as_array().unwrap();
    assert_eq!(content[0]["source"]["data"], PNG_BASE64);
    let text = content[1]["text"].as_str().unwrap();
    assert!(
        text.contains("stopped you") && text.ends_with("Use this instead"),
        "{text}"
    );
    let entry = timeline(&fakes, "a")
        .into_iter()
        .find(|entry| entry["body"]["text"] == "Use this instead");
    assert_eq!(entry.unwrap()["body"]["steered"], "redirected");

    // codex takes it into the turn under way.
    let fakes = Fakes::new("codex");
    fakes.ok(
        "bot.create",
        json!({"id": "a", "harness": "codex", "driver": "structured"}),
    );
    let (png, _) = files(&fakes);
    fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "<<slow>>", "deliver": true}),
    );
    fakes.until("work", || fakes.status("a") == "working");
    let sent = fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "Use this instead", "attachments": [png]}),
    );
    let image = given(&fakes, "a", &sent["message"]["attachments"][0], "shot.png");
    fakes.until("its end", || fakes.status("a") == "idle");
    let steered = fakes
        .log()
        .into_iter()
        .find(|line| line["method"] == "turn/steer")
        .unwrap();
    assert_eq!(
        steered["params"]["input"][1],
        json!({"type": "localImage", "path": image})
    );
}

#[test]
fn codex_reads_an_image_from_its_file() {
    let fakes = Fakes::new("codex");
    fakes.ok(
        "bot.create",
        json!({"id": "a", "harness": "codex", "driver": "structured"}),
    );
    let (png, txt) = files(&fakes);
    // A name that does not say what it is: codex opens it by one that does.
    let bare = fakes.tmp.path().join("desk/picture");
    fs::copy(&png, &bare).unwrap();
    let sent = fakes.turn("a", "What is this?", &[&bare.to_string_lossy(), &txt]);
    let attachments = &sent["message"]["attachments"];
    assert_eq!(attachments[0]["name"], "picture");
    let image = given(&fakes, "a", &attachments[0], "picture.png");

    let started = fakes
        .log()
        .into_iter()
        .find(|line| line["method"] == "turn/start")
        .unwrap();
    let input = started["params"]["input"].as_array().unwrap();
    assert_eq!(input.len(), 2, "{input:?}");
    assert_eq!(input[1], json!({"type": "localImage", "path": image}));
    assert_eq!(fs::read(&image).unwrap(), PNG);
    let text = input[0]["text"].as_str().unwrap();
    assert!(
        text.contains("shown to you as an image; notes.txt (text/plain, 6 B) at "),
        "{text}"
    );
    let session = fakes.ok("bot.status", json!({"id": "a"}))["session"].clone();
    assert_eq!(session["capabilities"]["images"], "inline");
}

#[test]
fn an_acp_agent_gets_an_image_only_if_it_says_it_takes_them() {
    let prompts = |fakes: &Fakes| {
        let log = fakes.log().into_iter();
        let prompts = log.filter(|line| line["method"] == "session/prompt");
        prompts
            .map(|line| line["params"]["prompt"].clone())
            .collect::<Vec<_>>()
    };
    let fakes = Fakes::new("acp");
    fakes.ok(
        "bot.create",
        json!({"id": "a", "harness": "opencode", "driver": "structured"}),
    );
    let (png, _) = files(&fakes);
    fakes.turn("a", "What is this?", &[&png]);
    let prompt = prompts(&fakes).remove(0);
    let blocks = prompt.as_array().unwrap();
    let image = blocks
        .iter()
        .find(|block| block["type"] == "image")
        .unwrap();
    assert_eq!(
        image,
        &json!({"type": "image", "mimeType": "image/png", "data": PNG_BASE64})
    );
    let text = blocks.last().unwrap()["text"].as_str().unwrap();
    assert!(
        text.contains("shown to you as an image") && text.ends_with("What is this?"),
        "{text}"
    );

    // One that takes none is told where the file is, and nothing else.
    let fakes = Fakes::new("acp").with("FAKE_FORGETS", "1");
    fakes.ok(
        "bot.create",
        json!({"id": "a", "harness": "opencode", "driver": "structured"}),
    );
    let (png, _) = files(&fakes);
    let sent = fakes.turn("a", "What is this?", &[&png]);
    let image = given(&fakes, "a", &sent["message"]["attachments"][0], "shot.png");
    let prompt = prompts(&fakes).remove(0);
    let blocks = prompt.as_array().unwrap();
    assert!(
        blocks.iter().all(|block| block["type"] == "text"),
        "{blocks:?}"
    );
    let text = blocks.last().unwrap()["text"].as_str().unwrap();
    let line = format!(
        "Attachments: shot.png (image/png, {} B) at {}\n",
        PNG.len(),
        image.display()
    );
    assert!(text.contains(&line), "{text}");
    assert!(image.is_file());
    let session = fakes.ok("bot.status", json!({"id": "a"}))["session"].clone();
    assert_eq!(session["capabilities"]["images"], "file_path");
}

#[test]
fn a_bot_puts_a_file_it_made_into_its_chat() {
    let rig = Rig::new();
    let work = tempfile::tempdir().unwrap();
    let address = rig.bot("a", json!({"working_directory": work.path()}));
    fs::create_dir_all(work.path().join("out")).unwrap();
    fs::write(work.path().join("out/chart.png"), PNG).unwrap();
    fs::write(work.path().join("report.md"), "# Report\n").unwrap();
    let cursor = rig.ok("events.since", json!({}))["cursor"].clone();

    // By a path from where it works.
    let attached = rig.ok(
        "chat.attach",
        json!({"bot": "a", "path": "out/chart.png", "text": "The chart"}),
    );
    let file = &attached["attachment"];
    assert_eq!(
        (&file["name"], &file["mime"]),
        (&json!("chart.png"), &json!("image/png"))
    );
    let kept = Path::new(file["path"].as_str().unwrap());
    assert!(kept.starts_with(rig.tmp.path().join(".state/blobs")));
    assert_eq!(fs::read(kept).unwrap(), PNG);
    let entry = timeline(&rig, "a").pop().unwrap();
    assert_eq!(entry["id"], attached["entry"]);
    assert_eq!(
        (&entry["kind"], &entry["author"]),
        (&json!("attachment"), &json!("bot:a"))
    );
    assert_eq!(
        entry["body"],
        json!({"attachments": [file], "text": "The chart"})
    );
    // At once, for whoever follows the chat, and it is something new to see.
    let events = rig.ok("events.since", json!({"cursor": cursor, "wait_ms": 0}));
    let event = &events["events"][0];
    assert_eq!(
        (&event["type"], &event["entry"]["kind"]),
        (&json!("entry"), &json!("attachment"))
    );
    let marks = rig.ok("timeline.seen", json!({}));
    assert_eq!(marks["last"]["bot:a"], entry["seq"]);

    // Under another name, and by a whole path.
    let whole = work.path().join("report.md");
    let attached = rig.ok(
        "chat.attach",
        json!({"bot": "a", "path": whole, "name": "Report for May.md"}),
    );
    assert_eq!(attached["attachment"]["name"], "Report for May.md");
    assert_eq!(attached["attachment"]["mime"], "text/markdown");

    // Never the daemon's own records, the vault, or where keys are kept.
    let state = rig.tmp.path().join(".state");
    fs::create_dir_all(state.join("vault")).unwrap();
    fs::write(state.join("vault/secrets.enc"), "{}").unwrap();
    fs::write(work.path().join(".env"), "TOKEN=1").unwrap();
    fs::create_dir_all(work.path().join(".ssh")).unwrap();
    fs::write(work.path().join(".ssh/id_ed25519"), "key").unwrap();
    let blob = file["path"].as_str().unwrap().to_owned();
    let never = [
        state.join("vault/secrets.enc"),
        state.join("timeline/bot-a.jsonl"),
        state.join("messages/a.jsonl"),
        PathBuf::from(blob),
        work.path().join(".env"),
        work.path().join(".ssh/id_ed25519"),
        work.path()
            .join("../")
            .join(rig.tmp.path())
            .join(".state/lock"),
    ];
    for path in &never {
        let asked = rig.ask("chat.attach", json!({"bot": "a", "path": path}));
        assert_eq!(asked.unwrap_err(), "not_allowed", "{}", path.display());
    }
    // Nor by a link in its folder that leads there.
    #[cfg(unix)]
    {
        let link = work.path().join("innocent.txt");
        std::os::unix::fs::symlink(state.join("vault/secrets.enc"), &link).unwrap();
        let asked = rig.ask("chat.attach", json!({"bot": "a", "path": "innocent.txt"}));
        assert_eq!(asked.unwrap_err(), "not_allowed");
    }
    // Each refusal is on record.
    let record = rig.ok("audit.list", json!({"bot": "a"}))["records"].to_string();
    assert!(
        record.contains("attach ") && record.contains("denied"),
        "{record}"
    );

    // What is not there, and what is no file.
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "a", "path": "none.png"}))
            .unwrap_err(),
        "not_found"
    );
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "a", "path": "out"}))
            .unwrap_err(),
        "invalid"
    );
    let big = work.path().join("big.bin");
    fs::File::create(&big)
        .unwrap()
        .set_len(MAX_BLOB_BYTES + 1)
        .unwrap();
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "a", "path": "big.bin"}))
            .unwrap_err(),
        "invalid"
    );

    // A bot attaches for itself only.
    rig.bot("b", json!({}));
    let other = json!({"bot": "b", "path": whole, "caller": address});
    assert_eq!(rig.ask("chat.attach", other).unwrap_err(), "not_allowed");
    let own = json!({"bot": "a", "path": "report.md", "caller": address});
    rig.ok("chat.attach", own);

    // So many in a turn, and no more.
    let so_far = timeline(&rig, "a")
        .iter()
        .filter(|entry| entry["kind"] == "attachment")
        .count();
    for _ in so_far..10 {
        rig.ok("chat.attach", json!({"bot": "a", "path": "report.md"}));
    }
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "a", "path": "report.md"}))
            .unwrap_err(),
        "limit"
    );
}

#[test]
fn a_file_outside_its_folder_goes_through_the_review() {
    let rig = Rig::new();
    let work = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let file = elsewhere.path().join("data.csv");
    fs::write(&file, "a,b\n").unwrap();
    // A balanced bot reads there without a question, so it may show it.
    rig.bot("a", json!({"working_directory": work.path()}));
    let attached = rig.ok("chat.attach", json!({"bot": "a", "path": file}));
    assert_eq!(attached["attachment"]["mime"], "text/csv");
    // Unless a rule of the person's holds that back.
    rig.ok(
        "review.add",
        json!({"action": "deny", "tool": "read", "path": elsewhere.path()}),
    );
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "a", "path": file}))
            .unwrap_err(),
        "not_allowed"
    );
    // In its folder it needs nobody's word.
    fs::write(work.path().join("mine.csv"), "c\n").unwrap();
    rig.ok("chat.attach", json!({"bot": "a", "path": "mine.csv"}));

    // One that asks before it reads elsewhere has nobody to ask here.
    rig.bot(
        "b",
        json!({"working_directory": work.path(), "autonomy": "ask"}),
    );
    let other = tempfile::tempdir().unwrap();
    fs::write(other.path().join("x.txt"), "x").unwrap();
    let asked = rig.service().handle(&{
        let mut request = Request::new("chat.attach");
        request.params = json!({"bot": "b", "path": other.path().join("x.txt")})
            .as_object()
            .unwrap()
            .clone();
        request
    });
    assert_eq!(asked.code.as_deref(), Some("not_allowed"));
    assert!(
        asked
            .error
            .unwrap()
            .contains("outside the folder where you work")
    );
    rig.ok("chat.attach", json!({"bot": "b", "path": "mine.csv"}));
    // Another bot's files are Nightherd's own.
    let soul = rig.tmp.path().join("a/SOUL.md");
    fs::write(&soul, "Ada").unwrap();
    assert_eq!(
        rig.ask("chat.attach", json!({"bot": "b", "path": soul}))
            .unwrap_err(),
        "not_allowed"
    );
}

/// A link is judged by where it leads, and what is copied is what was judged.
#[cfg(unix)]
#[test]
fn a_link_in_its_folder_is_the_file_it_leads_to() {
    use std::os::unix::fs::symlink;
    let rig = Rig::new();
    // Both work in their own folders, as bots do unless they are told otherwise.
    rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let own = rig.tmp.path().join("a");
    fs::write(rig.tmp.path().join("b/MEMORY.md"), "b's own: wombat-7741").unwrap();
    fs::create_dir_all(rig.tmp.path().join(".shared")).unwrap();
    fs::write(
        rig.tmp.path().join(".shared/notes.md"),
        "shared: wombat-7741",
    )
    .unwrap();
    symlink(rig.tmp.path().join("b/MEMORY.md"), own.join("notes.md")).unwrap();
    symlink(rig.tmp.path().join(".shared/notes.md"), own.join("more.md")).unwrap();
    symlink(rig.tmp.path().join("b"), own.join("folder")).unwrap();
    symlink(rig.tmp.path().join(".state"), own.join("records")).unwrap();
    for path in [
        "notes.md",
        "more.md",
        "folder/MEMORY.md",
        "records/messages/a.jsonl",
    ] {
        let asked = rig.ask("chat.attach", json!({"bot": "a", "path": path}));
        assert_eq!(asked.unwrap_err(), "not_allowed", "{path}");
    }
    let kept = fs::read_dir(rig.tmp.path().join(".state/blobs"));
    assert!(kept.map_or(true, |mut kept| kept.next().is_none()));
    assert!(timeline(&rig, "a").is_empty());

    // One that asks before it reads elsewhere gets nothing out by a link either.
    let work = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    fs::write(elsewhere.path().join("data.csv"), "a,b\n").unwrap();
    rig.bot(
        "c",
        json!({"working_directory": work.path(), "autonomy": "ask"}),
    );
    symlink(
        elsewhere.path().join("data.csv"),
        work.path().join("data.csv"),
    )
    .unwrap();
    let asked = rig.ask("chat.attach", json!({"bot": "c", "path": "data.csv"}));
    assert_eq!(asked.unwrap_err(), "not_allowed");

    // A link that stays in its folder is a file of its folder, under the name it was called by.
    fs::write(work.path().join("report-v2.md"), "# Report\n").unwrap();
    symlink(
        work.path().join("report-v2.md"),
        work.path().join("latest.md"),
    )
    .unwrap();
    let attached = rig.ok("chat.attach", json!({"bot": "c", "path": "latest.md"}));
    assert_eq!(attached["attachment"]["name"], "latest.md");
    assert_eq!(attached["attachment"]["bytes"], 9);
}

#[test]
fn a_bot_says_something_while_it_works() {
    let fakes = Fakes::new("claude");
    fakes.service().served();
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.ok("bot.create", json!({"id": "b"}));
    let sent = fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "<<slow>>", "deliver": true}),
    );
    let turn = sent["message"]["message_id"].clone();
    fakes.until("work", || fakes.status("a") == "working");
    let address = fakes.endpoint();
    let cursor = fakes.ok("events.since", json!({}))["cursor"].clone();

    // From its session it is the bot's own, whoever is named.
    let token = format!("ghp_{}", "a1".repeat(18));
    let said = at(
        &address,
        "chat.say",
        json!({"bot": "b", "text": format!("Half way. I use {token}")}),
    );
    assert!(said.ok, "{said:?}");
    assert_eq!(said.body["bot"], "a");
    let entry = timeline(&fakes, "a").pop().unwrap();
    assert_eq!(entry["id"], said.body["entry"]);
    assert_eq!(
        (&entry["kind"], &entry["author"], &entry["turn"]),
        (&json!("text"), &json!("bot:a"), &turn)
    );
    // A secret is not shown, here as anywhere in a chat.
    assert_eq!(
        entry["body"],
        json!({"text": "Half way. I use [hidden: github_token]", "source": "say"})
    );
    assert!(timeline(&fakes, "b").is_empty());
    // At once, while the turn goes on.
    let events = fakes.ok("events.since", json!({"cursor": cursor, "wait_ms": 0}));
    let told = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| event["type"] == "entry");
    assert_eq!(told.unwrap()["entry"]["body"]["source"], "say");
    assert_eq!(fakes.status("a"), "working");
    let marks = fakes.ok("timeline.seen", json!({}));
    assert_eq!(marks["last"]["bot:a"], entry["seq"]);

    // It attaches the same way: a file in its folder.
    let folder = fakes.tmp.path().join("a");
    fs::write(folder.join("plot.png"), PNG).unwrap();
    let attached = at(
        &address,
        "chat.attach",
        json!({"bot": "b", "path": "plot.png"}),
    );
    assert!(attached.ok, "{attached:?}");
    let entry = timeline(&fakes, "a").pop().unwrap();
    assert_eq!(
        (&entry["kind"], &entry["turn"]),
        (&json!("attachment"), &turn)
    );
    assert_eq!(entry["body"]["attachments"][0]["name"], "plot.png");
    // The store of blobs is not for a session to ask.
    let refused = at(
        &address,
        "blob.get",
        json!({"id": entry["body"]["attachments"][0]["id"]}),
    );
    assert_eq!(refused.code.as_deref(), Some("not_allowed"));
    let refused = at(
        &address,
        "blob.add",
        json!({"path": folder.join("plot.png")}),
    );
    assert_eq!(refused.code.as_deref(), Some("not_allowed"));

    // Not empty, not long, and so many in a turn.
    assert_eq!(
        fakes
            .ask("chat.say", json!({"bot": "a", "text": "  "}))
            .unwrap_err(),
        "invalid"
    );
    let long = "x".repeat(4001);
    assert_eq!(
        fakes
            .ask("chat.say", json!({"bot": "a", "text": long}))
            .unwrap_err(),
        "invalid"
    );
    for n in 1..20 {
        fakes.ok("chat.say", json!({"bot": "a", "text": format!("Step {n}")}));
    }
    assert_eq!(
        fakes
            .ask("chat.say", json!({"bot": "a", "text": "One more"}))
            .unwrap_err(),
        "limit"
    );

    // The next turn has its own count.
    fakes.ok("bot.interrupt", json!({"bot": "a"}));
    fakes.until("its end", || fakes.status("a") == "idle");
    let sent = fakes.ok(
        "message.send",
        json!({"bot": "a", "text": "<<slow>>", "deliver": true}),
    );
    fakes.until("work", || fakes.status("a") == "working");
    fakes.ok("chat.say", json!({"bot": "a", "text": "Again"}));
    let entry = timeline(&fakes, "a").pop().unwrap();
    assert_eq!(entry["turn"], sent["message"]["message_id"]);
    fakes.ok("bot.interrupt", json!({"bot": "a"}));
}

#[test]
fn both_are_tools_that_need_no_question() {
    use herdr_bot_daemon::tools::catalog;
    let listed = catalog::listed(false, false);
    let quiet = json!({"destructiveHint": false, "openWorldHint": false});
    for name in ["say", "attach"] {
        let tool = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name);
        assert_eq!(tool.unwrap()["annotations"], quiet, "{name}");
    }
    let say = catalog::request("say", &json!({"text": "Half way", "bot": "b"}), "a").unwrap();
    assert_eq!(
        (say.op.as_str(), json!(say.params)),
        ("chat.say", json!({"bot": "a", "text": "Half way"}))
    );
    let attach = catalog::request(
        "attach",
        &json!({"path": "out.png", "name": "Chart.png"}),
        "a",
    )
    .unwrap();
    assert_eq!(attach.op, "chat.attach");
    assert_eq!(
        json!(attach.params),
        json!({"bot": "a", "path": "out.png", "name": "Chart.png"})
    );
    let told = catalog::said("attach", &json!({"attachment": {"name": "Chart.png"}}), "a");
    assert!(told.starts_with("Chart.png is in the chat now"), "{told}");

    // A terminal bot runs them from its shell or by MCP: what they do is in
    // the chat, and no line beside it says that a tool was used.
    let rig = Rig::new();
    let address = rig.bot("a", json!({}));
    rig.ok(
        "chat.say",
        json!({"bot": "a", "text": "Half way", "caller": address}),
    );
    let noted = rig.ok("tool.note", json!({"bot": "a", "tool": "say", "args": {"text": "Half way"}, "ok": true, "caller": address}));
    assert_eq!(noted["noted"], false);
    // One that failed is shown as such.
    let noted = rig.ok("tool.note", json!({"bot": "a", "tool": "attach", "args": {"path": "x"}, "ok": false, "output": "not attached", "caller": address}));
    assert_eq!(noted["noted"], true);
    let kinds: Vec<_> = timeline(&rig, "a")
        .iter()
        .map(|entry| entry["kind"].clone())
        .collect();
    assert_eq!(kinds, ["text", "tool"]);

    // A session's claude need not ask for either, and the guide names both.
    let fakes = Fakes::new("claude");
    fakes.ok("bot.create", json!({"id": "a"}));
    fakes.turn("a", "hello", &[]);
    let settings = fakes.read(".state/harness/a.session.json");
    assert!(
        settings.contains("mcp__herdr__say") && settings.contains("mcp__herdr__attach"),
        "{settings}"
    );
    let context = fakes.ok("context.show", json!({"bot": "a"}))["text"].to_string();
    assert!(
        context.contains("- say: send an interim message to this chat while you continue working."),
        "{context}"
    );
    assert!(
        context.contains("- attach: put a file or image you made into this chat."),
        "{context}"
    );
    assert!(
        context.contains("Files and images you produce go into the chat as attachments."),
        "{context}"
    );
    assert_eq!(blobs::size(2048), "2 KB");
}
