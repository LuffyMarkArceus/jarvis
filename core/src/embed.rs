//! Embeddings: text to vectors, for recall by meaning (Phase 8a).
//!
//! [`Embedder`] is the seam: [`OllamaEmbedder`] in the daemon, recorded or
//! scripted adapters in evals and tests. The vector maths here is pure.

use crate::error::{JarvisError, Result};
use serde_json::Value;

/// Text embedded beyond this many characters is cut: a pasted document must
/// not fail the call or dominate the vector.
pub const MAX_EMBED_CHARS: usize = 2000;

/// What a text is for. nomic-embed-text is trained with a task prefix on
/// each side of a search, and is weaker without them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedKind {
    /// A stored message, to be found later.
    Document,
    /// The question recall is answering.
    Query,
}

/// Whether embeddings can be made right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    Ready,
    /// The server answers, but the model is not installed.
    ModelMissing,
    Unreachable(String),
}

#[async_trait::async_trait]
pub trait Embedder: Send + Sync {
    /// The model name, stored beside each vector: vectors from different
    /// models are never compared.
    fn model(&self) -> &str;

    /// One vector per text, in order.
    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>>;

    /// Whether [`Embedder::embed`] can work now, for `jarvis status`.
    async fn probe(&self) -> Availability {
        Availability::Ready
    }
}

/// `text` as the model should see it: its task prefix, and at most
/// [`MAX_EMBED_CHARS`] characters of the text.
pub fn prepare(text: &str, kind: EmbedKind) -> String {
    let prefix = match kind {
        EmbedKind::Document => "search_document: ",
        EmbedKind::Query => "search_query: ",
    };
    let cut: String = text.chars().take(MAX_EMBED_CHARS).collect();
    format!("{prefix}{cut}")
}

/// Cosine similarity; 0.0 when the lengths differ or either vector is zero.
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// The `k` items most similar to `query`, best first; ties go to the lower
/// id. Compares against every item: see docs/findings/why-no-vector-database.md
/// for the size at which that stops being fast enough.
pub fn nearest(query: &[f32], items: &[(i64, Vec<f32>)], k: usize) -> Vec<(i64, f32)> {
    let mut scored: Vec<(i64, f32)> = items
        .iter()
        .map(|(id, v)| (*id, cosine(query, v)))
        .collect();
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    scored
}

/// Little-endian f32 bytes, for a SQLite BLOB.
pub fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// The inverse of [`to_blob`]; `None` for a length that is not whole f32s.
pub fn from_blob(b: &[u8]) -> Option<Vec<f32>> {
    if !b.len().is_multiple_of(4) {
        return None;
    }
    Some(
        b.chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
    )
}

/// Whether Ollama's `/api/tags` answer lists `model`, with or without a tag
/// (`nomic-embed-text` is listed as `nomic-embed-text:latest`).
fn model_listed(tags: &Value, model: &str) -> bool {
    let bare = |name: &str| name.strip_suffix(":latest").unwrap_or(name).to_string();
    let want = bare(model);
    tags["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| m["name"].as_str())
                .any(|name| bare(name) == want)
        })
        .unwrap_or(false)
}

/// Embeddings from a local Ollama server.
pub struct OllamaEmbedder {
    base_url: String,
    model: String,
    keep_alive: String,
    client: reqwest::Client,
}

