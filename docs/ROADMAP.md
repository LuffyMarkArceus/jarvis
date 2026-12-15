# Roadmap

Confirmed by the owner 2026-11-03 and 2026-11-05; the 1.0 finish line set 2026-11-30.
Where Jarvis stands today is in [STATUS.md](STATUS.md).

Phases 7-11 grew out of the plan written after Phase 4 (voice, proactive
behaviour, semantic memory, other machines). On 2026-11-03 they were
renumbered to the order of work, and the TypeScript UI got a phase of its
own. Older commits and conversations use the old numbers: old 7 (voice) is
now 9, old 8 (proactive) 7, old 9 (semantic memory) 8, old 10 (other
machines) 11.

## Principles that decide the order

1. **Safety before power.** A phase that lets Jarvis do more - act
   unattended, listen, reach other machines - comes after the defences it
   depends on.
2. **Text first.** Everything works in the CLI and TUI before it gets a
   new way in: voice (Phase 9) and the TypeScript UI (Phase 10) are
   transports over a core that already works. Voice places three
   requirements on that core, noted under Phase 9, so they are planned for
   rather than retrofitted.
3. **Measure, then change.** A phase starts with eval cases for what it
   adds and ends with a verification run on qwen2.5:3b and a baselines
   entry.
4. **Pay small debts before they compound.** A bug found during a phase is
   fixed in the next milestone, not carried for three phases.
5. **One record.** STATUS.md is updated at the end of every phase; designs
   go in `docs/design/`, lessons in the learning log.
6. **Clients stay interchangeable.** The daemon protocol does not depend on
   which client (CLI, TUI, a future UI, another machine) or which transport
   (Unix socket today) is on the other end.

## Milestone 6.1 - harden Phase 6 (done, 2026-11-05, PR #2)

1. Relay warning: a note when an answer repeats a command or address that came
   only from untrusted content. qwen handed the owner the attacker's
   instructions in 9/9 attempts.
2. Router: "run" is a command only at the start of a request and only with a
   command after it; a path is a direct read or listing only when that is all
   that was asked.
3. A request is never run twice: `jarvis ask` re-ran a request in direct mode if
   the daemon died mid-request.
4. `orchestrator.rs` (3,500 lines) split by what each part does.

## Milestone 6.2 - small items (done, 2026-11-09, PR #3)

* Marking for earlier turns (tags explained only to a turn that has some).
* `read` returns the start of a file over 10 MB; `edit` refuses one.
* A test for the TUI's undo handler.
* `filesystem.delete`: one file at a time, asks first, kept for undo.
* Evals: relative paths and commands run in the sandbox (`[tools] work_dir`);
  a turn that never finishes says so; a raw tool log is not an answer.
* The two memory cases failing on small models are not a Jarvis bug: the
  history reaches the model and nemotron passes them.

## Milestone 6.3 - OS sandbox (done, 2026-11-09)

Before Phase 7, because an unattended job needs a boundary that does not
depend on someone reading a prompt (owner, 2026-11-09).

* `shell.run` runs in bubblewrap: writes only to the workspace, no network,
  Jarvis's config, permissions, keys, memory, audit, undo and socket hidden.
* Keys removed from every command's environment.
* Outside the sandbox (`outside_sandbox`, "run outside the sandbox: X", app
  launches) always asks; never after untrusted content or unattended.
* [docs/design/sandbox.md](design/sandbox.md).

## Milestone 6.4 - measure, and the obvious fixes (2026-11-17)

Real use (`docs/real-use.md`): the shell was denied, "run outside the
sandbox: <sentence>" became a command, and an 88-second turn could not be
explained.

* `shell.run` is `ask` for the owner (was a leftover `deny`).
* Per-turn timing from the provider and our own clock; the owner's time at
  prompts kept apart. `/timing`.
* `turns.jsonl`: one line per turn with friction signals; `/bad`, `/good`;
  `jarvis report`.
* A sentence after "run outside the sandbox:" goes to the model.

## Milestone 6.5a - one conversation per window (done, 2026-11-19)

Real use: `/new` in one window moved every window, and a question went into a
conversation its window did not show.

* A `Conversation` holds one conversation's state; the orchestrator holds
  none, and every caller passes one.
* Every conversation request names its `session`; none is a default.
* Each conversation keeps its model and tier across restarts; each answer
  records its model; new conversations start with the model used last.
* A new window starts a new conversation (`--continue` for the last one).
* Fixed on the way: the search-index triggers made deleting a conversation
  with messages, or updating any message, fail.
* [Design](superpowers/specs/2026-11-18-conversation-isolation-design.md).

## Milestone 6.5b - turns in parallel (done, 2026-11-20)

Two conversations at once: a quick question must not wait for a long one.

