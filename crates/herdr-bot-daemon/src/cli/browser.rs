//! `browser`: the browser of a bot (see `browser`), for the person to look
//! at, to try, to finish a handover of, and to close. A bot drives its own
//! with the `browser_*` tools (`tool`).

use super::*;

pub(super) const HELP: &str = "\
A bot's browser (a Chrome of its own, on a profile under .state/browser/<bot>/)
  browser status <bot>      whether it runs, the page it is on, and whether it
                            is handed over to you
  browser history <bot> [--limit <n>]
                            what it did there, the newest first (default 50)
  browser downloads <bot>   the files it downloaded, the newest first
  browser open <bot> <url>  open a page in it, to look or to try. Only http://
                            and https://; needs the daemon and a Chrome or
                            Chromium (NIGHTHERD_CHROME_BIN names another)
  browser screenshot <bot> [--attach]
                            a picture of the page, kept as a blob (blob open
                            <id> shows it); --attach puts it into the bot's chat
  browser handover-done <bot>
                            you are done in a browser that the bot handed over
                            to you: it has it again, signed in where you signed
                            in. Only you; a bot is refused
  browser close <bot>       end its browser, also one that is handed over. The
                            profile and what it is signed in to stay. Only you
";

/// A page, in a line: where the browser is, and what the page calls itself.
fn place(at: &Value) -> String {
    match at["title"].as_str().filter(|title| !title.is_empty()) {
        Some(title) => format!("{}\t{title}", word(&at["url"])),
        None => word(&at["url"]),
    }
}

fn state(body: &Value) -> String {
    let browser = &body["browser"];
    if browser["running"] != true {
        return "not running".to_owned();
    }
    let mut lines = vec![format!("running\t{}", place(browser))];
    let window = if browser["headed"] == true {
        "a window on your screen"
    } else {
        "no window"
    };
    lines.push(format!("shown\t{window}"));
    if browser["sandboxed"] != true {
        lines.push("sandbox\toff: Chrome's own sandbox cannot be used on this system".to_owned());
    }
    if let Some(blob) = browser["last_screenshot"].as_str() {
        lines.push(format!("picture\t{blob}"));
    }
    let handover = &browser["handover"];
    if let Some(id) = handover["handover_id"].as_str() {
        lines.push(format!(
            "handed over\t{id}\t{}\nWhen you are done there: nightherd-botd browser handover-done {}",
            word(&handover["reason"]),
            word(&body["bot"])
        ));
    }
    lines.join("\n")
}

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "status" => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(&Request::new("browser.status").with("bot", bot), state)
        }
        "history" => {
            let ([bot], args) = plain(context, args, ["bot"], &["limit"], &[])?;
            let mut request = Request::new("browser.history").with("bot", bot);
            if let Some(limit) = args.value("limit") {
                match limit.parse::<u64>() {
                    Ok(limit) => request = request.with("limit", limit),
                    Err(_) => return usage("--limit needs a number"),
                }
            }
            context.show(&request, |body| {
                let line = |visit: &Value| {
                    format!(
                        "{}\t{}\t{}",
                        word(&visit["at"]),
                        word(&visit["action"]),
                        place(visit)
                    )
                };
                or_else(
                    items(&body["history"]).map(line).collect(),
                    "its browser did nothing yet",
                )
            })
        }
        "downloads" => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(
                &Request::new("browser.downloads").with("bot", bot),
                |body| {
                    let line = |file: &Value| {
                        format!(
                            "{}\t{} bytes\t{}\t{}",
                            word(&file["name"]),
                            file["size"],
                            word(&file["modified_at"]),
                            word(&file["path"])
                        )
                    };
                    or_else(
                        items(&body["downloads"]).map(line).collect(),
                        "its browser downloaded nothing yet",
                    )
                },
            )
        }
        "open" => {
            let ([bot, url], _) = plain(context, args, ["bot", "url"], &[], &[])?;
            let request = Request::new("browser.open")
                .with("bot", bot)
                .with("url", url);
            context.show(&request, |body| {
                let opened = &body["opened"];
                match opened["download"] == true {
                    true => format!("downloaded; the page stayed\t{}", word(&opened["url"])),
                    false => format!("opened\t{}", place(opened)),
                }
            })
        }
        "screenshot" => {
            let ([bot], args) = plain(context, args, ["bot"], &[], &["attach"])?;
            let request = Request::new("browser.screenshot")
                .with("bot", bot)
                .with("attach", args.switch("attach"));
            context.show(&request, |body| {
                let shot = &body["screenshot"];
                format!(
                    "{}\t{} bytes\t{}{}",
                    word(&shot["blob_id"]),
                    shot["bytes"],
                    word(&shot["url"]),
                    if body["attached"] == true {
                        "\nIt is in the bot's chat."
                    } else {
                        ""
                    }
                )
            })
        }
        "handover-done" => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(
                &Request::new("browser.handover_done").with("bot", bot),
                |body| {
                    format!(
                        "{} has its browser again\t{}",
                        word(&body["bot"]),
                        place(&body["returned"])
                    )
                },
            )
        }
        "close" => {
            let ([bot], _) = plain(context, args, ["bot"], &[], &[])?;
            context.show(
                &Request::new("browser.close").with("bot", bot),
                |body| match body["closed"] == true {
                    true => format!("closed the browser of {}", word(&body["bot"])),
                    false => format!("the browser of {} was not running", word(&body["bot"])),
                },
            )
        }
        "" => usage("browser needs a subcommand"),
        _ => usage(format!("unknown command \"browser {action}\"")),
    }
}
