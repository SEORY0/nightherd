//! The vault: named secrets, such as the tokens of a messenger, kept where the
//! system keeps secrets, or else in an encrypted file.
//!
//! Where, in this order:
//!
//! - macOS: the login keychain, through `/usr/bin/security`.
//! - Windows: the Credential Manager, as generic credentials.
//! - Linux: the Secret Service (GNOME Keyring, KWallet...), through
//!   `secret-tool`, if one answers.
//! - Otherwise `<home>/.state/vault/secrets.enc`: one file for the person's
//!   account only, sealed with ChaCha20-Poly1305 under a key that lies beside
//!   it (`key`, also for the account only). That keeps a copy of the file
//!   alone (a backup, a sync, a paste) from telling anything and shows when
//!   it was changed; it keeps nothing from a program that runs as the person
//!   and reads both files.
//!
//! The choice is made at the first use and written to `.state/vault/backend`,
//! so that secrets are looked for where they were put. `NIGHTHERD_VAULT_BACKEND`
//! (`file`, `keychain`, `secret-service`, `credential-manager`) says it for one
//! process, as tests do.
//!
//! A value is never an argument of a program: it is written to the standard
//! input of the system's tool, or handed to the system's API. Nothing here
//! prints one, and no request to the daemon carries one.
//!
//! None of these is a wall against a program of the same user: the keychain
//! and the Secret Service give a secret to whoever asks as that user, and so
//! does the file. What keeps a bot away is its harness's sandbox and the rules
//! it is started with (see `replies`), as far as those go.

use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::channels::Messenger;
use crate::files::{FileLock, write_atomic};
use crate::paths::BotHome;
use crate::random;
use crate::store::create_private_dir;

mod handoff;
pub use handoff::{HANDOFF_AGE, MAX_HANDOFF_BYTES};

/// Says which backend to use, for this process.
pub const BACKEND_VARIABLE: &str = "NIGHTHERD_VAULT_BACKEND";
/// A secret is a token or a password, not a file.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_NAME_BYTES: usize = 128;
/// What the sealed file is bound to, so that no other file passes for it.
const SEALED_FOR: &[u8] = b"nightherd-vault-v1";
const KEY_BYTES: usize = 32;
const NONCE_BYTES: usize = 12;
/// How long another process may hold the vault's files.
const LOCK_WAIT: Duration = Duration::from_secs(5);
/// Shorter values are words, and hiding them everywhere would hide too much.
const MIN_HIDDEN_BYTES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    /// The encrypted file.
    File,
    /// macOS.
    Keychain,
    /// Linux.
    SecretService,
    /// Windows.
    CredentialManager,
}

impl Backend {
    pub fn word(self) -> &'static str {
        match self {
            Backend::File => "file",
            Backend::Keychain => "keychain",
            Backend::SecretService => "secret-service",
            Backend::CredentialManager => "credential-manager",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        let all = [
            Backend::File,
            Backend::Keychain,
            Backend::SecretService,
            Backend::CredentialManager,
        ];
        all.into_iter()
            .find(|backend| backend.word() == word.trim())
    }
}

/// How a vault finds its backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    /// What the variable says, else what was chosen before, else the
    /// system's own place for secrets if it answers, else the file.
    Auto,
    /// This one, whatever was chosen before. Nothing is remembered.
    Only(Backend),
}

pub struct Vault {
    dir: PathBuf,
    /// What the system's place files the secrets of this home under.
    service: String,
    choice: Choice,
    backend: OnceLock<Backend>,
}

impl Vault {
    pub fn new(home: &BotHome, choice: Choice) -> Self {
        Self {
            dir: home.state_dir().join("vault"),
            service: format!("nightherd-botd.{}", home.instance_id()),
            choice,
            backend: OnceLock::new(),
        }
    }

