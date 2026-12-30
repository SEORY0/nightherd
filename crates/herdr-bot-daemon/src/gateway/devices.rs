//! The person's other devices, in `<home>/.state/devices.json`.
//!
//! A device is paired once: the desktop shows a code that works one time
//! and for ten minutes, the device sends it back and gets a token of its
//! own. The file keeps the SHA-256 of that token, never the token, so
//! whoever reads the file cannot pass for a device. Revoking a device marks
//! it, and its token is refused from then on.
//!
//! The codes are kept in memory only, hashed as well: a daemon that
//! restarts forgets them, and the person asks for a new one.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use super::{hex, load, random, same, save, sha256_hex, tidy_name};
use crate::paths::BotHome;
use crate::time;

const FILE: &str = "devices.json";
/// What every token begins with, so that one found somewhere is known for
/// what it is.
pub const TOKEN_PREFIX: &str = "nhd_";
/// How long a code works unless less is asked for, and at the most.
pub const PAIRING_TTL_MS: u64 = 10 * 60 * 1000;
/// Codes that wait at the same time. An older one gives way.
const MAX_CODES: usize = 5;
/// Wrong codes within [`FAILED_WINDOW_MS`] before nobody can pair for the
/// rest of it, so that a code is not found by trying.
pub const MAX_FAILED: usize = 5;
pub const FAILED_WINDOW_MS: u64 = 60 * 1000;
/// Devices that can be paired at the same time.
pub const MAX_DEVICES: usize = 50;
/// Revoked ones that are still listed. Older ones are dropped.
const MAX_REVOKED: usize = 50;
const MAX_NAME_CHARS: usize = 64;
/// A token is `nhd_` and 64 hex digits; nothing longer is even hashed.
const MAX_TOKEN_BYTES: usize = 128;
/// How often the time a device was last seen is written down.
const SEEN_EVERY_MS: u64 = 60 * 1000;
/// Letters and digits that are not taken for one another when read aloud
/// or typed: no `0`/`O`, no `1`/`I`.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_CHARS: usize = 8;
/// What a device may do: all that the allowlist of the gateway has.
pub const SCOPE_REMOTE: &str = "remote";

/// One paired device, as the file has it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    /// `dev_<12 hex digits>`.
    pub id: String,
    pub name: String,
    /// The SHA-256 of its token, as hex. Never the token.
    pub token_hash: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
}

impl Device {
    pub fn active(&self) -> bool {
        self.revoked_at.is_none()
    }

    pub fn has_scope(&self, scope: &str) -> bool {
        self.scopes.iter().any(|known| known == scope)
    }

    /// What is shown of it: everything but the hash of its token.
    pub fn shown(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "created_at": self.created_at,
            "last_seen_at": self.last_seen_at,
            "scopes": self.scopes,
            "revoked_at": self.revoked_at,
            "active": self.active(),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Kept {
    #[serde(default)]
    devices: Vec<Device>,
}

/// A code that waits for its device.
struct Code {
    hash: String,
    name_hint: Option<String>,
    expires_ms: u64,
}

/// What the desktop shows once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Pairing {
    /// `ABCD-EFGH`.
    pub code: String,
    pub expires_at: String,
}

/// What the device gets once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paired {
    pub device: Device,
    /// The only time the token exists outside the device.
    pub token: String,
}

#[derive(Debug)]
pub enum PairError {
    /// No such code, or it was used, or its time is over. Which of them is
    /// not said.
    Invalid,
    /// Too many wrong codes. Try again after so many milliseconds.
    RateLimited {
        retry_ms: u64,
    },
    /// [`MAX_DEVICES`] are paired already.
    Full,
    Io(io::Error),
}

impl std::fmt::Display for PairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PairError::Invalid => write!(
                f,
                "that code is not valid: it works once, for ten minutes. Ask for a new one on the desktop"
            ),
            PairError::RateLimited { retry_ms } => write!(
                f,
                "too many wrong codes: try again in {} seconds",
                retry_ms.div_ceil(1000)
            ),
            PairError::Full => write!(
                f,
                "{MAX_DEVICES} devices are connected already: remove one on the desktop first"
            ),
            PairError::Io(e) => write!(f, "the device could not be saved: {e}"),
        }
    }
}

struct Inner {
    devices: Vec<Device>,
    codes: Vec<Code>,
    /// When wrong codes came, oldest first.
    failed: VecDeque<u64>,
}

pub struct Devices {
    path: PathBuf,
    inner: Mutex<Inner>,
}

