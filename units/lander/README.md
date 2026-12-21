# Lander

Port in progress for #2410. No runnable service until the contract and lease changes land.

Source at `d58c72843033e429dcbab7c916090f981c475408` includes #2592 and #2630.

- `crates/gh/src/land/queue.rs` supplies the fold, order and age of pending asks.
  Request ids replace note sequence numbers. A drop also matches the entry revision.
- `crates/proto/src/review_{facts,policy,judge}.rs` supply the judgement and dated
  fixtures. The rules unit keeps the document and archive. The TOML reader runs in tests only.
- `redact.rs` uses the subset of the proto diagnostics already copied by the rules unit.
- `crates/forge/src/forge/{git,forgejo/land}.rs` supply the isolated Git workspace,
  merge and mirror staging. The atomic push takes the epoch pattern from
  `crates/release/src/release_back/git.rs`. Recovery fences before reading primary.
