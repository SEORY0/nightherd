//! A browser for each bot: a Chrome of its own, on a profile of its own
//! under `.state/browser/<bot>/`, driven over the DevTools protocol.
//!
//! - The person's own browser and its profile are never touched.
//! - Only `http://` and `https://` pages are opened (see [`safety`]).
//! - What a page says is handed on as untrusted data, in a frame that says so.
//! - A bot does not type into fields for passwords, codes or cards. For
//!   those, and whenever a page wants the person, the browser is handed
//!   over: the person acts on it through screenshots, and the bot gets it
//!   back with what they signed into kept in the profile.
//! - One driver at a time: what is done with a bot's browser is done one
//!   after the other, and only one browser has a window on the screen.
//!
//! Who may do what is not decided here but by the caller: the `handover_*`
//! calls are the person's, and a click or an upload that needs their word
//! is looked at with [`BrowserManager::inspect_element`] before it is done.
//!
//! What is not followed: pages in frames, and tabs that a page opens by
//! itself. A link that would open a new tab opens in the same one.

pub mod cdp;
pub mod safety;

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::blobs::{Attachment, Blobs};
use crate::paths::{BotHome, validate_bot_id};
use crate::{random, time};
use cdp::{CdpClient, ChromeProcess, Launch};

/// How much of a page's text a bot reads at once.
pub const MAX_PAGE_TEXT_BYTES: usize = 16 * 1024;
/// How many of a page's links, buttons and fields are listed.
pub const MAX_ELEMENTS: usize = 40;
/// How much a bot types into one field.
pub const MAX_TYPED_CHARS: usize = 10_000;
const MAX_SELECTOR_BYTES: usize = 500;
const MAX_REASON_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 300;
const MAX_HISTORY_URL_CHARS: usize = 2_000;
/// The history is cut down to its newest lines when it got this large.
const MAX_HISTORY_BYTES: u64 = 512 * 1024;
const KEPT_HISTORY_LINES: usize = 1_000;
const MAX_DOWNLOADS_LISTED: usize = 200;
/// How long a page has to load.
const LOAD: Duration = Duration::from_secs(15);
/// How long a page has to come to rest after a click.
const SETTLE: Duration = Duration::from_secs(10);

/// Helpers that every script starts with. They run in a world of their
/// own (see `Live::world`), where the page cannot have changed what
/// `document.querySelector` or an array does. Attributes are read with
/// `getAttribute`: a form's `id` or `action` may be a field of that name.
const PRELUDE: &str = r#"
const cut = (s, n) => { s = String(s == null ? '' : s).replace(/\s+/g, ' ').trim(); return s.length > n ? s.slice(0, n) : s; };
const attr = (el, name) => cut(el.getAttribute(name) || '', 200);
const find = selector => { try { return document.querySelector(selector); } catch (e) { return null; } };
const visible = el => {
  if (!el.getClientRects().length) return false;
  const style = getComputedStyle(el);
  return style.visibility !== 'hidden' && style.display !== 'none';
};
const unique = selector => { try { return document.querySelectorAll(selector).length === 1; } catch (e) { return false; } };
const pathOf = el => {
  const parts = [];
  for (let node = el; node && node.nodeType === 1 && node !== document.documentElement; node = node.parentElement) {
    const id = node.getAttribute('id');
    if (id && unique('#' + CSS.escape(id))) { parts.unshift('#' + CSS.escape(id)); break; }
    if (node === document.body) { parts.unshift('body'); break; }
    let nth = 1;
    for (let before = node.previousElementSibling; before; before = before.previousElementSibling) {
      if (before.localName === node.localName) nth++;
    }
    parts.unshift(CSS.escape(node.localName) + ':nth-of-type(' + nth + ')');
  }
  return parts.join(' > ');
};
const labelOf = el => {
  let said = attr(el, 'aria-label');
  if (!said) {
    const ids = (el.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean);
    said = cut(ids.map(id => { const named = document.getElementById(id); return named ? named.textContent : ''; }).join(' '), 200);
  }
  if (!said && el.labels && el.labels.length) said = cut(el.labels[0].textContent, 200);
  if (!said) { const around = el.closest('label'); if (around) said = cut(around.textContent, 200); }
  if (!said) said = attr(el, 'title') || attr(el, 'alt');
  return said;
};
// What a click on an element sets off: the button or link it is part of, or the field its label is for.
const actual = el => {
  const near = el.closest('button, a[href], input, select, textarea, [role="button"], [role="link"]');
  if (near) return near;
  const label = el.closest('label');
  return (label && label.control) || el;
};
const describe = (given, selector) => {
  const el = actual(given);
  const tag = el.localName;
  let type = (el.getAttribute('type') || '').toLowerCase();
  const form = el.form instanceof HTMLFormElement ? el.form : null;
  if (tag === 'button') type = type === '' || type === 'submit' ? (form ? 'submit' : 'button') : type;
  if (tag === 'input' && !type) type = 'text';
  const pressed = tag === 'input' && ['submit', 'button', 'reset', 'image'].includes(type);
  let text = '';
  if (tag === 'input') text = pressed ? attr(el, 'value') : '';
  else if (tag === 'select') text = cut(el.selectedOptions && el.selectedOptions[0] ? el.selectedOptions[0].textContent : '', 120);
  else if (tag !== 'textarea') text = cut(el.innerText || el.textContent, 120);
  let field = '';
  if (tag === 'textarea') field = 'text';
  else if (tag === 'select') field = 'select';
  else if (tag === 'input') {
    if (type === 'file') field = 'file';
    else if (!pressed && !['checkbox', 'radio', 'hidden', 'range', 'color'].includes(type)) field = 'text';
  } else if (el.isContentEditable) field = 'rich';
  const link = el.closest('a[href]');
  let action = '';
  if (form) {
    try { action = new URL(el.getAttribute('formaction') || form.getAttribute('action') || '', document.baseURI).href; } catch (e) {}
  }
  return {
    selector, tag, type, text, field,
    label: labelOf(el),
    name: attr(el, 'name'),
    id: attr(el, 'id'),
    autocomplete: attr(el, 'autocomplete').toLowerCase(),
    placeholder: attr(el, 'placeholder'),
    href: link ? cut(link.href, 500) : '',
    form_action: cut(action, 500),
    disabled: el.disabled === true || el.getAttribute('aria-disabled') === 'true',
    visible: visible(given),
  };
};
"#;

const PLACE_JS: &str =
    "return { url: location.href, title: cut(document.title, 300), ready: document.readyState };";

const READ_JS: &str = r#"
const nodes = Array.from(document.querySelectorAll(
  'a[href], button, input, select, textarea, summary, [role="button"], [role="link"], [role="tab"], [role="menuitem"], [role="checkbox"], [contenteditable=""], [contenteditable="true"]'));
const elements = [];
let more = 0;
for (const el of nodes) {
  if (el.localName === 'input' && (el.getAttribute('type') || '').toLowerCase() === 'hidden') continue;
  if (!visible(el)) continue;
  if (elements.length >= args.max) { more++; continue; }
  elements.push(describe(el, pathOf(el)));
}
const text = document.body ? String(document.body.innerText || '') : '';
return { url: location.href, title: cut(document.title, 300), text: text.slice(0, args.chars), elements, more };
"#;

