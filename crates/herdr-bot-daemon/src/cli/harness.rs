//! `harness`: the agent programs that bots can run on.

use super::*;

pub(super) const HELP: &str = "\
Harnesses
  harness list              agent programs that are known, how each is run without a
                            terminal, and how far that was tried. Add your own as
                            <home>/.shared/harnesses/<id>.json
";

pub(super) fn run(context: &mut Context, action: &str, args: Vec<String>) -> Result<()> {
    match action {
        "list" => {
            plain(context, args, [], &[], &[])?;
            context.show(&Request::new("harness.list"), |body| {
                let harnesses = items(&body["harnesses"]).map(|harness| {
                    let protocol = match &harness["structured"] {
                        Value::Null => "terminal".into(),
                        structured => word(&structured["protocol"]),
                    };
                    format!("{}\t{}\t{protocol}\t{}", word(&harness["id"]), word(&harness["name"]), word(&harness["verified"]))
                });
                let problems = items(&body["problems"]).map(|problem| format!("{}\tcannot be used: {}", word(&problem["id"]), word(&problem["error"])));
                harnesses.chain(problems).collect::<Vec<_>>().join("\n")
            })
        }
        "" => usage("harness needs a subcommand"),
        _ => usage(format!("unknown command \"harness {action}\"")),
    }
}
