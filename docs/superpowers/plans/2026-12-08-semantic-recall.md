# Phase 8a: Hybrid Recall Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Recall from other conversations by meaning as well as keywords, with a relevance floor that keeps unrelated messages out, measured by a retrieval eval and a benchmark; remote requests get no recall from other conversations.

**Architecture:** An `Embedder` seam (Ollama adapter plus test adapters) produces vectors stored per message in `memory.db`. A pure `recall` module fuses the existing FTS5 ranking with brute-force cosine similarity (reciprocal rank fusion), applies a floor with an exception for identifiers, and falls back to today's keyword recall whenever embeddings are unavailable. A daemon task embeds messages in the background.

**Tech Stack:** Rust (tokio, rusqlite bundled, reqwest, serde, async-trait), Ollama `/api/embed` with `nomic-embed-text`.

**Spec:** `docs/superpowers/specs/2026-11-30-semantic-memory-design.md` (section "8a: hybrid recall", plus "What reaches a remote model at all"). Phase 8b (facts) gets its own plan after this merges.

## Global Constraints

* **No personal details** in any file, commit message or PR: no locations, job or career plans, employer, visa. The local hook `.git/hooks/personal-check.sh` blocks a term list; never bypass it for real matches. Examples and fixtures use invented, neutral content.
* Commit with `git c` (repo alias, `TZ=UTC git commit`) so timestamps are UTC. End every commit message with `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>`.
* `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo test --workspace` green before every commit.
* Tests and CI never need Ollama. Live Ollama is used only in Task 6 (recording, choosing the floor) and Task 8 (live check).
* Experiments use a throw-away data directory, never the owner's live daemon or `memory.db`. The embedding model is pulled into `/mnt/storage/models/ollama` (`OLLAMA_MODELS`), never `~`.
* Embedding model: `[model] embedding_model`, default `nomic-embed-text`; task prefixes `search_document: ` (stored) and `search_query: ` (query).
* Fusion: reciprocal rank fusion with k = 60; 20 candidates from each side; `recall_limit` stays 3.
* Embedded text is capped at 2,000 characters.
* Without embeddings (model missing, Ollama down, `semantic = false`), recall is exactly today's keyword recall.
* Remote requests, including spilled ones, get no recall from other conversations.

## Review Focus

* **The embedding model was never pulled, or Ollama is down:** recall behaves exactly as today, and `jarvis status` says `semantic recall: off (nomic-embed-text not installed: ollama pull nomic-embed-text)`. Test in Task 5.
* **The owner changes `embedding_model`:** vectors from the old model are never compared with the new model's; messages are re-embedded. Test in Task 3.
* **A 50,000-character paste:** it is embedded from its first 2,000 characters without error. Test in Task 2.
* **A deleted conversation:** its embeddings go with it and it is never recalled. Test in Task 3.
* **Backfilling 700+ messages while the owner asks a question:** the turn is not blocked, because the memory lock is never held while waiting on an embedding call. Test in Task 3.

---

### Task 1: The 1.0 finish line and dead code

**Files:**
- Modify: `docs/ROADMAP.md`, `docs/STATUS.md`
- Modify: `core/src/model.rs` (remove `chat_with_system`, `list_models`), `core/src/memory.rs` (remove `get_db_path`, `get_message_count`)

**Interfaces:**
- Produces: nothing code-facing.

- [ ] **Step 1: Remove the four unused public functions.** Confirm each has no caller first: `grep -rnw --include="*.rs" <name> core cli tui common` shows only its definition.
- [ ] **Step 2: Rewrite the roadmap's plan section.** Jarvis 1.0 = Phase 8 (semantic memory and facts) + Phase 9 (voice). Add a "Not in 1.0" section: Phase 7 (proactive jobs: scheduled tasks are already available in the tools the owner uses), Phase 10 (TypeScript UI: the TUI is the client), Phase 11 (other machines and Android: a separate project if ever wanted). Remove "A week of real use (before Phase 7)", since its purpose is now served by the findings docs.
- [ ] **Step 3: Update STATUS.** "Last updated", the code line counts (about 21.6k lines of production Rust and 16.8k of tests, measured with comments and blank lines excluded), and the 1.0 finish line.
- [ ] **Step 4: Verify.** `cargo build --workspace && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`. Expected: green, no new warnings.
- [ ] **Step 5: Commit.** `git c -m "docs: the Jarvis 1.0 finish line; remove four unused functions"`

