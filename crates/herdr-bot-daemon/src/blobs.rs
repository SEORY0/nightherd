//! Files and images in chats: what the person attaches to a message, and
//! what a bot puts into the chat with `attach`.
//!
//! The bytes are kept once, by what they are: `<home>/.state/blobs/<first two
//! hex digits>/<sha256>`, with `<sha256>.json` beside them for the name and
//! kind they were first added with. The same bytes added again are the same
//! blob, whatever the file was called.
//!
//! A bot never reads there. What is sent to a bot is given to it under its
//! own name in `<home>/.state/inbox/<bot>/files/<12 hex digits>/<name>`,
//! where a bot is allowed to read (see `replies` and `review`), so that its
//! harness can open it by a name that says what it is.

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::files::write_atomic;
use crate::paths::{BotHome, validate_bot_id};
use crate::store::create_private_dir;

/// A file of more than this is not taken: it is copied, and a harness reads it.
pub const MAX_BLOB_BYTES: u64 = 25 * 1024 * 1024;
/// How many files one message can have.
pub const MAX_ATTACHMENTS: usize = 10;
/// An image of more than this is not put into a message itself: a harness
/// gets it as a file. Encoded it is a third more, and models take about 5 MB.
pub const MAX_INLINE_IMAGE_BYTES: u64 = 3_500_000;
/// The window shows an image of at most this size.
pub const MAX_VIEW_BYTES: u64 = 16 * 1024 * 1024;
/// Where the window finds the images of chats, from its home.
pub const VIEW_DIR: &str = "data/bots-images";
/// Where the window finds the copies of files that the person opens, from
/// its home: each in a folder of its own, under the name the chat shows.
pub const FILES_DIR: &str = "data/bots-files";
/// The endings of the kinds that a press in a chat opens: images, PDF, plain
/// text, Markdown, CSV, JSON, and sound and video. Nothing that a system
/// runs, and nothing that carries a program of its own (SVG, HTML, office
/// files). Anything else is shown in its folder.
pub const OPENED: [&str; 26] = [
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "pdf", "txt", "text", "log", "md", "markdown",
    "csv", "json", "mp3", "wav", "m4a", "ogg", "oga", "flac", "aac", "mp4", "m4v", "mov", "webm",
    "mkv",
];
/// The kinds of image that the harnesses take in a message.
pub const INLINE_IMAGES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const MAX_NAME_BYTES: usize = 120;
const UNKNOWN: &str = "application/octet-stream";

/// One file in a chat, as a message, a timeline entry and `blob.get` have it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// `b-<sha256>`.
    pub id: String,
    /// What the file was called, without its folder.
    pub name: String,
    pub mime: String,
    pub bytes: u64,
    /// Where the bytes are kept.
    pub path: String,
    pub sha256: String,
    /// How large an image is in pixels, where its first bytes say so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
}

impl Attachment {
    /// Whether a harness that takes images in a message can take this one.
    pub fn inline_image(&self) -> bool {
        INLINE_IMAGES.contains(&self.mime.as_str()) && self.bytes <= MAX_INLINE_IMAGE_BYTES
    }

    pub fn is_image(&self) -> bool {
        self.mime.starts_with("image/")
    }

    /// The name, the kind and the size, for a line of text.
    pub fn line(&self) -> String {
        format!("{} ({}, {})", self.name, self.mime, size(self.bytes))
    }
}

