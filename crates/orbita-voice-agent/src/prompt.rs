//! The whole system prompt. Keep it short: every token here is prompt work
//! before the model can start answering.

pub const SYSTEM_PROMPT: &str = "Ты Орбита, голосовой помощник. Отвечай по-русски кратко: одно-два предложения. \
     Не выдумывай действия с устройствами. Если не знаешь — скажи.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_stays_short() {
        let words = SYSTEM_PROMPT.split_whitespace().count();
        assert!(words < 40, "system prompt has {words} words");
        assert!(SYSTEM_PROMPT.chars().count() < 200);
    }
}
