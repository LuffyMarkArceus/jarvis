//! Recall by meaning and by keyword (Phase 8a): keeping stored messages
//! embedded, and ranking them for a question.

use crate::embed::{EmbedKind, Embedder};
use crate::error::Result;
use crate::memory::MemoryManager;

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
    let model = embedder.model().to_string();
    let mut done = 0;
    loop {
        let pending = memory.pending_embeddings(&model, batch.max(1))?;
        if pending.is_empty() {
            return Ok(done);
        }
        let texts: Vec<String> = pending.iter().map(|(_, text)| text.clone()).collect();
        let vectors = embedder.embed(&texts, EmbedKind::Document).await?;
        for ((id, _), vector) in pending.iter().zip(&vectors) {
            memory.store_embedding(*id, &model, vector)?;
        }
        done += pending.len();
    }
}
