//! Append-only journal of intent-model misses.
//!
//! Voice turns that the model could not confidently route, or that had no
//! deterministic executor, are written as JSONL so the owner can review them
//! and add the missing phrases to the training dataset. The journal is
//! deliberately outside git; `deploy/intents/README.md` documents how to
//! review it and how to fold reviewed phrases into the dataset.
//!
//! Writes are best-effort and happen in a background task: a full disk or a
//! permissions problem never delays a voice turn.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};
use tokio::{fs::OpenOptions, io::AsyncWriteExt, sync::Mutex};

#[derive(Clone)]
pub struct IntentJournal {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
}

impl IntentJournal {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            tracing::warn!(path = %parent.display(), %error, "cannot create intent journal directory");
        }
        Self {
            path,
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record. Called from a detached task; errors are logged only.
    pub async fn append(&self, entry: Value) {
        let line = format!("{entry}\n");
        let _guard = self.lock.lock().await;
        match OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(line.as_bytes()).await {
                    tracing::warn!(path = %self.path.display(), %error, "intent journal write failed");
                }
            }
            Err(error) => {
                tracing::warn!(path = %self.path.display(), %error, "cannot open intent journal");
            }
        }
    }
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// One model/fallback decision, ready to be serialized.
pub struct Record<'a> {
    pub device_id: &'a str,
    pub turn_id: &'a str,
    pub text: &'a str,
    pub reason: &'a str,
    pub intent: Option<&'a str>,
    pub domain: Option<&'a str>,
    pub confidence: Option<f32>,
    pub slots: Option<Value>,
    pub route: Option<&'a str>,
}

impl Record<'_> {
    pub fn to_json(&self) -> Value {
        json!({
            "ts_ms": now_ms(),
            "device_id": self.device_id,
            "turn_id": self.turn_id,
            "text": self.text,
            "reason": self.reason,
            "intent": self.intent,
            "domain": self.domain,
            "confidence": self.confidence,
            "slots": self.slots,
            "route": self.route,
        })
    }
}