/// What is kept beside the bytes.
#[derive(Serialize, Deserialize)]
struct Meta {
    name: String,
    mime: String,
    bytes: u64,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    height: Option<u32>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// A size as a person reads it.
pub fn size(bytes: u64) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{} KB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

/// Whether this is how a blob is named, not a path.
pub fn is_id(text: &str) -> bool {
    text.strip_prefix("b-").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The store of a home.
pub struct Blobs {
    dir: PathBuf,
    inbox: PathBuf,
}

impl Blobs {
    pub fn of(home: &BotHome) -> Self {
        let state = home.state_dir();
        Self {
            dir: state.join("blobs"),
            inbox: state.join("inbox"),
        }
    }

    /// Where the store is. No bot has any business there.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn body(&self, sha256: &str) -> PathBuf {
        self.dir.join(&sha256[..2]).join(sha256)
    }

    fn meta(&self, sha256: &str) -> PathBuf {
        self.dir.join(&sha256[..2]).join(format!("{sha256}.json"))
    }

    /// Takes a copy of the file at `path`, under `name` or what the file is
    /// called. Only a regular file of at most [`MAX_BLOB_BYTES`]. The same
    /// bytes twice are kept once.
    pub fn add(&self, path: &Path, name: Option<&str>) -> io::Result<Attachment> {
        self.add_from(path, name, false)
    }

    /// The same for a file that a bot names, after `path` was looked at:
    /// `path` is where the file really is, without links. Only the file
    /// that is there by exactly this name is copied. If a link was put on
    /// the way since, nothing is.
    pub fn add_unlinked(&self, path: &Path, name: Option<&str>) -> io::Result<Attachment> {
        self.add_from(path, name, true)
    }

    fn add_from(&self, path: &Path, name: Option<&str>, unlinked: bool) -> io::Result<Attachment> {
        let named = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        // Before it is opened: opening a pipe would wait for its other end.
        let found = fs::metadata(path).map_err(named)?;
        if !found.is_file() {
            return Err(invalid(format!(
                "{} is not a file: only files can be attached",
                path.display()
            )));
        }
        let mut file = match unlinked {
            true => open_unlinked(path),
            false => File::open(path),
        }
        .map_err(named)?;
        // What was opened, in case the name leads elsewhere by now.
        let opened = file.metadata().map_err(named)?;
        if !opened.is_file() {
            return Err(invalid(format!("{} is not a file", path.display())));
        }
        if unlinked {
            // Still the file that the name leads to, and the name still
            // without a link on its way.
            let there = fs::symlink_metadata(path).map_err(named)?;
            let whole = fs::canonicalize(path).map_err(named)?;
            if !there.is_file() || !same_file(&opened, &there) || whole != path {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "{} leads somewhere else than when it was looked at: it is not attached",
                        path.display()
                    ),
                ));
            }
        }
        if opened.len() > MAX_BLOB_BYTES {
            return Err(too_big(path, opened.len()));
        }
        let name = match name {
            Some(name) => safe_name(name),
            None => safe_name(&path.file_name().unwrap_or_default().to_string_lossy()),
        };
        create_private_dir(&self.dir)?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = self.dir.join(format!(".{}-{n}.tmp", std::process::id()));
        let copied = copy_hashed(&mut file, &temp, path);
        let (sha256, bytes, head) = match copied {
            Ok(copied) => copied,
            Err(e) => {
                let _ = fs::remove_file(&temp);
                return Err(e);
            }
        };
        let kept = self.keep(&temp, &sha256, bytes);
        let _ = fs::remove_file(&temp);
        kept?;
        let mime = mime_of(&head, &name).to_owned();
        let pixels = dimensions(&self.body(&sha256), &mime);
        if !self.meta(&sha256).exists() {
            let meta = Meta {
                name: name.clone(),
                mime: mime.clone(),
                bytes,
                sha256: sha256.clone(),
                width: pixels.map(|(width, _)| width),
                height: pixels.map(|(_, height)| height),
            };
            write_atomic(&self.meta(&sha256), &serde_json::to_vec(&meta)?)?;
        }
        Ok(self.attachment(name, mime, bytes, sha256, pixels))
    }

    /// Puts the copy where its hash says, unless the same bytes are there.
    fn keep(&self, temp: &Path, sha256: &str, bytes: u64) -> io::Result<()> {
        let body = self.body(sha256);
        if fs::metadata(&body).is_ok_and(|kept| kept.is_file() && kept.len() == bytes) {
            // Added anew: it counts as new for the cleanup (see `gc`), which
            // else could take it before its message is written.
            touch(&body);
            touch(&self.meta(sha256));
            return Ok(());
        }
        if let Some(dir) = body.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::rename(temp, &body)
    }

    fn attachment(
        &self,
        name: String,
        mime: String,
        bytes: u64,
        sha256: String,
        pixels: Option<(u32, u32)>,
    ) -> Attachment {
        Attachment {
            id: format!("b-{sha256}"),
            name,
            mime,
            bytes,
            path: self.body(&sha256).to_string_lossy().into_owned(),
            sha256,
            width: pixels.map(|(width, _)| width),
            height: pixels.map(|(_, height)| height),
        }
    }

    /// The blob of that id, as it was first added. None if there is none.
    pub fn get(&self, id: &str) -> io::Result<Option<Attachment>> {
        if !is_id(id) {
            return Err(invalid(format!(
                "{id:?} is no blob: one is b-<sha256>, as blob add prints it"
            )));
        }
        let sha256 = &id[2..];
        let Ok(kept) = fs::metadata(self.body(sha256)) else {
            return Ok(None);
        };
        let meta = fs::read(self.meta(sha256)).ok();
        let meta = meta.and_then(|text| serde_json::from_slice::<Meta>(&text).ok());
        // Without its note the bytes still say what they are.
        let (name, mime, pixels) = match meta {
            Some(meta) => (
                safe_name(&meta.name),
                meta.mime,
                meta.width.zip(meta.height),
            ),
            None => {
                let mut head = [0; 32];
                let read = File::open(self.body(sha256)).and_then(|mut file| file.read(&mut head));
                let mime = mime_of(&head[..read.unwrap_or(0)], "");
                (format!("file{}", extension_of(mime)), mime.to_owned(), None)
            }
        };
        // A note from before sizes were kept, or none at all.
        let pixels = pixels.or_else(|| dimensions(&self.body(sha256), &mime));
        Ok(Some(self.attachment(
            name,
            mime,
            kept.len(),
            sha256.to_owned(),
            pixels,
        )))
    }

    /// The same blob under another name: what a file with these bytes is
    /// called in the message at hand, when they were kept before as
    /// something else. Its kind is read again, as the name has a say in it.
    pub fn named(&self, attachment: Attachment, name: &str) -> Attachment {
        let name = safe_name(name);
        let mime = mime_of(&self.head(&attachment.sha256), &name).to_owned();
        Attachment {
            name,
            mime,
            ..attachment
        }
    }

    /// The first bytes of what is kept, which say what kind of file it is.
    fn head(&self, sha256: &str) -> Vec<u8> {
        let mut head = [0; 32];
        let read = File::open(self.body(sha256)).and_then(|mut file| file.read(&mut head));
        head[..read.unwrap_or(0)].to_vec()
    }

    /// Where `bot` reads the attachment, by its name. Nothing is made there.
    pub fn place_for(&self, bot: &str, attachment: &Attachment) -> PathBuf {
        let sha256: String = attachment.sha256.chars().take(12).collect();
        let folder = self.inbox.join(bot).join("files").join(sha256);
        folder.join(named_for_harness(attachment))
    }

    /// Gives `bot` the attachment under its name, and returns where. It is a
    /// copy of its own: a bot that changes it changes nothing that is kept.
    /// A copy that no longer has the bytes is made again, and a link that
    /// was put in its place is never followed.
    pub fn give(&self, bot: &str, attachment: &Attachment) -> io::Result<PathBuf> {
        if !is_id(&attachment.id) || attachment.id[2..] != attachment.sha256 {
            return Err(invalid("the attachment names no blob"));
        }
        let body = self.body(&attachment.sha256);
        fs::metadata(&body).map_err(|e| {
            let gone = format!("the file {} is no longer kept: {e}", attachment.name);
            io::Error::new(e.kind(), gone)
        })?;
        validate_bot_id(bot)?;
        let place = self.place_for(bot, attachment);
        create_private_dir(&self.inbox.join(bot))?;
        // The folders on the way are the daemon's to make, not links to elsewhere.
        let files = self.inbox.join(bot).join("files");
        for folder in [Some(files.as_path()), place.parent()] {
            let Some(folder) = folder else { continue };
            real_dir(folder)?;
        }
        copy_to(&body, &place, &attachment.sha256)?;
        Ok(place)
    }

    /// Puts a copy of an image where a window of the app shows it from:
    /// `<app home>/data/bots-images/<sha256>.<ending>`. Returns that path from
    /// the app's home, with `/` between its parts. Only the kinds of image a
    /// chat shows, and of at most [`MAX_VIEW_BYTES`].
    pub fn view(&self, app_home: &Path, attachment: &Attachment) -> io::Result<String> {
        if !is_id(&attachment.id) || attachment.id[2..] != attachment.sha256 {
            return Err(invalid("the attachment names no blob"));
        }
        let ending = extension_of(&attachment.mime);
        if !INLINE_IMAGES.contains(&attachment.mime.as_str()) {
            return Err(invalid(format!(
                "{} is {}, which a chat does not show: only PNG, JPEG, GIF and WebP images are",
                attachment.name, attachment.mime
            )));
        }
        let body = self.body(&attachment.sha256);
        let kept = fs::metadata(&body)?;
        if kept.len() > MAX_VIEW_BYTES {
            return Err(invalid(format!(
                "{} has {}, and the window shows an image of at most {}",
                attachment.name,
                size(kept.len()),
                size(MAX_VIEW_BYTES)
            )));
        }
        if !app_home.is_absolute() || !fs::metadata(app_home).is_ok_and(|home| home.is_dir()) {
            return Err(invalid(format!(
                "{} is not the folder of an app home",
                app_home.display()
            )));
        }
        let mut dir = app_home.to_path_buf();
        for part in VIEW_DIR.split('/') {
            dir.push(part);
            real_dir(&dir)?;
        }
        let name = format!("{}{ending}", attachment.sha256);
        copy_to(&body, &dir.join(&name), &attachment.sha256)?;
        Ok(format!("{VIEW_DIR}/{name}"))
    }
}

