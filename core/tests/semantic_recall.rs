//! Recall by meaning (Phase 8a): embedding stored messages and finding them.

use jarvis_core::config::Config;
use jarvis_core::embed::testing::MapEmbedder;
use jarvis_core::embed::{EmbedKind, Embedder};
use jarvis_core::error::Result;
use jarvis_core::memory::MemoryManager;
use std::path::PathBuf;
use std::sync::Arc;

fn memory() -> (MemoryManager, PathBuf) {
    let dir = std::env::temp_dir().join(format!("jarvis-semantic-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = Config::default();
    config.general.data_dir = dir.clone();
    config.memory.db_path = dir.join("memory.db");
    (MemoryManager::new(config).unwrap(), dir)
}

fn embedder() -> MapEmbedder {
    MapEmbedder::new("test-model", &[("message", vec![1.0, 0.0])])
}

#[tokio::test]
async fn embed_pending_embeds_everything_once() {
    let (memory, dir) = memory();
    memory.create_session("a").unwrap();
    for i in 0..25 {
        memory
            .add_message("a", "user", &format!("message {i}"))
            .unwrap();
    }
    let e = embedder();
    assert_eq!(
        jarvis_core::recall::embed_pending(&memory, &e, 10)
            .await
            .unwrap(),
        25
    );
    assert_eq!(
        jarvis_core::recall::embed_pending(&memory, &e, 10)
            .await
            .unwrap(),
        0
    );
    assert_eq!(memory.embedding_counts("test-model").unwrap(), (25, 25));
    let _ = std::fs::remove_dir_all(dir);
}

/// Blocks inside `embed` until released, like a slow model.
struct Gated {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Embedder for Gated {
    fn model(&self) -> &str {
        "gated"
    }
    async fn embed(&self, texts: &[String], _kind: EmbedKind) -> Result<Vec<Vec<f32>>> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(texts.iter().map(|_| vec![1.0]).collect())
    }
}

#[tokio::test]
async fn recall_is_not_blocked_while_an_embedding_is_in_flight() {
    // Review Focus: a backfill must never hold the memory lock while it
    // waits on the model, or every turn would stall behind it.
    let (memory, dir) = memory();
    memory.create_session("a").unwrap();
    memory.add_message("a", "user", "a stored note").unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let gated = Gated {
        entered: entered.clone(),
        release: release.clone(),
    };
    let worker_memory = memory.clone();
    let worker = tokio::spawn(async move {
        jarvis_core::recall::embed_pending(&worker_memory, &gated, 10).await
    });
    entered.notified().await;
    let recall = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        memory.recall_in("stored note", 3, None)
    })
    .await;
    assert!(recall.is_ok(), "recall waited on the embedding call");
    release.notify_one();
    assert_eq!(worker.await.unwrap().unwrap(), 1);
    let _ = std::fs::remove_dir_all(dir);
}
