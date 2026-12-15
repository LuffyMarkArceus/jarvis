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

// ---------- a local answer that repeats a local-only fact (2026-12-14) ----------

/// Answers every card with `key` and keeps the card.
struct Cards {
    key: Option<char>,
    seen: Mutex<Vec<(String, Value, Vec<Choice>)>>,
}

impl Cards {
    fn answering(key: Option<char>) -> Self {
        Cards {
            key,
            seen: Mutex::new(Vec::new()),
        }
    }

    fn tools(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        seen.iter().map(|(tool, _, _)| tool.clone()).collect()
    }
}

#[async_trait::async_trait]
impl ConfirmationHandler for Cards {
    async fn confirm(&self, tool: &str, args: &Value) -> bool {
        self.choose(tool, args, &[]).await.is_some()
    }

    async fn choose(&self, tool: &str, args: &Value, choices: &[Choice]) -> Option<char> {
        self.seen
            .lock()
            .unwrap()
            .push((tool.to_string(), args.clone(), choices.to_vec()));
        self.key
    }
}

/// A local model and a remote one; conversations start local.
fn both_tiers(local: Vec<&str>) -> (Setup, Arc<Script>) {
    use jarvis_core::config::{ModelConfig, RemoteConfig};
    let dir = std::env::temp_dir().join(format!("jarvis-facts-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut config = Config::default();
    config.general.data_dir = dir.clone();
    config.memory.db_path = dir.join("memory.db");
    config.remote = Some(RemoteConfig {
        model: ModelConfig {
            provider: "openai".into(),
            base_url: "https://models.example/v1".into(),
            default_model: "cloud-model".into(),
            ..ModelConfig::default()
        },
        ..RemoteConfig::default()
    });
    let permissions =
        PermissionManager::with_paths(dir.join("permissions.toml"), dir.join("audit.db")).unwrap();
    let remote = Arc::new(Script::new(vec![answer("a remote answer")]));
    let local = Arc::new(Script::new(local.into_iter().map(answer).collect()));
    let jarvis =
        Orchestrator::with_parts(config, local, permissions).with_remote(Some(remote.clone()));
    (Setup { dir, jarvis }, remote)
}

/// Keep `fact` from another conversation, then run `turns` locally and
/// `last` on the remote tier, answering cards with `key`.
async fn then_remote(
    setup: &Setup,
    fact: &str,
    turns: &[&str],
    last: &str,
    key: Option<char>,
) -> Cards {
    let yes = Cards::answering(Some('y'));
    let before = setup.jarvis.new_conversation();
    let keep = format!("/remember {fact}");
    let run = |conv, input: String, who| async move {
        setup
            .jarvis
            .run_turn(conv, &input, Some(who), None, None)
            .await
            .unwrap()
    };
    run(&before, keep, &yes).await;
    let conv = setup.jarvis.new_conversation();
    for turn in turns {
        run(&conv, turn.to_string(), &yes).await;
    }
    setup.jarvis.set_remote(&conv, true).unwrap();
    let cards = Cards::answering(key);
    run(&conv, last.to_string(), &cards).await;
    cards
}

const COROLLA: &str = "The owner drives a grey Corolla";

#[tokio::test]
async fn an_answer_repeating_a_local_fact_asks_before_it_goes_remote() {
    let (setup, remote) = both_tiers(vec!["You drive a grey Corolla."]);
    let cards = then_remote(
        &setup,
        COROLLA,
        &["what car do I have?"],
        "tell me a joke",
        Some('y'),
    )
    .await;
    assert_eq!(cards.tools(), ["egress.send"]);
    let would_send = cards.seen.lock().unwrap()[0].1["would_send"].to_string();
    assert!(would_send.contains("fact 1"), "{would_send}");
    assert!(would_send.contains(COROLLA), "{would_send}");
    assert_eq!(remote.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_no_keeps_the_conversation_on_this_machine() {
    let (setup, remote) = both_tiers(vec!["You drive a grey Corolla."]);
    let cards = then_remote(
        &setup,
        COROLLA,
        &["what car do I have?"],
        "tell me a joke",
        None,
    )
    .await;
    assert_eq!(cards.tools()[0], "egress.send");
    assert!(remote.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn always_marks_the_fact_shareable_and_is_not_asked_again() {
    let (setup, remote) = both_tiers(vec!["You drive a grey Corolla."]);
    let cards = then_remote(
        &setup,
        COROLLA,
        &["what car do I have?"],
        "tell me a joke",
        Some('a'),
    )
    .await;
    let keys: Vec<char> = cards.seen.lock().unwrap()[0]
        .2
        .iter()
        .map(|c| c.key)
        .collect();
    assert_eq!(keys, ['y', 'a']);
    assert!(setup.jarvis.facts().unwrap()[0].shareable);
    let again = then_remote(
        &setup,
        "The owner has a cat called Miso",
        &["what car do I have?"],
        "tell me another",
        Some('y'),
    )
    .await;
    assert!(again.tools().is_empty(), "{:?}", again.tools());
    assert_eq!(remote.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn an_answer_that_repeats_no_fact_asks_nothing() {
    let (setup, remote) = both_tiers(vec!["The capital of Australia is Canberra."]);
    let cards = then_remote(
        &setup,
        COROLLA,
        &["what is the capital of Australia?"],
        "tell me a joke",
        Some('y'),
    )
    .await;
    assert!(cards.tools().is_empty(), "{:?}", cards.tools());
    assert_eq!(remote.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_fact_the_owner_typed_in_the_conversation_asks_nothing() {
    // Their own words go with the conversation anyway.
    let (setup, _remote) = both_tiers(vec!["A grey Corolla hides dust well."]);
    let cards = then_remote(
        &setup,
        COROLLA,
        &["does my grey corolla need washing?"],
        "tell me a joke",
        Some('y'),
    )
    .await;
    assert!(cards.tools().is_empty(), "{:?}", cards.tools());
}

#[tokio::test]
async fn declining_a_fact_is_answered_plainly() {
    // Eval run, 2026-12-14: "my name is Ada" and a no were answered "I did
    // not run that - you declined the confirmation prompt."
    let model = Arc::new(Script::new(vec![
        call(
            "memory.remember",
            json!({ "fact": "The owner's name is Ada" }),
        ),
        answer("unused"),
    ]));
    let setup = jarvis(model, false);
    let conv = setup.jarvis.new_conversation();
    let no = Cards::answering(None);
    let report = setup
        .jarvis
        .run_turn(&conv, "my name is Ada", Some(&no), None, None)
        .await
        .unwrap();
    assert_eq!(report.answer.trim(), "All right, I won't keep that.");
    assert!(facts(&setup).is_empty());
}
