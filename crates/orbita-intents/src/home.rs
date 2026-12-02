//! Home device intents (D-27): lights on, off and brightness.
//!
//! The parser is channel-independent. It receives the room of the interface
//! (D-28) and the room names known to the caller from `home_devices`, and
//! returns an intent only when the phrase is unambiguous. Everything else —
//! questions, negations, phrases that mention another device, unknown rooms —
//! returns `None` and goes to the core.

use std::sync::OnceLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeKind {
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeAction {
    On,
    Off,
    Brighter,
    Dimmer,
    /// Absolute brightness, 1..=100.
    SetLevel(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeIntent {
    pub kind: HomeKind,
    /// The room from the phrase, or the room of the interface (D-28).
    pub room: Option<String>,
    pub action: HomeAction,
}

impl HomeIntent {
    /// Short spoken confirmation, before the command runs.
    pub fn reply(&self) -> String {
        match self.action {
            HomeAction::On => "Включаю свет.".to_owned(),
            HomeAction::Off => "Выключаю свет.".to_owned(),
            HomeAction::Brighter => "Делаю светлее.".to_owned(),
            HomeAction::Dimmer => "Делаю темнее.".to_owned(),
            HomeAction::SetLevel(level) => format!("Ставлю яркость {level}."),
        }
    }

    /// What would happen, for a `dry_run` turn (D-29).
    pub fn dry_run_reply(&self) -> String {
        match self.action {
            HomeAction::On => "Проверка: включила бы свет.".to_owned(),
            HomeAction::Off => "Проверка: выключила бы свет.".to_owned(),
            HomeAction::Brighter => "Проверка: сделала бы светлее.".to_owned(),
            HomeAction::Dimmer => "Проверка: сделала бы темнее.".to_owned(),
            HomeAction::SetLevel(level) => format!("Проверка: поставила бы яркость {level}."),
        }
    }
}

/// Cheap gate before asking home-MCP for the device catalogue: the phrase at
/// least mentions light.
pub fn looks_like_light(text: &str) -> bool {
    normalize(text).split_whitespace().any(|token| {
        is_light_word(token)
            || matches!(
                token,
                "ярче"
                    | "поярче"
                    | "светлее"
                    | "посветлее"
                    | "светлей"
                    | "темнее"
                    | "потемнее"
                    | "тусклее"
                    | "потусклее"
            )
    })
}

/// Parse a light command: «включи свет на кухне», «в детской погаси свет»,
/// «сделай поярче», «яркость 40».
pub fn parse(text: &str, event_room: Option<&str>, rooms: &[&str]) -> Option<HomeIntent> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return None;
    }
    let text = normalize(trimmed);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() || tokens.contains(&"не") {
        return None;
    }
    // «весь свет», «везде» — the whole house is a scene, not a room command.
    if tokens
        .iter()
        .any(|token| matches!(*token, "весь" | "вся" | "все" | "всех" | "всем" | "везде"))
    {
        return None;
    }
    if mentions_other_device(&tokens) || mentions_state(&tokens) {
        return None;
    }
    let has_light = tokens.iter().any(|token| is_light_word(token));
    let action = action(&text, &tokens, has_light)?;
    // «ярче», «яркость 40» are light follow-ups that need a room to apply to;
    // a bare «включи» without a light object is not our command.
    let object_optional = matches!(
        action,
        HomeAction::Brighter | HomeAction::Dimmer | HomeAction::SetLevel(_)
    );
    if !has_light && !(object_optional && event_room.is_some()) {
        return None;
    }
    let mut matched = find_rooms(&tokens, rooms);
    if matched.len() > 1 {
        // «туалет» is a prefix of «туалет спальня»: the longer name wins.
        let longest = matched
            .iter()
            .map(|room| room.split_whitespace().count())
            .max()
            .expect("matched is not empty");
        matched.retain(|room| room.split_whitespace().count() == longest);
        if matched.len() > 1 {
            // «свет в детской и на кухне»: the core decides.
            return None;
        }
    }
    if matched.is_empty() && mentions_unknown_place(&tokens) {
        // «включи свет в зале», but «зал» is not a known room: applying it to
        // the room of the interface would be a guess.
        return None;
    }
    let room = matched
        .pop()
        .map(str::to_owned)
        .or_else(|| event_room.map(str::to_owned));
    Some(HomeIntent {
        kind: HomeKind::Light,
        room,
        action,
    })
}

fn action(text: &str, tokens: &[&str], has_light: bool) -> Option<HomeAction> {
    if let Some(level) = level(text, tokens) {
        return Some(HomeAction::SetLevel(level));
    }
    let brighter = tokens.iter().any(|token| {
        matches!(
            *token,
            "ярче" | "поярче" | "светлее" | "посветлее" | "светлей"
        )
    }) || (has_light && has_stem(tokens, &["прибав", "увелич", "добав"]));
    let dimmer = tokens.iter().any(|token| {
        matches!(
            *token,
            "тусклее" | "потусклее" | "темнее" | "потемнее" | "приглуши" | "приглушите"
        )
    }) || (has_light
        && has_stem(tokens, &["убав", "уменьш", "сбав", "приглуш", "понизь"]));
    if brighter && dimmer {
        return None;
    }
    if brighter {
        return Some(HomeAction::Brighter);
    }
    if dimmer {
        return Some(HomeAction::Dimmer);
    }
    let on = has_stem(tokens, &["включ", "зажг", "вруб"]);
    let off = has_stem(tokens, &["выключ", "погас", "выруб", "затуш", "отключ"]);
    match (on, off) {
        (true, false) => Some(HomeAction::On),
        (false, true) => Some(HomeAction::Off),
        _ => None,
    }
}

fn level(text: &str, tokens: &[&str]) -> Option<u8> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(r"(?:яркост\w*)\s*(?:на\s*)?(\d{1,3})|(\d{1,3})\s*(?:%|процент\w*)")
            .expect("valid regex")
    });
    if let Some(captures) = regex.captures(text) {
        let value: u16 = captures
            .get(1)
            .or_else(|| captures.get(2))?
            .as_str()
            .parse()
            .ok()?;
        return (1..=100).contains(&value).then_some(value as u8);
    }
    // «свет на 40» without «яркость» or «процентов».
    if tokens.iter().any(|token| is_light_word(token)) {
        let index = tokens.iter().position(|token| *token == "на")?;
        let value: u16 = tokens.get(index + 1)?.parse().ok()?;
        return (1..=100).contains(&value).then_some(value as u8);
    }
    None
}

