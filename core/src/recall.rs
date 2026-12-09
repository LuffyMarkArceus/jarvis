//! Recall by meaning and by keyword (Phase 8a): keeping stored messages
//! embedded, and ranking them for a question.

use crate::embed::{cosine, nearest, EmbedKind, Embedder};
use crate::error::Result;
use crate::memory::{recall_terms, MemoryManager, RecallResult};
use std::collections::HashMap;

/// Reciprocal rank fusion's constant: the usual 60, so a first place in one
/// list does not outweigh good places in both.
pub const RRF_K: f32 = 60.0;

/// Candidates taken from each ranking before fusion.
pub const CANDIDATES: usize = 20;

/// Reciprocal rank fusion of the keyword ranking and the meaning ranking,
/// best first. Ties keep the order of first appearance, keyword list first.
pub fn fuse(keyword: &[i64], meaning: &[(i64, f32)]) -> Vec<i64> {
    let mut score: HashMap<i64, f32> = HashMap::new();
    let mut order: Vec<i64> = Vec::new();
    let lists = [
        keyword.to_vec(),
        meaning.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
    ];
    for list in &lists {
        for (rank, id) in list.iter().enumerate() {
            if !score.contains_key(id) {
                order.push(*id);
            }
            *score.entry(*id).or_insert(0.0) += 1.0 / (RRF_K + rank as f32 + 1.0);
        }
    }
    // A stable sort, so equal scores keep their first-appearance order.
    order.sort_by(|a, b| score[b].total_cmp(&score[a]));
    order
}

/// A term that names one thing exactly ("ICE-9", "1.54", "rust-analyzer"):
/// it has a digit, or a `-`, `_` or `.` inside it. Embeddings are weakest at
/// exactly these, so a keyword match on one is kept whatever its meaning score.
pub fn is_identifier(term: &str) -> bool {
    let inner = term
        .char_indices()
        .any(|(i, c)| matches!(c, '-' | '_' | '.') && i > 0 && i + c.len_utf8() < term.len());
    term.chars().any(|c| c.is_ascii_digit()) || inner
}

