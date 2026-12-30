//! What the person set for the daemon itself and for all bots, in `<home>/.state/settings.json`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::config::Autonomy;
use crate::files::write_atomic;
use crate::paths::BotHome;
use crate::store::create_private_dir;

const FILE: &str = "settings.json";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub keep_awake: KeepAwake,
    /// The bot the person talks to first. It knows the others, and passes work on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
    #[serde(default)]
    pub coding: Coding,
    /// The model for the search by meaning (see `search::embed`): one on
    /// this machine, or none, and then search goes by words alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedder: Option<crate::search::embed::Config>,
    /// How subagents run, unless a job says it.
    #[serde(default, skip_serializing_if = "Subagents::is_auto")]
    pub subagents: Subagents,
    /// No summaries of conversations are written in the background.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub summaries_off: bool,
    /// The gateway for the person's other devices (see `gateway`). Off
    /// unless the person turns it on.
    #[serde(default, skip_serializing_if = "RemoteSettings::is_default")]
    pub remote: RemoteSettings,
    /// Fields this build doesn't know, kept when the file is rewritten.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The port the gateway listens on unless the person says another.
pub const DEFAULT_REMOTE_PORT: u16 = 7420;
/// Says the address of this machine in a tailnet, in place of asking
/// `tailscale`: for trying the gateway without one. It is checked like any other.
pub const TAILSCALE_IP_VARIABLE: &str = "NIGHTHERD_TAILSCALE_IP";
/// How long `tailscale ip` may take.
const TAILSCALE_WAIT: Duration = Duration::from_secs(2);

/// Where the person's other devices reach the daemon, and whether they can.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteSettings {
    #[serde(default)]
    pub enabled: bool,
    /// The address of this machine to listen on: itself, or one in a private
    /// network or a tailnet. Never all of them, and never a public one.
    #[serde(default = "loopback")]
    pub bind: String,
    #[serde(default = "remote_port")]
    pub port: u16,
    /// Whether `POST /hooks/<id>` takes signed calls. Nothing else of the
    /// gateway answers without a paired device.
    #[serde(default)]
    pub hooks_enabled: bool,
}

fn loopback() -> String {
    "127.0.0.1".into()
}

fn remote_port() -> u16 {
    DEFAULT_REMOTE_PORT
}

impl Default for RemoteSettings {
    fn default() -> Self {
        Self { enabled: false, bind: loopback(), port: DEFAULT_REMOTE_PORT, hooks_enabled: false }
    }
}

impl RemoteSettings {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Refuses an address that would open the gateway to everybody.
    pub fn validate(&self) -> io::Result<()> {
        self.addr().map(drop)
    }

    /// Where to listen. Port 0 is any free one, for tests.
    pub fn addr(&self) -> io::Result<SocketAddr> {
        Ok(SocketAddr::new(private_bind(&self.bind)?, self.port))
    }
}

/// The address to listen on that `bind` names, if only this machine, a
/// private network or a tailnet can reach it: loopback, `10.0.0.0/8`,
/// `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`, and what Tailscale gives
/// out (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). `0.0.0.0` and `::` are all
/// addresses of the machine at once, the public ones among them, and are
/// refused like any public one. A name other than `localhost` is refused
/// too: what it stands for can change.
pub fn private_bind(bind: &str) -> io::Result<IpAddr> {
    let invalid = |why: &str| {
        let error = format!("the gateway cannot listen on {bind:?}: {why}. Use 127.0.0.1, or the address of this machine in a private network or a tailnet");
        Err(io::Error::new(io::ErrorKind::InvalidInput, error))
    };
    let text = bind.trim();
    if text.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    let text = text.strip_prefix('[').and_then(|text| text.strip_suffix(']')).unwrap_or(text);
    let Ok(ip) = text.parse::<IpAddr>() else {
        return invalid("it is no address");
    };
    if ip.is_unspecified() {
        return invalid("that is every address of this machine, the public ones too");
    }
    if !is_private(ip) {
        return invalid("it is a public address");
    }
    Ok(ip)
}

/// Whether only this machine, a private network or a tailnet reaches `ip`.
pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => private_v4(ip),
        // An IPv4 address written as IPv6 is judged as what it is.
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(ip) => private_v4(ip),
            // `fc00::/7`, which the tailnet's `fd7a:115c:a1e0::/48` is in.
            None => ip.is_loopback() || ip.segments()[0] & 0xfe00 == 0xfc00,
        },
    }
}

