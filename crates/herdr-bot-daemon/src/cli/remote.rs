//! `remote` and `webhook`: the gateway for the person's other devices, the
//! devices that are paired with it, and the signed calls it takes from
//! outside.

use super::*;

pub(super) const HELP: &str = "\
Remote access (yours alone; a bot and a connected device are refused)
  remote status             whether your other devices can reach the daemon, where,
                            and how many are paired
  remote on [--bind <ip>] [--port <port>] [--hooks]
                            turn the gateway on, in the running daemon at once. It
                            listens on this machine (127.0.0.1) unless you name an
                            address of it in a private network or a tailnet
                            (remote status shows the tailnet's); never on every
                            address, never on a public one. What is left out stays
                            as it was (port 7420 at first)
      [--hooks, --no-hooks] also take signed calls to your webhooks, or no longer
  remote off                turn it off. Paired devices stay paired
  remote pair [--name <hint>] [--ttl <seconds>]
                            a code for one new device, good once and for ten
                            minutes at the most, and the address to open there
  remote devices            the paired devices, and when each was last seen
  remote revoke <id>        shut a device out, from its next request on
  webhook create <name>     a webhook that routines follow (\"on webhook <name>\").
                            Prints its address and its secret, this once: a call
                            is a POST of a JSON object, signed with HMAC-SHA256 of
                            the body in X-Nightherd-Signature (sha256=<hex>)
  webhook list              the webhooks and when each was last called. Never a
                            secret
  webhook delete <id>
";

fn state(body: &Value) -> String {
    let mut lines = vec![match (body["enabled"] == true, body["running"] == true) {
        (true, true) => format!("on\t{}", word(&body["url"])),
        (true, false) => format!(
            "on, not running\t{}:{}",
            word(&body["bind"]),
            word(&body["port"])
        ),
        (false, _) => "off".to_owned(),
    }];
    lines.push(format!(
        "webhooks\t{}",
        if body["hooks_enabled"] == true {
            "on"
        } else {
            "off"
        }
    ));
    lines.push(format!("devices\t{}", word(&body["devices_count"])));
    if let Some(ip) = body["tailscale_ip"].as_str() {
        lines.push(format!("tailnet\t{ip}"));
    }
    if let Some(note) = body["note"].as_str() {
        lines.push(note.to_owned());
    }
    lines.join("\n")
}

fn or_never(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| "never".to_owned(), str::to_owned)
}

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "status" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("remote.status"), state)
        }
        "on" => {
            let (_, args) = plain(context, args, [], &["bind", "port"], &["hooks", "no-hooks"])?;
            let mut request = Request::new("remote.enable").with("bind", args.value("bind"));
            if let Some(port) = args.value("port") {
                match port.parse::<u16>() {
                    Ok(port) => request = request.with("port", port),
                    Err(_) => return usage("--port needs a number from 0 to 65535"),
                }
            }
            match (args.switch("hooks"), args.switch("no-hooks")) {
                (true, true) => return usage("--hooks and --no-hooks are one or the other"),
                (true, false) => request = request.with("hooks_enabled", true),
                (false, true) => request = request.with("hooks_enabled", false),
                (false, false) => {}
            }
            context.show(&request, state)
        }
        "off" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("remote.disable"), state)
        }
        "pair" => {
            let (_, args) = plain(context, args, [], &["name", "ttl"], &[])?;
            let mut request = Request::new("remote.pair_start").with("name", args.value("name"));
            if let Some(ttl) = args.value("ttl") {
                match ttl.parse::<u64>() {
                    Ok(ttl) => request = request.with("ttl_s", ttl),
                    Err(_) => return usage("--ttl needs a number of seconds"),
                }
            }
            context.show(&request, |body| {
                format!(
                    "code\t{}\nopen\t{}\nexpires\t{}\nIt works once. Enter it on the device, or open the address there.",
                    word(&body["code"]),
                    word(&body["url"]),
                    word(&body["expires_at"])
                )
            })
        }
        "devices" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("remote.device_list"), |body| {
                let line = |device: &Value| {
                    let state = match device["revoked_at"].as_str() {
                        Some(at) => format!("revoked {at}"),
                        None => format!("last seen {}", or_never(&device["last_seen_at"])),
                    };
                    format!(
                        "{}\t{}\tpaired {}\t{state}",
                        word(&device["id"]),
                        word(&device["name"]),
                        word(&device["created_at"])
                    )
                };
                or_else(items(&body["devices"]).map(line).collect(), "no devices")
            })
        }
        "revoke" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(
                &Request::new("remote.device_revoke").with("id", id),
                |body| {
                    format!(
                        "revoked {}\t{}",
                        word(&body["device"]["id"]),
                        word(&body["device"]["name"])
                    )
                },
            )
        }
        "" => usage("remote needs a subcommand"),
        other => usage(format!("unknown command \"remote {other}\"")),
    }
}

pub(super) fn webhook(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "create" => {
            let ([name], _) = plain(context, args, ["name"], &[], &[])?;
            context.show(&Request::new("webhook.create").with("name", name), |body| {
                let mut text = format!(
                    "id\t{}\nname\t{}\nurl\t{}\nsecret\t{}\nThe secret is shown this once. Sign each call with it: X-Nightherd-Signature: sha256=<HMAC-SHA256 of the body, in hex>.",
                    word(&body["webhook"]["id"]),
                    word(&body["webhook"]["name"]),
                    word(&body["url"]),
                    word(&body["secret"])
                );
                if let Some(note) = body["note"].as_str() {
                    text.push_str(&format!("\n{note}"));
                }
                text
            })
        }
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("webhook.list"), |body| {
                let line = |webhook: &Value| {
                    format!(
                        "{}\t{}\t{}\tlast called {}",
                        word(&webhook["id"]),
                        word(&webhook["name"]),
                        word(&webhook["url"]),
                        or_never(&webhook["last_received_at"])
                    )
                };
                or_else(items(&body["webhooks"]).map(line).collect(), "no webhooks")
            })
        }
        "delete" => {
            let ([id], _) = plain(context, args, ["id"], &[], &[])?;
            context.show(&Request::new("webhook.delete").with("id", id), |body| {
                format!("deleted {}", word(&body["deleted"]))
            })
        }
        "" => usage("webhook needs a subcommand"),
        other => usage(format!("unknown command \"webhook {other}\"")),
    }
}
