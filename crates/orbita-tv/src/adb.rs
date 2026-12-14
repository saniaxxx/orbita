//! ADB control for TVs without the Android TV Remote v2 protocol.
//!
//! This is the Rust port of the former `deploy/tv/tv-adb.py`. It keeps the
//! same commands and UI flow: power through `dumpsys power` instead of a
//! toggle, volume through `media_session`, and VK search by tapping the
//! on-screen keyboard parsed from `uiautomator dump`.

use std::{net::UdpSocket, time::Duration};

use regex::Regex;
use roxmltree::Document;
use tokio::{
    process::Command,
    time::{Instant, sleep},
};

use crate::config::TvDevice;

const VK_PACKAGE: &str = "com.vk.tv";
const VK_ACTIVITY: &str = "com.vk.tv/.presentation.base.TvMainActivity";
/// ADB over the local network answers in well under a second; the old 30 s
/// held a station turn long after the set was unreachable.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(3);
/// Wake-up budget for a set that answers only after Wake-on-LAN.
const WAKE_BUDGET: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(250);
/// How long the panel may take to report a keyevent; polling returns earlier.
const POWER_BUDGET: Duration = Duration::from_secs(2);

const KEYS: &[(&str, i32)] = &[
    ("home", 3),
    ("back", 4),
    ("up", 19),
    ("down", 20),
    ("left", 21),
    ("right", 22),
    ("ok", 23),
    ("play", 126),
    ("pause", 127),
    ("play_pause", 85),
    ("next", 87),
    ("previous", 88),
    ("stop", 86),
    ("mute", 164),
];

#[derive(Debug, Clone)]
struct UiNode {
    text: String,
    desc: String,
    resource_id: String,
    center: Option<(i32, i32)>,
}

struct Adb {
    adb: String,
    serial: String,
    host: String,
    mac: Option<String>,
    broadcast: Option<String>,
}

impl Adb {
    fn from_device(device: &TvDevice) -> Self {
        let adb = std::env::var("ADB")
            .or_else(|_| std::env::var("TV_ADB_BIN"))
            .unwrap_or_else(|_| "adb".to_owned());
        Self {
            adb,
            serial: format!("{}:{}", device.host, device.adb_port),
            host: device.host.clone(),
            mac: device.mac.clone(),
            broadcast: device.broadcast.clone(),
        }
    }

    async fn output(
        &self,
        args: &[&str],
        check: bool,
        serial: bool,
    ) -> Result<(String, String), String> {
        let mut command = Command::new(&self.adb);
        if serial {
            command.arg("-s").arg(&self.serial);
        }
        command.args(args).kill_on_drop(true);
        let output = tokio::time::timeout(COMMAND_TIMEOUT, command.output())
            .await
            .map_err(|_| format!("adb {} timed out", args.join(" ")))?
            .map_err(|error| format!("adb {}: {error}", args.join(" ")))?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if check && !output.status.success() {
            let detail = if stderr.is_empty() { &stdout } else { &stderr };
            return Err(format!(
                "adb {} failed ({}): {detail}",
                args.join(" "),
                output.status
            ));
        }
        Ok((stdout, stderr))
    }

    async fn shell(&self, args: &[&str]) -> Result<String, String> {
        let mut full = vec!["shell"];
        full.extend_from_slice(args);
        Ok(self.output(&full, true, true).await?.0)
    }

    async fn shell_allow_failure(&self, args: &[&str]) -> String {
        let mut full = vec!["shell"];
        full.extend_from_slice(args);
        self.output(&full, false, true)
            .await
            .map(|(stdout, _)| stdout)
            .unwrap_or_default()
    }

    async fn connect(&self) -> Result<(), String> {
        let (stdout, stderr) = self
            .output(&["connect", &self.serial], false, false)
            .await?;
        let text = format!("{stdout}\n{stderr}").to_lowercase();
        if !text.contains("connected") && !text.contains("already") {
            return Err(format!("adb connect failed: {stdout}{stderr}"));
        }
        self.output(&["wait-for-device"], true, true).await?;
        Ok(())
    }

