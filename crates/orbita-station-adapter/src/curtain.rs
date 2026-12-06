//! Fast path for Dooya curtains (D-27).
//!
//! The parser lives in `orbita-intents::curtain`; this module resolves its
//! target against the home-MCP catalogue and publishes positions through the
//! same `home_command` tool as lights. Positions are slow (10–15 s), so the
//! capabilities are configured with `ack: false`: the command is accepted
//! after publish and the driver reports the final position later.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use orbita_intents::curtain::{self, CurtainAction, CurtainIntent, CurtainSide, CurtainTarget};
use serde_json::json;
use tokio::sync::Mutex;

use crate::home::{HomeCommandResult, HomeCommands, HomeDevice};

pub struct CurtainFastPath {
    commands: Arc<dyn HomeCommands>,
    ttl: Duration,
    cache: Mutex<Option<(Instant, Vec<HomeDevice>)>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CurtainOutcome {
    Done(String),
    Planned(String),
    /// Some motors accepted the command, some did not.
    Partial(String),
    /// No unambiguous curtain target or the catalogue is unavailable.
    Fallthrough(Option<String>),
}

impl CurtainFastPath {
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

    pub async fn run(
        &self,
        text: &str,
        event_room: Option<&str>,
        request_id: &str,
        dry_run: bool,
    ) -> Option<CurtainOutcome> {
        if !curtain::looks_like_curtain(text) {
            return None;
        }
        let devices = match self.devices().await {
            Ok(devices) => devices,
            Err(error) => {
                return Some(CurtainOutcome::Fallthrough(Some(format!("{error:#}"))));
            }
        };
        let rooms = curtain_rooms(&devices);
        let intent = curtain::parse(text, event_room, &rooms)?;
        let targets = resolve(&devices, &intent)?;
        if targets.is_empty() {
            return None;
        }
        if dry_run {
            return Some(CurtainOutcome::Planned(intent.dry_run_reply()));
        }

        let (capability, value) = match intent.action {
            CurtainAction::Open => ("position", json!(100)),
            CurtainAction::Close => ("position", json!(0)),
            CurtainAction::Position(level) => ("position", json!(level)),
            CurtainAction::Stop => ("stop", json!(true)),
        };
        let mut accepted = 0;
        let mut failures = Vec::new();
        for device in targets {
            if !device.writable.iter().any(|item| item == capability) {
                failures.push(format!("{}: нет {}", device.id, capability));
                continue;
            }
            let request_id = format!("{request_id}:{}", device.id);
            match self
                .commands
                .command(&device.id, capability, value.clone(), &request_id)
                .await
            {
                Ok(result) if is_accepted(&result) => accepted += 1,
                Ok(result) => failures.push(format!(
                    "{}: {}",
                    device.id,
                    result.reason.unwrap_or(result.status)
                )),
                Err(error) => failures.push(format!("{}: {error:#}", device.id)),
            }
        }

        if failures.is_empty() {
            return Some(CurtainOutcome::Done(intent.reply()));
        }
        Some(CurtainOutcome::Partial(if accepted == 0 {
            "Не получилось управлять шторами.".to_owned()
        } else {
            "Некоторые шторы не приняли команду.".to_owned()
        }))
    }
}

fn is_accepted(result: &HomeCommandResult) -> bool {
    matches!(result.status.as_str(), "executed" | "simulated")
}

fn curtain_rooms(devices: &[HomeDevice]) -> Vec<&str> {
    let mut rooms: Vec<&str> = Vec::new();
    for room in devices
        .iter()
        .filter(|device| device.kind == "curtain")
        .map(|device| device.room.as_str())
    {
        rooms.push(room);
        // The station is bound to «гостиная», the Dooya devices live in
        // «зал»; they are the same room for voice.
        if room == "зал" {
            rooms.push("гостиная");
        } else if room == "гостиная" {
            rooms.push("зал");
        }
    }
    rooms.sort_unstable();
    rooms.dedup();
    rooms
}

fn resolve<'a>(devices: &'a [HomeDevice], intent: &CurtainIntent) -> Option<Vec<&'a HomeDevice>> {
    let curtains: Vec<&HomeDevice> = devices
        .iter()
        .filter(|device| device.kind == "curtain")
        .collect();
    let selected = match &intent.target {
        CurtainTarget::All => curtains,
        CurtainTarget::Room(room) => curtains
            .into_iter()
            .filter(|device| same_room(&device.room, room))
            .collect(),
        CurtainTarget::Side { room, side } => curtains
            .into_iter()
            .filter(|device| same_room(&device.room, room) && has_side(device, *side))
            .collect(),
    };
    (!selected.is_empty()).then_some(selected)
}