const INSPECT_JS: &str = r#"
const el = find(args.selector);
return el ? describe(el, args.selector) : null;
"#;

/// A click that goes to the element that was named and to no other:
/// whatever lies over it on the page does not get it.
const CLICK_JS: &str = r#"
const el = find(args.selector);
if (!el) return { error: 'missing' };
const target = actual(el);
if (target.disabled === true) return { error: 'disabled' };
// A new tab would be a page that nobody drives.
const link = el.closest('a[target]');
if (link) link.setAttribute('target', '_self');
if (target.form instanceof HTMLFormElement && target.form.getAttribute('target')) target.form.setAttribute('target', '_self');
if (target.getAttribute('formtarget')) target.removeAttribute('formtarget');
el.scrollIntoView({ block: 'center', inline: 'center' });
const box = el.getBoundingClientRect();
const at = { bubbles: true, cancelable: true, composed: true, view: window, clientX: box.left + box.width / 2, clientY: box.top + box.height / 2, button: 0 };
const pointer = { ...at, pointerId: 1, pointerType: 'mouse', isPrimary: true };
el.dispatchEvent(new PointerEvent('pointerdown', { ...pointer, buttons: 1 }));
el.dispatchEvent(new MouseEvent('mousedown', { ...at, buttons: 1 }));
if (el instanceof HTMLElement) el.focus();
el.dispatchEvent(new PointerEvent('pointerup', pointer));
el.dispatchEvent(new MouseEvent('mouseup', at));
if (el instanceof HTMLElement) HTMLElement.prototype.click.call(el);
else el.dispatchEvent(new MouseEvent('click', at));
return { ok: true };
"#;

/// Puts a text into the field that was named, as the page's own scripts
/// see it typed. Never into a password field.
const TYPE_JS: &str = r#"
const el = find(args.selector);
if (!el) return { error: 'missing' };
const tag = el.localName;
const type = (el.getAttribute('type') || '').toLowerCase();
if (tag === 'input' && type === 'password') return { error: 'password' };
if (el.disabled === true || el.readOnly === true) return { error: 'disabled' };
if (tag === 'select') {
  const want = args.text.trim().toLowerCase();
  const option = Array.from(el.options).find(o => String(o.value).toLowerCase() === want || cut(o.textContent, 500).toLowerCase() === want);
  if (!option) return { error: 'option' };
  Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(el, option.value);
} else if (tag === 'input' || tag === 'textarea') {
  el.focus();
  const kind = tag === 'textarea' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
  Object.getOwnPropertyDescriptor(kind, 'value').set.call(el, args.text);
} else if (el.isContentEditable) {
  el.focus();
  const all = document.createRange();
  all.selectNodeContents(el);
  const chosen = getSelection();
  chosen.removeAllRanges();
  chosen.addRange(all);
  document.execCommand('insertText', false, args.text);
} else {
  return { error: 'field' };
}
if (!el.isContentEditable) {
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
}
if (args.submit && el.form instanceof HTMLFormElement) {
  HTMLFormElement.prototype.requestSubmit.call(el.form);
  return { ok: true, submitted: true };
}
return { ok: true, submitted: false };
"#;

const FOCUS_JS: &str = r#"
const el = find(args.selector);
if (!el) return false;
el.scrollIntoView({ block: 'center', inline: 'center' });
if (el instanceof HTMLElement) el.focus();
if (typeof el.select === 'function') { try { el.select(); } catch (e) {} }
return true;
"#;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why.into())
}

fn denied(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, why.into())
}

fn missing(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, why.into())
}

fn now() -> String {
    time::rfc3339(time::now_ms())
}

fn chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The text up to `max` bytes, and whether something was left off.
fn bytes(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

fn selector(selector: &str) -> io::Result<&str> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(invalid(
            "no selector: name an element of the page, as `browser read` lists them",
        ));
    }
    if selector.len() > MAX_SELECTOR_BYTES {
        return Err(invalid(format!(
            "the selector is longer than {MAX_SELECTOR_BYTES} bytes"
        )));
    }
    Ok(selector)
}

/// Standard base64, as the protocol sends a screenshot.
pub(crate) fn base64_decode(text: &str) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut held, mut bits) = (0u32, 0u8);
    for byte in text.bytes() {
        let six = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "not base64")),
        };
        held = (held << 6) | u32::from(six);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// A folder that only the person's account reads: cookies are in it.
fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// How the browsers of a home are run.
#[derive(Clone, Debug, Default)]
pub struct BrowserOptions {
    /// The Chrome to use, instead of the one that is found (see [`cdp::find_chrome`]).
    pub chrome: Option<PathBuf>,
    /// With a window on the person's screen. Then only one bot has a browser open at a time.
    pub headed: bool,
}

/// Where the browser is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub url: String,
    /// The page's own word: untrusted.
    pub title: String,
    pub domain: String,
}

/// What `open` tells.
#[derive(Clone, Debug, Serialize)]
pub struct Opened {
    #[serde(flatten)]
    pub place: Place,
    /// The beginning of what the page shows, framed as untrusted data.
    pub page_hint: String,
    /// The address was a file, which is among the downloads now, and the page stayed.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub download: bool,
}

/// A link, button or field of a page, by what the page says of it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Element {
    /// What to name it by in a click or when typing.
    pub selector: String,
    pub tag: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub text: String,
    pub label: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub autocomplete: String,
    #[serde(default)]
    pub placeholder: String,
    #[serde(default)]
    pub href: String,
    /// Where the form it belongs to is sent.
    #[serde(default)]
    pub form_action: String,
    /// What can be put into it: `text`, `select`, `rich`, `file`, or nothing.
    #[serde(default)]
    pub field: String,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub visible: bool,
    /// The kind of secret it takes: a bot does not type into it (see [`safety::is_sensitive_input`]).
    #[serde(default)]
    pub sensitive: Option<String>,
    /// What a click on it may set off that the person allows first (see [`safety::is_risky_action`]).
    #[serde(default)]
    pub risky: Option<String>,
}

impl Element {
    fn judged(mut self) -> Self {
        let field = matches!(self.field.as_str(), "text" | "rich" | "select");
        self.sensitive = (self.field == "text" || self.field == "rich")
            .then(|| {
                safety::is_sensitive_input(
                    &self.kind,
                    &self.name,
                    &self.id,
                    &self.autocomplete,
                    &self.placeholder,
                    &self.label,
                )
            })
            .flatten()
            .map(str::to_owned);
        // A click into a field only puts the cursor there.
        self.risky = (!field)
            .then(|| {
                safety::is_risky_action(&self.tag, &self.kind, &self.text, &self.label, &self.href)
            })
            .flatten()
            .map(str::to_owned);
        self
    }

    /// What the element was when it was looked at. A click that the
    /// person allowed is for the element with this, and not for what the
    /// page put in its place meanwhile (see [`BrowserManager::click_inspected`]).
    pub fn fingerprint(&self) -> String {
        json!([
            self.tag,
            self.kind,
            self.text,
            self.label,
            self.name,
            self.href,
            self.form_action,
            self.field
        ])
        .to_string()
    }

