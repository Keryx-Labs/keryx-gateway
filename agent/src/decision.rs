use crate::budget;
use anyhow::Result;
use keryx_consensus_core::config::params::Lineup;
use keryx_verifiable_inference::decision::{
    DecisionAnswer, DecisionOption, DecisionRequest, MAX_OPTIONS, QuestionType,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DecisionKind {
    Choice,
    Score,
    YesNo,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OptionInput {
    pub(crate) key: Zeroizing<String>,
    #[serde(default)]
    pub(crate) description: Zeroizing<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionInput {
    #[serde(rename = "type")]
    pub(crate) kind: DecisionKind,
    pub(crate) state: Zeroizing<String>,
    #[serde(default)]
    pub(crate) instructions: Zeroizing<String>,
    pub(crate) options: Vec<OptionInput>,
}

impl DecisionInput {
    pub(crate) fn text_parts(&self) -> impl Iterator<Item = &str> {
        [self.state.as_str(), self.instructions.as_str()]
            .into_iter()
            .chain(
                self.options
                    .iter()
                    .flat_map(|option| [option.key.as_str(), option.description.as_str()]),
            )
    }

    /// Checks the decision against the wire rules and the prompt budget of its model.
    pub(crate) fn check(&self, tier: u8, lineup: Lineup) -> Result<QuestionType, &'static str> {
        if self.options.is_empty() || self.options.len() > MAX_OPTIONS {
            return Err("Provide 1 to 255 decision options.");
        }
        let kind = match self.kind {
            DecisionKind::Choice => {
                if self.options.iter().any(|option| option.key.is_empty()) {
                    return Err("Choice options require a key.");
                }
                QuestionType::Choice
            }
            DecisionKind::Score => {
                if self
                    .options
                    .iter()
                    .any(|option| option.description.is_empty())
                {
                    return Err("Score options require a description.");
                }
                QuestionType::Score
            }
            DecisionKind::YesNo => {
                if !(self.options.len() == 2
                    && *self.options[0].key == "false"
                    && *self.options[1].key == "true")
                {
                    return Err("Yes/no options must be ordered false, then true.");
                }
                QuestionType::Noul
            }
        };
        if self.options.iter().any(|option| {
            option.key.len() > u16::MAX as usize || option.description.len() > u16::MAX as usize
        }) {
            return Err("Option keys and descriptions must stay under 64 KiB.");
        }
        let option_bytes: usize = self
            .options
            .iter()
            .map(|option| {
                // Four bytes for wire lengths and a margin for the model's option template.
                8 + option.key.len() + option.description.len()
            })
            .sum();
        // From H19 the context is counted in tokens; before, a token is taken as one byte.
        let size = match lineup {
            Lineup::H19 => budget::decision_tokens(self, tier),
            _ => 15 + self.state.len() + self.instructions.len() + option_bytes,
        };
        if size > budget::prompt_tokens(tier, 0, lineup) {
            return Err("The decision exceeds the model context.");
        }
        Ok(kind)
    }

    pub(crate) fn encode(&self, tier: u8, lineup: Lineup) -> Result<Zeroizing<Vec<u8>>> {
        let kind = self.check(tier, lineup).map_err(anyhow::Error::msg)?;
        let request = DecisionRequest {
            kind,
            state: self.state.to_string(),
            instructions: self.instructions.to_string(),
            options: self
                .options
                .iter()
                .map(|option| DecisionOption {
                    key: option.key.to_string(),
                    description: option.description.to_string(),
                })
                .collect(),
        };
        Ok(Zeroizing::new(request.encode()))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DecisionResult {
    pub(crate) selected_index: usize,
    pub(crate) positions: Vec<u32>,
    pub(crate) scores: Vec<f32>,
}

impl DecisionResult {
    pub(crate) fn decode(body: &[u8]) -> Option<Self> {
        let DecisionAnswer { positions, scores } = DecisionAnswer::decode(body)?;
        if scores.iter().any(|score| !score.is_finite()) {
            return None;
        }
        let mut selected_index = 0;
        for index in 1..scores.len() {
            if scores[index] > scores[selected_index] {
                selected_index = index;
            }
        }
        Some(Self {
            selected_index,
            positions,
            scores,
        })
    }
}
