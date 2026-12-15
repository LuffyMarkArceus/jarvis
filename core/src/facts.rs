//! Which of the owner's facts an answer repeats.
//!
//! The facts block is in every local prompt, so "written with a local fact in
//! view" is true of every local answer and would make every switch to a
//! remote model ask. What matters is whether the answer says something from a
//! fact that the remote model would not see anyway.
//!
//! Word matching: an answer that only paraphrases a fact ("avoid nuts" for an
//! allergy to peanuts) is not caught.

use crate::memory::{Fact, FactVersion};
use std::collections::BTreeSet;

/// Words of a fact that say nothing about the owner by themselves: an answer
/// to anything may hold them. As [`words`] leaves them (no plural "s").
#[rustfmt::skip]
const GENERIC: &[&str] = &[
    "about", "after", "again", "age", "ago", "all", "also", "always", "answer",
    "any", "anyone", "aren", "around", "at", "away", "bad", "before", "best",
    "better", "big", "birthday", "born", "both", "bring", "busy", "call", "called",
    "can", "change", "close", "code", "come", "couldn", "day", "detail", "didn",
    "different", "doe", "doesn", "don", "drink", "drive", "each", "early", "easy",
    "eat", "eight", "end", "enjoy", "enough", "even", "evening", "every", "everything",
    "fact", "favorite", "favourite", "few", "find", "fine", "first", "five", "four",
    "free", "full", "get", "give", "go", "goe", "good", "great", "half",
    "hasn", "hate", "haven", "help", "her", "high", "him", "his", "home",
    "hour", "house", "idea", "important", "information", "isn", "keep", "kept", "kind",
    "know", "language", "large", "last", "late", "learn", "least", "less", "let",
    "life", "like", "list", "little", "live", "local", "long", "look", "lot",
    "love", "low", "made", "main", "make", "many", "matter", "maybe", "mean",
    "message", "might", "minute", "moment", "money", "month", "more", "morning", "most",
    "move", "moved", "moving", "much", "must", "name", "named", "need", "never",
    "new", "next", "nice", "night", "nine", "no", "not", "nothing", "now",
    "number", "off", "often", "okay", "old", "one", "only", "open", "other",
    "out", "over", "own", "owner", "part", "people", "person", "place", "plan",
    "point", "possible", "prefer", "problem", "question", "quick", "quickly", "quite", "read",
    "ready", "real", "really", "reason", "request", "right", "run", "same", "say",
    "second", "see", "set", "seven", "several", "she", "short", "shouldn", "show",
    "simple", "since", "six", "small", "something", "sometime", "start", "step", "still",
    "stop", "such", "sure", "system", "take", "talk", "ten", "text", "thank",
    "thing", "think", "third", "three", "through", "time", "today", "together", "tomorrow",
    "too", "try", "turn", "two", "type", "under", "until", "up", "use",
    "used", "useful", "usually", "very", "wait", "want", "wasn", "watch", "way",
    "week", "weekend", "well", "weren", "while", "whole", "without", "won", "word",
    "work", "world", "wouldn", "write", "year", "yes", "yesterday", "yet",
];

/// The words of `text` worth comparing: lowercase, plurals made singular.
fn words(text: &str) -> BTreeSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3 || is_small_number(w))
        .map(str::to_lowercase)
        .filter(|w| !crate::memory::is_stopword(w))
        .map(|w| singular(&w))
        .filter(|w| !GENERIC.contains(&w.as_str()))
        .collect()
}

/// "allergies" and "allergy", "movies" and "movie" compare equal.
fn singular(word: &str) -> String {
    let stem = match word.strip_suffix('s') {
        Some(stem) if stem.chars().count() >= 2 && !stem.ends_with('s') => stem,
        _ => word,
    };
    match stem.strip_suffix("ie") {
        Some(short) if short.chars().count() >= 2 => format!("{short}y"),
        _ => stem.to_string(),
    }
}

