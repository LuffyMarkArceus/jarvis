# Status

Where Jarvis is, what is open, and where to read more. Updated at the end of
every phase, as part of finishing it. The plan ahead is in
[ROADMAP.md](ROADMAP.md).

Last updated: 2026-12-08, at the start of Phase 8 (main `363d7b3`).

**Jarvis 1.0 = Phase 8 (semantic memory and facts) + Phase 9 (voice).** The rest
of the old roadmap is listed in ROADMAP.md under "Not in 1.0".

## At a glance

| | |
| --- | --- |
| Code | Rust workspace (`core`, `cli`, `tui`, `common`) + Python MCP sidecars: about 21.6k lines of production Rust and 16.8k of tests (blank lines and comments excluded), 2.3k of Python |
| Tests | 849 (`cargo test --workspace`), CI on every push, with real bubblewrap |
| Evals | a retrieval eval (`jarvis eval recall`, 36 queries: hybrid recall 78.6% hit, 41% pollution against keyword's 71% and 67%) and 60 cases (`jarvis eval`); qwen2.5:3b 93.3% at 879033f, llama3.2:1b 85.6% and nemotron-3-ultra 96.7% at e0aed78 ([BASELINES](../evals/BASELINES.md)); findings in [docs/findings](findings/) |
| Models | local: Ollama (qwen2.5:3b by default and for verification, llama3.2:1b for development); remote: OpenRouter free tier (nemotron-3-ultra) |
| Lessons | 29 entries in the [learning log](learning/README.md) |

## Phases

Phases 1-4 are reconstructed from the git history; their plan was made in
earlier sessions and is not in the repository.

| Phase | What it gave Jarvis | Done | Read |
| --- | --- | --- | --- |
| 0 | Scaffolding: Rust daemon, CLI, TUI skeleton, Ollama | 2026-10-21 | - |
| 1 | Memory (SQLite), daemon + Unix-socket IPC, sessions | 2026-10-21 | README "Memory" |
| 2 | Permissions and audit log, filesystem/shell/system tools, agent loop, deterministic router | 2026-10-22 | README "How a turn is decided" |
| 3 | Terminal UI, streaming and cancel, cross-session recall (FTS5), MCP client | 2026-10-24 | README |
| 4 | Web search and fetch sidecars, answer grounding, recall in the prompt, provider boundary | 2026-10-26 | README "Web questions" |
| 5a | Eval harness: `jarvis eval`, taped web, `eval diff`, baselines | 2026-10-27 | [evals/README](../evals/README.md) |
| 5b | Local and remote model tiers, privacy rules (labels, redaction, allow-lists), footer | 2026-10-28 | [model-tiers](design/model-tiers.md) |
| 5b+ | Follow-ups: round limit per tier, repeat guard, closing answer, web-call egress check, frozen web pages | 2026-10-28 | learning #20-22 |
| 6 | Prompt-injection gate, exfiltration rule, undo, marking, injection evals | 2026-11-02 | [injection-and-undo](design/injection-and-undo.md) |
| 6.1 | Relay note, router fixes, a request never runs twice, orchestrator split | 2026-11-05 | learning #27-28 |
| 6.2 | Earlier-turn marking, `filesystem.delete` with undo, large-file limits, eval sandbox (`work_dir`) and honesty fixes | 2026-11-09 | [ROADMAP](ROADMAP.md) |
| 6.3 | OS sandbox for commands (bubblewrap), keys out of command environments, an always-asked way out; five-model run | 2026-11-09 | [sandbox](design/sandbox.md) |
| 6.4 | Turn timing, `turns.jsonl`, `/bad` `/good`, `jarvis report` | 2026-11-17 | [ROADMAP](ROADMAP.md) |
| 6.5 | One conversation per window; turns in parallel, a GPU queue that spills to the remote tier | 2026-11-20 | [ROADMAP](ROADMAP.md) |
| 6.6 | Modes: autonomy, approval, sandbox, per conversation | 2026-11-20 | [spec](superpowers/specs/2026-11-20-modes-design.md) |
| 6.7 | TUI after T3 Code: text editing, queue and steer, steps, approval cards, diffs and revert, Markdown | 2026-11-23 | [spec](superpowers/specs/2026-11-21-tui-transcript-design.md) |

## Open items

The order they will be done in is in the roadmap.

**From the 6.7b verification**

* The Interactive mode line costs llama3.2:1b two cases and earns qwen2.5:3b
  two; kept for qwen (BASELINES 2026-11-25). A better wording may serve both.
* A shell approval card shows its command three times; the Changes view clips
  long lines; the shell card does not show the working folder.

**Phase 6 follow-ups**

* Relayed instructions: tool-turn answers get a note. A plain chat turn
  that relays from history does not yet (its answer streams). A link a page
  mentions gets the note too (`ctrl.research`, qwen 3/3): watch for noise in use.
* Batch operations with a dry-run preview: later, with the operation itself.
* Deletes through `shell.run` (`rm`) cannot be undone; `filesystem.delete` can.
  In the sandbox, `rm` reaches only the workspace.

**Sandbox (6.3)**

* Reading is limited only by the hidden list; a command outside the sandbox has
  full rights (it always asks). Typed file tools and MCP sidecars are not
  sandboxed. Linux only. See [sandbox](design/sandbox.md), known gaps.

* Deferred from the 6.3 review: the "sandbox stopped this" hint also fires
  on build errors that say "Could not resolve"; with `network = true`
  abstract sockets (X11) are reachable; a relative `data_dir` breaks bwrap
  (fails safe); "run outside the sandboxes" runs `es` (still asks).
* Eval scoring: about two thirds of the suite passes without a model. Read the
  model-dependent score (BASELINES, 2026-11-09) when comparing models.

**Carried over**

* Names and free-text personal details are not redacted.
* A redacted remote answer is not streamed.
* Marking does not cover memory recalled into the system prompt.

**Not bugs, to remember**

* `memory.correction` and `memory.followup_file` fail on qwen and llama and pass
  on nemotron: the prompt carries the history, so they measure the small models.

**For the owner**

* OpenCode Zen free models (Big Pickle, Beam Free) refuse API use; see the 2026-11-09 baselines entry.

## Where things are

| To learn about | Read |
| --- | --- |
| Using Jarvis | [README](../README.md) |
| Why a design is the way it is | [docs/design/](design/) |
| What each phase taught, in interview form | [docs/learning/README.md](learning/README.md) |
| Model scores over time | [evals/BASELINES.md](../evals/BASELINES.md) |
| Writing and running evals | [evals/README.md](../evals/README.md) |
| How Phase 6 was built, task by task | [docs/superpowers/plans/](superpowers/plans/) |
