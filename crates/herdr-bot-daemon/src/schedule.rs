//! When a routine runs, as people and bots write it in one line:
//!
//! | Written | Means |
//! | --- | --- |
//! | `every 30m`, `every 2h`, `every 1d` | that long after the last time |
//! | `09:00`, `daily 09:00` | every day at that time |
//! | `weekdays 9:30`, `weekends 10:00`, `mon,wed 18:00`, `mon-fri 9:00` | on those days |
//! | `0 9 * * 1-5`, `@hourly`, `@daily`, `@weekly`, `@monthly` | cron |
//! | `@every 30m` | the same as `every 30m` |
//! | `at 2026-12-31 09:00`, `at 2026-12-31T09:00:30` | once, at that time |
//! | `at 09:00`, `in 20m`, `in 2h`, `in 1d` | once; see [`resolve_once`] |
//! | `on done of ada` | the bot's turn ended; also `blocked`, `error`, `exited` |
//! | `on exited where ci=main` | the same, of terminals with a label |
//! | `on label ci=red` | a terminal got that label; `on label ci`: any value of it |
//! | `on slack.message in #releases contains=deploy` | a message there, from outside |
//! | `on github.pr_opened repo=me/app author=ada` | something on GitHub |
//! | `on mail.received from=@bank.com subject=invoice` | a mail |
//! | `on webhook deploy` | a call to the webhook of that name |
//! | `on <source>.<event> key=value` | what any other source of events tells |
//!
//! Times are in the routine's time zone. A time that the clock skips in spring
//! comes as much later as it skips; one that it repeats in autumn comes once.
//!
//! What comes from outside (`on <source>.<event>`) is only named here: who
//! receives it, and what fits, is in `triggers`.

use jiff::civil::{Date, DateTime};
use jiff::tz::TimeZone;
use jiff::{Timestamp, ToSpan};
use std::collections::BTreeMap;
use std::io;

use crate::core::{BOT_LABEL, Status};
use crate::paths::validate_bot_id;

/// More often is no routine but a loop.
pub const MIN_EVERY_MS: u64 = 60_000;
/// How much later than its time a run may be found due, whatever the grace.
const SLACK_MS: u64 = 60_000;
const MAX_EVERY_MS: u64 = 366 * 86_400_000;
/// The least that `in <length>` waits.
pub const MIN_IN_MS: u64 = 10_000;
/// What a routine can ask of an event from outside, at the most.
const MAX_FILTERS: usize = 8;
const MAX_FILTER_BYTES: usize = 200;
const MAX_NAME_BYTES: usize = 40;
/// The source of calls to a webhook, and what each of them is.
pub const WEBHOOK: &str = "webhook";
pub const WEBHOOK_EVENT: &str = "received";
const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
const MONTHS: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum When {
    Every(u64),
    Cron(Cron),
    /// Once, at this time on the routine's clock.
    Once(DateTime),
    Event(Trigger),
    /// Something that happens outside this machine.
    External(ExternalTrigger),
}

/// An event from outside: which source tells it, what it is, and what it
/// has to be like. `triggers::matches` says what each filter means.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalTrigger {
    /// `slack`, `github`, `mail`, `webhook`, or any other that tells events.
    pub source: String,
    /// `message`, `pr_opened`, `received`.
    pub event: String,
    pub filter: BTreeMap<String, String>,
}

impl ExternalTrigger {
    /// `slack.message`; a webhook is just `webhook`.
    pub fn kind(&self) -> String {
        match self.source.as_str() {
            WEBHOOK => WEBHOOK.to_owned(),
            source => format!("{source}.{}", self.event),
        }
    }
}

/// One bit per value that matches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cron {
    minutes: u64,
    hours: u64,
    days: u64,
    months: u64,
    weekdays: u64,
    /// With both days given, either is enough, as in every cron.
    either_day: bool,
}

