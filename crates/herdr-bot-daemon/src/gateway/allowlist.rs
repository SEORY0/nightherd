//! What a paired device may ask for. Everything else is refused, whatever
//! comes later: an operation is remote only once it is written here.
//!
//! A device does what the person does in a chat: reads, writes, stops a
//! bot, answers cards, sends or discards drafts, turns routines on and
//! off, looks at what is remembered. What changes how far a bot may go or
//! what it can reach stays with the desktop: secrets, bots and their
//! settings, connectors, channels, review rules, webhooks, and the devices
//! and the gateway themselves.

use serde_json::{Map, Value};

use crate::blobs;

/// The operations of `Service` that a device may ask for, by their names there.
pub const SERVICE_OPS: &[&str] = &[
    // Overview and bots.
    "status",
    "overview",
    "bot.list",
    "bot.status",
    "bot.stop",
    "bot.interrupt",
    // Chats and rooms.
    "message.send",
    "timeline.list",
    "timeline.seen",
    "room.list",
    "room.history",
    "room.send",
    "reaction.set",
    // Cards: approvals, choices, drafts.
    "approval.list",
    "approval.decide",
    "choice.list",
    "choice.answer",
    "choice.skip",
    "draft.list",
    "draft.show",
    "draft.edit",
    "draft.send",
    "draft.discard",
    // Routines.
    "routine.list",
    "routine.show",
    "routine.pause",
    "routine.resume",
    "routine.run",
    "routine.approve",
    "routine.delete",
    "routine.notices",
    // What is remembered, to look at.
    "know.list",
    "know.history",
    "memory.show",
    "search",
    // A bot's browser: how it is and what it downloaded, to look at, and
    // what is the person's in a handover: acting on the page, saying that
    // they are done, and closing it. Never what drives it for the bot.
    "browser.status",
    "browser.downloads",
    "browser.handover_action",
    "browser.handover_done",
    "browser.close",
];

/// The operations that only the gateway has: they are about the device
/// that asks.
pub const GATEWAY_OPS: &[&str] = &[
    // An attachment, as the bytes of the request.
    "blob.put",
    // How far the person has read, on every device.
    "remote.read_list",
    "remote.read_set",
    // Where this device wants to be told that a bot waits.
    "push.subscribe",
    "push.unsubscribe",
];

/// What a device may not say about a request, in any operation: who it
/// comes from is known by its token, and these would claim otherwise.
pub const REFUSED_PARAMS: &[&str] = &["caller", "from", "hop", "turn_id"];

/// Whether a paired device may ask for `op`.
pub fn is_remote_op_allowed(op: &str) -> bool {
    SERVICE_OPS.contains(&op) || GATEWAY_OPS.contains(&op)
}