    /// Where the secrets are. Decided once, at the first use.
    pub fn backend(&self) -> io::Result<Backend> {
        if let Some(backend) = self.backend.get() {
            return Ok(*backend);
        }
        let backend = match self.choice {
            Choice::Only(backend) => backend,
            Choice::Auto => self.choose()?,
        };
        if backend != Backend::File && backend != os::BACKEND {
            let error = format!("this system has no {} for secrets", backend.word());
            return Err(io::Error::new(io::ErrorKind::Unsupported, error));
        }
        Ok(*self.backend.get_or_init(|| backend))
    }

    /// Where the secrets are, if that is decided or said already. Nothing is
    /// asked of the system and nothing is written: for `doctor`, which only looks.
    pub fn peek(&self) -> Option<Backend> {
        if let Some(backend) = self.backend.get() {
            return Some(*backend);
        }
        match self.choice {
            Choice::Only(backend) => Some(backend),
            Choice::Auto => {
                let said = std::env::var(BACKEND_VARIABLE).ok().filter(|said| !said.is_empty());
                let remembered = || fs::read_to_string(self.dir.join("backend")).ok();
                said.or_else(remembered).and_then(|word| Backend::parse(&word))
            }
        }
    }

    fn choose(&self) -> io::Result<Backend> {
        if let Some(said) = std::env::var(BACKEND_VARIABLE)
            .ok()
            .filter(|said| !said.is_empty())
        {
            return Backend::parse(&said).ok_or_else(|| {
                let error = format!(
                    "{BACKEND_VARIABLE} is file, keychain, secret-service or credential-manager, not {said:?}"
                );
                io::Error::new(io::ErrorKind::InvalidInput, error)
            });
        }
        let remembered = self.dir.join("backend");
        if let Some(backend) = fs::read_to_string(&remembered)
            .ok()
            .and_then(|word| Backend::parse(&word))
        {
            return Ok(backend);
        }
        let backend = match os::available(&self.service) {
            true => os::BACKEND,
            false => Backend::File,
        };
        self.private_dir()?;
        write_atomic(&remembered, format!("{}\n", backend.word()).as_bytes())?;
        Ok(backend)
    }

    fn private_dir(&self) -> io::Result<()> {
        if let Some(state) = self.dir.parent() {
            create_private_dir(state)?;
        }
        create_private_dir(&self.dir)
    }

    /// Held while the vault's files change, also against another process.
    fn locked(&self) -> io::Result<FileLock> {
        self.private_dir()?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            if let Some(lock) = FileLock::try_acquire(&self.dir.join("lock"))? {
                return Ok(lock);
            }
            if Instant::now() >= deadline {
                let error = "another program is changing the vault";
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, error));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The names of all secrets, sorted. Never a value.
    pub fn names(&self) -> io::Result<Vec<String>> {
        match self.backend()? {
            Backend::File => Ok(self.sealed()?.into_keys().collect()),
            _ => self.index(),
        }
    }

    /// Stores a secret under `name`, in place of one that is there.
    pub fn set(&self, name: &str, value: &str) -> io::Result<()> {
        validate_name(name)?;
        if value.is_empty() || value.len() > MAX_VALUE_BYTES {
            let error = format!("a secret has 1 to {MAX_VALUE_BYTES} bytes");
            return Err(invalid(error));
        }
        let backend = self.backend()?;
        let _lock = self.locked()?;
        match backend {
            Backend::File => {
                let mut all = self.sealed()?;
                all.insert(name.to_owned(), value.to_owned());
                self.seal(&all)?;
            }
            _ => {
                os::set(&self.service, name, value)?;
                let mut names = self.index()?;
                if !names.iter().any(|known| known == name) {
                    names.push(name.to_owned());
                    self.write_index(names)?;
                }
            }
        }
        known(value);
        Ok(())
    }

    /// The secret's value, for the daemon to use. None when there is none.
    pub fn get(&self, name: &str) -> io::Result<Option<String>> {
        validate_name(name)?;
        let value = match self.backend()? {
            Backend::File => self.sealed()?.remove(name),
            _ => os::get(&self.service, name)?,
        };
        if let Some(value) = &value {
            known(value);
        }
        Ok(value)
    }

