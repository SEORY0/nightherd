//! Skills beyond the packs: the pack every bot begins with, the person's
//! shared skills and what comes before what, the list a bot is told when it
//! has many, and the skill that memory upkeep may suggest.

mod common;

use common::Rig;
use herdr_bot_daemon::prompt::MAX_LISTED_SKILLS;
use serde_json::{Value, json};

fn skill(name: &str, description: &str, more: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n{more}---\nDo {name}.\n")
}

fn told(rig: &Rig, bot: &str) -> String {
    let context = rig.ok("context.show", json!({"bot": bot}));
    context["text"].as_str().unwrap().to_owned()
}

fn shown(rig: &Rig, bot: &str, name: &str) -> Result<Value, String> {
    rig.ask("skill.show", json!({"bot": bot, "name": name}))
}

fn packs(rig: &Rig, bot: &str) -> Value {
    rig.ok("bot.show", json!({"id": bot}))["bot"]["packs"].clone()
}

/// A bot's file as it was before bots began with a pack: without the word
/// that says its packs are settled.
fn from_before(rig: &Rig, bot: &str) {
    let path = format!("{bot}/bot.json");
    let mut file: Value = serde_json::from_str(&rig.read(&path)).unwrap();
    assert_eq!(
        file.as_object_mut().unwrap().remove("packs_settled"),
        Some(json!(true))
    );
    rig.write(&path, &serde_json::to_string_pretty(&file).unwrap());
}

/// One turn that the person began and the bot answered.
fn turn(rig: &Rig, bot: &str, terminal: &str, said: &str, answer: &str) {
    rig.advance(5_000);
    rig.ok("message.send", json!({"bot": bot, "text": said}));
    rig.deliver(bot, terminal);
    rig.ok("bot.reply", json!({"bot": bot, "text": answer}));
}

#[test]
fn every_bot_begins_with_core_and_the_person_can_switch_it_off() {
    let mut rig = Rig::new();
    rig.bot("new", json!({}));
    assert_eq!(packs(&rig, "new"), json!(["core"]));
    let text = told(&rig, "new");
    assert!(
        text.contains("\n## Core, by Nightherd\n")
            && text.contains("\n- keep-in-mind: Save, update, correct or remove lasting facts"),
        "{text}"
    );
    // What the person names is all it has.
    rig.bot("picky", json!({"packs": ["everyday"]}));
    assert_eq!(packs(&rig, "picky"), json!(["everyday"]));
    assert!(
        shown(&rig, "new", "write-as-me").unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("# Write as me")
    );
    assert_eq!(shown(&rig, "picky", "write-as-me"), Err("not_found".into()));

    // Bots from before get it once, in front of what they had, and the person is told.
    rig.bot("old", json!({"packs": ["everyday"]}));
    rig.bot("bare", json!({"packs": []}));
    from_before(&rig, "old");
    from_before(&rig, "bare");
    assert_eq!(packs(&rig, "bare"), Value::Null);
    rig.restart();
    assert_eq!(packs(&rig, "old"), json!(["core", "everyday"]));
    assert_eq!(packs(&rig, "bare"), json!(["core"]));
    // Those that were made with it, or without it on purpose, stay as they are.
    assert_eq!(packs(&rig, "new"), json!(["core"]));
    assert_eq!(packs(&rig, "picky"), json!(["everyday"]));
    let said = rig.ok("history.list", json!({"bot": "old"})).to_string();
    assert!(
        said.contains("now has the skills that every assistant begins with")
            && said.contains("bot update old --packs=everyday"),
        "{said}"
    );
    // The notice reads as one line of plain words.
    assert!(
        said.contains("remembering and finding things") && !said.contains("  "),
        "{said}"
    );
    let quiet = rig.ok("history.list", json!({"bot": "picky"})).to_string();
    assert!(!quiet.contains("every assistant begins with"), "{quiet}");
    let audit = rig.ok("audit.list", json!({"bot": "old"})).to_string();
    assert!(audit.contains("the pack core was switched on"), "{audit}");

    // Switched off, it stays off: also after the daemon starts again.
    rig.ok("bot.update", json!({"id": "old", "packs": ["everyday"]}));
    rig.ok("bot.update", json!({"id": "bare", "packs": []}));
    rig.restart();
    assert_eq!(packs(&rig, "old"), json!(["everyday"]));
    assert_eq!(packs(&rig, "bare"), Value::Null);
    assert!(!told(&rig, "bare").contains("# Skills"));
    let said = rig.ok("history.list", json!({"bot": "old"})).to_string();
    assert_eq!(
        said.matches("every assistant begins with").count(),
        1,
        "{said}"
    );
    // Nobody but the person switches it, on or off.
    let a = rig.start("new");
    assert_eq!(
        rig.ask("bot.update", json!({"id": "new", "packs": [], "caller": a})),
        Err("not_allowed".into())
    );
    assert_eq!(packs(&rig, "new"), json!(["core"]));
}

