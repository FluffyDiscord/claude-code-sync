# TODO

## Bugs

Data loss:

- [ ] `Snapshot::save_to_disk` writes the snapshot in place with `fs::write`, so a run killed mid-write leaves a torn snapshot and `undo pull` can't load it (`src/undo/snapshot.rs`).

Wrong behavior:

- [ ] `history clear` and `remote remove` never ask. `cleanup-snapshots --interactive` deletes without asking outside a terminal (`src/handlers/history.rs`, `src/sync/remote.rs`, `src/handlers/cleanup.rs`).
- [ ] A conflict resolved in the menu or saved as a keep-both copy still shows as "Pending" in `report`. The outcome is recorded on a clone, and the report is built from the detector's conflicts (`src/sync/pull.rs`).
- [ ] An empty `CLAUDE_CODE_SYNC_NO_UPDATE=` still skips the update check; the path variables treat an empty value as unset (`update_before_sync` in `src/self_update.rs`).
- [ ] `status` and `remote show` print an empty branch name on a detached `HEAD` (`current_branch` in `src/sync/status.rs`, `src/sync/remote.rs`).

Project:

- [ ] CI on Windows fails in `a_partial_clone_reads_the_committed_copies_it_never_downloaded`: `plan.unsynced` is 1 instead of 0 when the committed copy has to be fetched into a sparse partial clone. Ubuntu and macOS pass (`tests/test_purge.rs:538`, `src/purge.rs`).

## Cleanup

- [ ] Remove `compact_duplicated_objects` with its call in push and its test once every machine has pushed once on v0.5.7 or newer. It lists every object of a partial clone on every push (`src/git/mod.rs`).
- [ ] Remove multi-repo support: the `repos` map and `active_repo` in `state.json`, the repo selector in `config`, and per-repo `remote` handling. The tool needs one repo and one branch; removing it is a redesign (`src/sync/state.rs`, `src/handlers/config/repo_select.rs`, `src/sync/remote.rs`).
- [ ] `Snapshot.git_commit_hash` and the `commit_hash` parameter of `Snapshot::create` are never read in production; push undo uses the history record's `commit_hash` (`src/undo/snapshot.rs`).
