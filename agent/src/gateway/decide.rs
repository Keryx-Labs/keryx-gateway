use keryx_consensus_core::config::params::{Lineup, is_decision_model};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::ApiError;
use crate::{
    RequestInput,
    decision::{DecisionInput, DecisionKind, DecisionResult, OptionInput},
};

const DEFAULT_MODEL: &str = "keryx-t1";
const TEMPERATURE: f64 = 1.0;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecideRequest {
    #[serde(default)]
    model: Option<String>,
    #[serde(rename = "type")]
    kind: DecisionKind,
    state: Zeroizing<String>,
    #[serde(default)]
    instructions: Zeroizing<String>,
    #[serde(default)]
    options: Option<Vec<OptionInput>>,
}

pub(super) struct DecideInput {
    pub(super) model: String,
    pub(super) input: RequestInput,
}

impl DecideRequest {
    pub(super) fn into_input(self, max_cost: u64, lineup: Lineup) -> Result<DecideInput, ApiError> {
        let model = self.model.unwrap_or_else(|| DEFAULT_MODEL.to_owned());
        let tier = super::served_tier(&model, lineup, |id| is_decision_model(id, lineup))
            .ok_or_else(ApiError::decision_model_not_found)?;
        let options = match (self.kind, self.options) {
            (_, Some(options)) => options,
            (DecisionKind::YesNo, None) => ["false", "true"]
                .map(|key| OptionInput {
                    key: Zeroizing::new(key.to_owned()),
                    description: Zeroizing::default(),
                })
                .into(),
            (_, None) => return Err(ApiError::invalid("Provide the decision options.")),
        };
        let decision = DecisionInput {
            kind: self.kind,
            state: self.state,
            instructions: self.instructions,
            options,
        };
        decision
            .check(tier, lineup)
            .map_err(ApiError::invalid)?;
        let input = RequestInput {
            tier,
            prompt: Zeroizing::default(),
            max_tokens: 0,
            max_cost,
            decision: Some(decision),
            augment: None,
        };
        if !input.allowed() {
            return Err(ApiError::content_policy());
        }
        Ok(DecideInput { model, input })
    }
}

/// The selected option and every option with its score and probability, in request order.
pub(super) fn outcome(
    options: &[(Zeroizing<String>, Zeroizing<String>)],
    result: &DecisionResult,
) -> Option<(Value, Value)> {
    if result.scores.len() != options.len() {
        return None;
    }
    let probabilities =
        keryx_verifiable_inference::decision::probabilities(&result.scores, TEMPERATURE);
    let options: Vec<_> = options
        .iter()
        .zip(&result.scores)
        .zip(&probabilities)
        .enumerate()
        .map(|(index, (((key, description), score), probability))| {
            json!({
                "index": index, "key": key.as_str(), "description": description.as_str(),
                "score": score, "probability": probability,
            })
        })
        .collect();
    let selected = options.get(result.selected_index)?.clone();
    Some((selected, options.into()))
}