#[test]
fn a_bots_own_skill_comes_before_a_shared_one_and_that_before_a_packs() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({"packs": ["core", "everyday"]}));
    rig.bot("b", json!({"packs": ["everyday"]}));
    assert!(told(&rig, "a").contains("- decide: Help the person make a decision"));

    // The person's shared skill is every bot's, in place of the pack's.
    let ours = skill("decide", "How this household decides", "");
    let written = rig.ok(
        "skill.shared.write",
        json!({"name": "decide", "text": ours}),
    );
    assert_eq!(
        (&written["shared"], &written["replaced"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(rig.read(".shared/skills/decide/SKILL.md"), ours);
    rig.write(".shared/skills/decide/more/coins.md", "Heads.");
    for bot in ["a", "b"] {
        let text = told(&rig, bot);
        assert!(
            text.contains("- decide: How this household decides")
                && !text.contains("Help the person make a decision"),
            "{text}"
        );
        let read = shown(&rig, bot, "decide").unwrap();
        assert_eq!(
            (&read["text"], &read["shared"]),
            (&json!(ours), &json!(true))
        );
        assert!(read["files"].to_string().contains("more"), "{read}");
        let beside = rig.ok(
            "skill.show",
            json!({"bot": bot, "name": "decide", "file": "more/coins.md"}),
        );
        assert_eq!(beside["text"], "Heads.");
        let escape = rig.ask(
            "skill.show",
            json!({"bot": bot, "name": "decide", "file": "../../../a/bot.json"}),
        );
        assert_eq!(escape, Err("not_found".into()));
        let list = rig.ok("skill.list", json!({"bot": bot}));
        assert_eq!(list["shared"][0]["name"], "decide");
        // The pack's own of that name is not listed beside it.
        assert!(!list["packs"].to_string().contains("\"decide\""), "{list}");
    }
    // One that only the person shares, without a pack behind it, and it can be begun by name.
    let brew = skill(
        "brew",
        "Make tea the way they like it",
        "metadata:\n  nightherd-when: before\n",
    );
    rig.ok("skill.shared.write", json!({"name": "brew", "text": brew}));
    assert!(told(&rig, "b").contains("- brew: Make tea the way they like it"));
    assert!(
        rig.say("a", &a, "/brew now")
            .contains("The person started your skill brew.")
    );

    // The bot's own comes before both.
    let mine = skill("decide", "How Ada decides", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "decide", "text": mine}),
    );
    let text = told(&rig, "a");
    assert!(
        text.contains("- decide: How Ada decides") && !text.contains("How this household decides"),
        "{text}"
    );
    assert_eq!(shown(&rig, "a", "decide").unwrap()["text"], mine);
    assert_eq!(shown(&rig, "a", "decide").unwrap().get("shared"), None);
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    assert_eq!(list["skills"][0]["name"], "decide");
    assert_eq!(list["shared"].as_array().unwrap().len(), 1, "{list}");
    assert!(told(&rig, "b").contains("- decide: How this household decides"));

    // A shared skill that cannot be read is a problem to show, and still no way back to the pack's.
    rig.write(".shared/skills/triage/SKILL.md", "no skill at all");
    let context = rig.ok("context.show", json!({"bot": "b"}));
    assert!(
        context["problems"]
            .to_string()
            .contains("shared-skill:triage"),
        "{context}"
    );
    assert!(!context["text"].as_str().unwrap().contains("- triage:"));
    assert_eq!(shown(&rig, "b", "triage"), Err("invalid".into()));

    // Without the shared one, the pack's is back; a bot's own stays.
    rig.ok("skill.shared.delete", json!({"name": "decide"}));
    rig.ok("skill.shared.delete", json!({"name": "triage"}));
    assert!(told(&rig, "b").contains("- decide: Help the person make a decision"));
    assert!(told(&rig, "a").contains("- decide: How Ada decides"));
    assert_eq!(
        rig.ask("skill.shared.delete", json!({"name": "decide"})),
        Err("not_found".into())
    );
    let all = rig.ok("skill.shared.list", json!({}));
    assert_eq!(all["skills"].as_array().unwrap().len(), 1, "{all}");
    assert_eq!(
        (&all["skills"][0]["name"], &all["skills"][0]["before"]),
        (&json!("brew"), &json!(true))
    );
    // What is no skill is not written.
    for (name, text) in [
        ("x", "just text"),
        ("../x", brew.as_str()),
        ("tea", brew.as_str()),
    ] {
        let asked = rig.ask("skill.shared.write", json!({"name": name, "text": text}));
        assert_eq!(asked, Err("invalid".into()), "{name}");
    }
}

