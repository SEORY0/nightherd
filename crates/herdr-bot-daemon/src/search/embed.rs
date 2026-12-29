//! Search by meaning: a model on the person's own machine turns a text into
//! a vector, and texts that mean about the same have vectors that point the
//! same way.
//!
//! The model is the person's to set up (`settings set embedder ...`): an
//! Ollama that listens on this machine, or a program of theirs. Never a
//! service elsewhere: what was said in a chat does not leave the machine for
//! a search. Without one, search goes by words alone.
//!
//! The vectors are kept in `<home>/.state/search/vectors.jsonl`, one line
//! each, by the key of what they are of and a hash of its text. They are
//! numbers, not words, but they are made of the words: when a fact is
//! forgotten or a message deleted, its line goes too.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::files::{append_line, write_atomic};
use crate::store::create_private_dir;

/// How long a model gets for one batch of texts.
pub const EMBED_WAIT: Duration = Duration::from_secs(60);
/// And for a query, which somebody waits for.
pub const QUERY_WAIT: Duration = Duration::from_secs(8);
/// How much of a text is given to the model.
pub const MAX_EMBED_CHARS: usize = 1_500;
/// So many vectors are kept at most: the facts, and the newest of what was said.
pub const MAX_VECTORS: usize = 20_000;

/// Turns texts into vectors. May take a while; called off the threads that
/// answer requests, except for the query itself.
pub trait Embedder: Send + Sync {
    /// What tells this model from another: vectors of two models do not compare.
    fn model(&self) -> String;

    /// One vector for each text, in their order.
    fn embed(&self, texts: &[String], wait: Duration) -> io::Result<Vec<Vec<f32>>>;
}

/// What the person set up, in `settings.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Config {
    /// An Ollama on this machine: `{"kind": "ollama", "url": "http://127.0.0.1:11434", "model": "bge-m3"}`.
    Ollama { url: String, model: String },
    /// A program of the person's. It reads `{"model": ..., "input": [texts]}`
    /// on its standard input and prints `{"embeddings": [[numbers]]}`.
    Command {
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Whether an address is this machine's own: `localhost`, or a loopback address.
fn local(url: &str) -> io::Result<reqwest::Url> {
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid(format!("{url:?} is not a URL")))?;
    if !["http", "https"].contains(&parsed.scheme()) {
        return Err(invalid(
            "the embedder's URL begins with http:// or https://",
        ));
    }
    let host = parsed.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let own = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if !own {
        return Err(invalid(format!(
            "the embedder has to run on this machine (localhost or 127.0.0.1), not at {host:?}: what was said in chats is not sent elsewhere for a search"
        )));
    }
    Ok(parsed)
}

impl Config {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Config::Ollama { url, model } => {
                local(url)?;
                if model.trim().is_empty() {
                    return Err(invalid("say which model embeds, such as bge-m3"));
                }
            }
            Config::Command { command, .. } => {
                if command
                    .first()
                    .is_none_or(|program| program.trim().is_empty())
                {
                    return Err(invalid("say which program embeds"));
                }
            }
        }
        Ok(())
    }

    /// The embedder it describes. None for one that cannot be used.
    pub fn embedder(&self) -> io::Result<Box<dyn Embedder>> {
        self.validate()?;
        Ok(match self.clone() {
            Config::Ollama { url, model } => Box::new(Ollama { url, model }),
            Config::Command { command, model } => Box::new(Program { command, model }),
        })
    }
}

/// Where an Ollama listens unless the person said otherwise.
pub const OLLAMA_URL: &str = "http://127.0.0.1:11434";
/// The model to get when there is none: it knows a hundred languages,
/// Korean among them.
pub const SUGGESTED_MODEL: &str = "bge-m3";
/// How long a look at what is installed may take: somebody waits for it.
pub const LOOK_WAIT: Duration = Duration::from_secs(2);

