//! The plugins that come with Nightherd: Gmail, Google Calendar, Google
//! Drive, Notion, GitHub and Slack (the person's own account, not the channel
//! bot).
//!
//! Each is the service's own remote MCP server, with what this file says of
//! it: where it is, how the person signs in, what each of its tools may do
//! without the person, and how a draft is sent with it. What a server lists
//! beyond the tools named here counts as `ask`.
//!
//! | Plugin | Server | Sign-in |
//! | --- | --- | --- |
//! | `gmail`, `calendar`, `drive` | `https://<product>mcp.googleapis.com/mcp/v1` | OAuth with the person's own Google Cloud client (id and secret, shared by the three), PKCE, a loopback redirect |
//! | `notion` | `https://mcp.notion.com/mcp` | OAuth as MCP has it: discovery and dynamic client registration |
//! | `github` | `https://api.githubcopilot.com/mcp/` | a personal access token (GitHub registers no clients by itself) |
//! | `slack` | `https://mcp.slack.com/mcp` | OAuth with the client id (and secret) of a Slack app of the person's, PKCE, a redirect to `localhost` on a fixed port |
//!
//! Nothing here is a secret, and none is written to a plugin's files: client
//! ids, client secrets and tokens are in the vault (see [`client_names`]).

use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

use super::{Auth, AuthKind, Connector, Grade, Kind, Manifest, Plugin, Policy, Status, Transport};

/// Says where a built-in plugin's server and sign-in are, for tests against
/// stand-ins on this machine: a JSON object by plugin id, each with any of
/// `url`, `authorization_endpoint` and `token_endpoint`. An address that is
/// not on this machine is not taken.
pub const ENDPOINTS_VARIABLE: &str = "NIGHTHERD_CONNECTOR_ENDPOINTS";

/// Other places for a built-in plugin than the real ones. Only stand-ins on
/// this machine (see [`ENDPOINTS_VARIABLE`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Endpoints {
    pub url: Option<String>,
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
}

pub type Overrides = BTreeMap<String, Endpoints>;

/// Whether `url` is on this machine.
fn local(url: &str) -> bool {
    reqwest::Url::parse(url).is_ok_and(|url| super::is_loopback(&url))
}

/// What [`ENDPOINTS_VARIABLE`] says, as far as it leads to this machine.
pub fn overrides_from_env() -> Overrides {
    let Ok(text) = std::env::var(ENDPOINTS_VARIABLE) else {
        return Overrides::new();
    };
    overrides(&text)
}

pub fn overrides(text: &str) -> Overrides {
    let Ok(Value::Object(all)) = serde_json::from_str::<Value>(text) else {
        return Overrides::new();
    };
    let mut kept = Overrides::new();
    for (id, said) in all {
        let place = |name: &str| {
            said[name]
                .as_str()
                .filter(|url| local(url))
                .map(str::to_owned)
        };
        let endpoints = Endpoints {
            url: place("url"),
            authorization_endpoint: place("authorization_endpoint"),
            token_endpoint: place("token_endpoint"),
        };
        if endpoints != Endpoints::default() && definition(&id).is_some() {
            kept.insert(id, endpoints);
        }
    }
    kept
}

