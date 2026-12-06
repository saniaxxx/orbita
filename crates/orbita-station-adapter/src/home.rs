//! Fast path for common home commands (D-27, D-28, D-29).
//!
//! The intent layer parses a light command, resolves it to exactly one device
//! through home-MCP and executes it without the core. Anything ambiguous —
//! several devices in the room, an unknown room, a capability the device does
//! not expose, MCP down — returns `None`, and the turn goes to the core.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use orbita_intents::home::{self, HomeAction, HomeIntent};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// The part of home-MCP the fast path needs. A fake implements it in tests.
#[async_trait]
pub trait HomeCommands: Send + Sync {
    async fn devices(&self) -> Result<Vec<HomeDevice>>;
    async fn command(
        &self,
        device_id: &str,
        capability: &str,
        value: Value,
        request_id: &str,
    ) -> Result<HomeCommandResult>;
}

#[derive(Debug, Clone, Deserialize)]
pub struct HomeDevice {
    pub id: String,
    pub room: String,
    pub kind: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub state: Value,
    #[serde(default)]
    pub writable: Vec<String>,
    /// Age signal from home-MCP; retained Wiren Board state goes quiet.
    #[serde(default)]
    pub stale: bool,
    /// A value has been reported and there is no `meta/error`.
    #[serde(default = "available_default")]
    pub available: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub updated_ms: u64,
}

fn available_default() -> bool {
    true
}

/// «что не так дома?» and close paraphrases. A diagnostic command, not a
/// device action: it only reads home-MCP and never publishes anything.
pub fn looks_like_home_health(text: &str) -> bool {
    let normalized = text.to_lowercase().replace('ё', "е");
    let phrase: Vec<&str> = normalized
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let phrase = phrase.join(" ");
    matches!(
        phrase.as_str(),
        "что не так дома"
            | "что не так с домом"
            | "проверь дом"
            | "проверь дом пожалуйста"
            | "все ли в порядке дома"
            | "все ли дома в порядке"
            | "статус дома"
            | "что с домом"
            | "как дела дома"
    )
}

#[derive(Debug, Clone, Deserialize)]
pub struct HomeCommandResult {
    pub status: String,
    #[serde(default)]
    pub simulated: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

/// home-MCP over MCP (tool names are unprefixed).
pub struct McpHome {
    client: orbita_mcp_client::McpClient,
}

impl McpHome {
    pub fn new(url: impl Into<String>, token: Option<String>) -> Self {
        Self {
            client: orbita_mcp_client::McpClient::new(url, token),
        }
    }
}

#[async_trait]
impl HomeCommands for McpHome {
    async fn devices(&self) -> Result<Vec<HomeDevice>> {
        let value = self.client.call("devices", json!({})).await?;
        serde_json::from_value(value).context("home devices")
    }

    async fn command(
        &self,
        device_id: &str,
        capability: &str,
        value: Value,
        request_id: &str,
    ) -> Result<HomeCommandResult> {
        let result = self
            .client
            .call(
                "command",
                json!({
                    "device_id": device_id,
                    "capability": capability,
                    "value": value,
                    "request_id": request_id,
                }),
            )
            .await?;
        serde_json::from_value(result).context("home command")
    }
}

/// One resolved command, ready to execute.
#[derive(Debug, Clone, PartialEq)]
pub struct HomePlan {
    pub device_id: String,
    pub capability: &'static str,
    pub value: Value,
    pub intent: HomeIntent,
}

pub struct HomeFastPath {
    commands: Arc<dyn HomeCommands>,
    ttl: Duration,
    cache: Mutex<Option<(Instant, Vec<HomeDevice>)>>,
}

impl HomeFastPath {
    pub fn new(commands: Arc<dyn HomeCommands>, ttl: Duration) -> Self {
        Self {
            commands,
            ttl,
            cache: Mutex::new(None),
        }
    }

    async fn devices(&self) -> Result<Vec<HomeDevice>> {
        let mut cache = self.cache.lock().await;
        if let Some((fetched, devices)) = cache.as_ref()
            && fetched.elapsed() < self.ttl
        {
            return Ok(devices.clone());
        }
        let devices = self.commands.devices().await?;
        *cache = Some((Instant::now(), devices.clone()));
        Ok(devices)
    }

    /// Read-only home health for «что не так дома?». Never sends a command.
    pub async fn health_summary(&self) -> Result<String> {
        let devices = self.devices().await?;
        if devices.is_empty() {
            return Ok("Не вижу устройств дома.".to_owned());
        }
        let mut problems: Vec<String> = devices
            .iter()
            .filter(|device| {
                !device.available || device.error.as_deref().is_some_and(|e| !e.is_empty())
            })
            .map(|device| format!("{} ({})", device.room, device.kind))
            .collect();
        problems.sort();
        problems.dedup();

        let mut lights_on: Vec<&str> = devices
            .iter()
            .filter(|device| {
                device.kind == "light" && device.state.get("on_off") == Some(&json!(true))
            })
            .map(|device| device.room.as_str())
            .collect();
        lights_on.sort_unstable();
        lights_on.dedup();

        let mut parts = Vec::new();
        if !problems.is_empty() {
            let shown = problems
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Не отвечают: {shown}."));
        }
        if !lights_on.is_empty() {
            parts.push(format!("Включён свет: {}.", lights_on.join(", ")));
        }
        if parts.is_empty() {
            Ok("Дом в порядке: все устройства отвечают, свет выключен.".to_owned())
        } else {
            Ok(parts.join(" "))
        }
    }