    async fn power_state(&self) -> Option<bool> {
        let out = self.shell_allow_failure(&["dumpsys", "power"]).await;
        Regex::new(r"mWakefulness=(\w+)")
            .ok()?
            .captures(&out)
            .and_then(|captures| captures.get(1))
            .map(|value| value.as_str() == "Awake")
    }

    /// Poll after a keyevent and return as soon as the panel reports `want`;
    /// never longer than `POWER_BUDGET`.
    async fn wait_power(&self, want: bool) -> Option<bool> {
        let deadline = Instant::now() + POWER_BUDGET;
        loop {
            let state = self.power_state().await;
            if state == Some(want) || Instant::now() >= deadline {
                return state;
            }
            sleep(POLL).await;
        }
    }

    async fn ensure_on(&self) -> Result<(), String> {
        match self.power_state().await {
            Some(true) => return Ok(()),
            Some(false) => {
                self.shell(&["input", "keyevent", "224"]).await?;
                if self.wait_power(true).await == Some(true) {
                    return Ok(());
                }
            }
            None => {
                if self.wake_on_lan() {
                    let deadline = Instant::now() + WAKE_BUDGET;
                    while Instant::now() < deadline {
                        sleep(POLL).await;
                        let attempt = async {
                            self.connect().await?;
                            Ok::<bool, String>(self.power_state().await == Some(true))
                        };
                        if let Ok(Ok(true)) = tokio::time::timeout_at(deadline, attempt).await {
                            break;
                        }
                    }
                }
            }
        }
        if self.power_state().await != Some(true) {
            return Err("TV не включился: ADB недоступен и Wake-on-LAN не помог".to_owned());
        }
        Ok(())
    }