impl Devices {
    pub fn open(home: &BotHome) -> io::Result<Self> {
        let path = home.state_dir().join(FILE);
        let kept: Kept = load(&path)?;
        let inner = Inner {
            devices: kept.devices,
            codes: Vec::new(),
            failed: VecDeque::new(),
        };
        Ok(Self {
            path,
            inner: Mutex::new(inner),
        })
    }

    fn write(&self, inner: &Inner) -> io::Result<()> {
        save(
            &self.path,
            &Kept {
                devices: inner.devices.clone(),
            },
        )
    }

    /// A new code for one device, for `ttl_ms` and ten minutes at the most.
    /// `name_hint` is what the device is called if it does not say.
    pub fn start_pairing(
        &self,
        name_hint: Option<&str>,
        ttl_ms: u64,
        now: u64,
    ) -> io::Result<Pairing> {
        let bytes = random::<CODE_CHARS>()?;
        // 32 letters: the low five bits of a byte choose one evenly.
        let code: String = bytes
            .iter()
            .map(|byte| CODE_ALPHABET[(byte & 31) as usize] as char)
            .collect();
        let expires_ms = now + ttl_ms.clamp(1000, PAIRING_TTL_MS);
        let name_hint = name_hint
            .map(|name| tidy_name(name, MAX_NAME_CHARS))
            .filter(|name| !name.is_empty());
        let mut inner = self.inner.lock().unwrap();
        inner.codes.retain(|code| code.expires_ms > now);
        if inner.codes.len() >= MAX_CODES {
            inner.codes.remove(0);
        }
        inner.codes.push(Code {
            hash: sha256_hex(code.as_bytes()),
            name_hint,
            expires_ms,
        });
        let shown = format!("{}-{}", &code[..CODE_CHARS / 2], &code[CODE_CHARS / 2..]);
        Ok(Pairing {
            code: shown,
            expires_at: time::rfc3339(expires_ms),
        })
    }

    /// Whether a code waits for its device right now.
    pub fn pairing_open(&self, now: u64) -> bool {
        self.inner
            .lock()
            .unwrap()
            .codes
            .iter()
            .any(|code| code.expires_ms > now)
    }

    /// Takes back the codes that wait, when the person closes the dialog.
    pub fn cancel_pairing(&self) {
        self.inner.lock().unwrap().codes.clear();
    }

    /// Makes a device of whoever sends a code that waits. The code is used
    /// up before anything else happens, so it never works twice.
    pub fn complete_pairing(
        &self,
        code: &str,
        device_name: &str,
        now: u64,
    ) -> Result<Paired, PairError> {
        let mut inner = self.inner.lock().unwrap();
        while inner
            .failed
            .front()
            .is_some_and(|at| at + FAILED_WINDOW_MS <= now)
        {
            inner.failed.pop_front();
        }
        if inner.failed.len() >= MAX_FAILED {
            let retry_ms = inner.failed.front().map_or(FAILED_WINDOW_MS, |at| {
                (at + FAILED_WINDOW_MS).saturating_sub(now)
            });
            return Err(PairError::RateLimited { retry_ms });
        }
        // As it is shown or as it is typed: with or without the dash, in any case.
        let typed: String = code
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(CODE_CHARS + 1)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let hash = sha256_hex(typed.as_bytes());
        inner.codes.retain(|code| code.expires_ms > now);
        // Every code is compared, so that the time taken says nothing.
        let mut found = None;
        for (at, known) in inner.codes.iter().enumerate() {
            if same(known.hash.as_bytes(), hash.as_bytes()) {
                found = Some(at);
            }
        }
        let Some(at) = found else {
            inner.failed.push_back(now);
            return Err(PairError::Invalid);
        };
        let used = inner.codes.remove(at);
        if inner
            .devices
            .iter()
            .filter(|device| device.active())
            .count()
            >= MAX_DEVICES
        {
            return Err(PairError::Full);
        }
        let token = format!(
            "{TOKEN_PREFIX}{}",
            hex(&random::<32>().map_err(PairError::Io)?)
        );
        let name = Some(tidy_name(device_name, MAX_NAME_CHARS)).filter(|name| !name.is_empty());
        let device = Device {
            id: format!("dev_{}", hex(&random::<6>().map_err(PairError::Io)?)),
            name: name.or(used.name_hint).unwrap_or_else(|| "Device".into()),
            token_hash: sha256_hex(token.as_bytes()),
            created_at: time::rfc3339(now),
            last_seen_at: None,
            scopes: vec![SCOPE_REMOTE.into()],
            revoked_at: None,
        };
        inner.devices.push(device.clone());
        // The oldest of the revoked ones give way.
        let revoked = inner
            .devices
            .iter()
            .filter(|device| !device.active())
            .count();
        let mut drop = revoked.saturating_sub(MAX_REVOKED);
        inner.devices.retain(|device| {
            let gone = !device.active() && drop > 0;
            drop -= usize::from(gone);
            !gone
        });
        if let Err(e) = self.write(&inner) {
            // Nobody has the token yet: there is no such device.
            inner.devices.retain(|known| known.id != device.id);
            return Err(PairError::Io(e));
        }
        Ok(Paired { device, token })
    }