    /// Resolve a phrase to one device and one capability. `None` means «not
    /// mine»: the core sees the phrase and asks or answers.
    pub async fn plan(&self, text: &str, event_room: Option<&str>) -> Option<HomePlan> {
        if !home::looks_like_light(text) {
            return None;
        }
        let devices = self.devices().await.ok()?;
        let mut rooms: Vec<&str> = devices.iter().map(|device| device.room.as_str()).collect();
        rooms.sort_unstable();
        rooms.dedup();
        let intent = home::parse(text, event_room, &rooms)?;
        let room = intent.room.as_deref()?;
        let candidates: Vec<&HomeDevice> = devices
            .iter()
            .filter(|device| device.kind == "light" && same_room(&device.room, room))
            .collect();
        let [device] = candidates.as_slice() else {
            // No light or several lights in the room: not a fast path.
            return None;
        };
        let (capability, value) = match intent.action {
            HomeAction::On => ("on_off", json!(true)),
            HomeAction::Off => ("on_off", json!(false)),
            HomeAction::SetLevel(level) => ("brightness", json!(level)),
            HomeAction::Brighter | HomeAction::Dimmer => {
                let current = device.state.get("brightness").and_then(Value::as_f64)?;
                let step = if intent.action == HomeAction::Brighter {
                    20.0
                } else {
                    -20.0
                };
                ("brightness", json!((current + step).clamp(1.0, 100.0)))
            }
        };
        if !device.writable.iter().any(|item| item == capability) {
            return None;
        }
        Some(HomePlan {
            device_id: device.id.clone(),
            capability,
            value,
            intent,
        })
    }

