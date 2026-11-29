# Our evals passed and the product failed

*Drafted with Claude from this project's logs, turn records and git history;
reviewed and verified by Shrey Saini.*

## Summary

On 26 November 2026 Jarvis had 808 passing tests, CI on every push, and a
60-case eval suite that qwen2.5:3b passed at 93.3%. That evening I used it for
ordinary questions for the first time in a week. It answered none of them
correctly:

| I asked | Jarvis answered | Why |
| --- | --- | --- |
| What happened with Nvidia stock in the last 2 weeks? | Nothing: the question was never answered | A follow-up I typed mid-turn replaced it |
| Can you check AMD stock as well? | AMD processor trivia | Search was Wikipedia only: no prices, no news |
| How about the Google stock? | "The current stable version of Rust is 1.54." | An old conversation about Rust was pulled into the prompt |
| How about Tesla stock? | "The current stable version of Rust is 1.54." | The same, and the search found *Nikola* Tesla |
| What characters are in the Avengers film releasing 18 December 2026? | "not specified in the tool call response" | The whole message, greeting included, was sent as the search query |

Two days later, with fixes merged, the answers were just as bad, for a reason
no test could see: the daemon I was talking to was two days old and still ran
the old code. After a restart, answers took about two minutes each, because
the terminal UI, running as a debug build, kept a CPU core busy and the laptop's
GPU slowed down from the heat.

None of these were exotic. Every one lived somewhere the test suite was built
not to look: **state that builds up over time, the machine it runs on, the
lifecycle of a long-running process, the real web, the clock, and how a person
actually types.** The suite was hermetic by design, and hermetic was the
problem.

## What the evals controlled, and real use did not

Each eval attempt (`core/src/eval/mod.rs`, `run_case`) builds a fresh
orchestrator in the test process, with:

* a new, empty memory database, so no history from other conversations;
* recorded web pages ("tapes") instead of live search and fetch;
* a scripted owner who answers approval prompts;
* one conversation, with the setup turns the case names, then the graded turn;
* no daemon, no terminal UI and no socket in between;
* the code at the commit being tested, built fresh.

Those choices are right for what the suite is for: telling whether a change
made the model-facing behaviour better or worse, repeatably. They also mean
the suite was structurally blind to each of these.

## What real use found

