use anyhow::{Context, Result, bail};
use orbita_voice_agent::{Config, measure_once};

#[tokio::main]
async fn main() -> Result<()> {
    orbita_core::init_tracing();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    match arguments.first().map(String::as_str) {
        Some("measure") => measure(&arguments[1..]).await,
        Some("serve") => serve(&arguments[1..]).await,
        _ => {
            eprintln!("usage: orbita-voice-agent measure --text TEXT [--repeat N] [--no-system]");
            std::process::exit(2);
        }
    }
}

async fn measure(arguments: &[String]) -> Result<()> {
    let mut config = Config::from_env()?;
    let mut text = None;
    let mut repeat = 1usize;
    let mut no_system = false;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--text" => {
                index += 1;
                text = Some(
                    arguments
                        .get(index)
                        .context("--text needs a value")?
                        .clone(),
                );
            }
            "--repeat" => {
                index += 1;
                repeat = arguments
                    .get(index)
                    .context("--repeat needs a value")?
                    .parse()
                    .context("--repeat must be a number")?;
            }
            "--no-system" => no_system = true,
            "--model" => {
                index += 1;
                config.model = arguments
                    .get(index)
                    .context("--model needs a value")?
                    .clone();
            }
            "--base-url" => {
                index += 1;
                config.base_url = arguments
                    .get(index)
                    .context("--base-url needs a value")?
                    .clone();
            }
            other => bail!("unknown argument: {other}"),
        }
        index += 1;
    }
    let text = text.context("--text is required")?;
    if no_system {
        config.system_prompt.clear();
    }
    for run in 1..=repeat {
        let measurement = measure_once(&config, &text).await?;
        println!(
            "{}",
            serde_json::to_string(&serde_json::json!({
                "run": run,
                "model": config.model,
                "base_url": config.base_url,
                "prompt_tokens": measurement.prompt_tokens,
                "completion_tokens": measurement.completion_tokens,
                "ttft_ms": measurement.ttft_ms,
                "total_ms": measurement.total_ms,
                "decode_tokens_per_second": measurement.decode_tokens_per_second,
                "text": measurement.text,
            }))?
        );
    }
    Ok(())
}

async fn serve(arguments: &[String]) -> Result<()> {
    let mut config = Config::from_env()?;
    let mut host = "127.0.0.1".to_owned();
    let mut port = 8083u16;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--host" => {
                index += 1;
                host = arguments
                    .get(index)
                    .context("--host needs a value")?
                    .clone();
            }
            "--port" => {
                index += 1;
                port = arguments
                    .get(index)
                    .context("--port needs a value")?
                    .parse()
                    .context("--port must be a number")?;
            }
            "--model" => {
                index += 1;
                config.model = arguments
                    .get(index)
                    .context("--model needs a value")?
                    .clone();
            }
            "--base-url" => {
                index += 1;
                config.base_url = arguments
                    .get(index)
                    .context("--base-url needs a value")?
                    .clone();
            }
            other => bail!("unknown argument: {other}"),
        }
        index += 1;
    }
    orbita_voice_agent::serve(config, &host, port).await
}
