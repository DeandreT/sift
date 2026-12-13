use serde_json::{Value, json};

use crate::output::Outcome;

/// Keep the addressed profiles and entities with every item in a saved replay
/// receipt. A subsequent bounded peek does not replace those effects.
pub(crate) fn attach(mut outcome: Outcome, source: &Value, destination: &Value) -> Outcome {
    for item in &mut outcome.items {
        item["source"] = source.clone();
        item["source_sub_queue"] = json!("dead-letter");
        item["destination"] = destination.clone();
    }
    outcome
}