/// Something that happens to a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trigger {
    pub on: On,
    /// Only terminals with this label.
    pub label: Option<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum On {
    Done,
    Blocked,
    Error,
    Exited,
    Label(String, Option<String>),
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl When {
    pub fn parse(text: &str) -> io::Result<Self> {
        let words: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
        let first = words.first().map(|w| w.to_lowercase()).unwrap_or_default();
        match (first.as_str(), &words[..]) {
            ("every" | "@every", [_, length]) => every(length),
            ("at", [_, time]) if !time.contains('-') => {
                time_of_day(time)?;
                Err(invalid(format!("{text:?} has no day yet; write the day too, as in \"at 2026-12-31 {time}\"")))
            }
            ("at", [_, rest @ ..]) if !rest.is_empty() => civil(&rest.join(" ")).map(When::Once),
            ("in", [_, length]) => {
                length_ms(length, true, MIN_IN_MS)?;
                Err(invalid(format!("{text:?} counts from now; write the time it comes to, as in \"at 2026-12-31 09:00\"")))
            }
            ("on", [_, what, ..]) if outside(what) => external(text).map(When::External),
            ("on", [_, rest @ ..]) => trigger(rest).map(When::Event),
            ("@hourly", [_]) => Cron::parse("0 * * * *").map(When::Cron),
            ("@daily" | "@midnight", [_]) => Cron::parse("0 0 * * *").map(When::Cron),
            ("@weekly", [_]) => Cron::parse("0 0 * * 0").map(When::Cron),
            ("@monthly", [_]) => Cron::parse("0 0 1 * *").map(When::Cron),
            (_, [time]) if time.contains(':') => at("*", time),
            (_, [days, time]) if time.contains(':') => at(
                match first.as_str() {
                    "daily" => "*",
                    "weekdays" => "1-5",
                    "weekends" => "0,6",
                    _ => days,
                },
                time,
            ),
            (_, [_, _, _, _, _]) => Cron::parse(text).map(When::Cron),
            _ => Err(invalid(format!(
                "cannot read {text:?} as a time; write \"every 30m\", \"weekdays 09:00\", \"0 9 * * 1-5\", \"at 2026-12-31 09:00\", \"in 20m\", \"on done of <bot>\" or \"on github.pr_opened repo=me/app\""
            ))),
        }
    }

    /// The first time after `after`, both epoch milliseconds; none for events,
    /// for dates that never come, and for a single time that is past.
    pub fn next(&self, after: u64, zone: &TimeZone) -> Option<u64> {
        match self {
            When::Every(ms) => Some(after + ms),
            When::Cron(cron) => cron.next(after, zone),
            When::Once(_) => self.once_ms(zone).filter(|at| *at > after),
            When::Event(_) | When::External(_) => None,
        }
    }

    /// It comes one time only.
    pub fn is_once(&self) -> bool {
        matches!(self, When::Once(_))
    }

    /// It follows something that happens, and no clock.
    pub fn is_event(&self) -> bool {
        matches!(self, When::Event(_) | When::External(_))
    }

    /// The single time of one that comes once, in epoch milliseconds.
    pub fn once_ms(&self, zone: &TimeZone) -> Option<u64> {
        let When::Once(at) = self else { return None };
        u64::try_from(zone.to_timestamp(*at).ok()?.as_millisecond()).ok()
    }

    /// The last time in `(after, now]` that is at most `grace` old, and whether
    /// an older one was missed when there is none. The daemon looks only every few
    /// seconds, so [`SLACK_MS`] is never too late.
    pub fn due(&self, after: u64, now: u64, grace: u64, zone: &TimeZone) -> Due {
        let Some(first) = self.next(after, zone).filter(|at| *at <= now) else {
            return Due::NotYet;
        };
        let grace = grace.max(SLACK_MS);
        if let When::Every(ms) = self {
            let last = after + (now - after) / ms * ms;
            return if now - last <= grace { Due::At(last) } else { Due::Missed(last) };
        }
        let mut last = None;
        // Not from `after`: a machine can have been off for a year.
        let mut from = after.max(now.saturating_sub(grace).saturating_sub(1));
        while let Some(at) = self.next(from, zone).filter(|at| *at <= now) {
            last = Some(at);
            from = at;
        }
        last.map_or(Due::Missed(first), Due::At)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Due {
    NotYet,
    At(u64),
    Missed(u64),
}

fn every(length: &str) -> io::Result<When> {
    length_ms(length, false, MIN_EVERY_MS).map(When::Every)
}

/// `30m`, `2h`, `1d`, and `45s` where seconds make sense, in milliseconds.
fn length_ms(length: &str, seconds: bool, min: u64) -> io::Result<u64> {
    let digits = length.len() - length.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, unit) = length.split_at(digits);
    let unit = match unit {
        "s" | "sec" if seconds => 1_000,
        "m" | "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(invalid(format!("cannot read {length:?} as a length; write 30m, 2h or 1d"))),
    };
    let ms = number.parse::<u64>().ok().and_then(|n| n.checked_mul(unit));
    match ms {
        Some(ms) if (min..=MAX_EVERY_MS).contains(&ms) => Ok(ms),
        _ if seconds => Err(invalid(format!("a routine can wait {}s at the least, and 366d at the most", min / 1000))),
        _ => Err(invalid("a routine can run every 1m at the most, and every 366d at the least")),
    }
}

fn time_of_day(time: &str) -> io::Result<(i8, i8)> {
    let parts = time.split_once(':').and_then(|(h, m)| Some((h.parse::<i8>().ok()?, m.parse::<i8>().ok()?)));
    match parts {
        Some((hour @ 0..24, minute @ 0..60)) => Ok((hour, minute)),
        _ => Err(invalid(format!("{time:?} is no time of day; write 09:00"))),
    }
}

fn at(days: &str, time: &str) -> io::Result<When> {
    let (hour, minute) = time_of_day(time)?;
    Cron::parse(&format!("{minute} {hour} * * {days}")).map(When::Cron)
}

/// `2026-12-31 09:00`, with `T` between the two as well, and with seconds.
fn civil(text: &str) -> io::Result<DateTime> {
    let spaced = text.trim().replacen(['T', 't'], " ", 1);
    let read = |format: &str| DateTime::strptime(format, &spaced).ok();
    // Nothing but digits and what parts them: no time zone, which is the routine's.
    let plain = spaced.chars().all(|c| c.is_ascii_digit() || "-: ".contains(c));
    let at = read("%Y-%m-%d %H:%M:%S").or_else(|| read("%Y-%m-%d %H:%M")).filter(|_| plain);
    at.ok_or_else(|| invalid(format!("{text:?} is no day and time; write 2026-12-31 09:00")))
}

/// Writes a single time out in full, so that it means the same after a
/// restart: `in 20m` and `at 09:00` (the next time the clock shows that)
/// become `at 2026-12-31 09:00`, with seconds when it has them, in the
/// routine's time zone. Anything else comes back as it is, tidied.
///
/// A time that the clock shows twice, in the hour it repeats in autumn, is
/// read as the first of the two.
pub fn resolve_once(when: &str, now_ms: u64, zone: &TimeZone) -> io::Result<String> {
    let words: Vec<&str> = when.split_whitespace().collect();
    let first = words.first().map(|w| w.to_lowercase()).unwrap_or_default();
    let stamp = |ms: u64| {
        let ms = i64::try_from(ms).map_err(|_| invalid("that time is too far away"))?;
        Timestamp::from_millisecond(ms).map_err(|_| invalid("that time is too far away"))
    };
    let at = match (first.as_str(), &words[..]) {
        ("in", [_, length]) => {
            let ms = length_ms(length, true, MIN_IN_MS)?;
            // To the second: nothing looks more often.
            zone.to_datetime(stamp((now_ms + ms) / 1000 * 1000)?)
        }
        ("at", [_, time]) if !time.contains('-') => {
            let (hour, minute) = time_of_day(time)?;
            let now = stamp(now_ms)?;
            let mut day = zone.to_datetime(now).date();
            loop {
                let at = day.at(hour, minute, 0, 0);
                // A time that the clock skips comes later that day, as with cron.
                match zone.to_timestamp(at) {
                    Ok(then) if then > now => break zone.to_datetime(then),
                    _ => day = day.checked_add(1.day()).map_err(|_| invalid("that time is too far away"))?,
                }
            }
        }
        ("at", [_, rest @ ..]) if !rest.is_empty() => civil(&rest.join(" "))?,
        _ => return Ok(words.join(" ")),
    };
    let format = if at.second() == 0 { "%Y-%m-%d %H:%M" } else { "%Y-%m-%d %H:%M:%S" };
    Ok(format!("at {}", at.strftime(format)))
}

/// When a routine is over, in epoch milliseconds: `2026-12-31T09:00:00Z`
/// or with another offset, `2026-12-31 09:00` on the routine's clock, or
/// `2026-12-31`, which is the end of that day there.
pub fn parse_expiry(text: &str, zone: &TimeZone) -> io::Result<u64> {
    let text = text.trim();
    let wrong = || invalid(format!("{text:?} is no time to end at; write 2026-12-31, 2026-12-31 18:00 or 2026-12-31T18:00:00Z"));
    let local = |at: DateTime| zone.to_timestamp(at).ok();
    let at = if let Ok(day) = Date::strptime("%Y-%m-%d", text) {
        local(day.at(23, 59, 59, 999_000_000))
    } else if let Ok(at) = civil(text) {
        local(at)
    } else {
        text.parse::<Timestamp>().ok()
    };
    at.and_then(|at| u64::try_from(at.as_millisecond()).ok()).ok_or_else(wrong)
}

/// Whether the word after `on` names something from outside.
fn outside(what: &str) -> bool {
    what.eq_ignore_ascii_case(WEBHOOK) || what.contains('.')
}

/// Words, where `"..."` keeps what it holds together: `subject="your invoice"`.
fn quoted_words(text: &str) -> io::Result<Vec<String>> {
    let (mut words, mut word, mut quoted, mut any) = (Vec::new(), String::new(), false, false);
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            c if c.is_whitespace() && !quoted => {
                if any {
                    words.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => {
                word.push(c);
                any = true;
            }
        }
    }
    if quoted {
        return Err(invalid("a \" is left open"));
    }
    if any {
        words.push(word);
    }
    Ok(words)
}

/// `slack`, `pr_opened`, `deploy-2`.
fn name(text: &str, what: &str) -> io::Result<String> {
    let fine = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    match !text.is_empty() && text.len() <= MAX_NAME_BYTES && text.chars().all(fine) {
        true => Ok(text.to_lowercase()),
        false => Err(invalid(format!("{text:?} is no {what}; use 1-{MAX_NAME_BYTES} letters, digits, '-' or '_'"))),
    }
}

/// `on slack.message in #releases from=ada`, `on webhook deploy`.
fn external(text: &str) -> io::Result<ExternalTrigger> {
    let words = quoted_words(text)?;
    let [_, what, rest @ ..] = &words[..] else {
        return Err(invalid("on needs an event"));
    };
    let mut filter = BTreeMap::new();
    let mut add = |key: &str, value: &str| {
        let key = name(key, "filter")?.replace('-', "_");
        let value = value.trim();
        if value.is_empty() || value.len() > MAX_FILTER_BYTES || value.chars().any(char::is_control) {
            return Err(invalid(format!("{key} needs a value of at most {MAX_FILTER_BYTES} bytes of printable text")));
        }
        if key == "repo" && !value.split_once('/').is_some_and(|(owner, repo)| !owner.is_empty() && !repo.is_empty() && !repo.contains('/')) {
            return Err(invalid(format!("{value:?} is no repository; write owner/name")));
        }
        if filter.len() >= MAX_FILTERS {
            return Err(invalid(format!("an event can be asked {MAX_FILTERS} things at the most")));
        }
        match filter.insert(key.clone(), value.to_owned()) {
            Some(_) => Err(invalid(format!("{key} is there twice"))),
            None => Ok(()),
        }
    };
    let (source, event, mut rest) = if what.eq_ignore_ascii_case(WEBHOOK) {
        let [hook, rest @ ..] = rest else {
            return Err(invalid("on webhook needs the name of the webhook: on webhook deploy"));
        };
        add("name", &name(hook, "name of a webhook")?)?;
        (WEBHOOK.to_owned(), WEBHOOK_EVENT.to_owned(), rest)
    } else {
        let (source, event) = what.split_once('.').unwrap_or((what, ""));
        (name(source, "source of events")?, name(event, "event")?, rest)
    };
    while let [word, more @ ..] = rest {
        rest = match (word.split_once('='), more) {
            (Some((key, value)), _) => {
                add(key, value)?;
                more
            }
            // Where: `in #releases`.
            (None, [channel, more @ ..]) if word == "in" && source == "slack" => {
                add("channel", channel.trim_start_matches('#'))?;
                more
            }
            _ => return Err(invalid(format!("after {what} come filters as key=value; {word:?} is none"))),
        };
    }
    Ok(ExternalTrigger { source, event, filter })
}

fn trigger(words: &[String]) -> io::Result<Trigger> {
    let pair = |text: &str| match text.split_once('=') {
        Some((key, value)) if !key.is_empty() && !value.is_empty() => Ok((key.to_owned(), value.to_owned())),
        _ => Err(invalid(format!("{text:?} is no label; write key=value"))),
    };
    let (on, rest) = match words {
        [word, rest @ ..] => match word.to_lowercase().as_str() {
            "done" => (On::Done, rest),
            "blocked" => (On::Blocked, rest),
            "error" => (On::Error, rest),
            "exited" => (On::Exited, rest),
            "label" => match rest {
                [label, rest @ ..] if label.contains('=') => {
                    let (key, value) = pair(label)?;
                    (On::Label(key, Some(value)), rest)
                }
                [key, rest @ ..] => (On::Label(key.clone(), None), rest),
                [] => return Err(invalid("on label needs the label")),
            },
            other => {
                return Err(invalid(format!(
                    "no event {other:?}; there are done, blocked, error, exited and label, and from outside <source>.<event> (slack.message) and webhook <name>"
                )));
            }
        },
        [] => return Err(invalid("on needs an event: done, blocked, error, exited or label, or one from outside such as slack.message")),
    };
    let label = match rest {
        [] => None,
        [word, bot] if word == "of" => {
            let bot = bot.trim_start_matches('@');
            validate_bot_id(bot)?;
            Some((BOT_LABEL.to_owned(), bot.to_owned()))
        }
        [word, label] if word == "where" => Some(pair(label)?),
        _ => return Err(invalid("after the event comes \"of <bot>\" or \"where <key>=<value>\"")),
    };
    Ok(Trigger { on, label })
}

impl Trigger {
    /// Whether a change of status is the event. `before` is what is known of it.
    pub fn status(&self, before: Option<Status>, now: Status) -> bool {
        match self.on {
            // `idle` is `done` that was looked at, so the turn has to have been seen.
            On::Done => before == Some(Status::Working) && now.ready(),
            On::Blocked => before != Some(now) && now == Status::Blocked,
            On::Error => before != Some(now) && now == Status::Error,
            On::Exited | On::Label(..) => false,
        }
    }
}

impl Cron {
    /// Minute, hour, day of the month, month, day of the week.
    pub fn parse(text: &str) -> io::Result<Self> {
        let fields: Vec<_> = text.split_whitespace().collect();
        let [minutes, hours, days, months, weekdays] = fields[..] else {
            return Err(invalid("cron has five fields: minute, hour, day, month and weekday"));
        };
        let mut cron = Self {
            minutes: field(minutes, 0, 59, &[], "minute")?,
            hours: field(hours, 0, 23, &[], "hour")?,
            days: field(days, 1, 31, &[], "day")?,
            months: field(months, 1, 12, &MONTHS, "month")?,
            weekdays: field(weekdays, 0, 7, &DAYS, "weekday")?,
            either_day: !days.starts_with('*') && !weekdays.starts_with('*'),
        };
        // Sunday is 0 and 7.
        cron.weekdays = (cron.weekdays | cron.weekdays >> 7) & 0x7f;
        if cron.next(0, &TimeZone::UTC).is_none() {
            return Err(invalid(format!("{text:?} never comes")));
        }
        Ok(cron)
    }

    fn day(&self, at: DateTime) -> bool {
        let day = self.days >> at.day() & 1 == 1;
        let weekday = self.weekdays >> at.weekday().to_sunday_zero_offset() & 1 == 1;
        let day = if self.either_day { day || weekday } else { day && weekday };
        day && self.months >> at.month() & 1 == 1
    }

    fn next(&self, after: u64, zone: &TimeZone) -> Option<u64> {
        let after = Timestamp::from_millisecond(i64::try_from(after).ok()?).ok()?;
        let start = zone.to_datetime(after);
        let mut date = start.date();
        // From the whole minute on, and only what is really later: the clock can go back.
        // Leap days are up to eight years apart.
        for _ in 0..366 * 8 + 1 {
            if self.day(date.at(0, 0, 0, 0)) {
                let first = if date == start.date() { start.hour() } else { 0 };
                for hour in (first..24).filter(|hour| self.hours >> hour & 1 == 1) {
                    for minute in (0..60).filter(|minute| self.minutes >> minute & 1 == 1) {
                        let at = zone.to_timestamp(date.at(hour, minute, 0, 0)).ok()?;
                        if at > after {
                            return u64::try_from(at.as_millisecond()).ok();
                        }
                    }
                }
            }
            date = date.checked_add(1.day()).ok()?;
        }
        None
    }
}

/// `*`, `5`, `1-5`, `*/15`, `10-20/5`, `mon`, and lists of them.
fn field(text: &str, min: u32, max: u32, names: &[&str], what: &str) -> io::Result<u64> {
    let wrong = || invalid(format!("{text:?} is no {what}; it goes from {min} to {max}"));
    let value = |word: &str| {
        let word = word.to_lowercase();
        let name = names.iter().position(|name| *name == word).map(|i| i as u32 + if names.len() == 12 { 1 } else { 0 });
        name.or_else(|| word.parse().ok()).filter(|v| (min..=max).contains(v)).ok_or_else(wrong)
    };
    let mut bits = 0;
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().ok().filter(|s| *s > 0).ok_or_else(wrong)?),
            None => (part, 1),
        };
        let (from, to) = match range.split_once('-') {
            _ if range == "*" => (min, max),
            Some((from, to)) => {
                let (from, to) = (value(from)?, value(to)?);
                // fri-sun
                (from, if to < from && to == 0 && max == 7 { 7 } else { to })
            }
            None if part.contains('/') => (value(range)?, max),
            None => (value(range)?, value(range)?),
        };
        if from > to {
            return Err(wrong());
        }
        for v in (from..=to).step_by(step as usize) {
            bits |= 1u64 << v;
        }
    }
    Ok(bits)
}

