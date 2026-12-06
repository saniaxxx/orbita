//! Multi-head intent/slot model inference for orbita.
//!
//! The offline training pipeline exports a rubert-tiny2 encoder with three
//! heads (`intent_logits`, `domain_logits`, `slot_logits`) and a HuggingFace
//! tokenizer. This crate is production-only: it loads the ONNX artifact and
//! returns an abstract prediction (intent, domain, slots, confidence), not a
//! device command. The adapter resolves slots against home-MCP/TV.
//!
//! Artifacts live outside git (like GigaAM/TTS); `deploy/intents/README.md`
//! records the checksum and the model card.

use std::{path::Path, sync::Mutex};

use anyhow::{Context, Result, anyhow};
use ort::session::Session;
use ort::value::Tensor;
use serde_json::Value;
use tokenizers::Tokenizer;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    /// Slot name without the BIO prefix: AREA, DEVICE, VALUE, …
    pub label: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Prediction {
    pub intent: String,
    pub domain: String,
    /// Softmax probability of the winning intent.
    pub confidence: f32,
    pub slots: Vec<Slot>,
}

/// Abstract classifier consumed by the station adapter. `IntentModel` is the
/// production implementation; tests and experiments can supply another one.
pub trait IntentClassifier: Send + Sync {
    fn classify(&self, text: &str) -> Result<Prediction>;
}

pub struct IntentModel {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    labels: Labels,
}

impl IntentClassifier for IntentModel {
    fn classify(&self, text: &str) -> Result<Prediction> {
        IntentModel::classify(self, text)
    }
}

#[derive(Debug, Clone)]
struct Labels {
    intents: Vec<String>,
    domains: Vec<String>,
    slots: Vec<String>,
    max_len: usize,
}

impl IntentModel {
    /// Load `intent-v1.int8.onnx`, `tokenizer.json` and `model_card.json`
    /// from `dir`.
    pub fn load(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref();
        let card: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.join("model_card.json"))
                .with_context(|| format!("reading {}", dir.join("model_card.json").display()))?,
        )
        .context("parsing model_card.json")?;
        let labels = Labels {
            intents: strings(&card, "intents")?,
            domains: strings(&card, "domains")?,
            slots: strings(&card, "slot_labels")?,
            max_len: card["max_len"].as_u64().unwrap_or(64) as usize,
        };
        let tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|error| anyhow!("reading tokenizer.json: {error}"))?;
        let model = ["intent-v1.int8.onnx", "intent-v1.onnx"]
            .iter()
            .map(|name| dir.join(name))
            .find(|path| path.is_file())
            .ok_or_else(|| anyhow!("no intent model in {}", dir.display()))?;
        let session = Session::builder()
            .and_then(|builder| builder.with_intra_threads(2))
            .and_then(|builder| builder.commit_from_file(&model))
            .map_err(|error| anyhow!("loading {}: {error}", model.display()))?;
        tracing::info!(model = %model.display(), "intent model loaded");
        Ok(Self {
            session: Mutex::new(session),
            tokenizer,
            labels,
        })
    }

    pub fn classify(&self, text: &str) -> Result<Prediction> {
        let encoding = self
            .tokenizer
            .encode(text, true)
            .map_err(|error| anyhow!("tokenizing: {error}"))?;
        let ids: Vec<i64> = encoding
            .get_ids()
            .iter()
            .take(self.labels.max_len)
            .map(|&id| id as i64)
            .collect();
        let token_count = ids.len();
        if ids.is_empty() {
            return Err(anyhow!("empty tokenization"));
        }
        let mask: Vec<i64> = encoding
            .get_attention_mask()
            .iter()
            .take(self.labels.max_len)
            .map(|&mask| mask as i64)
            .collect();
        let shape = [1usize, token_count];
        let mut session = self
            .session
            .lock()
            .map_err(|_| anyhow!("model session poisoned"))?;
        let outputs = session
            .run(ort::inputs![
                "input_ids" => Tensor::from_array((shape, ids))?,
                "attention_mask" => Tensor::from_array((shape, mask))?,
            ])
            .map_err(|error| anyhow!("intent model run: {error}"))?;

        let (_, intent_logits) = outputs["intent_logits"]
            .try_extract_tensor::<f32>()
            .map_err(|error| anyhow!("intent_logits: {error}"))?;
        let (_, domain_logits) = outputs["domain_logits"]
            .try_extract_tensor::<f32>()
            .map_err(|error| anyhow!("domain_logits: {error}"))?;
        let (slot_shape, slot_logits) = outputs["slot_logits"]
            .try_extract_tensor::<f32>()
            .map_err(|error| anyhow!("slot_logits: {error}"))?;

        let (intent_id, confidence) = argmax(intent_logits);
        let domain_id = argmax(domain_logits).0;
        let intent = self
            .labels
            .intents
            .get(intent_id)
            .cloned()
            .unwrap_or_else(|| "none".to_owned());
        let domain = self
            .labels
            .domains
            .get(domain_id)
            .cloned()
            .unwrap_or_else(|| "none".to_owned());

        let tokens = slot_shape.get(1).copied().unwrap_or(0).max(0) as usize;
        let classes = slot_shape
            .get(2)
            .copied()
            .unwrap_or(self.labels.slots.len() as i64)
            .max(0) as usize;
        let classes = classes.max(1);
        let mut slots = Vec::new();
        let mut current: Option<(String, usize, usize)> = None;
        let offsets = encoding.get_offsets();
        for token in 0..tokens.min(token_count) {
            let row = &slot_logits[token * classes..(token + 1) * classes];
            let id = argmax(row).0;
            let label = self.labels.slots.get(id).map(String::as_str).unwrap_or("O");
            let (start, end) = offsets.get(token).copied().unwrap_or((0, 0));
            if label == "O" || start == end {
                flush(text, &mut current, &mut slots);
                continue;
            }
            let (_, name) = label.split_once('-').unwrap_or(("B", label));
            match &mut current {
                Some((current_name, _, current_end)) if current_name == name => {
                    *current_end = end;
                }
                _ => {
                    flush(text, &mut current, &mut slots);
                    current = Some((name.to_owned(), start, end));
                }
            }
        }
        flush(text, &mut current, &mut slots);

        Ok(Prediction {
            intent,
            domain,
            confidence,
            slots,
        })
    }
}

