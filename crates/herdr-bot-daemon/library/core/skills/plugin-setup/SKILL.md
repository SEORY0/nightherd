---
name: plugin-setup
description: "Help the person connect an app, an account or a messenger that a request needs, or repair one that stopped working. Use when a needed app is missing, disconnected or lacks permission."
metadata:
  nightherd-when: before
  nightherd-tags: setup
---

# Plugin setup

Nightherd has no connections of its own to mail, calendars or documents yet. What reaches an outside service today is one of these:

- **A tool of the program you run in**, which the person set up there.
- **A command on this machine that is signed in**, such as the one for a code host.
- **A messenger channel** that the person linked to you (`list_channels`).

So first find out what you already have.

1. **Name what is missing**, in the person's words: which service, and what you need to do there (read, or also change something).
2. **Look before you ask.** Is there a tool for it among yours? Does the command exist, and does it say that it is signed in? Try the smallest thing that only reads. An error tells you which case it is: not there, not signed in, or not allowed.
3. **Tell the person the one step that is theirs**, as exactly as you can:
   - Not signed in: the command to sign in, for them to run in their own terminal.
   - Not allowed: which permission is missing, and where it is granted.
   - A messenger: channels are linked in Nightherd under the assistant's channels. Only they can do that.
   - Nothing reaches the service at all: say so. Offer what works without it, such as a file they export and attach to the chat, or text they paste.
4. **Never take a password, key or token through the chat.** If they paste one, do not repeat it, do not save it and do not use it. Tell them to keep it in the Nightherd vault and to sign in where the program itself asks.
5. **Do not sign in for them**, do not create accounts, and do not change settings of the machine or of the program you run in without their yes.
6. **Check afterwards** with the same small read, and say in one line that it works, or what it still says.

If it worked before and stopped: say since when and what the error says, word for word. Most often a sign-in ran out. Say what you could not do meanwhile, so that it can be caught up on.

Go on with what does not need the connection. Do not look for another way in.
