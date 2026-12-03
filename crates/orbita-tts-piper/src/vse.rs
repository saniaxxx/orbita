//! Context rules for `все` vs `всё` (port of the fork's `VseYoficator`).

use fancy_regex::{Captures, Regex};

pub struct VseYoficator {
    rules: Vec<(Regex, usize, bool)>, // regex, capture group, yo
    next_word: Regex,
    verb_plural: Regex,
    verb_singular: Regex,
    plural_noun: Regex,
    comparative: Regex,
    neuter: Regex,
    no_ending: Regex,
}

impl VseYoficator {
    pub fn new() -> Self {
        let e = |pattern: &str| Regex::new(pattern).expect("valid vse regex");
        let rules = vec![
            (e(r"(?i)\b([Вв]се)(?=\s*,\s*кто\b)"), 1, false),
            (
                e(
                    r"(?i)\b([Вв]се)(?=\s+(?:два|две|три|четыре|пять|шесть|семь|восемь|девять|десять|двое|трое|четверо|пятеро|шестеро|семеро|восьмеро|вдвоем|вдвоём|втроем|втроём|вчетвером|впятером|всемером)\b)",
                ),
                1,
                false,
            ),
            (e(r"(?i)\b([Вв]се)(?=\s+(?:мы|вы|они)\b)"), 1, false),
            (
                e(
                    r"(?i)\b([Вв]се)(?=\s+(?:эти|те|остальные|прочие|как\s+один|до\s+одного|до\s+единого)\b)",
                ),
                1,
                false,
            ),
            (
                e(
                    r"(?i)\b([Вв]се)(?=\s*,\s*(?:что|чего|чем|чему|чём|ком|(?:о|в|во|к|ко|за|на|про|до|из-за|ради|через)\s+(?:что|чего|чем|чём))\b)",
                ),
                1,
                true,
            ),
            (
                e(
                    r"(?i)\b([Вв]се)(?=\s+(?:равно|время|еще|ещё|такое|и\s+вся|дочиста|дотла|воскресенье|утро|лето|детство|дело)\b)",
                ),
                1,
                true,
            ),
            (e(r"(?i)\b([Вв]се)(?=\s+(?:это|то)\b)"), 1, true),
            (e(r"(?i)\b([Вв]се)(?=\s*-\s*таки\b)"), 1, true),
            (e(r"(?i)\b([Вв]се)(?=\s+и\s+дело\b)"), 1, true),
            (
                e(
                    r#"(?i)\b(вот\s+и\s+|на\s+этом\s+|на\s+сегодня\s+|пока\s+|(?:спасибо|благодарю|прости|извини)(?:\s+(?:тебе|вам|вас|меня|нас))?\s+за\s+|это\s+|вот\s+|и\s+|а\s+)([Вв]се)(?=\s*(?:[.!?…»"”)]|$))"#,
                ),
                2,
                true,
            ),
            (e(r"(?i)\bна\s+([Вв]се)\s+сто\b"), 1, false),
            (
                e(
                    r"(?i)\b(я|ты|он|она|оно|мне|тебе|ему|ей)\s+([Вв]се)(?=\s+(?:про|в|во|на|за|об|о|от|до|с|со|по|к|ко|из|у|под|над|для|без|это|то|так|там|тут|здесь|туда|сюда|оттуда|потому|поэтому|совсем|сразу|вдруг|опять|снова|никак|уже|просто|же|очень|вполне|наконец|еще|ещё|не|ни|[а-яА-ЯёЁ]*(?:ю|у|ешь|ишь|ет|ит|л|ло|лся|лось|лась|ала|ила|ела|ула|яла|ыла))\b)",
                ),
                2,
                true,
            ),
            (
                e(
                    r"(?i)\b([а-яА-ЯёЁ]+(?:ло|лось|ет|ёт|ит|ал|ял|ил|ел|ул|ла|лась|ется|ётся|ится|ть|ти|чь|ешь|ишь|ано|яно|ено|ёно|уто|ыто|ито|ято|тно))(?:\s+(?:бы|б|он|она|оно|я|ты|совсем|сразу|вообще|абсолютно|просто|уже|еще|ещё|никак|почти|наконец|же)){0,3}\s+([Вв]се)(?=\s*(?:[.!?…,;:]|$))",
                ),
                2,
                true,
            ),
        ];
        Self {
            rules,
            next_word: e(r"(?i)\b([Вв]се)\s+([а-яА-ЯёЁ-]+)"),
            verb_plural: e(r"(?i)(ют|ут|ят|ат|ли|ете|ите|ем|ём|им|ются|утся|ятся|атся|лись)$"),
            verb_singular: e(
                r"(?i)(ет|ёт|ит|ется|ётся|ится|ться|лось|лась|лся|ну|му|ду|жу|шу|чу|щу|гу|пу|бу|ту|ло|ал|ял|ил|ел|ул|ол|ть|йти|чь|ешь|ешься|ишь|ишься|юсь|усь)$",
            ),
            plural_noun: e(r"(?i)(ы|и|а|я|ые|ие|их|ых|ым|им|ыми|ими|ами|ями|ах|ях|ними)$"),
            comparative: e(r"(?i)(че|ше|ще|ее|ей)$"),
            neuter: e(r"(?i)(ое|ее)$"),
            no_ending: e(r"(?i)(то|но)$"),
        }
    }