    /// The device that `token` belongs to, unless it was revoked. Notes
    /// that it was seen.
    pub fn authenticate(&self, token: &str, now: u64) -> Option<Device> {
        if !token.starts_with(TOKEN_PREFIX) || token.len() > MAX_TOKEN_BYTES {
            return None;
        }
        let hash = sha256_hex(token.as_bytes());
        let mut inner = self.inner.lock().unwrap();
        let mut found = None;
        for (at, device) in inner.devices.iter().enumerate() {
            if same(device.token_hash.as_bytes(), hash.as_bytes()) && device.active() {
                found = Some(at);
            }
        }
        let at = found?;
        let before = inner.devices[at]
            .last_seen_at
            .as_deref()
            .and_then(time::parse);
        if before.is_none_or(|before| now >= before + SEEN_EVERY_MS) {
            inner.devices[at].last_seen_at = Some(time::rfc3339(now));
            // When it was seen is nothing to refuse a device for.
            if let Err(e) = self.write(&inner) {
                eprintln!("nightherd-botd: cannot note when a device was seen: {e}");
            }
        }
        Some(inner.devices[at].clone())
    }

    /// Whether the device of that id may still ask: for a connection that
    /// stays open after its token was looked at.
    pub fn is_active(&self, id: &str) -> bool {
        let inner = self.inner.lock().unwrap();
        inner
            .devices
            .iter()
            .any(|device| device.id == id && device.active())
    }

    /// All of them, the revoked ones too, oldest first.
    pub fn list_devices(&self) -> Vec<Device> {
        self.inner.lock().unwrap().devices.clone()
    }

