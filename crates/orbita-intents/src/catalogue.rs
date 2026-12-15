//! Command catalogue (D-39): device commands described in a configuration
//! file, not in code.
//!
//! `commands.json` lists, per device kind, the words that name the device and
//! the actions with their words, capability, value and spoken reply. The
//! devices themselves (room, kind, name, aliases) come from home-MCP. A new
//! word or action is a file edit and an adapter restart, no rebuild.
//!
//! Word matching: a configured word matches a word of the phrase that starts
//! with it («включ» matches «включи», «включите»); a word written as `=не`
//! must match exactly. Room and device names are compared by stem, so case
//! endings do not matter («спальня» / «в спальне»).
//!
//! The parser is conservative: a question, a skip word («не», «горит»), two
//! device kinds, two rooms or no matching action returns `None`, and the turn
//! goes to the agent.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct Catalogue {
    /// Catalogue room → other spoken names: `"гостиная": ["зал"]`.
    #[serde(default)]
    pub rooms: BTreeMap<String, Vec<String>>,
    /// «весь», «все», «везде»: every device of the kind in the room or house.
    #[serde(default)]
    pub all_words: Vec<String>,
    /// Negations and state words: the phrase is not a command.
    #[serde(default)]
    pub skip_words: Vec<String>,
    /// Whole phrases that stop the station: «стоп», «хватит», «замолчи».
    #[serde(default)]
    pub stop_phrases: Vec<String>,
    /// The kind meant when a phrase names a room and an action but no device:
    /// «выключи кухню» is the light.
    #[serde(default)]
    pub room_kind: Option<String>,
    /// Answers to «Выключить NAS?»: whole phrases, «пожалуйста» aside.
    #[serde(default)]
    pub confirm_yes: Vec<String>,
    #[serde(default)]
    pub confirm_no: Vec<String>,
    pub kinds: BTreeMap<String, Kind>,
}

/// Who carries out a command of a kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Executor {
    /// home-MCP devices: lights, curtains, the door.
    #[default]
    Home,
    /// TV MCP: power, volume, state.
    Tv,
    /// The station itself: its volume.
    Station,
    /// The NAS: status, Wake-on-LAN, confirmed poweroff.
    Nas,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Kind {
    #[serde(default)]
    pub executor: Executor,
    /// A weak kind gives way when a phrase also names another kind:
    /// «громкость телевизора» is the TV, «выключи свет у нас» is the light.
    #[serde(default)]
    pub weak: bool,
    /// Words that name this kind of device: «свет», «штор».
    pub words: Vec<String>,
    /// Actions in priority order; the first that matches wins.
    #[serde(default)]
    pub actions: Vec<Action>,
    /// Without a room the only device of this kind in the house is meant,
    /// wherever the station is: «открой дверь».
    #[serde(default)]
    pub one_in_house: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Action {
    pub words: Vec<String>,
    pub capability: String,
    /// A fixed value: `true`, `0`, `100`.
    #[serde(default)]
    pub value: Option<Value>,
    /// A number from the phrase within `[min, max]`: «яркость 40».
    #[serde(default)]
    pub number: Option<Range>,
    /// A change of the current value: «ярче» is `+20`.
    #[serde(default)]
    pub step: Option<f64>,
    /// Spoken reply; `{число}` is replaced with the number.
    pub reply: String,
    /// Reply for «весь свет», when it differs.
    #[serde(default)]
    pub reply_all: Option<String>,
    /// The action word alone names the kind: «поярче» is a light command
    /// for the room of the station.
    #[serde(default)]
    pub bare: bool,
    /// Also for questions and phrases with skip words: «NAS включён?».
    #[serde(default)]
    pub question: bool,
}

#[derive(Debug, Clone, Copy, Deserialize)]
pub struct Range {
    pub min: f64,
    pub max: f64,
    /// A number outside the range becomes its edge («громкость 50» on the
    /// 1–10 scale is 10) instead of failing the phrase.
    #[serde(default)]
    pub clamp: bool,
}

/// A device as the parser sees it.
#[derive(Debug, Clone, Copy)]
pub struct Device<'a> {
    pub id: &'a str,
    pub room: &'a str,
    pub kind: &'a str,
    /// One of several devices of a kind in a room; `None` is the main one.
    pub name: Option<&'a str>,
    pub aliases: &'a [String],
}