/// Why a request for an allowed operation is refused all the same, if it is:
/// it says who it comes from, or it names a file of this machine.
pub fn refused_param(params: &Map<String, Value>) -> Option<String> {
    if let Some(key) = REFUSED_PARAMS.iter().find(|key| params.contains_key(**key)) {
        return Some(format!(
            "a device cannot say {key:?}: who asks is known by its token"
        ));
    }
    // An attachment is a blob that was put before, never a path: a path
    // would read a file of the desktop.
    let attachments = params.get("attachments")?;
    let ids = attachments
        .as_array()
        .is_some_and(|all| all.iter().all(|one| one.as_str().is_some_and(blobs::is_id)));
    (!ids).then(|| "attachments are ids of blobs that were put before (blob.put)".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The operations that `Service` answers, read from where it does.
    fn service_ops() -> Vec<String> {
        let source = include_str!("../service.rs");
        let dispatch = &source[source.find("fn dispatch(").unwrap()..];
        let dispatch = &dispatch[..dispatch.find("\n    }\n").unwrap()];
        let arms = dispatch.lines().filter_map(|line| {
            line.trim()
                .strip_prefix('"')?
                .split_once("\" =>")
                .map(|(op, _)| op.to_owned())
        });
        arms.collect()
    }

    #[test]
    fn every_allowed_operation_is_one_that_the_service_has() {
        let known = service_ops();
        assert!(
            known.len() > 100 && known.contains(&"vault.list".to_owned()),
            "{known:?}"
        );
        for op in SERVICE_OPS {
            assert!(
                known.iter().any(|known| known == op),
                "{op} is no operation of the service"
            );
            assert!(is_remote_op_allowed(op), "{op}");
        }
        // What only the gateway has does not hide one of the service's.
        for op in GATEWAY_OPS {
            assert!(!known.iter().any(|known| known == op), "{op}");
            assert!(is_remote_op_allowed(op), "{op}");
        }
        let mut all: Vec<&str> = SERVICE_OPS.iter().chain(GATEWAY_OPS).copied().collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), SERVICE_OPS.len() + GATEWAY_OPS.len());
    }

    #[test]
    fn what_belongs_to_the_desktop_is_refused() {
        let desktop_only = [
            // Secrets.
            "vault.list",
            "vault.note",
            "vault.delete",
            // Bots, their settings and what they are.
            "bot.create",
            "bot.update",
            "bot.delete",
            "bot.show",
            "bot.start",
            "bot.prompt",
            "settings.show",
            "settings.update",
            "settings.set",
            "soul.write",
            "memory.write",
            "know.save",
            "know.correct",
            "know.forget",
            "know.accept",
            "skill.write",
            "skill.delete",
            // How far they go.
            "review.rules",
            "review.add",
            "review.remove",
            "person.may",
            "change.approve",
            "routine.create",
            "routine.update",
            "routine.change",
            "trigger.emit",
            "task.start",
            // What they reach.
            "connector.list",
            "connector.add",
            "connector.remove",
            "connector.connect",
            "connector.enable",
            "connector.grade",
            "connector.call",
            "connector.signin",
            "connector.use",
            "channel.connect",
            "channel.disconnect",
            "channel.link",
            "channel.allow",
            "channel.list",
            "channel.send",
            "channel.approve",
            // The gateway itself.
            "remote.enable",
            "remote.disable",
            "remote.status",
            "remote.pair_start",
            "remote.pair_cancel",
            "remote.device_list",
            "remote.device_revoke",
            "webhook.create",
            "webhook.list",
            "webhook.delete",
            "autostart.enable",
            "autostart.disable",
            "autostart.status",
            // Files of the desktop, and the daemon's own doings.
            "blob.add",
            "blob.get",
            "blob.view",
            "blob.open",
            "audit.list",
            "queue.flush",
            "events.since",
            "core.status",
            "bot.reply",
            "whoami",
            "chat.say",
            "chat.card",
            "chat.react",
            "tool.note",
            "draft.create",
            "draft.done",
            "choice.ask",
            // Driving a bot's browser is the bot's, by the daemon's own gates.
            "browser.open",
            "browser.read",
            "browser.click",
            "browser.type",
            "browser.screenshot",
            "browser.upload",
            "browser.handover",
            "browser.history",
            // And what is no operation at all.
            "",
            "pair",
            "health",
            "STATUS",
            "status ",
            "bot.list/../vault.list",
            "bot.*",
            "*",
        ];
        for op in desktop_only {
            assert!(!is_remote_op_allowed(op), "{op}");
        }
        // Whole families, whatever is added to them later.
        for op in service_ops() {
            let family = op.split('.').next().unwrap();
            if [
                "vault",
                "connector",
                "channel",
                "settings",
                "review",
                "skill",
                "soul",
                "audit",
                "task",
                "change",
                "library",
                "harness",
            ]
            .contains(&family)
            {
                assert!(!is_remote_op_allowed(&op), "{op}");
            }
        }
    }

    #[test]
    fn a_device_watches_and_finishes_a_handover_and_drives_no_browser() {
        let remote = [
            "browser.status",
            "browser.downloads",
            "browser.handover_action",
            "browser.handover_done",
            "browser.close",
        ];
        for op in remote {
            assert!(is_remote_op_allowed(op), "{op}");
        }
        // Whatever else is added to the browser later stays with the desktop.
        for op in service_ops() {
            if op.starts_with("browser.") && !remote.contains(&op.as_str()) {
                assert!(!is_remote_op_allowed(&op), "{op}");
            }
        }
        assert!(service_ops().iter().filter(|op| op.starts_with("browser.")).count() >= 13);
    }

    #[test]
    fn a_device_says_neither_who_it_is_nor_where_a_file_is() {
        let refused = |params: Value| refused_param(params.as_object().unwrap());
        assert_eq!(refused(json!({})), None);
        assert_eq!(
            refused(json!({ "bot": "ada", "text": "hello", "client_id": "c1" })),
            None
        );
        for key in ["caller", "from", "hop", "turn_id"] {
            assert!(
                refused(json!({ "bot": "ada", key: "user" }))
                    .unwrap()
                    .contains(key)
            );
        }
        let blob = format!("b-{}", "a".repeat(64));
        assert_eq!(refused(json!({ "attachments": [blob] })), None);
        assert_eq!(refused(json!({ "attachments": [] })), None);
        for attachments in [
            json!(["/etc/passwd"]),
            json!([blob, "~/.ssh/id_ed25519"]),
            json!("/etc/passwd"),
            json!([{ "path": "/etc/passwd" }]),
            json!(null),
        ] {
            assert!(
                refused(json!({ "attachments": attachments })).is_some(),
                "{attachments}"
            );
        }
    }
}