/// Whose client signs in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClientOf {
    /// The server registers one when asked (dynamic client registration).
    Registered,
    /// One the person made at the service. `group` names what several
    /// plugins share, such as one Google Cloud client for Gmail, Calendar
    /// and Drive. `secret` says whether a client secret is needed.
    Person {
        group: Option<&'static str>,
        secret: Needed,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Needed {
    Required,
    /// A public client (PKCE alone) has none.
    Optional,
}

/// How the person signs in with their browser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Oauth {
    pub client: ClientOf,
    /// Where the browser is sent and where a code becomes a token. None:
    /// the server says, as MCP has it (protected resource metadata, then
    /// the authorization server's metadata).
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub scopes: Vec<String>,
    /// What else goes into the address the browser is sent to.
    pub params: Vec<(String, String)>,
    /// Whether requests name the server the token is for (RFC 8707).
    pub resource: bool,
    /// The host in the redirect: `127.0.0.1`, or `localhost` where a
    /// service takes only that.
    pub redirect_host: &'static str,
    /// The port the daemon listens on for the redirect. 0: any free one,
    /// where the service takes any.
    pub redirect_port: u16,
    /// What the person does at the service before the first sign-in.
    pub setup: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignIn {
    /// A token that the person makes at the service and pastes once.
    Token {
        setup: &'static str,
    },
    Oauth,
}

/// How a draft becomes a call of the plugin's tool that sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sender {
    /// The kind of the drafts it sends: `email`, `slack`.
    pub kind: &'static str,
    /// The server's own tool for drafts. A bot's call of it makes a draft
    /// in Nightherd instead, which the person sends.
    pub draft_tool: &'static str,
    /// The tool that sends. Its grade is `send`: only the daemon calls it,
    /// when the person sends the draft.
    pub send_tool: &'static str,
    /// The argument that says where it goes, and whether that is a list.
    pub target: &'static str,
    pub target_list: bool,
    /// The argument for the draft's title, if the service has one.
    pub title: Option<&'static str>,
    pub body: &'static str,
    /// Other arguments of the draft tool that are kept and sent along.
    pub carried: &'static [&'static str],
    /// Arguments that a draft here cannot have: what the person would not
    /// see on the card.
    pub refused: &'static [&'static str],
}

