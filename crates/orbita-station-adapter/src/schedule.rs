//! Time commitments (D-26): reminders and timers are owned by the adapter's
//! native scheduler, not by the station.
//!
//! Jobs are persisted as JSON, fired by a Tokio task, and delivered to the
//! station through quasar push or to Telegram (`sendMessage`). A restart
//! reloads the file and fires overdue jobs.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Delivery {
    /// Push to a station through quasar.
    Station { device: String },
    /// Announce to a Telegram chat.
    Telegram { chat_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commitment {
    pub due_at: DateTime<Utc>,
    /// What the user hears or reads when it fires.
    pub text: String,
    pub delivery: Delivery,
}

#[async_trait]
pub trait Scheduler: Send + Sync {
    /// Store the commitment in the core scheduler; returns the job id.
    async fn schedule(&self, commitment: &Commitment) -> Result<String>;
}

#[async_trait]
pub trait Notifier: Send + Sync {
    async fn push(&self, device: &str, text: &str) -> Result<()>;
}

/// Where the user wants the commitment delivered, from the utterance.
/// Returns the utterance without the channel words, so parsers see only the
/// time and the subject.
pub fn split_channel(text: &str) -> (String, bool) {
    const PHRASES: &[&str] = &[
        "в телеграмм",
        "в телеграм",
        "в телегу",
        "в telegram",
        "через телеграмм",
        "через телеграм",
        "телеграммом",
        "телеграмом",
    ];
    let lower = text.to_lowercase();
    for phrase in PHRASES {
        if let Some(start) = lower.find(phrase) {
            // Same byte offsets: lowercase Cyrillic/ASCII keeps lengths.
            if lower.len() == text.len() {
                let rest = format!("{} {}", &text[..start], &text[start + phrase.len()..]);
                return (rest.split_whitespace().collect::<Vec<_>>().join(" "), true);
            }
        }
    }
    (text.to_owned(), false)
}

/// Pick the delivery: Telegram when asked and configured, otherwise this
/// station. The note is prepended to the spoken reply when Telegram was asked
/// but is not connected.
pub fn choose_delivery(
    wants_telegram: bool,
    telegram_chat: Option<&str>,
    device: &str,
) -> (Delivery, Option<&'static str>) {
    match (wants_telegram, telegram_chat) {
        (true, Some(chat_id)) => (
            Delivery::Telegram {
                chat_id: chat_id.to_owned(),
            },
            None,
        ),
        (true, None) => (
            Delivery::Station {
                device: device.to_owned(),
            },
            Some("Телеграм пока не подключён, напомню здесь."),
        ),
        (false, _) => (
            Delivery::Station {
                device: device.to_owned(),
            },
            None,
        ),
    }
}

/// "HH:MM" Moscow wall time → the next such moment in UTC (today, or tomorrow
/// when it has passed). Russia has no DST, so the offset is fixed.
pub fn due_at_local(at: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    use chrono::{FixedOffset, TimeZone};
    let (hour, minute) = at.trim().split_once(':')?;
    let (hour, minute): (u32, u32) = (hour.parse().ok()?, minute.parse().ok()?);
    if hour > 23 || minute > 59 {
        return None;
    }
    let offset = FixedOffset::east_opt(3 * 3600)?;
    let local_now = now.with_timezone(&offset);
    let candidate = offset
        .from_local_datetime(&local_now.date_naive().and_hms_opt(hour, minute, 0)?)
        .single()?;
    let due = if candidate <= local_now {
        candidate + chrono::Days::new(1)
    } else {
        candidate
    };
    Some(due.with_timezone(&Utc))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    id: String,
    due_at: DateTime<Utc>,
    text: String,
    delivery: Delivery,
}

struct SchedulerState {
    path: PathBuf,
    jobs: Mutex<Vec<Job>>,
    wake: Notify,
    notifier: Option<Arc<dyn Notifier>>,
    telegram: Option<Arc<TelegramNotifier>>,
}

/// Persistent in-process scheduler: JSON file, one Tokio task, station push
/// or Telegram delivery. Delivery is at-most-once: a job is removed before the
/// push, so a crash in that window loses the reminder instead of repeating it.
pub struct NativeScheduler {
    state: Arc<SchedulerState>,
}

impl NativeScheduler {
    pub fn new(
        path: impl Into<PathBuf>,
        notifier: Option<Arc<dyn Notifier>>,
        telegram: Option<Arc<TelegramNotifier>>,
    ) -> Result<Self> {
        let path = path.into();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let jobs = load_jobs(&path);
        tracing::info!(
            path = %path.display(),
            jobs = jobs.len(),
            station_push = notifier.is_some(),
            telegram = telegram.is_some(),
            "native scheduler loaded"
        );
        let state = Arc::new(SchedulerState {
            path,
            jobs: Mutex::new(jobs),
            wake: Notify::new(),
            notifier,
            telegram,
        });
        tokio::spawn(run(Arc::clone(&state)));
        Ok(Self { state })
    }
}

fn load_jobs(path: &Path) -> Vec<Job> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read commitments");
            return Vec::new();
        }
    };
    match serde_json::from_str(&text) {
        Ok(jobs) => jobs,
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot parse commitments");
            Vec::new()
        }
    }
}