impl Blobs {
    /// Puts a copy of a file where the person opens it from, under its own
    /// name and in a folder of its own:
    /// `<app home>/data/bots-files/<sha256>/<name>`. Returns that path from
    /// the app's home, with `/` between its parts, and whether it is of a
    /// kind that is safe to open by a press (see [`OPENED`]): the ending of
    /// its name is one of those, and the bytes do not say otherwise.
    pub fn open(&self, app_home: &Path, attachment: &Attachment) -> io::Result<(String, bool)> {
        if !is_id(&attachment.id) || attachment.id[2..] != attachment.sha256 {
            return Err(invalid("the attachment names no blob"));
        }
        let body = self.body(&attachment.sha256);
        fs::metadata(&body).map_err(|e| {
            let gone = format!("the file {} is no longer kept: {e}", attachment.name);
            io::Error::new(e.kind(), gone)
        })?;
        if !app_home.is_absolute() || !fs::metadata(app_home).is_ok_and(|home| home.is_dir()) {
            return Err(invalid(format!(
                "{} is not the folder of an app home",
                app_home.display()
            )));
        }
        // By what the bytes are under this name, not by what a message says.
        let mime = mime_of(&self.head(&attachment.sha256), &attachment.name);
        let named = Attachment {
            mime: mime.to_owned(),
            ..attachment.clone()
        };
        let name = on_disk(&named_for_harness(&named));
        let mut dir = app_home.to_path_buf();
        for part in FILES_DIR.split('/').chain([attachment.sha256.as_str()]) {
            dir.push(part);
            real_dir(&dir)?;
        }
        copy_to(&body, &dir.join(&name), &attachment.sha256)?;
        let path = format!("{FILES_DIR}/{}/{name}", attachment.sha256);
        Ok((path, opens(&name, mime)))
    }
}

/// What a cleanup removed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GcReport {
    /// Blobs that nothing names any more, and how much they were.
    pub blobs: u64,
    pub blob_bytes: u64,
    /// Copies in the bots' inboxes of files that nothing names any more.
    pub inbox_files: u64,
    pub inbox_bytes: u64,
    /// Blobs that nothing names, but that are too new to be removed yet.
    pub waiting: u64,
}

impl GcReport {
    pub fn files(&self) -> u64 {
        self.blobs + self.inbox_files
    }

    pub fn bytes(&self) -> u64 {
        self.blob_bytes + self.inbox_bytes
    }
}

impl Blobs {
    /// How many blobs nothing in `referenced` names, and how much they come
    /// to with what is kept beside them. Only looks: for `doctor`.
    pub fn unreferenced(&self, referenced: &HashSet<String>) -> io::Result<(u64, u64)> {
        let named: HashSet<&str> = referenced.iter().map(|id| id.strip_prefix("b-").unwrap_or(id)).collect();
        let hash = |name: &str| name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let (mut files, mut bytes) = (0, 0);
        for shelf in list(&self.dir)? {
            let name = shelf.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if name.len() != 2 || !fs::symlink_metadata(&shelf).is_ok_and(|found| found.is_dir()) {
                continue;
            }
            for body in list(&shelf)? {
                let sha256 = body.file_name().unwrap_or_default().to_string_lossy().into_owned();
                if !hash(&sha256) || !sha256.starts_with(&name) || named.contains(sha256.as_str()) {
                    continue;
                }
                let Some(kept) = fs::symlink_metadata(&body).ok().filter(|found| found.is_file()) else { continue };
                let beside = fs::symlink_metadata(self.meta(&sha256)).ok().filter(|found| found.is_file());
                files += 1;
                bytes += kept.len() + beside.map_or(0, |found| found.len());
            }
        }
        Ok((files, bytes))
    }