/// What the names of embedding models have in them, as Ollama lists them.
const EMBEDS: [&str; 8] = [
    "embed",
    "bge",
    "e5",
    "minilm",
    "paraphrase",
    "gte-",
    "labse",
    "sentence",
];
/// Those of them that were made for many languages and not for English alone.
const MULTILINGUAL: [&str; 8] = [
    "bge-m3",
    "multilingual",
    "snowflake-arctic-embed2",
    "granite-embedding:278m",
    "embeddinggemma",
    "qwen3-embedding",
    "jina-embeddings-v3",
    "labse",
];

/// Whether a model's name says that it turns texts into vectors.
pub fn embeds(name: &str) -> bool {
    let name = name.to_lowercase();
    EMBEDS.iter().any(|mark| name.contains(mark))
}

/// Whether a model's name is one of those known to understand many
/// languages. A guess by the name: the person may set any model they like.
pub fn multilingual(name: &str) -> bool {
    let name = name.to_lowercase();
    MULTILINGUAL.iter().any(|mark| name.contains(mark))
}

/// A model as the person names it: without the tag that Ollama adds by itself.
pub fn plain(name: &str) -> &str {
    name.strip_suffix(":latest").unwrap_or(name)
}

/// The models an Ollama at `url` has, by their names. An error with
/// `InvalidInput` for an address that is not this machine's, and any other
/// when nothing answers there.
pub fn ollama_models(url: &str, wait: Duration) -> io::Result<Vec<String>> {
    let base = local(url)?;
    let failed = |e: reqwest::Error| io::Error::other(format!("nothing answers at {base}: {e}"));
    // As for the vectors: never through a proxy, and never on to another place.
    let http = reqwest::blocking::Client::builder()
        .timeout(wait)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(failed)?;
    let answer = http
        .get(format!("{}/api/tags", url.trim_end_matches('/')))
        .send()
        .map_err(failed)?;
    if !answer.status().is_success() {
        let status = answer.status();
        return Err(io::Error::other(format!("{base} answered {status}")));
    }
    let answer: Value = serde_json::from_str(&answer.text().map_err(failed)?)
        .map_err(|e| io::Error::other(format!("what {base} answered is no list of models: {e}")))?;
    let models = answer["models"].as_array().cloned().unwrap_or_default();
    let names = models.iter().filter_map(|model| {
        let name = model["name"].as_str().or(model["model"].as_str())?;
        Some(name.to_owned())
    });
    Ok(names.collect())
}

/// The vectors out of what a model answered: `{"embeddings": [[...]]}`, or
/// the lists themselves.
fn vectors(answer: &Value, wanted: usize) -> io::Result<Vec<Vec<f32>>> {
    let odd = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the embedder's answer has no vectors",
        )
    };
    let lists = match answer.get("embeddings") {
        Some(lists) => lists,
        None => answer,
    };
    let lists = lists.as_array().ok_or_else(odd)?;
    let mut all = Vec::with_capacity(lists.len());
    for list in lists {
        let numbers = list.as_array().ok_or_else(odd)?;
        let vector: Option<Vec<f32>> = numbers
            .iter()
            .map(|n| n.as_f64().map(|n| n as f32))
            .collect();
        all.push(vector.filter(|vector| !vector.is_empty()).ok_or_else(odd)?);
    }
    if all.len() != wanted {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the embedder answered with {} vectors for {wanted} texts",
                all.len()
            ),
        ));
    }
    Ok(all)
}

struct Ollama {
    url: String,
    model: String,
}

impl Embedder for Ollama {
    fn model(&self) -> String {
        format!("ollama:{}", self.model)
    }

    fn embed(&self, texts: &[String], wait: Duration) -> io::Result<Vec<Vec<f32>>> {
        let base = local(&self.url)?;
        let failed = |e: reqwest::Error| {
            io::Error::other(format!("the embedder at {base} does not answer: {e}"))
        };
        // Never through a proxy, and never on to another place.
        let http = reqwest::blocking::Client::builder()
            .timeout(wait)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(failed)?;
        let url = format!("{}/api/embed", self.url.trim_end_matches('/'));
        let body = json!({ "model": self.model, "input": texts });
        let answer = http
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .map_err(failed)?;
        if !answer.status().is_success() {
            let status = answer.status();
            return Err(io::Error::other(format!(
                "the embedder at {base} answered {status}"
            )));
        }
        let answer = answer.text().map_err(failed)?;
        let answer: Value = serde_json::from_str(&answer).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the embedder's answer cannot be read: {e}"),
            )
        })?;
        vectors(&answer, texts.len())
    }
}