/// What the value of a command is.
#[derive(Debug, Clone, PartialEq)]
pub enum CommandValue {
    Set(Value),
    Step(f64),
}

/// Which devices of the kind a command addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Main devices of the room (without a name), or all of them when none
    /// is main («шторы в гостиной» are the left and the right one).
    Main,
    /// Every device of the kind in the room.
    Room,
    /// Every device of the kind in the house.
    House,
    /// Devices called by name: «прикроватный 1», «левая штора».
    Named(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub kind: String,
    pub executor: Executor,
    pub capability: String,
    pub value: CommandValue,
    /// Room from the phrase or of the station; `None` for the whole house.
    pub room: Option<String>,
    /// The room came from the station, not from the phrase.
    pub implicit_room: bool,
    pub target: Target,
    pub reply: String,
}

impl Catalogue {
    pub fn from_path(path: &str) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|error| anyhow::anyhow!("reading {path}: {error}"))?;
        let catalogue: Self = serde_json::from_str(&text)
            .map_err(|error| anyhow::anyhow!("parsing {path}: {error}"))?;
        catalogue.validate()?;
        Ok(catalogue)
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        for (name, kind) in &self.kinds {
            for action in &kind.actions {
                let values = usize::from(action.value.is_some())
                    + usize::from(action.number.is_some())
                    + usize::from(action.step.is_some());
                if values != 1 {
                    anyhow::bail!(
                        "{name}: action {:?} needs exactly one of value, number, step",
                        action.words
                    );
                }
                if action.words.is_empty() || action.reply.is_empty() {
                    anyhow::bail!("{name}: an action needs words and a reply");
                }
            }
        }
        Ok(())
    }

    /// «Стоп» and friends: the whole phrase, «пожалуйста» aside, is a stop
    /// phrase. «Стоп шторы» is a curtain command, not this.
    pub fn is_stop(&self, text: &str) -> bool {
        whole_phrase(text, &self.stop_phrases)
    }

    /// «да» / «нет, не надо» to an armed confirmation: a refusal anywhere in
    /// the phrase wins («не выключай NAS»), then a consent («да, выключи
    /// NAS»). `None` is neither. Only asked while a confirmation is armed.
    pub fn confirmation(&self, text: &str) -> Option<bool> {
        let normalized = normalize(text);
        let tokens: Vec<&str> = normalized.split_whitespace().collect();
        let has = |phrases: &[String]| {
            phrases.iter().any(|phrase| {
                let words: Vec<String> = normalize(phrase)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect();
                !words.is_empty()
                    && tokens
                        .windows(words.len())
                        .any(|window| window.iter().zip(&words).all(|(token, word)| token == word))
            })
        };
        if has(&self.confirm_no) {
            Some(false)
        } else if has(&self.confirm_yes) {
            Some(true)
        } else {
            None
        }
    }

    /// Parse a phrase against the catalogue and the devices of the house.
    pub fn parse(
        &self,
        text: &str,
        station_room: Option<&str>,
        devices: &[Device<'_>],
    ) -> Option<Command> {
        let trimmed = text.trim();
        let normalized = normalize(trimmed);
        let tokens: Vec<&str> = normalized.split_whitespace().collect();
        if tokens.is_empty() {
            return None;
        }
        // Questions and «не …» are not commands, except actions that say so.
        let restricted = trimmed.ends_with('?') || any_word(&tokens, &self.skip_words);

        // Device kinds named by a kind word or by a device name.
        let named = find_named(&tokens, devices);
        let mut kinds: Vec<&str> = self
            .kinds
            .iter()
            .filter(|(_, kind)| any_word(&tokens, &kind.words))
            .map(|(name, _)| name.as_str())
            .collect();
        for device in &named {
            if !kinds.contains(&device.kind) {
                kinds.push(device.kind);
            }
        }
        let kinds = self.strong(kinds);
        let (kind_name, bare_only) = match kinds.as_slice() {
            [one] => (*one, false),
            [] => match self.bare_kind(&tokens) {
                Some(kind) => (kind, true),
                // «выключи кухню»: a room and no device word.
                None if !self.find_rooms(&tokens, devices).is_empty() => {
                    (self.room_kind.as_deref()?, false)
                }
                None => return None,
            },
            // «включи свет и телевизор»: the agent decides.
            _ => return None,
        };
        let kind = self.kinds.get(kind_name)?;
        let number = find_number(&tokens);
        let action = kind.actions.iter().find(|action| {
            (!bare_only || action.bare)
                && (!restricted || action.question)
                && any_word(&tokens, &action.words)
                && (action.number.is_none() || number.is_some())
        })?;
        let (value, number) = match (&action.value, action.number, action.step) {
            (Some(value), _, _) => (CommandValue::Set(value.clone()), None),
            (_, Some(range), _) => {
                let mut number = number?;
                if range.clamp {
                    number = number.clamp(range.min, range.max);
                } else if !(range.min..=range.max).contains(&number) {
                    return None;
                }
                (CommandValue::Set(Value::from(number as u64)), Some(number))
            }
            (_, _, Some(step)) => (CommandValue::Step(step), None),
            _ => return None,
        };

        let all = any_word(&tokens, &self.all_words);
        let named: Vec<&Device<'_>> = named
            .iter()
            .filter(|device| device.kind == kind_name)
            .collect();
        let (room, implicit_room, target) = if !named.is_empty() {
            (
                Some(named[0].room.to_owned()),
                false,
                Target::Named(named.iter().map(|device| device.id.to_owned()).collect()),
            )
        } else {
            let rooms = self.find_rooms(&tokens, devices);
            if rooms.len() > 1 {
                return None;
            }
            let room = rooms.into_iter().next();
            if room.is_none() && mentions_unknown_place(&tokens, self) {
                // «включи свет на балконе», but there is no such room:
                // applying it to the station room would be a guess.
                return None;
            }
            match (room, all) {
                (Some(room), true) => (Some(room), false, Target::Room),
                (None, true) => (None, false, Target::House),
                (Some(room), false) => (Some(room), false, Target::Main),
                (None, false) => (station_room.map(str::to_owned), true, Target::Main),
            }
        };
        let reply = match (&target, &action.reply_all) {
            (Target::Room | Target::House, Some(reply)) => reply,
            _ => &action.reply,
        };
        let reply = match number {
            Some(number) => reply.replace("{число}", &format_number(number)),
            None => reply.clone(),
        };
        Some(Command {
            kind: kind_name.to_owned(),
            executor: kind.executor,
            capability: action.capability.clone(),
            value,
            room,
            implicit_room,
            target,
            reply,
        })
    }

    /// The only kind whose bare action words appear: «поярче» → light.
    fn bare_kind(&self, tokens: &[&str]) -> Option<&str> {
        let found: Vec<&str> = self
            .kinds
            .iter()
            .filter(|(_, kind)| {
                kind.actions
                    .iter()
                    .any(|action| action.bare && any_word(tokens, &action.words))
            })
            .map(|(name, _)| name.as_str())
            .collect();
        match self.strong(found).as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }

    /// With several kinds in a phrase, weak kinds give way to the others.
    /// Several weak kinds alone stay ambiguous.
    fn strong<'a>(&self, kinds: Vec<&'a str>) -> Vec<&'a str> {
        if kinds.len() < 2 {
            return kinds;
        }
        let strong: Vec<&str> = kinds
            .iter()
            .copied()
            .filter(|name| self.kinds.get(*name).is_some_and(|kind| !kind.weak))
            .collect();
        if strong.is_empty() { kinds } else { strong }
    }

    /// Catalogue rooms named in the phrase, with spoken synonyms. «туалет» is
    /// part of «туалет спальни»: the longer name wins.
    fn find_rooms(&self, tokens: &[&str], devices: &[Device<'_>]) -> Vec<String> {
        let mut names: Vec<(&str, &str)> = devices
            .iter()
            .map(|device| (device.room, device.room))
            .collect();
        for (room, synonyms) in &self.rooms {
            for synonym in synonyms {
                names.push((synonym.as_str(), room.as_str()));
            }
        }
        let mut best = 0;
        let mut found: Vec<String> = Vec::new();
        for (spoken, room) in names {
            if spoken.is_empty() || !contains_phrase(tokens, spoken) {
                continue;
            }
            let length = spoken.split_whitespace().count();
            if length > best {
                best = length;
                found.clear();
            }
            if length == best && !found.iter().any(|known| known == room) {
                found.push(room.to_owned());
            }
        }
        found
    }

    /// Devices of `kind` a command addresses.
    pub fn targets<'a>(&self, command: &Command, devices: &[Device<'a>]) -> Vec<Device<'a>> {
        let of_kind = devices.iter().filter(|device| device.kind == command.kind);
        let in_room = |device: &&Device<'a>| {
            command
                .room
                .as_deref()
                .is_some_and(|room| same_room(device.room, room))
        };
        match &command.target {
            Target::Named(ids) => of_kind
                .filter(|device| ids.iter().any(|id| id == device.id))
                .copied()
                .collect(),
            Target::House => of_kind.copied().collect(),
            Target::Room => of_kind.filter(in_room).copied().collect(),
            Target::Main => {
                let room: Vec<Device<'a>> = of_kind.clone().filter(in_room).copied().collect();
                let main: Vec<Device<'a>> = room
                    .iter()
                    .filter(|device| device.name.is_none())
                    .copied()
                    .collect();
                if !main.is_empty() {
                    return main;
                }
                if !room.is_empty() {
                    return room;
                }
                // «открой дверь» at a station in a room without a door: the
                // house has exactly one.
                let all: Vec<Device<'a>> = of_kind.copied().collect();
                let one_in_house = self
                    .kinds
                    .get(&command.kind)
                    .is_some_and(|kind| kind.one_in_house);
                if one_in_house && command.implicit_room && all.len() == 1 {
                    return all;
                }
                Vec::new()
            }
        }
    }
}