/// A time zone by its name, such as `Asia/Seoul`.
pub fn zone(name: &str) -> io::Result<TimeZone> {
    TimeZone::get(name).map_err(|_| invalid(format!("no time zone {name:?}; write one like Asia/Seoul or UTC")))
}

/// The name of this machine's time zone, where the person is: what a new
/// routine's times are in. UTC when it has no name.
pub fn local_zone_name() -> String {
    TimeZone::system().iana_name().unwrap_or("UTC").to_owned()
}

/// The same, as it was called first.
pub fn local_zone() -> String {
    local_zone_name()
}

/// `Tue 2026-12-22 09:00`.
pub fn local_day_time(ms: u64, zone: &TimeZone) -> String {
    let at = Timestamp::from_millisecond(ms as i64).unwrap_or_default();
    zone.to_datetime(at).strftime("%a %Y-%m-%d %H:%M").to_string()
}

/// `2026-12-22 09:00 Asia/Seoul`.
pub fn local_time(ms: u64, zone: &TimeZone) -> String {
    let at = Timestamp::from_millisecond(ms as i64).unwrap_or_default();
    let name = zone.iana_name().unwrap_or("UTC");
    format!("{} {name}", zone.to_datetime(at).strftime("%Y-%m-%d %H:%M"))
}

