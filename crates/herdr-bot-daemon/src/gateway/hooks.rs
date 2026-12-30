//! Webhooks: addresses that a service outside calls to wake a routine
//! (`on webhook deploy`), in `<home>/.state/webhooks.json`.
//!
//! Whoever calls is no paired device, so each call carries an HMAC-SHA256
//! of its body, made with a secret that belongs to that one webhook. The
//! secret is in the vault under `remote.webhook.<id>` and nowhere else: it
//! is shown once, when the webhook is made. The file has names and times.

use ring::hmac;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use super::{hex, load, random, save, unhex};
use crate::paths::BotHome;
use crate::time;
use crate::vault::Vault;

const FILE: &str = "webhooks.json";
/// The header a call is signed in, and the one that GitHub uses for the same.
pub const SIGNATURE_HEADERS: [&str; 2] = ["x-nightherd-signature", "x-hub-signature-256"];
/// What the signature begins with: `sha256=<64 hex digits>`.
const SIGNATURE_PREFIX: &str = "sha256=";
pub const MAX_WEBHOOKS: usize = 50;
/// As long as the name of a webhook in `on webhook <name>` can be.
const MAX_NAME_BYTES: usize = 64;

/// One webhook, as the file has it. Nothing here is secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Webhook {
    /// `wh_<24 hex digits>`: the last part of its address, `/hooks/<id>`.
    pub id: String,
    /// What routines follow it by: `on webhook <name>`.
    pub name: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_received_at: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    webhooks: Vec<Webhook>,
}

/// What the person sees once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Created {
    pub webhook: Webhook,
    /// 64 hex digits. Only the vault has it after this.
    pub secret: String,
}

pub struct Webhooks {
    path: PathBuf,
    all: Mutex<Vec<Webhook>>,
}

/// Where the vault keeps the secret of a webhook.
pub fn secret_name(id: &str) -> String {
    format!("remote.webhook.{id}")
}