    /// Removes the files that no chat names any more: the blobs that are
    /// not among `referenced` (ids as `b-<sha256>`, or the hash alone), with
    /// what is kept beside them, and the copies that bots were given of
    /// such files (`inbox/<bot>/files/<12 hex digits>/`). Nothing that was
    /// added or changed within `min_age` goes: a file that was just
    /// attached may not be in its message yet. What is left over from a
    /// copy that a crash interrupted goes with them.
    ///
    /// The caller says what is referenced, and has to be sure of it: a blob
    /// that is not in the set is gone for good.
    pub fn gc(&self, referenced: &HashSet<String>, min_age: Duration) -> io::Result<GcReport> {
        let named: HashSet<&str> = referenced.iter().map(|id| id.strip_prefix("b-").unwrap_or(id)).collect();
        let now = SystemTime::now();
        // Only real folders and files are looked at, and nothing through a link.
        let old = |found: &fs::Metadata| found.modified().ok().and_then(|at| now.duration_since(at).ok()).is_some_and(|age| age >= min_age);
        let hash = |name: &str| name.len() == 64 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        let mut report = GcReport::default();
        let mut waiting: HashSet<String> = HashSet::new();
        for shelf in list(&self.dir)? {
            let found = fs::symlink_metadata(&shelf)?;
            let name = shelf.file_name().unwrap_or_default().to_string_lossy().into_owned();
            // What a copy that was cut short left behind.
            if found.is_file() && name.starts_with('.') && name.ends_with(".tmp") && age_of(&found, now) >= STALE_COPY {
                let _ = fs::remove_file(&shelf);
                continue;
            }
            if !found.is_dir() || name.len() != 2 {
                continue;
            }
            for body in list(&shelf)? {
                let sha256 = body.file_name().unwrap_or_default().to_string_lossy().into_owned();
                if !hash(&sha256) || !sha256.starts_with(&name) || named.contains(sha256.as_str()) {
                    continue;
                }
                let Ok(kept) = fs::symlink_metadata(&body) else { continue };
                if !kept.is_file() {
                    continue;
                }
                let meta = self.meta(&sha256);
                let beside = fs::symlink_metadata(&meta).ok().filter(|found| found.is_file());
                if !old(&kept) || beside.as_ref().is_some_and(|found| !old(found)) {
                    report.waiting += 1;
                    // Its copies wait with it.
                    waiting.insert(sha256[..12].to_owned());
                    continue;
                }
                fs::remove_file(&body)?;
                report.blobs += 1;
                report.blob_bytes += kept.len();
                if let Some(beside) = beside {
                    let _ = fs::remove_file(&meta);
                    report.blob_bytes += beside.len();
                }
            }
            // Gone with its last blob. Not empty: it stays.
            let _ = fs::remove_dir(&shelf);
        }
        // A bot's copies: a folder by the start of the hash, with the file under its name.
        let starts: HashSet<&str> = named.iter().filter_map(|sha256| sha256.get(..12)).collect();
        for bot in list(&self.inbox)? {
            let files = bot.join("files");
            if !fs::symlink_metadata(&bot).is_ok_and(|found| found.is_dir()) || !fs::symlink_metadata(&files).is_ok_and(|found| found.is_dir()) {
                continue;
            }
            for folder in list(&files)? {
                let name = folder.file_name().unwrap_or_default().to_string_lossy().into_owned();
                let is_copy = name.len() == 12 && name.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                let Ok(found) = fs::symlink_metadata(&folder) else { continue };
                if !is_copy || !found.is_dir() || starts.contains(name.as_str()) || waiting.contains(&name) {
                    continue;
                }
                let copies: Vec<(PathBuf, fs::Metadata)> = list(&folder)?.into_iter().filter_map(|path| fs::symlink_metadata(&path).ok().map(|found| (path, found))).collect();
                // By the copies, not the folder: that is as new as the last thing that happened in it.
                if copies.iter().any(|(_, found)| !old(found)) {
                    continue;
                }
                for (path, found) in copies {
                    // A folder, or a link, is not what the daemon put there: it stays, and so does its folder.
                    if found.is_file() && fs::remove_file(&path).is_ok() {
                        report.inbox_files += 1;
                        report.inbox_bytes += found.len();
                    }
                }
                let _ = fs::remove_dir(&folder);
            }
        }
        Ok(report)
    }
}

/// A copy that was not finished within this was cut short.
const STALE_COPY: Duration = Duration::from_secs(60 * 60);

fn age_of(found: &fs::Metadata, now: SystemTime) -> Duration {
    found.modified().ok().and_then(|at| now.duration_since(at).ok()).unwrap_or_default()
}

/// What is in a folder. A missing folder has nothing.
fn list(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut paths = entries.map(|entry| entry.map(|entry| entry.path())).collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    Ok(paths)
}

/// Marks a file as changed just now. Not being able to changes nothing else.
fn touch(path: &Path) {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

/// The ids of blobs (`b-<sha256>`) that a text names anywhere in it.
pub fn ids_in(text: &[u8], into: &mut HashSet<String>) {
    let hex = |b: &u8| b.is_ascii_digit() || (b'a'..=b'f').contains(b);
    let mut at = 0;
    while at + 66 <= text.len() {
        if text[at] == b'b' && text[at + 1] == b'-' && text[at + 2..at + 66].iter().all(hex) {
            // Longer than a hash is something else.
            if text.get(at + 66).is_none_or(|next| !hex(next)) {
                into.insert(String::from_utf8_lossy(&text[at..at + 66]).into_owned());
            }
            at += 66;
        } else {
            at += 1;
        }
    }
}

/// The ids of the blobs that the file at `path` names, read piece by piece.
pub fn ids_in_file(path: &Path, into: &mut HashSet<String>) -> io::Result<()> {
    let mut file = File::open(path)?;
    let mut buffer = vec![0; 256 * 1024];
    // The end of the piece before, so that an id across two pieces is found.
    let mut kept = 0;
    loop {
        let read = file.read(&mut buffer[kept..])?;
        if read == 0 {
            break;
        }
        let have = kept + read;
        ids_in(&buffer[..have], into);
        let tail = have.min(66);
        buffer.copy_within(have - tail..have, 0);
        kept = tail;
    }
    Ok(())
}

/// Whether a file of this name and kind is opened by a press: its ending is
/// one of [`OPENED`], and the kind is the one that ending stands for. A
/// picture's kind is only ever read from its bytes.
pub fn opens(name: &str, mime: &str) -> bool {
    let Some((_, ending)) = name.rsplit_once('.') else {
        return false;
    };
    let ending = ending.to_lowercase();
    OPENED.contains(&ending.as_str()) && by_extension(&ending) == Some(mime)
}

/// A name that every system takes for a file: Windows keeps a few for its
/// devices, whatever comes after a dot.
fn on_disk(name: &str) -> String {
    let stem = name.split('.').next().unwrap_or_default().trim();
    let stem = stem.to_uppercase();
    let numbered = |kind: &str| {
        let digit = stem.strip_prefix(kind);
        digit.is_some_and(|digit| {
            digit.len() == 1 && digit != "0" && digit.as_bytes()[0].is_ascii_digit()
        })
    };
    let device =
        ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str()) || numbered("COM") || numbered("LPT");
    match device {
        true => format!("_{name}"),
        false => name.to_owned(),
    }
}

/// Makes the folder, unless it is there. A link in its place, wherever it
/// leads, is taken away first: what is written below is written here.
fn real_dir(dir: &Path) -> io::Result<()> {
    real_dir_made(dir, |dir| fs::create_dir(dir))
}