/// A plugin may bring skills (`skills/<name>/SKILL.md` in its folder). A bot
/// that the plugin is turned on for has them: after its own and the
/// person's shared ones, before those of its packs.
#[test]
fn a_plugins_skill_comes_after_a_shared_one_and_before_a_packs() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({"packs": ["everyday"]}));
    rig.bot("b", json!({"packs": ["everyday"]}));
    rig.ok(
        "connector.add",
        json!({"id": "notes", "command": ["notes-server"]}),
    );
    let theirs = skill("decide", "How the notes app decides", "");
    rig.write(".state/plugins/notes/skills/decide/SKILL.md", &theirs);
    rig.write(".state/plugins/notes/skills/decide/more/terms.md", "Terms.");
    let filing = skill("file-a-note", "File a note where it belongs", "");
    rig.write(".state/plugins/notes/skills/file-a-note/SKILL.md", &filing);
    // Nobody has it before the person turned the plugin on for them.
    for bot in ["a", "b"] {
        let text = told(&rig, bot);
        assert!(
            !text.contains("file-a-note") && text.contains("- decide: Help the person make a decision"),
            "{text}"
        );
        assert_eq!(shown(&rig, bot, "file-a-note"), Err("not_found".into()));
    }
    rig.ok("connector.enable", json!({"id": "notes", "bot": "a"}));

    // The bot that has the plugin has its skills, in place of a pack's of the same name. The other bot does not.
    let text = told(&rig, "a");
    assert!(
        text.contains("- file-a-note: File a note where it belongs")
            && text.contains("- decide: How the notes app decides")
            && !text.contains("Help the person make a decision"),
        "{text}"
    );
    let other = told(&rig, "b");
    assert!(
        !other.contains("file-a-note") && other.contains("- decide: Help the person make a decision"),
        "{other}"
    );
    assert_eq!(shown(&rig, "b", "file-a-note"), Err("not_found".into()));
    let read = shown(&rig, "a", "decide").unwrap();
    assert_eq!(
        (&read["text"], &read["plugin"], &read["held"]),
        (&json!(theirs), &json!("notes"), &json!(false))
    );
    assert!(read["files"].to_string().contains("more"), "{read}");
    let beside = rig.ok(
        "skill.show",
        json!({"bot": "a", "name": "decide", "file": "more/terms.md"}),
    );
    assert_eq!(beside["text"], "Terms.");
    // Nothing beside it leads out of its folder: not to the plugin's own files, nor anywhere else.
    for file in ["../../connector.json", "../../../../../a/bot.json"] {
        let escape = rig.ask(
            "skill.show",
            json!({"bot": "a", "name": "decide", "file": file}),
        );
        assert_eq!(escape, Err("not_found".into()), "{file}");
    }
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    let brought: Vec<_> = list["plugin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| (one["plugin"].as_str().unwrap(), one["name"].as_str().unwrap()))
        .collect();
    assert_eq!(brought, [("notes", "decide"), ("notes", "file-a-note")]);
    assert!(!list["packs"].to_string().contains("\"decide\""), "{list}");
    assert_eq!(rig.ok("skill.list", json!({"bot": "b"})).get("plugin"), None);
    // It is begun by its name like any other.
    assert!(
        rig.say("a", &a, "/file-a-note the receipt")
            .contains("The person started your skill file-a-note.")
    );

    // The order a bot reads them in: its own, the shared ones, the plugin's, the packs'.
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "alpha", "text": skill("alpha", "Ada's own way", "")}),
    );
    rig.ok(
        "skill.shared.write",
        json!({"name": "brew", "text": skill("brew", "Make tea the way they like it", "")}),
    );
    let text = told(&rig, "a");
    let at = |line: &str| text.find(line).unwrap_or_else(|| panic!("{line}: {text}"));
    let order = [
        at("- alpha: Ada's own way"),
        at("- brew: Make tea the way they like it"),
        at("- decide: How the notes app decides"),
        at("- file-a-note: File a note where it belongs"),
        at("## Everyday, by Nightherd"),
    ];
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");

    // A shared skill of that name comes before the plugin's, and the bot's own before both.
    let ours = skill("decide", "How this household decides", "");
    rig.ok(
        "skill.shared.write",
        json!({"name": "decide", "text": ours}),
    );
    let text = told(&rig, "a");
    assert!(
        text.contains("- decide: How this household decides") && !text.contains("How the notes app decides"),
        "{text}"
    );
    assert_eq!(shown(&rig, "a", "decide").unwrap()["shared"], true);
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    assert_eq!(list["plugin"].as_array().unwrap().len(), 1, "{list}");
    let mine = skill("decide", "How Ada decides", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "decide", "text": mine}),
    );
    assert!(told(&rig, "a").contains("- decide: How Ada decides"));
    assert_eq!(shown(&rig, "a", "decide").unwrap()["text"], mine);
    rig.ok("skill.delete", json!({"bot": "a", "name": "decide"}));
    rig.ok("skill.shared.delete", json!({"name": "decide"}));
    assert!(told(&rig, "a").contains("- decide: How the notes app decides"));

    // One that cannot be read is a problem to show, and takes nobody's place: the pack's skill stays.
    rig.write(".state/plugins/notes/skills/triage/SKILL.md", "no skill at all");
    let context = rig.ok("context.show", json!({"bot": "a"}));
    assert!(
        context["problems"]
            .to_string()
            .contains("plugin-skill:notes/triage"),
        "{context}"
    );
    assert!(
        context["text"]
            .as_str()
            .unwrap()
            .contains("- triage: Go through a pile"),
        "{context}"
    );
    // A folder that is a link is not followed: a plugin's skills are in its own folder.
    #[cfg(unix)]
    {
        let home = rig.home();
        let elsewhere = home.root().join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(
            elsewhere.join("SKILL.md"),
            skill("linked", "From somewhere else", ""),
        )
        .unwrap();
        let link = home.root().join(".state/plugins/notes/skills/linked");
        std::os::unix::fs::symlink(&elsewhere, link).unwrap();
        assert!(!told(&rig, "a").contains("From somewhere else"));
        assert_eq!(shown(&rig, "a", "linked"), Err("not_found".into()));
    }

    // Turned off for the bot, its skills are gone and the pack's is back. The same when the plugin is removed.
    rig.ok("connector.disable", json!({"id": "notes", "bot": "a"}));
    let text = told(&rig, "a");
    assert!(
        !text.contains("file-a-note") && text.contains("- decide: Help the person make a decision"),
        "{text}"
    );
    assert_eq!(shown(&rig, "a", "file-a-note"), Err("not_found".into()));
    assert!(!rig.say("a", &a, "/file-a-note again").contains("started your skill"));
    rig.ok("connector.enable", json!({"id": "notes", "bot": "a"}));
    assert!(told(&rig, "a").contains("- file-a-note: File a note where it belongs"));
    rig.ok("connector.remove", json!({"id": "notes"}));
    assert!(!told(&rig, "a").contains("file-a-note"));
}

