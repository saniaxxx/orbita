//! Rust port of silero-stress (ru) from the ONNX/JSON export.
//!
//! Mirrors `silero_stress` 1.5: a BERT homograph solver followed by an ngram
//! accentor. The ngram lookup stays in Rust; ONNX runs the embedding bag + MLP
//! and the BERT encoder.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::LazyLock,
};

use anyhow::{Context, Result};
use fancy_regex::Regex as FancyRegex;
use ort::session::Session;
use ort::value::Tensor;
use regex::Regex;
use serde::Deserialize;
use unicode_categories::UnicodeCategories;

const STRESS: char = '+';
const VOWELS: &str = "аоуыэиеяёю";

static WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[А-Яа-яЁё+]+").unwrap());
static CLEAN_REMOVE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^a-zA-Zа-яА-ЯёЁ0-9\s.!?,\-]").unwrap());
static SPACES_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static DOUBLE_DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"-{2,}").unwrap());
static SPACE_BEFORE_PUNCT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+([.,!?])").unwrap());
static PUNCT_SPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([.,!?])(\S)").unwrap());
static TOKENIZE_SPLIT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([\s.,!?;:<>=()/\\]+)").unwrap());
static TOKENIZE_COND_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^А-Яа-яёЁ]").unwrap());
static NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:ноль|од(?:ин|на|но|ну)|дв(?:а|е|ести)|три|четыре|пять|шесть|семь|восемь|девять|десять|\w+надцать|двадцать|тридцать|сорок|пятьдесят|шестьдесят|семьдесят|восемьдесят|девяносто|сто|триста|четыреста|\w+сот|тысяч\w*|миллион\w*|миллиард\w*|полтора|полторы)$",
    )
    .unwrap()
});
static CURRENCY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:руб|доллар|евро|копе|юан|бакс|тенге|фунт|франк|йен|лир|гривн)\w*$").unwrap()
});
static STRESS_TOKEN_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\w+]+|[^\w+]+").unwrap());
static PRE_MARK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(ни|до)(\s+)хрена\b").unwrap());

#[derive(Deserialize)]
struct TokenizerJson {
    vocab: Vec<String>,
    unk_token: String,
    sep_token: String,
    pad_token: String,
    cls_token: String,
    never_split: Vec<String>,
}

#[derive(Deserialize)]
struct MetaJson {
    vowels: String,
    window_size: usize,
    stress_out: usize,
    yo_out: usize,
}

pub struct Silero {
    homosolver: Session,
    accentor: Session,
    vocab: HashMap<String, u32>,
    unk: u32,
    sep: u32,
    pad: u32,
    cls: u32,
    homo_start: u32,
    homo_end: u32,
    never_split: HashSet<String>,
    homodict: HashMap<String, Vec<String>>,
    yohomodict: HashMap<String, Vec<String>>,
    phrases: HashMap<String, String>,
    phrase_names: HashMap<String, Vec<String>>,
    phrase_cache: HashMap<String, FancyRegex>,
    exceptions: HashMap<String, (i32, i32)>,
    ngram: HashMap<String, u32>,
    unk_ngram: u32,
    vowels: String,
    window_size: usize,
    stress_out: usize,
    yo_out: usize,
}