struct Program {
    command: Vec<String>,
    model: Option<String>,
}

impl Embedder for Program {
    fn model(&self) -> String {
        let named = self.model.clone();
        format!(
            "command:{}",
            named.unwrap_or_else(|| self.command.join(" "))
        )
    }

    fn embed(&self, texts: &[String], wait: Duration) -> io::Result<Vec<Vec<f32>>> {
        let mut command = crate::harness::child::command(&self.command, None)?;
        // Nobody's bot, and nothing of a session's.
        command.env_remove(crate::service::SESSION_VARIABLE);
        command.env_remove(crate::ipc::ENDPOINT_VARIABLE);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // A group of its own, so that all of it ends when it takes too long.
            command.process_group(0);
        }
        let input = format!("{}\n", json!({ "model": self.model, "input": texts }));
        let output = crate::process::run_fed(&mut command, input.as_bytes(), wait)?;
        if !output.success {
            return Err(io::Error::other(format!(
                "{} ended with an error",
                self.command[0]
            )));
        }
        let answer: Value = serde_json::from_str(output.stdout.trim()).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the embedder's answer cannot be read: {e}"),
            )
        })?;
        vectors(&answer, texts.len())
    }
}

/// The start of a text, as much as a model is given.
pub fn clipped(text: &str) -> String {
    text.chars().take(MAX_EMBED_CHARS).collect()
}

/// A vector of length one, in steps of 1/127: enough to compare by, and a
/// tenth of the size.
fn small(vector: &[f32]) -> Vec<i8> {
    let length = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
    if length == 0.0 || !length.is_finite() {
        return vec![0; vector.len()];
    }
    vector
        .iter()
        .map(|x| (x / length * 127.0).round().clamp(-127.0, 127.0) as i8)
        .collect()
}

/// How alike two such vectors are: 1 for the same direction, 0 for nothing in common.
pub fn alike(a: &[i8], b: &[i8]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let dot: i32 = a
        .iter()
        .zip(b)
        .map(|(a, b)| i32::from(*a) * i32::from(*b))
        .sum();
    let length =
        |v: &[i8]| (v.iter().map(|x| i32::from(*x) * i32::from(*x)).sum::<i32>() as f32).sqrt();
    let lengths = length(a) * length(b);
    if lengths == 0.0 {
        0.0
    } else {
        dot as f32 / lengths
    }
}

/// A query's vector, to compare with those that are kept.
pub fn of_query(vector: &[f32]) -> Vec<i8> {
    small(vector)
}

fn hex(vector: &[i8]) -> String {
    vector.iter().map(|x| format!("{:02x}", *x as u8)).collect()
}

fn unhex(text: &str) -> Option<Vec<i8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).map(|x| x as i8));
    bytes.collect::<Result<_, _>>().ok()
}

#[derive(Serialize, Deserialize)]
struct Line {
    key: String,
    hash: u64,
    model: String,
    v: String,
}

/// The vectors that are kept, by the key of what each is of.
pub struct Vectors {
    path: PathBuf,
    /// The model they are of. Read with the file the first time.
    model: Option<String>,
    known: HashMap<String, (u64, Vec<i8>)>,
}

