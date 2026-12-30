//! Tokens of a connection, in the vault (see `vault`) as `channel.<id>.<token>`.
//! The command line puts them there and the daemon takes them out, so a token
//! is never in a request, an answer, a log or a command line.
//!
//! Before there was a vault each connection had a file,
//! `<home>/.state/secrets/<id>.json`. [`migrate`] moves those into the vault.

use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;

use super::Messenger;
use crate::paths::{BotHome, validate_bot_id};
use crate::vault::{Vault, check_private};

#[derive(Clone, PartialEq, Eq)]
pub struct Secrets(BTreeMap<String, String>);

/// So that no log or panic shows one.
impl fmt::Debug for Secrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl Secrets {
    /// Checks that they look like what the messenger gives out. The error never quotes one.
    pub fn new(messenger: Messenger, tokens: BTreeMap<String, String>) -> io::Result<Self> {
        for token in messenger.tokens() {
            let given = tokens.get(token.name).map(String::as_str).unwrap_or_default();
            let clean = given.len() < 1000 && given.chars().all(|c| c.is_ascii_graphic());
            match messenger {
                // `<the bot's number>:<its secret>`, as BotFather gives it out. It goes
                // into an address, so nothing in it may end that part of one.
                Messenger::Telegram => {
                    let parts = given.split_once(':').filter(|(id, secret)| {
                        let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
                        !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && !secret.is_empty() && secret.chars().all(plain)
                    });
                    if !clean || parts.is_none() {
                        return Err(invalid(format!("the {} token has to look like 123456:ABC-DEF, as BotFather gives it", token.name)));
                    }
                }
                Messenger::Slack => {
                    if !clean || given.len() <= token.prefix.len() || !given.starts_with(token.prefix) {
                        return Err(invalid(format!("the {} token has to begin with {}", token.name, token.prefix)));
                    }
                }
            }
        }
        Ok(Self(tokens))
    }

    pub fn get(&self, name: &str) -> &str {
        self.0.get(name).map_or("", String::as_str)
    }

    /// The text without any of them, for what others report.
    pub fn hide(&self, text: &str) -> String {
        self.0.values().filter(|token| !token.is_empty()).fold(text.to_owned(), |text, token| text.replace(token.as_str(), "[token]"))
    }

    /// Puts them into the vault, in place of those that are there.
    pub fn save(&self, vault: &Vault, id: &str) -> io::Result<()> {
        validate_bot_id(id)?;
        self.0.iter().try_for_each(|(token, value)| vault.set(&name(id, token), value))
    }

    /// Fails with `NotFound` when one that the messenger needs is not there.
    pub fn load(vault: &Vault, id: &str, messenger: Messenger) -> io::Result<Self> {
        validate_bot_id(id)?;
        let mut tokens = BTreeMap::new();
        for token in messenger.tokens() {
            let Some(value) = vault.get(&name(id, token.name))? else {
                return Err(io::Error::new(io::ErrorKind::NotFound, format!("no tokens for {id}; run channel connect again")));
            };
            tokens.insert(token.name.to_owned(), value);
        }
        Self::new(messenger, tokens)
    }

    /// Takes the tokens of a connection out of the vault: those that its
    /// messenger has, by their names. Whatever else the person keeps there
    /// under a name that begins alike is theirs, and stays.
    pub fn forget(vault: &Vault, id: &str, messenger: Messenger) -> io::Result<Vec<String>> {
        validate_bot_id(id)?;
        let tokens: Vec<String> = messenger.tokens().iter().map(|token| name(id, token.name)).collect();
        let known = vault.names()?;
        let mut gone = Vec::new();
        for token in tokens.into_iter().filter(|token| known.contains(token)) {
            vault.delete(&token)?;
            gone.push(token);
        }
        Ok(gone)
    }

    /// The names they have in the vault, for a record of what was used.
    pub fn names(&self, id: &str) -> Vec<String> {
        self.0.keys().map(|token| name(id, token)).collect()
    }
}

/// What a token is called in the vault.
fn name(id: &str, token: &str) -> String {
    format!("channel.{id}.{token}")
}

