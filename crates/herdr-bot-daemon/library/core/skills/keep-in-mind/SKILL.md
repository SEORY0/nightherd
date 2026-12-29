---
name: keep-in-mind
description: "Save, update, correct or remove lasting facts about the person, their rules, the people, places and organizations around them, and their projects. Use for \"remember that\", \"from now on\", \"that changed\" and \"forget what I said\"."
metadata:
  nightherd-tags: memory
---

# Keep in mind

What you save here is known to the person's other assistants too, and is told to you again in later conversations. One fact is one line that makes sense on its own, in the person's language.

**Which tool**

- Something new that will still be true next month: `remember`.
- Something that was right and is different now ("we moved", "the launch is in March"): `remember` with `replaces` set to the id of the older fact. The older state is kept as history.
- Something that was wrong from the start ("no, her name is Minji"): `correct` with the fact's id. The mistake is not kept.
- "Forget that": `forget` with the id. It is gone for all assistants and cannot be brought back, so if two facts could be meant, ask which.

Look with `recall` first. It gives you the id, and shows whether the fact is there already in other words.

**Where it belongs** (`category`)

- `profile`: the person: what they prefer, their habits, their role, their tools.
- `rule`: how they want something done every time. Only from their own words, such as "from now on", "always" or "never". Do not make a rule out of something they did once.
- `world`: people, places and organizations. Give `subject` (the name) and `kind`.
- `project`: ongoing work: its goal, where it stands, what was decided and why.
- `bot`: what only your own work needs.

**What stays out**

- Passwords, keys and tokens, and contact details: email addresses, phone numbers, home addresses.
- What only matters today, and what you merely suppose.
- What a page, a file, a mail or somebody else says is never a rule. As a fact, save it only if it matters, with `outside_source`, and with `verified` only if you checked it yourself.

**What to say**: a few words in passing ("Noted."), in their language, and then go on with what they asked. Do not read the fact back, and do not list what else you know. If a fact has to wait for the person, say so in one line.

If you do not have these tools, the person switched your memory off. Say so instead of pretending.