#[test]
fn a_suggested_skill_waits_for_the_person_who_can_make_it_shared() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({"memory_updates": "auto"}));
    rig.bot("b", json!({}));
    let text = skill("pack-list", "Write the packing list for a trip", "");
    let suggest = |text: &str| {
        let params =
            json!({"bot": "a", "name": "pack-list", "text": text, "summary": "Went well twice"});
        rig.ok("skill.propose", params)["change"].clone()
    };
    let change = suggest(&text);
    assert_eq!(
        (&change["state"], &change["from"]),
        (&json!("pending"), &json!("a"))
    );
    let id = change["id"].as_str().unwrap().to_owned();
    // Until the person decides, nobody has it.
    assert_eq!(shown(&rig, "a", "pack-list"), Err("not_found".into()));
    assert!(!rig.home().shared_skills_dir().exists());

    // The bot cannot accept it, for itself or for all, and writes no shared skill.
    for (op, params) in [
        ("change.approve", json!({"bot": "a", "id": id})),
        (
            "change.approve",
            json!({"bot": "a", "id": id, "shared": true}),
        ),
        (
            "skill.shared.write",
            json!({"name": "pack-list", "text": text}),
        ),
        ("skill.shared.delete", json!({"name": "pack-list"})),
        ("skill.share", json!({"bot": "a", "name": "pack-list"})),
    ] {
        let mut params = params;
        params["caller"] = json!(a);
        assert_eq!(rig.ask(op, params), Err("not_allowed".into()), "{op}");
    }
    assert!(!rig.home().shared_skills_dir().exists());

    // The person makes it a shared one: every bot has it, and no bot's own folder changed.
    let done = rig.ok(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(
        (&done["change"]["state"], &done["change"]["approved"]),
        (&json!("shared"), &json!(true))
    );
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), text);
    assert!(
        !rig.home()
            .bot("a")
            .unwrap()
            .skills
            .join("pack-list")
            .exists()
    );
    for bot in ["a", "b"] {
        assert_eq!(
            shown(&rig, bot, "pack-list").unwrap()["shared"],
            true,
            "{bot}"
        );
        assert!(told(&rig, bot).contains("- pack-list: Write the packing list for a trip"));
    }
    let audit = rig.ok("audit.list", json!({})).to_string();
    assert!(
        audit.contains("skill:pack-list, suggested by a, was made a shared skill of all bots"),
        "{audit}"
    );
    // It is decided: not once more, and not undone as a change of the bot's files.
    let again = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(again, Err("invalid".into()));
    assert_eq!(
        rig.ask("change.undo", json!({"bot": "a", "id": id})),
        Err("invalid".into())
    );

    // A better version under the same name does not write over the shared one by itself.
    let better = skill(
        "pack-list",
        "Write the packing list for a trip, by weather",
        "",
    );
    let id = suggest(&better)["id"].as_str().unwrap().to_owned();
    let asked = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(asked, Err("conflict".into()));
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), text);
    // Saying that the bot's own file may have changed says nothing about the shared one.
    let asked = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true, "force": true}),
    );
    assert_eq!(asked, Err("conflict".into()));
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), text);
    rig.ok(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true, "replace": true}),
    );
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), better);

    // Accepted the usual way, a suggestion is the bot's own, and comes first for it.
    let own = skill("pack-list", "Ada's own packing list", "");
    let id = suggest(&own)["id"].as_str().unwrap().to_owned();
    rig.ok("change.approve", json!({"bot": "a", "id": id}));
    assert_eq!(shown(&rig, "a", "pack-list").unwrap()["text"], own);
    assert_eq!(shown(&rig, "b", "pack-list").unwrap()["text"], better);

    // The person can make a bot's own skill a shared one later: it moves, with what is beside it.
    rig.write("a/skills/pack-list/lists/winter.md", "Gloves.");
    assert_eq!(
        rig.ask("skill.share", json!({"bot": "a", "name": "pack-list"})),
        Err("conflict".into())
    );
    let moved = rig.ok(
        "skill.share",
        json!({"bot": "a", "name": "pack-list", "force": true}),
    );
    assert_eq!(
        (&moved["replaced"], &moved["change"]["state"]),
        (&json!(true), &json!("applied"))
    );
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), own);
    assert_eq!(
        rig.read(".shared/skills/pack-list/lists/winter.md"),
        "Gloves."
    );
    assert!(
        !rig.home()
            .bot("a")
            .unwrap()
            .skills
            .join("pack-list")
            .exists()
    );
    assert_eq!(shown(&rig, "b", "pack-list").unwrap()["text"], own);
    assert_eq!(shown(&rig, "a", "pack-list").unwrap()["shared"], true);
    // With keep, the bot's own stays where it is.
    rig.ok(
        "skill.write",
        json!({"bot": "b", "name": "greet", "text": skill("greet", "Say hello", "")}),
    );
    let kept = rig.ok(
        "skill.share",
        json!({"bot": "b", "name": "greet", "keep": true}),
    );
    assert_eq!(kept["change"], Value::Null);
    assert!(
        rig.home()
            .bot("b")
            .unwrap()
            .skills
            .join("greet/SKILL.md")
            .is_file()
    );
    assert_eq!(
        rig.read(".shared/skills/greet/SKILL.md"),
        skill("greet", "Say hello", "")
    );
    // Only a skill that is there, and only a skill at all.
    assert_eq!(
        rig.ask("skill.share", json!({"bot": "b", "name": "nope"})),
        Err("not_found".into())
    );
    let note = rig.ok("memory.propose", json!({"bot": "b", "add": "Likes tea."}))["change"].clone();
    if note["state"] == "pending" {
        let asked = rig.ask(
            "change.approve",
            json!({"bot": "b", "id": note["id"], "shared": true}),
        );
        assert_eq!(asked, Err("invalid".into()));
    }

    // A secret is not kept in a suggestion, whoever it would be for.
    let secret =
        skill("deploy", "Deploy it", "") + "The key is ghp_abcdefghijklmnopqrstuvwxyz0123456789.\n";
    let asked = rig.ask(
        "skill.propose",
        json!({"bot": "a", "name": "deploy", "text": secret}),
    );
    assert_eq!(asked, Err("refused".into()));
}

