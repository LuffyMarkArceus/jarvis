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

impl Setup {
    /// The same store, opened beside the running Jarvis.
    fn memory(&self) -> jarvis_core::memory::MemoryManager {
        let mut config = Config::default();
        config.memory.db_path = self.dir.join("memory.db");
        jarvis_core::memory::MemoryManager::new(config).unwrap()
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
        answer("Good evening, Ada."),
    ]));
    let setup = jarvis(model, false);
    let conv = setup.jarvis.new_conversation();
    let no = Cards::answering(None);
    let report = setup
        .jarvis
        .run_turn(&conv, "my name is Ada", Some(&no), None, None)
        .await
        .unwrap();
    assert_eq!(
        report.answer.trim(),
        "All right, I won't keep that.\n\nGood evening, Ada."
    );
    assert!(facts(&setup).is_empty());
}

/// Keep a fact, answer locally with it, change the facts, then go remote.
async fn after_changing(
    local: &str,
    change: impl Fn(&Setup),
    question: &str,
) -> (Setup, Arc<Script>, Cards) {
    let (setup, remote) = both_tiers(vec![local]);
    let yes = Cards::answering(Some('y'));
    let cards = Cards::answering(Some('y'));
    let before = setup.jarvis.new_conversation();
    let conv = setup.jarvis.new_conversation();
    let turn = |conv, input: String, who| {
        let jarvis = &setup.jarvis;
        async move { jarvis.run_turn(conv, &input, Some(who), None, None).await }
    };
    turn(&before, "/remember My locker code is 4417".into(), &yes)
        .await
        .unwrap();
    turn(&conv, question.into(), &yes).await.unwrap();
    change(&setup);
    setup.jarvis.set_remote(&conv, true).unwrap();
    turn(&conv, "tell me a joke".into(), &cards).await.unwrap();
    (setup, remote, cards)
}

const LOCKER: &str = "what's the code of my locker?";

fn would_send(cards: &Cards) -> String {
    cards.seen.lock().unwrap()[0].1["would_send"].to_string()
}

fn keys(cards: &Cards) -> Vec<char> {
    let seen = cards.seen.lock().unwrap();
    seen[0].2.iter().map(|c| c.key).collect()
}

#[tokio::test]
async fn a_reused_fact_number_does_not_stand_for_the_forgotten_fact() {
    // Review, 2026-12-14: SQLite gives the next fact the forgotten one's
    // number. Shareable, it let 4417 go; local, the card named tea.
    for shareable in [true, false] {
        let (_setup, _remote, cards) = after_changing(
            "It's 4417.",
            |setup| {
                setup.jarvis.forget_fact(1).unwrap();
                let tea = setup
                    .memory()
                    .add_fact("The owner likes tea", shareable, None)
                    .unwrap();
                assert_eq!(tea, 1, "the number is reused");
            },
            LOCKER,
        )
        .await;
        assert_eq!(cards.tools(), ["egress.send"]);
        let shown = would_send(&cards);
        assert!(shown.contains("changed or forgotten"), "{shown}");
        assert!(!shown.contains("tea"), "{shown}");
        assert_eq!(keys(&cards), ['y'], "nothing to mark shareable");
    }
}

#[tokio::test]
async fn sharing_an_edited_fact_does_not_share_its_old_text() {
    let (_setup, _remote, cards) = after_changing(
        "It's 4417.",
        |setup| {
            setup.jarvis.edit_fact(1, "The owner has a locker").unwrap();
            setup.jarvis.share_fact(1, true).unwrap();
        },
        LOCKER,
    )
    .await;
    assert_eq!(cards.tools(), ["egress.send"]);
}

#[tokio::test]
async fn unsharing_covers_answers_already_given() {
    let (setup, _remote, cards) = after_changing(
        "It's 4417.",
        |setup| setup.jarvis.share_fact(1, true).unwrap(),
        LOCKER,
    )
    .await;
    assert!(cards.tools().is_empty(), "{:?}", cards.tools());
    let conv = setup.jarvis.new_conversation();
    let yes = Cards::answering(Some('y'));
    let run = |input: &'static str, who| setup.jarvis.run_turn(&conv, input, Some(who), None, None);
    run(LOCKER, &yes).await.unwrap();
    setup.jarvis.share_fact(1, false).unwrap();
    setup.jarvis.set_remote(&conv, true).unwrap();
    let cards = Cards::answering(Some('y'));
    run("tell me a joke", &cards).await.unwrap();
    assert_eq!(cards.tools(), ["egress.send"]);
}

