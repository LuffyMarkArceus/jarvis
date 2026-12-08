//! The retrieval eval's ship criterion, on the recorded corpus, at the
//! shipped floor. Runs without Ollama: embeddings come from the recording.

use jarvis_core::config::Config;
use jarvis_core::eval::recall::{load, score_recall, RecordedEmbedder};
use std::path::Path;

#[tokio::test]
async fn hybrid_meets_the_ship_criterion_on_the_recorded_corpus() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../evals");
    let (corpus, queries) = load(&dir).unwrap();
    let embedder = RecordedEmbedder::load(&dir.join("recall/embeddings.json")).unwrap();
    let defaults = Config::default();
    let run = score_recall(
        &corpus,
        &queries,
        &embedder,
        defaults.memory.semantic_floor,
        defaults.memory.recall_limit,
    )
    .await
    .unwrap();
    let score = |m: &str| run.scores.iter().find(|s| s.method == m).unwrap().clone();
    let (keyword, hybrid) = (score("keyword"), score("hybrid"));
    assert!(
        hybrid.hit_rate > keyword.hit_rate,
        "hybrid finds less: {hybrid:?} vs {keyword:?}"
    );
    assert!(
        hybrid.pollution < keyword.pollution,
        "hybrid lets more junk in: {hybrid:?} vs {keyword:?}"
    );
    // Real use, 2026-11-26: this question recalled a Rust answer. Nothing
    // its query lists as a near-miss may come back.
    let failure = queries
        .iter()
        .find(|q| q.text == "and how about the Google stock?")
        .unwrap();
    let (_, _, got) = run
        .returned
        .iter()
        .find(|(m, q, _)| m == "hybrid" && q == &failure.text)
        .unwrap();
    assert!(
        got.iter().all(|id| !failure.not.contains(id)),
        "a listed near-miss came back: {got:?}"
    );
}
