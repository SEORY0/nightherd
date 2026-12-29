//! `vault`, `audit`, `draft` and `review`: secrets by name, the record of what
//! was decided, what bots prepared for the person to send, and the person's
//! rules for the safety review.

use super::*;
use herdr_bot_daemon::vault::{self, Choice, Vault};
use std::io::IsTerminal;

pub(super) const HELP: &str = "\
Secrets, drafts and the record (yours alone; a bot is refused)
  vault list                the names of the secrets in the vault, and where it
                            keeps them: the system's keychain, or an encrypted
                            file. No command prints a secret
  vault set <name>          store a secret under a name such as github.token. Its
                            value is read from standard input, never from the
                            command line; again to replace it
  vault delete <name>
  draft list [--bot <id>] [--kind <kind>] [--all] [--limit <n>]
                            what bots prepared for you to send, and what waits
                            in the channels' outboxes (kind channel); --all:
                            what was sent or discarded, too
  draft show <id>           all of one
  draft edit <id> [--title <text>] [--target <text>] [--body <text>]
                            change one that waits (--body - reads standard
                            input); of a channel's, only the body
  draft send <id>           send it. Only a channel's can be sent from here yet
      [--again]             also one that may have gone out already (unsure)
  draft done <id>           you sent it yourself: mark it as sent
  draft discard <id>        it is not to be sent
  audit [--bot <id>] [--limit <n>]
                            what was decided, changed and refused, latest first:
                            approvals, what the safety review said, permissions,
                            routines, secrets by name, drafts. Never a secret's
                            value

The safety review (yours alone; a bot is refused)
  review rules              your rules for what a bot is about to do. They come
                            before the review's own judgement: deny first, then
                            ask, then allow
  review add allow|ask|deny [--tool <tool>] [--command <pattern>] [--path <dir>]
                            [--bot <id>] [--note <text>]
                            a rule needs a tool, a command or a folder.
                            --tool: as the harness names it (Bash, mcp__github__*)
                            or command, edit, read. --command: the command line,
                            where * stands for anything (\"cargo test*\"); to
                            allow, every part of a line has to fit. --path: the
                            folder the command runs in, or the files are in.
                            No rule allows deleting, sending, publishing, buying
                            or sharing, the vault, or Nightherd's own files and
                            commands: those wait for you each time
  review remove <id>
";

pub(super) fn vault(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&by_caller(Request::new("vault.list")), |body| {
                let names: Vec<String> = items(&body["names"]).map(word).collect();
                let kept = format!("kept in: {}", word(&body["backend"]));
                match names.is_empty() {
                    true => format!("no secrets\n{kept}"),
                    false => format!("{}\n{kept}", names.join("\n")),
                }
            })
        }
        "set" => {
            let ([name], _) = plain(context, args, ["name"], &[], &[])?;
            let bad = |e: std::io::Error| failed("invalid", e);
            vault::validate_name(&name).map_err(bad)?;
            // A bot is refused before it can put anything there.
            context.ask(&by_caller(Request::new("person.may")))?;
            let value = secret(&format!("value of {name}: "))?;
            if value.is_empty() {
                return Err(failed("invalid", "no value on standard input"));
            }
            Vault::new(&context.home, Choice::Auto)
                .set(&name, &value)
                .map_err(|e| failed("vault", e))?;
            context.show(
                &by_caller(Request::new("vault.note").with("name", name.as_str())),
                |body| {
                    format!(
                        "stored {} in the vault ({})",
                        word(&body["name"]),
                        word(&body["backend"])
                    )
                },
            )
        }
        "delete" => {
            let ([name], _) = plain(context, args, ["name"], &[], &[])?;
            context.show(
                &by_caller(Request::new("vault.delete").with("name", name)),
                |body| format!("deleted {}", word(&body["deleted"])),
            )
        }
        "" => usage("vault needs a subcommand"),
        _ => usage(format!("unknown command \"vault {action}\"")),
    }
}

pub(super) fn review(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "rules" | "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&by_caller(Request::new("review.rules")), |body| {
                let mut lines: Vec<String> = items(&body["rules"]).map(rule_line).collect();
                if let Some(problem) = body["problem"].as_str() {
                    lines.push(format!("{problem}\nuntil that is mended, everything a bot is about to do waits for you"));
                }
                or_else(lines, "no rules: the safety review decides by itself")
            })
        }
        "add" => {
            let values = ["tool", "command", "path", "bot", "note"];
            let ([does], args) = plain(context, args, ["allow, ask or deny"], &values, &[])?;
            if !["allow", "ask", "deny"].contains(&does.as_str()) {
                return usage("review add needs allow, ask or deny");
            }
            let mut request = Request::new("review.add").with("action", does);
            for name in ["tool", "command", "bot", "note"] {
                if let Some(value) = args.value(name) {
                    request = request.with(name, value);
                }
            }
            if let Some(path) = args.value("path") {
                // The daemon runs elsewhere: a relative folder is relative to here.
                let path = std::path::absolute(path).map_err(|e| failed("invalid", e))?;
                request = request.with("path", path.to_string_lossy().into_owned());
            }
            context.show(&by_caller(request), |body| format!("added {}", rule_line(&body["rule"])))
        }
        "remove" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&by_caller(Request::new("review.remove").with("id", id)), |body| {
                format!("removed {}", rule_line(&body["removed"]))
            })
        }
        "" => usage("review needs a subcommand"),
        _ => usage(format!("unknown command \"review {action}\"")),
    }
}

