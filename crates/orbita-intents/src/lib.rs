//! Deterministic intents for the most common device commands (D-25, D-27).
//!
//! Volume and timers are answered without the LLM: they are unambiguous and
//! the device must react immediately. [`home`] does the same for lights — the
//! adapter resolves the room and the device through home-MCP and never wakes
//! the model. Anything else falls through to the core. The parsers are
//! channel-independent; an adapter decides whether its device can execute the
//! intent and how to express it.

pub mod curtain;
pub mod home;
pub mod reminder;
pub mod russian;

use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeChange {
    Louder,
    Quieter,
    /// Absolute level, 1..=10 (the station scale).
    Set(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    Volume(VolumeChange),
    Timer { seconds: u64, label: Option<String> },
}

impl Intent {
    /// Short spoken confirmation, the same wording the legacy agent used.
    pub fn reply(&self) -> String {
        match self {
            Self::Volume(VolumeChange::Louder) => "Делаю громче.".to_owned(),
            Self::Volume(VolumeChange::Quieter) => "Делаю тише.".to_owned(),
            Self::Volume(VolumeChange::Set(level)) => format!("Ставлю громкость {level}."),
            Self::Timer { seconds, .. } => {
                format!("Таймер {}.", russian::duration_phrase(*seconds))
            }
        }
    }
}

/// Any supported intent, in priority order.
pub fn parse(text: &str) -> Option<Intent> {
    if let Some(volume) = volume(text) {
        return Some(Intent::Volume(volume));
    }
    timer(text).map(|(seconds, label)| Intent::Timer { seconds, label })
}

/// Parse a volume command: "громче", "сделай потише", "громкость 5".
pub fn volume(text: &str) -> Option<VolumeChange> {
    let text = normalize(text);
    if text.is_empty() || text.contains("напомни") {
        return None;
    }
    if let Some(level) = volume_level(&text).or_else(|| volume_extreme(&text)) {
        return Some(VolumeChange::Set(level.clamp(1, 10)));
    }
    if text.contains("громче") || text.contains("плохо слышно") || volume_verb(&text, LOUDER)
    {
        return Some(VolumeChange::Louder);
    }
    if text.contains("тише")
        || text.contains("слишком громко")
        || text.contains("очень громко")
        || volume_verb(&text, QUIETER)
    {
        return Some(VolumeChange::Quieter);
    }
    None
}

/// Verb stems that raise or lower the volume when they govern «звук» or
/// «громкость»: «прибавь звук», «убавь громкость», «приглуши звук».
const LOUDER: &[&str] = &["прибав", "увелич", "добав", "подним", "подними"];
const QUIETER: &[&str] = &["убав", "уменьш", "сбав", "приглуш", "понизь", "понизи"];

fn volume_verb(text: &str, stems: &[&str]) -> bool {
    let words: Vec<&str> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let has_object = words
        .iter()
        .any(|word| word.starts_with("звук") || word.starts_with("громкост"));
    has_object
        && words
            .iter()
            .any(|word| stems.iter().any(|stem| word.starts_with(stem)))
}

/// «минимальная/на минимум» → 1, «максимальная/на максимум» → 10.
fn volume_extreme(text: &str) -> Option<u8> {
    if text.contains("минимальн")
        || text.contains("минимум")
        || text.contains("самая тихая")
        || text.contains("самый тихий")
    {
        return Some(1);
    }
    if text.contains("максимальн")
        || text.contains("максимум")
        || text.contains("самая громкая")
        || text.contains("самый громкий")
    {
        return Some(10);
    }
    None
}

fn volume_level(text: &str) -> Option<u8> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(
            r"(?:громкость|звук)\s*(?:на\s*)?(\d{1,3})|(\d{1,3})\s*(?:деления|делений|уровн)",
        )
        .expect("valid regex")
    });
    let captures = regex.captures(text)?;
    captures
        .get(1)
        .or_else(|| captures.get(2))?
        .as_str()
        .parse()
        .ok()
}

/// Parse a native timer: "поставь таймер на 5 минут", "таймер 30 секунд",
/// "таймер на час". Returns seconds and an optional label.
pub fn timer(text: &str) -> Option<(u64, Option<String>)> {
    let text = normalize(text);
    let triggered = text.contains("таймер") || text.contains("засеки") || text.contains("засечь");
    if text.is_empty() || !triggered || text.contains("напомни") {
        return None;
    }
    if text.contains("отмен") || text.contains("стоп") || text.contains("останов") {
        return None;
    }
    let seconds = timer_seconds(&text)?;
    if seconds == 0 {
        return None;
    }
    Some((seconds, timer_label(&text)))
}

fn timer_seconds(text: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(
            r"(\d{1,3})\s*(секунд\w*|сек|минут\w*|мин|час\w*|ч)(?:\s+(\d{1,3})\s*(секунд\w*|сек))?",
        )
        .expect("valid regex")
    });
    if let Some(captures) = regex.captures(text) {
        let amount: u64 = captures.get(1)?.as_str().parse().ok()?;
        let unit = captures.get(2)?.as_str();
        let seconds = amount * unit_seconds(unit);
        // "5 минут 30 секунд"
        if let (Some(extra), Some(extra_unit)) = (captures.get(3), captures.get(4)) {
            let extra: u64 = extra.as_str().parse().ok()?;
            return Some(seconds + extra * unit_seconds(extra_unit.as_str()));
        }
        return Some(seconds);
    }
    if text.contains("полчаса") {
        return Some(1800);
    }
    if text.contains("на час") || text.contains("на один час") {
        return Some(3600);
    }
    words_timer_seconds(text)
}

