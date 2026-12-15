//! Home commands from the catalogue (D-39, D-28, D-29).
//!
//! `commands.json` turns a phrase into a kind, a capability and a value; the
//! home-MCP catalogue gives the devices. Every addressed device gets the
//! command; a phrase that is not a command returns `None` and goes to the
//! agent.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use async_trait::async_trait;
use orbita_intents::catalogue::{Catalogue, Command, CommandValue, Device};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{sync::Mutex, task::JoinSet};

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
    /// Lamp or side name; `None` is the main light of the room.
    #[serde(default)]
    pub name: Option<String>,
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

/// The conclusion of a home command, before rendering.
#[derive(Debug, Clone, PartialEq)]
pub enum HomeOutcome {
    /// Every device accepted the command.
    Done(String),
    /// `dry_run`: what would happen, nothing was sent.
    Planned(String),
    /// No device, or some devices did not accept the command.
    Failed(String),
}

pub struct HomeFastPath {
    commands: Arc<dyn HomeCommands>,
    catalogue: Arc<Catalogue>,
    ttl: Duration,
    cache: Mutex<Option<(Instant, Vec<HomeDevice>)>>,
}

impl HomeFastPath {
    pub fn new(commands: Arc<dyn HomeCommands>, catalogue: Arc<Catalogue>, ttl: Duration) -> Self {
        Self {
            commands,
            catalogue,
            ttl,
            cache: Mutex::new(None),
        }
    }

    /// The home-MCP catalogue, cached for the configured TTL.
    pub async fn devices(&self) -> Result<Vec<HomeDevice>> {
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

    /// Parse, resolve and execute a home command. `None`: not a command.
    pub async fn run(
        &self,
        text: &str,
        station_room: Option<&str>,
        request_id: &str,
        dry_run: bool,
    ) -> Option<HomeOutcome> {
        let devices = match self.devices().await {
            Ok(devices) => devices,
            Err(error) => {
                tracing::warn!(error = format!("{error:#}"), "home devices unavailable");
                return None;
            }
        };
        let view: Vec<Device<'_>> = devices.iter().map(device_view).collect();
        let command = self.catalogue.parse(text, station_room, &view)?;
        Some(
            self.run_command(&command, &devices, request_id, dry_run)
                .await,
        )
    }

    /// Execute a parsed home command against the devices it addresses.
    pub async fn run_command(
        &self,
        command: &Command,
        devices: &[HomeDevice],
        request_id: &str,
        dry_run: bool,
    ) -> HomeOutcome {
        let view: Vec<Device<'_>> = devices.iter().map(device_view).collect();
        let targets = self.catalogue.targets(command, &view);
        let ids: Vec<&str> = targets.iter().map(|device| device.id).collect();
        tracing::info!(
            kind = %command.kind,
            capability = %command.capability,
            value = ?command.value,
            room = command.room.as_deref().unwrap_or(""),
            devices = ?ids,
            dry_run,
            "home command"
        );
        if targets.is_empty() {
            return HomeOutcome::Failed("Не нашла такое устройство.".to_owned());
        }
        if dry_run {
            return HomeOutcome::Planned(format!("Проверка: {}", command.reply));
        }

        let mut tasks = JoinSet::new();
        let several = targets.len() > 1;
        for target in &targets {
            let device = devices
                .iter()
                .find(|device| device.id == target.id)
                .expect("target comes from devices");
            let Some(value) = command_value(device, &command.capability, &command.value) else {
                tasks.spawn(std::future::ready((device.id.clone(), false)));
                continue;
            };
            let commands = Arc::clone(&self.commands);
            let id = device.id.clone();
            let capability = command.capability.clone();
            let request_id = if several {
                format!("{request_id}:{id}")
            } else {
                request_id.to_owned()
            };
            tasks.spawn(async move {
                let accepted = match commands.command(&id, &capability, value, &request_id).await {
                    Ok(result) => matches!(result.status.as_str(), "executed" | "simulated"),
                    Err(error) => {
                        tracing::warn!(device = %id, error = format!("{error:#}"), "home command failed");
                        false
                    }
                };
                (id, accepted)
            });
        }
        let mut accepted = 0;
        let mut failed = Vec::new();
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((_, true)) => accepted += 1,
                Ok((id, false)) => failed.push(id),
                Err(error) => failed.push(format!("task: {error}")),
            }
        }
        if failed.is_empty() {
            return HomeOutcome::Done(command.reply.clone());
        }
        tracing::warn!(failed = ?failed, accepted, "home command not accepted");
        HomeOutcome::Failed(if accepted == 0 {
            "Не получилось.".to_owned()
        } else {
            "Не все устройства ответили.".to_owned()
        })
    }
}