/// An age or a day of the month. "30 minutes" holds the same 30.
fn is_small_number(word: &str) -> bool {
    word.len() == 2 && word.bytes().all(|b| b.is_ascii_digit())
}

/// Whether a sentence of `answer` that holds `word` speaks to the owner.
fn said_of_the_owner(answer: &str, word: &str) -> bool {
    answer.split(['.', '!', '?', '\n']).any(|sentence| {
        let mut parts = sentence
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase);
        let all: Vec<String> = parts.by_ref().collect();
        let has = |w: &str| all.iter().any(|x| x == w);
        has(word) && (has("you") || has("your"))
    })
}

/// "am I allergic to peanuts?", "is my code 4417 or 4471?": the owner asks
/// what is true of them, so their words do not tell it - the answer does.
fn asks_about_self(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let mut w = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty());
    let opener = w.next().unwrap_or_default();
    let who = w.next().unwrap_or_default();
    matches!(
        opener,
        "am" | "are" | "did" | "do" | "had" | "have" | "is" | "was" | "were"
    ) && matches!(who, "i" | "my")
}

/// The `facts` that `answer` repeats in words the owner did not tell it
/// themselves in the conversation (`typed`).
pub fn repeated<'a>(
    answer: &str,
    facts: &[Fact],
    typed: impl IntoIterator<Item = &'a str>,
) -> BTreeSet<FactVersion> {
    if facts.is_empty() {
        return BTreeSet::new();
    }
    let mut said = words(answer);
    for text in typed.into_iter().filter(|t| !asks_about_self(t)) {
        for word in words(text) {
            said.remove(&word);
        }
    }
    facts
        .iter()
        .filter(|fact| {
            let shared: Vec<String> = words(&fact.text).intersection(&said).cloned().collect();
            shared.iter().any(|w| !is_small_number(w))
                || shared.iter().any(|w| said_of_the_owner(answer, w))
        })
        .map(Fact::version)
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
            ("The owner is 30 years old", "You are 30."),
            ("The owner has two allergies", "That allergy is common."),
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
            // Review, 2026-12-14: each of these asked before a remote turn.
            ("The owner prefers short answers", "The answer is 42."),
            ("The owner has two cats", "There are two ways."),
            ("The owner doesn't drink coffee", "It doesn't matter."),
            ("The owner is 30 years old", "Bake it for 30 minutes."),
            ("The owner's birthday is 12 March", "There are 12 files."),
        ] {
            assert!(!found(fact, answer, &[]), "{answer}");
        }
    }

    #[test]
    fn what_the_owner_typed_is_not_news_to_the_remote_model() {
        let fact = "The owner drives a grey Corolla";
        let answer = "Your grey Corolla needs oil.";
        assert!(!found(fact, answer, &["oil for my grey corolla?"]));
        assert!(!found(fact, answer, &["does my grey corolla need oil?"]));
        assert!(found(fact, answer, &["oil for my corolla?"]));
    }

    #[test]
    fn confirming_what_the_owner_asked_about_themselves_is_news() {
        // Review, 2026-12-14: the question's own words hid the answer.
        for (fact, question, answer) in [
            (
                "The owner is allergic to peanuts",
                "am I allergic to peanuts?",
                "Yes, you are allergic to peanuts.",
            ),
            (
                "The owner lives in Lisbon",
                "do I live in Lisbon or Porto?",
                "You live in Lisbon.",
            ),
            (
                "The owner's locker code is 4417",
                "is my locker code 4417 or 4471?",
                "It is 4417.",
            ),
        ] {
            assert!(found(fact, answer, &[question]), "{question}");
        }
    }

    #[test]
    fn only_the_facts_repeated_are_named() {
        let facts = [
            fact(3, "The owner drives a grey Corolla"),
            fact(7, "The owner's name is Ada"),
        ];
        assert_eq!(
            repeated("Good evening, Ada.", &facts, []),
            BTreeSet::from([facts[1].version()])
        );
    }
}