    pub async fn execute(&self, plan: &HomePlan, request_id: &str) -> Result<HomeCommandResult> {
        self.commands
            .command(
                &plan.device_id,
                plan.capability,
                plan.value.clone(),
                request_id,
            )
            .await
    }
}

/// Canonical room names come from the same catalogue, so a straight compare
/// is enough; the stem compare covers configured variants («гостиная» vs
/// «Гостиная»).
fn same_room(left: &str, right: &str) -> bool {
    let normalize = |value: &str| value.trim().to_lowercase().replace('ё', "е");
    let (left, right) = (normalize(left), normalize(right));
    left == right || home::stem(&left) == home::stem(&right)
}

/// The conclusion of a fast-path turn, before rendering.
#[derive(Debug, Clone, PartialEq)]
pub enum HomeOutcome {
    /// Executed (or accepted by a simulated backend).
    Done(String),
    /// `dry_run`: the plan, nothing was sent.
    Planned(String),
    /// home-MCP refused or failed: the core should answer instead.
    Fallthrough(Option<String>),
}

impl HomeFastPath {
    pub async fn run(
        &self,
        text: &str,
        event_room: Option<&str>,
        request_id: &str,
        dry_run: bool,
    ) -> Option<(HomeOutcome, HomePlan)> {
        let plan = self.plan(text, event_room).await?;
        if dry_run {
            return Some((HomeOutcome::Planned(plan.intent.dry_run_reply()), plan));
        }
        let reply = plan.intent.reply();
        match self.execute(&plan, request_id).await {
            Ok(result) if matches!(result.status.as_str(), "executed" | "simulated") => {
                Some((HomeOutcome::Done(reply), plan))
            }
            Ok(result) => Some((HomeOutcome::Fallthrough(result.reason), plan)),
            Err(error) => Some((HomeOutcome::Fallthrough(Some(format!("{error:#}"))), plan)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct FakeHome {
        devices: Vec<HomeDevice>,
        calls: StdMutex<Vec<(String, String, Value, String)>>,
        status: Option<String>,
    }

    #[async_trait]
    impl HomeCommands for FakeHome {
        async fn devices(&self) -> Result<Vec<HomeDevice>> {
            Ok(self.devices.clone())
        }

        async fn command(
            &self,
            device_id: &str,
            capability: &str,
            value: Value,
            request_id: &str,
        ) -> Result<HomeCommandResult> {
            self.calls.lock().unwrap().push((
                device_id.to_owned(),
                capability.to_owned(),
                value.clone(),
                request_id.to_owned(),
            ));
            Ok(HomeCommandResult {
                status: self.status.clone().unwrap_or_else(|| "executed".into()),
                simulated: false,
                reason: None,
            })
        }
    }

    fn light(id: &str, room: &str, writable: &[&str], state: Value) -> HomeDevice {
        HomeDevice {
            id: id.into(),
            room: room.into(),
            kind: "light".into(),
            aliases: Vec::new(),
            state,
            writable: writable.iter().map(|item| (*item).to_owned()).collect(),
            stale: false,
            available: true,
            error: None,
            updated_ms: 0,
        }
    }

    fn home(devices: Vec<HomeDevice>, status: Option<&str>) -> Arc<FakeHome> {
        Arc::new(FakeHome {
            devices,
            calls: StdMutex::new(Vec::new()),
            status: status.map(str::to_owned),
        })
    }

    fn path(home: Arc<FakeHome>) -> HomeFastPath {
        HomeFastPath::new(home, Duration::from_secs(60))
    }

    #[tokio::test]
    async fn resolves_a_light_by_room_and_executes_with_the_request_id() {
        let commands = home(
            vec![
                light(
                    "light_kids",
                    "детская",
                    &["on_off"],
                    json!({"on_off": false}),
                ),
                light(
                    "light_hall",
                    "гостиная",
                    &["on_off"],
                    json!({"on_off": false}),
                ),
            ],
            None,
        );
        let fast = path(commands.clone());
        let (outcome, plan) = fast
            .run("включи свет в детской", None, "req-7", false)
            .await
            .expect("planned");
        assert_eq!(outcome, HomeOutcome::Done("Включаю свет.".into()));
        assert_eq!(plan.device_id, "light_kids");
        assert_eq!(
            commands.calls.lock().unwrap().as_slice(),
            &[(
                "light_kids".into(),
                "on_off".into(),
                json!(true),
                "req-7".into()
            )]
        );
    }

    #[tokio::test]
    async fn uses_the_room_of_the_interface() {
        let commands = home(
            vec![light("light_kids", "детская", &["on_off"], json!({}))],
            None,
        );
        let fast = path(commands);
        let (outcome, _) = fast
            .run("включи свет", Some("детская"), "req-8", false)
            .await
            .unwrap();
        assert_eq!(outcome, HomeOutcome::Done("Включаю свет.".into()));
    }

    #[tokio::test]
    async fn brightness_is_relative_to_the_reported_level() {
        let commands = home(
            vec![light(
                "dimmer",
                "кухня",
                &["on_off", "brightness"],
                json!({"brightness": 34}),
            )],
            None,
        );
        let fast = path(commands.clone());
        fast.run("сделай поярче", Some("кухня"), "req-9", false)
            .await
            .unwrap();
        assert_eq!(commands.calls.lock().unwrap()[0].2, json!(54.0));
        fast.run("потемнее", Some("кухня"), "req-10", false)
            .await
            .unwrap();
        assert_eq!(commands.calls.lock().unwrap()[1].2, json!(14.0));
    }

    #[tokio::test]
    async fn refuses_ambiguous_or_unsupported_commands() {
        // Two lights in the room.
        let commands = home(
            vec![
                light("a", "кухня", &["on_off"], json!({})),
                light("b", "кухня", &["on_off"], json!({})),
            ],
            None,
        );
        assert!(
            path(commands)
                .run("включи свет", Some("кухня"), "req", false)
                .await
                .is_none()
        );
        // A light without brightness; «поярче» must not turn it on.
        let commands = home(
            vec![light("a", "кухня", &["on_off"], json!({"on_off": false}))],
            None,
        );
        assert!(
            path(commands)
                .run("сделай поярче", Some("кухня"), "req", false)
                .await
                .is_none()
        );
        // No room at all.
        assert!(
            path(home(
                vec![light("a", "кухня", &["on_off"], json!({}))],
                None
            ))
            .run("включи свет", None, "req", false)
            .await
            .is_none()
        );
    }

    #[tokio::test]
    async fn a_refusal_falls_through_to_the_core() {
        let commands = home(
            vec![light("a", "кухня", &["on_off"], json!({}))],
            Some("denied"),
        );
        let (outcome, _) = path(commands)
            .run("включи свет", Some("кухня"), "req", false)
            .await
            .unwrap();
        assert!(matches!(outcome, HomeOutcome::Fallthrough(_)));
    }

    #[tokio::test]
    async fn dry_run_plans_without_calling_the_backend() {
        let commands = home(vec![light("a", "кухня", &["on_off"], json!({}))], None);
        let (outcome, plan) = path(commands.clone())
            .run("выключи свет", Some("кухня"), "req", true)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            HomeOutcome::Planned("Проверка: выключила бы свет.".into())
        );
        assert_eq!(plan.device_id, "a");
        assert!(commands.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn recognizes_home_health_phrases() {
        assert!(looks_like_home_health("Что не так дома?"));
        assert!(looks_like_home_health("проверь дом, пожалуйста"));
        assert!(looks_like_home_health("всё ли в порядке дома"));
        assert!(!looks_like_home_health("включи свет в детской"));
    }

    #[tokio::test]
    async fn health_summary_is_read_only() {
        let mut dead = light("b", "кухня", &["on_off"], json!({}));
        dead.available = false;
        dead.error = Some("timeout".into());
        let commands = home(
            vec![
                light("a", "детская", &["on_off"], json!({"on_off": true})),
                dead,
            ],
            None,
        );
        let summary = path(commands.clone()).health_summary().await.unwrap();
        assert_eq!(
            summary,
            "Не отвечают: кухня (light). Включён свет: детская."
        );
        assert!(commands.calls.lock().unwrap().is_empty());
    }
}