### Task 2: The embedding seam and vector maths

**Files:**
- Create: `core/src/embed.rs` (register in `core/src/lib.rs`)
- Test: unit tests in `core/src/embed.rs`

**Interfaces:**
- Produces:
  - `pub enum EmbedKind { Document, Query }`
  - `#[async_trait::async_trait] pub trait Embedder: Send + Sync { fn model(&self) -> &str; async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>>; }`
  - `pub enum Availability { Ready, ModelMissing, Unreachable(String) }`
  - `pub struct OllamaEmbedder` with `pub fn new(base_url: &str, model: &str, keep_alive: &str) -> Self` and `pub async fn probe(&self) -> Availability`
  - `pub const MAX_EMBED_CHARS: usize = 2000;`
  - `pub fn prepare(text: &str, kind: EmbedKind) -> String`: the prefix plus the text cut to `MAX_EMBED_CHARS` characters, on a char boundary
  - `pub fn cosine(a: &[f32], b: &[f32]) -> f32`: 0.0 when the lengths differ or a norm is zero
  - `pub fn nearest(query: &[f32], items: &[(i64, Vec<f32>)], k: usize) -> Vec<(i64, f32)>`: highest similarity first, ties broken by lower id
  - `pub fn to_blob(v: &[f32]) -> Vec<u8>` and `pub fn from_blob(b: &[u8]) -> Option<Vec<f32>>` (little-endian f32; `None` if the length is not a multiple of 4)
  - `pub mod testing { pub struct MapEmbedder }`: `MapEmbedder::new(model: &str, words: &[(&str, Vec<f32>)])` embeds a text as the sum of the vectors of the listed words it contains (case-insensitive), so tests get a controllable notion of meaning. `MapEmbedder::failing()` returns an error for every call. Compiled always (integration tests use it).

- [ ] **Step 1: Write failing tests.**
  - `cosine_of_identical_vectors_is_one`: within 1e-6.
  - `cosine_of_different_lengths_is_zero`.
  - `nearest_orders_by_similarity_and_takes_k`: with three items and k = 2, the two most similar in order.
  - `blob_round_trip`, `a_truncated_blob_is_none` (5 bytes).
  - `prepare_adds_the_task_prefix`: `prepare("hi", EmbedKind::Query) == "search_query: hi"`, and `Document` gives `"search_document: hi"`.
  - `a_long_paste_is_cut_to_the_cap`: `prepare(&"é".repeat(50_000), Document)` has `MAX_EMBED_CHARS + "search_document: ".len()` chars and is valid UTF-8 (Review Focus).
  - `the_model_is_listed_with_or_without_a_tag`: the pure helper `fn model_listed(tags: &serde_json::Value, model: &str) -> bool` is true for `{"models":[{"name":"nomic-embed-text:latest"}]}` and `"nomic-embed-text"`, and false for `"mxbai-embed-large"`.
- [ ] **Step 2: Run** `cargo test -p jarvis-core --lib embed::`. Expected: fails to compile (module missing).
- [ ] **Step 3: Implement** the module. `OllamaEmbedder::embed` posts `{"model", "input": [prepared texts], "keep_alive"}` to `{base_url}/api/embed` and reads `embeddings`; a non-success status or a missing field is `JarvisError::Model` with the server's message. `probe` calls `/api/tags`: unreachable gives `Unreachable(reason)`, not listed gives `ModelMissing`.
- [ ] **Step 4: Run** the tests. Expected: pass. Mutation check: make `cosine` return 1.0 for mismatched lengths; `cosine_of_different_lengths_is_zero` must fail. Revert.
- [ ] **Step 5: Commit.** `git c -m "embed: an embedding seam, the Ollama adapter and vector maths"`

