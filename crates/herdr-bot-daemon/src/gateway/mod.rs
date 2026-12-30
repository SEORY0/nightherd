//! The gateway for the person's other devices: a small HTTP server that the
//! daemon runs when the person turns it on. A phone or another computer in
//! the same private network or tailnet pairs once with a code from the
//! desktop, gets a token of its own, and then reads the same conversations
//! and answers the same cards as the desktop app.
//!
//! What keeps it safe:
//!
//! - It is off by default and listens only on this machine, a private
//!   network or a tailnet, never on every address and never on a public one
//!   (`settings::private_bind`).
//! - A device is somebody only by its token ([`devices`]). The file keeps a
//!   hash of it, and a device that was revoked is refused at its next call.
//! - A device can ask for a fixed list of operations ([`allowlist`]).
//!   Secrets, how far bots may go, connectors, channels and the devices
//!   themselves stay with the desktop.
//! - A webhook is called without a device, so each call is signed with a
//!   secret of its own that only the vault keeps ([`hooks`]).
//! - What is pushed to a phone names a bot and nothing it said ([`push`]).

pub mod allowlist;
pub mod assets;
pub mod devices;
pub mod hooks;
pub mod http;
pub mod push;
pub mod read;

use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fs;
use std::io;
use std::path::Path;

use crate::store::create_private_dir;
use crate::vault::write_private;

/// Random bytes that nobody can guess.
pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("the system gave no random bytes"))?;
    Ok(bytes)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return None;
    }
    let pairs = (0..text.len()).step_by(2);
    pairs
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// The SHA-256 of `bytes` as 64 hex digits: what is kept in place of a token.
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, bytes).as_ref())
}

/// Whether two byte strings are the same, in a time that does not tell
/// where they first differ.
// ring calls this API deprecated without offering another; it is what the
// crate itself compares tags with.
#[allow(deprecated)]
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    ring::constant_time::verify_slices_are_equal(a, b).is_ok()
}

/// A name that the person gave to something, as one short line.
pub(crate) fn tidy_name(name: &str, max_chars: usize) -> String {
    let words: Vec<&str> = name
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    words.join(" ").chars().take(max_chars).collect()
}

/// Reads a JSON file of the state folder. One that is not there yet is empty.
pub(crate) fn load<T: DeserializeOwned + Default>(path: &Path) -> io::Result<T> {
    match fs::read(path) {
        Ok(text) => serde_json::from_slice(&text).map_err(|e| {
            let error = format!("{} cannot be read: {e}", path.display());
            io::Error::new(io::ErrorKind::InvalidData, error)
        }),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e),
    }
}

/// Writes it whole, for the person's account alone.
pub(crate) fn save<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let text = format!("{:#}\n", serde_json::to_value(value)?);
    write_private(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_and_comparisons_are_what_they_say() {
        // The test vector of SHA-256 for "abc".
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(unhex(&hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
        assert!(same(b"token", b"token"));
        assert!(!same(b"token", b"tokem") && !same(b"token", b"toke") && !same(b"", b"t"));
        let (a, b) = (random::<32>().unwrap(), random::<32>().unwrap());
        assert_ne!(a, b);
        assert_eq!(tidy_name("  Sam's\n phone\u{7} ", 64), "Sam's phone");
        assert_eq!(tidy_name("abcdef", 3), "abc");
    }
}