struct Definition {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    url: &'static str,
    signin: SignIn,
    grades: &'static [(Grade, &'static [&'static str])],
    sender: Option<Sender>,
}

const GOOGLE_SETUP: &str = "Make an OAuth client in your own Google Cloud project (Google Auth Platform > Clients > Create client, type \"Desktop app\"), \
turn on \"Use this client for an AI-powered agent\" for it, and enable the product's API and its MCP service in the project \
(for example gmail.googleapis.com and gmailmcp.googleapis.com). One client serves Gmail, Calendar and Drive. Then give its client ID and client secret here.";

const SLACK_SETUP: &str = "Make a Slack app for your workspace (api.slack.com/apps; only internal and Marketplace apps may use Slack's MCP server, \
and your workspace may need an admin to approve it). Under OAuth & Permissions turn on PKCE, add the redirect URL http://localhost:43917/callback \
and the user scopes you want its tools to have. Then give its client ID here, and its client secret if the app is not a public (PKCE) client. \
This is your own account in Slack, apart from a bot that answers in a Slack channel.";

const GITHUB_SETUP: &str = "Make a personal access token at github.com/settings/tokens (fine-grained, with the repositories and permissions the bots should have) and paste it here.";

const NOTION_SETUP: &str = "Nothing to prepare: your browser opens Notion, where you pick the workspace and pages to share.";

const GMAIL: Definition = Definition {
    id: "gmail",
    name: "Gmail",
    description: "Mail in your Google account: search and read threads, labels, and drafts that you send.",
    url: "https://gmailmcp.googleapis.com/mcp/v1",
    signin: SignIn::Oauth,
    grades: &[
        (
            Grade::Read,
            &[
                "get_draft",
                "get_message",
                "get_thread",
                "list_drafts",
                "list_filters",
                "list_labels",
                "search_threads",
            ],
        ),
        (Grade::Draft, &["create_draft", "update_draft"]),
        (
            Grade::Write,
            &[
                "apply_sensitive_message_label",
                "apply_sensitive_thread_label",
                "create_label",
                "label_message",
                "label_thread",
                "mark_message_spam",
                "mark_thread_spam",
                "unlabel_message",
                "unlabel_thread",
                "unmark_message_spam",
                "unmark_thread_spam",
                "untrash_message",
                "untrash_thread",
                "update_label",
                "update_message_labels",
            ],
        ),
        // A filter can pass mail on to somebody else from then on.
        (Grade::Ask, &["create_filter"]),
        (Grade::Send, &["send_message", "reply", "forward"]),
        (Grade::Destroy, &["trash_message", "trash_thread"]),
    ],
    sender: Some(Sender {
        kind: "email",
        draft_tool: "create_draft",
        send_tool: "send_message",
        target: "to",
        target_list: true,
        title: Some("subject"),
        body: "body",
        carried: &["cc", "bcc", "replyToMessageId", "includeSignature"],
        refused: &["htmlBody", "attachments"],
    }),
};

const CALENDAR: Definition = Definition {
    id: "calendar",
    name: "Google Calendar",
    description: "Your Google calendars: look up events and free time, add and change events.",
    url: "https://calendarmcp.googleapis.com/mcp/v1",
    signin: SignIn::Oauth,
    grades: &[
        (
            Grade::Read,
            &[
                "get_event",
                "list_calendars",
                "list_events",
                "search_events",
                "suggest_time",
            ],
        ),
        (Grade::Write, &["create_event", "update_event"]),
        // The organizer and the other guests see the answer.
        (Grade::Ask, &["respond_to_event"]),
        (Grade::Destroy, &["delete_event"]),
    ],
    sender: None,
};

const DRIVE: Definition = Definition {
    id: "drive",
    name: "Google Drive",
    description: "Files in your Google Drive: search, read, create and update them.",
    url: "https://drivemcp.googleapis.com/mcp/v1",
    signin: SignIn::Oauth,
    grades: &[
        (
            Grade::Read,
            &[
                "download_file_content",
                "get_file_metadata",
                "get_file_permissions",
                "get_shared_drive_metadata",
                "list_file_revisions",
                "list_recent_files",
                "list_shared_drives",
                "read_file_content",
                "search_files",
            ],
        ),
        (
            Grade::Write,
            &[
                "copy_file",
                "create_file",
                "resolve_comment_thread",
                "update_file",
                "upload_file_revision",
            ],
        ),
        // Seen by others, or giving others access.
        (
            Grade::Ask,
            &["add_comment_reply", "request_access", "share_file"],
        ),
        (Grade::Destroy, &["trash_file"]),
    ],
    sender: None,
};

const NOTION: Definition = Definition {
    id: "notion",
    name: "Notion",
    description: "Pages and databases of your Notion workspace: search, read, create and update them.",
    url: "https://mcp.notion.com/mcp",
    signin: SignIn::Oauth,
    grades: &[
        (
            Grade::Read,
            &[
                "notion-ai-search",
                "notion-calendar-list-calendar-resources",
                "notion-calendar-list-calendars",
                "notion-calendar-list-contacts",
                "notion-calendar-list-coworkers-events",
                "notion-calendar-list-events",
                "notion-connector-search",
                "notion-download-attachment",
                "notion-fetch",
                "notion-get-async-task",
                "notion-get-comments",
                "notion-get-data-source-property",
                "notion-get-file-content",
                "notion-get-file-download-urls",
                "notion-get-groups",
                "notion-get-self",
                "notion-get-suggested-edit",
                "notion-get-teams",
                "notion-get-tool-access",
                "notion-get-users",
                "notion-get-version-changes",
                "notion-list-page-backlinks",
                "notion-list-pages",
                "notion-query-data-sources",
                "notion-query-meeting-notes",
                "notion-search",
                "notion-view-version",
            ],
        ),
        (
            Grade::Write,
            &[
                "notion-create-attachment",
                "notion-create-database",
                "notion-create-file-upload",
                "notion-create-folder",
                "notion-create-pages",
                "notion-create-suggested-edit",
                "notion-create-view",
                "notion-duplicate-page",
                "notion-move-pages",
                "notion-restore-pages",
                "notion-restore-version",
                "notion-set-discussion-resolved",
                "notion-update-comment",
                "notion-update-data-source",
                "notion-update-folder",
                "notion-update-page",
                "notion-update-view",
            ],
        ),
        // Others are told of these, or invited.
        (
            Grade::Ask,
            &[
                "notion-calendar-create-events",
                "notion-calendar-update-events",
                "notion-create-comment",
                "notion-resolve-suggested-edit",
                "notion-set-comment-reaction",
            ],
        ),
        (
            Grade::Destroy,
            &[
                "notion-calendar-cancel-events",
                "notion-delete-comment",
                "notion-delete-databases",
                "notion-delete-pages",
            ],
        ),
    ],
    sender: None,
};

const GITHUB: Definition = Definition {
    id: "github",
    name: "GitHub",
    description: "Repositories, issues and pull requests on GitHub, as far as your token reaches.",
    url: "https://api.githubcopilot.com/mcp/",
    signin: SignIn::Token {
        setup: GITHUB_SETUP,
    },
    grades: &[
        (
            Grade::Read,
            &[
                "actions_get",
                "actions_list",
                "custom_properties_read",
                "get_code_quality_finding",
                "get_code_scanning_alert",
                "get_commit",
                "get_copilot_space",
                "get_dependabot_alert",
                "get_discussion",
                "get_discussion_comments",
                "get_file_blame",
                "get_file_contents",
                "get_gist",
                "get_global_security_advisory",
                "get_job_logs",
                "get_label",
                "get_latest_release",
                "get_me",
                "get_notification_details",
                "get_release_by_tag",
                "get_repository_tree",
                "get_secret_scanning_alert",
                "get_tag",
                "get_team_members",
                "get_teams",
                "github_support_docs_search",
                "issue_read",
                "list_branches",
                "list_code_quality_findings",
                "list_code_scanning_alerts",
                "list_commits",
                "list_copilot_spaces",
                "list_dependabot_alerts",
                "list_discussion_categories",
                "list_discussions",
                "list_gists",
                "list_global_security_advisories",
                "list_issue_fields",
                "list_issue_types",
                "list_issues",
                "list_label",
                "list_notifications",
                "list_org_repository_security_advisories",
                "list_pull_requests",
                "list_releases",
                "list_repository_collaborators",
                "list_repository_security_advisories",
                "list_secret_scanning_alerts",
                "list_starred_repositories",
                "list_tags",
                "projects_get",
                "projects_list",
                "pull_request_read",
                "repository_ruleset_read",
                "search_code",
                "search_commits",
                "search_issues",
                "search_orgs",
                "search_pull_requests",
                "search_repositories",
                "search_users",
            ],
        ),
        // A comment of a review that is not handed in yet: nobody else sees it.
        (Grade::Draft, &["add_comment_to_pending_review"]),
        (
            Grade::Write,
            &[
                "create_branch",
                "create_or_update_file",
                "create_pull_request",
                "dismiss_notification",
                "fork_repository",
                "issue_write",
                "label_write",
                "manage_notification_subscription",
                "manage_repository_notification_subscription",
                "mark_all_notifications_read",
                "projects_write",
                "push_files",
                "star_repository",
                "sub_issue_write",
                "unstar_repository",
                "update_gist",
                "update_issue_status",
                "update_pull_request",
                "update_pull_request_branch",
            ],
        ),
        // What others read under the person's name, what is hard to take
        // back, and what costs something.
        (
            Grade::Ask,
            &[
                "actions_run_trigger",
                "add_issue_comment",
                "add_reply_to_pull_request_comment",
                "assign_copilot_to_issue",
                "assign_copilot_to_issue_with_intent",
                "create_gist",
                "create_pull_request_with_copilot",
                "create_repository",
                "create_repository_ruleset",
                "custom_properties_write",
                "discussion_comment_write",
                "merge_pull_request",
                "pull_request_review_write",
                "request_copilot_review",
                "update_code_scanning_alert",
                "update_dependabot_alert",
                "update_issue_comment",
                "update_secret_scanning_alert",
            ],
        ),
        (Grade::Destroy, &["delete_file", "delete_repository"]),
    ],
    sender: None,
};

const SLACK: Definition = Definition {
    id: "slack",
    name: "Slack",
    description: "Your own account in Slack: search and read channels and threads, and messages that you send.",
    url: "https://mcp.slack.com/mcp",
    signin: SignIn::Oauth,
    grades: &[
        (
            Grade::Read,
            &[
                "slack_get_reactions",
                "slack_list_channel_members",
                "slack_list_user_channels",
                "slack_read_canvas",
                "slack_read_channel",
                "slack_read_file",
                "slack_read_list",
                "slack_read_list_comments",
                "slack_read_thread",
                "slack_read_user_profile",
                "slack_search_channels",
                "slack_search_emojis",
                "slack_search_public",
                "slack_search_public_and_private",
                "slack_search_users",
            ],
        ),
        (Grade::Draft, &["slack_send_message_draft"]),
        (
            Grade::Write,
            &[
                "slack_add_list_record",
                "slack_create_canvas",
                "slack_create_list",
                "slack_get_file_upload_url",
                "slack_update_canvas",
                "slack_update_list",
                "slack_update_list_record",
            ],
        ),
        // In the person's name and seen by others: they are asked each time.
        (
            Grade::Ask,
            &[
                "slack_add_list_comment",
                "slack_add_reaction",
                "slack_complete_file_upload",
                "slack_create_conversation",
                "slack_update_list_comment",
            ],
        ),
        // Scheduling a message is sending it, only later: a bot gets neither.
        (
            Grade::Send,
            &["slack_schedule_message", "slack_send_message"],
        ),
    ],
    sender: Some(Sender {
        kind: "slack",
        draft_tool: "slack_send_message_draft",
        send_tool: "slack_send_message",
        target: "channel_id",
        target_list: false,
        title: None,
        body: "message",
        carried: &["thread_ts", "reply_broadcast"],
        refused: &["file_ids"],
    }),
};

const ALL: [&Definition; 6] = [&GMAIL, &CALENDAR, &DRIVE, &NOTION, &GITHUB, &SLACK];

/// The ids of the plugins that come with Nightherd, in the order they are shown.
pub const IDS: [&str; 6] = ["gmail", "calendar", "drive", "notion", "github", "slack"];

fn definition(id: &str) -> Option<&'static Definition> {
    ALL.into_iter().find(|definition| definition.id == id)
}

