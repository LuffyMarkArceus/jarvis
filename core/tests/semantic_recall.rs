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

// ------------------------------------------------------------ in a real turn

use jarvis_core::eval::RecordingProvider;
use jarvis_core::orchestrator::Orchestrator;
use jarvis_core::permissions::PermissionManager;

fn cars() -> MapEmbedder {
    MapEmbedder::new(
        "test-model",
        &[
            ("car", vec![1.0, 0.0]),
            ("drive", vec![1.0, 0.0]),
            ("corolla", vec![1.0, 0.0]),
            ("password", vec![0.0, 1.0]),
        ],
    )
}

struct Turn {
    dir: PathBuf,
    jarvis: Orchestrator,
    local: Arc<RecordingProvider>,
    memory: MemoryManager,
    config: Config,
}

/// An orchestrator over a fresh memory holding `old` in another
/// conversation, embedded with `embedder` when it works.
async fn turn_with(old: &[&str], embedder: Arc<MapEmbedder>) -> Turn {
    let (memory, dir) = memory();
    memory.create_session("old").unwrap();
    for text in old {
        memory.add_message("old", "user", text).unwrap();
    }
    let _ = jarvis_core::recall::embed_pending(&memory, embedder.as_ref(), 16).await;
    let mut config = Config::default();
    config.general.data_dir = dir.clone();
    config.memory.db_path = dir.join("memory.db");
    let permissions =
        PermissionManager::with_paths(dir.join("permissions.toml"), dir.join("audit.db")).unwrap();
    let local = Arc::new(RecordingProvider::replying("an answer"));
    let jarvis = Orchestrator::with_parts(config.clone(), local.clone(), permissions)
        .with_embedder(Some(embedder));
    Turn {
        dir,
        jarvis,
        local,
        memory,
        config,
    }
}

#[tokio::test]
async fn a_local_turn_recalls_by_meaning() {
    let t = turn_with(&["I bought a Corolla last year"], Arc::new(cars())).await;
    let conv = t.jarvis.new_conversation();
    t.jarvis
        .run_turn(&conv, "what car do I drive?", None, None, None)
        .await
        .unwrap();
    let sent = t.local.requests().join("\n");
    assert!(sent.contains("Corolla"), "not recalled by meaning: {sent}");
    let _ = std::fs::remove_dir_all(&t.dir);
}

#[tokio::test]
async fn without_the_embedding_model_recall_is_keyword_only() {
    // Review Focus: no model, no Ollama - recall works as it always did.
    let t = turn_with(
        &[
            "the deployment password lives in the vault",
            "I bought a Corolla last year",
        ],
        Arc::new(MapEmbedder::failing()),
    )
    .await;
    let conv = t.jarvis.new_conversation();
    t.jarvis
        .run_turn(&conv, "where is the deployment password?", None, None, None)
        .await
        .unwrap();
    let sent = t.local.requests().join("\n");
    assert!(
        sent.contains("lives in the vault"),
        "keyword recall lost: {sent}"
    );
    let daemon =
        jarvis_core::daemon::Daemon::with_orchestrator(t.config.clone(), t.jarvis).unwrap();
    let status = daemon.semantic_status().await;
    assert_eq!(status["state"], "off", "{status}");
    assert!(
        status["reason"].as_str().is_some_and(|r| !r.is_empty()),
        "{status}"
    );
    let _ = std::fs::remove_dir_all(&t.dir);
}

#[tokio::test]
async fn status_says_how_many_messages_are_embedded() {
    let t = turn_with(&["one", "two"], Arc::new(cars())).await;
    t.memory
        .add_message("old", "user", "three, not yet embedded")
        .unwrap();
    let daemon =
        jarvis_core::daemon::Daemon::with_orchestrator(t.config.clone(), t.jarvis).unwrap();
    let status = daemon.semantic_status().await;
    assert_eq!(status["state"], "on", "{status}");
    assert_eq!(status["embedded"], 2, "{status}");
    assert_eq!(status["total"], 3, "{status}");
    let _ = std::fs::remove_dir_all(&t.dir);
}
