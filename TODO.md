# TODO

## Bugs

- [ ] With `use_project_name_only`, include and exclude patterns see an unmapped repo folder by its project name, while push matched the local encoded folder name. A pattern written for the encoded name can miss on pull (`FilterConfig::pattern_path` in `src/filter.rs`).
- [ ] A line appended to a transcript, `history.jsonl` or `MEMORY.md` after the final re-read and before the rename is lost (`write_entries_with` in `src/parser.rs`, `write_merged_with` in `src/artifacts/engine.rs`, `remove_lines_added_by_pull` and `restore_whole_file` in `src/undo/restore.rs`).
- [ ] `purge` re-checks each session right before deleting it, but a line written between that re-check and the delete is lost (`apply` in `src/purge.rs`).
- [ ] The push summary lists a repo transcript it skipped (a Git LFS pointer, or a copy that kept changing) as added or modified, and `plan_push` counts a repo copy it can't parse as added on every push (`src/sync/push.rs`).
- [ ] When Claude Code creates a transcript during a pull, the pull appends the repo lines to it, but `undo pull` can't remove them: the file isn't in the snapshot or in the created files (`create_transcript` in `src/sync/pull.rs`).