/// Devices named in the phrase by `name` or an alias of a named device. A
/// longer name wins: «прикроватный 1» beats the shared alias «прикроватный».
fn find_named<'a>(tokens: &[&str], devices: &[Device<'a>]) -> Vec<Device<'a>> {
    let mut best = 0;
    let mut found: Vec<Device<'a>> = Vec::new();
    for device in devices {
        let Some(name) = device.name else {
            continue;
        };
        let score = std::iter::once(name)
            .chain(device.aliases.iter().map(String::as_str))
            .filter(|phrase| contains_phrase(tokens, phrase))
            .map(|phrase| phrase.split_whitespace().count())
            .max()
            .unwrap_or(0);
        if score == 0 || score < best {
            continue;
        }
        if score > best {
            best = score;
            found.clear();
        }
        found.push(*device);
    }
    found
}

/// A place preposition followed by a word that is neither a known word of
/// the catalogue nor a number: «на балконе». «на 50» is a value.
fn mentions_unknown_place(tokens: &[&str], catalogue: &Catalogue) -> bool {
    tokens.windows(2).any(|pair| {
        matches!(pair[0], "в" | "во" | "на")
            && pair[1].chars().all(char::is_alphabetic)
            && crate::number_value(pair[1]).is_none()
            && !catalogue.kinds.values().any(|kind| {
                word_matches(pair[1], &kind.words)
                    || kind
                        .actions
                        .iter()
                        .any(|action| word_matches(pair[1], &action.words))
            })
            && !word_matches(pair[1], &catalogue.all_words)
    })
}