### Task 3: Storing embeddings, and the background worker

**Files:**
- Modify: `core/src/memory.rs` (migration and storage functions)
- Create: `core/src/recall.rs` (register in `lib.rs`; this task adds `embed_pending`, Task 4 the ranking)
- Test: unit tests in `memory.rs`; `core/tests/semantic_recall.rs` (new)

**Interfaces:**
- Consumes: `Embedder`, `EmbedKind`, `to_blob`/`from_blob`, `MapEmbedder` (Task 2).
- Produces (on `MemoryManager`):
  - `pub fn store_embedding(&self, message_id: i64, model: &str, vector: &[f32]) -> Result<()>` (insert or replace)
  - `pub fn pending_embeddings(&self, model: &str, limit: usize) -> Result<Vec<(i64, String)>>`: user and assistant messages with non-blank content and no embedding for `model`, oldest first
  - `pub fn embeddings_except(&self, model: &str, exclude_session: Option<&str>) -> Result<Vec<(i64, Vec<f32>)>>`
  - `pub fn embedding_counts(&self, model: &str) -> Result<(usize, usize)>`: (embedded for `model`, all candidates)
  - `pub fn recall_results_by_ids(&self, ids: &[i64]) -> Result<Vec<RecallResult>>`, in the given order, `rank` 0.0
- Produces (in `recall.rs`): `pub async fn embed_pending(memory: &MemoryManager, embedder: &dyn Embedder, batch: usize) -> Result<usize>`, returning how many messages it embedded.

- [ ] **Step 1: Write failing tests.**
  - `the_embeddings_table_migrates_twice` (in the style of the existing migration tests).
  - `an_embedding_is_stored_and_read_back`.
  - `another_models_vectors_are_not_returned`: store under model "a"; `embeddings_except("b", None)` is empty, and `pending_embeddings("b", 10)` lists the message (Review Focus: model change).
  - `deleting_a_conversation_deletes_its_embeddings`: after the existing session delete, `embedding_counts` drops and `embeddings_except` does not contain the id (Review Focus).
  - `pending_skips_system_rows_and_blank_messages`.
  - In `core/tests/semantic_recall.rs`, `embed_pending_embeds_everything_once`: 25 messages, batch 10, the first call returns 25 and a second returns 0.
  - In the same file, `recall_is_not_blocked_while_an_embedding_is_in_flight`: a gated embedder (blocks until a `tokio::sync::Notify` fires) runs `embed_pending` in a spawned task; while it is blocked, `memory.recall_in("anything", 3, None)` completes within 1 s (Review Focus).
- [ ] **Step 2: Run** the tests. Expected: they fail (functions missing).
- [ ] **Step 3: Implement.**
  - Migration (additive, via the existing `migrate` helper): `CREATE TABLE IF NOT EXISTS message_embeddings (message_id INTEGER PRIMARY KEY, model TEXT NOT NULL, dim INTEGER NOT NULL, vector BLOB NOT NULL)`, plus `CREATE TRIGGER IF NOT EXISTS message_embeddings_on_delete AFTER DELETE ON messages BEGIN DELETE FROM message_embeddings WHERE message_id = old.id; END`. Use a trigger, not `ON DELETE CASCADE`: the connection does not enable foreign keys.
  - `embed_pending` takes `pending_embeddings` (lock released), awaits `embed` with `EmbedKind::Document`, then stores each vector. It never holds the connection lock across `.await`.
- [ ] **Step 4: Run** `cargo test -p jarvis-core`. Expected: pass. Mutation check: delete the trigger; the conversation-delete test must fail. Revert.
- [ ] **Step 5: Commit.** `git c -m "memory: store an embedding per message; embed in the background"`