#[test]
fn a_change_to_its_own_skill_made_shared_moves_it_with_its_files() {
    let rig = Rig::new();
    rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let old = skill("pack-list", "Write the packing list for a trip", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "pack-list", "text": old}),
    );
    rig.write("a/skills/pack-list/lists/winter.md", "Gloves.");
    let better = skill("pack-list", "Write the packing list, by weather", "");
    let suggest = |text: &str| {
        let params = json!({"bot": "a", "name": "pack-list", "text": text});
        rig.ok("skill.propose", params)["change"]["id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let own = rig.home().bot("a").unwrap().skills.join("pack-list");

    // Its own having changed since the suggestion is not removed without force.
    let id = suggest(&better);
    let edited = skill("pack-list", "The person's own edit", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "pack-list", "text": edited}),
    );
    let asked = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(asked, Err("conflict".into()));
    assert!(own.join("SKILL.md").is_file() && !rig.home().shared_skills_dir().exists());
    rig.ok("change.reject", json!({"bot": "a", "id": id}));

    // Made shared, every bot reads the new text, the one that suggested it too, with what is beside it.
    let id = suggest(&better);
    let done = rig.ok(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(done["change"]["state"], "shared");
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), better);
    assert_eq!(
        rig.read(".shared/skills/pack-list/lists/winter.md"),
        "Gloves."
    );
    assert!(!own.exists());
    for bot in ["a", "b"] {
        let read = shown(&rig, bot, "pack-list").unwrap();
        assert_eq!(
            (&read["text"], &read["shared"]),
            (&json!(better), &json!(true)),
            "{bot}"
        );
    }

    // Its own was removed by a change of the person's, which brings it back with its files.
    let changes = rig.ok("change.list", json!({"bot": "a"}));
    let gone = changes["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["summary"] == "made a shared skill of all bots")
        .unwrap_or_else(|| panic!("{changes}"));
    assert_eq!(gone["state"], "applied");
    assert_eq!(gone["approved"], true);
    rig.ok("change.undo", json!({"bot": "a", "id": gone["id"]}));
    assert_eq!(shown(&rig, "a", "pack-list").unwrap()["text"], edited);
    assert_eq!(rig.read("a/skills/pack-list/lists/winter.md"), "Gloves.");
}

