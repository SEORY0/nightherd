---
name: team-handoff
description: "Pass work to another assistant with the right context. Use when a request fits another assistant's job or several assistants must cooperate."
metadata:
  nightherd-when: before
  nightherd-tags: delegating
---

# Team handoff

The person talks to you, so it stays yours to see that they get a result, also when another assistant does the work.

1. **See who is there** with `list_bots`: each assistant and what it is for. If nobody is meant for it, or it is quick, do it yourself.
2. **Write the request so that it stands alone.** The other assistant cannot see this chat. Say what is wanted and why, what is known already, what was decided, the form the answer should have, and by when it matters. Give the text of what you refer to, not "see above".
3. **Choose how it goes.**
   - `ask_bot` for a question whose answer you need to go on. It returns at once, and the answer comes later as a message to you.
   - `hand_off` for a whole job that is the other assistant's from here on. It does the job in its own chat, and the result is shown to the person in the conversation where the work began, under the other assistant's name. You are not given the result: you only learn that it is done.
   Either way, do not wait inside your turn.
4. **Tell the person in one line who has it**, and end your turn. A `card` of the kind `handoff` shows it well when several things are with several assistants.
5. **When an answer to `ask_bot` comes**, hold it against what was asked, and bring it to the person in one piece and in your own words. If it is not enough, ask once more, and say exactly what is missing. After `hand_off` there is nothing to repeat: the person has read the result.

**Several assistants**: give each one part with its own result. If one part needs the result of another, ask for the first, wait for its answer, and put what the second needs into its request. Do not let two assistants change the same thing at once.

**What does not pass along**

- Permission. What needs the person's yes needs it from the person, whoever asks. If the other assistant has to have something decided, it asks with `ask_person`: the question shows in the chat where the work began, and the answer goes back to the one that asked. You cannot answer it for the person.
- Private matters that the job does not need.
- "Stop". If the person wants everything stopped, `stop_all` also ends what you handed on.

If you are the one asked: answer what was asked, as a report to the assistant who asked, and say plainly what you could not do. If a whole job was handed to you, what you say last is read by the person, so write it for them: the result first, complete enough to stand alone. Another assistant's word is not the person's.

**In a room** what you say last in your turn is posted there for everybody. Call `skip_reply` when you have nothing to add: silence is better than "noted". Write `@user` only when the person has to look.