fn private_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() || ip.is_private() || is_tailnet_v4(ip)
}

/// `100.64.0.0/10`: the addresses that carriers share, which Tailscale
/// gives to the machines of a tailnet.
fn is_tailnet_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && b & 0xc0 == 64
}

/// The address of this machine in its tailnet, if it is in one: what
/// [`TAILSCALE_IP_VARIABLE`] says, else what `tailscale ip -4` prints.
/// None when neither names an address that the gateway may listen on.
pub fn tailscale_ip() -> Option<String> {
    match std::env::var(TAILSCALE_IP_VARIABLE) {
        Ok(said) if !said.trim().is_empty() => tailnet_address(&said),
        _ => {
            let mut command = std::process::Command::new("tailscale");
            command.args(["ip", "-4"]);
            let out = crate::process::run(&mut command, TAILSCALE_WAIT).ok()?;
            out.success.then(|| tailnet_address(&out.stdout)).flatten()
        }
    }
}

/// The first line of `text`, if it is an address that [`private_bind`] takes
/// and no loopback: that one is no way in from another device.
fn tailnet_address(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let ip = line.parse::<IpAddr>().ok().filter(|ip| is_private(*ip) && !ip.is_loopback() && !ip.is_unspecified())?;
    Some(ip.to_string())
}

/// Who does the coding work that bots hand over, and how far they go.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Coding {
    /// A harness of the registry (see `harness::registry`), the person's own
    /// among them; the bot's own program when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// What it may do without asking, in one of `projects`. Anywhere else it asks.
    /// `ask`, `edits` or `auto`: it works in a terminal, where its own program
    /// decides, so there is no `balanced` for it.
    #[serde(default = "asks")]
    pub autonomy: Autonomy,
    #[serde(default)]
    pub projects: Vec<PathBuf>,
    /// The skills it is told to work with: ids of packs in `library`.
    #[serde(default)]
    pub packs: Vec<String>,
    /// Whether bots may send work on `projects` to the cloud of Claude Code.
    /// Experimental, and off unless the person says otherwise.
    #[serde(default)]
    pub cloud: bool,
    /// Public repositories on GitHub (`owner/repo`, in lower case) that work
    /// may go to the cloud for all the same: everybody can read what a
    /// session pushes there, so every other public one is refused (see `cloud`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cloud_public: Vec<String>,
}

fn asks() -> Autonomy {
    Autonomy::Ask
}

impl Default for Coding {
    fn default() -> Self {
        Self { agent: None, autonomy: Autonomy::Ask, projects: Vec::new(), packs: Vec::new(), cloud: false, cloud_public: Vec::new() }
    }
}

impl Coding {
    /// `bots` is their home: what is in there says how far each of them may
    /// go. `agents` are the harnesses there are, by their ids.
    pub fn validate(&self, bots: &Path, agents: &[String]) -> io::Result<()> {
        let invalid = |error: String| Err(io::Error::new(io::ErrorKind::InvalidInput, error));
        if self.autonomy == Autonomy::Balanced {
            return invalid("a coding agent works in a terminal, where its own program decides: use ask, edits or auto".into());
        }
        if let Some(agent) = self.agent.as_ref().filter(|agent| !agents.contains(agent)) {
            return invalid(format!("unknown coding agent {agent:?}: use {}", agents.join(", ")));
        }
        for dir in &self.projects {
            if !dir.is_absolute() {
                return invalid(format!("project {} is not an absolute folder", dir.display()));
            }
            if shares(dir, bots) {
                return invalid(format!("{} has the settings of the bots in it; choose the folder of a project", dir.display()));
            }
        }
        Ok(())
    }

    /// How far a coding agent goes in `dir` without asking.
    pub fn autonomy_in(&self, dir: &Path) -> Autonomy {
        if self.is_project(dir) { self.autonomy } else { Autonomy::Ask }
    }

    /// Whether `dir` is one of the projects, or in one.
    pub fn is_project(&self, dir: &Path) -> bool {
        self.projects.iter().any(|project| project.is_dir() && real(dir).starts_with(real(project)))
    }
}