fn has_stem(tokens: &[&str], stems: &[&str]) -> bool {
    tokens
        .iter()
        .any(|token| stems.iter().any(|stem| token.starts_with(stem)))
}

fn is_light_word(token: &str) -> bool {
    token == "бра"
        || ["свет", "ламп", "люстр", "подсвет", "освещ", "яркост"]
            .iter()
            .any(|stem| token.starts_with(stem))
}

/// Phrases that belong to another tool: the core must see the whole phrase,
/// not a light part of it.
fn mentions_other_device(tokens: &[&str]) -> bool {
    const OTHER: &[&str] = &[
        "телевизор",
        "телек",
        "тв",
        "штор",
        "кондиционер",
        "вентиляц",
        "приточ",
        "котел",
        "замок",
        "ворота",
        "калитк",
        "музык",
        "колонк",
        "плеер",
        "трек",
        "радио",
        "пылесос",
        "стиральн",
        "посудомо",
    ];
    tokens
        .iter()
        .any(|token| OTHER.iter().any(|stem| token.starts_with(stem)))
}

/// State questions and reports: «свет включён», «свет горит», «светло?».
fn mentions_state(tokens: &[&str]) -> bool {
    const STATE: &[&str] = &[
        "включен",
        "включена",
        "включено",
        "выключен",
        "выключена",
        "выключено",
        "горит",
        "горят",
        "работает",
        "работают",
    ];
    tokens.iter().any(|token| STATE.contains(token))
}

/// A place preposition followed by an unknown word: «в зале», «на балконе».
/// Numbers are brightness («на 50»), not places.
fn mentions_unknown_place(tokens: &[&str]) -> bool {
    for (index, token) in tokens.iter().enumerate() {
        if !matches!(*token, "в" | "во" | "на") {
            continue;
        }
        let Some(next) = tokens.get(index + 1) else {
            continue;
        };
        let word = next.chars().all(char::is_alphabetic);
        if word && !is_light_word(next) && !matches!(*next, "процент" | "процентов" | "яркость")
        {
            return true;
        }
    }
    false
}

/// All known rooms mentioned in the phrase. A phrase that names several rooms
/// is ambiguous for the fast path.
fn find_rooms<'a>(tokens: &[&str], rooms: &[&'a str]) -> Vec<&'a str> {
    let mut found = Vec::new();
    for room in rooms {
        let words: Vec<&str> = room.split_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        let stems: Vec<String> = words.iter().map(|word| stem(&normalize(word))).collect();
        if stems.iter().any(String::is_empty) {
            continue;
        }
        let matched = (0..=tokens.len().saturating_sub(stems.len())).any(|start| {
            tokens[start..start + stems.len()]
                .iter()
                .zip(&stems)
                .all(|(token, expected)| token.starts_with(expected.as_str()))
        });
        if matched {
            found.push(*room);
        }
    }
    found
}