    fn line(&self) -> String {
        let mut line = format!("- {} <{}", json!(self.selector), self.tag);
        if !self.kind.is_empty() {
            line.push_str(&format!(" type={}", self.kind));
        }
        line.push('>');
        for (name, value) in [
            ("text", &self.text),
            ("label", &self.label),
            ("placeholder", &self.placeholder),
            ("href", &self.href),
        ] {
            if !value.is_empty() {
                line.push_str(&format!(" {name}={}", json!(value)));
            }
        }
        if self.disabled {
            line.push_str(" (disabled)");
        }
        if let Some(kind) = &self.sensitive {
            line.push_str(&format!(" (sensitive: {kind})"));
        }
        if let Some(kind) = &self.risky {
            line.push_str(&format!(" (risky: {kind})"));
        }
        line
    }
}

/// What `read` tells.
#[derive(Clone, Debug, Serialize)]
pub struct PageRead {
    #[serde(flatten)]
    pub place: Place,
    /// The page's text and its elements, framed as untrusted data: this is what a bot reads.
    pub page: String,
    /// The elements again, for whoever shows or checks them. As untrusted as the rest.
    pub elements: Vec<Element>,
    /// How many more elements there are than were listed.
    pub more_elements: usize,
    /// The text was longer than what is given.
    pub truncated: bool,
}

/// What a click or typing tells.
#[derive(Clone, Debug, Serialize)]
pub struct Acted {
    #[serde(flatten)]
    pub place: Place,
    /// How many dialogs the page opened (`alert`, `confirm`) that were dismissed.
    #[serde(skip_serializing_if = "is_zero")]
    pub dialogs_dismissed: usize,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// What `screenshot` tells.
#[derive(Clone, Debug, Serialize)]
pub struct Shot {
    pub blob_id: String,
    pub bytes: u64,
    pub url: String,
    pub title: String,
    #[serde(skip)]
    pub attachment: Attachment,
}

/// A file that the browser downloaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Download {
    pub name: String,
    pub size: u64,
    pub path: String,
    pub modified_at: String,
}

/// The browser is with the person, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Handover {
    pub id: String,
    /// The bot's word for what the person is to do.
    pub reason: String,
    pub url: String,
    pub title: String,
    /// The newest picture of the page.
    pub screenshot_blob: String,
    pub started_at: String,
}

/// What the person does with a browser that was handed over to them.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HandoverAction {
    /// On an element, or at a point of the picture, in the page's own pixels from its top left.
    Click {
        #[serde(default)]
        selector: Option<String>,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
    },
    /// Into an element, or where the cursor is. Also into a password field: it is the person who types.
    Type {
        text: String,
        #[serde(default)]
        selector: Option<String>,
        /// With Enter after it.
        #[serde(default)]
        submit: bool,
    },
    /// One key: Enter, Tab, Backspace, Delete, Escape, Space, an arrow, PageUp, PageDown, Home or End.
    Key {
        key: String,
    },
    /// Down by so many pixels, or up.
    Scroll {
        dy: f64,
    },
    Navigate {
        url: String,
    },
    /// Nothing but a new picture.
    Refresh,
}

/// What the person sees of a browser that is theirs for now.
#[derive(Clone, Debug, Serialize)]
pub struct HandoverView {
    pub handover: Handover,
    #[serde(flatten)]
    pub place: Place,
    pub screenshot_blob: String,
    /// How large the page is on the picture, in its own pixels: a click is in these.
    pub viewport: (u32, u32),
}

/// What `handover_done` tells.
#[derive(Clone, Debug, Serialize)]
pub struct Returned {
    #[serde(flatten)]
    pub place: Place,
    pub screenshot_blob: String,
}

/// One line of a bot's `history.jsonl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Visit {
    pub at: String,
    pub url: String,
    pub domain: String,
    pub title: String,
    /// `open`, `click`, `type`, `upload`, `screenshot`, `handover_start`, `handover`, `handover_done`.
    pub action: String,
    #[serde(default)]
    pub screenshot_blob: Option<String>,
}

/// How a bot's browser is.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Status {
    pub bot: String,
    pub running: bool,
    pub headed: bool,
    /// Chrome's own sandbox is around the pages.
    pub sandboxed: bool,
    pub pid: Option<u32>,
    pub url: String,
    pub title: String,
    pub domain: String,
    pub last_screenshot: Option<String>,
    pub handover: Option<Handover>,
    pub opened_at: Option<String>,
    pub last_action_at: Option<String>,
}

/// Who has the one window on the screen.
#[derive(Default)]
struct Screen(Mutex<Option<String>>);

impl Screen {
    fn claim(&self, bot: &str) -> io::Result<()> {
        let mut holder = lock(&self.0);
        match holder.as_deref() {
            Some(other) if other != bot => Err(io::Error::other(format!(
                "the screen is in use by the browser of {other}: only one browser has a window at a time. Close that one first"
            ))),
            _ => {
                *holder = Some(bot.to_owned());
                Ok(())
            }
        }
    }

    fn release(&self, bot: &str) {
        let mut holder = lock(&self.0);
        if holder.as_deref() == Some(bot) {
            *holder = None;
        }
    }
}

/// A browser that runs.
struct Live {
    cdp: CdpClient,
    chrome: ChromeProcess,
    headed: bool,
    /// The context of the scripts' own world in the page that is open, once it was made.
    world: Option<u64>,
    place: Place,
    last_screenshot: Option<String>,
    handover: Option<Handover>,
    opened_at: String,
    last_action_at: String,
}

impl Live {
    fn start(bin: &Path, profile: &Path, downloads: &Path, headed: bool) -> io::Result<Self> {
        let chrome = ChromeProcess::spawn(&Launch {
            bin,
            profile,
            headed,
        })?;
        let mut cdp = CdpClient::connect(chrome.port())?;
        cdp.call("Page.enable", json!({}))?;
        let folder = downloads.to_string_lossy();
        let whole = cdp.call(
            "Browser.setDownloadBehavior",
            json!({ "behavior": "allow", "downloadPath": folder }),
        );
        if whole.is_err() {
            cdp.call(
                "Page.setDownloadBehavior",
                json!({ "behavior": "allow", "downloadPath": folder }),
            )?;
        }
        let at = now();
        Ok(Self {
            cdp,
            chrome,
            headed,
            world: None,
            place: Place {
                url: "about:blank".to_owned(),
                ..Place::default()
            },
            last_screenshot: None,
            handover: None,
            opened_at: at.clone(),
            last_action_at: at,
        })
    }

    fn gone(&mut self) -> bool {
        self.cdp.broken() || self.chrome.exited()
    }

    /// A world for the scripts in the page that is open now: the DOM is
    /// the page's, but nothing that the page's own scripts did to the
    /// language is seen there.
    fn make_world(&mut self) -> io::Result<u64> {
        let tree = self.cdp.call("Page.getFrameTree", json!({}))?;
        let frame = tree["frameTree"]["frame"]["id"]
            .as_str()
            .ok_or_else(|| io::Error::other("the browser has no page"))?
            .to_owned();
        let made = self.cdp.call(
            "Page.createIsolatedWorld",
            json!({ "frameId": frame, "worldName": "nightherd" }),
        )?;
        let context = made["executionContextId"]
            .as_u64()
            .ok_or_else(|| io::Error::other("the browser made no world for the scripts"))?;
        self.world = Some(context);
        Ok(context)
    }