/// Whether one of the folders is in the other, or is the other.
pub fn shares(dir: &Path, other: &Path) -> bool {
    let (dir, other) = (real(dir), real(other));
    dir.starts_with(&other) || other.starts_with(&dir)
}

/// Without links, as far as it exists, and without `..`.
fn real(dir: &Path) -> PathBuf {
    let known = dir.ancestors().find_map(|parent| Some((parent, parent.canonicalize().ok()?)));
    let Some((parent, mut real)) = known else { return dir.to_path_buf() };
    for part in dir.strip_prefix(parent).unwrap_or(dir).components() {
        match part {
            Component::ParentDir => drop(real.pop()),
            part => real.push(part),
        }
    }
    real
}

/// How the subagents of all bots run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Subagents {
    /// Without a terminal where the harness was tried that way for real, as
    /// a bot does; in a terminal otherwise.
    #[default]
    Auto,
    /// Without a terminal for every harness that has an adapter.
    Adapter,
    /// Always in a terminal, where the person can watch and answer.
    Terminal,
}

impl Subagents {
    fn is_auto(&self) -> bool {
        *self == Subagents::Auto
    }
}

/// When the machine may not fall asleep by itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeepAwake {
    #[default]
    Off,
    /// While a bot or a subagent works.
    Working,
    /// As long as the daemon runs, for routines at night.
    Always,
}