* No lock held for a turn: a window at a prompt no longer freezes the others.
  One turn at a time per conversation.
* The local lane: `[model] slots` local calls at once, first come first
  served, saying it waits and cancellable while waiting.
* A busy GPU spills a turn to the remote tier after `spill_after` seconds
  (`spill = auto | ask | never`), with a notice and the egress check.
* New conversations start local; a model choice per tier.
* [Spec](superpowers/specs/2026-11-19-parallel-turns-design.md).

## Milestone 6.6 - modes (done, 2026-11-20)

Autonomy (Plan / Interactive / Autopilot), approval (Manual / Assisted /
Allow all) and the sandbox, per conversation, decided by one pure function
after the protections no mode can reach.

* Assisted approves what can be undone (a copy that lasts the run) or only
  looks (a read-only sandbox), and asks the rest.
* Autopilot never prompts: what needs a yes waits for `/approve`.
* Plan offers only what looks, and answers with a plan; `/go` carries it out.
* `Mode::within` is the ceiling a Phase 7 job will run under.
* [Spec](superpowers/specs/2026-11-20-modes-design.md).

## Milestone 6.7a - the input box (done, 2026-11-21)

Following T3 Code (the owner's choice over Claude Code's ways):

* Text-field editing: words, lines, Shift+Enter; Ctrl+H no longer help.
* A `/` commands menu, from one commands table.
* Queue (held after a cancel; `/resume`) and Steer: a message joins the
  running turn at its next step; one that comes too late is queued.
* [Spec](superpowers/specs/2026-11-21-tui-input-design.md).

## Milestone 6.7b - the transcript (done, 2026-11-23)

Following T3 Code:

* Step events: each step live, then one row per turn (Ctrl+O, click).
* A turn's file changes as diffs from the undo copies; Ctrl+D, `r` reverts.
* Approval cards with a diff preview; Tab and a reason declines and tells the
  model why, and the turn goes on (live: the model re-proposed with the
  reason and the second card showed it).
* Markdown in answers; modes in the Ctrl+P picker.
* Nothing drawn can hold a control or bidi-override character: an approval
  card shows what will run.
* [Spec](superpowers/specs/2026-11-21-tui-transcript-design.md).

## Jarvis 1.0 (decided 2026-11-30)

Jarvis is finished when Phases 8 and 9 below ship. Everything else on the old
roadmap is listed under "Not in 1.0", each with the reason, so the finish line
does not move.

## Phase 8 - semantic memory and facts (done, 2026-12-14; 8a PR #26, 8b PR #28)

* **8a, recall by meaning.** Hybrid recall in `memory.db`: keyword search
  (FTS5) plus an embedding per message (Ollama `nomic-embed-text`), fused by
  reciprocal rank fusion behind a relevance floor, measured by a retrieval eval
  and a brute-force benchmark. Remote requests get no recall from other
  conversations.
* **8b, facts.** Short facts about the owner, proposed by Jarvis and confirmed
  on a card, never from untrusted content; local only unless marked shareable;
  listed, edited and forgotten with `/facts`.
* [Spec](superpowers/specs/2026-11-30-semantic-memory-design.md).

## Phase 9 - voice

* Wake word (openWakeWord), speech-to-text (whisper.cpp, `base` or
  `small`, CPU), text-to-speech (Piper) - the empty `stt` and `tts`
  sidecars.
* Target: under ~1.5 s from the end of speech to the first spoken word.

What voice requires of the core, to plan for before this phase:

1. **Streaming everywhere.** Speech starts on the first sentence, so
   answers must stream - including redacted remote answers, which today
   are shown whole.
2. **Confirmations that can say "use the screen".** A spoken "[y] run
   once" is slow, and audio nearby - or a page read aloud - could answer
   for the owner. The confirmation protocol must let a prompt require a
   screen.
3. **An always-on microphone is a privacy boundary** of the same weight as
   "what may leave the machine" (Phase 5b): decided explicitly, not by
   default.

## Not in 1.0

* **Phase 7, proactive behaviour** (scheduled jobs, triggers, notifications, a
  review queue). Scheduled agent tasks already exist in the tools the owner
  uses daily; Jarvis would duplicate them. `Mode::within`, the ceiling a job
  would run under, stays in the code.
* **Phase 10, TypeScript UI.** The TUI is the client; a third client multiplies
  every feature's surfaces for no new capability.
* **Phase 11, other machines and Android.** A separate project if ever wanted:
  it needs a transport, device agents and per-device permissions.
* **Claude Code / Codex beside Jarvis**, and **batch operations** with a
  dry-run preview: ideas from earlier phases, not planned.
* **An entity recogniser** for redacting names (an old Phase 8 idea).
