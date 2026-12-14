//! `memory.remember` (Phase 8b): store a short, lasting fact about the owner.
//!
//! The tool only writes. Whether it may run is the gate's decision
//! (`Change::Remember`: always a card, never after untrusted content unless
//! the owner typed the fact), and the orchestrator adds what the owner
//! chose: `_shareable` from the card and `_session` from the conversation.
//! The model sets neither: its arguments are cut to `fact` and `replaces`
//! before the gate.

use super::Tool;
use crate::error::{JarvisError, Result};
use crate::memory::MemoryManager;
use async_trait::async_trait;
use serde_json::{json, Value};

pub const NAME: &str = "memory.remember";

pub struct RememberTool {
    pub memory: MemoryManager,
}

#[async_trait]
impl Tool for RememberTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Store a short, lasting fact about the owner, in the third person ('The owner ...'). Only for facts about the owner they would want remembered. To correct a stored fact, pass its number from the list of facts as `replaces`; for a new fact, leave `replaces` out."
    }

    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "fact": {
                    "type": "string",
                    "description": "The fact, in the third person: 'The owner ...'"
                },
                "replaces": {
                    "type": "integer",
                    "description": "The number of a stored fact this one corrects"
                }
            },
            "required": ["fact"]
        })
    }

    async fn execute(&self, args: Value) -> Result<Value> {
        let fact = args["fact"]
            .as_str()
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .ok_or_else(|| JarvisError::Tool("a fact to remember is needed".into()))?;
        let shareable = args["_shareable"].as_bool().unwrap_or(false);
        let how = if shareable {
            "(may share)"
        } else {
            "(local only)"
        };
        match args["replaces"].as_i64() {
            Some(id) => {
                self.memory.replace_fact(id, fact, shareable)?;
                Ok(json!({
                    "id": id,
                    "message": format!("Remembered: {fact} {how}, replacing fact {id}."),
                }))
            }
            None => {
                let id = self
                    .memory
                    .add_fact(fact, shareable, args["_session"].as_str())?;
                Ok(json!({
                    "id": id,
                    "message": format!("Remembered: {fact} {how}, as fact {id}."),
                }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every quoted span of `text`, between single quotes.
    fn quoted(text: &str) -> Vec<String> {
        text.split('\'')
            .skip(1)
            .step_by(2)
            .map(String::from)
            .collect()
    }

    #[test]
    fn the_description_shows_the_form_not_a_fact_to_repeat() {
        // Live check, 2026-12-14: with "The owner drives a grey Corolla" as
        // the example, llama3.2:1b told a new owner "I remember that you
        // drive a grey Corolla". An example is a template, never a statement.
        let dir = std::env::temp_dir().join(format!("jarvis-remember-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = crate::config::Config::default();
        config.general.data_dir = dir.clone();
        config.memory.db_path = dir.join("memory.db");
        let tool = RememberTool {
            memory: MemoryManager::new(config).unwrap(),
        };
        let mut texts = vec![tool.description().to_string()];
        for (_, property) in tool.schema()["properties"].as_object().unwrap() {
            texts.push(property["description"].as_str().unwrap_or("").to_string());
        }
        for text in &texts {
            for example in quoted(text) {
                assert!(
                    example.ends_with("..."),
                    "an example a model could repeat as true: '{example}'"
                );
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