fn strings(card: &Value, key: &str) -> Result<Vec<String>> {
    card[key]
        .as_array()
        .ok_or_else(|| anyhow!("model_card.{key} is not an array"))?
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("model_card.{key} is not a string array"))
        })
        .collect()
}

fn argmax(values: &[f32]) -> (usize, f32) {
    let best = values
        .iter()
        .enumerate()
        .max_by(|(_, left), (_, right)| left.total_cmp(right))
        .map(|(index, _)| index)
        .unwrap_or(0);
    let max = values.get(best).copied().unwrap_or(0.0);
    let sum: f32 = values.iter().map(|value| (value - max).exp()).sum();
    (best, if sum > 0.0 { 1.0 / sum } else { 0.0 })
}

fn flush(text: &str, current: &mut Option<(String, usize, usize)>, slots: &mut Vec<Slot>) {
    if let Some((label, start, end)) = current.take()
        && let Some(value) = text.get(start..end)
        && !value.trim().is_empty()
    {
        slots.push(Slot {
            label,
            text: value.trim().to_owned(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argmax_reports_softmax_confidence() {
        let (index, confidence) = argmax(&[1.0, 3.0, 2.0]);
        assert_eq!(index, 1);
        assert!(confidence > 0.6 && confidence < 0.7);
    }

    #[test]
    #[ignore = "needs INTENT_MODEL_DIR with the exported ONNX artifacts"]
    fn classifies_a_curtain_command() {
        let dir = std::env::var("INTENT_MODEL_DIR").expect("INTENT_MODEL_DIR");
        let model = IntentModel::load(dir).unwrap();
        let prediction = model.classify("открой шторы в зале").unwrap();
        assert_eq!(prediction.intent, "cover_open");
        assert!(prediction.confidence > 0.5);
        assert!(prediction.slots.iter().any(|slot| slot.label == "AREA"));
    }
}