/// A configured word, or a phrase of several words in a row, in the tokens.
fn any_word(tokens: &[&str], words: &[String]) -> bool {
    words.iter().any(|word| {
        let parts: Vec<&str> = word.split_whitespace().collect();
        match parts.as_slice() {
            [] => false,
            [one] => tokens.iter().any(|token| matches_word(token, one)),
            _ => tokens.windows(parts.len()).any(|window| {
                window
                    .iter()
                    .zip(&parts)
                    .all(|(token, part)| matches_word(token, part))
            }),
        }
    })
}

/// One token against single configured words.
fn word_matches(token: &str, words: &[String]) -> bool {
    words
        .iter()
        .any(|word| !word.contains(' ') && matches_word(token, word))
}

/// «включ» matches «включи»; «=не» matches only «не».
fn matches_word(token: &str, word: &str) -> bool {
    match word.strip_prefix('=') {
        Some(exact) => token == exact,
        None => !word.is_empty() && token.starts_with(word),
    }
}

/// The whole phrase, «пожалуйста» aside, is one of `phrases`.
fn whole_phrase(text: &str, phrases: &[String]) -> bool {
    let normalized = normalize(text);
    let phrase: Vec<&str> = normalized
        .split_whitespace()
        .filter(|word| *word != "пожалуйста")
        .collect();
    let phrase = phrase.join(" ");
    !phrase.is_empty() && phrases.iter().any(|known| normalize(known) == phrase)
}

