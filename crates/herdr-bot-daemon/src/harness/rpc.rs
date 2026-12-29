//! JSON-RPC 2.0 in lines, in both directions, as codex and ACP agents speak it.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::mpsc::channel;
use std::time::Duration;

use super::HarnessError;
use super::child::Outbox;

pub const METHOD_NOT_FOUND: i64 = -32601;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
}

type Answer = Result<Value, RpcError>;
type Then = Box<dyn FnOnce(Answer) + Send>;

pub struct Rpc {
    pub out: Outbox,
    waiting: Mutex<Waiting>,
}

#[derive(Default)]
struct Waiting {
    last: i64,
    /// Why nothing is answered any more: the other side has ended.
    closed: Option<String>,
    calls: HashMap<i64, Then>,
}

/// What the other side sends of its own accord.
pub enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
}

impl Rpc {
    pub fn new(out: Outbox) -> Self {
        Self {
            out,
            waiting: Mutex::default(),
        }
    }

    /// Sends a request. `then` gets the answer in its place among the other messages.
    pub fn request(&self, method: &str, params: Value, then: impl FnOnce(Answer) + Send + 'static) {
        let mut waiting = self.waiting.lock().unwrap();
        if let Some(why) = &waiting.closed {
            let error = ended(why);
            drop(waiting);
            return then(Err(error));
        }
        waiting.last += 1;
        let id = waiting.last;
        waiting.calls.insert(id, Box::new(then));
        self.out
            .send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
    }

    /// Sends a request and waits for the answer. Not for the thread that reads them.
    pub fn call(&self, method: &str, params: Value, timeout: Duration) -> Answer {
        let (sender, receiver) = channel();
        self.request(method, params, move |answer| {
            let _ = sender.send(answer);
        });
        receiver.recv_timeout(timeout).unwrap_or_else(|_| {
            Err(RpcError {
                code: 0,
                message: format!("no answer to {method}"),
            })
        })
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.out
            .send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    pub fn answer(&self, id: &Value, result: Value) {
        self.out
            .send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    /// So that the other side does not wait for something nobody here does.
    pub fn refuse(&self, id: &Value, method: &str) {
        let error =
            json!({ "code": METHOD_NOT_FOUND, "message": format!("{method} is not supported") });
        self.out
            .send(&json!({ "jsonrpc": "2.0", "id": id, "error": error }));
    }

    /// Takes a message in. Answers go to who asked, the rest comes back.
    pub fn receive(&self, mut message: Value) -> Option<Incoming> {
        let id = message.get_mut("id").map(Value::take);
        let params = message
            .get_mut("params")
            .map(Value::take)
            .unwrap_or_default();
        let method = message["method"].as_str().map(str::to_owned);
        match (id, method) {
            (Some(id), Some(method)) => Some(Incoming::Request { id, method, params }),
            (None, Some(method)) => Some(Incoming::Notification { method, params }),
            (Some(id), None) => {
                let then = self.waiting.lock().unwrap().calls.remove(&id.as_i64()?)?;
                then(match message.get("error").filter(|e| !e.is_null()) {
                    Some(error) => Err(RpcError {
                        code: error["code"].as_i64().unwrap_or_default(),
                        message: described(error),
                    }),
                    None => Ok(message["result"].take()),
                });
                None
            }
            (None, None) => None,
        }
    }

    /// Nothing comes any more: fails what still waits.
    pub fn closed(&self, why: &str) {
        let calls = {
            let mut waiting = self.waiting.lock().unwrap();
            waiting.closed = Some(why.into());
            std::mem::take(&mut waiting.calls)
        };
        for then in calls.into_values() {
            then(Err(ended(why)));
        }
    }
}

fn ended(why: &str) -> RpcError {
    RpcError {
        code: 0,
        message: why.into(),
    }
}

/// An error's message, with the details some put beside it.
fn described(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("unknown error");
    let details = &error["data"];
    let details = details.as_str().or_else(|| details["details"].as_str());
    match details.filter(|details| !message.contains(details)) {
        Some(details) => format!("{message}: {details}"),
        None => message.to_owned(),
    }
}

/// An id as the key of a request for a decision.
pub fn key(id: &Value) -> String {
    match id {
        Value::String(id) => id.clone(),
        id => id.to_string(),
    }
}

impl From<RpcError> for HarnessError {
    fn from(error: RpcError) -> Self {
        HarnessError::Start(error.message)
    }
}
