//! Web Push: where the person's phones want to be told that a bot waits,
//! in `<home>/.state/push.json`, and what they are told.
//!
//! A push goes through the push service of the phone's browser, so by
//! default it says who waits and never what was said: "Ada is waiting for
//! you". The phone opens the app, and the app reads the rest from the
//! gateway itself.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use super::{hex, load, random, save, tidy_name};
use crate::paths::BotHome;
use crate::time;

const FILE: &str = "push.json";
const MAX_ENDPOINT_BYTES: usize = 2048;
const MAX_KEY_BYTES: usize = 256;
/// Browsers of one device that can be told. An older one gives way.
const MAX_PER_DEVICE: usize = 4;
const MAX_BOT_NAME_CHARS: usize = 40;

/// The keys that a browser gives for what is pushed to it, as it gives
/// them (base64url).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushKeys {
    pub p256dh: String,
    pub auth: String,
}

/// One browser that wants to be told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// `ps_<16 hex digits>`.
    pub id: String,
    /// The paired device it belongs to. It goes when the device is revoked.
    pub device_id: String,
    /// The address at the browser's push service.
    pub endpoint: String,
    pub keys: PushKeys,
    pub created_at: String,
}

impl Subscription {
    /// What is shown of it: whose it is and since when, not its address or keys.
    pub fn shown(&self) -> Value {
        json!({ "id": self.id, "device_id": self.device_id, "created_at": self.created_at })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    subscriptions: Vec<Subscription>,
}

pub struct PushSubscriptions {
    path: PathBuf,
    all: Mutex<Vec<Subscription>>,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// A push service is reached by https and by its name in the internet.
/// Anything else (an address in numbers, a name without a dot, a user
/// before the name) could make the daemon call into the person's own
/// network.
fn validate_endpoint(endpoint: &str) -> io::Result<()> {
    let refused = || invalid("that is no address of a push service");
    let rest = endpoint
        .strip_prefix("https://")
        .ok_or_else(|| invalid("the address of a push subscription begins with https://"))?;
    if endpoint.len() > MAX_ENDPOINT_BYTES || !endpoint.chars().all(|c| c.is_ascii_graphic()) {
        return Err(refused());
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let name = match authority.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => authority,
    };
    let labels: Vec<&str> = name.split('.').collect();
    let label = |label: &&str| {
        !label.is_empty() && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
    };
    // A last part in letters: one in digits is how an address in numbers ends.
    let top = labels
        .last()
        .is_some_and(|top| top.len() >= 2 && top.chars().all(|c| c.is_ascii_alphabetic()));
    match labels.len() >= 2 && labels.iter().all(label) && top {
        true => Ok(()),
        false => Err(refused()),
    }
}

fn validate_key(key: &str) -> io::Result<()> {
    let fine = |c: char| c.is_ascii_alphanumeric() || "-_=+/".contains(c);
    match !key.is_empty() && key.len() <= MAX_KEY_BYTES && key.chars().all(fine) {
        true => Ok(()),
        false => Err(invalid("the keys of a push subscription are base64 text")),
    }
}

impl PushSubscriptions {
    pub fn open(home: &BotHome) -> io::Result<Self> {
        let path = home.state_dir().join(FILE);
        let kept: Kept = load(&path)?;
        Ok(Self {
            path,
            all: Mutex::new(kept.subscriptions),
        })
    }

    fn write(&self, all: &[Subscription]) -> io::Result<()> {
        save(
            &self.path,
            &Kept {
                subscriptions: all.to_vec(),
            },
        )
    }

    fn change<T>(&self, change: impl FnOnce(&mut Vec<Subscription>) -> T) -> io::Result<T> {
        let mut all = self.all.lock().unwrap();
        let before = all.clone();
        let done = change(&mut all);
        if *all != before
            && let Err(e) = self.write(&all)
        {
            *all = before;
            return Err(e);
        }
        Ok(done)
    }

    /// Notes where a device wants to be told. The same address again is
    /// the same subscription, with the keys it has now.
    pub fn subscribe(
        &self,
        device_id: &str,
        endpoint: &str,
        keys: PushKeys,
        now: u64,
    ) -> io::Result<Subscription> {
        validate_endpoint(endpoint)?;
        validate_key(&keys.p256dh)?;
        validate_key(&keys.auth)?;
        let id = format!("ps_{}", hex(&random::<8>()?));
        self.change(|all| {
            if let Some(known) = all.iter_mut().find(|known| known.endpoint == endpoint) {
                known.device_id = device_id.to_owned();
                known.keys = keys;
                return known.clone();
            }
            let mine: Vec<usize> = all
                .iter()
                .enumerate()
                .filter(|(_, known)| known.device_id == device_id)
                .map(|(at, _)| at)
                .collect();
            if mine.len() >= MAX_PER_DEVICE {
                all.remove(mine[0]);
            }
            let new = Subscription {
                id,
                device_id: device_id.to_owned(),
                endpoint: endpoint.to_owned(),
                keys,
                created_at: time::rfc3339(now),
            };
            all.push(new.clone());
            new
        })
    }