    /// Takes every secret that is there into what this process hides and
    /// keeps out of a bot's environment (see `hide` and `scrub`): another
    /// process, such as the command line, may have put them there. A home
    /// without a vault is left as it is: nothing is made, and the system is
    /// not asked. The system is asked only with `system`, which the daemon
    /// that serves says: a command that stands in for it ends at once, and
    /// would ask the keychain each time it is run. The file is read either
    /// way. Stops asking the system at the first secret it does not give,
    /// since a store that is locked or gone would be waited for at each one.
    /// Fails with the first error. No error has a value in it.
    pub fn learn(&self, system: bool) -> io::Result<()> {
        let mut failed = None;
        // The file, whatever was chosen: reading it asks nothing of the system.
        if self.dir.join("secrets.enc").exists() {
            match self.sealed() {
                Ok(all) => all.values().for_each(|value| known(value)),
                Err(e) => failed = Some(e),
            }
        }
        // What the system keeps, if it is already said where that is.
        if system
            && self.dir.join("names.json").exists()
            && self.settled()
            && self.backend()? != Backend::File
        {
            for name in self.index()? {
                match os::get(&self.service, &name) {
                    Ok(Some(value)) => known(&value),
                    Ok(None) => {}
                    Err(e) => {
                        failed.get_or_insert(io::Error::new(e.kind(), format!("{name}: {e}")));
                        break;
                    }
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Whether `backend` answers without asking the system or writing the choice.
    fn settled(&self) -> bool {
        let said = |word: String| !word.is_empty();
        match self.choice {
            Choice::Only(_) => true,
            Choice::Auto => {
                std::env::var(BACKEND_VARIABLE).is_ok_and(said)
                    || fs::read_to_string(self.dir.join("backend"))
                        .is_ok_and(|word| Backend::parse(&word).is_some())
            }
        }
    }

    /// `false` when there was none.
    pub fn delete(&self, name: &str) -> io::Result<bool> {
        validate_name(name)?;
        let backend = self.backend()?;
        let _lock = self.locked()?;
        match backend {
            Backend::File => {
                let mut all = self.sealed()?;
                let was = all.remove(name).is_some();
                if was {
                    self.seal(&all)?;
                }
                Ok(was)
            }
            _ => {
                let was = os::delete(&self.service, name)?;
                let mut names = self.index()?;
                let listed = names.iter().any(|known| known == name);
                if listed {
                    names.retain(|known| known != name);
                    self.write_index(names)?;
                }
                Ok(was || listed)
            }
        }
    }

    // The names of what the system keeps: it has no list that tells no values.

    fn index(&self) -> io::Result<Vec<String>> {
        match fs::read(self.dir.join("names.json")) {
            Ok(text) => Ok(serde_json::from_slice(&text)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn write_index(&self, mut names: Vec<String>) -> io::Result<()> {
        names.sort();
        names.dedup();
        write_atomic(
            &self.dir.join("names.json"),
            format!("{:#}\n", json!(names)).as_bytes(),
        )
    }

    // The file

    /// The key of the file, made the first time it is needed.
    fn key(&self) -> io::Result<LessSafeKey> {
        let path = self.dir.join("key");
        let bytes = match check_private(&path) {
            Ok(()) => unhex(fs::read_to_string(&path)?.trim())
                .filter(|key| key.len() == KEY_BYTES)
                .ok_or_else(|| broken("its key is not a key"))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if self.dir.join("secrets.enc").exists() {
                    return Err(broken("its key is gone, and nothing opens it without"));
                }
                let mut key = [0u8; KEY_BYTES];
                random::fill(&mut key)?;
                self.private_dir()?;
                write_private(&path, hex(&key).as_bytes())?;
                key.to_vec()
            }
            Err(e) => return Err(e),
        };
        let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
            .map_err(|_| broken("its key is not a key"))?;
        Ok(LessSafeKey::new(key))
    }

    /// Every secret of the file. A file that was changed by anything else opens for nobody.
    fn sealed(&self) -> io::Result<BTreeMap<String, String>> {
        let path = self.dir.join("secrets.enc");
        match check_private(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(e),
        }
        let file: Value = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|_| broken("it is not what the vault wrote"))?;
        let part = |key: &str| file[key].as_str().and_then(unhex);
        let (Some(nonce), Some(mut data)) = (part("nonce"), part("data")) else {
            return Err(broken("it is not what the vault wrote"));
        };
        let nonce = Nonce::try_assume_unique_for_key(&nonce)
            .map_err(|_| broken("it is not what the vault wrote"))?;
        let plain = self
            .key()?
            .open_in_place(nonce, Aad::from(SEALED_FOR), &mut data)
            .map_err(|_| broken("it was changed, or its key was"))?;
        serde_json::from_slice(plain).map_err(|_| broken("it is not what the vault wrote"))
    }

    fn seal(&self, all: &BTreeMap<String, String>) -> io::Result<()> {
        let key = self.key()?;
        let mut nonce = [0u8; NONCE_BYTES];
        random::fill(&mut nonce)?;
        let mut data = serde_json::to_vec(all)?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(SEALED_FOR),
            &mut data,
        )
        .map_err(|_| io::Error::other("cannot seal the vault"))?;
        let file = json!({ "v": 1, "cipher": "chacha20-poly1305", "nonce": hex(&nonce), "data": hex(&data) });
        write_private(
            &self.dir.join("secrets.enc"),
            format!("{file}\n").as_bytes(),
        )
    }
}

/// A name is a few words with dots, such as `channel.slack.bot`. It is no secret.
pub fn validate_name(name: &str) -> io::Result<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && name.starts_with(|c: char| c.is_ascii_alphanumeric());
    match ok {
        true => Ok(()),
        false => Err(invalid(format!(
            "invalid name {name:?}: use 1-{MAX_NAME_BYTES} letters, digits, '.', '-' or '_', and begin with a letter or digit"
        ))),
    }
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn broken(why: &str) -> io::Error {
    let error = format!("the vault's file cannot be opened: {why}");
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let pairs = (0..text.len()).step_by(2);
    pairs
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// Writes a file that only the person's account can read, from its first
/// byte on, and puts it in place whole.
pub fn write_private(path: &Path, contents: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let _ = fs::remove_file(&temp);
    let written = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        #[cfg(windows)]
        for_owner_only(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// Refuses a file that others can read, or that is no plain file.
pub fn check_private(path: &Path) -> io::Result<()> {
    let file = fs::symlink_metadata(path)?;
    if !file.is_file() {
        let error = format!("{} is not a plain file", path.display());
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.mode() & 0o077 != 0 || file.uid() != unsafe { libc::geteuid() } {
            let error = format!("others can read {0}; run: chmod 600 {0}", path.display());
            return Err(io::Error::new(io::ErrorKind::InvalidData, error));
        }
    }
    Ok(())
}

/// Takes away what the file inherits, and leaves its owner.
#[cfg(windows)]
fn for_owner_only(path: &Path) -> io::Result<()> {
    let mut command = Command::new("icacls");
    // S-1-3-4: OWNER RIGHTS, in every language of Windows.
    command
        .arg(path)
        .args(["/inheritance:r", "/grant:r", "*S-1-3-4:F"]);
    let out = crate::process::run(&mut command, Duration::from_secs(10))?;
    match out.success {
        true => Ok(()),
        false => Err(io::Error::other("cannot keep the file from others")),
    }
}

// What a bot must not get to see

/// Values that this process had in its hands, to take out of what it shows.
static KNOWN: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn known(value: &str) {
    if value.len() < MIN_HIDDEN_BYTES {
        return;
    }
    let mut all = KNOWN.lock().unwrap();
    if !all.iter().any(|one| one == value) {
        all.push(value.to_owned());
    }
}

/// The text without any secret that this process took from the vault or put there.
pub fn hide(text: &str) -> String {
    let all = KNOWN.lock().unwrap();
    all.iter().fold(text.to_owned(), |text, value| {
        match text.contains(value.as_str()) {
            true => text.replace(value.as_str(), "[secret]"),
            false => text,
        }
    })
}

/// Variables that carry a token to this program, such as those `channel
/// connect` reads. No bot's program inherits them.
pub fn withheld_variables() -> Vec<&'static str> {
    let tokens = [Messenger::Slack, Messenger::Telegram].into_iter().flat_map(Messenger::tokens);
    tokens.map(|token| token.variable).collect()
}

/// Takes out of the environment a bot's program is started with what must not
/// reach it: the variables above, and any variable of this process whose
/// value has a secret of the vault in it.
pub fn scrub(command: &mut Command) {
    for name in withheld_variables() {
        command.env_remove(name);
    }
    let all = KNOWN.lock().unwrap();
    if all.is_empty() {
        return;
    }
    for (name, value) in std::env::vars_os() {
        let value = value.to_string_lossy();
        if all.iter().any(|secret| value.contains(secret.as_str())) {
            command.env_remove(name);
        }
    }
}

// The system's own place for secrets. A value goes there as hex where it
// passes through a tool's input, so that no byte of it means anything to the tool.

#[cfg(target_os = "macos")]
mod os {
    use super::*;
    use crate::process::{run, run_fed};

    pub const BACKEND: Backend = Backend::Keychain;
    const SECURITY: &str = "/usr/bin/security";
    const WAIT: Duration = Duration::from_secs(20);
    /// `security` ends with this when there is no such item.
    const NOT_FOUND: i32 = 44;

    pub fn available(_service: &str) -> bool {
        Path::new(SECURITY).exists()
    }

    /// Through `security -i`, which reads its commands from standard input:
    /// the value is in no list of processes.
    pub fn set(service: &str, name: &str, value: &str) -> io::Result<()> {
        let line = format!(
            "add-generic-password -U -s {service} -a {name} -w {}\n",
            hex(value.as_bytes())
        );
        let out = run_fed(Command::new(SECURITY).arg("-i"), line.as_bytes(), WAIT)?;
        // It may say nothing of a command that failed, so look.
        match get(service, name)? {
            Some(kept) if kept == value => Ok(()),
            _ => Err(io::Error::other(format!(
                "the keychain did not take it: {}",
                out.stderr.trim()
            ))),
        }
    }

    pub fn get(service: &str, name: &str) -> io::Result<Option<String>> {
        let mut command = Command::new(SECURITY);
        command.args(["find-generic-password", "-s", service, "-a", name, "-w"]);
        let out = run(&mut command, WAIT)?;
        if out.code == Some(NOT_FOUND) {
            return Ok(None);
        }
        if !out.success {
            return Err(io::Error::other(format!(
                "the keychain did not answer: {}",
                out.stderr.trim()
            )));
        }
        let value = unhex(out.stdout.trim()).and_then(|bytes| String::from_utf8(bytes).ok());
        value
            .map(Some)
            .ok_or_else(|| io::Error::other("the keychain has something else under that name"))
    }

    pub fn delete(service: &str, name: &str) -> io::Result<bool> {
        let mut command = Command::new(SECURITY);
        command.args(["delete-generic-password", "-s", service, "-a", name]);
        let out = run(&mut command, WAIT)?;
        match (out.success, out.code) {
            (true, _) => Ok(true),
            (false, Some(NOT_FOUND)) => Ok(false),
            _ => Err(io::Error::other(format!(
                "the keychain did not answer: {}",
                out.stderr.trim()
            ))),
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod os {
    use super::*;
    use crate::process::{run, run_fed};

    pub const BACKEND: Backend = Backend::SecretService;
    const TOOL: &str = "secret-tool";
    /// A keyring that asks to be unlocked is not waited for longer.
    const WAIT: Duration = Duration::from_secs(10);

    fn tool(action: &str, service: &str, name: &str) -> Command {
        let mut command = Command::new(TOOL);
        command.arg(action);
        if action == "store" {
            command.arg(format!("--label=Nightherd: {name}"));
        }
        command.args(["service", service, "account", name]);
        command
    }

    /// Only when a Secret Service takes a secret and gives it back.
    pub fn available(service: &str) -> bool {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return false;
        }
        let probe = "probe";
        let tried = set(service, probe, probe).and_then(|()| get(service, probe));
        let _ = delete(service, probe);
        matches!(tried, Ok(Some(back)) if back == probe)
    }

    /// `secret-tool store` reads the secret from standard input.
    pub fn set(service: &str, name: &str, value: &str) -> io::Result<()> {
        let out = run_fed(
            &mut tool("store", service, name),
            hex(value.as_bytes()).as_bytes(),
            WAIT,
        )?;
        match out.success {
            true => Ok(()),
            false => Err(io::Error::other(format!(
                "the Secret Service did not take it: {}",
                out.stderr.trim()
            ))),
        }
    }

    pub fn get(service: &str, name: &str) -> io::Result<Option<String>> {
        let out = run(&mut tool("lookup", service, name), WAIT)?;
        if !out.success || out.stdout.trim().is_empty() {
            // It ends with 1 both for nothing found and for no service.
            return Ok(None);
        }
        let value = unhex(out.stdout.trim()).and_then(|bytes| String::from_utf8(bytes).ok());
        value.map(Some).ok_or_else(|| {
            io::Error::other("the Secret Service has something else under that name")
        })
    }

    pub fn delete(service: &str, name: &str) -> io::Result<bool> {
        let was = get(service, name)?.is_some();
        let out = run(&mut tool("clear", service, name), WAIT)?;
        match out.success {
            true => Ok(was),
            false => Err(io::Error::other(format!(
                "the Secret Service did not answer: {}",
                out.stderr.trim()
            ))),
        }
    }
}

#[cfg(windows)]
mod os {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_NOT_FOUND, GetLastError};
    use windows_sys::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
        CredReadW, CredWriteW,
    };

    pub const BACKEND: Backend = Backend::CredentialManager;
    /// CRED_MAX_CREDENTIAL_BLOB_SIZE.
    const MAX_BLOB_BYTES: usize = 5 * 512;

    pub fn available(_service: &str) -> bool {
        true
    }

    fn target(service: &str, name: &str) -> Vec<u16> {
        let target = format!("{service}:{name}");
        let wide = std::ffi::OsStr::new(&target).encode_wide();
        wide.chain(std::iter::once(0)).collect()
    }

    fn failed(what: &str) -> io::Error {
        let code = unsafe { GetLastError() };
        io::Error::other(format!("the Credential Manager {what} (error {code})"))
    }

    pub fn set(service: &str, name: &str, value: &str) -> io::Result<()> {
        if value.len() > MAX_BLOB_BYTES {
            let error = format!("the Credential Manager takes at most {MAX_BLOB_BYTES} bytes");
            return Err(io::Error::new(io::ErrorKind::InvalidInput, error));
        }
        let mut target = target(service, name);
        let mut blob = value.as_bytes().to_vec();
        // Zeroed: every field that is not set here is empty.
        let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
        credential.Type = CRED_TYPE_GENERIC;
        credential.TargetName = target.as_mut_ptr();
        credential.CredentialBlobSize = blob.len() as u32;
        credential.CredentialBlob = blob.as_mut_ptr();
        credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
        match unsafe { CredWriteW(&credential, 0) } {
            0 => Err(failed("did not take it")),
            _ => Ok(()),
        }
    }

    pub fn get(service: &str, name: &str) -> io::Result<Option<String>> {
        let target = target(service, name);
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut found) } == 0 {
            return match unsafe { GetLastError() } {
                ERROR_NOT_FOUND => Ok(None),
                _ => Err(failed("did not answer")),
            };
        }
        // Copied before the system's own is given back.
        let bytes = unsafe {
            let credential = &*found;
            let blob = std::slice::from_raw_parts(
                credential.CredentialBlob,
                credential.CredentialBlobSize as usize,
            );
            let bytes = blob.to_vec();
            CredFree(found as *const core::ffi::c_void);
            bytes
        };
        String::from_utf8(bytes).map(Some).map_err(|_| {
            io::Error::other("the Credential Manager has something else under that name")
        })
    }

    pub fn delete(service: &str, name: &str) -> io::Result<bool> {
        let target = target(service, name);
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
            return Ok(true);
        }
        match unsafe { GetLastError() } {
            ERROR_NOT_FOUND => Ok(false),
            _ => Err(failed("did not answer")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bots_program_is_started_without_the_channels_tokens() {
        let argv = ["claude".to_owned()];
        let command = crate::harness::child::command(&argv, None).unwrap();
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_owned())
            .collect();
        for name in ["HERDR_SLACK_APP_TOKEN", "HERDR_SLACK_BOT_TOKEN"] {
            assert!(withheld_variables().contains(&name));
            assert!(
                removed.iter().any(|gone| gone == name),
                "{name}: {removed:?}"
            );
        }
        // And nothing of the vault is ever on its command line.
        assert_eq!(command.get_args().count(), 0);
    }

    fn vault() -> (tempfile::TempDir, BotHome, Vault) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = Vault::new(&home, Choice::Only(Backend::File));
        (tmp, home, vault)
    }

    // Put together here, so that no scanner takes this file for a leak.
    fn token() -> String {
        format!("xoxb-{}", "1234567890-made-up")
    }

    #[test]
    fn secrets_come_back_by_name_and_go_when_deleted() {
        let (_tmp, _home, vault) = vault();
        assert_eq!(vault.names().unwrap(), [""; 0]);
        assert_eq!(vault.get("channel.slack.bot").unwrap(), None);
        vault.set("channel.slack.bot", &token()).unwrap();
        vault.set("github", "one").unwrap();
        vault.set("github", "two").unwrap();
        assert_eq!(vault.names().unwrap(), ["channel.slack.bot", "github"]);
        assert_eq!(vault.get("channel.slack.bot").unwrap(), Some(token()));
        assert_eq!(vault.get("github").unwrap().as_deref(), Some("two"));
        assert!(vault.delete("github").unwrap());
        assert!(!vault.delete("github").unwrap());
        assert_eq!(vault.names().unwrap(), ["channel.slack.bot"]);
    }

    #[test]
    fn the_file_tells_nothing_and_another_process_reads_it() {
        let (tmp, home, vault) = vault();
        vault.set("channel.slack.bot", &token()).unwrap();
        let dir = tmp.path().join(".state/vault");
        for entry in fs::read_dir(&dir).unwrap() {
            let text = fs::read(entry.unwrap().path()).unwrap();
            let text = String::from_utf8_lossy(&text);
            assert!(
                !text.contains(&token()) && !text.contains("made-up"),
                "{text}"
            );
        }
        // The name is sealed too.
        let sealed = fs::read_to_string(dir.join("secrets.enc")).unwrap();
        assert!(!sealed.contains("slack"), "{sealed}");
        let other = Vault::new(&home, Choice::Only(Backend::File));
        assert_eq!(other.get("channel.slack.bot").unwrap(), Some(token()));
    }

    #[test]
    fn a_changed_file_or_another_key_opens_for_nobody() {
        let (tmp, _home, vault) = vault();
        vault.set("one", "a value of some length").unwrap();
        let dir = tmp.path().join(".state/vault");
        let file = dir.join("secrets.enc");
        let good = fs::read_to_string(&file).unwrap();
        // One hex digit of the sealed data.
        let at = good.rfind("\"data\":\"").unwrap() + 10;
        let digit = if &good[at..at + 1] == "0" { "1" } else { "0" };
        let bad = format!("{}{digit}{}", &good[..at], &good[at + 1..]);
        write_private(&file, bad.as_bytes()).unwrap();
        let error = vault.get("one").unwrap_err().to_string();
        assert!(error.contains("was changed"), "{error}");
        assert!(vault.set("two", "another value").is_err());
        write_private(&file, good.as_bytes()).unwrap();
        assert!(vault.get("one").unwrap().is_some());
        write_private(&dir.join("key"), hex(&[7u8; KEY_BYTES]).as_bytes()).unwrap();
        assert!(vault.get("one").is_err());
        fs::remove_file(dir.join("key")).unwrap();
        let error = vault.get("one").unwrap_err().to_string();
        assert!(error.contains("key is gone"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn only_the_account_itself_can_read_the_files() {
        use std::os::unix::fs::PermissionsExt;
        let (tmp, _home, vault) = vault();
        vault.set("one", "a value of some length").unwrap();
        let dir = tmp.path().join(".state/vault");
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join("secrets.enc")), 0o600);
        assert_eq!(mode(&dir.join("key")), 0o600);
        fs::set_permissions(dir.join("secrets.enc"), fs::Permissions::from_mode(0o644)).unwrap();
        let error = vault.get("one").unwrap_err().to_string();
        assert!(error.contains("chmod 600"), "{error}");
    }

    #[test]
    fn names_and_values_have_to_be_what_they_are() {
        let (_tmp, _home, vault) = vault();
        for name in ["", "-x", ".x", "a b", "a/b", "../x", &"x".repeat(129)] {
            assert!(vault.set(name, "value").is_err(), "{name:?}");
            assert!(vault.get(name).is_err(), "{name:?}");
        }
        assert!(vault.set("x", "").is_err());
        assert!(vault.set("x", &"v".repeat(MAX_VALUE_BYTES + 1)).is_err());
        // The error for a bad value never quotes it.
        let error = vault.set("x", "").unwrap_err().to_string();
        assert!(error.contains("1 to"), "{error}");
    }

    #[test]
    fn a_backend_of_another_system_is_refused_and_the_choice_is_not_written() {
        let (tmp, home, vault) = vault();
        assert_eq!(vault.backend().unwrap(), Backend::File);
        assert!(!tmp.path().join(".state/vault/backend").exists());
        let other = [
            Backend::Keychain,
            Backend::SecretService,
            Backend::CredentialManager,
        ];
        let other = other.into_iter().find(|backend| *backend != os::BACKEND);
        let vault = Vault::new(&home, Choice::Only(other.unwrap()));
        assert_eq!(
            vault.names().unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
        for backend in [Backend::File, os::BACKEND] {
            assert_eq!(Backend::parse(backend.word()), Some(backend));
        }
        assert_eq!(Backend::parse("elsewhere"), None);
    }

    #[test]
    fn what_was_in_the_vault_is_hidden_and_kept_out_of_an_environment() {
        let (_tmp, _home, vault) = vault();
        let value = format!("made-up-{}", "0123456789abcdef");
        vault.set("one", &value).unwrap();
        vault.set("short", "abc").unwrap();
        assert_eq!(hide(&format!("it is {value}!")), "it is [secret]!");
        assert_eq!(hide("abc stays"), "abc stays");
        let mut command = Command::new("true");
        scrub(&mut command);
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        for variable in ["HERDR_SLACK_APP_TOKEN", "HERDR_SLACK_BOT_TOKEN"] {
            assert!(removed.iter().any(|name| name == variable), "{removed:?}");
        }
    }
}
