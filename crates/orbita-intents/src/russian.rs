//! Russian plurals and spoken durations shared by the deterministic intents.

/// Pick the plural form for `n` (`1 минуту`, `2 минуты`, `5 минут`).
pub fn plural<'a>(n: i64, one: &'a str, few: &'a str, many: &'a str) -> &'a str {
    let tail = n.rem_euclid(100);
    if (11..=14).contains(&tail) {
        return many;
    }
    match n.rem_euclid(10) {
        1 => one,
        2..=4 => few,
        _ => many,
    }
}

/// espeak reads bare digits as masculine («один минуту»), so spell out 1/2
/// with the right gender before they reach TTS.
fn numeral(amount: i64, feminine: bool) -> String {
    match (amount, feminine) {
        (1, true) => "одну".to_owned(),
        (1, false) => "один".to_owned(),
        (2, true) => "две".to_owned(),
        (2, false) => "два".to_owned(),
        _ => amount.to_string(),
    }
}

/// `на две минуты`, `на один час`, `на 30 секунд`.
pub fn duration_phrase(seconds: u64) -> String {
    if seconds.is_multiple_of(3600) {
        let hours = (seconds / 3600) as i64;
        format!(
            "на {} {}",
            numeral(hours, false),
            plural(hours, "час", "часа", "часов")
        )
    } else if seconds.is_multiple_of(60) {
        let minutes = (seconds / 60) as i64;
        format!(
            "на {} {}",
            numeral(minutes, true),
            plural(minutes, "минуту", "минуты", "минут")
        )
    } else {
        let seconds = seconds as i64;
        format!(
            "на {} {}",
            numeral(seconds, true),
            plural(seconds, "секунду", "секунды", "секунд")
        )
    }
}

/// `одну минуту` / `два часа` for a reminder amount and its unit word.
pub fn amount_phrase(amount: i64, unit: &str) -> String {
    if unit.starts_with("час") {
        format!(
            "{} {}",
            numeral(amount, false),
            plural(amount, "час", "часа", "часов")
        )
    } else {
        format!(
            "{} {}",
            numeral(amount, true),
            plural(amount, "минуту", "минуты", "минут")
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_plural_forms() {
        assert_eq!(plural(1, "час", "часа", "часов"), "час");
        assert_eq!(plural(3, "час", "часа", "часов"), "часа");
        assert_eq!(plural(11, "час", "часа", "часов"), "часов");
        assert_eq!(plural(21, "минуту", "минуты", "минут"), "минуту");
    }

    #[test]
    fn speaks_durations() {
        assert_eq!(duration_phrase(120), "на две минуты");
        assert_eq!(duration_phrase(60), "на одну минуту");
        assert_eq!(duration_phrase(3600), "на один час");
        assert_eq!(duration_phrase(30), "на 30 секунд");
        assert_eq!(amount_phrase(25, "минут"), "25 минут");
        assert_eq!(amount_phrase(2, "часа"), "два часа");
        assert_eq!(amount_phrase(1, "минуту"), "одну минуту");
    }
}