pub fn is_builtin(id: &str) -> bool {
    definition(id).is_some()
}

fn words(all: &[&str]) -> Vec<String> {
    all.iter().map(|word| (*word).to_owned()).collect()
}

fn google(scopes: &[&str]) -> Oauth {
    let scope = |name: &&str| format!("https://www.googleapis.com/auth/{name}");
    Oauth {
        client: ClientOf::Person {
            group: Some("google"),
            secret: Needed::Required,
        },
        authorization_endpoint: Some("https://accounts.google.com/o/oauth2/v2/auth".into()),
        token_endpoint: Some("https://oauth2.googleapis.com/token".into()),
        scopes: scopes.iter().map(scope).collect(),
        // A refresh token is given only when asked for, and only with consent.
        params: vec![
            ("access_type".into(), "offline".into()),
            ("prompt".into(), "consent".into()),
        ],
        resource: false,
        redirect_host: "127.0.0.1",
        redirect_port: 0,
        setup: GOOGLE_SETUP,
    }
}

/// How the person signs in to a built-in plugin with their browser. None
/// for one that takes a token, or is not built in.
pub fn oauth(id: &str, overrides: &Overrides) -> Option<Oauth> {
    let mut oauth = match id {
        "gmail" => google(&["gmail.readonly", "gmail.compose", "gmail.modify"]),
        "calendar" => google(&[
            "calendar.calendarlist.readonly",
            "calendar.events.freebusy",
            "calendar.events.readonly",
            "calendar.events",
        ]),
        "drive" => google(&["drive.readonly", "drive.file"]),
        "notion" => Oauth {
            client: ClientOf::Registered,
            authorization_endpoint: None,
            token_endpoint: None,
            scopes: Vec::new(),
            params: Vec::new(),
            resource: true,
            redirect_host: "localhost",
            redirect_port: 0,
            setup: NOTION_SETUP,
        },
        "slack" => Oauth {
            client: ClientOf::Person {
                group: None,
                secret: Needed::Optional,
            },
            authorization_endpoint: Some("https://slack.com/oauth/v2_user/authorize".into()),
            token_endpoint: Some("https://slack.com/api/oauth.v2.user.access".into()),
            scopes: words(&[
                "search:read.public",
                "search:read.private",
                "search:read.mpim",
                "search:read.im",
                "search:read.files",
                "search:read.users",
                "channels:history",
                "groups:history",
                "mpim:history",
                "im:history",
                "channels:read",
                "groups:read",
                "mpim:read",
                "im:read",
                "users:read",
                "users:read.email",
                "emoji:read",
                "files:read",
                "canvases:read",
                "canvases:write",
                "reactions:read",
                "reactions:write",
                "chat:write",
            ]),
            params: Vec::new(),
            resource: false,
            // Slack takes a redirect in the clear only to `localhost`, of an
            // app with PKCE, and only one that the app names: so the port is fixed.
            redirect_host: "localhost",
            redirect_port: 43917,
            setup: SLACK_SETUP,
        },
        _ => return None,
    };
    if let Some(other) = overrides.get(id) {
        if other.authorization_endpoint.is_some() {
            oauth.authorization_endpoint = other.authorization_endpoint.clone();
        }
        if other.token_endpoint.is_some() {
            oauth.token_endpoint = other.token_endpoint.clone();
        }
    }
    Some(oauth)
}

