//! `doctor` and `metrics`: how the daemon and what it needs are, and how
//! much the bots were used.

use super::*;
use herdr_bot_daemon::{doctor, metrics};

pub(super) const HELP: &str = "\
Health
  doctor                    check everything the bots need, each with [OK], [WARN] or
                            [FAIL] and what to do about it: the daemon, the home and
                            who can read it, herdr-core, the harnesses on the PATH
                            and the bots that use them, the browser, the vault,
                            what is on the disk, autostart and keep-awake, the
                            remote gateway, channels and connectors, and the bots.
                            Works without a daemon too, on the files. It exits
                            with 0 whatever it finds: --json has \"status\"
                            (ok, warn or fail) and each check's
  metrics [--days <n>]      how much the bots were used in the last days (default
                            7): turns, messages, tool calls, subagents, routines,
                            pages and approvals for each bot and in all, and what
                            is on the disk now. Counts and sizes only, made here
                            and sent nowhere
";

/// `doctor`: the report of the daemon, or of this command where none runs.
/// A home that is not there yet is not made by looking at it.
pub(super) fn doctor(context: &mut Context, args: Vec<String>) -> Result<()> {
    plain(context, args, [], &[], &[])?;
    let now = || time::rfc3339(time::now_ms());
    let nothing_yet = !context.home.root().exists() && !ipc::daemon_running(&context.home);
    let report = if nothing_yet {
        doctor::without_home(&context.home, now())
    } else {
        match context.ask(&by_caller(Request::new("doctor.run"))) {
            Ok(body) => serde_json::from_value(body).map_err(|e| {
                failed("daemon", format!("the daemon's report cannot be read: {e}"))
            })?,
            // The home is there and nothing could open it: that is what there is to report.
            // What a daemon or this command itself answered is told as it is, a refusal too.
            Err(Failure::Failed(_, error))
                if !context.direct.get() && !ipc::daemon_running(&context.home) =>
            {
                doctor::unopened(&context.home, now(), &error)
            }
            Err(refused) => return Err(refused),
        }
    };
    context.print(json!(report), |_| doctor::render(&report));
    Ok(())
}

/// `metrics`: the summary of the last days.
pub(super) fn metrics(context: &mut Context, args: Vec<String>) -> Result<()> {
    let (_, args) = plain(context, args, [], &["days"], &[])?;
    let request = numbers(Request::new("metrics.summary"), &args, &[("days", "days")])?;
    let body = context.ask(&by_caller(request))?;
    let summary: metrics::Summary = serde_json::from_value(body.clone()).map_err(|e| {
        failed(
            "daemon",
            format!("the daemon's summary cannot be read: {e}"),
        )
    })?;
    context.print(body, |_| metrics::render(&summary));
    Ok(())
}