    /// Runs `body` in the page, with the helpers and `args`, and gives what it returns.
    fn run(&mut self, body: &str, args: Value, gesture: bool) -> io::Result<Value> {
        let expression = format!("(() => {{ {PRELUDE}\nconst args = {args};\n{body}\n}})()");
        let mut tries = 0;
        loop {
            tries += 1;
            let context = match self.world {
                Some(context) => Ok(context),
                None => self.make_world(),
            };
            let answer = context.and_then(|context| {
                let params = json!({ "expression": expression, "contextId": context, "returnByValue": true, "userGesture": gesture });
                self.cdp.call("Runtime.evaluate", params)
            });
            match answer {
                Ok(answer) => {
                    if let Some(thrown) = answer.get("exceptionDetails") {
                        let said = thrown["exception"]["description"]
                            .as_str()
                            .or(thrown["text"].as_str())
                            .unwrap_or("it failed");
                        return Err(io::Error::other(format!(
                            "the page's script failed: {}",
                            chars(said, 300)
                        )));
                    }
                    return Ok(answer["result"]["value"].clone());
                }
                // The page went on to another one: its world went with it.
                Err(e) if tries < 8 && e.kind() == io::ErrorKind::Other && world_is_gone(&e) => {
                    self.world = None;
                    thread::sleep(Duration::from_millis(100));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Where the browser is now, and whether the page is loaded.
    fn look(&mut self) -> io::Result<bool> {
        let seen = self.run(PLACE_JS, json!({}), false)?;
        let url = seen["url"].as_str().unwrap_or_default().to_owned();
        self.place = Place {
            domain: safety::domain_of(&url),
            title: chars(seen["title"].as_str().unwrap_or_default(), MAX_TITLE_CHARS),
            url,
        };
        Ok(seen["ready"] == "complete")
    }

    /// Waits until the page is loaded and stays where it is, but not longer than `wait`.
    fn settle(&mut self, wait: Duration) -> io::Result<()> {
        let deadline = Instant::now() + wait;
        let mut before: Option<String> = None;
        loop {
            let ready = self.look()?;
            if ready && before.as_deref() == Some(self.place.url.as_str()) {
                break;
            }
            before = ready.then(|| self.place.url.clone());
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(120));
        }
        self.keep_to_the_web()
    }

    /// A page that is not of the web does not stay open, however the browser got there.
    fn keep_to_the_web(&mut self) -> io::Result<()> {
        if safety::allowed_location(&self.place.url) {
            return Ok(());
        }
        let was = std::mem::take(&mut self.place);
        let failed = was.url.starts_with("chrome-error:");
        let _ = self
            .cdp
            .call("Page.navigate", json!({ "url": "about:blank" }));
        self.world = None;
        self.place.url = "about:blank".to_owned();
        Err(if failed {
            io::Error::other("the page could not be loaded")
        } else {
            let scheme = was.url.split(':').next().unwrap_or_default();
            denied(format!(
                "the browser left the web for a {scheme}: page, which a bot's browser does not show. It is at an empty page now"
            ))
        })
    }

    /// Goes to a web address. Whether it was a file, which is downloaded while the page stays.
    fn navigate(&mut self, url: &str) -> io::Result<bool> {
        let went = self.cdp.call_within(
            "Page.navigate",
            json!({ "url": url }),
            Duration::from_secs(40),
        )?;
        self.world = None;
        let download = match went["errorText"].as_str() {
            None | Some("") => false,
            // What is downloaded is not shown: the page that was open stays.
            Some("net::ERR_ABORTED") => true,
            Some(error) => {
                let _ = self.settle(Duration::from_secs(2));
                return Err(io::Error::other(format!(
                    "cannot open {}: {error}",
                    safety::domain_of(url)
                )));
            }
        };
        self.settle(LOAD)?;
        Ok(download)
    }

    fn inspect(&mut self, selector: &str) -> io::Result<Element> {
        let found = self.run(INSPECT_JS, json!({ "selector": selector }), false)?;
        if found.is_null() {
            return Err(missing(format!(
                "no element of the page matches {selector:?}: read the page again for its elements"
            )));
        }
        let element: Element = serde_json::from_value(found).map_err(io::Error::other)?;
        Ok(element.judged())
    }

    fn click(&mut self, selector: &str) -> io::Result<()> {
        let went = self.run(CLICK_JS, json!({ "selector": selector }), true)?;
        match went["error"].as_str() {
            None => Ok(()),
            Some("disabled") => Err(invalid(format!(
                "{selector:?} is disabled: it cannot be clicked now"
            ))),
            Some(_) => Err(missing(format!(
                "no element of the page matches {selector:?}: read the page again for its elements"
            ))),
        }
    }

    fn press(&mut self, key: &str) -> io::Result<()> {
        let Some((key, code, number, text)) = known_key(key) else {
            return Err(invalid(format!(
                "{key:?} is not a key that can be pressed: Enter, Tab, Backspace, Delete, Escape, Space, ArrowUp, ArrowDown, ArrowLeft, ArrowRight, PageUp, PageDown, Home or End"
            )));
        };
        let mut down = json!({
            "type": if text.is_empty() { "rawKeyDown" } else { "keyDown" },
            "key": key, "code": code, "windowsVirtualKeyCode": number, "nativeVirtualKeyCode": number,
        });
        if !text.is_empty() {
            down["text"] = json!(text);
        }
        self.cdp.call("Input.dispatchKeyEvent", down)?;
        self.cdp.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "key": key, "code": code, "windowsVirtualKeyCode": number, "nativeVirtualKeyCode": number }),
        )?;
        Ok(())
    }