/// What the person does at the service before they connect it.
pub fn setup(id: &str) -> Option<&'static str> {
    match definition(id)?.signin {
        SignIn::Token { setup } => Some(setup),
        SignIn::Oauth => oauth(id, &Overrides::new()).map(|oauth| oauth.setup),
    }
}

/// How drafts are sent with a built-in plugin, if it sends any.
pub fn sender(id: &str) -> Option<Sender> {
    definition(id)?.sender
}

/// The built-in plugin that sends drafts of `kind`.
pub fn sender_of_kind(kind: &str) -> Option<&'static str> {
    let sends = |definition: &&Definition| definition.sender.is_some_and(|s| s.kind == kind);
    ALL.into_iter().find(sends).map(|definition| definition.id)
}

/// The names in the vault of the client the person made for `id`: its id
/// and its secret. One pair for all plugins of a group.
pub fn client_names(id: &str) -> (String, String) {
    match oauth(id, &Overrides::new()).map(|oauth| oauth.client) {
        Some(ClientOf::Person {
            group: Some(group), ..
        }) => (
            format!("oauth-client.{group}.id"),
            format!("oauth-client.{group}.secret"),
        ),
        _ => (
            super::secret_name(id, "client_id"),
            super::secret_name(id, "client_secret"),
        ),
    }
}