    fn wake_on_lan(&self) -> bool {
        let Some(mac) = &self.mac else {
            return false;
        };
        let hex = mac.replace([':', '-'], "");
        if hex.len() != 12 {
            return false;
        }
        let Ok(bytes) = (0..6)
            .map(|index| u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16))
            .collect::<Result<Vec<_>, _>>()
        else {
            return false;
        };
        let mut packet = vec![0xff_u8; 6];
        for _ in 0..16 {
            packet.extend_from_slice(&bytes);
        }
        let Ok(socket) = UdpSocket::bind("0.0.0.0:0") else {
            return false;
        };
        let _ = socket.set_broadcast(true);
        let mut sent = false;
        for target in [
            self.broadcast.as_deref().unwrap_or("255.255.255.255"),
            self.host.as_str(),
        ] {
            for port in [7_u16, 9] {
                if socket.send_to(&packet, (target, port)).is_ok() {
                    sent = true;
                }
            }
        }
        sent
    }

    async fn set_power(&self, on: bool) -> Result<String, String> {
        let current = self.power_state().await;
        if on {
            if current == Some(true) {
                return Ok("TV уже включён".to_owned());
            }
            self.ensure_on().await?;
            return Ok("TV: включён".to_owned());
        }
        if current == Some(false) {
            return Ok("TV уже выключен".to_owned());
        }
        if current.is_none() {
            return Err("не удалось подключиться к TV по ADB".to_owned());
        }
        self.shell(&["input", "keyevent", "223"]).await?;
        // A keyevent can be accepted while the panel stays awake. Returning Ok
        // here used to make the adapter speak «Выключено.» over a working TV.
        match self.wait_power(false).await {
            Some(false) => Ok("TV: выключен".to_owned()),
            Some(true) => Err("TV не выключился: остался в Awake".to_owned()),
            None => Err("TV не выключился: не удалось подтвердить состояние".to_owned()),
        }
    }

    async fn volume(&self, action: &str, level: Option<i32>) -> Result<String, String> {
        match action {
            "up" => {
                self.shell(&[
                    "cmd",
                    "media_session",
                    "volume",
                    "--stream",
                    "3",
                    "--adj",
                    "raise",
                ])
                .await?;
            }
            "down" => {
                self.shell(&[
                    "cmd",
                    "media_session",
                    "volume",
                    "--stream",
                    "3",
                    "--adj",
                    "lower",
                ])
                .await?;
            }
            "set" => {
                let Some(level) = level.filter(|level| (0..=100).contains(level)) else {
                    return Err("для set нужен уровень 0..100".to_owned());
                };
                self.shell(&[
                    "cmd",
                    "media_session",
                    "volume",
                    "--stream",
                    "3",
                    "--set",
                    &level.to_string(),
                ])
                .await?;
            }
            other => return Err(format!("volume: up, down или set N (получено {other})")),
        }
        let out = self
            .shell_allow_failure(&["cmd", "media_session", "volume", "--stream", "3", "--get"])
            .await;
        Ok(Regex::new(r"volume is (\d+) in range \[(\d+)\.\.(\d+)\]")
            .ok()
            .and_then(|regex| regex.captures(&out))
            .map(|captures| {
                format!(
                    "громкость {} из {}",
                    captures.get(1).map_or("", |value| value.as_str()),
                    captures.get(3).map_or("?", |value| value.as_str())
                )
            })
            .unwrap_or_default())
    }

    async fn state(&self) -> Result<String, String> {
        let on = self.power_state().await;
        let volume = self
            .shell_allow_failure(&["cmd", "media_session", "volume", "--stream", "3", "--get"])
            .await;
        let volume_text = Regex::new(r"volume is (\d+) in range \[(\d+)\.\.(\d+)\]")
            .ok()
            .and_then(|regex| regex.captures(&volume))
            .map(|captures| {
                format!(
                    "{}/{}",
                    captures.get(1).map_or("?", |value| value.as_str()),
                    captures.get(3).map_or("?", |value| value.as_str())
                )
            })
            .unwrap_or_else(|| "?".to_owned());
        let session = self
            .shell_allow_failure(&["dumpsys", "media_session"])
            .await;
        let playing =
            session.contains("state=3") && session.contains(&format!("package={VK_PACKAGE}"));
        Ok(format!(
            "экран={} громкость={volume_text} vk_playing={playing}",
            if on == Some(true) {
                "включён"
            } else {
                "выключен"
            }
        ))
    }

    async fn dump_ui(&self) -> Result<Vec<UiNode>, String> {
        self.shell(&["uiautomator", "dump", "/sdcard/window.xml"])
            .await?;
        let xml = self.shell(&["cat", "/sdcard/window.xml"]).await?;
        parse_ui(&xml)
    }

    async fn tap(&self, node: &UiNode) -> Result<bool, String> {
        let Some((x, y)) = node.center else {
            return Ok(false);
        };
        self.shell(&["input", "tap", &x.to_string(), &y.to_string()])
            .await?;
        Ok(true)
    }

    async fn tap_text(&self, nodes: &[UiNode], text: &str) -> Result<bool, String> {
        let Some(node) = find_text(nodes, text) else {
            return Ok(false);
        };
        self.tap(node).await
    }

    async fn open_search(&self) -> Result<(), String> {
        let nodes = self.dump_ui().await?;
        let node = nodes.iter().find(|node| {
            node.desc.to_lowercase().contains("введите запрос")
                || node.resource_id.ends_with("_SEARCH")
        });
        if let Some(node) = node
            && self.tap(node).await?
        {
            sleep(Duration::from_millis(1500)).await;
            return Ok(());
        }
        self.shell(&["input", "tap", "72", "168"]).await?;
        sleep(Duration::from_millis(1500)).await;
        Ok(())
    }

    async fn clear_search(&self, nodes: &[UiNode]) -> Result<(), String> {
        if self.tap_text(nodes, "Очистить").await? {
            sleep(Duration::from_millis(500)).await;
            return Ok(());
        }
        self.shell(&["input", "keyevent", "123"]).await?;
        for _ in 0..80 {
            self.shell(&["input", "keyevent", "67"]).await?;
        }
        sleep(Duration::from_millis(500)).await;
        Ok(())
    }

    async fn type_query(&self, nodes: &[UiNode], query: &str) -> Result<(), String> {
        for character in query.to_uppercase().chars() {
            if character == ' ' {
                if !self.tap_text(nodes, "Пробел").await? {
                    self.shell(&["input", "keyevent", "62"]).await?;
                }
                sleep(Duration::from_millis(250)).await;
                continue;
            }
            let text = character.to_string();
            let node = find_text(nodes, &text)
                .or_else(|| find_text(nodes, &text.to_lowercase()))
                .ok_or_else(|| format!("клавиша {text:?} не найдена на экранной клавиатуре"))?;
            if !self.tap(node).await? {
                return Err(format!("не удалось нажать клавишу {text:?}"));
            }
            sleep(Duration::from_millis(250)).await;
        }
        let _ = self.tap_text(nodes, "Поиск").await?;
        sleep(Duration::from_secs(3)).await;
        Ok(())
    }

    async fn vk_play(&self, query: &str) -> Result<String, String> {
        let query = query.trim();
        if query.is_empty() {
            return Err("пустой поисковый запрос".to_owned());
        }
        self.ensure_on().await?;
        self.connect().await?;
        self.shell(&["am", "force-stop", VK_PACKAGE]).await?;
        self.shell(&["am", "start", "-n", VK_ACTIVITY]).await?;
        sleep(Duration::from_secs(3)).await;
        self.open_search().await?;
        let nodes = self.dump_ui().await?;
        self.clear_search(&nodes).await?;
        self.type_query(&nodes, query).await?;
        let nodes = self.dump_ui().await?;
        let (title, node) = result_title(&nodes, query)
            .ok_or_else(|| format!("результаты по запросу {query:?} не найдены"))?;
        self.tap(node).await?;
        sleep(Duration::from_millis(500)).await;
        self.shell(&["input", "keyevent", "23"]).await?;
        sleep(Duration::from_secs(4)).await;
        let session = self
            .shell_allow_failure(&["dumpsys", "media_session"])
            .await;
        if !session.contains(&format!("package={VK_PACKAGE}")) || !session.contains("state=3") {
            return Err(format!("видео не перешло в play: {title}"));
        }
        Ok(format!("VK: играет «{title}»"))
    }
}