/// The words of `phrase`, in order, somewhere in `tokens`; each word compared
/// by stem.
fn contains_phrase(tokens: &[&str], phrase: &str) -> bool {
    let phrase = normalize(phrase);
    let stems: Vec<String> = phrase.split_whitespace().map(stem).collect();
    if stems.is_empty() || stems.len() > tokens.len() {
        return false;
    }
    (0..=tokens.len() - stems.len()).any(|start| {
        tokens[start..start + stems.len()]
            .iter()
            .zip(&stems)
            .all(|(token, expected)| stem(token) == *expected)
    })
}

fn find_number(tokens: &[&str]) -> Option<f64> {
    tokens.iter().find_map(|token| {
        token
            .parse::<u32>()
            .ok()
            .map(f64::from)
            .or_else(|| crate::number_value(token).map(|value| value as f64))
    })
}

fn format_number(number: f64) -> String {
    format!("{}", number.round() as i64)
}

/// Catalogue room names compared by stem: «Гостиная» and «гостиная».
pub fn same_room(left: &str, right: &str) -> bool {
    let left: Vec<String> = normalize(left).split_whitespace().map(stem).collect();
    let right: Vec<String> = normalize(right).split_whitespace().map(stem).collect();
    left == right
}

/// Drop Russian case endings: «детская»/«детской» → «детск», «кухне» →
/// «кухн». Good enough for room and device names.
pub fn stem(word: &str) -> String {
    let mut word: Vec<char> = word.chars().collect();
    const ENDINGS: &[char] = &['а', 'е', 'ё', 'и', 'й', 'о', 'у', 'ы', 'ь', 'э', 'ю', 'я'];
    while word.len() > 3 && ENDINGS.contains(word.last().expect("non-empty")) {
        word.pop();
    }
    // «спальни»/«спальня» → «спальн», «островом» → «остров».
    let text: String = word.into_iter().collect();
    for suffix in ["ом", "ем", "ой", "ей", "ам", "ях", "ах"] {
        if let Some(base) = text.strip_suffix(suffix)
            && base.chars().count() >= 4
        {
            return base.to_owned();
        }
    }
    text
}

