# Skills that come with the app

Each folder is a pack that a person switches on for a bot, or for all coding work. `core` is on for every new bot, and was switched on once for the bots there were before it; the person can switch it off like any other. In each folder, `pack.json` says what it is, and `skills/<name>/SKILL.md` are its skills in the [open format](https://agentskills.io). `build.rs` builds everything below the packs into `nightherd-botd`.

| Pack | From | License | Changed here |
| - | - | - | - |
| `core` | written for Nightherd | the app's own, Apache-2.0 | |
| `everyday` | written for Nightherd | the app's own, Apache-2.0 | |
| `grok-build` | prompts of [xai-org/grok-build](https://github.com/xai-org/grok-build/tree/2bdd1d6a6369de0e8c68132ea4539e9abd9e14a8) at `2bdd1d6`: `goal_*.md` and `deep_research.rhai` | Apache-2.0, © 2023-2026 SpaceXAI | shortened and turned into skills for any agent; each file says so |
| `pstack` | [cursor/plugins](https://github.com/cursor/plugins/tree/48669ee2546d78385e7ef9373fa389050f03b910/pstack), folder `pstack`, version 0.15.51 at `48669ee` | MIT, © 2026 Lauren Tan | no file; `pack.json` and `nightherd.md` are ours |

Not taken from pstack, because it only makes sense in Cursor or needs programs of its own: the skills `setup-pstack`, `poteto-help`, `make-bot-ui` and `statechart`, the TypeScript in `poteto-mode/scripts`, `automations/`, `docs/`, and the pictures.

xAI publishes neither the skills of Grok Bot nor the ones bundled with Grok Build. Nothing here was taken from those programs.

## What comes before a pack

A bot reads a skill by its name, and the first of these that has it counts: the bot's own (`<bot>/skills/<name>/`), the person's shared skills that every bot has (`<home>/.shared/skills/<name>/`), then the packs. So a pack's skill is replaced, for one bot or for all, by writing one of the same name.

## What a skill says for Nightherd

Beside `name` and `description`, a `SKILL.md` may say two things under `metadata:` (or at the top level) that only Nightherd reads:

- `nightherd-when: before`: the bot is told to read it before it begins such a job, every time. This is guidance in what the bot is told, and nothing enforces it.
- `nightherd-tags: writing, mail`: the situations it is for. A bot with more than 40 skills is told them by name under these, and the ones that fit a message are described with that message.

`core` and `everyday` name only tools that the daemon has now. Where the design (`docs/nightherd-design.md`, section 5) assumes connectors, a browser or routines that start at once, they say what works today: `plugin-setup` and `on-a-website` in `core`, and `plan-a-routine`, `watch-for-changes` and `morning-brief` in `everyday`. Bring them up to date in the phase that adds the ability.

## Changing something

- Files of others stay word for word as they are at the commit above, so that a newer version can be compared and copied over. What has to be different here goes into the pack's `nightherd.md`, which everybody is told to read first.
- `tests/library.rs` checks that every skill can be read, that the files a skill names are there, that what is left out is named in `nightherd.md`, and that `core` and `everyday` name no tool that the daemon does not have.
- A new pack of somebody else's needs its license file beside `pack.json` and an entry in `licenses/inventory.json`.