impl Silero {
    pub fn load(dir: &Path) -> Result<Self> {
        let read = |name: &str| -> Result<String> {
            let path = dir.join(name);
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
        };

        let tokenizer: TokenizerJson =
            serde_json::from_str(&read("tokenizer.json")?).context("parse tokenizer.json")?;
        let meta: MetaJson =
            serde_json::from_str(&read("meta.json")?).context("parse meta.json")?;
        let homodict: HashMap<String, Vec<String>> =
            serde_json::from_str(&read("homodict.json")?).context("parse homodict.json")?;
        let yohomodict: HashMap<String, Vec<String>> =
            serde_json::from_str(&read("yohomodict.json")?).context("parse yohomodict.json")?;
        let phrases: HashMap<String, String> = serde_json::from_str(&read("phrases_regex.json")?)
            .context("parse phrases_regex.json")?;
        let exceptions: HashMap<String, (i32, i32)> =
            serde_json::from_str(&read("exceptions.json")?).context("parse exceptions.json")?;
        let ngram: HashMap<String, u32> =
            serde_json::from_str(&read("ngram_dict.json")?).context("parse ngram_dict.json")?;

        let mut vocab = HashMap::with_capacity(tokenizer.vocab.len());
        for (index, token) in tokenizer.vocab.iter().enumerate() {
            vocab.insert(token.clone(), index as u32);
        }
        let id = |name: &str| -> Result<u32> {
            vocab
                .get(name)
                .copied()
                .with_context(|| format!("token {name} is missing from vocab"))
        };

        let unk_ngram = *ngram.get("UNK").context("ngram_dict has no UNK")?;
        let unk = id(&tokenizer.unk_token)?;
        let sep = id(&tokenizer.sep_token)?;
        let pad = id(&tokenizer.pad_token)?;
        let cls = id(&tokenizer.cls_token)?;
        let homo_start = id("[HOMO]")?;
        let homo_end = id("[/HOMO]")?;

        let mut phrase_names = HashMap::with_capacity(phrases.len());
        for (word, pattern) in &phrases {
            phrase_names.insert(word.clone(), group_names(pattern));
        }

        let threads = std::env::var("TTS_THREADS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(2);
        let homosolver = Session::builder()?
            .with_intra_threads(threads)?
            .with_inter_threads(1)?
            .with_config_entry("session.intra_op.allow_spinning", "0")?
            .commit_from_file(dir.join("homosolver.onnx"))
            .context("load homosolver.onnx")?;
        let accentor = Session::builder()?
            .with_intra_threads(threads)?
            .with_inter_threads(1)?
            .with_config_entry("session.intra_op.allow_spinning", "0")?
            .commit_from_file(dir.join("accentor.onnx"))
            .context("load accentor.onnx")?;

        Ok(Self {
            homosolver,
            accentor,
            vocab,
            unk,
            sep,
            pad,
            cls,
            homo_start,
            homo_end,
            never_split: tokenizer.never_split.into_iter().collect(),
            homodict,
            yohomodict,
            phrases,
            phrase_names,
            phrase_cache: HashMap::new(),
            exceptions,
            ngram,
            unk_ngram,
            vowels: meta.vowels,
            window_size: meta.window_size,
            stress_out: meta.stress_out,
            yo_out: meta.yo_out,
        })
    }

    /// `homosolver(sentence)` then `accentor(...)`, plus the fork's
    /// `stress_fix_ru` context rules, matching `SileroStress.__call__`.
    pub fn process(&mut self, sentence: &str) -> String {
        let solved = self.homosolver(sentence);
        let stressed = self.accentor(&solved);
        fix_stress(&sentence.to_string(), &stressed)
    }

    // ------------------------------------------------------------ homosolver
    fn homosolver(&mut self, sentence: &str) -> String {
        let tagged: Vec<(usize, usize, String, String, Option<String>, Option<String>)> = WORD_RE
            .find_iter(sentence)
            .filter(|m| m.as_str().chars().any(|c| c != STRESS))
            .map(|m| {
                let (start, end) = (m.start(), m.end());
                let word = m.as_str().to_string();
                let low = word.to_lowercase();
                let is_homo = self.homodict.contains_key(&low) || self.phrases.contains_key(&low);
                let (raw_mark, raw_clean) = if is_homo {
                    let half = self.window_size / 2;
                    let start_text = clean_window(&sentence[..start], true);
                    let start_chars: Vec<char> = start_text.chars().collect();
                    let keep = start_chars.len().saturating_sub(half);
                    let raw_start: String = start_chars[keep..].iter().collect();
                    let end_text = clean_window(&sentence[end..], false);
                    let raw_end: String = end_text.chars().take(half).collect();
                    (
                        Some(
                            format!("{raw_start} [HOMO] {low} [/HOMO] {raw_end}")
                                .trim()
                                .to_string(),
                        ),
                        Some(format!("{raw_start} {low} {raw_end}").trim().to_string()),
                    )
                } else {
                    (None, None)
                };
                (start, end, word, low, raw_mark, raw_clean)
            })
            .collect();

        let mut starts = Vec::new();
        let mut ends = Vec::new();
        let mut words = Vec::new();
        let mut low_words = Vec::new();
        let mut regex_preds = Vec::new();
        let mut is_neural = Vec::new();
        let mut batch_ids: Vec<Vec<u32>> = Vec::new();
        let mut batch_starts = Vec::new();
        let mut batch_ends = Vec::new();

        for (start, end, word, low, raw_mark, _raw_clean) in tagged {
            let Some(raw_mark) = raw_mark else { continue };
            let neural;
            if let Some(pred) = self.predict_pattern(&low, &raw_mark) {
                regex_preds.push(pred);
                neural = false;
            } else {
                if !self.homodict.contains_key(&low) {
                    continue;
                }
                let ids = self.encode(&raw_mark);
                let Some(hs) = ids.iter().position(|&id| id == self.homo_start) else {
                    continue;
                };
                let Some(he) = ids.iter().position(|&id| id == self.homo_end) else {
                    continue;
                };
                batch_ids.push(ids);
                batch_starts.push(hs as i64);
                batch_ends.push(he as i64);
                neural = true;
            }
            starts.push(start);
            ends.push(end);
            words.push(word);
            low_words.push(low);
            is_neural.push(neural);
        }

        if starts.is_empty() {
            return sentence.to_string();
        }

        let mut neural_preds = Vec::new();
        if !batch_ids.is_empty() {
            let width = batch_ids.iter().map(Vec::len).max().unwrap_or(0);
            let mut flat = Vec::with_capacity(batch_ids.len() * width);
            for ids in &batch_ids {
                flat.extend(ids.iter().map(|&id| id as i64));
                flat.extend(std::iter::repeat(self.pad as i64).take(width - ids.len()));
            }
            let input =
                Tensor::<i64>::from_array(([batch_ids.len(), width], flat.into_boxed_slice()))
                    .unwrap();
            let starts_t =
                Tensor::<i64>::from_array(([batch_starts.len()], batch_starts.into_boxed_slice()))
                    .unwrap();
            let ends_t =
                Tensor::<i64>::from_array(([batch_ends.len()], batch_ends.into_boxed_slice()))
                    .unwrap();
            let outputs = self
                .homosolver
                .run(ort::inputs![input, starts_t, ends_t])
                .expect("homosolver run");
            let (shape, data) = outputs[0]
                .try_extract_tensor::<f32>()
                .expect("homosolver output");
            let _ = shape;
            neural_preds = data
                .iter()
                .map(|&logit| {
                    let p = 1.0 / (1.0 + (-logit).exp());
                    if p >= 0.5 {
                        1
                    } else {
                        0
                    }
                })
                .collect();
        }

        let mut word_preds = Vec::with_capacity(starts.len());
        let (mut ri, mut ni) = (0usize, 0usize);
        for (low, neural) in low_words.iter().zip(&is_neural) {
            if *neural {
                let pred = neural_preds.get(ni).copied().unwrap_or(0);
                ni += 1;
                let variants = &self.homodict[low];
                let mut sorted = variants.clone();
                sorted.sort();
                word_preds.push(sorted[pred as usize].clone());
            } else {
                word_preds.push(regex_preds[ri].clone());
                ri += 1;
            }
        }

        let mut out = sentence.to_string();
        let mut offset: isize = 0;
        for index in 0..starts.len() {
            let start = (starts[index] as isize + offset) as usize;
            let end = (ends[index] as isize + offset) as usize;
            let pred = &word_preds[index];
            let n_vowels = pred
                .chars()
                .filter(|c| self.vowels.contains(c.to_lowercase().next().unwrap_or(*c)))
                .count();
            let stress_idx = pred.chars().position(|c| c == STRESS).unwrap_or(0);
            let plain = pred.replace(STRESS, "");
            let mut patched: String = words[index]
                .chars()
                .zip(plain.chars())
                .map(|(orig, new)| {
                    if orig.is_lowercase() {
                        new.to_lowercase().next().unwrap_or(new)
                    } else {
                        new.to_uppercase().next().unwrap_or(new)
                    }
                })
                .collect();
            if patched.is_empty() {
                patched = plain;
            }
            if n_vowels > 1 || true {
                if let Some((byte_idx, _)) = patched.char_indices().nth(stress_idx) {
                    patched.insert(byte_idx, STRESS);
                    offset += 1;
                }
            }
            out.replace_range(start..end, &patched);
        }
        out
    }

    fn predict_pattern(&mut self, word: &str, raw_mark: &str) -> Option<String> {
        let pattern = self.phrases.get(word)?.clone();
        if !self.phrase_cache.contains_key(word) {
            // Python compiled the phrases dict with re.IGNORECASE; the dumped
            // pattern string does not carry that flag.
            let compiled = FancyRegex::new(&format!("(?i){pattern}")).ok()?;
            self.phrase_cache.insert(word.to_string(), compiled);
        }
        let re = self.phrase_cache.get(word)?;
        let captures = re.captures(raw_mark).ok()??;
        for name in self.phrase_names.get(word).into_iter().flatten() {
            if captures.name(name).is_some() {
                return Some(decapitalize_stress(name));
            }
        }
        None
    }

    // -------------------------------------------------------------- tokenizer
    fn encode(&self, text: &str) -> Vec<u32> {
        let mut ids = vec![self.cls];
        for token in basic_tokenize(text, &self.never_split) {
            for piece in wordpiece(&token, &self.vocab, self.unk) {
                ids.push(piece);
            }
        }
        ids.push(self.sep);
        ids
    }

    // --------------------------------------------------------------- accentor
    fn accentor(&mut self, sentence: &str) -> String {
        let (tokens, clean, mask) = tokenize(sentence);
        if clean.is_empty() {
            return sentence.to_string();
        }
        let mut indices: Vec<i64> = Vec::new();
        let mut offsets: Vec<i64> = Vec::with_capacity(clean.len());
        let mut total = 0i64;
        for word in &clean {
            offsets.push(total);
            let grams = word_ngrams(word);
            let mut ids: Vec<i64> = grams
                .iter()
                .filter_map(|g| self.ngram.get(g).map(|&id| id as i64))
                .collect();
            if ids.is_empty() {
                ids.push(self.unk_ngram as i64);
            }
            total += ids.len() as i64;
            indices.extend(ids);
        }
        let ind_t =
            Tensor::<i64>::from_array(([indices.len()], indices.into_boxed_slice())).unwrap();
        let off_t =
            Tensor::<i64>::from_array(([offsets.len()], offsets.into_boxed_slice())).unwrap();
        let outputs = self
            .accentor
            .run(ort::inputs![ind_t, off_t])
            .expect("accentor run");
        let (_, stress_data) = outputs[0]
            .try_extract_tensor::<f32>()
            .expect("stress output");
        let (_, yo_data) = outputs[1].try_extract_tensor::<f32>().expect("yo output");
        let stress_probs = softmax_rows(stress_data, self.stress_out);
        let yo_probs = softmax_rows(yo_data, self.yo_out);

        let mut out: Vec<String> = Vec::with_capacity(tokens.len());
        for (word_idx, (raw_word, clean_word, need)) in tokens
            .iter()
            .zip(&clean)
            .zip(&mask)
            .map(|((a, b), c)| (a, b, *c))
            .enumerate()
        {
            let _ = word_idx;
            if !need {
                out.push(raw_word.clone());
                continue;
            }
            let low = raw_word.to_lowercase();
            let have_stress = low.contains(STRESS);
            let have_yo = low.contains('ё');
            if have_stress && have_yo {
                out.push(raw_word.clone());
                continue;
            }
            if !have_stress && have_yo {
                let mut word: Vec<char> = raw_word.chars().collect();
                let positions: Vec<usize> = low
                    .chars()
                    .enumerate()
                    .filter(|(_, c)| *c == 'ё')
                    .map(|(i, _)| i)
                    .collect();
                for (i, pos) in positions.iter().enumerate() {
                    word.insert(pos + i, STRESS);
                }
                out.push(word.into_iter().collect());
                continue;
            }
            if let Some(&(exc_stress, exc_yo)) = self.exceptions.get(clean_word) {
                out.push(accentuate_exception(
                    clean_word,
                    raw_word,
                    have_stress,
                    exc_stress,
                    exc_yo,
                ));
                continue;
            }

            let stress_row = &stress_probs[word_idx.min(stress_probs.len() - 1)];
            let stress_pred = argmax(stress_row);
            let set_stress = stress_row[stress_pred] > 0.5 && !have_stress;
            let yo_row = &yo_probs[word_idx.min(yo_probs.len() - 1)];
            let yo_pred = argmax(yo_row);
            let set_yo = yo_row[yo_pred] > 0.5;

            let stressed_vowel_ids: Vec<usize> = if have_stress {
                raw_word
                    .to_lowercase()
                    .split(STRESS)
                    .map(|part| part.chars().filter(|c| self.vowels.contains(*c)).count())
                    .collect()
            } else {
                vec![stress_pred]
            };

            let (mut stress_positions, yo_positions, num_vowels, first_vowel) =
                positions(&low, &stressed_vowel_ids, &[yo_pred], &self.vowels);
            if num_vowels == 0 {
                out.push(raw_word.clone());
                continue;
            }
            let mut chars: Vec<char> = raw_word.chars().collect();
            for yo_pos in &yo_positions {
                if stress_positions.contains(yo_pos) && set_yo && *yo_pos < chars.len() {
                    if chars[*yo_pos] == 'е' {
                        chars[*yo_pos] = 'ё';
                    } else if chars[*yo_pos] == 'Е' {
                        chars[*yo_pos] = 'Ё';
                    }
                }
            }
            if num_vowels == 1 {
                stress_positions = vec![first_vowel];
            }
            let do_stress = if num_vowels == 1 { true } else { set_stress };
            if !have_stress && do_stress {
                for (i, pos) in stress_positions.iter().enumerate() {
                    chars.insert(pos + i, STRESS);
                }
            }
            out.push(chars.into_iter().collect());
        }
        out.concat()
    }
}

// ---------------------------------------------------------------- helpers

fn decapitalize_stress(word: &str) -> String {
    for (idx, ch) in word.char_indices() {
        if ch.is_uppercase() {
            let mut out = String::with_capacity(word.len() + 1);
            out.push_str(&word[..idx]);
            out.push(STRESS);
            out.push_str(&word[idx..].to_lowercase());
            return out;
        }
    }
    word.to_string()
}

fn group_names(pattern: &str) -> Vec<String> {
    let marker = "(?P<";
    let mut names = Vec::new();
    let mut rest = pattern;
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        if let Some(end) = after.find('>') {
            names.push(after[..end].to_string());
            rest = &after[end + 1..];
        } else {
            break;
        }
    }
    names
}