### Task 4: Hybrid ranking with a relevance floor

**Files:**
- Modify: `core/src/recall.rs`; `core/src/memory.rs` (make `curate` `pub(crate)`); `core/src/config.rs` (`[memory]` keys)
- Test: unit tests in `recall.rs`

**Interfaces:**
- Consumes: Task 3's storage functions; `memory::recall_terms`; `embed::{cosine, nearest}`.
- Produces:
  - `pub const RRF_K: f32 = 60.0; pub const CANDIDATES: usize = 20;`
  - `pub fn fuse(keyword: &[i64], meaning: &[(i64, f32)]) -> Vec<i64>`: RRF over both lists, best first
  - `pub fn is_identifier(term: &str) -> bool`: true if the term contains a digit, or an inner `-`, `_` or `.`
  - `pub fn hybrid_recall(memory: &MemoryManager, query: &str, query_vec: Option<&[f32]>, model: &str, limit: usize, exclude_session: Option<&str>, floor: f32) -> Result<Vec<RecallResult>>`
  - Config: `[memory] semantic: bool` (default `true`) and `semantic_floor: f32` (default `0.5`, provisional; Task 6 sets the measured value).

- [ ] **Step 1: Write failing tests** (vectors written by hand or with `MapEmbedder`):
  - `a_message_in_both_lists_outranks_one_in_either`: `fuse(&[1, 2], &[(2, 0.9), (3, 0.8)])[0] == 2`.
  - `is_identifier_cases`: true for "ICE-9", "1.54", "rust-analyzer", "v2"; false for "stock", "google".
  - `the_floor_drops_a_keyword_hit_that_means_something_else`. This models 2026-11-26: the message "Rust 1.54 is the stable version; see the Stock_exchange page" with a vector far from the query "how about the Google stock?" is not returned at floor 0.5, although FTS matches "stock".
  - `an_identifier_match_survives_the_floor`: the query "what was ICE-9 about" returns a message containing "ICE-9" whose cosine is below the floor.
  - `meaning_finds_what_keywords_miss`: "what car do I drive?" returns "I bought a Corolla last year" with `MapEmbedder` mapping "car", "drive" and "corolla" to close vectors, although they share no keyword.
  - `without_a_query_vector_recall_is_unchanged`: for three queries over the same data, `hybrid_recall(.., None, ..)` equals `recall_in(query, limit, exclude)`, compared by message ids.
  - `the_current_conversation_is_never_recalled_by_meaning`.
- [ ] **Step 2: Run.** Expected: fail.
- [ ] **Step 3: Implement `hybrid_recall`.** With `query_vec == None`, return `recall_in(..)`. Otherwise:
  1. Keyword ids from `recall_in(query, CANDIDATES, exclude)`.
  2. `nearest` over `embeddings_except(model, exclude)`, top `CANDIDATES`.
  3. `fuse` the two.
  4. Keep an id when its cosine is at least `floor`, or when it is a keyword hit whose content contains (case-insensitive) a query term that `is_identifier`. A keyword hit with no stored vector counts as having cosine 0.0.
  5. `recall_results_by_ids`, then `curate(.., limit, exclude)`.
- [ ] **Step 4: Run.** Expected: pass. Mutation check: remove the floor; `the_floor_drops_...` must fail. Restore it, then remove the identifier exception; `an_identifier_match_...` must fail. Revert.
- [ ] **Step 5: Commit.** `git c -m "recall: fuse keyword and meaning rankings behind a relevance floor"`

### Task 5: Wiring: turns, remote requests, the daemon, status