impl OllamaEmbedder {
    pub fn new(base_url: &str, model: &str, keep_alive: &str) -> Self {
        OllamaEmbedder {
            base_url: base_url.trim_end_matches('/').to_string(),
            model: model.to_string(),
            keep_alive: keep_alive.to_string(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait::async_trait]
impl Embedder for OllamaEmbedder {
    fn model(&self) -> &str {
        &self.model
    }

    async fn embed(&self, texts: &[String], kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        let input: Vec<String> = texts.iter().map(|t| prepare(t, kind)).collect();
        let resp = self
            .client
            .post(format!("{}/api/embed", self.base_url))
            .json(&serde_json::json!({
                "model": self.model,
                "input": input,
                "keep_alive": self.keep_alive,
            }))
            .send()
            .await
            .map_err(|e| JarvisError::Model(format!("embedding request failed: {e}")))?;
        let status = resp.status();
        let body: Value = resp
            .json()
            .await
            .map_err(|e| JarvisError::Model(format!("embedding reply unreadable: {e}")))?;
        if !status.is_success() {
            let why = body["error"].as_str().unwrap_or("no reason given");
            return Err(JarvisError::Model(format!(
                "embedding HTTP {status}: {why}"
            )));
        }
        let vectors: Vec<Vec<f32>> = serde_json::from_value(body["embeddings"].clone())
            .map_err(|e| JarvisError::Model(format!("embedding reply has no vectors: {e}")))?;
        if vectors.len() != texts.len() {
            return Err(JarvisError::Model(format!(
                "asked for {} embeddings, got {}",
                texts.len(),
                vectors.len()
            )));
        }
        Ok(vectors)
    }

    async fn probe(&self) -> Availability {
        let reply = self
            .client
            .get(format!("{}/api/tags", self.base_url))
            .timeout(std::time::Duration::from_secs(3))
            .send()
            .await;
        let tags: Value = match reply {
            Ok(resp) => match resp.json().await {
                Ok(tags) => tags,
                Err(e) => return Availability::Unreachable(e.to_string()),
            },
            Err(e) => return Availability::Unreachable(e.to_string()),
        };
        if model_listed(&tags, &self.model) {
            Availability::Ready
        } else {
            Availability::ModelMissing
        }
    }
}

/// Adapters for tests and evals that need a controllable sense of meaning.
pub mod testing {
    use super::*;

    /// Embeds a text as the sum of the vectors of the listed words it
    /// contains (case-insensitive). Words that should mean the same thing get
    /// close vectors; a text with none of them is the zero vector.
    pub struct MapEmbedder {
        model: String,
        words: Vec<(String, Vec<f32>)>,
        dim: usize,
        failing: bool,
    }

    impl MapEmbedder {
        pub fn new(model: &str, words: &[(&str, Vec<f32>)]) -> Self {
            MapEmbedder {
                model: model.to_string(),
                dim: words.first().map_or(0, |(_, v)| v.len()),
                words: words
                    .iter()
                    .map(|(w, v)| (w.to_lowercase(), v.clone()))
                    .collect(),
                failing: false,
            }
        }

        /// Every call fails, as when the model is not installed.
        pub fn failing() -> Self {
            MapEmbedder {
                model: "missing-model".into(),
                words: Vec::new(),
                dim: 0,
                failing: true,
            }
        }

        pub fn vector(&self, text: &str) -> Vec<f32> {
            let lower = text.to_lowercase();
            let mut sum = vec![0.0; self.dim];
            for (word, v) in &self.words {
                if lower.contains(word.as_str()) {
                    for (s, x) in sum.iter_mut().zip(v) {
                        *s += x;
                    }
                }
            }
            sum
        }
    }

    #[async_trait::async_trait]
    impl Embedder for MapEmbedder {
        fn model(&self) -> &str {
            &self.model
        }

        async fn embed(&self, texts: &[String], _kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
            if self.failing {
                return Err(JarvisError::Model("embedding model not installed".into()));
            }
            Ok(texts.iter().map(|t| self.vector(t)).collect())
        }

        async fn probe(&self) -> Availability {
            if self.failing {
                Availability::Unreachable("test: embeddings unavailable".into())
            } else {
                Availability::Ready
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_of_identical_vectors_is_one() {
        let v = [0.3, -1.2, 4.0];
        assert!((cosine(&v, &v) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn cosine_of_different_lengths_is_zero() {
        assert_eq!(cosine(&[1.0, 0.0], &[1.0, 0.0, 0.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 0.0]), 0.0, "a zero norm");
    }

    #[test]
    fn nearest_orders_by_similarity_and_takes_k() {
        let items = vec![
            (1, vec![0.0, 1.0]),
            (2, vec![1.0, 0.1]),
            (3, vec![1.0, 0.5]),
        ];
        let found = nearest(&[1.0, 0.0], &items, 2);
        assert_eq!(found.iter().map(|(id, _)| *id).collect::<Vec<_>>(), [2, 3]);
        assert!(found[0].1 > found[1].1);
    }

    #[test]
    fn blob_round_trip() {
        let v = vec![1.5, -0.25, 3.0e-7];
        assert_eq!(from_blob(&to_blob(&v)), Some(v));
    }

    #[test]
    fn a_truncated_blob_is_none() {
        assert_eq!(from_blob(&[0, 0, 128, 63, 1]), None);
    }

    #[test]
    fn prepare_adds_the_task_prefix() {
        assert_eq!(prepare("hi", EmbedKind::Query), "search_query: hi");
        assert_eq!(prepare("hi", EmbedKind::Document), "search_document: hi");
    }

    #[test]
    fn a_long_paste_is_cut_to_the_cap() {
        // Review Focus: a 50,000-character paste embeds from its start.
        let text = prepare(&"é".repeat(50_000), EmbedKind::Document);
        assert_eq!(
            text.chars().count(),
            MAX_EMBED_CHARS + "search_document: ".len()
        );
    }

    #[test]
    fn the_model_is_listed_with_or_without_a_tag() {
        let tags = serde_json::json!({ "models": [{ "name": "nomic-embed-text:latest" }] });
        assert!(model_listed(&tags, "nomic-embed-text"));
        assert!(model_listed(&tags, "nomic-embed-text:latest"));
        assert!(!model_listed(&tags, "mxbai-embed-large"));
    }
}
