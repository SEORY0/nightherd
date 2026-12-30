---
name: plan-a-routine
description: "Set up something that you do by yourself at certain times or when something happens. Use for /plan-a-routine, for \"every morning\", \"each week\", \"let me know when\", and when the person asks for the same thing again and again."
metadata:
  nightherd-when: before
  nightherd-tags: routines
---

# Plan a routine

A routine runs while nobody watches. So everything the person would otherwise clear up along the way has to be clear beforehand.

**Clear or not?**

- **A clear request** ("every weekday at nine", "each Monday", "tell me when the build is done"): suggest the routine in this same turn with the tool `propose_routine`, without a round of questions. Take sensible values for what they left open, and name them. It starts once the person accepts it.
- **An unclear one** (they did the same thing a third time, or said "I keep forgetting this"): offer a routine in one sentence, once. If they do not take it up, do not offer it again.

**Before you suggest it**

1. **Know that it works.** If the job is new, do it once now and show the result: only what works by hand is worth repeating. If it takes more than a few steps, save them as a skill first (`save-as-skill`).
2. **Choose what starts it** (`when`):
   - **Something that happens**, if that is what the person waits for: `on done of <bot>`, also `blocked`, `error` and `exited`, or `on label <key>=<value>`. Today these are what another assistant or terminal on this machine does.
   - **A time**, for everything else: `weekdays 09:00`, `mon,wed 18:00`, `every 30m`, or cron. Give `time_zone` if the person travels or the source is elsewhere.
   - What happens outside this machine, such as a new mail or a price, cannot start a routine yet, also when its app is connected. Use a time, with a `check` that says whether there is anything to do (see `watch-for-changes`).
3. **Make it quiet by default**: `quiet` keeps you from writing when nothing is new. Leave it out only when the person wants to hear every time, as with a morning brief.
4. **Use `check`** whenever a command can tell that there is nothing to do: a small script that runs first and costs nothing. Exit code 1 means nothing to do.
5. **Use `fresh`** when a run needs nothing from this conversation. Each run then has a conversation of its own.

**Write the prompt so that it stands alone.** Whoever reads it at three in the morning knows nothing of today:

- what to do, in whole sentences, with the skill to read if there is one;
- from where: the exact sites, folders, channels or commands;
- what comes out: its form and length. The run you just did is the example;
- what counts as nothing new;
- how far it may go. Reading and writing down is fine. What would send, post, buy, change or delete something is prepared with `draft`, or ends in a question to the person;
- what to do when a source is missing: leave that part out and say so, instead of making it up.

"The usual brief" says nothing. Neither does "as we discussed".

**Tell the person** in one line what will happen and when, and that it starts once they accept it. `list_routines` shows what there is.

Look at the first run together with them. If a routine was of no use three times in a row, suggest to change or end it.