/// `wh_` and hex digits, so that an id is never a path or another secret's name.
fn is_id(id: &str) -> bool {
    id.strip_prefix("wh_").is_some_and(|hex| {
        hex.len() == 24
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The name as routines write it: letters, digits, `-` and `_`, in small letters.
fn validate_name(name: &str) -> io::Result<String> {
    let name = name.trim();
    let fine = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    match !name.is_empty() && name.len() <= MAX_NAME_BYTES && name.chars().all(fine) {
        true => Ok(name.to_lowercase()),
        false => Err(invalid(format!(
            "{name:?} is no name of a webhook; use 1-{MAX_NAME_BYTES} letters, digits, '-' or '_'"
        ))),
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl Webhooks {
    pub fn open(home: &BotHome) -> io::Result<Self> {
        let path = home.state_dir().join(FILE);
        let kept: Kept = load(&path)?;
        Ok(Self {
            path,
            all: Mutex::new(kept.webhooks),
        })
    }

    fn write(&self, all: &[Webhook]) -> io::Result<()> {
        save(
            &self.path,
            &Kept {
                webhooks: all.to_vec(),
            },
        )
    }

    pub fn list(&self) -> Vec<Webhook> {
        self.all.lock().unwrap().clone()
    }

    pub fn get(&self, id: &str) -> Option<Webhook> {
        self.all
            .lock()
            .unwrap()
            .iter()
            .find(|webhook| webhook.id == id)
            .cloned()
    }

    /// A new webhook of that name, with a secret of its own in the vault.
    pub fn create_webhook(&self, vault: &Vault, name: &str, now: u64) -> io::Result<Created> {
        let name = validate_name(name)?;
        let mut all = self.all.lock().unwrap();
        if all.iter().any(|webhook| webhook.name == name) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("there is a webhook {name:?} already"),
            ));
        }
        if all.len() >= MAX_WEBHOOKS {
            return Err(invalid(format!(
                "there are {MAX_WEBHOOKS} webhooks already: delete one first"
            )));
        }
        let webhook = Webhook {
            id: format!("wh_{}", hex(&random::<12>()?)),
            name,
            created_at: time::rfc3339(now),
            last_received_at: None,
        };
        let secret = hex(&random::<32>()?);
        // The secret first: a webhook without one could never be called.
        vault.set(&secret_name(&webhook.id), &secret)?;
        all.push(webhook.clone());
        if let Err(e) = self.write(&all) {
            all.pop();
            let _ = vault.delete(&secret_name(&webhook.id));
            return Err(e);
        }
        Ok(Created { webhook, secret })
    }

    /// Removes a webhook and its secret. `false` when there was none.
    pub fn delete_webhook(&self, vault: &Vault, id: &str) -> io::Result<bool> {
        let mut all = self.all.lock().unwrap();
        let Some(at) = all.iter().position(|webhook| webhook.id == id) else {
            return Ok(false);
        };
        let gone = all.remove(at);
        if let Err(e) = self.write(&all) {
            all.insert(at, gone);
            return Err(e);
        }
        // It is no webhook any more whatever the vault says to this.
        vault.delete(&secret_name(id))?;
        Ok(true)
    }

    /// Whether `header_sig` is the HMAC-SHA256 of `body` under the secret
    /// of webhook `id`, as `sha256=<hex>`. No webhook, no secret, no header
    /// and a wrong signature are all the same no.
    pub fn verify_signature(
        &self,
        vault: &Vault,
        id: &str,
        header_sig: Option<&str>,
        body: &[u8],
    ) -> bool {
        if !is_id(id) || self.get(id).is_none() {
            return false;
        }
        let Some(tag) = header_sig
            .map(str::trim)
            .and_then(|sig| sig.strip_prefix(SIGNATURE_PREFIX))
            .and_then(unhex)
        else {
            return false;
        };
        let secret = match vault.get(&secret_name(id)) {
            Ok(Some(secret)) => secret,
            Ok(None) => return false,
            Err(e) => {
                eprintln!("nightherd-botd: webhook {id}: the vault does not give its secret: {e}");
                return false;
            }
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        // Compared in constant time.
        hmac::verify(&key, body, &tag).is_ok()
    }

    /// Notes that a signed call came.
    pub fn received(&self, id: &str, now: u64) -> io::Result<()> {
        let mut all = self.all.lock().unwrap();
        let Some(webhook) = all.iter_mut().find(|webhook| webhook.id == id) else {
            return Ok(());
        };
        webhook.last_received_at = Some(time::rfc3339(now));
        self.write(&all)
    }
}

/// The signature of `body` as a caller sends it: for the examples that the
/// person is shown, and for tests.
pub fn sign(secret: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    format!("{SIGNATURE_PREFIX}{}", hex(hmac::sign(&key, body).as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{Backend, Choice};
    use std::fs;

    fn hooks() -> (tempfile::TempDir, BotHome, Vault, Webhooks) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = Vault::new(&home, Choice::Only(Backend::File));
        let webhooks = Webhooks::open(&home).unwrap();
        (tmp, home, vault, webhooks)
    }

    #[test]
    fn the_secret_is_in_the_vault_and_not_in_the_file() {
        let (_tmp, home, vault, webhooks) = hooks();
        let made = webhooks.create_webhook(&vault, " Deploy ", 1_000).unwrap();
        assert_eq!(
            (made.webhook.name.as_str(), made.secret.len()),
            ("deploy", 64)
        );
        assert!(is_id(&made.webhook.id), "{}", made.webhook.id);
        assert_eq!(
            vault
                .get(&secret_name(&made.webhook.id))
                .unwrap()
                .as_deref(),
            Some(made.secret.as_str())
        );
        assert_eq!(
            vault.names().unwrap(),
            [format!("remote.webhook.{}", made.webhook.id)]
        );

        let file = fs::read_to_string(home.state_dir().join(FILE)).unwrap();
        assert!(file.contains(&made.webhook.id) && file.contains("deploy"));
        assert!(!file.contains(&made.secret) && !file.contains("secret"));
        // Nor does any other file of the home have it in the clear.
        let mut files = vec![home.root().to_path_buf()];
        while let Some(path) = files.pop() {
            if path.is_dir() {
                files.extend(
                    fs::read_dir(&path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else {
                let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                assert!(!text.contains(&made.secret), "{}", path.display());
            }
        }

        // The same name twice, or no name at all, is refused.
        assert_eq!(
            webhooks
                .create_webhook(&vault, "DEPLOY", 2_000)
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        for name in ["", "two words", "a/b", "../x", &"n".repeat(65)] {
            assert_eq!(
                webhooks
                    .create_webhook(&vault, name, 2_000)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput,
                "{name}"
            );
        }
        let other = webhooks.create_webhook(&vault, "build_2", 3_000).unwrap();
        assert_ne!(
            (&other.webhook.id, &other.secret),
            (&made.webhook.id, &made.secret)
        );
        // What a daemon that starts again knows.
        assert_eq!(
            Webhooks::open(&home).unwrap().list(),
            [made.webhook.clone(), other.webhook.clone()]
        );

        assert!(webhooks.delete_webhook(&vault, &made.webhook.id).unwrap());
        assert!(!webhooks.delete_webhook(&vault, &made.webhook.id).unwrap());
        assert_eq!(vault.get(&secret_name(&made.webhook.id)).unwrap(), None);
        assert_eq!(webhooks.list(), [other.webhook]);
        // A webhook that is gone takes no call, even one signed with its old secret.
        assert!(!webhooks.verify_signature(
            &vault,
            &made.webhook.id,
            Some(&sign(&made.secret, b"{}")),
            b"{}"
        ));
    }

    #[test]
    fn only_a_call_signed_with_its_own_secret_is_taken() {
        let (_tmp, home, vault, webhooks) = hooks();
        let (deploy, build) = (
            webhooks.create_webhook(&vault, "deploy", 1_000).unwrap(),
            webhooks.create_webhook(&vault, "build", 1_000).unwrap(),
        );
        let id = deploy.webhook.id.as_str();
        let body = br#"{"env":"prod"}"#;
        let signed = sign(&deploy.secret, body);
        assert!(signed.starts_with("sha256=") && signed.len() == 7 + 64);
        assert!(webhooks.verify_signature(&vault, id, Some(&signed), body));
        assert!(webhooks.verify_signature(&vault, id, Some(&format!(" {signed} ")), body));
        // The known answer of RFC 4231, test case 2, so that this is HMAC-SHA256 and nothing home-made.
        assert_eq!(
            sign("Jefe", b"what do ya want for nothing?"),
            "sha256=5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        let flipped = format!(
            "{}{}",
            &signed[..signed.len() - 1],
            if signed.ends_with('0') { '1' } else { '0' }
        );
        let refused: [(&str, Option<&str>, &[u8]); 10] = [
            (id, None, body),
            (id, Some(""), body),
            (id, Some("sha256="), body),
            (id, Some(&signed[7..]), body),
            (id, Some(&flipped), body),
            (id, Some(&signed[..signed.len() - 2]), body),
            (id, Some(&signed), br#"{"env":"prod"} "#),
            (id, Some(&sign(&build.secret, body)), body),
            (&build.webhook.id, Some(&signed), body),
            ("wh_000000000000000000000000", Some(&signed), body),
        ];
        for (id, sig, body) in refused {
            assert!(
                !webhooks.verify_signature(&vault, id, sig, body),
                "{id} {sig:?}"
            );
        }
        // An id that is none never becomes the name of a secret.
        for id in ["", "deploy", "../vault", "wh_", "channel.slack.bot"] {
            assert!(
                !webhooks.verify_signature(&vault, id, Some(&signed), body),
                "{id}"
            );
        }

        webhooks.received(id, 5_000).unwrap();
        webhooks.received("wh_nobody", 5_000).unwrap();
        let known = Webhooks::open(&home).unwrap().get(id).unwrap();
        assert_eq!(
            known.last_received_at.as_deref(),
            Some(time::rfc3339(5_000).as_str())
        );
    }
}