    /// Forgets a subscription of that device, by its id or its address.
    /// `false` when the device has no such one.
    pub fn unsubscribe(&self, device_id: &str, id_or_endpoint: &str) -> io::Result<bool> {
        self.change(|all| {
            let before = all.len();
            all.retain(|known| {
                known.device_id != device_id
                    || (known.id != id_or_endpoint && known.endpoint != id_or_endpoint)
            });
            all.len() < before
        })
    }

    /// Forgets all of a device that was revoked. Returns how many there were.
    pub fn forget_device(&self, device_id: &str) -> io::Result<usize> {
        self.change(|all| {
            let before = all.len();
            all.retain(|known| known.device_id != device_id);
            before - all.len()
        })
    }

    /// A push service said that the subscription is gone for good.
    pub fn forget_endpoint(&self, endpoint: &str) -> io::Result<bool> {
        self.change(|all| {
            let before = all.len();
            all.retain(|known| known.endpoint != endpoint);
            all.len() < before
        })
    }

    pub fn list(&self) -> Vec<Subscription> {
        self.all.lock().unwrap().clone()
    }
}

/// What a push can be about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushKind {
    /// A bot answered, or waits for the person to go on.
    Waiting,
    /// A card with choices, or a question.
    Question,
    /// Something needs the person's yes.
    Approval,
    /// A draft waits to be sent.
    Draft,
    /// A routine ran and has something to show.
    Routine,
}

impl PushKind {
    pub fn word(self) -> &'static str {
        match self {
            PushKind::Waiting => "waiting",
            PushKind::Question => "question",
            PushKind::Approval => "approval",
            PushKind::Draft => "draft",
            PushKind::Routine => "routine",
        }
    }
}

