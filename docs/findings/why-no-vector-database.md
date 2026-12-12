# Why Jarvis has no vector database

*Drafted with Claude from this project's benchmark and eval results; reviewed
and verified by Shrey Saini.*

## Summary

Recall by meaning (Phase 8a) stores one embedding per message in the same
SQLite database as the messages, and answers a question by comparing it with
every stored vector. No index, no extension, no separate service.

That is fast enough by a wide margin. On a 2016 dual-core laptop CPU, comparing
a query against **1,000 vectors takes 1.4 ms**; Jarvis's memory holds about 760
messages. Brute force stays under a 50 ms budget until about **44,000
vectors**, roughly fifty times today's size. An index would buy nothing now
and cost a dependency, a second store to keep consistent, and approximate
results.

## The measurement

`cargo run --release -p jarvis-core --example nearest_bench -- --max 1000000`:
synthetic 768-dimensional vectors (nomic-embed-text's size) from a fixed seed,
50 queries per size, the top 20 kept (the number of candidates recall takes
before fusing).

| Vectors | Median per query | p95 per query | Memory for the vectors |
| --- | --- | --- | --- |
| 1,000 | 1.37 ms | 2.20 ms | 3 MB |
| 10,000 | 14.0 ms | 67.6 ms | 29 MB |
| 100,000 | 114 ms | 172 ms | 293 MB |
| 500,000 | 574 ms | 588 ms | 1.5 GB |
| 1,000,000 | 1,141 ms | 1,181 ms | 2.9 GB |

Time grows linearly, about 1.1 µs per vector, so a median query passes 50 ms
at about 44,000 vectors. The p95 at 10,000 (67.6 ms) is noise from a busy
machine: the median, 14 ms, is the steady cost.

The benchmark measures the comparison only. Each recall also reads the vectors
from SQLite: at today's size that is about 2 MB and a few milliseconds.

## Where the line is, and what would change there

At today's rate (about 760 messages in six weeks of use), 44,000 messages is
years away. If memory ever grows past roughly 20,000 messages (half the
budget, to leave room for the read and the rest of the turn), the first step
is not a database. It is to keep the vectors in memory, so recall stops
re-reading them, and to store them as f16, halving the memory. After that, an
approximate-nearest-neighbour index (HNSW, as in sqlite-vec, usearch or a
vector database) turns the linear scan into a near-constant one, at three
costs:

* **Recall loss.** An approximate index can miss the true nearest neighbour.
  The retrieval eval would have to be re-run against it.
* **Build and update time.** Every stored message updates the index, and a
  model change rebuilds it.
* **A second store.** Messages and vectors would no longer commit together in
  one SQLite transaction, so they could disagree after a crash.

Until the benchmark says otherwise, one database and a loop are the right size
for this problem.

## Reproducing

The benchmark is `core/examples/nearest_bench.rs`; the function it times is
`embed::nearest`, the one recall uses. The retrieval eval that chose the
relevance floor is in `evals/BASELINES.md` (2026-12-08).
