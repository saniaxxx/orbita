//! Curtain intents (D-27): Dooya covers through home-MCP.
//!
//! The parser is channel-independent. It recognises «открой/закрой/останови
//! шторы», «шторы в зале», «левую/правую», «на 50 %» and returns a target the
//! adapter resolves against the home-MCP device catalogue. Anything ambiguous
//! (no room, several rooms, a mixed light/TV phrase) returns `None` and goes
//! to the core.

use std::sync::OnceLock;

use regex::Regex;

use crate::home::stem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurtainAction {
    Open,
    Close,
    Stop,
    /// Absolute position, 0 = closed, 100 = open.
    Position(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CurtainSide {
    Left,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurtainTarget {
    /// Every configured curtain.
    All,
    /// Every curtain in one room; the hall has two independent motors.
    Room(String),
    Side {
        room: String,
        side: CurtainSide,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurtainIntent {
    pub action: CurtainAction,
    pub target: CurtainTarget,
}

impl CurtainIntent {
    pub fn reply(&self) -> String {
        match self.action {
            CurtainAction::Open => "Открываю шторы.".to_owned(),
            CurtainAction::Close => "Закрываю шторы.".to_owned(),
            CurtainAction::Stop => "Останавливаю шторы.".to_owned(),
            CurtainAction::Position(level) => format!("Ставлю шторы на {level}%."),
        }
    }

    pub fn dry_run_reply(&self) -> String {
        match self.action {
            CurtainAction::Open => "Проверка: открыла бы шторы.".to_owned(),
            CurtainAction::Close => "Проверка: закрыла бы шторы.".to_owned(),
            CurtainAction::Stop => "Проверка: остановила бы шторы.".to_owned(),
            CurtainAction::Position(level) => {
                format!("Проверка: поставила бы шторы на {level}%.")
            }
        }
    }
}

/// Cheap gate before asking home-MCP for the catalogue.
pub fn looks_like_curtain(text: &str) -> bool {
    normalize(text).split_whitespace().any(is_curtain_word)
}

/// Parse a curtain command. `rooms` comes from the home-MCP catalogue.
pub fn parse(text: &str, event_room: Option<&str>, rooms: &[&str]) -> Option<CurtainIntent> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.ends_with('?') {
        return None;
    }
    let text = normalize(trimmed);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if !tokens.iter().any(|token| is_curtain_word(token)) {
        return None;
    }
    if tokens.iter().any(|token| {
        ["свет", "ламп", "люстр", "подсвет", "телевизор", "телек"]
            .iter()
            .any(|stem| token.starts_with(stem))
    }) {
        return None;
    }

    let action = action(&text, &tokens)?;
    let all = tokens
        .iter()
        .any(|token| matches!(*token, "все" | "всех" | "обе" | "обеих" | "всем"));
    let side = side(&tokens);
    if all && side.is_some() {
        return None;
    }

    let room = find_room(&tokens, rooms);
    let target = if all {
        CurtainTarget::All
    } else if let Some(side) = side {
        CurtainTarget::Side {
            room: room.or_else(|| event_room.map(str::to_owned))?,
            side,
        }
    } else if let Some(room) = room {
        CurtainTarget::Room(room)
    } else {
        CurtainTarget::Room(event_room.map(str::to_owned)?)
    };

    Some(CurtainIntent { action, target })
}

fn action(text: &str, tokens: &[&str]) -> Option<CurtainAction> {
    if tokens.iter().any(|token| {
        ["останов", "стоп", "стой", "замри"]
            .iter()
            .any(|stem| token.starts_with(stem))
    }) {
        return Some(CurtainAction::Stop);
    }
    // «на 50» / «50 %» is a position even when the verb is «открой»; an
    // out-of-range number is a bad command, not an open/close.
    let wants_position = text.contains('%')
        || text.contains("процент")
        || text.contains("половин")
        || tokens.windows(2).any(|pair| {
            pair[0] == "на"
                && (pair[1].parse::<u16>().is_ok() || crate::number_value(pair[1]).is_some())
        });
    if wants_position {
        return position(text, tokens).map(CurtainAction::Position);
    }
    let open = tokens.iter().any(|token| {
        ["открой", "открыть", "подним", "поднять"]
            .iter()
            .any(|stem| token.starts_with(stem))
    });
    let close = tokens.iter().any(|token| {
        ["закрой", "закрыть", "опуст", "опустить", "задвин"]
            .iter()
            .any(|stem| token.starts_with(stem))
    });
    match (open, close) {
        (true, false) => Some(CurtainAction::Open),
        (false, true) => Some(CurtainAction::Close),
        _ => None,
    }
}

fn position(text: &str, tokens: &[&str]) -> Option<u8> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(r"(\d{1,3})\s*(?:%|процент\w*)|\bна\s+(\d{1,3})\b").expect("valid regex")
    });
    if let Some(captures) = regex.captures(text) {
        let value: u16 = captures
            .get(1)
            .or_else(|| captures.get(2))?
            .as_str()
            .parse()
            .ok()?;
        return (value <= 100).then_some(value as u8);
    }
    if text.contains("половин") {
        return Some(50);
    }
    // «на пятьдесят» — number words after «на».
    let index = tokens.iter().position(|token| *token == "на")?;
    let value = crate::number_value(tokens.get(index + 1)?)?;
    (value <= 100).then_some(value as u8)
}

fn side(tokens: &[&str]) -> Option<CurtainSide> {
    if tokens
        .iter()
        .any(|token| ["левая", "левой", "левую", "левое", "левых"].contains(token))
    {
        return Some(CurtainSide::Left);
    }
    if tokens
        .iter()
        .any(|token| ["правая", "правой", "правую", "правое", "правых"].contains(token))
    {
        return Some(CurtainSide::Right);
    }
    None
}

fn is_curtain_word(token: &str) -> bool {
    matches!(
        token,
        "штора" | "шторы" | "штору" | "шторой" | "шторами" | "штор" | "шторе"
    ) || token.starts_with("занавес")
}

fn find_room(tokens: &[&str], rooms: &[&str]) -> Option<String> {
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
            found.push((*room).to_owned());
        }
    }
    found.sort_unstable();
    found.dedup();
    if found.len() == 1 { found.pop() } else { None }
}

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
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOMS: &[&str] = &["спальня", "детская", "кабинет", "зал"];

    #[test]
    fn parses_open_close_and_position() {
        assert_eq!(
            parse("Алиса, открой шторы в зале", None, ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Open,
                target: CurtainTarget::Room("зал".to_owned())
            })
        );
        assert_eq!(
            parse("закрой шторы", Some("спальня"), ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Close,
                target: CurtainTarget::Room("спальня".to_owned())
            })
        );
        assert_eq!(
            parse("шторы в кабинете на 30 процентов", None, ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Position(30),
                target: CurtainTarget::Room("кабинет".to_owned())
            })
        );
        assert_eq!(
            parse("шторы на пятьдесят", Some("детская"), ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Position(50),
                target: CurtainTarget::Room("детская".to_owned())
            })
        );
    }

    #[test]
    fn parses_all_and_sides() {
        assert_eq!(
            parse("открой все шторы", None, ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Open,
                target: CurtainTarget::All
            })
        );
        assert_eq!(
            parse("закрой левую штору в зале", None, ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Close,
                target: CurtainTarget::Side {
                    room: "зал".to_owned(),
                    side: CurtainSide::Left
                }
            })
        );
        assert_eq!(
            parse("останови правую штору", Some("зал"), ROOMS),
            Some(CurtainIntent {
                action: CurtainAction::Stop,
                target: CurtainTarget::Side {
                    room: "зал".to_owned(),
                    side: CurtainSide::Right
                }
            })
        );
    }

    #[test]
    fn ignores_ambiguous_or_foreign_phrases() {
        assert_eq!(parse("открой шторы", None, ROOMS), None);
        assert_eq!(parse("шторы в зале и спальне открой", None, ROOMS), None);
        assert_eq!(parse("открой шторы и свет", None, ROOMS), None);
        assert_eq!(parse("выключи телевизор и шторы", None, ROOMS), None);
        assert_eq!(parse("какие шторы в зале?", None, ROOMS), None);
        assert_eq!(parse("открой шторы на 150", None, ROOMS), None);
        assert_eq!(parse("привет", None, ROOMS), None);
    }
}
