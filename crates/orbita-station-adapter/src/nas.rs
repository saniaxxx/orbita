//! Voice control of the NAS — the Proxmox host at `192.168.250.20`.
//!
//! The adapter treats it like any other deterministic device (D-25, D-27):
//! «включи NAS» sends Wake-on-LAN, «статус NAS» probes the Proxmox web port,
//! and «выключи NAS» asks for a spoken confirmation before running
//! `sync; systemctl poweroff` over SSH. The core never sees these phrases.
//!
//! The readiness probe is a TCP connect to the Proxmox UI (`:8006`): a
//! powered-off box refuses or times out, which both mean «off». A magic
//! packet goes to the broadcast address; power-off uses a root SSH key with
//! `BatchMode=yes`, so a missing key or missing `authorized_keys` entry fails
//! with an actionable error instead of a password prompt.

use std::{
    collections::HashMap,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tokio::{
    net::{TcpStream, UdpSocket},
    process::Command,
    time::timeout,
};

pub const DEFAULT_HOST: &str = "192.168.250.20";
pub const DEFAULT_MAC: &str = "00:d0:b4:03:0f:b7";
pub const DEFAULT_BROADCAST: &str = "192.168.250.255";
pub const DEFAULT_WOL_PORT: u16 = 9;
pub const DEFAULT_SSH_USER: &str = "root";
pub const DEFAULT_SSH_KEY: &str = "/root/.ssh/nas_ed25519";
pub const DEFAULT_PROXMOX_PORT: u16 = 8006;
pub const DEFAULT_CONFIRM_TTL_SECS: u64 = 30;

/// A powered-off NAS neither answers the SYN nor refuses it quickly; two
/// seconds is above the LAN round trip and below a voice-turn budget.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// Poweroff closes the SSH session. The hard cap covers `sync` on a busy box.
const SSH_TIMEOUT: Duration = Duration::from_secs(30);
const SSH_CONNECT_TIMEOUT_SECS: u64 = 5;
const MAGIC_PACKET_LEN: usize = 102;
const MAC_LEN: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NasConfig {
    pub host: String,
    pub mac: [u8; MAC_LEN],
    pub broadcast: String,
    pub wol_port: u16,
    pub ssh_user: String,
    pub ssh_key: PathBuf,
    pub proxmox_port: u16,
    pub confirm_ttl: Duration,
}

impl Default for NasConfig {
    fn default() -> Self {
        Self {
            host: DEFAULT_HOST.into(),
            mac: parse_mac(DEFAULT_MAC).expect("the default MAC is valid"),
            broadcast: DEFAULT_BROADCAST.into(),
            wol_port: DEFAULT_WOL_PORT,
            ssh_user: DEFAULT_SSH_USER.into(),
            ssh_key: PathBuf::from(DEFAULT_SSH_KEY),
            proxmox_port: DEFAULT_PROXMOX_PORT,
            confirm_ttl: Duration::from_secs(DEFAULT_CONFIRM_TTL_SECS),
        }
    }
}

impl NasConfig {
    /// Configuration from the environment; every value has a stand default,
    /// so only a malformed MAC or port fails startup.
    pub fn from_env() -> Result<Self> {
        let default = Self::default();
        let mac = orbita_core::env_or("NAS_MAC", DEFAULT_MAC);
        let mac =
            parse_mac(&mac).with_context(|| format!("NAS_MAC {mac:?} is not a MAC address"))?;
        let confirm_ttl: u64 =
            orbita_core::env_parse("NAS_CONFIRM_TTL_SECS", DEFAULT_CONFIRM_TTL_SECS)
                .map_err(anyhow::Error::msg)?;
        Ok(Self {
            host: orbita_core::env_or("NAS_HOST", DEFAULT_HOST),
            mac,
            broadcast: orbita_core::env_or("NAS_BROADCAST", DEFAULT_BROADCAST),
            wol_port: orbita_core::env_parse("NAS_WOL_PORT", DEFAULT_WOL_PORT)
                .map_err(anyhow::Error::msg)?,
            ssh_user: orbita_core::env_or("NAS_SSH_USER", DEFAULT_SSH_USER),
            ssh_key: PathBuf::from(orbita_core::env_or("NAS_SSH_KEY", DEFAULT_SSH_KEY)),
            proxmox_port: orbita_core::env_parse("NAS_PROXMOX_PORT", default.proxmox_port)
                .map_err(anyhow::Error::msg)?,
            confirm_ttl: Duration::from_secs(confirm_ttl),
        })
    }
}

/// `00:d0:b4:03:0f:b7` (or with dashes) → six bytes.
pub fn parse_mac(mac: &str) -> Option<[u8; MAC_LEN]> {
    let parts: Vec<&str> = mac.split([':', '-']).collect();
    if parts.len() != MAC_LEN {
        return None;
    }
    let mut bytes = [0u8; MAC_LEN];
    for (slot, part) in bytes.iter_mut().zip(parts) {
        if part.len() != 2 {
            return None;
        }
        *slot = u8::from_str_radix(part, 16).ok()?;
    }
    Some(bytes)
}

/// Wake-on-LAN: six `0xff` bytes followed by the MAC sixteen times.
pub fn magic_packet(mac: [u8; MAC_LEN]) -> [u8; MAGIC_PACKET_LEN] {
    let mut packet = [0u8; MAGIC_PACKET_LEN];
    packet[..MAC_LEN].fill(0xff);
    for chunk in packet[MAC_LEN..].as_chunks_mut::<MAC_LEN>().0 {
        chunk.copy_from_slice(&mac);
    }
    packet
}

/// The network side of the NAS, behind a trait so tests never touch it.
#[async_trait]
pub trait NasBackend: Send + Sync {
    /// `true` when the Proxmox web UI accepts a TCP connection.
    async fn status(&self) -> bool;
    /// Send a Wake-on-LAN magic packet to the broadcast address.
    async fn power_on(&self) -> Result<()>;
    /// Run `sync; systemctl poweroff` over SSH.
    async fn power_off(&self) -> Result<()>;
}

/// Real network backend: TCP probe, UDP broadcast, SSH poweroff.
pub struct SystemNas {
    config: NasConfig,
}

impl SystemNas {
    pub fn new(config: NasConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl NasBackend for SystemNas {
    async fn status(&self) -> bool {
        let address = (self.config.host.as_str(), self.config.proxmox_port);
        matches!(
            timeout(STATUS_TIMEOUT, TcpStream::connect(address)).await,
            Ok(Ok(_))
        )
    }

    async fn power_on(&self) -> Result<()> {
        let socket = UdpSocket::bind(("0.0.0.0", 0))
            .await
            .context("binding the Wake-on-LAN socket")?;
        socket
            .set_broadcast(true)
            .context("enabling UDP broadcast for Wake-on-LAN")?;
        let packet = magic_packet(self.config.mac);
        let target = (self.config.broadcast.as_str(), self.config.wol_port);
        let sent = socket.send_to(&packet, target).await.with_context(|| {
            format!(
                "sending Wake-on-LAN to {}:{}",
                self.config.broadcast, self.config.wol_port
            )
        })?;
        if sent != packet.len() {
            bail!(
                "Wake-on-LAN sent {sent} of {} bytes to {}:{}",
                packet.len(),
                self.config.broadcast,
                self.config.wol_port
            );
        }
        Ok(())
    }

    async fn power_off(&self) -> Result<()> {
        if !self.config.ssh_key.exists() {
            bail!(
                "NAS SSH key {} is missing; generate `orbita-nas` and add its public key \
                 to {}@{}:/root/.ssh/authorized_keys",
                self.config.ssh_key.display(),
                self.config.ssh_user,
                self.config.host
            );
        }
        let mut command = Command::new("ssh");
        command
            .arg("-i")
            .arg(&self.config.ssh_key)
            .arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-o")
            .arg(format!("ConnectTimeout={SSH_CONNECT_TIMEOUT_SECS}"))
            .arg("-o")
            .arg("ServerAliveInterval=5")
            .arg("-o")
            .arg("ServerAliveCountMax=2")
            .arg(format!("{}@{}", self.config.ssh_user, self.config.host))
            .arg("sync; systemctl poweroff")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command
            .spawn()
            .context("starting ssh for the NAS poweroff")?;
        match timeout(SSH_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if access_failure(&stderr) {
                    bail!(
                        "SSH access to {}@{} failed: {}. Add the orbita-nas public key \
                         to /root/.ssh/authorized_keys on the NAS",
                        self.config.ssh_user,
                        self.config.host,
                        stderr.trim()
                    );
                }
                if output.status.success() || output.status.code() == Some(255) {
                    // The host closes the connection while powering off, which
                    // ssh reports as 255. Access failures were caught above.
                    Ok(())
                } else {
                    bail!(
                        "ssh poweroff exited with {}: {}",
                        output.status,
                        stderr.trim()
                    )
                }
            }
            Ok(Err(error)) => Err(error).context("running ssh for the NAS poweroff"),
            Err(_) => {
                // The command was sent and the box stopped answering; that is
                // exactly what a successful poweroff looks like.
                tracing::warn!("ssh poweroff timed out; treating it as accepted");
                Ok(())
            }
        }
    }
}

/// stderr signatures of «the key is not installed» or «the host is unreachable»,
/// as opposed to the remote closing the session after `poweroff`.
fn access_failure(stderr: &str) -> bool {
    let stderr = stderr.to_lowercase();
    [
        "permission denied",
        "host key verification failed",
        "no route to host",
        "connection refused",
        "network is unreachable",
        "could not resolve hostname",
        "connection timed out",
    ]
    .iter()
    .any(|needle| stderr.contains(needle))
}

pub struct NasController {
    config: NasConfig,
    backend: Arc<dyn NasBackend>,
}

impl NasController {
    pub fn new(config: NasConfig, backend: Arc<dyn NasBackend>) -> Self {
        Self { config, backend }
    }

    /// The production controller: real network calls.
    pub fn system(config: NasConfig) -> Self {
        let backend = Arc::new(SystemNas::new(config.clone()));
        Self::new(config, backend)
    }

    pub fn confirm_ttl(&self) -> Duration {
        self.config.confirm_ttl
    }

    pub async fn status(&self) -> bool {
        self.backend.status().await
    }

    pub async fn power_on(&self) -> Result<()> {
        self.backend.power_on().await
    }

    pub async fn power_off(&self) -> Result<()> {
        self.backend.power_off().await
    }
}

/// Pending «выключи NAS» confirmations, one per conversation (`session_key`).
#[derive(Debug)]
pub struct NasConfirmations {
    ttl: Duration,
    pending: Mutex<HashMap<String, Instant>>,
}

impl NasConfirmations {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            pending: Mutex::new(HashMap::new()),
        }
    }

    pub fn arm(&self, session_key: &str, now: Instant) {
        self.lock().insert(session_key.to_owned(), now);
    }

    /// Is there a confirmation armed for this conversation and still fresh?
    /// Expired entries are dropped on the way.
    pub fn is_pending(&self, session_key: &str, now: Instant) -> bool {
        let mut pending = self.lock();
        match pending.get(session_key).copied() {
            Some(armed) if fresh(now, armed, self.ttl) => true,
            Some(_) => {
                pending.remove(session_key);
                false
            }
            None => false,
        }
    }

    /// Take a fresh confirmation; `false` when it expired or was never armed.
    pub fn consume(&self, session_key: &str, now: Instant) -> bool {
        let mut pending = self.lock();
        match pending.get(session_key).copied() {
            Some(armed) if fresh(now, armed, self.ttl) => {
                pending.remove(session_key);
                true
            }
            Some(_) => {
                pending.remove(session_key);
                false
            }
            None => false,
        }
    }

    pub fn cancel(&self, session_key: &str) -> bool {
        self.lock().remove(session_key).is_some()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

impl Default for NasConfirmations {
    fn default() -> Self {
        Self::new(Duration::from_secs(DEFAULT_CONFIRM_TTL_SECS))
    }
}

fn fresh(now: Instant, armed: Instant, ttl: Duration) -> bool {
    now.checked_duration_since(armed)
        .is_some_and(|age| age <= ttl)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NasIntent {
    Status,
    PowerOn,
    PowerOff,
}

impl NasIntent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::PowerOn => "power_on",
            Self::PowerOff => "power_off",
        }
    }

    /// `dry_run` reply: the action is named, nothing is sent (D-29).
    pub fn dry_run_reply(self) -> &'static str {
        match self {
            Self::Status => "Проверка: проверила бы состояние NAS.",
            Self::PowerOn => "Проверка: отправила бы Wake-on-LAN для NAS.",
            Self::PowerOff => "Проверка: спросила бы подтверждение и выключила NAS.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    Yes,
    No,
}

const NAS_WORDS: &[&str] = &["nas", "нас", "наса", "насу", "насом"];
const STATUS_STEMS: &[&str] = &[
    "статус",
    "состояние",
    "работа",
    "работ",
    "включен",
    "выключен",
    "доступен",
    "онлайн",
    "online",
    "жив",
    "отвечает",
    "поднят",
    "запущен",
    "сети",
];
const OFF_STEMS: &[&str] = &[
    "выключ",
    "отключ",
    "погас",
    "потуши",
    "выруб",
    "останов",
    "отруб",
];
const ON_STEMS: &[&str] = &["включ", "запуст", "подним", "разбуди", "вруб"];
const CANCEL_PHRASES: &[&str] = &[
    "нет",
    "не",
    "отмена",
    "отмени",
    "не надо",
    "не нужно",
    "не выключай",
    "не трогай",
    "передумал",
    "стоп",
    "погоди",
    "подожди",
];
const CONFIRM_PHRASES: &[&str] = &[
    "да",
    "ага",
    "угу",
    "подтверждаю",
    "подтверждаю выключение",
    "конечно",
    "верно",
    "выключи",
    "выключай",
    "давай",
];

/// «включи/запусти/подними NAS», «выключи/отключи/погаси NAS»,
/// «статус/работает ли/включён ли NAS». A phrase without the NAS word (for
/// instance «включи свет») is not ours.
pub fn parse_intent(text: &str) -> Option<NasIntent> {
    let question = text.trim_end().ends_with('?');
    let text = normalize(text);
    if !mentions_nas(&text) {
        return None;
    }
    if has_stem(&text, STATUS_STEMS)
        || (question
            && ["включ", "выключ", "работ", "жив"]
                .iter()
                .any(|stem| text.contains(stem)))
    {
        return Some(NasIntent::Status);
    }
    if has_stem(&text, OFF_STEMS) {
        return Some(NasIntent::PowerOff);
    }
    if has_stem(&text, ON_STEMS) {
        return Some(NasIntent::PowerOn);
    }
    None
}

/// «да/подтверждаю/выключи» and «нет/отмена» for an armed poweroff. Only
/// checked while a confirmation is pending, so a bare «выключи» is unambiguous.
pub fn parse_confirmation(text: &str) -> Option<Confirmation> {
    let text = normalize(text);
    if text.is_empty() {
        return None;
    }
    if CANCEL_PHRASES
        .iter()
        .any(|phrase| has_phrase(&text, phrase))
    {
        return Some(Confirmation::No);
    }
    if CONFIRM_PHRASES
        .iter()
        .any(|phrase| has_phrase(&text, phrase))
    {
        return Some(Confirmation::Yes);
    }
    None
}

fn mentions_nas(text: &str) -> bool {
    text.split_whitespace()
        .any(|word| NAS_WORDS.contains(&word))
}

fn has_stem(text: &str, stems: &[&str]) -> bool {
    text.split_whitespace()
        .any(|word| stems.iter().any(|stem| word.starts_with(stem)))
}

fn has_phrase(text: &str, phrase: &str) -> bool {
    if phrase.contains(' ') {
        text.contains(phrase)
    } else {
        text.split_whitespace().any(|word| word == phrase)
    }
}

/// Lowercase, `ё`→`е`, punctuation and hyphens become single spaces.
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = true;
    for character in text.trim().to_lowercase().replace('ё', "е").chars() {
        if character.is_alphanumeric() {
            out.push(character);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_is_six_ffs_and_sixteen_macs() {
        let mac = parse_mac(DEFAULT_MAC).unwrap();
        let packet = magic_packet(mac);
        assert_eq!(packet.len(), MAGIC_PACKET_LEN);
        assert!(packet[..MAC_LEN].iter().all(|byte| *byte == 0xff));
        for chunk in packet[MAC_LEN..].as_chunks::<MAC_LEN>().0 {
            assert_eq!(chunk, &mac);
        }
    }

    #[test]
    fn macs_are_parsed_with_colons_or_dashes() {
        let expected = [0x00, 0xd0, 0xb4, 0x03, 0x0f, 0xb7];
        assert_eq!(parse_mac(DEFAULT_MAC), Some(expected));
        assert_eq!(parse_mac("00-d0-b4-03-0f-b7"), Some(expected));
        assert_eq!(parse_mac("00:d0:b4:03:0f"), None);
        assert_eq!(parse_mac("00:d0:b4:03:0f:zz"), None);
        assert_eq!(parse_mac("00:d0:b4:03:0f:b7:00"), None);
    }

    #[test]
    fn parses_nas_power_and_status_phrases() {
        for phrase in [
            "включи NAS",
            "Алиса, запусти нас",
            "подними nas",
            "разбуди NAS",
            "вруби нас",
        ] {
            assert_eq!(parse_intent(phrase), Some(NasIntent::PowerOn), "{phrase}");
        }
        for phrase in [
            "выключи NAS",
            "отключи nas",
            "погаси нас",
            "потуши NAS",
            "останови нас",
        ] {
            assert_eq!(parse_intent(phrase), Some(NasIntent::PowerOff), "{phrase}");
        }
        for phrase in [
            "статус NAS",
            "работает ли NAS",
            "NAS включён?",
            "NAS выключен?",
            "нас в сети?",
            "NAS отвечает",
        ] {
            assert_eq!(parse_intent(phrase), Some(NasIntent::Status), "{phrase}");
        }
    }

    #[test]
    fn light_and_other_phrases_are_not_nas_intents() {
        for phrase in [
            "включи свет",
            "включи свет в детской",
            "выключи свет в гостиной",
            "сделай громче",
            "поставь таймер на 5 минут",
            "расскажи сказку",
            "привет",
        ] {
            assert_eq!(parse_intent(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn parses_confirmation_and_cancellation() {
        assert_eq!(parse_confirmation("да"), Some(Confirmation::Yes));
        assert_eq!(
            parse_confirmation("да, выключи NAS"),
            Some(Confirmation::Yes)
        );
        assert_eq!(
            parse_confirmation("подтверждаю выключение"),
            Some(Confirmation::Yes)
        );
        assert_eq!(parse_confirmation("выключи"), Some(Confirmation::Yes));
        assert_eq!(parse_confirmation("нет"), Some(Confirmation::No));
        assert_eq!(parse_confirmation("нет, не надо"), Some(Confirmation::No));
        assert_eq!(parse_confirmation("отмена"), Some(Confirmation::No));
        assert_eq!(
            parse_confirmation("не выключай NAS"),
            Some(Confirmation::No)
        );
        assert_eq!(parse_confirmation("расскажи сказку"), None);
    }

    #[test]
    fn confirmations_are_per_session_and_expire() {
        let confirmations = NasConfirmations::new(Duration::from_secs(30));
        let now = Instant::now();
        confirmations.arm("station:a:1", now);
        assert!(confirmations.is_pending("station:a:1", now + Duration::from_secs(29)));
        assert!(!confirmations.is_pending("station:b:1", now));
        assert!(confirmations.consume("station:a:1", now + Duration::from_secs(29)));
        assert!(!confirmations.is_pending("station:a:1", now));

        confirmations.arm("station:a:2", now);
        assert!(!confirmations.is_pending("station:a:2", now + Duration::from_secs(31)));
        assert!(!confirmations.consume("station:a:2", now + Duration::from_secs(31)));

        confirmations.arm("station:a:3", now);
        assert!(confirmations.cancel("station:a:3"));
        assert!(!confirmations.is_pending("station:a:3", now));
        assert!(!confirmations.cancel("station:a:3"));
    }

    #[tokio::test]
    async fn poweroff_without_the_key_is_a_clear_error() {
        let config = NasConfig {
            ssh_key: PathBuf::from("/nonexistent/orbita-nas-key"),
            ..Default::default()
        };
        let error = SystemNas::new(config)
            .power_off()
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("SSH key"), "{error}");
        assert!(error.contains("/nonexistent/orbita-nas-key"), "{error}");
        assert!(error.contains("authorized_keys"), "{error}");
    }

    #[test]
    fn access_failures_are_not_successful_poweroff() {
        assert!(access_failure(
            "root@192.168.250.20: Permission denied (publickey)."
        ));
        assert!(access_failure(
            "ssh: connect to host 192.168.250.20 port 22: No route to host"
        ));
        assert!(!access_failure(
            "Connection to 192.168.250.20 closed by remote host."
        ));
        assert!(!access_failure(""));
    }
}