async fn run(state: Arc<SchedulerState>) {
    loop {
        let now = Utc::now();
        let due = {
            let mut jobs = state.jobs.lock().await;
            let mut due = Vec::new();
            let mut index = 0;
            while index < jobs.len() {
                if jobs[index].due_at <= now {
                    due.push(jobs.remove(index));
                } else {
                    index += 1;
                }
            }
            due
        };
        if !due.is_empty() {
            if let Err(error) = persist(&state.path, &state.jobs.lock().await).await {
                tracing::warn!(error = format!("{error:#}"), "cannot persist commitments");
            }
            for job in due {
                deliver(&state, &job).await;
            }
        }

        let next = state.jobs.lock().await.iter().map(|job| job.due_at).min();
        let wait = next
            .map(|due_at| (due_at - Utc::now()).to_std().unwrap_or(Duration::ZERO))
            .unwrap_or(Duration::from_secs(30))
            .clamp(Duration::from_millis(50), Duration::from_secs(30));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = state.wake.notified() => {}
        }
    }
}

async fn deliver(state: &SchedulerState, job: &Job) {
    let result = match (&job.delivery, &state.notifier, &state.telegram) {
        (Delivery::Station { device }, Some(notifier), _) => notifier.push(device, &job.text).await,
        (Delivery::Station { .. }, None, _) => Err(anyhow!("station push is not configured")),
        (Delivery::Telegram { chat_id }, _, Some(telegram)) => {
            telegram.send(chat_id, &job.text).await
        }
        (Delivery::Telegram { .. }, _, None) => Err(anyhow!("telegram is not configured")),
    };
    match result {
        Ok(()) => tracing::info!(
            job = %job.id,
            delivery = ?job.delivery,
            text = %job.text,
            "commitment delivered"
        ),
        Err(error) => tracing::warn!(
            job = %job.id,
            delivery = ?job.delivery,
            error = format!("{error:#}"),
            "commitment delivery failed"
        ),
    }
}

async fn persist(path: &Path, jobs: &[Job]) -> Result<()> {
    let path = path.to_owned();
    let data = serde_json::to_vec_pretty(jobs).context("serializing commitments")?;
    tokio::task::spawn_blocking(move || -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    })
    .await
    .context("commitments write task")??;
    Ok(())
}

#[async_trait]
impl Scheduler for NativeScheduler {
    async fn schedule(&self, commitment: &Commitment) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let job = Job {
            id: id.clone(),
            due_at: commitment.due_at,
            text: commitment.text.clone(),
            delivery: commitment.delivery.clone(),
        };
        let mut jobs = self.state.jobs.lock().await;
        jobs.push(job);
        if let Err(error) = persist(&self.state.path, &jobs).await {
            jobs.pop();
            return Err(error);
        }
        drop(jobs);
        self.state.wake.notify_one();
        Ok(id)
    }
}

/// Telegram Bot API sender (`sendMessage`). The token never appears in logs.
pub struct TelegramNotifier {
    client: reqwest::Client,
    token: String,
}

impl TelegramNotifier {
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("building the Telegram client")?;
        Ok(Self {
            client,
            token: token.into(),
        })
    }

    pub async fn send(&self, chat_id: &str, text: &str) -> Result<()> {
        let url = format!("https://api.telegram.org/bot{}/sendMessage", self.token);
        let response = self
            .client
            .post(&url)
            .json(&json!({"chat_id": chat_id, "text": text}))
            .send()
            .await
            .context("POST Telegram sendMessage")?;
        if !response.status().is_success() {
            let status = response.status();
            let body = response.text().await.unwrap_or_default();
            bail!(
                "Telegram sendMessage returned {status}: {}",
                truncate(&body, 200)
            );
        }
        Ok(())
    }
}