fn has_side(device: &HomeDevice, side: CurtainSide) -> bool {
    let stems: &[&str] = match side {
        CurtainSide::Left => &["левая", "левой", "левый", "слева"],
        CurtainSide::Right => &["правая", "правой", "правый", "справа"],
    };
    device.aliases.iter().any(|alias| {
        let alias = alias.to_lowercase();
        stems.iter().any(|stem| alias.contains(stem))
    })
}

/// Canonical room names come from the same catalogue; the stem compare covers
/// configured variants like «зал» / «зале».
fn same_room(left: &str, right: &str) -> bool {
    let normalize = |value: &str| value.trim().to_lowercase().replace('ё', "е");
    let (left, right) = (normalize(left), normalize(right));
    if left == right || orbita_intents::home::stem(&left) == orbita_intents::home::stem(&right) {
        return true;
    }
    matches!(
        (left.as_str(), right.as_str()),
        ("зал", "гостиная") | ("гостиная", "зал")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::Mutex as StdMutex;

    #[derive(Default)]
    struct FakeHome {
        devices: Vec<HomeDevice>,
        calls: StdMutex<Vec<(String, String, Value, String)>>,
    }

    #[async_trait::async_trait]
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
                value,
                request_id.to_owned(),
            ));
            Ok(HomeCommandResult {
                status: "executed".into(),
                simulated: false,
                reason: None,
            })
        }
    }

    fn curtain(id: &str, room: &str, alias: &str) -> HomeDevice {
        HomeDevice {
            id: id.into(),
            room: room.into(),
            kind: "curtain".into(),
            aliases: vec![alias.into()],
            state: json!({"position": 50}),
            writable: vec!["position".into(), "stop".into()],
            stale: false,
            available: true,
            error: None,
            updated_ms: 0,
        }
    }

    fn home() -> Arc<FakeHome> {
        Arc::new(FakeHome {
            devices: vec![
                curtain("dooya_0x0101", "спальня", "штора в спальне"),
                curtain("dooya_0x0201", "детская", "штора в детской"),
                curtain("dooya_0x0401", "зал", "левая штора в зале"),
                curtain("dooya_0x0402", "зал", "правая штора в зале"),
            ],
            calls: StdMutex::new(Vec::new()),
        })
    }

    fn path(commands: Arc<FakeHome>) -> CurtainFastPath {
        CurtainFastPath::new(commands, Duration::from_secs(60))
    }

    #[tokio::test]
    async fn opens_both_hall_motors_with_unique_request_ids() {
        let commands = home();
        let fast = path(commands.clone());
        let outcome = fast
            .run("открой шторы в зале", None, "req-1", false)
            .await
            .unwrap();
        assert_eq!(outcome, CurtainOutcome::Done("Открываю шторы.".into()));
        let calls = commands.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].1, "position");
        assert_eq!(calls[0].2, json!(100));
        assert_eq!(calls[0].3, "req-1:dooya_0x0401");
        assert_eq!(calls[1].3, "req-1:dooya_0x0402");
    }

    #[tokio::test]
    async fn targets_one_side_or_all() {
        let commands = home();
        let fast = path(commands.clone());
        fast.run("закрой левую штору в зале", None, "req-2", false)
            .await
            .unwrap();
        assert_eq!(commands.calls.lock().unwrap().len(), 1);
        assert_eq!(commands.calls.lock().unwrap()[0].0, "dooya_0x0401");

        fast.run("останови все шторы", None, "req-3", false)
            .await
            .unwrap();
        let calls = commands.calls.lock().unwrap();
        assert_eq!(calls.len(), 5);
        assert!(calls.iter().skip(1).all(|call| call.1 == "stop"));
    }

    #[tokio::test]
    async fn station_room_gostinaya_maps_to_the_hall() {
        let commands = home();
        let fast = path(commands.clone());
        let outcome = fast
            .run("открой шторы", Some("гостиная"), "req-room", false)
            .await
            .unwrap();
        assert_eq!(outcome, CurtainOutcome::Done("Открываю шторы.".into()));
        let calls = commands.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls.iter().all(|call| call.0.starts_with("dooya_0x040")));
    }

    #[tokio::test]
    async fn dry_run_has_no_side_effects() {
        let commands = home();
        let fast = path(commands.clone());
        let outcome = fast
            .run("шторы в спальне на 30", None, "req-4", true)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            CurtainOutcome::Planned("Проверка: поставила бы шторы на 30%.".into())
        );
        assert!(commands.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn ambiguous_phrases_fall_through() {
        let fast = path(home());
        assert!(
            fast.run("открой шторы", None, "req-5", false)
                .await
                .is_none()
        );
        assert!(
            fast.run("открой шторы в зале и спальне", None, "req-6", false)
                .await
                .is_none()
        );
        assert!(
            fast.run("выключи свет", None, "req-7", false)
                .await
                .is_none()
        );
    }
}