fn clean_window(text: &str, is_start: bool) -> String {
    let mut text = CLEAN_REMOVE_RE.replace_all(text, "").into_owned();
    text = SPACES_RE.replace_all(&text, " ").into_owned();
    text = DOUBLE_DASH_RE.replace_all(&text, " - ").into_owned();
    text = collapse_repeats(&text, |c| matches!(c, '.' | '!' | '?'));
    text = collapse_repeats(&text, |c| c == ',');
    text = SPACE_BEFORE_PUNCT_RE.replace_all(&text, "$1").into_owned();
    text = collapse_repeats(&text, |c| matches!(c, '.' | '!' | '?'));
    text = collapse_repeats(&text, |c| c == ',');
    text = PUNCT_SPACE_RE.replace_all(&text, "$1 $2").into_owned();
    text = SPACES_RE.replace_all(&text, " ").trim().to_string();

    if is_start {
        let trimmed = text.trim_start_matches([' ', '.', ',', '!', '?', '-']);
        if trimmed.is_empty() {
            String::new()
        } else {
            let mut chars = trimmed.chars();
            let first = chars.next().unwrap().to_uppercase().collect::<String>();
            format!("{first}{}", chars.as_str().to_lowercase())
        }
    } else {
        if text.is_empty() {
            return text;
        }
        let mut chars = text.chars();
        let first = chars.next().unwrap();
        let mut out = format!("{first}{}", chars.as_str().to_lowercase());
        if !out.ends_with(['.', '!', '?']) {
            out.push('.');
        }
        out
    }
}