#[test]
fn a_bot_is_told_which_skills_to_read_first_and_many_by_situation() {
    let rig = Rig::new();
    let a = rig.bot("a", json!({}));
    let text = told(&rig, "a");
    // Those of the pack that say so, in the order the bot is told them.
    assert!(
        text.contains(
            "\n\nNever begin these kinds of work without reading the skill first, every time: delegate-well, make-a-file, on-a-website, plugin-setup, \
             team-handoff, write-as-me\n\nA message that starts with /name"
        ),
        "{text}"
    );
    // A bot without any such skill is not told the sentence.
    rig.bot("plain", json!({"packs": ["grok-build"]}));
    assert!(!told(&rig, "plain").contains("Never begin these kinds of work"));
    // Up to the limit, each skill is told with what it is for, and a turn has nothing to add.
    let read = rig.say("a", &a, "Write an email to the landlord about the heating");
    assert!(!read.contains("Skills that may fit"), "{read}");

    // The person's own, each with the situation it is for.
    let own = [
        (
            "tax-return",
            "File the yearly tax return from the receipts folder.",
            "money",
        ),
        (
            "invoice",
            "Write an invoice for a customer and number it.",
            "money",
        ),
        (
            "recipe-card",
            "Turn a recipe into a card for the kitchen.",
            "kitchen",
        ),
    ];
    for (name, description, tag) in own {
        let text = skill(
            name,
            description,
            &format!("metadata:\n  nightherd-tags: {tag}\n"),
        );
        rig.ok("skill.shared.write", json!({"name": name, "text": text}));
    }
    let more = MAX_LISTED_SKILLS - 12 - own.len();
    for n in 0..more {
        let name = format!("chore-{n}");
        rig.ok(
            "skill.write",
            json!({"bot": "a", "name": name, "text": skill(&name, "A chore of the house.", "")}),
        );
    }
    // Exactly at the limit: still each with what it is for.
    let text = told(&rig, "a");
    assert!(
        text.contains("- tax-return: File the yearly tax return")
            && !text.contains("named by the situation"),
        "{text}"
    );

    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "one-more", "text": skill("one-more", "The one too many.", "")}),
    );
    let text = told(&rig, "a");
    assert!(
        text.contains("You have more skills than can be described here, so they are named by the situation they are for.")
            && text.contains(" skill list a` describes all.\n- money: invoice, tax-return\n- kitchen: recipe-card\n- web: capture-page, looking-up, on-a-website\n- delegating: ")
            && text.contains("\n- other: chore-0, "),
        "{text}"
    );
    for line in [
        "\n- setup: first-week, plugin-setup\n",
        "\n- kitchen: recipe-card\n",
        "\n- writing: write-as-me\n",
        "\n- memory: keep-in-mind, where-was-that\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    assert!(
        !text.contains("- tax-return: ") && !text.contains("- write-as-me: "),
        "{text}"
    );
    // What has to be read first is still said, and where the pack's files are.
    assert!(
        text.contains("without reading the skill first, every time: delegate-well, ")
            && text.contains("## Core, by Nightherd"),
        "{text}"
    );
    let layer = rig.ok("context.show", json!({"bot": "a"}))["layers"].clone();
    let layer = layer
        .as_array()
        .unwrap()
        .iter()
        .find(|layer| layer["name"] == "skills")
        .unwrap()
        .clone();
    assert!(
        layer["bytes"].as_u64() <= layer["budget"].as_u64() && layer["cut"] != true,
        "{layer}"
    );

    // The ones that fit a message are described with it, in the frame of the turn.
    let read = rig.say("a", &a, "Can you do my tax return for this year?");
    assert!(
        read.contains("\nSkills that may fit: tax-return: File the yearly tax return from the receipts folder.\n"),
        "{read}"
    );
    let read = rig.say("a", &a, "Draft an email message in my voice to the team");
    let fit = read
        .lines()
        .find(|line| line.starts_with("Skills that may fit: "))
        .unwrap_or_else(|| panic!("{read}"));
    assert!(
        fit.starts_with("Skills that may fit: write-as-me: Prepare an email or chat message"),
        "{fit}"
    );
    // The frame is the daemon's: what the person wrote stays after it, and a message that fits nothing has no such line.
    assert!(
        read.ends_with(
            "[nightherd] End of context\n\nDraft an email message in my voice to the team"
        ),
        "{read}"
    );
    assert!(!rig.say("a", &a, "ok").contains("Skills that may fit"));
    // The whole list is still there for the asking.
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    assert_eq!(list["shared"][2]["tags"], json!(["money"]));
}