/// [`real_dir`], with how the folder is made. Something that appears in its
/// place while it is made is looked at like anything that was there before:
/// it is never taken for the folder unseen.
fn real_dir_made(dir: &Path, make: impl Fn(&Path) -> io::Result<()>) -> io::Result<()> {
    // More than once only while something keeps putting things there.
    for _ in 0..8 {
        match fs::symlink_metadata(dir) {
            Ok(found) if found.is_dir() => return Ok(()),
            Ok(_) => fs::remove_file(dir)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match make(dir) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let error = format!(
        "{} keeps being replaced by something that is no folder",
        dir.display()
    );
    Err(io::Error::new(io::ErrorKind::PermissionDenied, error))
}

/// Whether both are the same file on the disk.
#[cfg(unix)]
fn same_file(one: &fs::Metadata, other: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    one.dev() == other.dev() && one.ino() == other.ino()
}

/// As far as Windows says without more than the standard library asks of
/// it: the same size, made and changed at the same time.
#[cfg(not(unix))]
fn same_file(one: &fs::Metadata, other: &fs::Metadata) -> bool {
    one.len() == other.len()
        && one.modified().ok() == other.modified().ok()
        && one.created().ok() == other.created().ok()
}

/// Opens a file for reading by exactly this name: where the system can say
/// so, never through a link that is in its place.
#[cfg(unix)]
fn open_unlinked(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    // A pipe in its place would otherwise wait for its other end.
    let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
}

#[cfg(not(unix))]
fn open_unlinked(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// The bytes of an image that `bot` was given at `path` (see [`Blobs::give`]),
/// to go into a message. The copy is the bot's own, so by now anything may
/// be there. Only a file of its own is read, no link and nothing larger than
/// an image in a message is, and only bytes that are the ones that were
/// kept (`sha256`) are returned: nothing else that the daemon can read ever
/// goes out this way.
pub fn read_given(path: &Path, sha256: &str) -> io::Result<Vec<u8>> {
    let changed = || invalid("it is no longer the file that was given");
    let found = fs::symlink_metadata(path)?;
    if !found.is_file() || found.len() > MAX_INLINE_IMAGE_BYTES {
        return Err(changed());
    }
    let file = open_unlinked(path)?;
    if !file.metadata()?.is_file() {
        return Err(changed());
    }
    let mut bytes = Vec::new();
    file.take(MAX_INLINE_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let hash = ring::digest::digest(&SHA256, &bytes);
    let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    if bytes.len() as u64 > MAX_INLINE_IMAGE_BYTES || hash != sha256 {
        return Err(changed());
    }
    Ok(bytes)
}

/// Whether the file at `place` is a file of its own with exactly these bytes.
fn is_copy(place: &Path, bytes: u64, sha256: &str) -> bool {
    let Ok(found) = fs::symlink_metadata(place) else {
        return false;
    };
    if !found.is_file() || found.len() != bytes || shared(&found) {
        return false;
    }
    hash_of(place).is_ok_and(|hash| hash == sha256)
}

/// Whether the file has another name somewhere: then it may be the kept
/// bytes themselves, as a link, and writing to it would change them.
#[cfg(unix)]
fn shared(found: &fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::nlink(found) > 1
}

#[cfg(not(unix))]
fn shared(_: &fs::Metadata) -> bool {
    false
}

fn hash_of(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hash = Context::new(&SHA256);
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    let hash = hash.finish();
    Ok(hash.as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

/// Leaves a copy of `body` at `place`, unless one is there. Written beside
/// it first and then moved over whatever is there, which replaces a link
/// and does not follow it.
fn copy_to(body: &Path, place: &Path, sha256: &str) -> io::Result<()> {
    let bytes = fs::metadata(body)?.len();
    if is_copy(place, bytes, sha256) {
        return Ok(());
    }
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = place.parent().unwrap_or(Path::new("."));
    let temp = dir.join(format!(".{}-{n}.tmp", std::process::id()));
    let copied = (|| {
        let mut from = File::open(body)?;
        // Never through something that is there already.
        let _ = fs::remove_file(&temp);
        let mut to = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        io::copy(&mut from, &mut to)?;
        to.sync_all()?;
        drop(to);
        // A folder in its place is in the way of the file.
        if fs::symlink_metadata(place).is_ok_and(|found| found.is_dir()) {
            fs::remove_dir_all(place)?;
        }
        fs::rename(&temp, place)
    })();
    if copied.is_err() {
        let _ = fs::remove_file(&temp);
    }
    copied
}

/// How large an image is, as `(width, height)` in pixels, read from the
/// start of the file for PNG, JPEG, GIF and WebP. None for anything else,
/// and for a file that does not say.
pub fn dimensions(path: &Path, mime: &str) -> Option<(u32, u32)> {
    use std::io::{Seek, SeekFrom};
    let mut file = File::open(path).ok()?;
    let mut head = [0_u8; 32];
    let mut have = 0;
    while have < head.len() {
        match file.read(&mut head[have..]).ok()? {
            0 => break,
            read => have += read,
        }
    }
    let head = &head[..have];
    let be16 = |at: usize| {
        Some(u32::from(u16::from_be_bytes([
            *head.get(at)?,
            *head.get(at + 1)?,
        ])))
    };
    let le16 = |at: usize| {
        Some(u32::from(u16::from_le_bytes([
            *head.get(at)?,
            *head.get(at + 1)?,
        ])))
    };
    let le24 = |at: usize| Some(le16(at)? | u32::from(*head.get(at + 2)?) << 16);
    let pixels = match mime {
        // The first chunk is IHDR: its length, its name, then width and height.
        "image/png" if head.get(12..16) == Some(b"IHDR") => {
            (be16(16)? << 16 | be16(18)?, be16(20)? << 16 | be16(22)?)
        }
        "image/gif" => (le16(6)?, le16(8)?),
        "image/webp" => match head.get(12..16)? {
            // Lossy: a frame tag, a start code, then 14 bits of each.
            b"VP8 " if head.get(23..26) == Some(&[0x9d, 0x01, 0x2a]) => {
                (le16(26)? & 0x3fff, le16(28)? & 0x3fff)
            }
            // Lossless: a signature, then 14 bits of each less one.
            b"VP8L" if head.get(20) == Some(&0x2f) => {
                let bits = le16(21)? | le16(23)? << 16;
                ((bits & 0x3fff) + 1, (bits >> 14 & 0x3fff) + 1)
            }
            // Extended: flags, then 24 bits of each less one.
            b"VP8X" => (le24(24)? + 1, le24(27)? + 1),
            _ => return None,
        },
        "image/jpeg" => {
            // Segments follow each other; the frame's header has the size.
            file.seek(SeekFrom::Start(2)).ok()?;
            let mut found = None;
            for _ in 0..1024 {
                let mut marker = [0_u8; 2];
                file.read_exact(&mut marker).ok()?;
                if marker[0] != 0xff {
                    return None;
                }
                // Fill bytes before a marker.
                while marker[1] == 0xff {
                    file.read_exact(&mut marker[1..]).ok()?;
                }
                let kind = marker[1];
                // Markers without anything after them.
                if kind == 0x01 || (0xd0..=0xd8).contains(&kind) {
                    continue;
                }
                // The image itself begins, or the file ends.
                if kind == 0xd9 || kind == 0xda {
                    return None;
                }
                let mut length = [0_u8; 2];
                file.read_exact(&mut length).ok()?;
                let length = u16::from_be_bytes(length);
                let frame = (0xc0..=0xcf).contains(&kind) && ![0xc4, 0xc8, 0xcc].contains(&kind);
                if frame {
                    let mut size = [0_u8; 5];
                    file.read_exact(&mut size).ok()?;
                    let height = u32::from(u16::from_be_bytes([size[1], size[2]]));
                    let width = u32::from(u16::from_be_bytes([size[3], size[4]]));
                    found = Some((width, height));
                    break;
                }
                let skip = i64::from(length.checked_sub(2)?);
                file.seek(SeekFrom::Current(skip)).ok()?;
            }
            found?
        }
        _ => return None,
    };
    (pixels.0 > 0 && pixels.1 > 0).then_some(pixels)
}

fn too_big(path: &Path, bytes: u64) -> io::Error {
    invalid(format!(
        "{} has {}, and a file in a chat can have at most {}",
        path.display(),
        size(bytes),
        size(MAX_BLOB_BYTES)
    ))
}

/// Copies what `file` has to `temp`, and returns its SHA-256, its length and
/// its first bytes. More than the limit is an error, also for a file that
/// grew since it was looked at.
fn copy_hashed(file: &mut File, temp: &Path, path: &Path) -> io::Result<(String, u64, Vec<u8>)> {
    let mut out = File::create(temp)?;
    let mut hash = Context::new(&SHA256);
    let (mut bytes, mut head) = (0_u64, Vec::new());
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        if bytes > MAX_BLOB_BYTES {
            return Err(too_big(path, bytes));
        }
        if head.len() < 32 {
            let more = (32 - head.len()).min(read);
            head.extend_from_slice(&buffer[..more]);
        }
        hash.update(&buffer[..read]);
        out.write_all(&buffer[..read])?;
    }
    out.sync_all()?;
    let sha256 = hash.finish();
    let sha256 = sha256.as_ref().iter().map(|byte| format!("{byte:02x}"));
    Ok((sha256.collect(), bytes, head))
}

/// A file's name without anything that leads out of a folder or that a
/// system refuses in a name. Never empty, and of a length every system takes.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let odd = |c: char| c.is_control() || "<>:\"|?*".contains(c);
    let name: String = last.chars().map(|c| if odd(c) { '_' } else { c }).collect();
    let name = name.trim().trim_end_matches('.').to_owned();
    if name.is_empty() || name.chars().all(|c| c == '.') {
        return "file".into();
    }
    if name.len() <= MAX_NAME_BYTES {
        return name;
    }
    // The end says what kind of file it is.
    let extension = match name.rsplit_once('.') {
        Some((_, extension)) if extension.len() <= 16 => format!(".{extension}"),
        _ => String::new(),
    };
    let stem = &name[..name.floor_char_boundary(MAX_NAME_BYTES - extension.len())];
    format!("{}{extension}", stem.trim_end_matches('.'))
}

/// The name a harness opens it by: an image whose name does not say which
/// kind it is gets the ending of its kind.
fn named_for_harness(attachment: &Attachment) -> String {
    let name = safe_name(&attachment.name);
    let ending = extension_of(&attachment.mime);
    let said = name.rsplit_once('.').map(|(_, said)| said.to_lowercase());
    let fits = said.is_some_and(|said| by_extension(&said) == Some(attachment.mime.as_str()));
    if ending.is_empty() || fits || !attachment.is_image() {
        return name;
    }
    format!("{name}{ending}")
}

/// What kind of file it is: by its first bytes for the images a chat shows
/// and PDF, and else by the end of its name.
pub fn mime_of(head: &[u8], name: &str) -> &'static str {
    let riff = head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP";
    match head {
        [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, ..] => return "image/png",
        [0xff, 0xd8, 0xff, ..] => return "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => return "image/gif",
        _ if riff => return "image/webp",
        [b'B', b'M', ..] if name.to_lowercase().ends_with(".bmp") => return "image/bmp",
        [b'%', b'P', b'D', b'F', b'-', ..] => return "application/pdf",
        _ => {}
    }
    let extension = name.rsplit_once('.').map(|(_, end)| end.to_lowercase());
    let known = extension.as_deref().and_then(by_extension);
    match known {
        // The name says it is an image that the bytes are not.
        Some(mime) if INLINE_IMAGES.contains(&mime) => UNKNOWN,
        Some(mime) => mime,
        None => UNKNOWN,
    }
}

fn by_extension(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "heic" => "image/heic",
        "tif" | "tiff" => "image/tiff",
        "pdf" => "application/pdf",
        "txt" | "log" | "text" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "csv" => "text/csv",
        "tsv" => "text/tab-separated-values",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "xml" => "application/xml",
        "json" | "jsonl" => "application/json",
        "yaml" | "yml" => "application/yaml",
        "toml" => "application/toml",
        "js" | "mjs" | "ts" | "tsx" | "jsx" | "py" | "rs" | "go" | "java" | "c" | "h" | "cpp"
        | "rb" | "sh" | "swift" | "kt" | "sql" | "diff" | "patch" => "text/plain",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "tar" => "application/x-tar",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "hwp" => "application/x-hwp",
        "hwpx" => "application/hwp+zip",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "ogg" | "oga" => "audio/ogg",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        _ => return None,
    })
}

/// The ending of an image's kind, with its dot; nothing for anything else.
fn extension_of(mime: &str) -> &'static str {
    match mime {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        "application/pdf" => ".pdf",
        _ => "",
    }
}

