# TODO

## Bugs

- [ ] An edit that rewrites a whole file (`MEMORY.md`, `settings.json`, a skill) between pull's or undo's last re-read and its rename is lost. Claude Code takes no lock on these files (`replace_unless_changed` in `src/live_file.rs`, `write_atomic` in `src/artifacts/engine.rs`).
- [ ] A session that opened a transcript before `undo pull` renamed over it, and writes more than 10 ms later, loses that line (`replace_unless_changed` in `src/live_file.rs`). On Windows nothing is checked after the rename.
- [ ] Choosing `remote` for a transcript in the conflict menu replaces the local file without a re-check, so a line written after the snapshot is lost (`apply_resolutions` in `src/interactive_conflict.rs`).
- [ ] Two `claude-code-sync` runs on one machine at the same time aren't locked against each other.