pub async fn run(device: &TvDevice, args: &[&str]) -> Result<String, String> {
    let command = args.first().copied().unwrap_or_default();
    let adb = Adb::from_device(device);

    if command == "power" && args.get(1).copied() == Some("on") {
        return adb.set_power(true).await;
    }

    if let Err(error) = adb.connect().await {
        if command == "state" {
            return Ok("экран=выключен_или_недоступен громкость=? vk_playing=False".to_owned());
        }
        return Err(error);
    }

    match command {
        "state" => adb.state().await,
        "power" => match args.get(1).copied() {
            Some("on") => adb.set_power(true).await,
            Some("off") => adb.set_power(false).await,
            _ => Err("power: on или off".to_owned()),
        },
        "volume" => {
            let level = args.get(2).and_then(|value| value.parse().ok());
            adb.volume(args.get(1).copied().unwrap_or_default(), level)
                .await
        }
        "key" => {
            let name = args.get(1).copied().unwrap_or_default();
            let Some((_, code)) = KEYS.iter().find(|(key, _)| *key == name) else {
                return Err(format!("неизвестная клавиша {name}"));
            };
            adb.shell(&["input", "keyevent", &code.to_string()]).await?;
            Ok(String::new())
        }
        "vk-play" => adb.vk_play(args.get(1).copied().unwrap_or_default()).await,
        other => Err(format!("неизвестная ADB-команда {other}")),
    }
}