    pub fn process(&self, text: &str) -> String {
        if !text.to_lowercase().contains("все") {
            return text.to_string();
        }
        let mut result = text.to_string();
        for (rule, group, yo) in &self.rules {
            result = replace_group(rule, &result, *group, *yo);
        }
        result = self
            .next_word
            .replace_all(&result, |caps: &Captures<'_, str>| {
                let whole = caps.get(0).unwrap().as_str();
                let matched = caps.get(1).unwrap();
                let start = matched.start() - caps.get(0).unwrap().start();
                let end = matched.end() - caps.get(0).unwrap().start();
                let next = caps.get(2).unwrap().as_str().to_lowercase();
                let replacement = if self.verb_plural.is_match(&next).unwrap_or(false)
                    || self.plural_noun.is_match(&next).unwrap_or(false)
                {
                    Some(false)
                } else if NEUTER_PREDICATES.contains(&next.as_str())
                    || self.verb_singular.is_match(&next).unwrap_or(false)
                    || self.comparative.is_match(&next).unwrap_or(false)
                    || self.neuter.is_match(&next).unwrap_or(false)
                    || self.no_ending.is_match(&next).unwrap_or(false)
                {
                    Some(true)
                } else {
                    None
                };
                match replacement {
                    Some(yo) => {
                        let word = if yo { "всё__YO__" } else { "все__E__" };
                        let word = if matched
                            .as_str()
                            .chars()
                            .next()
                            .map(|c| c.is_uppercase())
                            .unwrap_or(false)
                        {
                            capitalize(word)
                        } else {
                            word.to_string()
                        };
                        format!("{}{}{}", &whole[..start], word, &whole[end..])
                    }
                    None => whole.to_string(),
                }
            })
            .into_owned();
        result = result
            .replace("все__E__", "все")
            .replace("Все__E__", "Все")
            .replace("всё__YO__", "всё")
            .replace("Всё__YO__", "Всё");
        result
    }
}

const NEUTER_PREDICATES: &[&str] = &[
    "было",
    "стало",
    "изменилось",
    "кончилось",
    "произошло",
    "завершилось",
    "ясно",
    "готово",
    "нормально",
    "четко",
    "реально",
    "сводится",
    "может",
    "устроено",
    "обстояло",
    "выходило",
    "напоминало",
    "выглядело",
    "отлично",
    "предсказуемо",
    "зря",
    "хорошо",
    "просто",
    "сложно",
    "понятно",
    "очевидно",
    "известно",
    "важно",
    "страшно",
    "надо",
    "нужно",
    "необходимо",
    "должно",
    "нельзя",
    "пора",
    "гораздо",
    "так",
];

fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn replace_group(re: &Regex, text: &str, group: usize, yo: bool) -> String {
    re.replace_all(text, |caps: &Captures<'_, str>| {
        let whole = caps.get(0).unwrap();
        let Some(matched) = caps.get(group) else {
            return whole.as_str().to_string();
        };
        let start = matched.start() - whole.start();
        let end = matched.end() - whole.start();
        let word = if yo { "всё__YO__" } else { "все__E__" };
        let word = if matched
            .as_str()
            .chars()
            .next()
            .map(|c| c.is_uppercase())
            .unwrap_or(false)
        {
            capitalize(word)
        } else {
            word.to_string()
        };
        format!(
            "{}{}{}",
            &whole.as_str()[..start],
            word,
            &whole.as_str()[end..]
        )
    })
    .into_owned()
}
