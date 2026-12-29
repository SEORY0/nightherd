//! `approval`: what a bot's harness may not do before the person says so.

use super::*;

pub(super) const HELP: &str = "\
What a bot waits to be allowed
  approval list [--bot <id>]
                            the tools its harness asks you about before it uses them
                            in a session, and what a bot asks in its terminal, as
                            far as its program says so (terminal:<bot>)
  approval allow <id>       it goes on
  approval deny <id> [--reason <text>]
                            it is told no, and why. Only you decide; a bot cannot.
                            In a terminal that presses the keys its harness is
                            known to take for it; without such keys, answer there
";

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            let (_, args) = plain(context, args, [], &["bot"], &[])?;
            context.show(
                &Request::new("approval.list").with("bot", args.value("bot")),
                |body| {
                    or_else(
                        items(&body["approvals"]).map(listed).collect(),
                        "nothing waits to be allowed",
                    )
                },
            )
        }
        "allow" | "deny" => {
            let values: &[&str] = if action == "deny" { &["reason"] } else { &[] };
            let ([id], args) = plain(context, args, ["id"], values, &[])?;
            let mut request = Request::new("approval.decide")
                .with("id", id)
                .with("allow", action == "allow");
            if let Some(reason) = args.value("reason") {
                request = request.with("reason", reason);
            }
            context.show(&by_caller(request), |body| {
                let how = if body["allowed"] == true {
                    "allowed"
                } else {
                    "denied"
                };
                format!("{how} {}", listed(&body["approval"]))
            })
        }
        "" => usage("approval needs a subcommand"),
        _ => usage(format!("unknown command \"approval {action}\"")),
    }
}

fn listed(approval: &Value) -> String {
    let mut line = format!(
        "{}\t{}\t{}",
        word(&approval["id"]),
        word(&approval["bot"]),
        word(&approval["tool"])
    );
    if approval["reason"].is_string() {
        line.push_str(&format!("\t{}", word(&approval["reason"])));
    }
    let args = approval["args"].to_string();
    if !approval["args"].is_null() {
        let brief: String = args.chars().take(200).collect();
        line.push_str(&format!(
            "\n  {brief}{}",
            if brief.len() < args.len() { "…" } else { "" }
        ));
    }
    line
}