fn parse_ui(xml: &str) -> Result<Vec<UiNode>, String> {
    let document = Document::parse(xml).map_err(|error| format!("uiautomator XML: {error}"))?;
    let bounds_regex = Regex::new(r"\[(\d+),(\d+)\]\[(\d+),(\d+)\]")
        .map_err(|error| format!("bounds regex: {error}"))?;
    Ok(document
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "node")
        .map(|node| {
            let bounds = node.attribute("bounds").unwrap_or_default();
            let center = bounds_regex.captures(bounds).and_then(|captures| {
                let left = captures.get(1)?.as_str().parse::<i32>().ok()?;
                let top = captures.get(2)?.as_str().parse::<i32>().ok()?;
                let right = captures.get(3)?.as_str().parse::<i32>().ok()?;
                let bottom = captures.get(4)?.as_str().parse::<i32>().ok()?;
                Some(((left + right) / 2, (top + bottom) / 2))
            });
            UiNode {
                text: node.attribute("text").unwrap_or_default().to_owned(),
                desc: node
                    .attribute("content-desc")
                    .unwrap_or_default()
                    .to_owned(),
                resource_id: node.attribute("resource-id").unwrap_or_default().to_owned(),
                center,
            }
        })
        .collect())
}

fn find_text<'a>(nodes: &'a [UiNode], text: &str) -> Option<&'a UiNode> {
    let wanted = text.to_lowercase();
    nodes
        .iter()
        .find(|node| node.text.trim().to_lowercase() == wanted)
}

fn result_title<'a>(nodes: &'a [UiNode], query: &str) -> Option<(String, &'a UiNode)> {
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .filter(|token| token.chars().count() > 2)
        .map(str::to_owned)
        .collect();
    for node in nodes {
        let text = node.text.trim();
        let folded = text.to_lowercase();
        if text.chars().count() < 8 || !tokens.iter().any(|token| folded.contains(token)) {
            continue;
        }
        if matches!(
            folded.as_str(),
            "видео" | "каналы" | "плейлисты" | "трансляции" | "новые"
        ) {
            continue;
        }
        let Some((_, y)) = node.center else {
            continue;
        };
        if y < 500 {
            continue;
        }
        return Some((text.to_owned(), node));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const XML: &str = r#"<hierarchy>
      <node text="Видео" bounds="[0,0][100,100]"/>
      <node text="Шериф Лабрадор" bounds="[100,600][500,800]"/>
      <node text="Очистить" bounds="[10,20][30,40]"/>
    </hierarchy>"#;

    #[test]
    fn parses_nodes_and_bounds() {
        let nodes = parse_ui(XML).unwrap();
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[1].center, Some((300, 700)));
        assert!(find_text(&nodes, "очистить").is_some());
    }

    #[test]
    fn finds_a_result_below_the_search_box() {
        let nodes = parse_ui(XML).unwrap();
        assert_eq!(
            result_title(&nodes, "шериф лабрадор").map(|(title, _)| title),
            Some("Шериф Лабрадор".to_owned())
        );
    }

    #[test]
    fn rejects_a_result_above_the_grid() {
        let nodes = parse_ui(
            r#"<hierarchy><node text="Шериф Лабрадор" bounds="[0,0][500,400]"/></hierarchy>"#,
        )
        .unwrap();
        assert!(result_title(&nodes, "шериф").is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn power_off_is_not_ok_when_the_state_stays_unknown() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("orbita-adb-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("adb");
        // The first dumpsys reports Awake; polls after keyevent 223 return
        // no wakefulness, as on a slow or half-answering set.
        let body = format!(
            "#!/bin/sh\ncase \"$*\" in\n  *\"dumpsys power\"*)\n    n=$(cat \"{dir}/count\" 2>/dev/null || echo 0)\n    n=$((n + 1))\n    echo \"$n\" > \"{dir}/count\"\n    if [ \"$n\" -eq 1 ]; then echo \"mWakefulness=Awake\"; else echo \"power state unavailable\"; fi\n    ;;\n  *) echo ok ;;\nesac\n",
            dir = dir.display()
        );
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let adb = Adb {
            adb: script.to_string_lossy().into_owned(),
            serial: "127.0.0.1:5555".to_owned(),
            host: "127.0.0.1".to_owned(),
            mac: None,
            broadcast: None,
        };
        let result = adb.set_power(false).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            result.is_err(),
            "unknown power state must not be reported as turned off: {result:?}"
        );
    }
}