fn collapse_repeats(text: &str, is_char: impl Fn(char) -> bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut previous: Option<char> = None;
    for c in text.chars() {
        if is_char(c) && previous == Some(c) {
            continue;
        }
        out.push(c);
        previous = Some(c);
    }
    out
}

fn is_punctuation(c: char) -> bool {
    let cp = c as u32;
    (33..=47).contains(&cp)
        || (58..=64).contains(&cp)
        || (91..=96).contains(&cp)
        || (123..=126).contains(&cp)
        || c.is_punctuation()
}

fn basic_tokenize(text: &str, never_split: &HashSet<String>) -> Vec<String> {
    let mut cleaned = String::with_capacity(text.len());
    for c in text.chars() {
        let cp = c as u32;
        if cp == 0 || cp == 0xFFFD || (c.is_control() && !matches!(c, '\t' | '\n' | '\r')) {
            continue;
        }
        cleaned.push(if c.is_whitespace() { ' ' } else { c });
    }
    let mut out = Vec::new();
    for token in cleaned.trim().split_whitespace() {
        if never_split.contains(token) {
            out.push(token.to_string());
            continue;
        }
        let mut current = String::new();
        for c in token.chars() {
            if is_punctuation(c) {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                out.push(c.to_string());
            } else {
                current.push(c);
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    out
}

fn wordpiece(token: &str, vocab: &HashMap<String, u32>, unk: u32) -> Vec<u32> {
    let chars: Vec<char> = token.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    if chars.len() > 100 {
        return vec![unk];
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start < chars.len() {
        let mut end = chars.len();
        let mut found: Option<String> = None;
        while start < end {
            let mut piece: String = chars[start..end].iter().collect();
            if start > 0 {
                piece = format!("##{piece}");
            }
            if vocab.contains_key(&piece) {
                found = Some(piece);
                break;
            }
            end -= 1;
        }
        match found {
            Some(piece) => {
                out.push(vocab[&piece]);
                start = end;
            }
            None => return vec![unk],
        }
    }
    out
}

fn tokenize(sentence: &str) -> (Vec<String>, Vec<String>, Vec<bool>) {
    let mut tokens = Vec::new();
    let mut clean = Vec::new();
    let mut mask = Vec::new();
    let mut last = 0;
    for m in TOKENIZE_SPLIT_RE.find_iter(sentence) {
        push_token(
            &sentence[last..m.start()],
            &TOKENIZE_COND_RE,
            &mut tokens,
            &mut clean,
            &mut mask,
        );
        push_token(
            m.as_str(),
            &TOKENIZE_COND_RE,
            &mut tokens,
            &mut clean,
            &mut mask,
        );
        last = m.end();
    }
    push_token(
        &sentence[last..],
        &TOKENIZE_COND_RE,
        &mut tokens,
        &mut clean,
        &mut mask,
    );
    (tokens, clean, mask)
}

fn push_token(
    raw: &str,
    cond: &Regex,
    tokens: &mut Vec<String>,
    clean: &mut Vec<String>,
    mask: &mut Vec<bool>,
) {
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() == 1 {
        let c = cond.replace_all(&raw.to_lowercase(), "").into_owned();
        let m = !c.is_empty();
        tokens.push(raw.to_string());
        clean.push(c);
        mask.push(m);
    } else {
        for (index, part) in parts.iter().enumerate() {
            let token = if index + 1 < parts.len() {
                format!("{part}-")
            } else {
                (*part).to_string()
            };
            let c = cond.replace_all(&token.to_lowercase(), "").into_owned();
            let m = !c.is_empty() && !(index + 1 == parts.len() && *part == "то");
            tokens.push(token);
            clean.push(c);
            mask.push(m);
        }
    }
}

fn word_ngrams(text: &str) -> Vec<String> {
    let marked = format!("<{text}>");
    let chars: Vec<char> = marked.chars().collect();
    let max_len = text.chars().count() + 3;
    let mut ngrams = Vec::new();
    for n in 1..=max_len {
        if n > chars.len() {
            break;
        }
        for start in 0..=(chars.len() - n) {
            ngrams.push(chars[start..start + n].iter().collect());
        }
    }
    if text.chars().count() < 1 {
        ngrams.push(text.to_string());
    }
    ngrams
}

fn softmax_rows(data: &[f32], classes: usize) -> Vec<Vec<f32>> {
    data.chunks(classes)
        .map(|row| {
            let max = row.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            let mut exp: Vec<f32> = row.iter().map(|v| (v - max).exp()).collect();
            let sum: f32 = exp.iter().sum();
            if sum > 0.0 {
                for v in &mut exp {
                    *v /= sum;
                }
            }
            exp
        })
        .collect()
}

fn argmax(row: &[f32]) -> usize {
    let mut best = 0;
    for (index, value) in row.iter().enumerate() {
        if *value > row[best] {
            best = index;
        }
    }
    best
}

#[allow(clippy::too_many_arguments)]
fn positions(
    word: &str,
    stressed_vowel_ids: &[usize],
    yo_vowel_ids: &[usize],
    vowels: &str,
) -> (Vec<usize>, Vec<usize>, usize, usize) {
    let vowel_ids: Vec<usize> = word
        .chars()
        .enumerate()
        .filter(|(_, c)| vowels.contains(*c))
        .map(|(i, _)| i)
        .collect();
    let ye_ids: Vec<usize> = word
        .chars()
        .enumerate()
        .filter(|(_, c)| *c == 'е')
        .map(|(i, _)| i)
        .collect();
    let stress_positions = stressed_vowel_ids
        .iter()
        .filter(|&&idx| idx < vowel_ids.len())
        .map(|&idx| vowel_ids[idx])
        .collect();
    let yo_positions = yo_vowel_ids
        .iter()
        .filter(|&&idx| idx > 0 && idx - 1 < ye_ids.len())
        .map(|&idx| ye_ids[idx - 1])
        .collect();
    let first = vowel_ids.first().copied().unwrap_or(0);
    (stress_positions, yo_positions, vowel_ids.len(), first)
}

fn accentuate_exception(
    _clean_word: &str,
    raw_word: &str,
    have_stress: bool,
    exc_stress: i32,
    exc_yo: i32,
) -> String {
    if have_stress {
        let positions: Vec<usize> = raw_word
            .chars()
            .enumerate()
            .filter(|(_, c)| *c == STRESS)
            .map(|(i, _)| i)
            .collect();
        let mut chars: Vec<char> = raw_word.chars().filter(|c| *c != STRESS).collect();
        if exc_yo != -1
            && positions.contains(&(exc_yo as usize + 1))
            && (exc_yo as usize) < chars.len()
        {
            let idx = exc_yo as usize;
            chars[idx] = if chars[idx].is_lowercase() {
                'ё'
            } else {
                'Ё'
            };
        }
        for pos in positions {
            chars.insert(pos, STRESS);
        }
        return chars.into_iter().collect();
    }
    let mut chars: Vec<char> = raw_word.chars().collect();
    if exc_yo != -1 && (exc_yo as usize) < chars.len() {
        let idx = exc_yo as usize;
        chars[idx] = if chars[idx].is_lowercase() {
            'ё'
        } else {
            'Ё'
        };
    }
    if exc_stress >= 0 && (exc_stress as usize) <= chars.len() {
        chars.insert(exc_stress as usize, STRESS);
    }
    chars.into_iter().collect()
}

// ------------------------------------------------- stress_fix_ru (fork rules)

fn key(word: &str) -> String {
    word.replace(STRESS, "").to_lowercase().replace('ё', "е")
}

fn with_stress(word: &str, vowel: usize) -> String {
    let vowels = "аеёиоуыэюя";
    let mut out = String::with_capacity(word.len() + 1);
    let mut n = 0i32 - 1;
    for ch in word.replace(STRESS, "").chars() {
        if vowels.contains(ch.to_lowercase().next().unwrap_or(ch)) {
            n += 1;
            if n == vowel as i32 {
                out.push(STRESS);
            }
        }
        out.push(ch);
    }
    out
}

fn stress_fix_rule(words: &[String], gaps: &[String], i: usize) -> Option<usize> {
    if words[i].contains(STRESS) {
        return None;
    }
    let k = key(&words[i]);
    let prev = |j: usize| -> Option<String> {
        if i < j || gaps[i - j + 1..=i].iter().any(|g| !g.trim().is_empty()) {
            return None;
        }
        Some(key(&words[i - j]))
    };
    let nxt = |j: usize| -> Option<String> {
        if i + j >= words.len() || gaps[i + 1..=i + j].iter().any(|g| !g.trim().is_empty()) {
            return None;
        }
        Some(words[i + j].to_lowercase())
    };
    let gen_only = [
        "нет",
        "из",
        "от",
        "без",
        "до",
        "для",
        "у",
        "около",
        "возле",
        "вне",
    ];
    let gen_prep = [
        "из",
        "от",
        "без",
        "до",
        "для",
        "у",
        "около",
        "возле",
        "вне",
        "вдоль",
        "близ",
        "вблизи",
        "напротив",
        "посреди",
        "среди",
        "вокруг",
        "после",
        "кроме",
        "мимо",
        "позади",
    ];
    let u_pronouns = ["нас", "меня", "тебя", "вас", "них", "него", "нее", "неё"];
    match k.as_str() {
        "дома" => {
            if matches!(prev(1).as_deref(), Some("уже" | "еще")) {
                return Some(0);
            }
            if prev(1).as_deref() == Some("все")
                && matches!(prev(2).as_deref(), Some("мы" | "вы" | "они"))
            {
                return Some(0);
            }
            if nxt(1).as_deref() == Some("у")
                && nxt(2)
                    .map(|w| u_pronouns.contains(&w.as_str()))
                    .unwrap_or(false)
            {
                return Some(0);
            }
            if nxt(1).as_deref() == Some("всё") {
                return Some(0);
            }
            None
        }
        "сети" => (prev(1)
            .map(|p| gen_only.contains(&p.as_str()))
            .unwrap_or(false))
        .then_some(0),
        "двери" => {
            let p1 = prev(1);
            let p2 = prev(2);
            (!matches!(p1.as_deref(), Some("на" | "в" | "во"))
                && !matches!(p2.as_deref(), Some("на" | "в" | "во")))
            .then_some(0)
        }
        "среду" => matches!(prev(1).as_deref(), Some("в" | "во")).then_some(0),
        "стоит" => {
            let mut j = 1;
            let mut last = nxt(j);
            while let Some(w) = last.clone() {
                if is_number(&w) {
                    j += 1;
                    last = nxt(j);
                } else {
                    break;
                }
            }
            if j > 1 && last.map(|w| is_currency(&w)).unwrap_or(false) {
                Some(0)
            } else {
                None
            }
        }
        "села" => (!prev(1)
            .map(|p| gen_prep.contains(&p.as_str()))
            .unwrap_or(false))
        .then_some(0),
        _ => None,
    }
}

fn is_number(word: &str) -> bool {
    if word.chars().all(|c| c.is_ascii_digit()) && !word.is_empty() {
        return true;
    }
    NUMBER_RE.is_match(word)
}

fn is_currency(word: &str) -> bool {
    CURRENCY_RE.is_match(word)
}

fn fix_stress(text: &str, stressed: &str) -> String {
    let tin: Vec<String> = STRESS_TOKEN_RE
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .collect();
    let tout: Vec<String> = STRESS_TOKEN_RE
        .find_iter(stressed)
        .map(|m| m.as_str().to_string())
        .collect();
    if tin.len() != tout.len() {
        return stressed.to_string();
    }
    let mut words = Vec::new();
    let mut gaps = Vec::new();
    let mut pos = Vec::new();
    let mut gap = String::new();
    let mut tout = tout;
    for (j, token) in tin.iter().enumerate() {
        let first = token.chars().next().unwrap_or(' ');
        if first.is_alphanumeric() || first == '_' || first == STRESS {
            if key(token) != key(&tout[j]) {
                return stressed.to_string();
            }
            words.push(token.clone());
            gaps.push(gap.clone());
            pos.push(j);
            gap.clear();
        } else {
            gap = token.clone();
        }
    }
    for (wi, &j) in pos.iter().enumerate() {
        if let Some(vowel) = stress_fix_rule(&words, &gaps, wi) {
            tout[j] = with_stress(&tout[j], vowel);
        }
    }
    tout.concat()
}

pub fn load_espeak_phrases(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let mut phrases: Vec<String> = text
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect();
    phrases.sort_by_key(|phrase| std::cmp::Reverse(phrase.chars().count()));
    Ok(phrases)
}

/// Character ranges of `phrases` found in `text`. Accents (U+0301) are
/// ignored for matching but included in the returned ranges.
fn phrase_spans(text: &str, phrases: &[String]) -> (Vec<char>, Vec<(usize, usize)>) {
    #[derive(Clone, Copy)]
    enum Piece {
        Letter(char),
        Space,
        Hyphen,
        Literal(char),
    }

    fn is_alpha(c: char) -> bool {
        c.is_alphabetic()
    }

    fn pattern(phrase: &str) -> Vec<Piece> {
        let mut pieces = Vec::new();
        for c in phrase.chars() {
            if c.is_whitespace() {
                if !matches!(pieces.last(), Some(Piece::Space)) {
                    pieces.push(Piece::Space);
                }
            } else if c == '-' {
                pieces.push(Piece::Hyphen);
            } else if c.is_alphabetic() {
                pieces.push(Piece::Letter(c.to_lowercase().next().unwrap_or(c)));
            } else {
                pieces.push(Piece::Literal(c));
            }
        }
        pieces
    }

    let original: Vec<char> = text.chars().collect();
    let mut normalized = Vec::with_capacity(original.len());
    let mut original_index = Vec::with_capacity(original.len());
    for (index, c) in original.iter().enumerate() {
        if *c == '\u{0301}' {
            continue;
        }
        normalized.push(c.to_lowercase().next().unwrap_or(*c));
        original_index.push(index);
    }
    if normalized.is_empty() {
        return (original, Vec::new());
    }

    let mut spans = Vec::new();
    for phrase in phrases {
        let pieces = pattern(phrase);
        if pieces.is_empty() {
            continue;
        }
        for start in 0..normalized.len() {
            if start > 0 && is_alpha(normalized[start - 1]) {
                continue;
            }
            let mut cursor = start;
            let mut matched = true;
            for piece in &pieces {
                match *piece {
                    Piece::Letter(c) => {
                        if cursor >= normalized.len() || normalized[cursor] != c {
                            matched = false;
                            break;
                        }
                        cursor += 1;
                    }
                    Piece::Space => {
                        let begin = cursor;
                        while cursor < normalized.len() && normalized[cursor].is_whitespace() {
                            cursor += 1;
                        }
                        if cursor == begin {
                            matched = false;
                            break;
                        }
                    }
                    Piece::Hyphen => {
                        while cursor < normalized.len() && normalized[cursor].is_whitespace() {
                            cursor += 1;
                        }
                        if cursor >= normalized.len() || normalized[cursor] != '-' {
                            matched = false;
                            break;
                        }
                        cursor += 1;
                        while cursor < normalized.len() && normalized[cursor].is_whitespace() {
                            cursor += 1;
                        }
                    }
                    Piece::Literal(c) => {
                        if cursor >= normalized.len() || normalized[cursor] != c {
                            matched = false;
                            break;
                        }
                        cursor += 1;
                    }
                }
            }
            if !matched || (cursor < normalized.len() && is_alpha(normalized[cursor])) {
                continue;
            }
            if cursor > start {
                let from = original_index[start];
                let mut to = original_index[cursor - 1];
                while to + 1 < original.len() && original[to + 1] == '\u{0301}' {
                    to += 1;
                }
                spans.push((from, to));
            }
        }
    }
    (original, spans)
}

/// Port of the fork's `remove_stress_for_espeak`. In the live pipeline Silero
/// uses `+`, so this is normally a no-op; kept for parity with the Python
/// function.
#[allow(dead_code)]
pub fn remove_espeak_stress(text: &str, phrases: &[String]) -> String {
    let (original, spans) = phrase_spans(text, phrases);
    let mut remove = vec![false; original.len()];
    for (from, to) in spans {
        for flag in remove.iter_mut().take(to + 1).skip(from) {
            *flag = true;
        }
    }
    let mut out = String::with_capacity(text.len());
    for (index, c) in original.iter().enumerate() {
        if *c == '\u{0301}' && remove[index] {
            continue;
        }
        out.push(*c);
    }
    out
}

/// Replace espeak phrase matches with a space, like `_ESPEAK_REGEX.sub(" ")`.
/// The fork uses this only to decide whether any homograph remains.
pub fn mask_espeak_phrases(text: &str, phrases: &[String]) -> String {
    let (original, spans) = phrase_spans(text, phrases);
    let mut masked = vec![false; original.len()];
    for (from, to) in spans {
        for flag in masked.iter_mut().take(to + 1).skip(from) {
            *flag = true;
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut in_mask = false;
    for (index, c) in original.iter().enumerate() {
        if masked[index] {
            if !in_mask {
                out.push(' ');
                in_mask = true;
            }
        } else {
            out.push(*c);
            in_mask = false;
        }
    }
    out
}

pub fn pre_mark(text: &str) -> String {
    PRE_MARK_RE.replace_all(text, "$1$2хрен+а").into_owned()
}