    /// A click of the mouse at a point of the page, as the person makes it.
    fn click_at(&mut self, x: f64, y: f64) -> io::Result<()> {
        if !(x.is_finite()
            && y.is_finite()
            && (0.0..=20_000.0).contains(&x)
            && (0.0..=20_000.0).contains(&y))
        {
            return Err(invalid("the point to click is not on the page"));
        }
        for (kind, buttons) in [("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)] {
            let event = json!({ "type": kind, "x": x, "y": y, "button": if kind == "mouseMoved" { "none" } else { "left" }, "buttons": buttons, "clickCount": if kind == "mouseMoved" { 0 } else { 1 } });
            self.cdp.call("Input.dispatchMouseEvent", event)?;
        }
        Ok(())
    }

    fn focus(&mut self, selector: &str) -> io::Result<()> {
        if self.run(FOCUS_JS, json!({ "selector": selector }), true)? == true {
            Ok(())
        } else {
            Err(missing(format!(
                "no element of the page matches {selector:?}"
            )))
        }
    }

    /// What the person types, as from their keyboard: into the element, or where the cursor is.
    fn owner_types(&mut self, text: &str, selector: Option<&str>, submit: bool) -> io::Result<()> {
        if text.chars().count() > MAX_TYPED_CHARS {
            return Err(invalid(format!(
                "the text is longer than {MAX_TYPED_CHARS} characters"
            )));
        }
        if let Some(selector) = selector {
            self.focus(self::selector(selector)?)?;
        }
        if !text.is_empty() {
            self.cdp.call("Input.insertText", json!({ "text": text }))?;
        }
        if submit {
            self.press("Enter")?;
        }
        Ok(())
    }

    fn viewport(&mut self) -> (u32, u32) {
        let size = self
            .run("return [innerWidth, innerHeight];", json!({}), false)
            .unwrap_or_default();
        let side = |i: usize| size[i].as_f64().unwrap_or_default().clamp(0.0, 100_000.0) as u32;
        (side(0), side(1))
    }

    /// The page as a PNG.
    fn capture(&mut self) -> io::Result<Vec<u8>> {
        let shot = self.cdp.call_within(
            "Page.captureScreenshot",
            json!({ "format": "png" }),
            Duration::from_secs(30),
        )?;
        let png = base64_decode(shot["data"].as_str().unwrap_or_default())?;
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the browser gave no picture of the page",
            ));
        }
        Ok(png)
    }

    /// Ends the browser in order, so that it writes down what it knows:
    /// the cookies of a page that the person signed into are in the profile after this.
    fn end(mut self) {
        let asked = !self.cdp.broken()
            && self
                .cdp
                .call_within("Browser.close", json!({}), Duration::from_secs(3))
                .is_ok();
        if !asked {
            self.chrome.ask_to_end();
        }
        self.chrome.stop(Duration::from_secs(5));
    }
}

/// Whether a script failed because the page it was for is not there any more.
fn world_is_gone(error: &io::Error) -> bool {
    let said = error.to_string().to_lowercase();
    ["context", "cannot find", "frame", "navigat", "world"]
        .iter()
        .any(|word| said.contains(word))
}

fn known_key(name: &str) -> Option<(&'static str, &'static str, u32, &'static str)> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "enter" | "return" => ("Enter", "Enter", 13, "\r"),
        "tab" => ("Tab", "Tab", 9, ""),
        "backspace" => ("Backspace", "Backspace", 8, ""),
        "delete" => ("Delete", "Delete", 46, ""),
        "escape" | "esc" => ("Escape", "Escape", 27, ""),
        "space" | " " => (" ", "Space", 32, " "),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37, ""),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38, ""),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39, ""),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40, ""),
        "pageup" => ("PageUp", "PageUp", 33, ""),
        "pagedown" => ("PageDown", "PageDown", 34, ""),
        "end" => ("End", "End", 35, ""),
        "home" => ("Home", "Home", 36, ""),
        _ => return None,
    })
}

/// The browser of one bot: what is done with it is done under its lock, one after the other.
#[derive(Default)]
struct Entry {
    slot: Mutex<Slot>,
    /// How it was after the last thing done, for whoever asks without waiting.
    seen: Mutex<Status>,
}

/// What an entry's lock is around.
#[derive(Default)]
struct Slot {
    live: Option<Live>,
    /// The bot was deleted: no browser is started for it through this
    /// entry any more, also not by a step that waited for the lock
    /// while the bot went (see [`BrowserManager::forget`]).
    forgotten: bool,
}

/// Who acts on a browser.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Who {
    Bot,
    /// The person, while the browser is handed over to them.
    Owner,
}

/// The browsers of a home's bots.
pub struct BrowserManager {
    root: PathBuf,
    options: BrowserOptions,
    bots: Mutex<HashMap<String, Arc<Entry>>>,
    screen: Screen,
    launches: AtomicU64,
}

impl BrowserManager {
    pub fn new(home: &BotHome, options: BrowserOptions) -> Self {
        Self {
            root: home.state_dir().join("browser"),
            options,
            bots: Mutex::default(),
            screen: Screen::default(),
            launches: AtomicU64::new(0),
        }
    }

    /// `.state/browser/<bot>/`: the profile, the downloads and the history of one bot.
    pub fn dir(&self, bot: &str) -> io::Result<PathBuf> {
        validate_bot_id(bot)?;
        Ok(self.root.join(bot))
    }

    pub fn profile_dir(&self, bot: &str) -> io::Result<PathBuf> {
        Ok(self.dir(bot)?.join("profile"))
    }

    pub fn downloads_dir(&self, bot: &str) -> io::Result<PathBuf> {
        Ok(self.dir(bot)?.join("downloads"))
    }

    fn history_file(&self, bot: &str) -> io::Result<PathBuf> {
        Ok(self.dir(bot)?.join("history.jsonl"))
    }

    /// How often a Chrome was started since the daemon came up.
    pub fn launches(&self) -> u64 {
        self.launches.load(Ordering::Relaxed)
    }

    fn entry(&self, bot: &str) -> io::Result<Arc<Entry>> {
        validate_bot_id(bot)?;
        Ok(lock(&self.bots).entry(bot.to_owned()).or_default().clone())
    }

    fn start(&self, bot: &str) -> io::Result<Live> {
        let bin = self.options.chrome.clone().or_else(cdp::find_chrome).ok_or_else(|| {
            missing(format!(
                "no Chrome or Chromium was found on this machine: install one, or name it with {}",
                cdp::CHROME_BIN_VAR
            ))
        })?;
        private_dir(&self.root)?;
        private_dir(&self.dir(bot)?)?;
        let (profile, downloads) = (self.profile_dir(bot)?, self.downloads_dir(bot)?);
        private_dir(&profile)?;
        private_dir(&downloads)?;
        if self.options.headed {
            self.screen.claim(bot)?;
        }
        self.launches.fetch_add(1, Ordering::Relaxed);
        Live::start(&bin, &profile, &downloads, self.options.headed)
            .inspect_err(|_| self.screen.release(bot))
    }

    fn note(&self, bot: &str, entry: &Entry, live: Option<&Live>) {
        let status = match live {
            None => Status {
                bot: bot.to_owned(),
                ..Status::default()
            },
            Some(live) => Status {
                bot: bot.to_owned(),
                running: true,
                headed: live.headed,
                sandboxed: live.chrome.sandboxed(),
                pid: Some(live.chrome.pid()),
                url: live.place.url.clone(),
                title: live.place.title.clone(),
                domain: live.place.domain.clone(),
                last_screenshot: live.last_screenshot.clone(),
                handover: live.handover.clone(),
                opened_at: Some(live.opened_at.clone()),
                last_action_at: Some(live.last_action_at.clone()),
            },
        };
        *lock(&entry.seen) = status;
    }

    /// Does one thing with a bot's browser, alone with it. `start`: the
    /// browser is started when it does not run. A bot does nothing with a
    /// browser that is with the person, and the person nothing with one that is not.
    fn drive<T>(
        &self,
        bot: &str,
        who: Who,
        start: bool,
        act: impl FnOnce(&mut Live) -> io::Result<T>,
    ) -> io::Result<T> {
        let entry = self.entry(bot)?;
        self.drive_in(&entry, bot, who, start, act)
    }

