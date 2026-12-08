# orbita — agent rules

- Rust only; Python/TS/JS are not accepted. `cargo run -p xtask -- policy`
  enforces this and the other checks below.
- One branch `main`; push only when the owner asks.
- Before saying done: `cargo run -p xtask -- gates` and `-- policy` must pass.
- Keep only current `spec/plan/state/README`; history lives in git.
- Never commit secrets, voice recordings or private requests.
- State the verification level; never present offline work as a live-station test.
- Do not weaken tests to fit wrong behaviour; the working stand and spec win.
- Remote control: use `systemctl`, an explicit PID or a lock file — not `pgrep`/
  `pkill -f` over SSH. Pass long commands as a file/stdin, and wait on health or
  a lock, not on a process name.