/// The day a time falls on there.
pub fn day(ms: u64, zone: &TimeZone) -> jiff::civil::Date {
    zone.to_datetime(Timestamp::from_millisecond(ms as i64).unwrap_or_default()).date()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{parse, rfc3339};

    fn ms(text: &str) -> u64 {
        parse(&format!("{text}:00.000Z")).unwrap()
    }

    /// The next few times after one, in UTC to the minute.
    fn nexts(when: &str, zone_name: &str, after: &str, count: usize) -> Vec<String> {
        let (when, zone) = (When::parse(when).unwrap(), zone(zone_name).unwrap());
        let mut at = ms(after);
        let mut step = || {
            at = when.next(at, &zone).unwrap();
            rfc3339(at)[..16].to_owned()
        };
        (0..count).map(|_| step()).collect()
    }

    #[test]
    fn days_and_times_are_the_routines_own() {
        // 2026-12-22 is a Tuesday; Seoul is nine hours ahead.
        assert_eq!(nexts("daily 09:00", "Asia/Seoul", "2026-12-22T00:00", 2), ["2026-12-23T00:00", "2026-12-24T00:00"]);
        assert_eq!(nexts("9:30", "UTC", "2026-12-22T09:29", 1), ["2026-12-22T09:30"]);
        assert_eq!(nexts("weekdays 9:00", "UTC", "2026-12-25T09:00", 1), ["2026-12-28T09:00"]);
        assert_eq!(nexts("weekends 9:00", "UTC", "2026-12-22T09:00", 2), ["2026-12-26T09:00", "2026-12-27T09:00"]);
        assert_eq!(nexts("Fri-Sun 9:00", "UTC", "2026-12-25T10:00", 3), ["2026-12-26T09:00", "2026-12-27T09:00", "2027-01-01T09:00"]);
        assert_eq!(nexts("mon,wed 18:00", "UTC", "2026-12-22T00:00", 2), ["2026-12-23T18:00", "2026-12-28T18:00"]);
        assert_eq!(nexts("every 90m", "UTC", "2026-12-22T00:00", 2), ["2026-12-22T01:30", "2026-12-22T03:00"]);
    }

    #[test]
    fn cron_reads_as_everywhere_else() {
        assert_eq!(nexts("*/20 8-9 * * *", "UTC", "2026-12-22T08:30", 5), [
            "2026-12-22T08:40", "2026-12-22T09:00", "2026-12-22T09:20", "2026-12-22T09:40", "2026-12-23T08:00",
        ]);
        // Either day is enough when both are given.
        assert_eq!(nexts("0 0 1 * mon", "UTC", "2026-12-22T00:00", 3), ["2026-12-28T00:00", "2027-01-01T00:00", "2027-01-04T00:00"]);
        assert_eq!(nexts("0 0 29 feb *", "UTC", "2026-12-22T00:00", 1), ["2028-02-29T00:00"]);
        assert_eq!(nexts("0 12 * * 7", "UTC", "2026-12-22T00:00", 1), ["2026-12-27T12:00"]);
        assert_eq!(nexts("5/30 0 * * *", "UTC", "2026-12-22T00:00", 2), ["2026-12-22T00:05", "2026-12-22T00:35"]);
        assert_eq!(When::parse("@daily").unwrap(), When::parse("0 0 * * *").unwrap());
        assert_eq!(nexts("@hourly", "UTC", "2026-12-22T00:00", 1), ["2026-12-22T01:00"]);
    }

    #[test]
    fn a_time_the_clock_skips_or_repeats_comes_once() {
        // New York, 2026: 02:00 to 03:00 is skipped on March 8, 01:00 to 02:00 comes twice on November 1.
        assert_eq!(nexts("2:30", "America/New_York", "2026-03-07T12:00", 2), ["2026-03-08T07:30", "2026-03-09T06:30"]);
        assert_eq!(nexts("1:30", "America/New_York", "2026-11-01T00:00", 2), ["2026-11-01T05:30", "2026-11-02T06:30"]);
    }

    #[test]
    fn after_a_while_off_only_the_last_time_counts_and_only_if_it_is_recent() {
        let (nine, utc) = (When::parse("9:00").unwrap(), TimeZone::UTC);
        let hour = 3_600_000;
        let last = ms("2026-12-20T09:00");
        assert_eq!(nine.due(last, ms("2026-12-21T08:59"), hour, &utc), Due::NotYet);
        assert_eq!(nine.due(last, ms("2026-12-23T09:40"), hour, &utc), Due::At(ms("2026-12-23T09:00")));
        assert_eq!(nine.due(last, ms("2026-12-23T10:01"), hour, &utc), Due::Missed(ms("2026-12-21T09:00")));
        assert_eq!(nine.due(last, ms("2026-12-21T09:00"), 0, &utc), Due::At(ms("2026-12-21T09:00")));
        let every = When::parse("every 1h").unwrap();
        assert_eq!(every.due(last, ms("2026-12-20T12:10"), 0, &utc), Due::Missed(ms("2026-12-20T12:00")));
        assert_eq!(every.due(last, ms("2026-12-20T12:10"), hour, &utc), Due::At(ms("2026-12-20T12:00")));
        // Looked at a moment later than its time.
        assert_eq!(every.due(last, ms("2026-12-20T12:00") + 2_000, 0, &utc), Due::At(ms("2026-12-20T12:00")));
        assert_eq!(nine.due(last, ms("2026-12-21T09:00") + 2_000, 0, &utc), Due::At(ms("2026-12-21T09:00")));
    }

    #[test]
    fn events_name_what_happens_and_to_whom() {
        let event = |text: &str| match When::parse(text).unwrap() {
            When::Event(trigger) => trigger,
            other => panic!("{other:?}"),
        };
        let done = event("on done of @ada");
        assert_eq!(done, Trigger { on: On::Done, label: Some(("herdr.bot".into(), "ada".into())) });
        assert!(done.status(Some(Status::Working), Status::Done) && done.status(Some(Status::Working), Status::Idle));
        assert!(!done.status(Some(Status::Done), Status::Idle) && !done.status(None, Status::Idle));
        let blocked = event("on blocked");
        assert!(blocked.status(None, Status::Blocked) && !blocked.status(Some(Status::Blocked), Status::Blocked));
        assert_eq!(event("on exited where ci=main").label, Some(("ci".into(), "main".into())));
        assert_eq!(event("on label ci=red").on, On::Label("ci".into(), Some("red".into())));
        assert_eq!(event("on label ci").on, On::Label("ci".into(), None));
    }

    #[test]
    fn at_every_is_every_and_as_often_at_the_most() {
        assert_eq!(When::parse("@every 30m").unwrap(), When::parse("every 30m").unwrap());
        assert_eq!(When::parse("@every 1m").unwrap(), When::Every(MIN_EVERY_MS));
        assert_eq!(nexts("@every 2h", "UTC", "2026-12-22T00:00", 2), ["2026-12-22T02:00", "2026-12-22T04:00"]);
        for text in ["@every", "@every 59s", "@every 30s", "@every 90s", "@every 0m", "@every 400d", "@every 1m 2m"] {
            assert!(When::parse(text).is_err(), "{text}");
        }
        assert!(!When::parse("@every 5m").unwrap().is_once() && !When::parse("@every 5m").unwrap().is_event());
    }

    #[test]
    fn a_single_time_comes_once_on_the_routines_clock() {
        let seoul = zone("Asia/Seoul").unwrap();
        for text in ["at 2026-12-31 09:00", "at 2026-12-31T09:00", "AT  2026-12-31   9:00", "at 2026-12-31 09:00:00"] {
            let when = When::parse(text).unwrap();
            assert!(when.is_once() && !when.is_event(), "{text}");
            assert_eq!(when.once_ms(&seoul), Some(ms("2026-12-31T00:00")), "{text}");
            assert_eq!(when.once_ms(&TimeZone::UTC), Some(ms("2026-12-31T09:00")), "{text}");
        }
        let when = When::parse("at 2026-12-31T09:00:30").unwrap();
        assert_eq!(when.once_ms(&TimeZone::UTC), Some(ms("2026-12-31T09:00") + 30_000));
        // Before it, it is next; from it on, nothing is.
        let (when, at) = (When::parse("at 2026-12-31 09:00").unwrap(), ms("2026-12-31T09:00"));
        assert_eq!(when.next(0, &TimeZone::UTC), Some(at));
        assert_eq!(when.next(at - 1, &TimeZone::UTC), Some(at));
        assert_eq!(when.next(at, &TimeZone::UTC), None);
        assert_eq!(when.next(at + 1, &TimeZone::UTC), None);
        assert!(When::parse("every 1h").unwrap().once_ms(&TimeZone::UTC).is_none());

        let (since, hour) = (ms("2026-12-30T00:00"), 3_600_000);
        assert_eq!(when.due(since, at - 1, hour, &TimeZone::UTC), Due::NotYet);
        assert_eq!(when.due(since, at, 0, &TimeZone::UTC), Due::At(at));
        assert_eq!(when.due(since, at + 2_000, 0, &TimeZone::UTC), Due::At(at));
        assert_eq!(when.due(since, at + hour, hour, &TimeZone::UTC), Due::At(at));
        // The machine was off for longer than its grace.
        assert_eq!(when.due(since, at + hour + 1, hour, &TimeZone::UTC), Due::Missed(at));
        // Once it was dealt with, it never comes again.
        assert_eq!(when.due(at, at + 5 * hour, hour, &TimeZone::UTC), Due::NotYet);

        // A time that the clock skips comes as much later, as with cron.
        let skipped = When::parse("at 2026-03-08 02:30").unwrap();
        assert_eq!(skipped.once_ms(&zone("America/New_York").unwrap()), Some(ms("2026-03-08T07:30")));

        for text in [
            "at", "at soon", "at 2026-13-01 09:00", "at 2026-02-30 09:00", "at 2026-12-31", "at 2026-12-31 25:00", "at 2026-12-31 09:00Z",
            "at 2026-12-31T09:00+09:00", "at 2026-12-31 09:00 UTC", "at 2026-12-31 09:00 10:00", "at 25:00", "in", "in 5", "in 5s", "in 0m",
            "in 400d", "in 20m 5s", "in -5m",
        ] {
            assert!(When::parse(text).is_err(), "{text}");
        }
        // Written without a day, they are no time yet: `resolve_once` gives them one.
        for text in ["at 09:00", "in 20m", "in 30s"] {
            let e = When::parse(text).unwrap_err();
            assert!(e.to_string().contains("2026-12-31"), "{text}: {e}");
        }
    }

    #[test]
    fn a_time_from_now_is_written_out_so_that_it_survives_a_restart() {
        let (utc, seoul) = (TimeZone::UTC, zone("Asia/Seoul").unwrap());
        let now = ms("2026-12-30T10:15");
        let once = |when: &str, now: u64, zone: &TimeZone| resolve_once(when, now, zone).unwrap();
        assert_eq!(once("in 20m", now, &utc), "at 2026-12-30 10:35");
        assert_eq!(once("in 20m", now, &seoul), "at 2026-12-30 19:35");
        assert_eq!(once("IN 2h", now, &utc), "at 2026-12-30 12:15");
        assert_eq!(once("in 1d", now, &utc), "at 2026-12-31 10:15");
        assert_eq!(once("in 2d", now, &utc), "at 2027-01-01 10:15");
        assert_eq!(once("in 30s", now, &utc), "at 2026-12-30 10:15:30");
        assert_eq!(once("in 10s", now + 5_250, &utc), "at 2026-12-30 10:15:15");
        assert_eq!(once("in 1m", now + 42_000, &utc), "at 2026-12-30 10:16:42");
        // The next time the clock shows it: today if that is still to come.
        assert_eq!(once("at 10:16", now, &utc), "at 2026-12-30 10:16");
        assert_eq!(once("at 10:15", now, &utc), "at 2026-12-31 10:15");
        assert_eq!(once("at 9:00", now, &utc), "at 2026-12-31 09:00");
        assert_eq!(once("at 09:00", ms("2026-12-31T23:30"), &utc), "at 2027-01-01 09:00");
        // In Seoul it is 19:15.
        assert_eq!(once("at 19:30", now, &seoul), "at 2026-12-30 19:30");
        assert_eq!(once("at 09:00", now, &seoul), "at 2026-12-31 09:00");
        // New York skips 02:00 to 03:00 on March 8: it comes as much later.
        let new_york = zone("America/New_York").unwrap();
        assert_eq!(once("at 02:30", ms("2026-03-08T05:00"), &new_york), "at 2026-03-08 03:30");
        // A full time is only tidied, also one that is past.
        assert_eq!(once("at  2026-12-31T09:00", now, &utc), "at 2026-12-31 09:00");
        assert_eq!(once("at 2020-01-01 9:00:05", now, &utc), "at 2020-01-01 09:00:05");
        // What it writes reads as the same time, whenever it is read.
        for (text, later) in [("in 20m", 20 * 60_000), ("in 30s", 30_000), ("in 3d", 3 * 86_400_000)] {
            for zone in [&utc, &seoul, &new_york] {
                let when = When::parse(&once(text, now, zone)).unwrap();
                assert_eq!(when.once_ms(zone), Some(now + later), "{text}");
                assert_eq!(resolve_once(&once(text, now, zone), now + 99_999_999, zone).unwrap(), once(text, now, zone));
            }
        }
        // Anything else is left as it is.
        assert_eq!(once(" every  30m ", now, &utc), "every 30m");
        assert_eq!(once("on done of ada", now, &utc), "on done of ada");
        assert_eq!(once("soon", now, &utc), "soon");
        for text in ["in 5s", "in 400d", "in 5", "at 25:00", "at 2026-12-31", "at 2026-12-31 09:00Z"] {
            assert!(resolve_once(text, now, &utc).is_err(), "{text}");
        }
    }

    #[test]
    fn events_from_outside_name_their_source_and_what_fits() {
        let outside = |text: &str| match When::parse(text).unwrap() {
            When::External(trigger) => trigger,
            other => panic!("{other:?}"),
        };
        let filter = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<BTreeMap<_, _>>();
        let slack = outside("on slack.message in #releases");
        assert_eq!((slack.source.as_str(), slack.event.as_str(), slack.kind().as_str()), ("slack", "message", "slack.message"));
        assert_eq!(slack.filter, filter(&[("channel", "releases")]));
        assert_eq!(outside("on slack.message").filter, filter(&[]));
        assert_eq!(
            outside("on Slack.Message in releases from=@ada contains=\"deploy failed\"").filter,
            filter(&[("channel", "releases"), ("from", "@ada"), ("contains", "deploy failed")])
        );
        assert_eq!(outside("on slack.message channel=#ops contains=down").filter, filter(&[("channel", "#ops"), ("contains", "down")]));
        let github = outside("on github.pr_opened repo=me/app author=ada");
        assert_eq!((github.source.as_str(), github.event.as_str()), ("github", "pr_opened"));
        assert_eq!(github.filter, filter(&[("repo", "me/app"), ("author", "ada")]));
        for event in ["issue_opened", "push", "pr_merged"] {
            assert_eq!(outside(&format!("on github.{event} repo=me/app")).kind(), format!("github.{event}"));
        }
        let mail = outside("on mail.received from=@bank.com subject=\"Your invoice\"");
        assert_eq!(mail.kind(), "mail.received");
        assert_eq!(mail.filter, filter(&[("from", "@bank.com"), ("subject", "Your invoice")]));
        let hook = outside("on webhook deploy");
        assert_eq!((hook.source.as_str(), hook.event.as_str(), hook.kind().as_str()), ("webhook", "received", "webhook"));
        assert_eq!(hook.filter, filter(&[("name", "deploy")]));
        assert_eq!(outside("on WEBHOOK Deploy env=prod").filter, filter(&[("name", "deploy"), ("env", "prod")]));
        // Any other source that tells events.
        let other = outside("on linear.issue_created team=core priority=1");
        assert_eq!((other.kind().as_str(), other.filter.len()), ("linear.issue_created", 2));
        assert!(When::parse("on webhook deploy").unwrap().is_event() && !When::parse("on webhook deploy").unwrap().is_once());
        assert_eq!(When::parse("on webhook deploy").unwrap().next(0, &TimeZone::UTC), None);
        assert_eq!(When::parse("on webhook deploy").unwrap().due(0, 1 << 40, 0, &TimeZone::UTC), Due::NotYet);

        for text in [
            "on webhook", "on webhook a/b", "on webhook de ploy", "on slack.", "on .message", "on slack.message in", "on slack.message #releases",
            "on github.pr_opened in #releases", "on github.pr_opened repo=app", "on github.pr_opened repo=/app", "on github.pr_opened repo=a/b/c",
            "on github.pr_opened repo=", "on github.pr_opened =x", "on github.pr_opened repo=me/app repo=me/other", "on mail.received from",
            "on mail.received subject=\"open", "on sl ack.message", "on slack.me$sage", "on a.b.c", "on mail.received a=1 b=2 c=3 d=4 e=5 f=6 g=7 h=8 i=9",
        ] {
            assert!(When::parse(text).is_err(), "{text}");
        }
        let long = format!("on mail.received subject={}", "x".repeat(201));
        assert!(When::parse(&long).is_err());
    }

    #[test]
    fn what_happens_to_terminals_reads_as_before() {
        // None of these became an event from outside.
        for (text, on) in [
            ("on done of ada", On::Done),
            ("on blocked", On::Blocked),
            ("on error where ci=main", On::Error),
            ("on exited", On::Exited),
            ("on label ci=red", On::Label("ci".into(), Some("red".into()))),
            ("on label ci", On::Label("ci".into(), None)),
        ] {
            match When::parse(text).unwrap() {
                When::Event(trigger) => assert_eq!(trigger.on, on, "{text}"),
                other => panic!("{text}: {other:?}"),
            }
            assert!(When::parse(text).unwrap().is_event());
        }
        // A label whose value has a dot is still a label.
        assert_eq!(When::parse("on label v=1.2").unwrap(), When::Event(Trigger { on: On::Label("v".into(), Some("1.2".into())), label: None }));
    }

    #[test]
    fn a_routine_ends_at_a_time_or_with_a_day() {
        let (utc, seoul) = (TimeZone::UTC, zone("Asia/Seoul").unwrap());
        assert_eq!(parse_expiry("2026-12-31T09:00:00Z", &seoul).unwrap(), ms("2026-12-31T09:00"));
        assert_eq!(parse_expiry("2026-12-31T09:00:00+09:00", &utc).unwrap(), ms("2026-12-31T00:00"));
        assert_eq!(parse_expiry("2026-12-31T09:00:00.500Z", &utc).unwrap(), ms("2026-12-31T09:00") + 500);
        assert_eq!(parse_expiry("2026-12-31 09:00", &utc).unwrap(), ms("2026-12-31T09:00"));
        assert_eq!(parse_expiry(" 2026-12-31 09:00 ", &seoul).unwrap(), ms("2026-12-31T00:00"));
        assert_eq!(parse_expiry("2026-12-31T09:00", &seoul).unwrap(), ms("2026-12-31T00:00"));
        // A day alone is all of that day there.
        assert_eq!(parse_expiry("2026-12-31", &utc).unwrap(), ms("2027-01-01T00:00") - 1);
        assert_eq!(parse_expiry("2026-12-31", &seoul).unwrap(), ms("2026-12-31T15:00") - 1);
        for text in ["", "soon", "2026-12-32", "2026-13-01 09:00", "09:00", "tomorrow", "2026-12-31 09:00 UTC", "1767171600"] {
            assert!(parse_expiry(text, &utc).is_err(), "{text}");
        }
    }

    #[test]
    fn what_makes_no_sense_is_refused() {
        for text in [
            "", "soon", "every", "every 30s", "every 0m", "every 400d", "every 99999999999999999999h", "25:00", "9:60", "someday 9:00",
            "* * * *", "60 * * * *", "* * 0 * *", "5-1 * * * *", "*/0 * * * *", "0 0 30 2 *", "on", "on fire", "on label",
            "on done of", "on done of a/b", "on done where x", "on done since x",
        ] {
            assert!(When::parse(text).is_err(), "{text}");
        }
        assert!(zone("Mars/Base").is_err() && zone(&local_zone()).is_ok());
        assert!(zone(&local_zone_name()).is_ok() && !local_zone_name().is_empty());
        assert_eq!(local_zone(), local_zone_name());
        assert_eq!(local_time(ms("2026-12-22T00:00"), &zone("Asia/Seoul").unwrap()), "2026-12-22 09:00 Asia/Seoul");
    }
}