**Files:**
- Modify: `core/src/orchestrator/mod.rs` (an `embedder` field, `with_embedder`, construction in `with_config`), `core/src/orchestrator/prompt.rs` (`with_recall`, `recall_block`), `core/src/orchestrator/turn.rs` (query vector before `with_recall`)
- Modify: `core/src/daemon.rs` (worker start and status), `core/src/ipc/server.rs` (`status` field), `cli/src/main.rs` (start the worker in `daemon run`; print the status line), `tui/src/app.rs` (the same line in `/status`)
- Modify: `core/tests/egress_labels.rs` (the test named below)
- Test: `core/tests/semantic_recall.rs`

**Interfaces:**
- Consumes: `hybrid_recall`, `embed_pending`, `OllamaEmbedder::probe`, `MapEmbedder`.
- Produces:
  - `Orchestrator::with_embedder(self, embedder: Option<Arc<dyn Embedder>>) -> Self`
  - `Orchestrator::embedder(&self) -> Option<Arc<dyn Embedder>>` and `Orchestrator::embed_signal(&self) -> Arc<tokio::sync::Notify>`, notified after an answer is stored
  - `with_recall(&self, rec, input, prompt, web: bool, query_vec: Option<&[f32]>) -> Recalled`
  - `Daemon::start_embedding(&self)`: spawns the worker. It runs `embed_pending` in batches of 16 at start-up and whenever a turn ends (a `tokio::sync::Notify` the orchestrator signals after storing an answer), sleeping 200 ms between batches.
  - `Daemon::semantic_status(&self) -> serde_json::Value`: `{"state": "on"|"off", "reason": string|null, "embedded": n, "total": m}`

- [ ] **Step 1: Change the existing test deliberately.** Rename `recalled_memory_the_policy_would_not_send_is_left_out_not_asked_about` to `a_remote_request_gets_no_recall_from_other_conversations`. Its last assertion becomes `!sent.contains("I love the capital of France")`, with the message "a remote request carried another conversation". This is the owner's 2026-11-30 decision.
- [ ] **Step 2: Write failing tests in `core/tests/semantic_recall.rs`.**
  - `a_local_turn_recalls_by_meaning`: memory holds "I bought a Corolla last year" in another conversation, already embedded with `MapEmbedder`. "what car do I drive?" on the local tier sends a request containing "Corolla".
  - `a_spilled_turn_carries_no_recall`, in the style of `core/tests/gpu_queue.rs`.
  - `without_the_embedding_model_recall_is_keyword_only`: with `MapEmbedder::failing()`, a turn's recall equals keyword recall, and `semantic_status()` is `off` with a reason (Review Focus).
  - `status_says_how_many_messages_are_embedded`.
- [ ] **Step 3: Run.** Expected: fail.
- [ ] **Step 4: Implement.**
  - **Construction:** in `with_config`, when `[memory] semantic` is true and the local tier's provider is Ollama, build an `OllamaEmbedder` from `[model] base_url`, `embedding_model` and `keep_alive`.
  - **Query vector:** in `turn.rs`, before each `with_recall`, embed the input with `EmbedKind::Query` only when `[memory] semantic` is on, the turn is not web, and its tier is local. On error, log it once per daemon run and pass `None`.
  - **Recall:** `with_recall` calls `hybrid_recall` with `config.memory.semantic_floor`. For a remote destination, `recall_block` returns no block, and so does the spill prompt. Remove the per-message egress filter for recall; it is now unreachable.
  - **Daemon:** `cli` `daemon run` calls `daemon.start_embedding()` after `warm_up_default()`.
  - **Status:** the IPC `status` result gains `"semantic_recall": daemon.semantic_status()`. `jarvis status` prints `Semantic recall: on (512 of 756 messages embedded)` or `Semantic recall: off (<reason>)`, and the TUI's `/status` shows the same line. The reason for `ModelMissing` is `nomic-embed-text not installed: ollama pull nomic-embed-text`, using the configured model name.
- [ ] **Step 5: Run** `cargo test --workspace`. Expected: pass. Mutation check: let a remote `recall_block` return the block; the renamed egress test must fail. Revert.
- [ ] **Step 6: Commit.** `git c -m "recall: by meaning on local turns, none on remote; embed in the daemon; status says so"`

