//! Keeps the GPU in P8 while nobody talks to the model.
//!
//! A Tesla P4 with a loaded CUDA context stays in P0 and draws ~24 W doing
//! nothing; forced to P8 it draws ~8 W, and the model stays in video memory.
//! The card is polled: any load returns control to the driver at once, a few
//! quiet seconds bring P8 back. Runs on the PVE host, which owns the driver.
//!
//! `orbita-gpu-idle --restore` only hands control back to the driver: a forced
//! state outlives the process, so systemd runs it after every stop or crash.

mod gpu;
mod policy;

use std::time::Duration;

use anyhow::{Error, Result, bail};
use tokio::signal::unix::{SignalKind, signal};

use gpu::Gpu;
use policy::{IdlePolicy, State};

/// Hands the card back to the driver on every exit path.
struct Restore<'a>(&'a Gpu);

impl Drop for Restore<'_> {
    fn drop(&mut self) {
        match self.0.set(State::Auto) {
            Ok(()) => tracing::info!("driver controls the card again"),
            Err(error) => tracing::error!("restoring automatic control failed: {error:#}"),
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    orbita_core::init_tracing();
    let restore_only = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--restore") => true,
        Some(other) => bail!("unknown argument {other}; usage: orbita-gpu-idle [--restore]"),
    };
    let poll_ms: u64 = orbita_core::env_parse("GPU_IDLE_POLL_MS", 100).map_err(Error::msg)?;
    let after_ms: u64 = orbita_core::env_parse("GPU_IDLE_AFTER_MS", 3000).map_err(Error::msg)?;
    if poll_ms == 0 {
        bail!("GPU_IDLE_POLL_MS must be positive");
    }

    let gpu = Gpu::open()?;
    let _restore = Restore(&gpu);
    if restore_only {
        return Ok(());
    }

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut poll = tokio::time::interval(Duration::from_millis(poll_ms));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut policy = IdlePolicy::new(after_ms.div_ceil(poll_ms));
    tracing::info!(poll_ms, after_ms, "watching the card");

    loop {
        tokio::select! {
            _ = terminate.recv() => return Ok(()),
            _ = interrupt.recv() => return Ok(()),
            _ = poll.tick() => {
                if let Some(state) = policy.observe(gpu.utilization()?) {
                    gpu.set(state)?;
                    tracing::debug!(?state, "switched");
                }
            }
        }
    }
}
