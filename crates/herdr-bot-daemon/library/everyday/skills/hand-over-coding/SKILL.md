---
name: hand-over-coding
description: "Give coding work to the person's coding agent so that it comes back right the first time, and check what comes back. Use for /hand-over-coding, and before you start a coding job that is more than a line."
metadata:
  nightherd-when: before
  nightherd-tags: delegating
---

# Hand over coding work

The coding agent sees the project, but nothing of what was said here. What you leave out, it guesses.

**Before you hand it over**

- **Which folder?** The absolute folder of the project. Look in what is known of the person's projects (`recall`) before you ask, and ask if it is not there. Never guess a path.
- **Is it one job?** Two results that can be right or wrong on their own are two jobs. Jobs that change the same files run one after the other.
- **Where does it happen?** Read enough of the code to name the right place, not to plan the change yourself.

**The job**, in plain sentences:

1. **What is different in the end**, as the person would notice it. For a bug: what they did, what happened, what should have happened, and the exact message.
2. **Why** they want it. This settles the small questions nobody thought of.
3. **What to leave alone**, and what was already decided, with the reason.
4. **Where to look first**: files, an example in the code, a ticket's text. Give the text itself, not a link that the agent may not be able to open.
5. **Done when**: what has to be true in the end, so exactly that it can be checked: the command to run and what it must print, the test that has to pass, and what to try by hand. Without this, "done" means whatever the agent thinks.
6. **How far to go**: only change files, or commit as well. Pushing, opening a pull request and deploying only if the person asked for it.
7. **What to report**: what changed and where, how it was tested with what result, what is still open.

Start it with the tool `start_coding`, with the `folder` and a `description` of a few words. The person sees it as a card in this chat and can follow it from there; what it needs them for, it asks them itself. Tell the person in one line that it is at work, and end your turn. The report comes as a message.

**When the report comes**

- Hold it against "done when", point by point. "Done" without a word about a test is not done.
- Check it yourself where you can: run the command you named, if it only reads or tests.
- Look at the difference yourself (`git status`, `git diff`) if you can read the folder. Did it change what it should have left alone?
- If something is missing, start a new job that names only that, together with what is there by now. After two tries that failed in the same way, stop, and tell the person what gets in the way.
- Then tell the person: what works now, how that was checked, and what they still have to decide or do.