### Task 6: The retrieval eval, and choosing the floor

**Files:**
- Create: `evals/recall/corpus.toml`, `evals/recall/queries.toml`, `evals/recall/embeddings.json` (recorded)
- Create: `core/src/eval/recall.rs` (register in `eval/mod.rs`); modify `cli/src/main.rs` (`EvalCommands::Recall { record: bool, sweep: bool, dir: PathBuf }`)
- Create: `core/tests/recall_eval.rs`
- Modify: `core/src/config.rs` (the measured `semantic_floor` default), `evals/BASELINES.md`

**Interfaces:**
- Consumes: `hybrid_recall`, `MemoryManager`, `Embedder`.
- Produces:
  - `pub struct RecordedEmbedder` with `pub fn load(path: &Path) -> Result<Self>`. It implements `Embedder` from the file, keyed by the SHA-256 of the prepared text. A missing text is an error naming it and saying "run `jarvis eval recall --record`".
  - `pub struct RecallScore { pub method: String, pub hit_rate: f64, pub pollution: f64, pub empty_correct: f64 }`
  - `pub fn score_recall(corpus: &Corpus, queries: &[RecallQuery], embedder: &dyn Embedder, floor: f32) -> Result<Vec<RecallScore>>`, which runs async inside. It covers the methods `keyword`, `meaning` and `hybrid`.
  - Files:
    - corpus: `[[conversation]] id = "c01"` with `[[conversation.message]] id = "c01m1" role = "user" text = "..."`;
    - queries: `[[query]] text = "..." want = ["c01m1"] not = ["c07m2"]`, where `want` may be empty;
    - embeddings: `{"model": "...", "dim": 768, "vectors": {"<sha256 hex>": "<hex of the f32 little-endian bytes>"}}` (hex, so no new dependency).

- [ ] **Step 1: Write the corpus and queries.**
  - The corpus has 150–250 synthetic messages in 30–50 conversations: everyday topics, invented facts (pets, a car, hobbies, a cooking failure), technical notes with identifiers ("ICE-9", "1.54", "rust-analyzer", "PR #42"), and near-misses. One near-miss reproduces the real failure: an answer giving a Rust version that also mentions a stock exchange page.
  - The queries number 30–50: paraphrases with no shared keyword, exact-identifier lookups, the real-failure query "and how about the Google stock?" with the Rust message in `not` and an empty `want`, and at least 5 more queries with no relevant message. Nothing from the owner's real data; no personal details.
- [ ] **Step 2: Write failing unit tests in `eval/recall.rs`.**
  - `hit_rate_counts_a_query_hit_if_any_wanted_message_returns`.
  - `pollution_is_the_share_of_returned_messages_not_wanted`.
  - `an_empty_want_is_correct_only_when_nothing_returns`.
  - `a_text_missing_from_the_recording_is_a_clear_error`.
- [ ] **Step 3: Implement** the scorer, `RecordedEmbedder`, and the CLI.
  - `jarvis eval recall` prints a table (method, hit rate, pollution, empty correct) and writes `evals/results/<timestamp>-recall-<model>-<sha>.jsonl`.
  - `--record` embeds every corpus and query text through `OllamaEmbedder` and writes `embeddings.json`.
  - `--sweep` prints hybrid's three metrics for floors 0.30 to 0.80 in steps of 0.05.
- [ ] **Step 4: Record and choose the floor (live).**
  - In a throw-away environment, run `ollama pull nomic-embed-text` (models under `/mnt/storage/models/ollama`), then `jarvis eval recall --record`, then `jarvis eval recall --sweep`.
  - Choose τ as the floor with the highest hit rate among those where hybrid's pollution is below keyword's and the real-failure query returns nothing. Set it as `semantic_floor`'s default.
  - If no floor meets the ship criterion (hybrid's hit rate ≥ keyword's, lower pollution, real-failure query empty), iterate for up to three working days using only the spec's levers: τ, the identifier rule, chunking long messages, the prefixes, and one alternative embedding model that fits beside qwen. If it still fails, set `semantic = false` by default and record why.
