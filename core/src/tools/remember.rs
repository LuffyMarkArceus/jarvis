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
        "Store a short, lasting fact about the owner, in the third person ('The owner drives a grey Corolla'). Only for facts about the owner they would want remembered. To correct a stored fact, pass its number as `replaces`."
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