pub fn device_view(device: &HomeDevice) -> Device<'_> {
    Device {
        id: &device.id,
        room: &device.room,
        kind: &device.kind,
        name: device.name.as_deref(),
        aliases: &device.aliases,
    }
}

/// The value to send, or `None` when the device cannot take the command: no
/// such writable capability, or no current value to step from.
fn command_value(device: &HomeDevice, capability: &str, value: &CommandValue) -> Option<Value> {
    if !device.writable.iter().any(|item| item == capability) {
        return None;
    }
    match value {
        CommandValue::Set(value) => Some(value.clone()),
        CommandValue::Step(step) => {
            let current = device.state.get(capability).and_then(Value::as_f64)?;
            Some(json!((current + step).clamp(1.0, 100.0)))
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
            name: None,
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
        let catalogue = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/home/commands.json"
        );
        HomeFastPath::new(
            home,
            Arc::new(Catalogue::from_path(catalogue).unwrap()),
            Duration::from_secs(60),
        )
    }

    fn calls(home: &FakeHome) -> Vec<(String, String, Value, String)> {
        let mut calls = home.calls.lock().unwrap().clone();
        calls.sort_by(|left, right| left.0.cmp(&right.0));
        calls
    }

    fn bedroom() -> Vec<HomeDevice> {
        let mut lamp = light("lamp", "спальня", &["on_off"], json!({"on_off": false}));
        lamp.name = Some("прикроватный 1".into());
        vec![
            light("top", "спальня", &["on_off"], json!({"on_off": false})),
            lamp,
            light(
                "kids",
                "детская",
                &["on_off", "brightness"],
                json!({"brightness": 50}),
            ),
        ]
    }

    #[tokio::test]
    async fn room_light_switches_the_main_light_with_the_request_id() {
        let commands = home(bedroom(), None);
        let outcome = path(commands.clone())
            .run("включи свет в спальне", None, "req-1", false)
            .await;
        assert_eq!(outcome, Some(HomeOutcome::Done("Включаю свет.".into())));
        assert_eq!(
            calls(&commands),
            [("top".into(), "on_off".into(), json!(true), "req-1".into())]
        );
    }

    #[tokio::test]
    async fn all_lights_of_the_room_get_the_command() {
        let commands = home(bedroom(), None);
        let outcome = path(commands.clone())
            .run("выключи весь свет в спальне", None, "req-2", false)
            .await;
        assert_eq!(
            outcome,
            Some(HomeOutcome::Done("Выключаю весь свет.".into()))
        );
        let calls = calls(&commands);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, "lamp");
        assert_eq!(calls[0].3, "req-2:lamp");
    }

    #[tokio::test]
    async fn brightness_steps_from_the_reported_level_in_the_station_room() {
        let commands = home(bedroom(), None);
        let outcome = path(commands.clone())
            .run("сделай поярче", Some("детская"), "req-3", false)
            .await;
        assert_eq!(outcome, Some(HomeOutcome::Done("Делаю светлее.".into())));
        assert_eq!(calls(&commands)[0].2, json!(70.0));
    }

    #[tokio::test]
    async fn a_rejected_command_is_reported_not_confirmed() {
        let commands = home(bedroom(), Some("rejected"));
        let outcome = path(commands.clone())
            .run("включи свет в спальне", None, "req-4", false)
            .await;
        assert_eq!(outcome, Some(HomeOutcome::Failed("Не получилось.".into())));
    }

    #[tokio::test]
    async fn not_a_command_and_dry_run() {
        let commands = home(bedroom(), None);
        let fast = path(commands.clone());
        assert_eq!(fast.run("расскажи сказку", None, "r", false).await, None);
        assert_eq!(fast.run("свет включён?", None, "r", false).await, None);
        assert_eq!(
            fast.run("выключи прикроватный 1", None, "r", true).await,
            Some(HomeOutcome::Planned("Проверка: Выключаю свет.".into()))
        );
        assert_eq!(
            fast.run("открой дверь", Some("спальня"), "r", false).await,
            Some(HomeOutcome::Failed("Не нашла такое устройство.".into()))
        );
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