impl Vectors {
    pub fn at(dir: PathBuf) -> Self {
        Self {
            path: dir.join("vectors.jsonl"),
            model: None,
            known: HashMap::new(),
        }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn len(&self) -> usize {
        self.known.len()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    /// Reads the file for `model`. Vectors of another model are of no use:
    /// they are dropped, and the file with them.
    pub fn open(&mut self, model: &str) {
        if self.model.as_deref() == Some(model) {
            return;
        }
        self.known.clear();
        self.model = Some(model.to_owned());
        let text = fs::read_to_string(&self.path).unwrap_or_default();
        let mut stale = false;
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let read = serde_json::from_str::<Line>(line).ok();
            let vector = read
                .as_ref()
                .filter(|line| line.model == model)
                .and_then(|line| unhex(&line.v));
            match (read, vector) {
                (Some(line), Some(vector)) => {
                    drop(self.known.insert(line.key, (line.hash, vector)))
                }
                _ => stale = true,
            }
        }
        if stale {
            self.rewrite();
        }
    }

    /// The vector of a text, if the one that is kept is of that state of it.
    pub fn get(&self, key: &str, hash: u64) -> Option<&[i8]> {
        let (known, vector) = self.known.get(key)?;
        (*known == hash).then_some(vector.as_slice())
    }

    pub fn has(&self, key: &str, hash: u64) -> bool {
        self.get(key, hash).is_some()
    }

    /// Keeps a vector, in memory and as a line at the end of the file.
    pub fn put(&mut self, key: &str, hash: u64, vector: &[f32]) {
        let Some(model) = self.model.clone() else {
            return;
        };
        let vector = small(vector);
        let line = Line {
            key: key.to_owned(),
            hash,
            model,
            v: hex(&vector),
        };
        let again = self.known.insert(key.to_owned(), (hash, vector)).is_some();
        if again {
            // The older line of it must not be read after this one is gone.
            return self.rewrite();
        }
        let written = self
            .path
            .parent()
            .map_or(Ok(()), create_private_dir)
            .and_then(|()| Ok(serde_json::to_vec(&line)?))
            .and_then(|line| append_line(&self.path, &line));
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot keep a vector for the search: {e}");
        }
    }

    /// Drops every vector that `keep` does not want, also from the file.
    /// Returns how many went.
    pub fn retain(&mut self, keep: impl Fn(&str, u64) -> bool) -> usize {
        let before = self.known.len();
        self.known.retain(|key, (hash, _)| keep(key, *hash));
        let gone = before - self.known.len();
        if gone > 0 {
            self.rewrite();
        }
        gone
    }

    /// Drops every vector that is not `length` long, also from the file: a
    /// model that changed under the same name made them, and they compare
    /// with nothing it makes now. Returns how many went.
    pub fn fit(&mut self, length: usize) -> usize {
        let before = self.known.len();
        self.known.retain(|_, (_, vector)| vector.len() == length);
        let gone = before - self.known.len();
        if gone > 0 {
            self.rewrite();
        }
        gone
    }