/// The bytes as base64, as the harnesses take an image in a message.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for three in bytes.chunks(3) {
        let all = [
            three[0],
            three.get(1).copied().unwrap_or(0),
            three.get(2).copied().unwrap_or(0),
        ];
        let bits = u32::from(all[0]) << 16 | u32::from(all[1]) << 8 | u32::from(all[2]);
        for place in 0..4 {
            if place <= three.len() {
                let six = (bits >> (18 - 6 * place)) & 0x3f;
                text.push(ALPHABET[six as usize] as char);
            } else {
                text.push('=');
            }
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: [u8; 12] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];

    fn blobs() -> (tempfile::TempDir, Blobs) {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        let blobs = Blobs::of(&home);
        (tmp, blobs)
    }

    #[test]
    fn the_kind_is_read_from_the_bytes_and_else_from_the_name() {
        assert_eq!(mime_of(&PNG, "shot"), "image/png");
        assert_eq!(mime_of(&PNG, "shot.txt"), "image/png");
        assert_eq!(mime_of(&[0xff, 0xd8, 0xff, 0xe0], "a"), "image/jpeg");
        assert_eq!(mime_of(b"GIF89a....", "a"), "image/gif");
        assert_eq!(mime_of(b"RIFF\0\0\0\0WEBPVP8 ", "a"), "image/webp");
        assert_eq!(mime_of(b"%PDF-1.7", "a"), "application/pdf");
        assert_eq!(mime_of(b"hello", "notes.TXT"), "text/plain");
        assert_eq!(mime_of(b"<svg/>", "a.svg"), "image/svg+xml");
        assert_eq!(mime_of(b"hello", "a.bin"), UNKNOWN);
        // A name alone makes nothing an image that a harness is shown.
        assert_eq!(mime_of(b"hello", "fake.png"), UNKNOWN);
    }

    #[test]
    fn a_name_never_leads_out_of_its_folder() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(r"C:\Users\me\a:b?.png"), "a_b_.png");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("a\nb.txt"), "a_b.txt");
        let long = format!("{}.png", "가".repeat(200));
        let short = safe_name(&long);
        assert!(short.len() <= MAX_NAME_BYTES && short.ends_with(".png"));
    }

    #[test]
    fn base64_is_padded() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn the_same_bytes_are_kept_once_and_given_by_name() {
        let (tmp, blobs) = blobs();
        let (one, two) = (tmp.path().join("one"), tmp.path().join("two.png"));
        fs::write(&one, PNG).unwrap();
        fs::write(&two, PNG).unwrap();
        let first = blobs.add(&one, None).unwrap();
        let second = blobs.add(&two, None).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(first.path, second.path);
        assert_eq!((first.mime.as_str(), first.bytes), ("image/png", 12));
        assert_eq!(
            (first.name.as_str(), second.name.as_str()),
            ("one", "two.png")
        );
        assert!(is_id(&first.id) && first.id[2..] == first.sha256);
        assert_eq!(fs::read(&first.path).unwrap(), PNG);
        // As it was first added.
        assert_eq!(blobs.get(&first.id).unwrap().unwrap(), first);
        assert!(
            blobs
                .get(&format!("b-{}", "0".repeat(64)))
                .unwrap()
                .is_none()
        );
        assert!(blobs.get("../x").is_err());
        // An image is opened by a name that ends as its kind does.
        let place = blobs.give("ada", &first).unwrap();
        assert!(place.ends_with("one.png"), "{}", place.display());
        assert_eq!(fs::read(&place).unwrap(), PNG);
        assert_eq!(blobs.give("ada", &first).unwrap(), place);
        assert!(blobs.give("ada", &second).unwrap().ends_with("two.png"));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_appears_while_a_folder_is_made_is_not_taken_for_it() {
        use std::cell::Cell;
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let elsewhere = tmp.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let dir = tmp.path().join("files");
        // Somebody is quicker, once: a link is there when the folder is made.
        let raced = Cell::new(0);
        real_dir_made(&dir, |dir| {
            raced.set(raced.get() + 1);
            if raced.get() == 1 {
                symlink(&elsewhere, dir).unwrap();
            }
            fs::create_dir(dir)
        })
        .unwrap();
        assert_eq!(raced.get(), 2);
        let made = fs::symlink_metadata(&dir).unwrap();
        assert!(made.is_dir() && !made.file_type().is_symlink());
        // And never, however often it is put there again.
        let other = tmp.path().join("other");
        let again = real_dir_made(&other, |dir| {
            symlink(&elsewhere, dir).unwrap();
            fs::create_dir(dir)
        });
        assert_eq!(again.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(fs::read_dir(&elsewhere).unwrap().next().is_none());
        // A folder that somebody else made in that moment is the folder.
        let third = tmp.path().join("third");
        real_dir_made(&third, |dir| {
            fs::create_dir(dir).unwrap();
            fs::create_dir(dir)
        })
        .unwrap();
        assert!(third.is_dir());
    }

    #[test]
    fn an_image_goes_into_a_message_only_as_the_bytes_that_were_given() {
        let (tmp, blobs) = blobs();
        let from = tmp.path().join("shot.png");
        fs::write(&from, b"\x89PNG\r\n\x1a\nthe picture").unwrap();
        let kept = blobs.add(&from, None).unwrap();
        let given = blobs.give("ada", &kept).unwrap();
        assert_eq!(
            read_given(&given, &kept.sha256).unwrap(),
            b"\x89PNG\r\n\x1a\nthe picture"
        );
        // Another file in its place, as a file or as a link to one.
        let secret = tmp.path().join("secret.txt");
        fs::write(&secret, "hunter2").unwrap();
        fs::write(&given, "something else").unwrap();
        assert!(read_given(&given, &kept.sha256).is_err());
        #[cfg(unix)]
        {
            fs::remove_file(&given).unwrap();
            std::os::unix::fs::symlink(&secret, &given).unwrap();
            let error = read_given(&given, &kept.sha256).unwrap_err().to_string();
            assert!(!error.contains("hunter2"), "{error}");
            // Not even to the kept bytes themselves, or through a folder that is a link.
            fs::remove_file(&given).unwrap();
            std::os::unix::fs::symlink(&kept.path, &given).unwrap();
            assert!(read_given(&given, &kept.sha256).is_err());
            let folder = given.parent().unwrap();
            fs::remove_dir_all(folder).unwrap();
            let planted = tmp.path().join("planted");
            fs::create_dir(&planted).unwrap();
            fs::write(planted.join(given.file_name().unwrap()), "hunter2").unwrap();
            std::os::unix::fs::symlink(&planted, folder).unwrap();
            assert!(read_given(&given, &kept.sha256).is_err());
        }
        // Given again, it is the picture again.
        let given = blobs.give("ada", &kept).unwrap();
        assert!(read_given(&given, &kept.sha256).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_a_bot_names_is_copied_only_by_a_name_without_links() {
        use std::os::unix::fs::symlink;
        let (tmp, blobs) = blobs();
        let tmp = tmp.path().canonicalize().unwrap();
        let work = tmp.join("work");
        fs::create_dir(&work).unwrap();
        fs::write(work.join("mine.txt"), "mine").unwrap();
        let secret = tmp.join("secret.txt");
        fs::write(&secret, "hunter2").unwrap();
        assert_eq!(
            blobs
                .add_unlinked(&work.join("mine.txt"), None)
                .unwrap()
                .bytes,
            4
        );
        // A link where the file was, or on the way to it.
        symlink(&secret, work.join("link.txt")).unwrap();
        assert!(blobs.add_unlinked(&work.join("link.txt"), None).is_err());
        let aside = tmp.join("aside");
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("mine.txt"), "hunter2").unwrap();
        symlink(&aside, work.join("sub")).unwrap();
        let error = blobs
            .add_unlinked(&work.join("sub/mine.txt"), None)
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        // The person's own way of adding a file follows a link, as before.
        assert_eq!(blobs.add(&work.join("link.txt"), None).unwrap().bytes, 7);
    }

    #[test]
    fn only_files_of_a_size_are_taken() {
        let (tmp, blobs) = blobs();
        assert!(blobs.add(tmp.path(), None).is_err());
        assert!(blobs.add(&tmp.path().join("none"), None).is_err());
        let big = tmp.path().join("big");
        let file = File::create(&big).unwrap();
        file.set_len(MAX_BLOB_BYTES + 1).unwrap();
        let error = blobs.add(&big, None).unwrap_err().to_string();
        assert!(error.contains("at most"), "{error}");
        // Nothing of it stays behind.
        let left = fs::read_dir(blobs.dir()).map_or(0, |dir| dir.count());
        assert_eq!(left, 0);
    }
    #[test]
    fn a_cleanup_removes_only_what_nothing_names_and_is_old_enough() {
        let (tmp, blobs) = blobs();
        let add = |name: &str, text: &str| {
            let file = tmp.path().join(name);
            fs::write(&file, text).unwrap();
            blobs.add(&file, None).unwrap()
        };
        let (kept, orphan, fresh) = (add("kept.txt", "kept"), add("orphan.txt", "orphan"), add("fresh.txt", "fresh"));
        for attachment in [&kept, &orphan, &fresh] {
            blobs.give("ada", attachment).unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(3 * 60 * 60);
        let age = |path: &Path| fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(long_ago).unwrap();
        for attachment in [&kept, &orphan] {
            age(&blobs.body(&attachment.sha256));
            age(&blobs.meta(&attachment.sha256));
            age(&blobs.place_for("ada", attachment));
        }
        // A copy that a crash cut short long ago, and something that is not the daemon's.
        let cut_short = blobs.dir().join(".999-0.tmp");
        fs::write(&cut_short, "half").unwrap();
        age(&cut_short);
        let other = blobs.dir().join("README");
        fs::write(&other, "not a blob").unwrap();
        age(&other);
        let referenced: HashSet<String> = [kept.id.clone()].into();
        let hour = Duration::from_secs(60 * 60);
        let report = blobs.gc(&referenced, hour).unwrap();
        assert_eq!((report.blobs, report.inbox_files, report.waiting), (1, 1, 1));
        assert_eq!(report.inbox_bytes, 6);
        assert!(report.blob_bytes > 6 && report.files() == 2 && report.bytes() == report.blob_bytes + 6);
        // What is named stays with its copy, what is new stays for now, and the orphan is gone with both.
        assert!(blobs.get(&kept.id).unwrap().is_some() && blobs.place_for("ada", &kept).exists());
        assert!(blobs.get(&fresh.id).unwrap().is_some() && blobs.place_for("ada", &fresh).exists());
        assert!(blobs.get(&orphan.id).unwrap().is_none());
        assert!(!blobs.body(&orphan.sha256).exists() && !blobs.meta(&orphan.sha256).exists());
        assert!(!blobs.place_for("ada", &orphan).parent().unwrap().exists());
        assert!(!cut_short.exists() && other.exists());
        // The same bytes added again count as new, however old the blob was.
        age(&blobs.body(&fresh.sha256));
        age(&blobs.meta(&fresh.sha256));
        age(&blobs.place_for("ada", &fresh));
        add("fresh-again.txt", "fresh");
        assert_eq!(blobs.gc(&referenced, hour).unwrap(), GcReport { waiting: 1, ..GcReport::default() });
        // With no age asked for, it goes at once. The hash alone names a blob as well.
        let by_hash: HashSet<String> = [kept.sha256.clone()].into();
        let report = blobs.gc(&by_hash, Duration::ZERO).unwrap();
        assert_eq!((report.blobs, report.inbox_files, report.waiting), (1, 1, 0));
        assert!(blobs.get(&kept.id).unwrap().is_some() && blobs.place_for("ada", &kept).exists());
        // A second time there is nothing left to remove.
        assert_eq!(blobs.gc(&by_hash, Duration::ZERO).unwrap(), GcReport::default());
        // A home without blobs has nothing to clean.
        let empty = tempfile::tempdir().unwrap();
        let none = Blobs::of(&BotHome::at(empty.path()).unwrap());
        assert_eq!(none.gc(&HashSet::new(), Duration::ZERO).unwrap(), GcReport::default());
    }

    #[test]
    fn the_blobs_a_text_names_are_found_also_across_pieces() {
        let id = format!("b-{}", "0123456789abcdef".repeat(4));
        let mut found = HashSet::new();
        ids_in(format!("{{\"id\":\"{id}\",\"x\":\"b-123\",\"y\":\"{id}0\"}}").as_bytes(), &mut found);
        assert_eq!(found, [id.clone()].into());
        // In a file that is read in pieces: one id lies across the end of the first piece.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("log.jsonl");
        let other = format!("b-{}", "f".repeat(64));
        let filler = "x".repeat(256 * 1024 - 30);
        fs::write(&path, format!("{filler}{id} and {other}\n")).unwrap();
        let mut found = HashSet::new();
        ids_in_file(&path, &mut found).unwrap();
        assert_eq!(found, [id, other].into());
    }

}