- [ ] **Step 5: Write `core/tests/recall_eval.rs`,** `hybrid_meets_the_ship_criterion_on_the_recorded_corpus`. It loads the recorded file and asserts hybrid's hit rate ≥ keyword's, hybrid's pollution < keyword's, and an empty result for "and how about the Google stock?", at the default floor. It runs in CI without Ollama.
- [ ] **Step 6: Run** `cargo test --workspace`. Expected: pass.
- [ ] **Step 7: Add a BASELINES entry** with the three methods' scores, the sweep's chosen τ and the reason.
- [ ] **Step 8: Commit.** `git c -m "evals: a retrieval eval for recall, recorded for CI; the measured floor"`

### Task 7: The benchmark, and why there is no vector database

**Files:**
- Create: `core/examples/nearest_bench.rs`
- Create: `docs/findings/why-no-vector-database.md`

**Interfaces:**
- Consumes: `embed::nearest`.

- [ ] **Step 1: Write the benchmark.** It uses synthetic random vectors of dimension 768 from a fixed seed (std only: a simple xorshift, no new dependency), at sizes 1,000, 10,000, 100,000 and 500,000, plus 1,000,000 with `--max 1000000`. For each size it runs 50 queries through `nearest(.., k = 20)`. It prints the median and p95 time per query, the memory for the vectors in MB, and the first size whose median exceeds 50 ms.
- [ ] **Step 2: Run it** on the owner's machine: `cargo run --release -p jarvis-core --example nearest_bench`. Expected: a table, plus one line naming the crossover size, or "no crossover up to N".
- [ ] **Step 3: Write the findings note.** It has the attribution line used by the other findings docs, and covers:
  - the measured table and the crossover;
  - today's size (756 messages) against the crossover;
  - what changes at that size: an approximate-nearest-neighbour index, and the trade-off it brings (recall loss, build time, another dependency);
  - why `memory.db` stays the single store until then.

  No personal details.
- [ ] **Step 4: Commit.** `git c -m "bench: brute-force nearest neighbours by size; why there is no vector database"`

### Task 8: Documentation, verification, review

**Files:**
- Modify: `README.md` (Memory section: semantic recall, `ollama pull nomic-embed-text`, the `[memory]` keys; Privacy section: remote requests get no recall from other conversations), `docs/STATUS.md`, `evals/BASELINES.md`

- [ ] **Step 1: Update the README and STATUS.** In particular, the Privacy section now says: "a remote model sees the conversation you are in, nothing from your other conversations".
- [ ] **Step 2: Run the full verification.** `cargo fmt --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace`, and both sidecar suites. Expected: green.
- [ ] **Step 3: Run qwen2.5:3b's full eval suite.** Ask the owner first that the GPU is free. Run it in a throw-away environment, then `jarvis eval diff` against the 2026-11-26 baseline at a9c0083. Expected: no case worse apart from known flaky ones; re-run any regressed case 3 more times before calling it real.
- [ ] **Step 4: Live check** in a throw-away data directory, with the embedding model installed:
  1. In one conversation, say "I bought a Corolla last year".
  2. In a new conversation, ask "what car do I drive?": the answer uses the Corolla, and `jarvis status` shows semantic recall on, with counts.
  3. Stop Ollama's embedding model (or rename the configured one): status says off, and recall still works by keyword.
  4. On the remote tier, the request sent carries nothing from the first conversation (check the turn log).
- [ ] **Step 5: Whole-branch review.** A fresh reviewer on the most capable model reviews the branch diff against the spec and this plan. Fix every finding test-first, or record it as deferred with a reason.
- [ ] **Step 6: Open the PR, link it, and merge after CI passes.** Then rebuild the release binaries.