**1. Recall from old conversations polluted new answers.** On every turn,
Jarvis searched the owner's past conversations by keyword and added up to three
matches to the prompt (`recall: 3 earlier message(s) added`, on every turn in
the daemon log). The word "stock" matched an answer from a week earlier that
mixed Rust versions and a stock exchange page, and the 1B model answered that
instead of the question. The eval suite tested that recall *finds* things. With
a fresh memory per attempt, it could never test that recall *stays out* of
things.
*Fixed:* web questions no longer recall from other conversations (PR #22).

**2. The model did not know what day it was.** "The last two weeks" and
"latest" were judged against the model's training data. When I replayed the
session, even the 550B model on the free API answered "as of late 2024". No eval case depended on today's date.
*Fixed:* the tool prompt states today's date. The eval suite then earned its
keep: with the date in the plain chat prompt too, qwen and llama both started
answering "what should you call me?" with their own name
(`memory.correction`, 3 of 3 to 0 of 3), so the date went into the tool prompt
only.

**3. A follow-up replaced the question.** I typed "can you check about AMD
stock as well?" while the Nvidia turn was running. It was sent as a steer into
the running turn, and the small model treated it as the new question. No eval
case sends a message mid-turn.
*Fixed:* a steer reaches the model marked as adding to the request, not
replacing it.

**4. "Web search" could not search the news.** The search backend was
Wikipedia plus DuckDuckGo's instant answers. Neither has stock prices or this
week's news. The eval cases used tapes recorded from those backends, so they
measured what the model did with Wikipedia results, never whether Wikipedia was
the right source.
*Fixed:* a local SearXNG instance, with Wikipedia as the fallback when it is
down.

**5. Every page fetch hit a 60-second limit.** The fetch tool downloaded each
1–2 MB Wikipedia page in full to keep its first 6,000 characters. In that
session, all three fetches ran exactly to the daemon's 60-second limit
(60,011 ms, 60,013 ms, 60,012 ms). The same fetches took under a second in
every replay afterwards, so the cause was most likely a slow network that
evening; I could not reproduce it. Taped pages never touch the network.
*Fixed:* a fetch reads at most 512 KB within 20 seconds and says so when it
gives up.

**6. The default model was the development model.** My config still named
llama3.2:1b, the model used to make development evals fast, as the default.
Every new window started on it. The eval harness picks its model on the command
line, so the default never mattered to a test.
*Fixed:* my config's default is now qwen2.5:3b.

**7. The running daemon was two days old.** After the fixes merged, I opened a
new terminal UI. `jarvis up` found a daemon already running and kept it, so I
was talking to code from before every fix. Tests always run the code they just
built; a user runs whatever process is still alive.
*Not yet fixed:* `jarvis up --restart` works, but nothing warns when the daemon
is older than the binary.

**8. The build was slow because it was a debug build.** My shell alias ran
`target/debug/jarvis-cli`, and `jarvis up` opens the terminal UI that sits next
to it. The debug UI redraws its whole transcript about eight times a second and
used 98% of a CPU core, even idle. On a laptop whose GPU shares the CPU's
cooling, that heat kept the GPU in a low power state with its memory at 800 MHz
instead of 2000 MHz: 4.1–4.8 tokens a second, against 6.7 on the same model
with the machine cool. The release build of the same UI draws a frame in about
7 ms.
*Not yet fixed:* the UI still redraws when nothing has changed.

## Why it happened

The tests and evals were not wrong. They answered the questions they were
asked: does the router pick the right tool, does the gate stop an injected
command, does a change make the model's answers better or worse. They were
never asked *does this help the person using it*, and nothing in the process
asked it either.

"A week of real use" went onto the roadmap on 4 November, before the next
phase. Nine milestones shipped after it: hardening, small fixes, the OS sandbox,
timing and turn logs, one conversation per window, turns in parallel, modes,
and two terminal UI milestones. Each was specified, planned, built test-first,
reviewed and verified. The week itself never happened. Short sessions on 10 and
18 November did find real bugs, and two milestones came from them, but they
were sessions, not use. By 28 November the project had 211 commits and 36
logged turns.

Engineering discipline made each milestone correct. It did not make the
sequence right. A test suite can tell you that the thing works; only use tells
you whether it is the right thing, and whether it works *where it lives*.

## What I would do differently

1. **Use it before the second milestone, not after the ninth.** A week of
   real use cost nothing to schedule and found more in two sessions than the
   evals had found in a month.
2. **Keep one eval track that is not hermetic.** A small set of cases run
   against the real daemon, the real config and live search, accepting that
   they are noisy. Their job is not to grade the model but to catch the gap
   between the lab and the machine.
3. **Turn real sessions into cases.** Every failure above can become an eval
   case: a polluted memory database, a mid-turn steer, a question about "this
   week". The suite's best cases already came from real use
   (`route.disk_space`, the media-playing cases in `routing.toml`).
4. **Check what is actually running.** The daemon should say which build it
   is and refuse, or warn, when the client is newer.
5. **Measure the user's wait, not just the model's score.** The turn log that
   made every diagnosis above possible (per-step timing, tool durations, the
   `/bad` button) existed only because an earlier milestone added it. It should
   have been there from the first day.

## What worked

The diagnosis took minutes, not days, because the system recorded what it did.
The turn log gave each turn's timing and calls; the audit log gave every tool
call's arguments and result; the daemon log showed recall adding messages on
every turn. Every claim in this document comes from those records:
`~/.local/share/jarvis/turns.jsonl`, `audit.db`, `jarvis.log`, and the
conversations in `memory.db` (sessions `1fbc67ad`, `48985ea2` and `34c618c4`).
They are kept locally and are not in this repository.