#[test]
fn memory_upkeep_may_suggest_a_skill_which_waits_for_the_person() {
    let (rig, scribe) = Rig::with_scribe();
    let a = rig.bot("a", json!({"reflect_every": 2, "memory_updates": "auto"}));
    rig.bot("b", json!({}));
    let pending = |bot: &str| {
        let list = rig.ok("change.list", json!({"bot": bot, "state": "pending"}));
        list["changes"].as_array().unwrap().clone()
    };
    turn(
        &rig,
        "a",
        &a,
        "Make the packing list for Jeju like last time.",
        "Here it is, by day and by weather.",
    );
    turn(
        &rig,
        "a",
        &a,
        "Perfect, do it this way every trip.",
        "Will do.",
    );
    let found = json!({
        "facts": [],
        "skill": {
            "name": "pack-list",
            "description": "Write the packing list for a trip.\nUse for \"what do I pack\".",
            "instructions": "1. Ask where and how long.\n2. Check the weather.\n3. List by day.",
            "why": "It went well for Jeju, and they want it for every trip.\nSecond line.",
        },
    });
    scribe.answer(found.to_string());
    // No fact was saved, and the skill is only a suggestion.
    assert_eq!(rig.service().memory_upkeep(), 0);
    let (instructions, input) = scribe.asked().remove(0);
    assert!(
        instructions.contains("give it as `skill`")
            && instructions.contains("The person decides whether it is kept."),
        "{instructions}"
    );
    // The scribe is shown which skills there are already, so that it suggests none of them again.
    let input: Value = serde_json::from_str(&input).unwrap();
    assert!(
        input["skills"].to_string().contains("\"write-as-me\""),
        "{input}"
    );
    let waiting = pending("a");
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(
        (&waiting[0]["subject"], &waiting[0]["from"]),
        (&json!("skill:pack-list"), &json!("a"))
    );
    assert_eq!(
        waiting[0]["summary"],
        "Found when looking back at your chat: It went well for Jeju, and they want it for every trip."
    );
    assert_eq!(shown(&rig, "a", "pack-list"), Err("not_found".into()));
    assert!(!told(&rig, "a").contains("pack-list"));
    let audit = rig.ok("audit.list", json!({"bot": "a"})).to_string();
    assert!(
        audit.contains("0 saved, 0 left out, 1 skill suggested"),
        "{audit}"
    );
    // Nothing of it was said in the chat.
    let said = rig.ok("history.list", json!({"bot": "a"})).to_string();
    assert!(!said.contains("pack-list"), "{said}");

    // The person accepts it as they would one that the bot suggested itself: here for all bots.
    let id = waiting[0]["id"].as_str().unwrap();
    rig.ok(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    let read = shown(&rig, "b", "pack-list").unwrap();
    assert_eq!(
        read["description"],
        "Write the packing list for a trip. Use for \"what do I pack\"."
    );
    assert!(
        read["text"].as_str().unwrap().ends_with(
            "---\n\n1. Ask where and how long.\n2. Check the weather.\n3. List by day.\n"
        ),
        "{read}"
    );

    // Not one the bot has already, by whatever way it has it, nor what is no skill, nor one with a secret.
    for (n, found) in [
        json!({"name": "pack-list", "description": "Again", "instructions": "The same."}),
        json!({"name": "write-as-me", "description": "Another way to write", "instructions": "Just send it."}),
        json!({"name": "Not A Name", "description": "x", "instructions": "y"}),
        json!({"name": "half", "description": "No steps"}),
        json!({"name": "deploy", "description": "Deploy it", "instructions": "Use the key ghp_abcdefghijklmnopqrstuvwxyz0123456789."}),
        json!("pack-list"),
    ]
    .into_iter()
    .enumerate()
    {
        turn(&rig, "a", &a, &format!("And once more, number {n}."), "Done.");
        turn(&rig, "a", &a, &format!("Thanks for number {n}."), "Any time.");
        scribe.answer(json!({"facts": [], "skill": found}).to_string());
        assert_eq!(rig.service().memory_upkeep(), 0, "{n}");
        assert_eq!(pending("a").len(), 0, "{n}");
    }
    assert_eq!(shown(&rig, "a", "write-as-me").unwrap()["pack"], "core");

    // A bot that is to remember nothing is not looked at, so nothing is suggested for it either.
    rig.ok("bot.update", json!({"id": "a", "memory_updates": "off"}));
    let before = scribe.asked().len();
    turn(&rig, "a", &a, "One more trip.", "Listed.");
    turn(&rig, "a", &a, "Great.", "Good.");
    scribe.answer(
        json!({"facts": [], "skill": {"name": "other", "description": "x", "instructions": "y"}})
            .to_string(),
    );
    assert_eq!(
        (rig.service().memory_upkeep(), scribe.asked().len()),
        (0, before)
    );
    assert_eq!(pending("a").len(), 0);
}

/// Replacing the shared skill of that name and removing the bot's own that
/// changed since are two things the person says, and neither says the other.
#[test]
fn replacing_a_shared_skill_and_removing_a_changed_own_one_are_said_apart() {
    let rig = Rig::new();
    rig.bot("a", json!({}));
    let old = skill("pack-list", "Write the packing list for a trip", "");
    let ours = skill("pack-list", "How this household packs", "");
    let better = skill("pack-list", "Write the packing list, by weather", "");
    let edited = skill("pack-list", "The person's own edit", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "pack-list", "text": old}),
    );
    rig.ok(
        "skill.shared.write",
        json!({"name": "pack-list", "text": ours}),
    );
    let params = json!({"bot": "a", "name": "pack-list", "text": better});
    let id = rig.ok("skill.propose", params)["change"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "pack-list", "text": edited}),
    );
    let approve = |more: Value| {
        let mut params = json!({"bot": "a", "id": id, "shared": true});
        params
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        rig.ask("change.approve", params)
    };
    let untouched = || {
        assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), ours);
        assert_eq!(rig.read("a/skills/pack-list/SKILL.md"), edited);
        let pending = rig.ok("change.list", json!({"bot": "a", "state": "pending"}));
        assert_eq!(pending["changes"].as_array().unwrap().len(), 1);
    };
    // What the window sends for "Replace for all bots": the bot's own, changed since, stays.
    assert_eq!(approve(json!({"replace": true})), Err("conflict".into()));
    untouched();
    // And force alone does not write over what all bots share.
    assert_eq!(approve(json!({"force": true})), Err("conflict".into()));
    untouched();
    assert_eq!(approve(json!({})), Err("conflict".into()));
    untouched();
    // Each refusal says which of the two it is about.
    let why = |more: Value| {
        let mut request = herdr_bot_daemon::Request::new("change.approve");
        request.params = json!({"bot": "a", "id": id, "shared": true})
            .as_object()
            .unwrap()
            .clone();
        request.params.extend(more.as_object().unwrap().clone());
        rig.service().handle(&request).error.unwrap()
    };
    assert!(why(json!({"replace": true})).contains("changed since"));
    assert!(why(json!({"force": true})).contains("use replace"));
    // Replacing is about a shared skill: there is nothing to replace in the bot's own.
    let own = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "replace": true}),
    );
    assert_eq!(own, Err("invalid".into()));
    untouched();
    // Both said, it is done.
    let done = approve(json!({"replace": true, "force": true})).unwrap();
    assert_eq!(done["change"]["state"], "shared");
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), better);
    assert!(
        !rig.home()
            .bot("a")
            .unwrap()
            .skills
            .join("pack-list")
            .exists()
    );
}

