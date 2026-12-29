//! A way into the vault for a window that cannot write to a command's
//! standard input.
//!
//! A value must never be an argument of a command, so the window is handed a
//! file instead: an empty one that only the person's account can read, inside
//! the vault's own directory, under a name nobody can guess. The window writes
//! the value there, and `vault set <name> --handoff <id>` takes it into the
//! vault and removes the file. The command line carries the name and the id,
//! never the value.
//!
//! A handoff is taken once. One that nobody came for is removed after a few
//! minutes, by whatever looks next: the next handoff, or the daemon.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use super::{Vault, check_private, invalid, write_private};
use crate::random;
use crate::store::create_private_dir;

/// A handoff that waited this long was given up.
pub const HANDOFF_AGE: Duration = Duration::from_secs(10 * 60);
/// What is handed over is a secret, or a message of the person's with one in it.
pub const MAX_HANDOFF_BYTES: u64 = 256 * 1024;

impl Vault {
    fn handoffs(&self) -> PathBuf {
        self.dir.join("handoff")
    }

    /// The file of a handoff. Its id is 32 hex digits and nothing else, so
    /// that no id leads out of the directory.
    fn handoff_file(&self, id: &str) -> io::Result<PathBuf> {
        let ok = id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit());
        match ok {
            true => Ok(self.handoffs().join(id)),
            false => Err(invalid("a handoff's id is 32 hex digits".into())),
        }
    }

    /// Makes an empty file for one secret and says where it is. What was
    /// given up before is removed first.
    pub fn handoff_begin(&self) -> io::Result<(String, PathBuf)> {
        self.private_dir()?;
        create_private_dir(&self.handoffs())?;
        self.handoff_sweep(HANDOFF_AGE)?;
        let id = random::token()?;
        let path = self.handoff_file(&id)?;
        write_private(&path, b"")?;
        Ok((id, path))
    }

    /// What was written into a handoff, without the end of its last line.
    /// The file is gone afterwards, whatever was in it.
    pub fn handoff_take(&self, id: &str) -> io::Result<String> {
        let path = self.handoff_file(id)?;
        let read = (|| {
            check_private(&path)?;
            if fs::metadata(&path)?.len() > MAX_HANDOFF_BYTES {
                let error = format!("more than {MAX_HANDOFF_BYTES} bytes were handed over");
                return Err(invalid(error));
            }
            let text = String::from_utf8(fs::read(&path)?)
                .map_err(|_| invalid("what was handed over is not text".into()))?;
            Ok(text.trim_end_matches(['\r', '\n']).to_owned())
        })();
        let gone = fs::remove_file(&path);
        let text = match read {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let error = "no such handoff: it was taken already, or given up";
                return Err(io::Error::new(io::ErrorKind::NotFound, error));
            }
            read => read?,
        };
        // A value that stays in a file would be worse than one that is lost.
        gone?;
        match text.is_empty() {
            true => Err(invalid("nothing was handed over".into())),
            false => Ok(text),
        }
    }

    /// Removes a handoff that is not needed after all, with whatever is in
    /// it. `false` when there was none.
    pub fn handoff_cancel(&self, id: &str) -> io::Result<bool> {
        match fs::remove_file(self.handoff_file(id)?) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Removes the handoffs that are older than `age`, and what a writer that
    /// was cut off left beside them. How many went.
    pub fn handoff_sweep(&self, age: Duration) -> io::Result<usize> {
        let entries = match fs::read_dir(self.handoffs()) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        let now = SystemTime::now();
        let mut gone = 0;
        for entry in entries {
            let entry = entry?;
            let old = entry
                .metadata()
                .and_then(|file| file.modified())
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|since| since >= age));
            if old && fs::remove_file(entry.path()).is_ok() {
                gone += 1;
            }
        }
        Ok(gone)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::BotHome;
    use crate::vault::{Backend, Choice};

    fn scratch() -> (tempfile::TempDir, Vault) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let vault = Vault::new(&home, Choice::Only(Backend::File));
        (tmp, vault)
    }

    #[test]
    fn a_handoff_is_an_empty_private_file_that_is_taken_once() {
        let (tmp, vault) = scratch();
        let (id, path) = vault.handoff_begin().unwrap();
        assert!(path.starts_with(tmp.path().join(".state/vault/handoff")));
        assert_eq!(fs::read(&path).unwrap(), b"");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
            let dir = fs::metadata(path.parent().unwrap()).unwrap();
            assert_eq!(dir.mode() & 0o777, 0o700);
        }
        fs::write(&path, "correct-horse\n").unwrap();
        assert_eq!(vault.handoff_take(&id).unwrap(), "correct-horse");
        assert!(!path.exists());
        let again = vault.handoff_take(&id).unwrap_err();
        assert_eq!(again.kind(), io::ErrorKind::NotFound);
        // One that is not needed after all goes with what is in it.
        let (id, path) = vault.handoff_begin().unwrap();
        fs::write(&path, "typed, then given up").unwrap();
        assert!(vault.handoff_cancel(&id).unwrap());
        assert!(!path.exists() && !vault.handoff_cancel(&id).unwrap());
        assert!(vault.handoff_cancel("../key").is_err());
    }

    #[test]
    fn a_handoff_with_nothing_in_it_or_under_another_name_is_refused_and_gone() {
        let (tmp, vault) = scratch();
        let (id, path) = vault.handoff_begin().unwrap();
        let empty = vault.handoff_take(&id).unwrap_err();
        assert!(empty.to_string().contains("nothing was handed over"));
        assert!(!path.exists());
        // No id leads anywhere else.
        fs::write(tmp.path().join(".state/vault/key2"), "x").unwrap();
        for id in ["../key2", "..", "", "abc", &"g".repeat(32)] {
            let error = vault.handoff_take(id).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{id}");
        }
        assert!(tmp.path().join(".state/vault/key2").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_handoff_that_others_can_read_is_refused_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, vault) = scratch();
        let (id, path) = vault.handoff_begin().unwrap();
        fs::write(&path, "value").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(vault.handoff_take(&id).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn handoffs_that_nobody_came_for_are_swept() {
        let (_tmp, vault) = scratch();
        let (_, old) = vault.handoff_begin().unwrap();
        // What a writer that was cut off left there.
        let left = old.with_file_name(".herdr-app-write-1");
        fs::write(&left, "half").unwrap();
        assert_eq!(vault.handoff_sweep(HANDOFF_AGE).unwrap(), 0);
        assert!(old.exists() && left.exists());
        assert_eq!(vault.handoff_sweep(Duration::ZERO).unwrap(), 2);
        assert!(!old.exists() && !left.exists());
        // Without the directory there is nothing to sweep.
        let (_tmp, fresh) = scratch();
        assert_eq!(fresh.handoff_sweep(Duration::ZERO).unwrap(), 0);
    }
}