    /// Takes out the vectors of what is gone, whatever model they are of:
    /// for when no model is set up any more.
    pub fn scrub(dir: &std::path::Path, keep: impl Fn(&str, u64) -> bool) {
        let path = dir.join("vectors.jsonl");
        let Ok(text) = fs::read_to_string(&path) else {
            return;
        };
        let mut kept = String::new();
        let mut gone = false;
        for line in text.lines() {
            match serde_json::from_str::<Line>(line) {
                Ok(read) if keep(&read.key, read.hash) => {
                    kept.push_str(line);
                    kept.push('\n');
                }
                _ => gone = true,
            }
        }
        if !gone {
            return;
        }
        let written = match kept.is_empty() {
            true => fs::remove_file(&path),
            false => write_atomic(&path, kept.as_bytes()),
        };
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot take vectors out of the search: {e}");
        }
    }

    /// The file anew, with only what is known now.
    fn rewrite(&self) {
        let model = self.model.clone().unwrap_or_default();
        let written = if self.known.is_empty() {
            match fs::remove_file(&self.path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            let mut text = String::new();
            for (key, (hash, vector)) in &self.known {
                let line = Line {
                    key: key.clone(),
                    hash: *hash,
                    model: model.clone(),
                    v: hex(vector),
                };
                text.push_str(&serde_json::to_string(&line).unwrap_or_default());
                text.push('\n');
            }
            self.path
                .parent()
                .map_or(Ok(()), create_private_dir)
                .and_then(|()| write_atomic(&self.path, text.as_bytes()))
        };
        if let Err(e) = written {
            eprintln!("nightherd-botd: cannot write the vectors of the search: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_model_on_this_machine_is_taken() {
        let ollama = |url: &str| Config::Ollama {
            url: url.into(),
            model: "bge-m3".into(),
        };
        for url in [
            "http://127.0.0.1:11434",
            "http://localhost:11434/",
            "http://[::1]:11434",
        ] {
            ollama(url).validate().unwrap();
        }
        for url in [
            "https://api.example.com",
            "http://192.168.0.7:11434",
            "http://localhost.example.com",
            "http://127.0.0.1.example.com",
            "ftp://127.0.0.1",
            "nonsense",
        ] {
            assert!(ollama(url).validate().is_err(), "{url}");
        }
        let nothing = Config::Command {
            command: Vec::new(),
            model: None,
        };
        assert!(nothing.validate().is_err());
        let read: Config =
            serde_json::from_value(json!({"kind": "command", "command": ["embed"]})).unwrap();
        assert_eq!(read.embedder().unwrap().model(), "command:embed");
    }

    #[test]
    fn models_for_many_languages_are_told_by_their_names() {
        for name in [
            "bge-m3:latest",
            "snowflake-arctic-embed2:568m",
            "granite-embedding:278m",
            "paraphrase-multilingual:latest",
            "jeffh/intfloat-multilingual-e5-large:f16",
        ] {
            assert!(embeds(name) && multilingual(name), "{name}");
        }
        for name in [
            "nomic-embed-text:latest",
            "mxbai-embed-large",
            "all-minilm:l6-v2",
            "granite-embedding:30m",
        ] {
            assert!(embeds(name) && !multilingual(name), "{name}");
        }
        assert!(!embeds("llama3.2:latest") && !embeds("qwen3:8b"));
        assert_eq!(
            (plain("bge-m3:latest"), plain("bge-m3:567m")),
            ("bge-m3", "bge-m3:567m")
        );
        // Only this machine is asked what it has.
        let far = ollama_models("http://example.com:11434", LOOK_WAIT).unwrap_err();
        assert_eq!(far.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn vectors_are_kept_by_key_and_state_and_gone_when_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("search");
        let mut kept = Vectors::at(dir.clone());
        kept.open("m1");
        kept.put("fact:f-1", 7, &[1.0, 0.0, 0.0]);
        kept.put("fact:f-2", 8, &[0.0, 2.0, 0.0]);
        assert!(kept.has("fact:f-1", 7) && !kept.has("fact:f-1", 9));
        let same = alike(
            kept.get("fact:f-1", 7).unwrap(),
            &of_query(&[3.0, 0.0, 0.0]),
        );
        let other = alike(
            kept.get("fact:f-2", 8).unwrap(),
            &of_query(&[3.0, 0.0, 0.0]),
        );
        assert!(same > 0.99 && other.abs() < 0.01, "{same} {other}");
        // Read again by the same model, and by no other.
        let mut again = Vectors::at(dir.clone());
        again.open("m1");
        assert_eq!(again.len(), 2);
        assert_eq!(again.retain(|key, _| key != "fact:f-1"), 1);
        let text = fs::read_to_string(again.path()).unwrap();
        assert!(!text.contains("f-1") && text.contains("f-2"), "{text}");
        Vectors::scrub(&dir, |_, _| false);
        assert!(!again.path().exists());
        again.put("fact:f-3", 1, &[1.0]);
        let mut other = Vectors::at(dir);
        other.open("m2");
        assert!(other.is_empty() && !other.path().exists());
        assert!(vectors(&json!({"embeddings": [[1, 2]]}), 1).is_ok());
        assert!(vectors(&json!([[0.5]]), 1).is_ok());
        assert!(vectors(&json!({"embeddings": [[1]]}), 2).is_err());
        assert!(vectors(&json!({"embeddings": [["x"]]}), 1).is_err());
    }
}
