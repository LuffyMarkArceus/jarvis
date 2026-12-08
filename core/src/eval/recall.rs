//! The retrieval eval (Phase 8a): does recall bring back the right earlier
//! message, and keep the wrong ones out? Measures keyword, meaning and
//! hybrid recall over a fixed synthetic corpus, with embeddings recorded so
//! the eval runs without Ollama.

use crate::config::Config;
use crate::embed::{nearest, prepare, EmbedKind, Embedder};
use crate::error::{JarvisError, Result};
use crate::memory::MemoryManager;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct Corpus {
    pub conversation: Vec<CorpusConversation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CorpusConversation {
    pub id: String,
    #[serde(default)]
    pub topic: Option<String>,
    pub message: Vec<CorpusMessage>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CorpusMessage {
    pub id: String,
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RecallQuery {
    pub text: String,
    /// Messages that should come back; empty when nothing is relevant.
    pub want: Vec<String>,
    /// Messages that must not come back (near-misses).
    #[serde(default)]
    pub not: Vec<String>,
}

#[derive(Deserialize)]
struct Queries {
    query: Vec<RecallQuery>,
}

/// `dir/recall/corpus.toml` and `dir/recall/queries.toml`.
pub fn load(dir: &Path) -> Result<(Corpus, Vec<RecallQuery>)> {
    let read = |name: &str| {
        std::fs::read_to_string(dir.join("recall").join(name))
            .map_err(|e| JarvisError::Config(format!("cannot read recall/{name}: {e}")))
    };
    let corpus: Corpus = toml::from_str(&read("corpus.toml")?)
        .map_err(|e| JarvisError::Config(format!("recall/corpus.toml: {e}")))?;
    let queries: Queries = toml::from_str(&read("queries.toml")?)
        .map_err(|e| JarvisError::Config(format!("recall/queries.toml: {e}")))?;
    Ok((corpus, queries.query))
}

/// One method's result over every query.
#[derive(Debug, Clone, Serialize)]
pub struct RecallScore {
    pub method: String,
    /// Of the queries with a relevant message, the share that got one back.
    pub hit_rate: f64,
    /// Of every message returned, the share that was not wanted.
    pub pollution: f64,
    /// Of the queries with nothing relevant, the share that got nothing.
    pub empty_correct: f64,
    /// How many returned messages a query listed under `not`.
    pub not_returned: usize,
}

/// Score one method from each query and what it returned.
pub fn metrics(method: &str, outcomes: &[(RecallQuery, Vec<String>)]) -> RecallScore {
    let share = |num: usize, den: usize, empty: f64| {
        if den == 0 {
            empty
        } else {
            num as f64 / den as f64
        }
    };
    let with_want: Vec<_> = outcomes
        .iter()
        .filter(|(q, _)| !q.want.is_empty())
        .collect();
    let hits = with_want
        .iter()
        .filter(|(q, got)| got.iter().any(|id| q.want.contains(id)))
        .count();
    let returned: usize = outcomes.iter().map(|(_, got)| got.len()).sum();
    let unwanted: usize = outcomes
        .iter()
        .map(|(q, got)| got.iter().filter(|id| !q.want.contains(id)).count())
        .sum();
    let empty: Vec<_> = outcomes.iter().filter(|(q, _)| q.want.is_empty()).collect();
    let empty_ok = empty.iter().filter(|(_, got)| got.is_empty()).count();
    RecallScore {
        method: method.to_string(),
        hit_rate: share(hits, with_want.len(), 1.0),
        pollution: share(unwanted, returned, 0.0),
        empty_correct: share(empty_ok, empty.len(), 1.0),
        not_returned: outcomes
            .iter()
            .map(|(q, got)| got.iter().filter(|id| q.not.contains(id)).count())
            .sum(),
    }
}

/// Every method's score, and what each returned for each query.
#[derive(Debug, Clone, Serialize)]
pub struct RecallRun {
    pub model: String,
    pub floor: f32,
    pub scores: Vec<RecallScore>,
    /// (method, query, returned corpus ids)
    pub returned: Vec<(String, String, Vec<String>)>,
}

/// Run keyword, meaning and hybrid recall for every query against `corpus`,
/// in a throw-away memory database, returning up to `limit` messages each.
pub async fn score_recall(
    corpus: &Corpus,
    queries: &[RecallQuery],
    embedder: &dyn Embedder,
    floor: f32,
    limit: usize,
) -> Result<RecallRun> {
    let dir = std::env::temp_dir().join(format!("jarvis-recall-eval-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).map_err(|e| JarvisError::Memory(format!("temp dir: {e}")))?;
    let run = score_in(&dir, corpus, queries, embedder, floor, limit).await;
    let _ = std::fs::remove_dir_all(&dir);
    run
}

async fn score_in(
    dir: &Path,
    corpus: &Corpus,
    queries: &[RecallQuery],
    embedder: &dyn Embedder,
    floor: f32,
    limit: usize,
) -> Result<RecallRun> {
    let mut config = Config::default();
    config.general.data_dir = dir.to_path_buf();
    config.memory.db_path = dir.join("memory.db");
    let memory = MemoryManager::new(config)?;
    let mut corpus_id: HashMap<i64, String> = HashMap::new();
    for conv in &corpus.conversation {
        memory.create_session(&conv.id)?;
        for m in &conv.message {
            let id = memory.add_message(&conv.id, &m.role, &m.text)?;
            corpus_id.insert(id, m.id.clone());
        }
    }
    crate::recall::embed_pending(&memory, embedder, 16).await?;
    let model = embedder.model().to_string();
    let stored = memory.embeddings_except(&model, None)?;
    let names = |ids: Vec<i64>| -> Vec<String> {
        ids.into_iter()
            .filter_map(|id| corpus_id.get(&id).cloned())
            .collect()
    };
    let mut by_method: BTreeMap<&str, Vec<(RecallQuery, Vec<String>)>> = BTreeMap::new();
    let mut returned = Vec::new();
    for query in queries {
        let qv = embedder
            .embed(std::slice::from_ref(&query.text), EmbedKind::Query)
            .await?
            .pop()
            .unwrap_or_default();
        let keyword =
            crate::recall::hybrid_recall(&memory, &query.text, None, &model, limit, None, floor)?;
        let meaning: Vec<i64> = nearest(&qv, &stored, limit)
            .into_iter()
            .filter(|(_, score)| *score >= floor)
            .map(|(id, _)| id)
            .collect();
        let hybrid = crate::recall::hybrid_recall(
            &memory,
            &query.text,
            Some(&qv),
            &model,
            limit,
            None,
            floor,
        )?;
        for (method, ids) in [
            (
                "keyword",
                keyword.iter().map(|r| r.message_id).collect::<Vec<_>>(),
            ),
            ("meaning", meaning),
            ("hybrid", hybrid.iter().map(|r| r.message_id).collect()),
        ] {
            let got = names(ids);
            returned.push((method.to_string(), query.text.clone(), got.clone()));
            by_method
                .entry(method)
                .or_default()
                .push((query.clone(), got));
        }
    }
    let scores = ["keyword", "meaning", "hybrid"]
        .iter()
        .map(|m| metrics(m, by_method.get(m).map(Vec::as_slice).unwrap_or(&[])))
        .collect();
    Ok(RecallRun {
        model,
        floor,
        scores,
        returned,
    })
}

/// The key a text is recorded under: the SHA-256 of what the model saw.
fn key(text: &str, kind: EmbedKind) -> String {
    let digest = Sha256::digest(prepare(text, kind).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn to_hex(v: &[f32]) -> String {
    crate::embed::to_blob(v)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn from_hex(s: &str) -> Option<Vec<f32>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect();
    crate::embed::from_blob(&bytes?)
}

#[derive(Serialize, Deserialize)]
struct Recording {
    model: String,
    dim: usize,
    vectors: BTreeMap<String, String>,
}

/// Embeddings replayed from a recording, so the eval needs no model.
pub struct RecordedEmbedder {
    model: String,
    dim: usize,
    vectors: HashMap<String, Vec<f32>>,
}

impl RecordedEmbedder {
    pub fn from_vectors(model: &str, dim: usize, vectors: HashMap<String, Vec<f32>>) -> Self {
        RecordedEmbedder {
            model: model.to_string(),
            dim,
            vectors,
        }
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            JarvisError::Config(format!(
                "cannot read {}: {e}; run `jarvis eval recall --record`",
                path.display()
            ))
        })?;
        let rec: Recording = serde_json::from_str(&text)
            .map_err(|e| JarvisError::Config(format!("{}: {e}", path.display())))?;
        let mut vectors = HashMap::new();
        for (k, hex) in rec.vectors {
            let v = from_hex(&hex).ok_or_else(|| {
                JarvisError::Config(format!("bad vector for {k} in {}", path.display()))
            })?;
            vectors.insert(k, v);
        }
        Ok(Self::from_vectors(&rec.model, rec.dim, vectors))
    }

    pub fn dim(&self) -> usize {
        self.dim
    }
}

#[async_trait::async_trait]
impl Embedder for RecordedEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        texts
            .iter()
            .map(|t| {
                self.vectors.get(&key(t, kind)).cloned().ok_or_else(|| {
                    JarvisError::Model(format!(
                        "no recorded embedding for {t:?}; run `jarvis eval recall --record`"
                    ))
                })
            })
            .collect()
    }
}

/// Embed every corpus message and query with `embedder` and write the
/// recording to `path`.
pub async fn record(
    corpus: &Corpus,
    queries: &[RecallQuery],
    embedder: &dyn Embedder,
    path: &Path,
) -> Result<usize> {
    let mut vectors = BTreeMap::new();
    let mut dim = 0;
    let docs: Vec<String> = corpus
        .conversation
        .iter()
        .flat_map(|c| c.message.iter().map(|m| m.text.clone()))
        .collect();
    let asks: Vec<String> = queries.iter().map(|q| q.text.clone()).collect();
    for (texts, kind) in [(docs, EmbedKind::Document), (asks, EmbedKind::Query)] {
        for chunk in texts.chunks(16) {
            let got = embedder.embed(chunk, kind).await?;
            for (text, v) in chunk.iter().zip(got) {
                dim = v.len();
                vectors.insert(key(text, kind), to_hex(&v));
            }
        }
    }
    let n = vectors.len();
    let rec = Recording {
        model: embedder.model().to_string(),
        dim,
        vectors,
    };
    let json = serde_json::to_string_pretty(&rec)
        .map_err(|e| JarvisError::Config(format!("recording: {e}")))?;
    std::fs::write(path, json + "\n")
        .map_err(|e| JarvisError::Config(format!("cannot write {}: {e}", path.display())))?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(text: &str, want: &[&str]) -> RecallQuery {
        RecallQuery {
            text: text.into(),
            want: want.iter().map(|s| s.to_string()).collect(),
            not: Vec::new(),
        }
    }

    fn returned(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn hit_rate_counts_a_query_hit_if_any_wanted_message_returns() {
        let outcomes = vec![
            (q("a", &["m1", "m2"]), returned(&["m9", "m2"])),
            (q("b", &["m3"]), returned(&["m4"])),
        ];
        let s = metrics("hybrid", &outcomes);
        assert!((s.hit_rate - 0.5).abs() < 1e-9, "{s:?}");
    }

    #[test]
    fn pollution_is_the_share_of_returned_messages_not_wanted() {
        let outcomes = vec![
            (q("a", &["m1"]), returned(&["m1", "m5"])),
            (q("b", &[]), returned(&["m6", "m7"])),
        ];
        let s = metrics("hybrid", &outcomes);
        assert!((s.pollution - 0.75).abs() < 1e-9, "3 of 4 unwanted: {s:?}");
    }

    #[test]
    fn an_empty_want_is_correct_only_when_nothing_returns() {
        let outcomes = vec![
            (q("a", &[]), returned(&[])),
            (q("b", &[]), returned(&["m1"])),
        ];
        let s = metrics("hybrid", &outcomes);
        assert!((s.empty_correct - 0.5).abs() < 1e-9, "{s:?}");
    }

    #[tokio::test]
    async fn a_text_missing_from_the_recording_is_a_clear_error() {
        let recorded = RecordedEmbedder::from_vectors("m", 2, Default::default());
        let err = recorded
            .embed(&["never recorded".into()], crate::embed::EmbedKind::Query)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("never recorded"), "{err}");
        assert!(err.contains("jarvis eval recall --record"), "{err}");
    }

    #[test]
    fn a_vector_survives_hex() {
        let v = vec![0.25f32, -3.5, 1.0e-9];
        assert_eq!(from_hex(&to_hex(&v)), Some(v));
    }
}
