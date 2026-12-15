//! Which of the owner's local-only facts an answer repeats.
//!
//! The facts block is in every local prompt, so "written with a local fact in
//! view" is true of every local answer and would make every switch to a
//! remote model ask. What matters is whether the answer says something from a
//! fact that the remote model would not see anyway.
//!
//! Word matching: an answer that only paraphrases a fact ("avoid nuts" for an
//! allergy to peanuts) is not caught.

use crate::memory::Fact;
use std::collections::BTreeSet;

/// Words of a fact that say nothing about the owner by themselves.
const GENERIC: &[&str] = &[
    "also",
    "always",
    "born",
    "called",
    "call",
    "day",
    "drive",
    "enjoy",
    "favorite",
    "favourite",
    "go",
    "goe",
    "hate",
    "her",
    "him",
    "his",
    "keep",
    "kept",
    "like",
    "live",
    "love",
    "made",
    "make",
    "more",
    "most",
    "move",
    "moved",
    "moving",
    "name",
    "named",
    "never",
    "new",
    "not",
    "now",
    "old",
    "one",
    "own",
    "owner",
    "prefer",
    "she",
    "take",
    "thing",
    "time",
    "use",
    "used",
    "usually",
    "very",
    "want",
    "work",
    "year",
];

/// The words of `text` worth comparing: lowercase, without a plural "s".
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            let n = w.chars().count();
            n >= 3 || (n == 2 && w.chars().all(|c| c.is_ascii_digit()))
        })
        .map(str::to_lowercase)
        .filter(|w| !crate::memory::is_stopword(w))
        .map(|w| match w.strip_suffix('s') {
            Some(stem) if stem.chars().count() >= 2 && !stem.ends_with('s') => stem.to_string(),
            _ => w,
        })
        .filter(|w| !GENERIC.contains(&w.as_str()))
        .collect()
}

/// The numbers of the `facts` that `answer` repeats in words the owner did
/// not type themselves in the conversation (`typed`).
pub fn repeated<'a>(
    answer: &str,
    facts: &[Fact],
    typed: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<i64> {
    if facts.is_empty() {
        return BTreeSet::new();
    }
    let mut said = words(answer);
    for text in typed {
        for word in words(text) {
            said.remove(&word);
        }
    }
    facts
        .iter()
        .filter(|fact| !words(&fact.text).is_disjoint(&said))
        .map(|fact| fact.id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(id: i64, text: &str) -> Fact {
        Fact {
            id,
            text: text.into(),
            shareable: false,
            source_session: None,
            updated_at: chrono::Utc::now(),
        }
    }

    fn found(fact_text: &str, answer: &str, typed: &[&str]) -> bool {
        !repeated(answer, &[fact(1, fact_text)], typed.iter().copied()).is_empty()
    }

    #[test]
    fn an_answer_that_says_what_a_fact_says_repeats_it() {
        for (fact, answer) in [
            ("The owner drives a grey Corolla", "You drive a Corolla."),
            ("The owner's locker code is 4417", "It's 4417."),
            ("The owner works as a pilot", "As a pilot, you know this."),
            ("The owner has two cats", "Your cat would like that."),
            (
                "The owner is allergic to peanuts",
                "No peanut butter, then.",
            ),
        ] {
            assert!(found(fact, answer, &[]), "{answer}");
        }
    }

    #[test]
    fn everyday_words_of_a_fact_are_not_the_fact() {
        for (fact, answer) in [
            ("The owner works as a pilot", "Here is how it works."),
            ("The owner's name is Ada", "The name of that tree is oak."),
            ("The owner drives a grey Corolla", "Save it on the D drive."),
            (
                "The owner prefers tea",
                "Most people prefer to live by day.",
            ),
        ] {
            assert!(!found(fact, answer, &[]), "{answer}");
        }
    }

    #[test]
    fn what_the_owner_typed_is_not_news_to_the_remote_model() {
        let fact = "The owner drives a grey Corolla";
        let answer = "Your grey Corolla needs oil.";
        assert!(!found(fact, answer, &["oil for my grey corolla?"]));
        assert!(found(fact, answer, &["oil for my corolla?"]));
    }

    #[test]
    fn only_the_facts_repeated_are_named() {
        let facts = [
            fact(3, "The owner drives a grey Corolla"),
            fact(7, "The owner's name is Ada"),
        ];
        assert_eq!(
            repeated("Good evening, Ada.", &facts, []),
            BTreeSet::from([7])
        );
    }
}