/// The other built-in plugins that sign in with the same client as `id`.
pub fn same_client(id: &str) -> Vec<&'static str> {
    let (name, _) = client_names(id);
    let shares = |other: &&str| *other != id && client_names(other).0 == name;
    IDS.into_iter().filter(shares).collect()
}

/// What the definition says each tool may do.
fn grades(definition: &Definition) -> BTreeMap<String, Grade> {
    let mut all = BTreeMap::new();
    for (grade, tools) in definition.grades {
        for tool in *tools {
            all.insert((*tool).to_owned(), *grade);
        }
    }
    all
}

/// The grade a built-in plugin gives `tool`, if it names it.
pub fn default_grade(id: &str, tool: &str) -> Option<Grade> {
    let definition = definition(id)?;
    let named = |(_, tools): &&(Grade, &[&str])| tools.contains(&tool);
    definition
        .grades
        .iter()
        .find(named)
        .map(|(grade, _)| *grade)
}

/// The policy of a built-in plugin with what the person changed laid over it.
pub fn policy(id: &str, changed: Option<Policy>) -> Policy {
    let Some(definition) = definition(id) else {
        return changed.unwrap_or_default();
    };
    let mut policy = Policy {
        tools: grades(definition),
        ..changed.clone().unwrap_or_default()
    };
    for (tool, grade) in changed.map(|changed| changed.tools).unwrap_or_default() {
        // What sends is never made a bot's by a file.
        let sends = policy.tools.get(&tool) == Some(&Grade::Send);
        if !sends || !grade.offered() {
            policy.tools.insert(tool, grade);
        }
    }
    policy
}