    /// The same, with the bot's entry in hand.
    fn drive_in<T>(
        &self,
        entry: &Entry,
        bot: &str,
        who: Who,
        start: bool,
        act: impl FnOnce(&mut Live) -> io::Result<T>,
    ) -> io::Result<T> {
        let mut held = lock(&entry.slot);
        if held.forgotten {
            return Err(missing(format!(
                "{bot} was deleted, and its browser with it"
            )));
        }
        let slot = &mut held.live;
        if slot.as_mut().is_some_and(Live::gone) {
            *slot = None;
            self.screen.release(bot);
        }
        let handover = slot.as_ref().and_then(|live| live.handover.as_ref());
        let refused = match (who, handover) {
            (Who::Bot, Some(handover)) => Some(denied(format!(
                "the browser is with the person (handover {}: {}). Nothing is done with it until they say they are done: wait for that",
                handover.id, handover.reason
            ))),
            (Who::Owner, None) if slot.is_some() => {
                Some(invalid("the browser is not handed over to the person"))
            }
            _ => None,
        };
        if let Some(refused) = refused {
            self.note(bot, entry, slot.as_ref());
            return Err(refused);
        }
        if slot.is_none() {
            if !start {
                self.note(bot, entry, None);
                return Err(missing("no page is open in the browser: open one first"));
            }
            *slot = Some(self.start(bot)?);
        }
        let live = slot.as_mut().expect("a browser was started");
        let done = act(live);
        live.last_action_at = now();
        if live.gone() {
            *slot = None;
            self.screen.release(bot);
        }
        self.note(bot, entry, slot.as_ref());
        done
    }