/// The lower-cased words of `text`, split as [`recall_terms`] splits a
/// query: on anything but letters, digits, `-` and `_`.
fn words_of(text: &str) -> std::collections::HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .map(|w| {
            w.trim_matches(|c: char| c == '-' || c == '_')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// The messages from other conversations most relevant to `query`, at most
/// `limit`.
///
/// Without `query_vec` this is keyword recall as it always was. With it:
/// the keyword and meaning rankings are fused, then anything whose meaning
/// score is below `floor` is dropped, unless it matched on an identifier.
pub fn hybrid_recall(
    memory: &MemoryManager,
    query: &str,
    query_vec: Option<&[f32]>,
    model: &str,
    limit: usize,
    exclude_session: Option<&str>,
    floor: f32,
) -> Result<Vec<RecallResult>> {
    let Some(query_vec) = query_vec else {
        return memory.recall_in(query, limit, exclude_session);
    };
    let keyword = memory.recall_in(query, CANDIDATES, exclude_session)?;
    let stored = memory.embeddings_except(model, exclude_session)?;
    let meaning = nearest(query_vec, &stored, CANDIDATES);
    let keyword_ids: Vec<i64> = keyword.iter().map(|r| r.message_id).collect();
    let vectors: HashMap<i64, &Vec<f32>> = stored.iter().map(|(id, v)| (*id, v)).collect();
    // Each keyword hit's words, split the way query terms are, so an
    // identifier matches a whole word: "10" is not in "2010".
    let words: HashMap<i64, std::collections::HashSet<String>> = keyword
        .iter()
        .map(|r| (r.message_id, words_of(&r.content)))
        .collect();
    let identifiers: Vec<String> = recall_terms(query)
        .into_iter()
        .filter(|t| is_identifier(t))
        .map(|t| t.to_lowercase())
        .collect();
    let kept: Vec<i64> = fuse(&keyword_ids, &meaning)
        .into_iter()
        .filter(|id| {
            let similarity = vectors.get(id).map_or(0.0, |v| cosine(query_vec, v));
            similarity >= floor
                || words
                    .get(id)
                    .is_some_and(|w| identifiers.iter().any(|t| w.contains(t)))
        })
        .collect();
    let results = memory.recall_results_by_ids(&kept)?;
    Ok(memory.curate(results, limit, exclude_session))
}

/// Embed up to `batch` messages at a time until none is missing an
/// embedding for `embedder`'s model; how many were embedded.
///
/// The memory lock is never held across the embedding call: a turn's recall
/// must not wait behind a slow model.
pub async fn embed_pending(
    memory: &MemoryManager,
    embedder: &dyn Embedder,
    batch: usize,
) -> Result<usize> {
    let mut done = 0;
    loop {
        let n = embed_batch(memory, embedder, batch).await?;
        if n == 0 {
            return Ok(done);
        }
        done += n;
    }
}

/// Embed one batch of at most `batch` messages; how many. The daemon's
/// worker calls this with a pause between batches, so a backfill of the
/// whole history does not hold the GPU in one go.
pub async fn embed_batch(
    memory: &MemoryManager,
    embedder: &dyn Embedder,
    batch: usize,
) -> Result<usize> {
    let model = embedder.model().to_string();
    let pending = memory.pending_embeddings(&model, batch.max(1))?;
    if pending.is_empty() {
        return Ok(0);
    }
    let texts: Vec<String> = pending.iter().map(|(_, text)| text.clone()).collect();
    let vectors = embedder.embed(&texts, EmbedKind::Document).await?;
    for ((id, _), vector) in pending.iter().zip(&vectors) {
        memory.store_embedding(*id, &model, vector)?;
    }
    Ok(pending.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::embed::testing::MapEmbedder;

    const FLOOR: f32 = 0.5;

    fn memory() -> (MemoryManager, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("jarvis-recall-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = Config::default();
        config.general.data_dir = dir.clone();
        config.memory.db_path = dir.join("memory.db");
        (MemoryManager::new(config).unwrap(), dir)
    }

    /// Dimensions: cars, stocks, rust, crashes.
    fn embedder() -> MapEmbedder {
        MapEmbedder::new(
            "test-model",
            &[
                ("car", vec![1.0, 0.0, 0.0, 0.0]),
                ("drive", vec![1.0, 0.0, 0.0, 0.0]),
                ("corolla", vec![1.0, 0.0, 0.0, 0.0]),
                ("stock", vec![0.0, 1.0, 0.0, 0.0]),
                ("google", vec![0.0, 1.0, 0.0, 0.0]),
                ("rust", vec![0.0, 0.0, 5.0, 0.0]),
                ("crash", vec![0.0, 0.0, 0.0, 1.0]),
            ],
        )
    }

    /// Store `texts` in a conversation of their own and embed them.
    async fn seeded(memory: &MemoryManager, e: &MapEmbedder, texts: &[&str]) -> Vec<i64> {
        memory.create_session("old").unwrap();
        let ids = texts
            .iter()
            .map(|t| memory.add_message("old", "assistant", t).unwrap())
            .collect();
        embed_pending(memory, e, 16).await.unwrap();
        ids
    }

    fn ids(results: &[crate::memory::RecallResult]) -> Vec<i64> {
        results.iter().map(|r| r.message_id).collect()
    }

    #[test]
    fn a_message_in_both_lists_outranks_one_in_either() {
        assert_eq!(fuse(&[1, 2], &[(2, 0.9), (3, 0.8)])[0], 2);
    }

    #[test]
    fn is_identifier_cases() {
        for yes in ["ICE-9", "1.54", "rust-analyzer", "v2"] {
            assert!(is_identifier(yes), "{yes}");
        }
        for no in ["stock", "google", "-dash"] {
            assert!(!is_identifier(no), "{no}");
        }
    }

    #[tokio::test]
    async fn the_floor_drops_a_keyword_hit_that_means_something_else() {
        // Real use, 2026-11-26: "stock" alone recalled this, and the model
        // answered a stock question with a Rust version.
        let (memory, dir) = memory();
        let e = embedder();
        seeded(
            &memory,
            &e,
            &["Rust 1.54 is the stable version; see the Stock_exchange page"],
        )
        .await;
        let query = "and how about the Google stock?";
        assert!(
            !memory.recall_in(query, 3, None).unwrap().is_empty(),
            "keyword recall still finds it: the floor is what drops it"
        );
        let found = hybrid_recall(
            &memory,
            query,
            Some(&e.vector(query)),
            "test-model",
            3,
            None,
            FLOOR,
        )
        .unwrap();
        assert!(found.is_empty(), "{:?}", found);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_identifier_match_survives_the_floor() {
        let (memory, dir) = memory();
        let e = embedder();
        let ids_ = seeded(&memory, &e, &["the ICE-9 fault came back after the update"]).await;
        let query = "what was ICE-9 about";
        let found = hybrid_recall(
            &memory,
            query,
            Some(&e.vector(query)),
            "test-model",
            3,
            None,
            FLOOR,
        )
        .unwrap();
        assert_eq!(ids(&found), ids_);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_identifier_must_match_a_whole_word() {
        // Final review, Important: "10" inside "2010" let a keyword hit on
        // "stock" skip the floor.
        let (memory, dir) = memory();
        let e = embedder();
        seeded(
            &memory,
            &e,
            &["Rust 1.54 shipped in 2010; see the Stock_exchange page"],
        )
        .await;
        let query = "Google stock at 10 today?";
        let found = hybrid_recall(
            &memory,
            query,
            Some(&e.vector(query)),
            "test-model",
            3,
            None,
            FLOOR,
        )
        .unwrap();
        assert!(found.is_empty(), "{:?}", found);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn meaning_finds_what_keywords_miss() {
        let (memory, dir) = memory();
        let e = embedder();
        let ids_ = seeded(
            &memory,
            &e,
            &["I bought a Corolla last year", "the build is green"],
        )
        .await;
        let query = "what car do I drive?";
        assert!(
            memory.recall_in(query, 3, None).unwrap().is_empty(),
            "no shared keyword"
        );
        let found = hybrid_recall(
            &memory,
            query,
            Some(&e.vector(query)),
            "test-model",
            3,
            None,
            FLOOR,
        )
        .unwrap();
        assert_eq!(ids(&found), vec![ids_[0]]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn without_a_query_vector_recall_is_unchanged() {
        let (memory, dir) = memory();
        let e = embedder();
        seeded(
            &memory,
            &e,
            &[
                "the deployment password lives in the vault",
                "my project lives in the repo",
                "tea is better than coffee",
            ],
        )
        .await;
        for query in [
            "where does my project live",
            "deployment password",
            "coffee or tea",
        ] {
            assert_eq!(
                ids(&hybrid_recall(&memory, query, None, "test-model", 3, None, FLOOR).unwrap()),
                ids(&memory.recall_in(query, 3, None).unwrap()),
                "{query}"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_current_conversation_is_never_recalled_by_meaning() {
        let (memory, dir) = memory();
        let e = embedder();
        memory.create_session("now").unwrap();
        memory
            .add_message("now", "user", "my Corolla needs a service")
            .unwrap();
        embed_pending(&memory, &e, 16).await.unwrap();
        let query = "what car do I drive?";
        let found = hybrid_recall(
            &memory,
            query,
            Some(&e.vector(query)),
            "test-model",
            3,
            Some("now"),
            FLOOR,
        )
        .unwrap();
        assert!(found.is_empty(), "{:?}", found);
        let _ = std::fs::remove_dir_all(dir);
    }
}