/// quasar `POST /devices/{duid}/push/text` (the legacy agent's channel).
pub struct QuasarNotifier {
    client: reqwest::Client,
    base_url: String,
}

impl QuasarNotifier {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .context("building the quasar client")?;
        Ok(Self {
            client,
            base_url: base_url.into(),
        })
    }
}

#[async_trait]
impl Notifier for QuasarNotifier {
    async fn push(&self, device: &str, text: &str) -> Result<()> {
        let url = format!(
            "{}/devices/{}/push/text",
            self.base_url.trim_end_matches('/'),
            url_component(device)
        );
        let response = self
            .client
            .post(&url)
            .json(&json!({"eventText": text}))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        if !response.status().is_success() {
            bail!("quasar push returned {}", response.status());
        }
        Ok(())
    }
}

fn url_component(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn truncate(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((index, _)) => format!("{}…", &text[..index]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn channel_words_are_split_off() {
        assert_eq!(
            split_channel("напомни через час в телеграм купить хлеб"),
            ("напомни через час купить хлеб".to_owned(), true)
        );
        assert_eq!(
            split_channel("Напомни в телеграмм через 20 минут позвонить"),
            ("Напомни через 20 минут позвонить".to_owned(), true)
        );
        assert_eq!(
            split_channel("напомни через час купить хлеб"),
            ("напомни через час купить хлеб".to_owned(), false)
        );
    }

    #[test]
    fn telegram_falls_back_to_the_station_when_not_connected() {
        let (delivery, note) = choose_delivery(true, None, "duid-1");
        assert_eq!(
            delivery,
            Delivery::Station {
                device: "duid-1".into()
            }
        );
        assert!(note.is_some());
        let (delivery, note) = choose_delivery(true, Some("42"), "duid-1");
        assert_eq!(
            delivery,
            Delivery::Telegram {
                chat_id: "42".into()
            }
        );
        assert!(note.is_none());
    }

    #[derive(Default)]
    struct Collect {
        pushes: std::sync::Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl Notifier for Collect {
        async fn push(&self, device: &str, text: &str) -> Result<()> {
            self.pushes
                .lock()
                .unwrap()
                .push((device.to_owned(), text.to_owned()));
            Ok(())
        }
    }

    fn temp_path() -> PathBuf {
        std::env::temp_dir().join(format!("orbita-commitments-{}.json", Uuid::new_v4()))
    }

    #[tokio::test]
    async fn native_scheduler_fires_due_jobs_and_clears_them() {
        let path = temp_path();
        let notifier = Arc::new(Collect::default());
        let scheduler =
            NativeScheduler::new(&path, Some(notifier.clone() as Arc<dyn Notifier>), None).unwrap();
        scheduler
            .schedule(&Commitment {
                due_at: Utc::now() + chrono::Duration::milliseconds(100),
                text: "Напоминание: чай".into(),
                delivery: Delivery::Station {
                    device: "duid-1".into(),
                },
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(
            notifier.pushes.lock().unwrap().as_slice(),
            [("duid-1".to_owned(), "Напоминание: чай".to_owned())]
        );
        let saved: Vec<Value> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn native_scheduler_reloads_and_fires_overdue_jobs() {
        let path = temp_path();
        let job = Job {
            id: "old".into(),
            due_at: Utc::now() - chrono::Duration::seconds(1),
            text: "Напоминание: духовка".into(),
            delivery: Delivery::Station {
                device: "duid-1".into(),
            },
        };
        std::fs::write(&path, serde_json::to_vec(&[job]).unwrap()).unwrap();
        let notifier = Arc::new(Collect::default());
        let _scheduler =
            NativeScheduler::new(&path, Some(notifier.clone() as Arc<dyn Notifier>), None).unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(
            notifier.pushes.lock().unwrap().as_slice(),
            [("duid-1".to_owned(), "Напоминание: духовка".to_owned())]
        );
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn native_scheduler_persists_future_jobs() {
        let path = temp_path();
        let notifier = Arc::new(Collect::default());
        let scheduler =
            NativeScheduler::new(&path, Some(notifier as Arc<dyn Notifier>), None).unwrap();
        let id = scheduler
            .schedule(&Commitment {
                due_at: Utc::now() + chrono::Duration::hours(1),
                text: "Напоминание: позвонить".into(),
                delivery: Delivery::Station {
                    device: "duid-1".into(),
                },
            })
            .await
            .unwrap();
        let saved: Vec<Job> =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].id, id);
        assert_eq!(saved[0].text, "Напоминание: позвонить");
        let _ = std::fs::remove_file(&path);
    }
}