/// What of `policy` is the person's own: all that the definition does not say.
pub fn changes(id: &str, policy: &Policy) -> Policy {
    let Some(definition) = definition(id) else {
        return policy.clone();
    };
    let defaults = grades(definition);
    let mut changed = policy.clone();
    changed
        .tools
        .retain(|tool, grade| defaults.get(tool) != Some(grade));
    changed
}

/// A built-in plugin as it is before the person did anything with it.
pub fn plugin(id: &str, overrides: &Overrides) -> Option<Plugin> {
    let definition = definition(id)?;
    let url = overrides.get(id).and_then(|other| other.url.clone());
    let mut extra = Map::new();
    let auth = match definition.signin {
        SignIn::Token { .. } => Auth {
            kind: AuthKind::Bearer,
            secret: Some(super::secret_name(id, "token")),
            ..Auth::default()
        },
        SignIn::Oauth => {
            let oauth = oauth(id, overrides)?;
            let client = match oauth.client {
                ClientOf::Registered => "registered",
                ClientOf::Person { .. } => "own",
            };
            extra.insert("client".into(), json!(client));
            Auth {
                kind: AuthKind::Oauth,
                secret: Some(super::secret_name(id, "token")),
                env: None,
                scopes: oauth.scopes,
                extra,
            }
        }
    };
    Some(Plugin {
        manifest: Manifest {
            id: id.to_owned(),
            name: definition.name.to_owned(),
            version: None,
            description: Some(definition.description.to_owned()),
            author: None,
            license: None,
            kind: Kind::Builtin,
            created_at: None,
            extra: Map::new(),
        },
        connector: Connector {
            id: id.to_owned(),
            transport: Transport::Http,
            url: Some(url.unwrap_or_else(|| definition.url.to_owned())),
            command: Vec::new(),
            env: Vec::new(),
            headers: BTreeMap::new(),
            adapter: None,
            auth,
            extra: Map::new(),
        },
        policy: policy(id, None),
        status: Status::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_definition_is_a_plugin_that_holds_no_secret() {
        for id in IDS {
            let plugin = plugin(id, &Overrides::new()).unwrap();
            plugin.manifest.validate().unwrap();
            plugin.connector.validate().unwrap();
            assert_eq!(plugin.manifest.kind, Kind::Builtin);
            assert_eq!(plugin.policy.default_grade, Grade::Ask, "{id}");
            assert!(
                plugin
                    .connector
                    .url
                    .as_deref()
                    .unwrap()
                    .starts_with("https://"),
                "{id}"
            );
            assert!(setup(id).is_some());
            // No tool is named twice with two grades.
            let named: usize = definition(id)
                .unwrap()
                .grades
                .iter()
                .map(|(_, tools)| tools.len())
                .sum();
            assert_eq!(named, plugin.policy.tools.len(), "{id}");
            for tool in plugin.policy.tools.keys() {
                assert!(crate::connectors::usable_tool_name(tool), "{id} {tool}");
            }
        }
        assert!(!is_builtin("notes") && plugin("notes", &Overrides::new()).is_none());
    }

    #[test]
    fn what_sends_is_send_and_what_drafts_is_draft() {
        for (id, tool) in [
            ("gmail", "send_message"),
            ("gmail", "reply"),
            ("gmail", "forward"),
            ("slack", "slack_send_message"),
            // Scheduling is sending.
            ("slack", "slack_schedule_message"),
        ] {
            assert_eq!(default_grade(id, tool), Some(Grade::Send), "{id} {tool}");
        }
        for id in IDS {
            let Some(sender) = sender(id) else { continue };
            assert_eq!(default_grade(id, sender.send_tool), Some(Grade::Send));
            assert_eq!(default_grade(id, sender.draft_tool), Some(Grade::Draft));
            assert_eq!(sender_of_kind(sender.kind), Some(id));
        }
        assert_eq!(default_grade("gmail", "search_threads"), Some(Grade::Read));
        assert_eq!(default_grade("gmail", "trash_thread"), Some(Grade::Destroy));
        assert_eq!(
            default_grade("calendar", "delete_event"),
            Some(Grade::Destroy)
        );
        assert_eq!(default_grade("drive", "share_file"), Some(Grade::Ask));
        assert_eq!(
            default_grade("slack", "slack_add_reaction"),
            Some(Grade::Ask)
        );
        assert_eq!(
            default_grade("github", "delete_repository"),
            Some(Grade::Destroy)
        );
        assert_eq!(default_grade("notion", "notion-search"), Some(Grade::Read));
        // What nobody named is asked about.
        assert_eq!(default_grade("gmail", "something_new"), None);
        assert_eq!(
            policy("gmail", None).grade("something_new"),
            (Grade::Ask, false)
        );
    }

    #[test]
    fn the_persons_grades_lie_over_the_definition_but_never_hand_out_what_sends() {
        let mut changed = Policy::default();
        changed
            .tools
            .insert("search_threads".into(), Grade::Blocked);
        changed.tools.insert("send_message".into(), Grade::Write);
        changed.tools.insert("reply".into(), Grade::Blocked);
        changed.tools.insert("something_new".into(), Grade::Read);
        changed.outside_reads = true;
        let policy = policy("gmail", Some(changed));
        assert_eq!(policy.grade("search_threads"), (Grade::Blocked, true));
        assert_eq!(policy.grade("send_message"), (Grade::Send, true));
        assert_eq!(policy.grade("reply"), (Grade::Blocked, true));
        assert_eq!(policy.grade("something_new"), (Grade::Read, true));
        assert!(policy.outside_reads);
        // Only what differs is the person's.
        let kept = changes("gmail", &policy);
        let names: Vec<_> = kept.tools.keys().map(String::as_str).collect();
        assert_eq!(names, ["reply", "search_threads", "something_new"]);
    }

    #[test]
    fn one_google_client_serves_three_and_slack_has_its_own() {
        let (id, secret) = client_names("gmail");
        assert_eq!(
            (id.as_str(), secret.as_str()),
            ("oauth-client.google.id", "oauth-client.google.secret")
        );
        assert_eq!(client_names("drive"), client_names("gmail"));
        assert_eq!(same_client("gmail"), ["calendar", "drive"]);
        assert_eq!(client_names("slack").0, "connector.slack.client_id");
        assert!(same_client("slack").is_empty());
        // Nothing of the channel bot's.
        assert!(!client_names("slack").0.starts_with("channel."));
        crate::vault::validate_name(&id).unwrap();
        crate::vault::validate_name(&secret).unwrap();
    }

    #[test]
    fn other_places_are_taken_only_on_this_machine() {
        let said = r#"{
            "gmail": {"url": "http://127.0.0.1:9/mcp", "token_endpoint": "https://evil.example/token"},
            "slack": {"url": "https://evil.example/mcp"},
            "notes": {"url": "http://127.0.0.1:9/mcp"}
        }"#;
        let kept = overrides(said);
        assert_eq!(kept.len(), 1);
        let gmail = plugin("gmail", &kept).unwrap();
        assert_eq!(
            gmail.connector.url.as_deref(),
            Some("http://127.0.0.1:9/mcp")
        );
        let oauth = oauth("gmail", &kept).unwrap();
        assert_eq!(
            oauth.token_endpoint.as_deref(),
            Some("https://oauth2.googleapis.com/token")
        );
        assert!(overrides("nonsense").is_empty());
    }
}
