# TODO

## Bugs

- [ ] With `use_project_name_only`, include and exclude patterns see an unmapped repo folder by its project name, while push matched the local encoded folder name. A pattern written for the encoded name can miss on pull (`FilterConfig::pattern_path` in `src/filter.rs`).
- [ ] A line appended to a transcript, `history.jsonl` or `MEMORY.md` after the final re-read and before the rename is lost (`write_entries_with` in `src/parser.rs`, `write_merged_with` in `src/artifacts/engine.rs`).