/// Lowercase, `ё` → `е`, punctuation to spaces.
pub fn normalize(text: &str) -> String {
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

    fn catalogue() -> Catalogue {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../deploy/home/commands.json"
        );
        Catalogue::from_path(path).expect("deploy/home/commands.json")
    }

    /// id, room, kind, name, aliases.
    type Row = (String, String, String, Option<String>, Vec<String>);

    struct Home {
        devices: Vec<Row>,
    }

    impl Home {
        fn real() -> Self {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/home/home.json");
            let config: Value =
                serde_json::from_str(&std::fs::read_to_string(path).expect("home.json"))
                    .expect("home.json");
            let devices = config["devices"]
                .as_array()
                .expect("devices")
                .iter()
                .map(|device| {
                    (
                        device["id"].as_str().unwrap().to_owned(),
                        device["room"].as_str().unwrap().to_owned(),
                        device["kind"].as_str().unwrap().to_owned(),
                        device["name"].as_str().map(str::to_owned),
                        device["aliases"]
                            .as_array()
                            .map(|aliases| {
                                aliases
                                    .iter()
                                    .map(|alias| alias.as_str().unwrap().to_owned())
                                    .collect()
                            })
                            .unwrap_or_default(),
                    )
                })
                .collect();
            Self { devices }
        }

        fn with_door(mut self) -> Self {
            self.devices.push((
                "door".into(),
                "прихожая".into(),
                "door".into(),
                None,
                Vec::new(),
            ));
            self
        }

        fn view(&self) -> Vec<Device<'_>> {
            self.devices
                .iter()
                .map(|(id, room, kind, name, aliases)| Device {
                    id,
                    room,
                    kind,
                    name: name.as_deref(),
                    aliases,
                })
                .collect()
        }
    }

    /// Device ids a phrase would switch, said at a station in the living room.
    fn ids(text: &str) -> Option<Vec<String>> {
        ids_in(&Home::real(), text)
    }

    fn ids_in(home: &Home, text: &str) -> Option<Vec<String>> {
        let catalogue = catalogue();
        let devices = home.view();
        let command = catalogue.parse(text, Some("гостиная"), &devices)?;
        let mut ids: Vec<String> = catalogue
            .targets(&command, &devices)
            .iter()
            .map(|device| device.id.to_owned())
            .collect();
        ids.sort();
        Some(ids)
    }

    fn command(text: &str) -> Command {
        let home = Home::real();
        catalogue()
            .parse(text, Some("гостиная"), &home.view())
            .unwrap_or_else(|| panic!("{text}: no command"))
    }

    #[test]
    fn the_catalogue_and_the_house_load() {
        let catalogue = catalogue();
        assert!(catalogue.kinds.contains_key("light"));
        assert!(Home::real().devices.len() > 20);
    }

    #[test]
    fn room_light_is_the_main_light_only() {
        assert_eq!(ids("включи свет в спальне").unwrap(), ["wb-mr6cv3_105_k2"]);
        assert_eq!(ids("выключи свет на кухне").unwrap(), ["wb-mr6cv3_124_k2"]);
        assert_eq!(ids("включи свет").unwrap(), ["wb-mr6cv3_93_k2"]);
        assert_eq!(ids("погаси свет в детской").unwrap(), ["wb-mr6cv3_93_k1"]);
    }

    #[test]
    fn lamps_are_called_by_name() {
        assert_eq!(ids("включи прикроватный 1").unwrap(), ["wb-mr6cv3_105_k3"]);
        assert_eq!(
            ids("выключи прикроватный два").unwrap_or_default(),
            ["wb-mr6cv3_105_k4"]
        );
        assert_eq!(
            ids("выключи прикроватные").unwrap(),
            ["wb-mr6cv3_105_k3", "wb-mr6cv3_105_k4"]
        );
        assert_eq!(
            ids("включи свет над островом").unwrap(),
            ["wb-mr6cv3_124_k1"]
        );
    }

    #[test]
    fn all_lights_of_a_room_or_of_the_house() {
        assert_eq!(
            ids("выключи весь свет в спальне").unwrap(),
            ["wb-mr6cv3_105_k2", "wb-mr6cv3_105_k3", "wb-mr6cv3_105_k4"]
        );
        let house = ids("выключи весь свет").unwrap();
        assert_eq!(house.len(), 20);
        assert_eq!(command("выключи весь свет").reply, "Выключаю весь свет.");
    }

    #[test]
    fn brightness_by_number_step_and_bare_word() {
        let level = command("яркость в коридоре 40");
        assert_eq!(level.capability, "brightness");
        assert_eq!(level.value, CommandValue::Set(Value::from(40)));
        assert_eq!(level.reply, "Ставлю яркость 40.");
        assert_eq!(
            command("сделай свет в столовой поярче").value,
            CommandValue::Step(20.0)
        );
        assert_eq!(command("потемнее").value, CommandValue::Step(-20.0));
        assert_eq!(
            command("включи свет на 50 процентов").capability,
            "brightness"
        );
    }

    #[test]
    fn curtains_by_room_side_and_house() {
        assert_eq!(
            ids("открой шторы в зале").unwrap(),
            ["dooya_0x0401", "dooya_0x0402"]
        );
        assert_eq!(ids("закрой левую штору").unwrap(), ["dooya_0x0401"]);
        assert_eq!(ids("закрой шторы в спальне").unwrap(), ["dooya_0x0101"]);
        assert_eq!(ids("закрой все шторы").unwrap().len(), 5);
        let half = command("открой шторы на 30 процентов");
        assert_eq!(half.capability, "position");
        assert_eq!(half.value, CommandValue::Set(Value::from(30)));
        assert_eq!(command("стоп шторы").capability, "stop");
    }

    #[test]
    fn the_door_opens_from_any_room() {
        let home = Home::real().with_door();
        assert_eq!(ids_in(&home, "открой дверь").unwrap(), ["door"]);
        assert_eq!(ids_in(&home, "открой входную дверь").unwrap(), ["door"]);
        // Not wired yet: no device, nothing to open.
        assert_eq!(ids("открой дверь").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn not_a_command_goes_to_the_agent() {
        let home = Home::real();
        let catalogue = catalogue();
        let devices = home.view();
        for text in [
            "свет включён?",
            "свет горит",
            "не включай свет",
            "включи свет и телевизор",
            "включи свет в детской и на кухне",
            "включи свет на балконе",
            "включи музыку",
            "расскажи сказку",
            "привет",
            "яркость 400",
        ] {
            assert_eq!(
                catalogue.parse(text, Some("гостиная"), &devices),
                None,
                "{text}"
            );
        }
    }

    #[test]
    fn stop_is_a_whole_phrase() {
        let catalogue = catalogue();
        assert!(catalogue.is_stop("стоп."));
        assert!(catalogue.is_stop("Хватит, пожалуйста"));
        assert!(catalogue.is_stop("замолчи"));
        assert!(!catalogue.is_stop("стоп шторы"));
        assert!(!catalogue.is_stop("расскажи, когда хватит"));
    }

    /// (executor, capability, value) of a phrase at the living-room station.
    fn what(text: &str) -> Option<(Executor, String, CommandValue)> {
        let home = Home::real();
        catalogue()
            .parse(text, Some("гостиная"), &home.view())
            .map(|command| (command.executor, command.capability, command.value))
    }

    fn set(value: u64) -> CommandValue {
        CommandValue::Set(Value::from(value))
    }

    #[test]
    fn station_volume() {
        let volume = |text: &str| match what(text) {
            Some((Executor::Station, capability, value)) if capability == "volume" => Some(value),
            _ => None,
        };
        let louder = Some(CommandValue::Step(1.0));
        let quieter = Some(CommandValue::Step(-1.0));
        assert_eq!(volume("громче"), louder);
        assert_eq!(volume("Сделай погромче!"), louder);
        assert_eq!(volume("потише"), quieter);
        assert_eq!(volume("убавь громкость"), quieter);
        assert_eq!(volume("громкость 5"), Some(set(5)));
        assert_eq!(volume("минимальная громкость"), Some(set(1)));
        assert_eq!(volume("сделай на максимум"), Some(set(10)));
        assert_eq!(volume("самая тихая громкость"), Some(set(1)));
        assert_eq!(volume("установи громкость на 7"), Some(set(7)));
        assert_eq!(volume("громкость 50"), Some(set(10)));
        assert_eq!(volume("мне плохо слышно, прибавь звук"), louder);
        assert_eq!(volume("увеличь громкость"), louder);
        assert_eq!(volume("приглуши звук"), quieter);
        assert_eq!(volume("сбавь громкость"), quieter);
        assert_eq!(volume("слишком громко"), quieter);
        assert_eq!(volume("добавь в список молоко"), None);
        assert_eq!(volume("какой звук у кошки"), None);
        assert_eq!(volume("напомни через 5 минут громче"), None);
        assert_eq!(volume("привет"), None);
    }

    #[test]
    fn tv_commands() {
        let home = Home::real();
        let catalogue = catalogue();
        let tv = |text: &str| {
            catalogue
                .parse(text, Some("детская"), &home.view())
                .filter(|command| command.executor == Executor::Tv)
                .map(|command| (command.capability, command.value, command.room))
        };
        assert_eq!(
            tv("Алиса, выключи телевизор в гостиной"),
            Some((
                "power".into(),
                CommandValue::Set(Value::Bool(false)),
                Some("гостиная".into())
            ))
        );
        assert_eq!(
            tv("включи телевизор"),
            Some((
                "power".into(),
                CommandValue::Set(Value::Bool(true)),
                Some("детская".into())
            ))
        );
        assert_eq!(
            tv("сделай громче телевизор в детской"),
            Some((
                "volume".into(),
                CommandValue::Step(1.0),
                Some("детская".into())
            ))
        );
        assert_eq!(tv("громкость телевизора 40").map(|tv| tv.1), Some(set(40)));
        assert_eq!(tv("статус телевизора").map(|tv| tv.0), Some("state".into()));
        assert_eq!(
            tv("телевизор включён?").map(|tv| tv.0),
            Some("state".into())
        );
        assert_eq!(tv("выключи свет в гостиной"), None);
        assert_eq!(tv("включи телевизор и свет"), None);
    }

    #[test]
    fn nas_commands() {
        let nas = |text: &str| match what(text) {
            Some((Executor::Nas, capability, value)) => Some((capability, value)),
            _ => None,
        };
        let on = Some(("power".to_owned(), CommandValue::Set(Value::Bool(true))));
        let off = Some(("power".to_owned(), CommandValue::Set(Value::Bool(false))));
        for phrase in [
            "включи NAS",
            "Алиса, запусти нас",
            "подними nas",
            "разбуди NAS",
            "вруби нас",
        ] {
            assert_eq!(nas(phrase), on, "{phrase}");
        }
        for phrase in [
            "выключи NAS",
            "отключи nas",
            "погаси нас",
            "потуши NAS",
            "останови нас",
        ] {
            assert_eq!(nas(phrase), off, "{phrase}");
        }
        for phrase in [
            "статус NAS",
            "работает ли NAS",
            "NAS включён?",
            "NAS выключен?",
            "нас в сети?",
            "NAS отвечает",
        ] {
            assert_eq!(
                nas(phrase).map(|nas| nas.0),
                Some("status".into()),
                "{phrase}"
            );
        }
        for phrase in [
            "включи свет",
            "включи свет в детской",
            "выключи свет в гостиной",
            "сделай громче",
            "поставь таймер на 5 минут",
            "расскажи сказку",
            "привет",
            "выключи свет у нас",
            "как у нас дела",
        ] {
            assert_eq!(nas(phrase), None, "{phrase}");
        }
    }

    #[test]
    fn nas_confirmation_and_cancellation() {
        let catalogue = catalogue();
        assert_eq!(catalogue.confirmation("да"), Some(true));
        assert_eq!(catalogue.confirmation("да, выключи NAS"), Some(true));
        assert_eq!(catalogue.confirmation("подтверждаю выключение"), Some(true));
        assert_eq!(catalogue.confirmation("выключи"), Some(true));
        assert_eq!(catalogue.confirmation("нет"), Some(false));
        assert_eq!(catalogue.confirmation("нет, не надо"), Some(false));
        assert_eq!(catalogue.confirmation("отмена"), Some(false));
        assert_eq!(catalogue.confirmation("не выключай NAS"), Some(false));
        assert_eq!(catalogue.confirmation("расскажи сказку"), None);
    }

    #[test]
    fn a_room_without_a_device_word_is_its_light() {
        assert_eq!(ids("выключи кухню").unwrap(), ["wb-mr6cv3_124_k2"]);
        assert_eq!(ids("выключи кухня.").unwrap(), ["wb-mr6cv3_124_k2"]);
        assert_eq!(
            ids("выключи сейчас на кухне").unwrap(),
            ["wb-mr6cv3_124_k2"]
        );
        assert_eq!(ids("включи коридор").unwrap(), ["wb-mdm3_169_k1"]);
        assert_eq!(ids("включи весь второй этаж"), None);
        assert_eq!(ids("расскажи про кухню"), None);
        assert_eq!(ids("включи музыку на кухне"), None);
        assert_eq!(command("включи телевизор на кухне").executor, Executor::Tv);
    }

    #[test]
    fn room_names_match_case_forms() {
        assert_eq!(
            ids("включи свет в туалете спальни").unwrap(),
            ["wb-mdm3_158_k3"]
        );
        assert_eq!(ids("включи свет в туалете").unwrap(), ["wb-mdm3_169_k2"]);
        assert_eq!(ids("включи свет в гостиной").unwrap(), ["wb-mr6cv3_93_k2"]);
    }
}