#[tokio::test]
async fn confirming_a_guess_about_the_owner_repeats_the_fact() {
    let (_setup, _remote, cards) =
        after_changing("It is 4417.", |_| {}, "is my locker code 4417 or 4471?").await;
    assert_eq!(cards.tools(), ["egress.send"]);
}

#[tokio::test]
async fn a_withheld_request_does_not_write_the_fact_into_the_conversation() {
    let (setup, _remote) = both_tiers(vec!["You drive a grey Corolla."]);
    let yes = Cards::answering(Some('y'));
    let other = setup.jarvis.new_conversation();
    let conv = setup.jarvis.new_conversation();
    let run =
        |conv, input: &'static str, who| setup.jarvis.run_turn(conv, input, Some(who), None, None);
    run(&other, "/remember I drive a grey Corolla", &yes)
        .await
        .unwrap();
    run(&conv, "what car do I have?", &yes).await.unwrap();
    setup.jarvis.set_remote(&conv, true).unwrap();
    let no = Cards::answering(None);
    let report = run(&conv, "tell me a joke", &no).await.unwrap();
    assert!(report.answer.contains("fact 1"), "{}", report.answer);
    assert!(report.answer.contains("/share"), "{}", report.answer);
    assert!(!report.answer.contains("Corolla"), "{}", report.answer);
}

#[tokio::test]
async fn a_local_answer_in_a_remote_conversation_is_labelled_too() {
    // "Answer with the local model instead": it read the earlier answer.
    let (setup, _remote) = both_tiers(vec![
        "You drive a grey Corolla.",
        "Your grey Corolla takes 5W-30.",
        "It is sunny.",
    ]);
    struct LocalOnly;
    #[async_trait::async_trait]
    impl ConfirmationHandler for LocalOnly {
        async fn confirm(&self, tool: &str, _args: &Value) -> bool {
            tool == "egress.local"
        }
        async fn choose(&self, _: &str, _: &Value, _: &[Choice]) -> Option<char> {
            None
        }
    }
    let yes = Cards::answering(Some('y'));
    let other = setup.jarvis.new_conversation();
    let conv = setup.jarvis.new_conversation();
    let jarvis = &setup.jarvis;
    jarvis
        .run_turn(
            &other,
            "/remember I drive a grey Corolla",
            Some(&yes),
            None,
            None,
        )
        .await
        .unwrap();
    jarvis
        .run_turn(&conv, "what car do I have?", Some(&yes), None, None)
        .await
        .unwrap();
    jarvis.set_remote(&conv, true).unwrap();
    let report = jarvis
        .run_turn(
            &conv,
            "which oil does it take?",
            Some(&LocalOnly),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(report.answer, "Your grey Corolla takes 5W-30.");
    let stored = setup.memory().get_all_messages(&conv.id).unwrap();
    let label = stored.last().unwrap().label.clone().unwrap_or_default();
    assert!(!label.facts.is_empty(), "{label:?}");
}

#[tokio::test]
async fn the_rest_of_a_request_is_answered_when_its_fact_is_not_kept() {
    // Review, 2026-12-14: "I'm allergic to peanuts, suggest a quick dinner"
    // and a no got "All right, I won't keep that." and no dinner.
    let script = || {
        Arc::new(Script::new(vec![
            call(
                "memory.remember",
                json!({ "fact": "The owner is allergic to peanuts" }),
            ),
            answer("Try an omelette."),
        ]))
    };
    let input = "I'm allergic to peanuts, suggest a quick dinner";
    let setup = jarvis(script(), false);
    let conv = setup.jarvis.new_conversation();
    let no = Cards::answering(None);
    let run = setup.jarvis.run_turn(&conv, input, Some(&no), None, None);
    let said = run.await.unwrap().answer;
    assert_eq!(said, "All right, I won't keep that.\n\nTry an omelette.");
    // Nobody to ask: not stored, and still answered.
    let setup = jarvis(script(), false);
    let conv = setup.jarvis.new_conversation();
    let run = setup.jarvis.run_turn(&conv, input, None, None, None);
    let said = run.await.unwrap().answer;
    assert!(said.contains("Try an omelette."), "{said}");
    assert!(said.contains("Not stored"), "{said}");
    assert!(!said.contains("permissions allow"), "{said}");
    assert!(facts(&setup).is_empty());
}