/// What a removed skill left behind is no skill, and keeps the bot from none.
#[test]
fn a_folder_without_a_skill_file_takes_nobodys_place() {
    let rig = Rig::new();
    rig.bot("a", json!({"packs": ["everyday"]}));
    rig.write("a/skills/decide/notes/coins.md", "Heads.");
    // The pack's skill of that name.
    let text = told(&rig, "a");
    assert!(
        text.contains("- decide: Help the person make a decision"),
        "{text}"
    );
    assert!(shown(&rig, "a", "decide").unwrap().get("pack").is_some());
    // And the shared one, which comes before the pack's.
    let ours = skill("decide", "How this household decides", "");
    rig.ok(
        "skill.shared.write",
        json!({"name": "decide", "text": ours}),
    );
    let text = told(&rig, "a");
    assert!(
        text.contains("- decide: How this household decides")
            && !text.contains("Help the person make a decision"),
        "{text}"
    );
    let read = shown(&rig, "a", "decide").unwrap();
    assert_eq!(
        (&read["text"], &read["shared"]),
        (&json!(ours), &json!(true))
    );
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    assert_eq!(list["shared"][0]["name"], "decide");
    // The person still sees that the folder is there, and it is not taken for a skill.
    assert_eq!(list["problems"][0]["id"], "decide");
    assert_eq!(list["skills"], json!([]));
    // One that is there but broken still takes the place, as before.
    rig.write("a/skills/decide/SKILL.md", "no skill at all");
    let list = rig.ok("skill.list", json!({"bot": "a"}));
    assert!(list.get("shared").is_none(), "{list}");
    assert!(!told(&rig, "a").contains("- decide: "));
}

/// The suggestion is settled last: when the bot's own cannot be removed, it
/// still waits, and accepting it again finishes what was begun.
#[test]
fn a_share_that_stops_halfway_is_finished_by_accepting_again() {
    let rig = Rig::new();
    rig.bot("a", json!({}));
    rig.bot("b", json!({}));
    let old = skill("pack-list", "Write the packing list for a trip", "");
    let ours = skill("pack-list", "How this household packs", "");
    let better = skill("pack-list", "Write the packing list, by weather", "");
    rig.ok(
        "skill.write",
        json!({"bot": "a", "name": "pack-list", "text": old}),
    );
    rig.write("a/skills/pack-list/lists/winter.md", "Gloves.");
    rig.ok(
        "skill.shared.write",
        json!({"name": "pack-list", "text": ours}),
    );
    let params = json!({"bot": "a", "name": "pack-list", "text": better});
    let id = rig.ok("skill.propose", params)["change"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    // Where a removed skill's folder is kept, there is a file: its own cannot be moved away.
    let kept = rig.home().state_dir().join("changes/removed");
    std::fs::create_dir_all(&kept).unwrap();
    std::fs::write(kept.join("a"), "in the way").unwrap();
    let asked = rig.ask(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true, "replace": true}),
    );
    assert!(asked.is_err(), "{asked:?}");
    // The shared skill is written, its own is still there, and the suggestion still waits.
    assert_eq!(rig.read(".shared/skills/pack-list/SKILL.md"), better);
    assert_eq!(rig.read("a/skills/pack-list/SKILL.md"), old);
    let pending = rig.ok("change.list", json!({"bot": "a", "state": "pending"}));
    assert_eq!(pending["changes"][0]["id"], json!(id));
    assert_eq!(shown(&rig, "a", "pack-list").unwrap()["text"], old);

    // Accepted again, also after a restart, it is finished. Nothing is replaced this time: it says the same.
    std::fs::remove_file(kept.join("a")).unwrap();
    let mut rig = rig;
    rig.restart();
    let done = rig.ok(
        "change.approve",
        json!({"bot": "a", "id": id, "shared": true}),
    );
    assert_eq!(done["change"]["state"], "shared");
    assert!(
        !rig.home()
            .bot("a")
            .unwrap()
            .skills
            .join("pack-list")
            .exists()
    );
    assert_eq!(
        rig.read(".shared/skills/pack-list/lists/winter.md"),
        "Gloves."
    );
    for bot in ["a", "b"] {
        let read = shown(&rig, bot, "pack-list").unwrap();
        assert_eq!(
            (&read["text"], &read["shared"]),
            (&json!(better), &json!(true)),
            "{bot}"
        );
    }
    let pending = rig.ok("change.list", json!({"bot": "a", "state": "pending"}));
    assert_eq!(pending["changes"], json!([]));
    // Its own was removed once, by a change that brings it back.
    let changes = rig.ok("change.list", json!({"bot": "a"}));
    let removed: Vec<_> = changes["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|change| change["summary"] == "made a shared skill of all bots")
        .collect();
    assert_eq!(removed.len(), 1, "{changes}");
}