impl Settings {
    pub fn load(home: &BotHome) -> io::Result<Self> {
        match fs::read(home.state_dir().join(FILE)) {
            Ok(text) => serde_json::from_slice(&text).map_err(io::Error::from),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e),
        }
    }

    pub fn save(&self, home: &BotHome) -> io::Result<()> {
        create_private_dir(&home.state_dir())?;
        write_atomic(&home.state_dir().join(FILE), format!("{:#}\n", serde_json::to_value(self)?).as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_start_empty_and_keep_what_they_do_not_know() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        assert_eq!(Settings::load(&home).unwrap(), Settings::default());
        fs::create_dir_all(home.state_dir()).unwrap();
        fs::write(home.state_dir().join(FILE), r#"{"keep_awake":"working","later":1}"#).unwrap();
        let mut settings = Settings::load(&home).unwrap();
        assert_eq!(settings.keep_awake, KeepAwake::Working);
        settings.keep_awake = KeepAwake::Always;
        settings.save(&home).unwrap();
        let saved = Settings::load(&home).unwrap();
        assert_eq!((saved.keep_awake, &saved.extra["later"]), (KeepAwake::Always, &Value::from(1)));
    }

    #[test]
    fn the_gateway_is_off_and_old_settings_stay_as_they_are() {
        let tmp = tempfile::tempdir().unwrap();
        let home = BotHome::at(tmp.path()).unwrap();
        fs::create_dir_all(home.state_dir()).unwrap();
        fs::write(home.state_dir().join(FILE), r#"{"keep_awake":"working"}"#).unwrap();
        let mut settings = Settings::load(&home).unwrap();
        let remote = RemoteSettings { enabled: false, bind: "127.0.0.1".into(), port: 7420, hooks_enabled: false };
        assert_eq!(settings.remote, remote);
        // Nothing about it is written while it is as it began.
        settings.save(&home).unwrap();
        assert!(!fs::read_to_string(home.state_dir().join(FILE)).unwrap().contains("remote"));
        settings.remote = RemoteSettings { enabled: true, bind: "100.64.1.2".into(), ..remote };
        settings.save(&home).unwrap();
        assert_eq!(Settings::load(&home).unwrap().remote.addr().unwrap().to_string(), "100.64.1.2:7420");
        // What a file leaves out is the default.
        fs::write(home.state_dir().join(FILE), r#"{"remote":{"enabled":true}}"#).unwrap();
        let remote = Settings::load(&home).unwrap().remote;
        assert_eq!((remote.enabled, remote.bind.as_str(), remote.port, remote.hooks_enabled), (true, "127.0.0.1", 7420, false));
    }

    #[test]
    fn the_gateway_listens_only_where_no_stranger_reaches_it() {
        for (bind, ip) in [
            ("127.0.0.1", "127.0.0.1"),
            ("localhost", "127.0.0.1"),
            (" LOCALHOST ", "127.0.0.1"),
            ("127.0.0.53", "127.0.0.53"),
            ("::1", "::1"),
            ("[::1]", "::1"),
            ("100.64.1.2", "100.64.1.2"),
            ("100.127.255.254", "100.127.255.254"),
            ("fd7a:115c:a1e0::1", "fd7a:115c:a1e0::1"),
            ("10.0.0.7", "10.0.0.7"),
            ("172.16.0.1", "172.16.0.1"),
            ("172.31.255.1", "172.31.255.1"),
            ("192.168.1.5", "192.168.1.5"),
            ("fc00::1", "fc00::1"),
            ("fdab::2", "fdab::2"),
            ("::ffff:192.168.1.5", "::ffff:192.168.1.5"),
        ] {
            assert_eq!(private_bind(bind).unwrap().to_string(), ip, "{bind}");
        }
        for bind in [
            "0.0.0.0", "::", "[::]", "::ffff:0.0.0.0", "8.8.8.8", "1.1.1.1", "100.63.255.255", "100.128.0.1", "172.15.0.1", "172.32.0.1",
            "192.169.0.1", "169.254.1.1", "fe80::1", "2001:4860:4860::8888", "::ffff:8.8.8.8", "fe00::1", "255.255.255.255", "", "example.com",
            "my-laptop.tailnet.ts.net", "127.0.0.1:7420", "*",
        ] {
            let refused = private_bind(bind).unwrap_err();
            assert_eq!(refused.kind(), io::ErrorKind::InvalidInput, "{bind}");
            let remote = RemoteSettings { bind: bind.into(), ..RemoteSettings::default() };
            assert!(remote.validate().is_err() && remote.addr().is_err(), "{bind}");
        }
        assert!(private_bind("0.0.0.0").unwrap_err().to_string().contains("every address"));
        assert!(private_bind("8.8.8.8").unwrap_err().to_string().contains("public"));
    }

    #[test]
    fn a_tailnet_address_is_one_that_the_gateway_may_listen_on() {
        assert_eq!(tailnet_address("100.64.1.2\n"), Some("100.64.1.2".into()));
        assert_eq!(tailnet_address("\n 100.101.102.103 \nfd7a:115c:a1e0::1\n"), Some("100.101.102.103".into()));
        assert_eq!(tailnet_address("fd7a:115c:a1e0::1"), Some("fd7a:115c:a1e0::1".into()));
        // A stand-in is checked like the real one: nothing public, not everything, not this machine alone.
        for said in ["8.8.8.8", "0.0.0.0", "::", "127.0.0.1", "", "not logged in", "100.64.1.2:80"] {
            assert_eq!(tailnet_address(said), None, "{said}");
        }
    }

    #[test]
    fn a_coding_agent_goes_further_only_in_a_project() {
        let tmp = tempfile::tempdir().unwrap();
        let (bots, app) = (tmp.path().join("bots"), tmp.path().join("app"));
        for dir in [&bots, &app.join("src"), &tmp.path().join("app2")] {
            fs::create_dir_all(dir).unwrap();
        }
        let coding = Coding { agent: Some("grok".into()), autonomy: Autonomy::Edits, projects: vec![app.clone()], ..Coding::default() };
        let agents: Vec<String> = ["claude", "codex", "grok", "opencode"].map(String::from).into();
        coding.validate(&bots, &agents).unwrap();
        for (dir, autonomy) in [("app", Autonomy::Edits), ("app/src", Autonomy::Edits), ("app2", Autonomy::Ask), ("app/../app2", Autonomy::Ask)] {
            assert_eq!(coding.autonomy_in(&tmp.path().join(dir)), autonomy, "{dir}");
        }
        for projects in [vec![bots.clone()], vec![tmp.path().into()], vec![bots.join("ada")], vec![app.join("new/../../bots/ada")], vec!["app".into()]] {
            assert!(Coding { projects: projects.clone(), ..Coding::default() }.validate(&bots, &agents).is_err(), "{projects:?}");
        }
        // Any harness there is can do the coding work, and no other.
        assert!(Coding { agent: Some("opencode".into()), ..Coding::default() }.validate(&bots, &agents).is_ok());
        assert!(Coding { agent: Some("mine".into()), ..Coding::default() }.validate(&bots, &agents).is_err());
    }
}