fn rule_line(rule: &Value) -> String {
    let mut line = format!("{}\t{}", word(&rule["id"]), word(&rule["action"]));
    for (name, before) in [("tool", ""), ("command", ""), ("path", "in "), ("bot", "for ")] {
        if rule[name].is_string() {
            line.push_str(&format!("\t{before}{}", word(&rule[name])));
        }
    }
    if rule["note"].is_string() {
        line.push_str(&format!("\t({})", word(&rule["note"])));
    }
    line
}

/// The secret from standard input: all of it when it is piped, a line that
/// is not shown when it is typed. The line's end is not part of it.
fn secret(prompt: &str) -> Result<String> {
    let stdin = std::io::stdin();
    let read = if stdin.is_terminal() {
        super::channels::typed(prompt)
    } else {
        let mut all = String::new();
        stdin.lock().read_to_string(&mut all).map(|_| all)
    };
    let value = read.map_err(|e| failed("io", format!("cannot read standard input: {e}")))?;
    Ok(value.trim_end_matches(['\r', '\n']).to_owned())
}

pub(super) fn audit(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["bot", "limit"], &[])?;
    let request = numbers(
        Request::new("audit.list").with("bot", args.value("bot")),
        &args,
        &[("limit", "limit")],
    )?;
    context.show(&by_caller(request), |body| {
        let line = |record: &Value| {
            let about = record["bot"]
                .as_str()
                .map(|bot| format!("@{bot}"))
                .unwrap_or_default();
            format!(
                "{}\t{}\t{about}\t{}\t{}\t{}",
                word(&record["at"]),
                word(&record["actor"]),
                word(&record["kind"]),
                word(&record["outcome"]),
                word(&record["summary"])
            )
        };
        or_else(
            items(&body["records"]).map(line).collect(),
            "nothing on record",
        )
    })
}

pub(super) fn draft(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    let one = |body: &Value| draft_line(&body["draft"]);
    let settled = |body: &Value| {
        let again = if body["duplicate"] == true {
            "\t(it was already)"
        } else {
            ""
        };
        format!("{}{again}", draft_line(&body["draft"]))
    };
    match action {
        "list" => {
            let (_, args) = plain(context, args, [], &["bot", "kind", "limit"], &["all"])?;
            let request = Request::new("draft.list")
                .with("bot", args.value("bot"))
                .with("kind", args.value("kind"))
                .with("all", args.switch("all"));
            let request = numbers(request, &args, &[("limit", "limit")])?;
            context.show(&by_caller(request), |body| {
                or_else(
                    items(&body["drafts"]).map(draft_line).collect(),
                    "no drafts",
                )
            })
        }
        "show" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(
                &by_caller(Request::new("draft.show").with("id", id)),
                |body| {
                    let draft = &body["draft"];
                    let mut lines = vec![draft_line(draft)];
                    for key in ["warning", "outcome"] {
                        if let Some(text) = draft[key].as_str() {
                            lines.push(format!("{key}: {text}"));
                        }
                    }
                    lines.push(String::new());
                    lines.push(word(&draft["body"]));
                    lines.join("\n")
                },
            )
        }
        "edit" => {
            let ([id], args) = plain(context, args, ["id"], &["title", "target", "body"], &[])?;
            let mut request = Request::new("draft.edit").with("id", id);
            for name in ["title", "target"] {
                request = request.with(name, args.value(name));
            }
            if let Some(body) = args.value("body") {
                request = request.with("body", or_stdin(body.to_owned())?);
            }
            context.show(&by_caller(request), one)
        }
        "send" => {
            let ([id], args) = plain(context, args, ["id"], &[], &["again"])?;
            context.show(
                &by_caller(
                    Request::new("draft.send")
                        .with("id", id)
                        .with("again", args.switch("again")),
                ),
                settled,
            )
        }
        "done" | "discard" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(
                &by_caller(Request::new(format!("draft.{action}")).with("id", id)),
                settled,
            )
        }
        "" => usage("draft needs a subcommand"),
        _ => usage(format!("unknown command \"draft {action}\"")),
    }
}

fn draft_line(draft: &Value) -> String {
    let from = draft["bot"].as_str().unwrap_or("you");
    let mut line = format!(
        "{}\t{}\t{from}\t{}",
        word(&draft["id"]),
        word(&draft["state"]),
        word(&draft["kind"])
    );
    for key in ["target", "title"] {
        if let Some(text) = draft[key].as_str().filter(|text| !text.is_empty()) {
            line.push_str(&format!("\t{text}"));
        }
    }
    let body = draft["body"].as_str().unwrap_or_default();
    format!("{line}\t{}", body.lines().next().unwrap_or_default())
}