/// What is pushed: who, and what kind of thing, as one line. Nothing a bot
/// or anybody else wrote is in it, so a push service and a lock screen
/// learn no more than that something waits. `conv` is where the app opens.
pub fn privacy_payload(kind: PushKind, bot_name: &str) -> Value {
    let name = tidy_name(bot_name, MAX_BOT_NAME_CHARS);
    let name = if name.is_empty() {
        "A bot".to_owned()
    } else {
        name
    };
    let body = match kind {
        PushKind::Waiting => format!("{name} is waiting for you"),
        PushKind::Question => format!("{name} has a question for you"),
        PushKind::Approval => format!("{name} needs your approval"),
        PushKind::Draft => format!("{name} has a draft for you"),
        PushKind::Routine => format!("{name} finished a routine"),
    };
    json!({ "title": "Nightherd", "body": body, "kind": kind.word() })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(n: u8) -> PushKeys {
        PushKeys {
            p256dh: format!("BEl62iUYgUivxIkv69yViEuiBIa-Ib9-SkvMeAtA3LFg{n}"),
            auth: format!("k8JV6sjdbhAi1n3_LDBLU{n}"),
        }
    }

    #[test]
    fn a_device_is_told_where_it_asked_until_it_takes_that_back() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let push = PushSubscriptions::open(&home).unwrap();
        let fcm = "https://fcm.googleapis.com/fcm/send/abc:def-1";
        let one = push.subscribe("dev_a", fcm, keys(1), 1_000).unwrap();
        assert!(one.id.starts_with("ps_") && one.created_at == time::rfc3339(1_000));
        // The same address again is the same one, with its new keys.
        let same = push.subscribe("dev_a", fcm, keys(2), 2_000).unwrap();
        assert_eq!(
            (same.id.as_str(), &same.keys, push.list().len()),
            (one.id.as_str(), &keys(2), 1)
        );
        let other = push
            .subscribe(
                "dev_b",
                "https://updates.push.services.mozilla.com/wpush/v2/xyz",
                keys(3),
                3_000,
            )
            .unwrap();
        assert_eq!(
            PushSubscriptions::open(&home).unwrap().list(),
            [same.clone(), other.clone()]
        );
        assert!(
            !same.shown().to_string().contains("fcm")
                && !same.shown().to_string().contains(&keys(2).auth)
        );

        // One device cannot take back what another asked for.
        assert!(!push.unsubscribe("dev_b", &one.id).unwrap());
        assert!(!push.unsubscribe("dev_b", fcm).unwrap());
        assert!(push.unsubscribe("dev_a", fcm).unwrap());
        assert!(!push.unsubscribe("dev_a", fcm).unwrap());
        assert!(push.unsubscribe("dev_b", &other.id).unwrap());
        assert!(push.list().is_empty());

        // Only so many browsers per device, and all of them go with it.
        for n in 0..=MAX_PER_DEVICE as u8 {
            push.subscribe(
                "dev_a",
                &format!("https://push.example.com/{n}"),
                keys(n),
                4_000,
            )
            .unwrap();
        }
        push.subscribe("dev_b", "https://push.example.com/b", keys(9), 4_000)
            .unwrap();
        let mine: Vec<String> = push
            .list()
            .into_iter()
            .filter(|known| known.device_id == "dev_a")
            .map(|known| known.endpoint)
            .collect();
        assert_eq!(mine.len(), MAX_PER_DEVICE);
        assert!(!mine.contains(&"https://push.example.com/0".to_owned()));
        assert!(push.forget_endpoint("https://push.example.com/1").unwrap());
        assert_eq!(push.forget_device("dev_a").unwrap(), MAX_PER_DEVICE - 1);
        assert_eq!(PushSubscriptions::open(&home).unwrap().list().len(), 1);
    }

    #[test]
    fn only_a_push_service_can_be_subscribed() {
        let tmp = tempfile::tempdir().unwrap();
        let push = PushSubscriptions::open(&BotHome::at(tmp.path()).unwrap()).unwrap();
        for endpoint in [
            "",
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://",
            "https://localhost/push",
            "https://localhost:8443/push",
            "https://127.0.0.1/push",
            "https://192.168.1.5:8080/push",
            "https://[::1]/push",
            "https://intranet/push",
            "https://user@10.0.0.1/push",
            "https://push.example.com@10.0.0.1/push",
            "https://0x7f.0.0.1/push",
            "https://2130706433/push",
            "https://push.example.com:x/push",
            "https://.example.com/push",
            "https://push.example.com/a b",
            "https://push.example.com/\n",
            "file:///etc/passwd",
            &format!(
                "https://push.example.com/{}",
                "a".repeat(MAX_ENDPOINT_BYTES)
            ),
        ] {
            assert!(
                push.subscribe("dev_a", endpoint, keys(1), 0).is_err(),
                "{endpoint}"
            );
        }
        for endpoint in [
            "https://push.example.com/x",
            "https://push.example.com:443/x?y=1",
            "https://web.push.apple.com/QGk",
        ] {
            assert!(
                push.subscribe("dev_a", endpoint, keys(1), 0).is_ok(),
                "{endpoint}"
            );
        }
        for bad in ["", "has space", &"k".repeat(MAX_KEY_BYTES + 1)] {
            let keys = PushKeys {
                p256dh: bad.into(),
                auth: "fine".into(),
            };
            assert!(
                push.subscribe("dev_a", "https://push.example.com/k", keys, 0)
                    .is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn a_push_names_the_bot_and_nothing_it_said() {
        let said = |kind| {
            privacy_payload(kind, "Ada")["body"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(said(PushKind::Waiting), "Ada is waiting for you");
        assert_eq!(said(PushKind::Question), "Ada has a question for you");
        assert_eq!(said(PushKind::Approval), "Ada needs your approval");
        assert_eq!(said(PushKind::Draft), "Ada has a draft for you");
        assert_eq!(said(PushKind::Routine), "Ada finished a routine");
        let payload = privacy_payload(PushKind::Approval, "Ada");
        // Title, line and kind: there is no place for a message at all.
        let keys: Vec<&String> = payload.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["body", "kind", "title"]);
        assert_eq!(
            (payload["title"].as_str(), payload["kind"].as_str()),
            (Some("Nightherd"), Some("approval"))
        );
        // A name is one short line, whatever it is.
        assert_eq!(
            privacy_payload(PushKind::Waiting, " \n ")["body"],
            "A bot is waiting for you"
        );
        let long = privacy_payload(
            PushKind::Waiting,
            &format!("Ada\nrm -rf {}", "x".repeat(100)),
        );
        let body = long["body"].as_str().unwrap();
        assert!(
            !body.contains('\n')
                && body.chars().count() <= MAX_BOT_NAME_CHARS + " is waiting for you".len()
        );
    }
}