/// Mapping of Russian case endings: «детская»/«детской» → «детск»,
/// «кухня»/«кухне» → «кухн». Good enough for room names; the caller compares
/// whole stems, not prefixes.
pub fn stem(word: &str) -> String {
    let mut word: Vec<char> = word.chars().collect();
    const ENDINGS: &[char] = &['а', 'е', 'ё', 'и', 'й', 'о', 'у', 'ы', 'ь', 'э', 'ю', 'я'];
    while word.len() > 3 && ENDINGS.contains(word.last().expect("non-empty")) {
        word.pop();
    }
    word.into_iter().collect()
}

fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for ch in text.to_lowercase().replace('ё', "е").chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMS: &[&str] = &["детская", "гостиная", "кухня", "спальня", "кабинет"];

    #[test]
    fn turns_lights_on_and_off_by_room() {
        assert_eq!(
            parse("включи свет в детской", None, ROOMS),
            Some(HomeIntent {
                kind: HomeKind::Light,
                room: Some("детская".into()),
                action: HomeAction::On,
            })
        );
        assert_eq!(
            parse("Алиса, выключи свет на кухне", None, ROOMS)
                .unwrap()
                .action,
            HomeAction::Off
        );
        assert_eq!(
            parse("погаси в гостиной свет", None, ROOMS)
                .unwrap()
                .room
                .as_deref(),
            Some("гостиная")
        );
    }

    #[test]
    fn uses_the_room_of_the_interface_without_a_room_word() {
        let intent = parse("включи свет", Some("спальня"), ROOMS).unwrap();
        assert_eq!(intent.room.as_deref(), Some("спальня"));
        assert_eq!(intent.action, HomeAction::On);
        // No room anywhere: the core has to ask, not guess.
        assert_eq!(parse("включи свет", None, ROOMS).unwrap().room, None);
    }

    #[test]
    fn reads_brightness() {
        assert_eq!(
            parse("сделай поярче", Some("кухня"), ROOMS).unwrap().action,
            HomeAction::Brighter
        );
        assert_eq!(
            parse("в кабинете свет потемнее", None, ROOMS)
                .unwrap()
                .action,
            HomeAction::Dimmer
        );
        assert_eq!(
            parse("яркость 40", Some("кухня"), ROOMS).unwrap().action,
            HomeAction::SetLevel(40)
        );
        assert_eq!(
            parse("включи свет на 50 процентов", None, ROOMS)
                .unwrap()
                .action,
            HomeAction::SetLevel(50)
        );
        // «ярче» without a light word and without a room is too vague.
        assert_eq!(parse("поярче", None, ROOMS), None);
    }

    #[test]
    fn refuses_questions_negations_and_other_devices() {
        assert_eq!(parse("свет включён?", None, ROOMS), None);
        assert_eq!(parse("свет уже включен", None, ROOMS), None);
        assert_eq!(parse("не включай свет", None, ROOMS), None);
        assert_eq!(parse("включи свет и телевизор", None, ROOMS), None);
        assert_eq!(parse("открой шторы", None, ROOMS), None);
        assert_eq!(parse("включи музыку", None, ROOMS), None);
        assert_eq!(parse("привет", None, ROOMS), None);
        assert_eq!(parse("расскажи сказку", None, ROOMS), None);
        // The whole house is a scene, not a room command.
        assert_eq!(parse("выключи весь свет", Some("кухня"), ROOMS), None);
        assert_eq!(parse("включи свет везде", Some("кухня"), ROOMS), None);
        // Two different rooms in one phrase are ambiguous.
        assert_eq!(parse("включи свет в детской и на кухне", None, ROOMS), None);
    }

    #[test]
    fn matches_room_case_endings_and_multiword_names() {
        let rooms = &["туалет спальня", "туалет"];
        assert_eq!(
            parse("выключи свет в туалете спальне", None, rooms)
                .unwrap()
                .room
                .as_deref(),
            Some("туалет спальня")
        );
        assert_eq!(
            parse("включи свет в туалете", None, rooms)
                .unwrap()
                .room
                .as_deref(),
            Some("туалет")
        );
        assert_eq!(
            parse(
                "включи свет в прикроватном 1",
                None,
                &["прикроватный 1", "прикроватный 2"]
            )
            .unwrap()
            .room
            .as_deref(),
            Some("прикроватный 1")
        );
        // Without the number the target is ambiguous: the core asks.
        assert_eq!(
            parse(
                "включи свет в прикроватном",
                None,
                &["прикроватный 1", "прикроватный 2"]
            ),
            None
        );
    }

    #[test]
    fn speaks_short_replies() {
        let on = parse("включи свет", Some("кухня"), ROOMS).unwrap();
        assert_eq!(on.reply(), "Включаю свет.");
        assert_eq!(on.dry_run_reply(), "Проверка: включила бы свет.");
        assert_eq!(
            HomeIntent {
                kind: HomeKind::Light,
                room: None,
                action: HomeAction::SetLevel(40),
            }
            .reply(),
            "Ставлю яркость 40."
        );
    }
}
