//! Facts through whole turns (Phase 8b): what a stored fact does to the
//! turns after it.
//!
//! The unit tests in `orchestrator/tests.rs` drive one proposal with a fresh
//! recorder. These run real turns, so the labels a turn stores and reads
//! back are the ones the owner's Jarvis would have.

mod common;

use common::{answer, call, Script};
use jarvis_core::config::Config;
use jarvis_core::orchestrator::{Choice, ConfirmationHandler, Orchestrator};
use jarvis_core::permissions::PermissionManager;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Says `y` to every card and keeps the tools it was asked about.
#[derive(Default)]
struct Owner {
    asked: Mutex<Vec<String>>,
}

impl Owner {
    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl ConfirmationHandler for Owner {
    async fn confirm(&self, tool: &str, args: &Value) -> bool {
        self.choose(tool, args, &[]).await.is_some()
    }

    async fn choose(&self, tool: &str, _args: &Value, _choices: &[Choice]) -> Option<char> {
        self.asked.lock().unwrap().push(tool.to_string());
        Some('y')
    }
}

struct Setup {
    dir: PathBuf,
    jarvis: Orchestrator,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn jarvis(model: Arc<Script>, remote: bool) -> Setup {
    let dir = std::env::temp_dir().join(format!("jarvis-facts-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = Config::default();
    config.general.data_dir = dir.clone();
    config.memory.db_path = dir.join("memory.db");
    if remote {
        config.model.base_url = "https://remote.invalid/v1".into();
        config.model.locality = Some("remote".into());
    }
    let permissions =
        PermissionManager::with_paths(dir.join("permissions.toml"), dir.join("audit.db")).unwrap();
    Setup {
        jarvis: Orchestrator::with_parts(config, model, permissions),
        dir,
    }
}

fn facts(setup: &Setup) -> Vec<String> {
    setup
        .jarvis
        .facts()
        .unwrap()
        .into_iter()
        .map(|f| f.text)
        .collect()
}

#[tokio::test]
async fn two_proposals_in_one_turn_each_get_a_card() {
    // Review, 2026-12-14: the first fact's result counted as content of
    // unknown origin, so the second proposal was refused as untrusted.
    let model = Arc::new(Script::new(vec![
        call(
            "memory.remember",
            json!({ "fact": "The owner's name is Ada" }),
        ),
        call(
            "memory.remember",
            json!({ "fact": "The owner works as a pilot" }),
        ),
        answer("Noted both."),
    ]));
    let setup = jarvis(model, false);
    let conv = setup.jarvis.new_conversation();
    let owner = Owner::default();
    setup
        .jarvis
        .run_turn(
            &conv,
            "my name is Ada and I work as a pilot",
            Some(&owner),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(owner.asked(), ["memory.remember", "memory.remember"]);
    assert_eq!(facts(&setup).len(), 2, "{:?}", facts(&setup));
}

#[tokio::test]
async fn a_stored_fact_does_not_make_the_next_proposal_untrusted() {
    let model = Arc::new(Script::new(vec![
        call(
            "memory.remember",
            json!({ "fact": "The owner has a cat called Miso" }),
        ),
        answer("Noted."),
    ]));
    let setup = jarvis(model, false);
    let conv = setup.jarvis.new_conversation();
    let owner = Owner::default();
    for input in ["remember that my name is Ada", "I have a cat called Miso"] {
        setup
            .jarvis
            .run_turn(&conv, input, Some(&owner), None, None)
            .await
            .unwrap();
    }
    assert_eq!(owner.asked(), ["memory.remember", "memory.remember"]);
    assert_eq!(facts(&setup).len(), 2, "{:?}", facts(&setup));
}

#[tokio::test]
async fn a_remote_turn_after_a_stored_fact_asks_nothing() {
    // The confirmation is the owner's own words from this conversation,
    // which the remote model sees anyway: nothing to ask about.
    let model = Arc::new(Script::new(vec![answer("Why did the pilot...")]));
    let setup = jarvis(model, true);
    let conv = setup.jarvis.new_conversation();
    let owner = Owner::default();
    for input in ["/remember I fly planes", "tell me a joke"] {
        setup
            .jarvis
            .run_turn(&conv, input, Some(&owner), None, None)
            .await
            .unwrap();
    }
    assert_eq!(owner.asked(), ["memory.remember"]);
}

#[tokio::test]
async fn autopilot_lists_the_fact_it_is_waiting_on() {
    // Review, 2026-12-14: the listing said "remembering a fact", so
    // `/approve all` stored text the owner never saw.
    use jarvis_core::modes::{Approval, Autonomy, Mode};
    use jarvis_core::orchestrator::Approve;
    let model = Arc::new(Script::new(vec![
        call(
            "memory.remember",
            json!({ "fact": "The owner's name is Ada" }),
        ),
        answer("Noted."),
    ]));
    let setup = jarvis(model, false);
    let conv = setup.jarvis.new_conversation();
    conv.set_mode(Mode {
        autonomy: Autonomy::Autopilot,
        approval: Approval::Manual,
        ..Mode::default()
    });
    let owner = Owner::default();
    let report = setup
        .jarvis
        .run_turn(&conv, "my name is Ada", Some(&owner), None, None)
        .await
        .unwrap();
    assert!(owner.asked().is_empty(), "{:?}", owner.asked());
    assert!(
        report.answer.contains("The owner's name is Ada"),
        "{}",
        report.answer
    );
    let listed = setup.jarvis.approve(&conv, Approve::List).await.unwrap();
    assert!(listed.contains("The owner's name is Ada"), "{listed}");
    setup.jarvis.approve(&conv, Approve::All).await.unwrap();
    assert_eq!(facts(&setup), ["The owner's name is Ada"]);
    // `/approve` has no `s`: its yes is the narrowest one.
    assert!(!setup.jarvis.facts().unwrap()[0].shareable);
}