/// Number word in the 1..=100 range, added to the running value.
pub fn number_value(token: &str) -> Option<u64> {
    Some(match token {
        "один" | "одну" | "одна" => 1,
        "два" | "две" => 2,
        "три" => 3,
        "четыре" => 4,
        "пять" => 5,
        "шесть" => 6,
        "семь" => 7,
        "восемь" => 8,
        "девять" => 9,
        "десять" => 10,
        "одиннадцать" => 11,
        "двенадцать" => 12,
        "тринадцать" => 13,
        "четырнадцать" => 14,
        "пятнадцать" => 15,
        "шестнадцать" => 16,
        "семнадцать" => 17,
        "восемнадцать" => 18,
        "девятнадцать" => 19,
        "двадцать" => 20,
        "тридцать" => 30,
        "сорок" => 40,
        "пятьдесят" => 50,
        "шестьдесят" => 60,
        "семьдесят" => 70,
        "восемьдесят" => 80,
        "девяносто" => 90,
        "сто" => 100,
        _ => return None,
    })
}

/// "двадцать две минуты" → (22, minutes), after a failed digit match.
fn words_timer_seconds(text: &str) -> Option<u64> {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    // Skip the command words before the number: "поставь таймер на две минуты".
    let mut index = tokens
        .iter()
        .position(|token| number_value(token).is_some())?;
    let mut number = 0u64;
    while index < tokens.len() {
        match number_value(tokens[index]) {
            Some(value) => {
                number += value;
                index += 1;
            }
            None => break,
        }
    }
    let unit = tokens[index..].iter().find(|token| {
        token.starts_with("сек") || token.starts_with("мин") || token.starts_with("час")
    })?;
    Some(number * unit_seconds(unit))
}

fn unit_seconds(unit: &str) -> u64 {
    if unit.starts_with("сек") {
        1
    } else if unit.starts_with("мин") {
        60
    } else {
        3600
    }
}

fn timer_label(text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(r"(?:под\s+названием|называется|для)\s+(.+)$").expect("valid regex")
    });
    let label = regex.captures(text)?.get(1)?.as_str().trim();
    if label.is_empty() {
        None
    } else {
        Some(label.to_owned())
    }
}

fn normalize(text: &str) -> String {
    text.trim()
        .to_lowercase()
        .replace('ё', "е")
        .trim_end_matches(['.', '!', '?', ','])
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_volume_commands() {
        assert_eq!(volume("громче"), Some(VolumeChange::Louder));
        assert_eq!(volume("Сделай погромче!"), Some(VolumeChange::Louder));
        assert_eq!(volume("потише"), Some(VolumeChange::Quieter));
        assert_eq!(volume("убавь громкость"), Some(VolumeChange::Quieter));
        assert_eq!(volume("громкость 5"), Some(VolumeChange::Set(5)));
        assert_eq!(volume("минимальная громкость"), Some(VolumeChange::Set(1)));
        assert_eq!(volume("сделай на максимум"), Some(VolumeChange::Set(10)));
        assert_eq!(volume("самая тихая громкость"), Some(VolumeChange::Set(1)));
        assert_eq!(
            volume("установи громкость на 7"),
            Some(VolumeChange::Set(7))
        );
        assert_eq!(volume("громкость 50"), Some(VolumeChange::Set(10)));
        assert_eq!(
            volume("мне плохо слышно, прибавь звук"),
            Some(VolumeChange::Louder)
        );
        assert_eq!(volume("увеличь громкость"), Some(VolumeChange::Louder));
        assert_eq!(volume("приглуши звук"), Some(VolumeChange::Quieter));
        assert_eq!(volume("сбавь громкость"), Some(VolumeChange::Quieter));
        assert_eq!(volume("слишком громко"), Some(VolumeChange::Quieter));
        assert_eq!(volume("добавь в список молоко"), None);
        assert_eq!(volume("какой звук у кошки"), None);
        assert_eq!(volume("напомни через 5 минут громче"), None);
        assert_eq!(volume("привет"), None);
    }

    #[test]
    fn reads_timers() {
        assert_eq!(timer("поставь таймер на 5 минут"), Some((300, None)));
        assert_eq!(timer("таймер 30 секунд"), Some((30, None)));
        assert_eq!(timer("таймер на час"), Some((3600, None)));
        assert_eq!(timer("таймер на 2 минуты 30 секунд"), Some((150, None)));
        assert_eq!(timer("поставь таймер на две минуты"), Some((120, None)));
        assert_eq!(timer("таймер на двадцать пять минут"), Some((1500, None)));
        assert_eq!(timer("таймер на полчаса"), Some((1800, None)));
        assert_eq!(
            timer("таймер на 10 минут для пиццы"),
            Some((600, Some("пиццы".to_owned())))
        );
        assert_eq!(
            timer("засеки три минутки, чай завариваю"),
            Some((180, None))
        );
        assert_eq!(timer("засеки 10 минут"), Some((600, None)));
        assert_eq!(timer("засеки время"), None);
        assert_eq!(timer("отмени таймер"), None);
        assert_eq!(timer("напомни через 5 минут"), None);
        assert_eq!(timer("привет"), None);
    }

    #[test]
    fn parse_prefers_volume_and_speaks_replies() {
        assert_eq!(
            parse("громкость 3"),
            Some(Intent::Volume(VolumeChange::Set(3)))
        );
        let timer = parse("таймер на 10 минут").unwrap();
        assert_eq!(timer.reply(), "Таймер на 10 минут.");
        assert_eq!(
            Intent::Volume(VolumeChange::Louder).reply(),
            "Делаю громче."
        );
        assert_eq!(parse("расскажи сказку"), None);
    }
}