    /// Shuts a device out from now on. None when there is no such device;
    /// one that was revoked before stays as it is.
    pub fn revoke_device(&self, id: &str, now: u64) -> io::Result<Option<Device>> {
        let mut inner = self.inner.lock().unwrap();
        let Some(at) = inner.devices.iter().position(|device| device.id == id) else {
            return Ok(None);
        };
        if inner.devices[at].active() {
            inner.devices[at].revoked_at = Some(time::rfc3339(now));
            // If that fails it stays shut out as long as this process runs,
            // and the caller knows that the file does not say so yet.
            self.write(&inner)?;
        }
        Ok(Some(inner.devices[at].clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn devices() -> (tempfile::TempDir, BotHome, Devices) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let devices = Devices::open(&home).unwrap();
        (tmp, home, devices)
    }

    fn file(home: &BotHome) -> String {
        fs::read_to_string(home.state_dir().join(FILE)).unwrap()
    }

    #[test]
    fn a_code_makes_one_device_and_the_file_never_has_its_token() {
        let (_tmp, home, devices) = devices();
        assert!(devices.list_devices().is_empty() && !devices.pairing_open(0));
        let pairing = devices
            .start_pairing(Some("Phone"), PAIRING_TTL_MS, 1_000)
            .unwrap();
        assert_eq!(pairing.code.len(), 9);
        assert!(
            pairing
                .code
                .chars()
                .all(|c| c == '-' || CODE_ALPHABET.contains(&(c as u8))),
            "{}",
            pairing.code
        );
        assert_eq!(pairing.expires_at, time::rfc3339(1_000 + PAIRING_TTL_MS));
        assert!(devices.pairing_open(2_000));

        // Typed in small letters and without the dash, it is the same code.
        let typed = pairing.code.replace('-', " ").to_lowercase();
        let paired = devices
            .complete_pairing(&typed, " Sam's\tphone ", 2_000)
            .unwrap();
        assert_eq!(
            (paired.device.name.as_str(), paired.device.scopes.as_slice()),
            ("Sam's phone", &[SCOPE_REMOTE.to_owned()][..])
        );
        assert!(paired.device.id.starts_with("dev_") && paired.device.active());
        assert!(paired.token.starts_with(TOKEN_PREFIX) && paired.token.len() == 4 + 64);
        assert_eq!(
            paired.device.token_hash,
            sha256_hex(paired.token.as_bytes())
        );

        // The file has the hash and nothing that the token could be made from.
        let text = file(&home);
        assert!(text.contains(&paired.device.token_hash));
        assert!(!text.contains(&paired.token) && !text.contains(&paired.token[4..]));
        assert!(!text.contains(&pairing.code) && !text.contains(&pairing.code.replace('-', "")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(home.state_dir().join(FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // And what is shown of a device has not even the hash.
        assert!(
            !paired
                .device
                .shown()
                .to_string()
                .contains(&paired.device.token_hash)
        );

        // The code is used up: not for the same device again, not for another.
        assert!(matches!(
            devices.complete_pairing(&pairing.code, "Again", 3_000),
            Err(PairError::Invalid)
        ));
        assert!(!devices.pairing_open(3_000));
        assert_eq!(devices.list_devices().len(), 1);

        // The token is the device, also for a daemon that starts again.
        let seen = devices.authenticate(&paired.token, 5_000).unwrap();
        assert_eq!(
            (seen.id.as_str(), seen.last_seen_at.as_deref()),
            (
                paired.device.id.as_str(),
                Some(time::rfc3339(5_000).as_str())
            )
        );
        let again = Devices::open(&home).unwrap();
        assert_eq!(
            again.authenticate(&paired.token, 6_000).unwrap().id,
            paired.device.id
        );
        for wrong in [
            "",
            "nhd_",
            &paired.token[..60],
            &paired.token[4..],
            &paired.device.token_hash,
            &format!("{}0", paired.token),
            &"nhd_".repeat(100),
        ] {
            assert!(again.authenticate(wrong, 6_000).is_none(), "{wrong}");
        }
    }

    #[test]
    fn a_code_ends_with_its_time_and_a_device_without_a_name_gets_one() {
        let (_tmp, _home, devices) = devices();
        let pairing = devices.start_pairing(Some("Tablet"), 5_000, 0).unwrap();
        assert_eq!(pairing.expires_at, time::rfc3339(5_000));
        assert!(matches!(
            devices.complete_pairing(&pairing.code, "Late", 5_000),
            Err(PairError::Invalid)
        ));
        assert!(devices.list_devices().is_empty());
        // No code lives longer than ten minutes, whatever is asked for.
        let long = devices
            .start_pairing(Some("Tablet"), u64::MAX / 2, 10_000)
            .unwrap();
        assert_eq!(long.expires_at, time::rfc3339(10_000 + PAIRING_TTL_MS));
        assert!(matches!(
            devices.complete_pairing(&long.code, "", 10_000 + PAIRING_TTL_MS),
            Err(PairError::Invalid)
        ));
        let fresh = devices
            .start_pairing(Some("Tablet"), PAIRING_TTL_MS, 700_000)
            .unwrap();
        assert_eq!(
            devices
                .complete_pairing(&fresh.code, " \n ", 700_001)
                .unwrap()
                .device
                .name,
            "Tablet"
        );
        let plain = devices
            .start_pairing(None, PAIRING_TTL_MS, 800_000)
            .unwrap();
        assert_eq!(
            devices
                .complete_pairing(&plain.code, "", 800_001)
                .unwrap()
                .device
                .name,
            "Device"
        );
        // A code that the person took back is none.
        let taken = devices
            .start_pairing(None, PAIRING_TTL_MS, 900_000)
            .unwrap();
        devices.cancel_pairing();
        assert!(matches!(
            devices.complete_pairing(&taken.code, "", 900_001),
            Err(PairError::Invalid)
        ));
    }

    #[test]
    fn wrong_codes_shut_pairing_for_a_while_even_for_the_right_one() {
        let (_tmp, _home, devices) = devices();
        let pairing = devices.start_pairing(None, PAIRING_TTL_MS, 0).unwrap();
        for n in 0..MAX_FAILED as u64 {
            assert!(matches!(
                devices.complete_pairing("AAAA-AAAA", "Guess", 1_000 + n),
                Err(PairError::Invalid)
            ));
        }
        // Now nobody pairs, not even with the code that waits; and it still waits.
        match devices.complete_pairing(&pairing.code, "Phone", 2_000) {
            Err(PairError::RateLimited { retry_ms }) => {
                assert_eq!(retry_ms, 1_000 + FAILED_WINDOW_MS - 2_000)
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            devices.complete_pairing("BBBB-BBBB", "Guess", 30_000),
            Err(PairError::RateLimited { .. })
        ));
        assert!(devices.list_devices().is_empty());
        // Once the minute is over the right code works.
        let paired = devices
            .complete_pairing(
                &pairing.code,
                "Phone",
                1_000 + MAX_FAILED as u64 + FAILED_WINDOW_MS,
            )
            .unwrap();
        assert_eq!(paired.device.name, "Phone");
    }

    #[test]
    fn a_revoked_device_is_refused_at_once_and_stays_listed() {
        let (_tmp, home, devices) = devices();
        let pair = |name: &str, now: u64| {
            let pairing = devices.start_pairing(None, PAIRING_TTL_MS, now).unwrap();
            devices.complete_pairing(&pairing.code, name, now).unwrap()
        };
        let (phone, laptop) = (pair("Phone", 1_000), pair("Laptop", 2_000));
        assert_ne!(phone.token, laptop.token);
        assert!(
            devices.authenticate(&phone.token, 3_000).is_some()
                && devices.is_active(&phone.device.id)
        );

        let revoked = devices
            .revoke_device(&phone.device.id, 4_000)
            .unwrap()
            .unwrap();
        assert_eq!(
            revoked.revoked_at.as_deref(),
            Some(time::rfc3339(4_000).as_str())
        );
        assert!(devices.authenticate(&phone.token, 4_000).is_none());
        assert!(!devices.is_active(&phone.device.id));
        // The other one is not touched, and a second time changes nothing.
        assert!(devices.authenticate(&laptop.token, 4_000).is_some());
        assert_eq!(
            devices
                .revoke_device(&phone.device.id, 9_000)
                .unwrap()
                .unwrap()
                .revoked_at,
            revoked.revoked_at
        );
        assert!(
            devices
                .revoke_device("dev_nobody", 9_000)
                .unwrap()
                .is_none()
        );
        // A daemon that starts again refuses it too.
        let again = Devices::open(&home).unwrap();
        assert!(again.authenticate(&phone.token, 10_000).is_none());
        assert!(again.authenticate(&laptop.token, 10_000).is_some());
        let listed: Vec<(String, bool)> = again
            .list_devices()
            .into_iter()
            .map(|device| (device.name.clone(), device.active()))
            .collect();
        assert_eq!(
            listed,
            [("Phone".to_owned(), false), ("Laptop".to_owned(), true)]
        );
    }

    #[test]
    fn only_so_many_devices_and_codes_at_once() {
        let (_tmp, _home, devices) = devices();
        let codes: Vec<Pairing> = (0..=MAX_CODES as u64)
            .map(|n| devices.start_pairing(None, PAIRING_TTL_MS, n).unwrap())
            .collect();
        // The oldest code gave way to the newest.
        assert!(matches!(
            devices.complete_pairing(&codes[0].code, "", 100),
            Err(PairError::Invalid)
        ));
        assert!(
            devices
                .complete_pairing(&codes[MAX_CODES].code, "", 100)
                .is_ok()
        );
        for n in 1..MAX_DEVICES as u64 {
            let pairing = devices
                .start_pairing(None, PAIRING_TTL_MS, 100_000 * n)
                .unwrap();
            devices
                .complete_pairing(&pairing.code, "", 100_000 * n)
                .unwrap();
        }
        let pairing = devices
            .start_pairing(None, PAIRING_TTL_MS, 10_000_000)
            .unwrap();
        assert!(matches!(
            devices.complete_pairing(&pairing.code, "", 10_000_000),
            Err(PairError::Full)
        ));
        // Removing one makes room.
        let first = devices.list_devices()[0].id.clone();
        devices.revoke_device(&first, 10_000_001).unwrap();
        let pairing = devices
            .start_pairing(None, PAIRING_TTL_MS, 10_000_002)
            .unwrap();
        assert!(
            devices
                .complete_pairing(&pairing.code, "", 10_000_002)
                .is_ok()
        );
    }

    #[test]
    fn a_file_that_is_broken_is_said_and_not_emptied() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        fs::create_dir_all(home.state_dir()).unwrap();
        fs::write(home.state_dir().join(FILE), "{ not json").unwrap();
        assert_eq!(
            Devices::open(&home).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(file(&home), "{ not json");
    }
}
