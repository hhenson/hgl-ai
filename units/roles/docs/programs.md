# Programs of landed main

An implementor or a reviewer can run the programs of `request.programs` (`cmd.roles.turn.v3`, hgl-ai#7877).
The contract is `contracts/README.md`, "Programs of landed main in a turn". The bridge chooses, fetches and checks them.
Another role's turn ignores the field.

- Before the prompt, roles resolves the binding's session directory and makes one directory in its own temporary directory, with a file for each program that is there.
  It goes with the turn.
- Cap gets that directory and each `dir` as `--readable`, so the turn reads and starts them and writes neither.
- The directory is last on PATH.
  A seat adaptor adds Cargo's `bin` at the end where PATH lacks it, so roles adds the same one before its own: the author's `CARGO_HOME/bin` where author Cargo is enabled, else the configured `[seat-<runtime>] home` or account home's `.cargo/bin` for Agy and Kimi, else `$HOME/.cargo/bin` on Linux.
  On macOS without author Cargo, Codex and Claude receive a new scratch home created inside cap after launch.
- No directory of a tar is on PATH, so a file beside a program is no command.
- A file there is a short `sh` script.
  It starts `dir`/`file` by that path, with the arguments as given.
  It sets `HOME`, `CARGO_HOME`, and `CARGO_TARGET_DIR` inside `programs-home` in the run's `TMPDIR`, which cap makes for the run and removes, and unsets the `XDG_*` directories.
  So caches, Cargo build caches, and temporary files stay in the turn's private scratch.
- A name that PATH has already gets no file, including relative and empty PATH components resolved against the checkout and the adaptor's Cargo `bin`.
- A row gets no file either where its directory or program is not there, where the program is a link out of `dir`, or where `dir` or the temporary entries directory overlaps the task, checkout, or session directory.
- The prompt has one line for each row (`skills/programs.md` is the text before them): what it was built from and when, or why it is not there. Nothing here stops a turn.
- Without rows, prompt and sandbox are as they were.

The prompt's rules on builds and tests stay: a run of such a program is no build or test of the change.