    fn log(&self, bot: &str, place: &Place, action: &str, screenshot: Option<&str>) {
        let visit = Visit {
            at: now(),
            url: chars(&place.url, MAX_HISTORY_URL_CHARS),
            domain: place.domain.clone(),
            title: place.title.clone(),
            action: action.to_owned(),
            screenshot_blob: screenshot.map(str::to_owned),
        };
        let written = self.history_file(bot).and_then(|file| {
            if fs::metadata(&file).is_ok_and(|found| found.len() > MAX_HISTORY_BYTES) {
                let text = fs::read_to_string(&file)?;
                let lines: Vec<&str> = text.lines().collect();
                let kept = lines[lines.len().saturating_sub(KEPT_HISTORY_LINES)..].join("\n");
                fs::write(&file, kept + "\n")?;
            }
            let mut line = serde_json::to_string(&visit).map_err(io::Error::other)?;
            line.push('\n');
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)?
                .write_all(line.as_bytes())
        });
        if let Err(e) = written {
            eprintln!("nightherd-botd: browser of {bot}: cannot write its history: {e}");
        }
    }

    /// Takes a picture of the page into the blob store.
    fn shoot(&self, bot: &str, live: &mut Live, blobs: &Blobs) -> io::Result<Attachment> {
        let png = live.capture()?;
        let name = format!(
            "browser-{}-{}.png",
            if live.place.domain.is_empty() {
                "page"
            } else {
                &live.place.domain
            },
            time::now_ms()
        );
        let file = self
            .dir(bot)?
            .join(format!("shot-{}.png", random::token()?));
        fs::write(&file, &png)?;
        let added = blobs.add(&file, Some(&name));
        let _ = fs::remove_file(&file);
        let attachment = added?;
        live.last_screenshot = Some(attachment.id.clone());
        Ok(attachment)
    }

    // The bot's

    /// Opens a web address in the bot's browser, which is started for it
    /// if it does not run. Only `http://` and `https://`.
    pub fn open(&self, bot: &str, url: &str) -> io::Result<Opened> {
        let url = safety::validate_url(url)?;
        self.drive(bot, Who::Bot, true, |live| {
            let download = live.navigate(&url)?;
            let seen = live.run(READ_JS, json!({ "max": 0, "chars": 600 }), false)?;
            let hint = seen["text"].as_str().unwrap_or_default();
            let page_hint = safety::frame_page_data(&live.place.url, &live.place.title, hint);
            self.log(bot, &live.place, "open", None);
            Ok(Opened {
                place: live.place.clone(),
                page_hint,
                download,
            })
        })
    }

    /// What the page shows: its text and its links, buttons and fields, as untrusted data.
    pub fn read(&self, bot: &str) -> io::Result<PageRead> {
        self.drive(bot, Who::Bot, false, |live| {
            live.settle(Duration::from_secs(3))?;
            // A character is four bytes at most: what is asked for is enough to fill the text.
            let seen = live.run(
                READ_JS,
                json!({ "max": MAX_ELEMENTS, "chars": MAX_PAGE_TEXT_BYTES + 1 }),
                false,
            )?;
            let (text, truncated) = bytes(
                seen["text"].as_str().unwrap_or_default(),
                MAX_PAGE_TEXT_BYTES,
            );
            let elements: Vec<Element> =
                serde_json::from_value(seen["elements"].clone()).map_err(io::Error::other)?;
            let elements: Vec<Element> = elements.into_iter().map(Element::judged).collect();
            let more_elements = seen["more"].as_u64().unwrap_or_default() as usize;
            let mut content = text.to_owned();
            if truncated {
                content.push_str("\n[the page's text goes on]");
            }
            if !elements.is_empty() {
                content.push_str("\n\nElements (selector, kind, what the page says of it):\n");
                content.push_str(
                    &elements
                        .iter()
                        .map(Element::line)
                        .collect::<Vec<_>>()
                        .join("\n"),
                );
                if more_elements > 0 {
                    content.push_str(&format!("\n[{more_elements} more are not listed]"));
                }
            }
            let page = safety::frame_page_data(&live.place.url, &live.place.title, &content);
            Ok(PageRead {
                place: live.place.clone(),
                page,
                elements,
                more_elements,
                truncated,
            })
        })
    }

    /// What an element is, before anything is done with it: whether it
    /// takes a secret (`sensitive`), and whether a click on it needs the
    /// person's word (`risky`). For a part of a button or link, the
    /// button or link.
    pub fn inspect_element(&self, bot: &str, selector: &str) -> io::Result<Element> {
        let selector = self::selector(selector)?;
        self.drive(bot, Who::Bot, false, |live| live.inspect(selector))
    }

    /// Clicks an element. Whether the click needs the person's word is
    /// the caller's to find out first (see `inspect_element`).
    pub fn click(&self, bot: &str, selector: &str) -> io::Result<Acted> {
        self.click_as(bot, selector, None)
    }

    /// Clicks an element if it is still what it was when it was looked
    /// at: `fingerprint` is [`Element::fingerprint`] of that look. For a
    /// click that waited for the person's word, while the page may have changed.
    pub fn click_inspected(
        &self,
        bot: &str,
        selector: &str,
        fingerprint: &str,
    ) -> io::Result<Acted> {
        self.click_as(bot, selector, Some(fingerprint))
    }

    fn click_as(&self, bot: &str, selector: &str, fingerprint: Option<&str>) -> io::Result<Acted> {
        let selector = self::selector(selector)?;
        self.drive(bot, Who::Bot, false, |live| {
            if let Some(fingerprint) = fingerprint
                && live.inspect(selector)?.fingerprint() != fingerprint
            {
                return Err(denied(format!(
                    "{selector:?} is not what it was when it was looked at: the page changed. Read the page again"
                )));
            }
            live.cdp.take_dialogs();
            live.click(selector)?;
            thread::sleep(Duration::from_millis(150));
            live.settle(SETTLE)?;
            self.log(bot, &live.place, "click", None);
            Ok(Acted { place: live.place.clone(), dialogs_dismissed: live.cdp.take_dialogs().len() })
        })
    }

    /// Puts a text into a field, in place of what is there, or picks the
    /// option of that name. With `submit`, the field's form is sent after
    /// it, which is the caller's to have allowed. Refused for a field
    /// that takes a password, a code, a card or an identity number: those
    /// are the person's to fill in, in a handover.
    pub fn type_text(
        &self,
        bot: &str,
        selector: &str,
        text: &str,
        submit: bool,
    ) -> io::Result<Acted> {
        let selector = self::selector(selector)?;
        if text.chars().count() > MAX_TYPED_CHARS {
            return Err(invalid(format!(
                "the text is longer than {MAX_TYPED_CHARS} characters"
            )));
        }
        self.drive(bot, Who::Bot, false, |live| {
            let element = live.run(INSPECT_JS, json!({ "selector": selector }), false)?;
            if element.is_null() {
                return Err(missing(format!("no element of the page matches {selector:?}: read the page again for its elements")));
            }
            let element = serde_json::from_value::<Element>(element).map_err(io::Error::other)?.judged();
            let secret = |kind: &str| {
                denied(format!(
                    "{selector:?} is a field for a {kind}: a bot does not type into it. Call browser_handover, so that the person fills it in themselves"
                ))
            };
            if let Some(kind) = &element.sensitive {
                return Err(secret(kind));
            }
            if element.field == "file" {
                return Err(invalid(format!("{selector:?} takes a file: use the upload for it")));
            }
            live.cdp.take_dialogs();
            let went = live.run(TYPE_JS, json!({ "selector": selector, "text": text, "submit": submit }), submit)?;
            match went["error"].as_str() {
                None => {}
                Some("password") => return Err(secret("password")),
                Some("disabled") => return Err(invalid(format!("{selector:?} cannot be changed now: it is disabled or read-only"))),
                Some("option") => return Err(invalid(format!("{selector:?} has no option {text:?}"))),
                Some("field") => return Err(invalid(format!("{selector:?} is not a field: nothing can be typed into it"))),
                Some(_) => return Err(missing(format!("no element of the page matches {selector:?}"))),
            }
            if submit && went["submitted"] != true {
                live.press("Enter")?;
            }
            if submit {
                thread::sleep(Duration::from_millis(150));
                live.settle(SETTLE)?;
            } else {
                live.look()?;
                live.keep_to_the_web()?;
            }
            self.log(bot, &live.place, "type", None);
            Ok(Acted { place: live.place.clone(), dialogs_dismissed: live.cdp.take_dialogs().len() })
        })
    }

    /// A picture of the page, kept in the blob store.
    pub fn screenshot(&self, bot: &str, blobs: &Blobs) -> io::Result<Shot> {
        self.drive(bot, Who::Bot, false, |live| {
            live.look()?;
            let attachment = self.shoot(bot, live, blobs)?;
            self.log(bot, &live.place, "screenshot", Some(&attachment.id));
            Ok(Shot {
                blob_id: attachment.id.clone(),
                bytes: attachment.bytes,
                url: live.place.url.clone(),
                title: live.place.title.clone(),
                attachment,
            })
        })
    }

    /// The files that the bot's browser downloaded, newest first. Not
    /// those that are still coming in.
    pub fn downloads(&self, bot: &str) -> io::Result<Vec<Download>> {
        let dir = self.downloads_dir(bot)?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let coming =
                name.ends_with(".crdownload") || name.ends_with(".tmp") || name.starts_with('.');
            // Not through a link: only what the browser itself put there.
            let Ok(meta) = entry.metadata() else { continue };
            if coming || !meta.is_file() {
                continue;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |at| at.as_millis() as u64);
            found.push((
                modified,
                Download {
                    name,
                    size: meta.len(),
                    path: entry.path().to_string_lossy().into_owned(),
                    modified_at: time::rfc3339(modified),
                },
            ));
        }
        found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        Ok(found
            .into_iter()
            .map(|(_, download)| download)
            .take(MAX_DOWNLOADS_LISTED)
            .collect())
    }

    /// Gives a file to a file field of the page. Whether the bot may give
    /// this file away, and whether the person allowed it, is the caller's
    /// to have checked: here it only has to be a file.
    pub fn upload(&self, bot: &str, selector: &str, file_path: &Path) -> io::Result<Acted> {
        self.upload_as(bot, selector, None, file_path)
    }

    /// Gives a file to a file field if the field is still what it was
    /// when it was looked at: `fingerprint` is [`Element::fingerprint`]
    /// of that look. For an upload that waited for the person's word,
    /// while the page may have put another field, of another form, there.
    pub fn upload_inspected(
        &self,
        bot: &str,
        selector: &str,
        fingerprint: &str,
        file_path: &Path,
    ) -> io::Result<Acted> {
        self.upload_as(bot, selector, Some(fingerprint), file_path)
    }

    fn upload_as(
        &self,
        bot: &str,
        selector: &str,
        fingerprint: Option<&str>,
        file_path: &Path,
    ) -> io::Result<Acted> {
        let selector = self::selector(selector)?;
        let named =
            |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", file_path.display()));
        let file = fs::canonicalize(file_path).map_err(named)?;
        if !fs::metadata(&file).map_err(named)?.is_file() {
            return Err(invalid(format!(
                "{} is not a file: only a file can be uploaded",
                file_path.display()
            )));
        }
        self.drive(bot, Who::Bot, false, |live| {
            let element = live.inspect(selector)?;
            if fingerprint.is_some_and(|fingerprint| element.fingerprint() != fingerprint) {
                return Err(denied(format!(
                    "{selector:?} is not what it was when it was looked at: the page changed. Read the page again"
                )));
            }
            if element.field != "file" {
                return Err(invalid(format!("{selector:?} is not a field for a file")));
            }
            let root = live.cdp.call("DOM.getDocument", json!({ "depth": 0 }))?;
            let found = live.cdp.call(
                "DOM.querySelector",
                json!({ "nodeId": root["root"]["nodeId"], "selector": selector }),
            )?;
            let node = found["nodeId"].as_u64().filter(|node| *node != 0);
            let Some(node) = node else {
                return Err(missing(format!(
                    "no element of the page matches {selector:?}"
                )));
            };
            live.cdp.take_dialogs();
            live.cdp.call(
                "DOM.setFileInputFiles",
                json!({ "files": [file.to_string_lossy()], "nodeId": node }),
            )?;
            live.settle(Duration::from_secs(3))?;
            self.log(bot, &live.place, "upload", None);
            Ok(Acted {
                place: live.place.clone(),
                dialogs_dismissed: live.cdp.take_dialogs().len(),
            })
        })
    }

    /// Hands the browser over to the person, with the bot's word for
    /// what they are to do there: sign in, give a code, solve a puzzle,
    /// pay. From here on the bot does nothing with it, and sees nothing
    /// of it, until the person is done (`handover_done`).
    pub fn handover_start(&self, bot: &str, reason: &str, blobs: &Blobs) -> io::Result<Handover> {
        let reason = chars(reason.trim(), MAX_REASON_CHARS);
        if reason.is_empty() {
            return Err(invalid("say what the person is to do in the browser"));
        }
        self.drive(bot, Who::Bot, false, |live| {
            live.look()?;
            let shot = self.shoot(bot, live, blobs)?;
            let handover = Handover {
                id: format!("h-{}", random::token()?),
                reason,
                url: live.place.url.clone(),
                title: live.place.title.clone(),
                screenshot_blob: shot.id.clone(),
                started_at: now(),
            };
            live.handover = Some(handover.clone());
            self.log(bot, &live.place, "handover_start", Some(&shot.id));
            Ok(handover)
        })
    }

    // The person's

    fn view(&self, bot: &str, live: &mut Live, blobs: &Blobs) -> io::Result<HandoverView> {
        live.look()?;
        let shot = self.shoot(bot, live, blobs)?;
        let viewport = live.viewport();
        let place = live.place.clone();
        let handover = live.handover.as_mut().expect("the browser is handed over");
        (handover.url, handover.title, handover.screenshot_blob) =
            (place.url.clone(), place.title.clone(), shot.id.clone());
        Ok(HandoverView {
            handover: handover.clone(),
            place,
            screenshot_blob: shot.id,
            viewport,
        })
    }

    /// One thing that the person does in a browser that is handed over
    /// to them, and a new picture of it. What they type is not written
    /// down anywhere.
    pub fn handover_action(
        &self,
        bot: &str,
        action: &HandoverAction,
        blobs: &Blobs,
    ) -> io::Result<HandoverView> {
        self.drive(bot, Who::Owner, false, |live| {
            let done = match action {
                HandoverAction::Refresh => Ok(()),
                HandoverAction::Click {
                    selector: Some(selector),
                    ..
                } => self::selector(selector).and_then(|selector| live.click(selector)),
                HandoverAction::Click {
                    x: Some(x),
                    y: Some(y),
                    ..
                } => live.click_at(*x, *y),
                HandoverAction::Click { .. } => Err(invalid(
                    "a click is on an element (selector) or at a point (x and y)",
                )),
                HandoverAction::Type {
                    text,
                    selector,
                    submit,
                } => live.owner_types(text, selector.as_deref(), *submit),
                HandoverAction::Key { key } => live.press(key),
                HandoverAction::Scroll { dy } => {
                    let dy = if dy.is_finite() {
                        dy.clamp(-20_000.0, 20_000.0)
                    } else {
                        0.0
                    };
                    live.run(
                        "scrollBy(0, args.dy); return true;",
                        json!({ "dy": dy }),
                        false,
                    )
                    .map(|_| ())
                }
                HandoverAction::Navigate { url } => safety::validate_url(url)
                    .and_then(|url| live.navigate(&url))
                    .map(|_| ()),
            };
            live.cdp.take_dialogs();
            if !matches!(action, HandoverAction::Refresh) {
                thread::sleep(Duration::from_millis(150));
            }
            // Where the page is now is told also when the action failed half way.
            let settled = live.settle(if matches!(action, HandoverAction::Refresh) {
                Duration::ZERO
            } else {
                SETTLE
            });
            done.and(settled)?;
            let view = self.view(bot, live, blobs)?;
            if !matches!(action, HandoverAction::Refresh) {
                self.log(bot, &view.place, "handover", None);
            }
            Ok(view)
        })
    }

    /// The browser as the person sees it while it is theirs, without a new picture.
    pub fn handover(&self, bot: &str) -> io::Result<Option<Handover>> {
        Ok(self.status(bot)?.handover)
    }

    /// The person is done: the bot has the browser again, signed in
    /// where they signed in. If the page cannot be settled or pictured,
    /// the browser stays the person's, as its card says, and they say
    /// again that they are done.
    pub fn handover_done(&self, bot: &str, blobs: &Blobs) -> io::Result<Returned> {
        self.drive(bot, Who::Owner, false, |live| {
            live.settle(Duration::from_secs(3))?;
            let shot = self.shoot(bot, live, blobs)?;
            // Only now, when nothing is left that can fail.
            live.handover = None;
            self.log(bot, &live.place, "handover_done", Some(&shot.id));
            Ok(Returned {
                place: live.place.clone(),
                screenshot_blob: shot.id,
            })
        })
    }

    // Anybody's

    /// How the bot's browser is, as of the last thing that was done with
    /// it. Does not wait for what is being done just now.
    pub fn status(&self, bot: &str) -> io::Result<Status> {
        let entry = self.entry(bot)?;
        // A browser that ended by itself is noticed here, when nobody is at it.
        if let Ok(mut held) = entry.slot.try_lock()
            && held.live.as_mut().is_some_and(Live::gone)
        {
            held.live = None;
            self.screen.release(bot);
            self.note(bot, &entry, None);
        }
        let mut status = lock(&entry.seen).clone();
        status.bot = bot.to_owned();
        Ok(status)
    }

    /// The newest `limit` lines of what the bot's browser did, newest first.
    pub fn history(&self, bot: &str, limit: usize) -> io::Result<Vec<Visit>> {
        let text = match fs::read_to_string(self.history_file(bot)?) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        Ok(text
            .lines()
            .rev()
            .filter_map(|line| serde_json::from_str(line).ok())
            .take(limit)
            .collect())
    }

    /// Ends the bot's browser, also one that is handed over. The profile
    /// stays. Whether there was one.
    pub fn close(&self, bot: &str) -> io::Result<bool> {
        let entry = self.entry(bot)?;
        let mut held = lock(&entry.slot);
        Ok(self.end(bot, &entry, &mut held))
    }

    /// Ends the browser of an entry whose lock is held. Whether there was one.
    fn end(&self, bot: &str, entry: &Entry, held: &mut Slot) -> bool {
        let live = held.live.take();
        let was = live.is_some();
        if let Some(live) = live {
            live.end();
        }
        self.screen.release(bot);
        self.note(bot, entry, None);
        was
    }

    /// Ends every browser, as when the daemon stops. How many there were.
    pub fn close_all(&self) -> usize {
        let bots: Vec<String> = lock(&self.bots).keys().cloned().collect();
        bots.iter()
            .filter(|bot| self.close(bot).unwrap_or(false))
            .count()
    }

    /// Ends the bot's browser and removes its profile, downloads and
    /// history, as when the bot is deleted. A step that came for the
    /// browser before this and waits for its turn finds the bot gone: it
    /// starts no Chrome and makes no profile anew.
    pub fn forget(&self, bot: &str) -> io::Result<()> {
        let dir = self.dir(bot)?;
        let entry = self.entry(bot)?;
        let mut held = lock(&entry.slot);
        held.forgotten = true;
        self.end(bot, &entry, &mut held);
        let removed = match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        // Under the lock still, and only this entry: a bot that is made
        // anew under the name begins with one of its own.
        let mut bots = lock(&self.bots);
        if bots
            .get(bot)
            .is_some_and(|known| Arc::ptr_eq(known, &entry))
        {
            bots.remove(bot);
        }
        removed
    }
}

impl Drop for BrowserManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

#[cfg(test)]
mod tests;