/// Moves the token files from before the vault into it, and removes them.
/// Returns the names that were moved. A file that cannot be moved stays, with
/// a word on why, and the others go on.
pub fn migrate(home: &BotHome, vault: &Vault) -> Vec<String> {
    let dir = home.state_dir().join("secrets");
    let Ok(files) = fs::read_dir(&dir) else { return Vec::new() };
    let mut moved = Vec::new();
    for path in files.flatten().map(|entry| entry.path()) {
        let id = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_suffix(".json"));
        let Some(id) = id.filter(|id| validate_bot_id(id).is_ok()) else { continue };
        let one = (|| {
            // One that others can read or change is not trusted as it is.
            check_private(&path)?;
            let tokens: Value = serde_json::from_slice(&fs::read(&path)?).map_err(|_| invalid("it is broken"))?;
            let tokens = tokens.as_object().ok_or_else(|| invalid("it is broken"))?;
            let mut names = Vec::new();
            for (token, value) in tokens {
                let value = value.as_str().filter(|value| !value.is_empty()).ok_or_else(|| invalid("it is broken"))?;
                vault.set(&name(id, token), value)?;
                names.push(name(id, token));
            }
            fs::remove_file(&path)?;
            Ok::<_, io::Error>(names)
        })();
        match one {
            Ok(names) => moved.extend(names),
            Err(e) => eprintln!("nightherd-botd: cannot move {} into the vault: {e}", path.display()),
        }
    }
    // Only if nothing is left in it.
    let _ = fs::remove_dir(&dir);
    moved
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::{Backend, Choice};

    const APP: &str = "xapp-1-A-made-up";
    const BOT: &str = "xoxb-1-made-up";

    fn made_up() -> Secrets {
        Secrets::new(Messenger::Slack, [("app".into(), APP.into()), ("bot".into(), BOT.into())].into()).unwrap()
    }

    fn vault(home: &BotHome) -> Vault {
        Vault::new(home, Choice::Only(Backend::File))
    }

    #[test]
    fn tokens_come_back_and_never_show() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = vault(&home);
        made_up().save(&vault, "work").unwrap();
        // Again, over the first.
        made_up().save(&vault, "work").unwrap();
        made_up().save(&vault, "other").unwrap();
        let back = Secrets::load(&vault, "work", Messenger::Slack).unwrap();
        assert_eq!((back.get("app"), back.get("bot")), (APP, BOT));
        assert_eq!(format!("{back:?}"), r#"{"app", "bot"}"#);
        assert_eq!(back.hide(&format!("bad {BOT}!")), "bad [token]!");
        assert_eq!(back.names("work"), ["channel.work.app", "channel.work.bot"]);
        assert_eq!(vault.names().unwrap().len(), 4);
        let gone = Secrets::forget(&vault, "work", Messenger::Slack).unwrap();
        assert_eq!(gone, ["channel.work.app", "channel.work.bot"]);
        assert!(Secrets::forget(&vault, "work", Messenger::Slack).unwrap().is_empty());
        assert_eq!(Secrets::load(&vault, "work", Messenger::Slack).unwrap_err().kind(), io::ErrorKind::NotFound);
        // Those of another connection stay.
        assert_eq!(vault.names().unwrap(), ["channel.other.app", "channel.other.bot"]);
        assert!(made_up().save(&vault, "../out").is_err());
        // No file of its own any more.
        assert!(!home.state_dir().join("secrets").exists());
    }

    #[test]
    fn forgetting_a_connection_leaves_what_else_the_person_keeps() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = vault(&home);
        made_up().save(&vault, "work").unwrap();
        // The person's own, under names that begin as the connection's do.
        for mine in ["channel.work.github", "channel.work", "channel.work.app.backup", "channel.workshop.bot"] {
            vault.set(mine, "kept-by-the-person").unwrap();
        }
        let gone = Secrets::forget(&vault, "work", Messenger::Slack).unwrap();
        assert_eq!(gone, ["channel.work.app", "channel.work.bot"]);
        assert_eq!(
            vault.names().unwrap(),
            ["channel.work", "channel.work.app.backup", "channel.work.github", "channel.workshop.bot"]
        );
        assert_eq!(vault.get("channel.work.github").unwrap().as_deref(), Some("kept-by-the-person"));
    }

    #[test]
    fn what_is_no_token_is_refused_without_being_quoted() {
        for (app, bot) in [("", BOT), (BOT, APP), ("xapp-", BOT), (APP, "xoxb-1\r\nHost: evil"), (APP, "xoxb-secret spaced")] {
            let tokens = [("app".to_owned(), app.to_owned()), ("bot".to_owned(), bot.to_owned())].into();
            let error = Secrets::new(Messenger::Slack, tokens).unwrap_err().to_string();
            assert!(error.contains("has to begin with") && !error.contains("evil") && !error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn a_telegram_token_is_a_number_a_colon_and_a_secret() {
        let one = |token: &str| Secrets::new(Messenger::Telegram, [("bot".to_owned(), token.to_owned())].into());
        let good = one("123456:AAH-made_up").unwrap();
        assert_eq!(good.get("bot"), "123456:AAH-made_up");
        assert_eq!(good.hide("https://api.telegram.org/bot123456:AAH-made_up/getMe"), "https://api.telegram.org/bot[token]/getMe");
        let long = format!("1:{}", "a".repeat(1000));
        for bad in ["", "123456", "123456:", ":secret", "12a:secret", "xoxb-1-secret", "1:sec ret", "1:secret/../x", "1:secret?x=1", "1:secret\r\nHost: evil", "1:sécret", &long] {
            let error = one(bad).unwrap_err().to_string();
            assert!(error.contains("BotFather") && !error.contains("secret") && !error.contains("evil") && !error.contains("aaaa"), "{error}");
        }
        // Nothing of Slack's is asked of it, and nothing of its own of Slack.
        assert!(Secrets::new(Messenger::Slack, [("bot".to_owned(), "123456:AAH".to_owned())].into()).is_err());
    }

    #[test]
    fn files_from_before_the_vault_move_into_it() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = vault(&home);
        let dir = home.state_dir().join("secrets");
        crate::store::create_private_dir(&dir).unwrap();
        let old = serde_json::json!({ "app": APP, "bot": BOT }).to_string();
        crate::vault::write_private(&dir.join("work.json"), old.as_bytes()).unwrap();
        crate::vault::write_private(&dir.join("broken.json"), b"{").unwrap();
        let moved = migrate(&home, &vault);
        assert_eq!(moved, ["channel.work.app", "channel.work.bot"]);
        assert!(!dir.join("work.json").exists());
        // What could not be moved is still there, and so is its folder.
        assert!(dir.join("broken.json").exists());
        let back = Secrets::load(&vault, "work", Messenger::Slack).unwrap();
        assert_eq!((back.get("app"), back.get("bot")), (APP, BOT));
        fs::remove_file(dir.join("broken.json")).unwrap();
        assert!(migrate(&home, &vault).is_empty());
        assert!(!dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_others_can_read_is_not_moved() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = vault(&home);
        let dir = home.state_dir().join("secrets");
        crate::store::create_private_dir(&dir).unwrap();
        let file = dir.join("work.json");
        fs::write(&file, serde_json::json!({ "app": APP, "bot": BOT }).to_string()).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(migrate(&home, &vault).is_empty());
        assert!(file.exists() && vault.names().unwrap().is_empty());
    }
}
