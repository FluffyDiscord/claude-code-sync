# Architecture

How `claude-code-sync` moves Claude Code history and settings through a git repository. Commands, flags and the config table are in the [README](../README.md#commands). Known bugs are in [TODO.md](../TODO.md).

- [Module map](#module-map)
- [Sync flow](#sync-flow)
- [Sync repo layout](#sync-repo-layout)
- [Project map](#project-map)
- [Pull merge](#pull-merge)
- [Artifacts engine](#artifacts-engine)
- [Purge](#purge)
- [Undo, snapshots and history](#undo-snapshots-and-history)
- [Self-update](#self-update)
- [Environment variables](#environment-variables)
- [Config and state files](#config-and-state-files)

## Module map

Every git call shells out to the `git` CLI, so hooks, LFS and credential helpers work as they do for the user. **Start new git calls with `git::build_git_command()`.** In runs without the run lock (`status`, `report`, previews and dry runs) it sets `GIT_OPTIONAL_LOCKS=0`, so their `git status` never takes the index lock a concurrent sync needs. Runs that hold the run lock leave optional locks on: `git status` then saves the stat data of the files it re-hashed, so a sync hashes files it didn't change only once, not on every `git status`.

| Path | Holds |
|---|---|
| `src/main.rs` | The clap CLI. It takes the [run lock](#run-lock) for commands that change data (`changes_data`), runs onboarding before every command except `init`, `config` and `self-update` when `state.json` is missing, and runs `sync` when no subcommand is given. |
| `src/lib.rs` | The module list and `VerbosityLevel`. |
| `src/config.rs` | `ConfigManager`: the config directory and every file path inside it. |
| `src/filter.rs` | `FilterConfig` (the `config.toml` schema and its validation), the per-transcript include filter and the `config` setters. |
| `src/parser.rs` | JSONL entry parsing, `ConversationSession` (a one-pass summary of a transcript), the transcript writers that append missing lines, `TranscriptBusy` and Git LFS pointer detection. |
| `src/merge.rs` | `SmartMerger`, the transcript merge, and `lines_to_append`, the line comparison every transcript merge uses. |
| `src/conflict.rs` | `ConflictDetector`, the keep-both file naming and the `conflicts/` folder in the config directory. |
| `src/interactive_conflict.rs` | The fallback for transcripts smart merge can't handle, including the keep-both copy, plus `is_interactive` and `ask_confirmation`. |
| `src/datetime.rs` | Date-time helpers on `time`: RFC 3339 parse, "now", Unix milliseconds and the shared display formats. |
| `src/later_timestamps.rs` | `keep_later_timestamps`: merges two files that differ only in date-times. |
| `src/live_file.rs` | Rewrites and deletes files a running Claude Code may be writing, the filesystem check and the clean-up of left-behind copies (see [Files Claude Code is writing](#files-claude-code-is-writing)). |
| `src/run_lock.rs` | The per-machine [run lock](#run-lock) and the checks every locked run starts with. |
| `src/merge_tool.rs` | The per-file `remote` / `local` / `merge` / `stop` prompt, the external merge tool runner and `split_command`. |
| `src/project_map.rs` | Path encoding, project ids, repo-to-local folder names, the push-side machine check, the sparse checkout list and the move into mapped ids. |
| `src/purge.rs` | Retention window, purge plan, deletion and the purge commit. |
| `src/report.rs` | The conflict report in JSON, markdown or text. |
| `src/self_update.rs` | Release lookup, download, checksum, binary swap and restart. |
| `src/logger.rs` | Logging to stdout and the log file, and the log's weekly rotation (see [Logging](#logging)). |
| `src/progress.rs` | Progress bar and spinner helpers. |
| `src/onboarding.rs` | The first-run wizard and the init TOML (`InitConfig`). |
| `src/git/mod.rs` | `GitRepo`: init, sparse clone, remotes, pull with conflict settling, staging, commit, push with pack tidying, sparse checkout. |
| `src/git/attributes.rs` | The managed `.gitattributes` rules and the renormalize pathspec. |
| `src/git/lfs.rs` | `git lfs install --local` and the LFS attribute lines. |
| `src/sync/mod.rs` | `sync_bidirectional`, `limit_checkout`, `commit_sync_attributes` and the changed-artifacts listing. |
| `src/sync/pull.rs`, `src/sync/push.rs` | The pull and push pipelines. |
| `src/sync/discovery.rs` | The Claude directory, transcript discovery and project-name helpers. |
| `src/sync/summary_cache.rs` | The transcript summary cache. |
| `src/sync/init.rs`, `remote.rs`, `state.rs`, `status.rs` | `init`, `remote`, `state.json` and `status`. |
| `src/artifacts/registry.rs` | The artifact categories and the per-machine toggles. |
| `src/artifacts/engine.rs` | Artifact push, push preview, pull planning, pull apply, synced hashes and the managed `.gitignore`. |
| `src/artifacts/denylist.rs` | Paths that never sync. |
| `src/artifacts/tokens.rs` | `__HOME__` / `__CLAUDE_DIR__` path tokens. |
| `src/artifacts/tracked.rs` | The per-machine record of synced paths, hashes and memory indexes. |
| `src/artifacts/union_jsonl.rs`, `memory_index.rs` | The prompt-history union merge and the `MEMORY.md` three-way merge. |
| `src/history/` | `OperationRecord`, `OperationHistory` storage, `OperationType`, `SyncOperation` and per-conversation summaries. |
| `src/undo/` | Snapshots, restore, undo of pull and push, previews, snapshot cleanup and the line identities that let `undo pull` remove only pulled lines. |
| `src/handlers/` | Command handlers: `config` (wizard, interactive menu, repo selector, export), `history`, `undo`, `purge`, `cleanup-snapshots`, onboarding. |

## Sync flow

`sync` runs these steps in order. A failing pull or purge stops it; a failing update check only logs a warning.

```mermaid
flowchart TD
    A[claude-code-sync sync] --> B{state.json exists?}
    B -- no --> C[init TOML, else onboarding wizard]
    B -- yes --> D[self-update check]
    C --> D
    D --> E[pull]
    E --> X{answered no to Pull?}
    X -- yes --> Z[stop, no push]
    X -- no --> F{purge_after_sync?}
    F -- yes --> G[purge]
    F -- no --> H[push]
    G --> H
```

`sync` always fetches from and pushes to the remote; `--fetch-remote` and `--push-remote` exist only on `pull` and `push`.

The branch is the one checked out in the sync repo; the remote is always `origin`.

- A pull or push that talks to `origin` resolves it with `GitRepo::checked_out_branch`. On a detached HEAD that fails with `The sync repository has no branch checked out (detached HEAD) …`, after the sparse checkout and before anything is fetched, written or committed.
- With `--fetch-remote false`, `--push-remote false` or no remote, a detached HEAD is accepted and the run stays local.
- When `init` or `remote set` adds a remote to a repo without commits, the local branch takes the remote's default branch name (`git ls-remote --symref`).

### Run lock

Nothing to do unless you add a command. `main` calls `run_lock::lock_this_run` before onboarding when `changes_data` says the command changes data, or onboarding will run. Commands that don't lock:

- `status`, `report`, `remote show`, and `history` except `clear`
- `config --show` without `--interactive` or `--wizard`, and `config --export`
- `undo --preview`, `purge --dry-run`, `cleanup-snapshots --dry-run` and `self-update --check`

`lock_this_run` runs these steps:

1. Take `File::try_lock` on `<config dir>/claude-code-sync.lock`. The file opens for writing, else read-only. A held lock fails with `Another claude-code-sync run is in progress on this machine. …`. A filesystem that can't lock logs a warning, and the run continues unlocked.
2. Run `live_file::check_filesystems` once per filesystem (`st_dev` on Unix, the volume prefix on Windows) over the canonical paths of the Claude dir, the config dir, every folder step 4 covers, the parent folder of each file category's link target, and the sync repo's git dir (the `gitdir:` target when `.git` is a file, the repo root when there is no `.git`). Missing directories are skipped.
3. [Rotate the log](#logging).
4. [Clean up left-behind copies](#left-behind-copies) in every category folder (the whole tree), the parent folder of each file category, the top level of the Claude dir, and the whole `<config dir>/conflicts` tree.

The lock is held until the process exits. `self-update`'s restart releases it before it starts the new binary on Windows; on Unix the descriptor closes on `exec`.

### Pull

1. Load `state.json` and `config.toml`, set the sparse checkout (see [Sparse checkout](#sparse-checkout)), then resolve the branch (see [Sync flow](#sync-flow)).
2. Commit the managed `.gitattributes` rules when the working tree is clean and the rules are missing (`commit_sync_attributes`, message `Store text files with LF and merge append-only files`).
3. Note `HEAD`. With a remote in `state.json` and `--fetch-remote` on, merge `origin/<branch>` (see [Pull merge](#pull-merge)), then run step 2 again.
4. Discover transcripts in `~/.claude/projects` and in `<sync repo>/<sync_subdirectory>` with the same filter, and pair each repo transcript with its local destination (see [Project map](#project-map)). An existing local file that discovery left out, such as one over `max_file_size_bytes`, is read and paired too, so it's merged rather than replaced.
5. Mark the [conflicts](#transcript-smart-merge) and plan the artifact changes.
6. With `--interactive` in a terminal, ask `Pull?`. Answering no runs `git reset --keep` back to the `HEAD` noted in step 3 (only when the merge moved it) and stops: `~/.claude` stays untouched, no snapshot is saved, and `sync` skips its push.
7. Save a [snapshot](#snapshots) of what the pull will touch.
8. Smart-merge every conflict into its local file. [Transcript smart merge](#transcript-smart-merge) covers transcripts Claude Code is still writing and the fallback for conflicts smart merge can't handle.
9. Create the repo transcripts that don't exist locally. Each is copied to a temp file in the destination folder and renamed into place only while no file exists there. When Claude Code created the file during the pull, the repo lines it lacks are appended to it instead. That file isn't counted as created: `undo pull` removes those lines and keeps the file.
10. Log the repo files that have no local project, per project (see [Names](#names)).
11. Apply the artifact plan, then record the synced hashes.
12. Add the hash of every file the pull wrote or created to the snapshot, and append the operation to the history. The history entry points at the snapshot even when updating the snapshot fails. Then write `<config dir>/latest-conflict-report.json` from every conflict of step 5.
13. Print the summary, then [prune old snapshots](#snapshots).

Steps 8–11 run as one write phase. When it fails, step 12 still runs before the error is returned, and the error says to run `undo pull`, which reverts what was written. A pull that stops before step 8 leaves the previous conflict report.

### Push

1. Refuse to run while a `MERGE_HEAD` left by an interrupted pull exists. The error says to run `pull` first. `stage_all` refuses the same way.
2. Set the sparse checkout, then resolve the branch (see [Sync flow](#sync-flow)).
3. Discover every local transcript, ignoring `mapped_projects_only` but applying the other filters. Drop folders named after another machine's home before reading their transcripts (see [What each side syncs](#what-each-side-syncs)).
4. With `use_project_name_only`, warn about local folders that share a project name; their sessions land in one repo folder.
5. Plan which transcripts to copy. A transcript with no `cwd` can't get a project name under `use_project_name_only`; it's skipped and counted as `Skipped (no cwd)`.
6. With `--interactive` in a terminal, print the pending moves into mapped ids, the transcript plan and the artifact preview, then ask `Push?`. Answering no stops here, before anything is written to the repo or the tracked record.
7. With `enable_lfs`, run `git lfs install --local` and add the LFS lines. Missing `git-lfs` stops the push.
8. Write the managed `.gitattributes` rules.
9. Move repo folders stored under an encoded path into their mapped id (see [Move into mapped ids](#move-into-mapped-ids)).
10. Copy each transcript that has entries the repo copy lacks, compared by `uuid`, or by the entry's JSON for entries without one:
    - A missing repo copy, or one with no entries the local file lacks, is replaced by the local file.
    - When the repo copy also has entries the local file lacks, only the local-only lines are appended to it. A repo copy ending in a half-written line has that fragment dropped first, with a warning.
    - A repo copy with lines the parser rejects keeps every raw line. Local lines whose `uuid` (read from the plain JSON) or exact text it lacks are appended, with a warning.
    - A repo copy that is a Git LFS pointer is skipped with a warning.
    - A repo copy that keeps changing while push writes it is skipped too; the push still succeeds.
    - The plan and the summary count a skipped repo copy as unchanged, and one the parser rejects as modified only when it lacks a local line.
11. Push the artifacts, record the synced hashes and rewrite the [managed `.gitignore`](#managed-gitignore) block.
12. Stage everything with `git -c core.safecrlf=false add -A` (plus `--sparse` on a sparse checkout). When the staged `.gitattributes` differs from `HEAD`'s, `git add --renormalize` runs too, so a transcript leaving LFS is committed as its real content. It covers only `*.jsonl` when every changed line is a rule for a `.jsonl` pattern, else the whole repo.
13. When anything is staged, commit. The default message is `Sync <n> sessions, <m> artifacts at <YYYY-MM-DD HH:MM:SS> UTC` (`build_push_commit_message`). `<n>` counts the transcripts step 10 added or modified, and `<m>` the artifacts step 11 added, modified or deleted. A count of 1 takes the singular, a part with a count of 0 is left out, and with both at 0 the message is `Sync at …`. Then record the operation with the commit before it.
14. With a remote and `--push-remote` on (the default), run `git push origin <branch>` when the branch has commits `origin/<branch>` lacks, or `origin/<branch>` isn't known yet. That includes commits left by an earlier failed push, so it runs even when step 13 had nothing to commit.
15. Print the summary, then [prune old snapshots](#snapshots).

A failed `git push` makes `push` and `sync` exit with an error after the summary. The local commit and its history entry stay.

After a successful `git push`, `GitRepo::push` tidies the packs. A failure here only logs a warning:

- Unless `pack.windowMemory` is set, it's set to `(4096 − 1024) / <CPU threads>` MB.
- In a partial clone (`remote.origin.promisor=true`), `git repack -d -q` runs and every pack without a `.mtimes` file gets a `.promisor` marker. Without the marker, every later fetch copies the full snapshot those objects reach into a new pack.
- When the packs hold more than twice as many objects as there are distinct ones, `git repack -a -d -q` runs once.

Reading a local transcript stops at the length discovery measured. A last line with no newline that doesn't parse is skipped, so a session Claude Code is still writing doesn't stop the push; the next push takes the finished line.

## Sync repo layout

```
<sync repo>/
  .gitattributes          managed rules, plus LFS lines when enable_lfs is on
  .gitignore              managed never-sync block between marker comments
  projects/               sync_subdirectory
    <id>/                 a mapped project
    <encoded path>/       an unmapped project, e.g. -home-user-work-app
      <session>.jsonl
      <session>/subagents/...jsonl
      <session>/tool-results/...
      memory/MEMORY.md, memory/*.md
      images, PDFs and other attachments
  artifacts/
    settings/ memory/ skills/ agents/ commands/ rules/ hooks/
    plugins/ plans/ todos/ prompt-history/
    <category>/.synced    marker in skills, agents, commands, rules and hooks
```

Attachments and project memory (the `attachments` category) sit in the project folders beside the transcripts, not under `artifacts/`.

`sync_subdirectory` defaults to `projects`. It can't be `artifacts` or `.`, be absolute, or contain `..`.

### Managed `.gitattributes`

These lines are appended when missing; existing lines stay:

```
* text=auto eol=lf
*.pdf binary
*.bat text eol=crlf
*.cmd text eol=crlf
*.jsonl merge=union
MEMORY.md merge=union
```

- `merge=union` keeps transcripts that two machines appended to out of the conflict resolver.
- With `enable_lfs`, each `lfs_patterns` entry adds `<pattern> filter=lfs diff=lfs merge=lfs -text`.
- Transcripts and prompt history stay out of LFS. A pattern ending in `.jsonl` is skipped with a warning, and writing the managed rules removes any `filter=lfs` line whose pattern ends in `.jsonl`.
- `init`, onboarding and push write the rules. Pull commits them on a clean working tree (pull step 2), renormalizing as in push step 12, so CRLF files are stored with LF in the same commit.

### Managed `.gitignore`

Push rewrites the block between `# >>> claude-code-sync managed block — do not edit inside` and `# <<< claude-code-sync managed block`. Lines outside the block stay. The globs mirror the [denylist](#secrets-guard).

## Project map

The project map gives a project one folder name in the repo on every machine. Usage is in the [README](../README.md#project-map).

### Names

- An encoded path replaces every UTF-16 unit that isn't an ASCII letter or digit with `-`: `/home/user/.config-dir` becomes `-home-user--config-dir`.
- A project map entry is `id = "/absolute/path"` in `[project_map]`. The id must be a plain folder name: not empty, `.` or `..`, and without `/` or `\`. The path must be absolute and written in normalized form.
- `--map-project <id>=<path>` sets the id; `--map-project <path>` uses the path's folder name. An id already mapped to another path is refused. Two ids whose paths encode to the same folder are refused.

A local folder becomes a repo folder like this:

| Local folder | Repo folder |
|---|---|
| Encodes a mapped path | The id. |
| Unmapped, `use_project_name_only` on | The last folder name of the transcript's first `cwd`. |
| Unmapped otherwise | The encoded name itself. |

The sparse checkout list and the attachments category have no single transcript, so they take the first `cwd` found in the folder's transcripts, sorted by name.

A repo folder goes back to a local folder like this:

| Repo folder | Local folder |
|---|---|
| A mapped id | The encoded form of the mapped path. |
| Anything, `use_project_name_only` on | The one local folder named `<name>` or ending in `-<name>`. With none or several, the files are skipped. |
| Anything else | The same name, if it exists locally or looks encoded (`-…` or `X--…`). Otherwise the files are skipped. |

Skipped pull files, transcripts and attachments alike, are collected per project and logged as one table, or one line per file with `warn_each_skipped_file`.

### What each side syncs

With `mapped_projects_only` on (the default):

| Data | Push | Pull |
|---|---|---|
| Transcripts | Every local folder, mapped or not. | Mapped projects only. |
| Attachments and project memory | Mapped projects only. | Mapped projects only. |
| Artifacts | Every enabled category. | Every enabled category. |

With it off, both sides cover every project. Attachments and project memory also need `exclude_attachments` off.

With `mapped_projects_only` on, push also drops a local folder named after another machine's home unless it's mapped. The check ignores ASCII case:

- A folder equal to this machine's encoded home, or under it, belongs here.
- `--…` (a Windows share) belongs to another machine, except on Windows.
- `-home-…`, `-users-…` and `X--users-…` belong to another machine.
- Anything else belongs to another machine when its drive-letter form (`X--…`) doesn't match this OS.

### Sparse checkout

`limit_checkout` runs before every pull, push and `purge` command.

- With `mapped_projects_only` on, it runs `git sparse-checkout set --cone --skip-checks --` with `artifacts` plus `<sync_subdirectory>/<dir>` for every mapped id, every mapped path's encoded name and the repo folder of every local project folder. Root files like `.gitattributes` are always checked out.
- With `mapped_projects_only` off, it runs `git sparse-checkout disable` on a sparse checkout.
- An unchanged cone list skips the call.
- Before setting a cone, a repo with an `origin` whose `remote.origin.partialclonefilter` isn't `blob:none` gets `remote.origin.promisor=true` and `partialclonefilter=blob:none`.
- `init --remote` without `--local`, `init --clone` and onboarding clone with `--filter=blob:none --sparse`.
- If setting the cone fails while `mapped_projects_only` is on, the current checkout stays and a warning is logged. With it off, the failure stops the command.

### Move into mapped ids

On every push, a repo folder under a mapped path's encoded name moves into `<sync_subdirectory>/<id>/`:

- A file missing under the id is moved there. An identical copy is dropped.
- A differing transcript gets the encoded copy's entries the id copy lacks appended, compared by `uuid`, or by exact line for entries without one.
- A differing `MEMORY.md` is merged without a base, the id copy's lines winning.
- Any other differing file is kept beside the id copy as `<stem>.from-<encoded name>.<ext>`, with a warning.
- The encoded folder is then deleted, and the move lands in the push commit.

## Pull merge

Nothing to do unless you change how pull merges the sync repo. `GitRepo::pull` merges `origin/<branch>` into the sync repo:

1. A `MERGE_HEAD` left by an interrupted pull is aborted with `git merge --abort`, with a warning.
2. `git ls-remote --exit-code --heads origin <branch>` checks the branch. Exit code 2 means there's nothing to pull. Any other failure means the remote is unreachable, and the pull fails.
3. `git fetch origin <branch>`.
4. A repo without a commit takes `FETCH_HEAD` with `git reset --hard`. When `.gitattributes` is the only uncommitted file, it's unstaged and deleted first; pull writes and commits it again afterwards. Any other uncommitted file stops the pull.
5. Otherwise `git merge --no-stat --no-edit -X no-renames FETCH_HEAD`.
6. On conflicts, each unmerged file is read from stages 1, 2 and 3 with `git cat-file --filters`, so LFS and EOL filters apply, and handed to `settle_conflict` in `src/sync/pull.rs`.
7. Once every file is settled, `git commit --no-edit` finishes the merge.

The merge is aborted with `git merge --abort` when any file gets `stop` or the resolver fails, for example when the merge tool can't start. The pull then fails with nothing merged into `~/.claude`, and the error suggests `pull --fetch-remote false`. A failed merge that never started (no `MERGE_HEAD`) leaves the repo as it was. When the abort itself fails, the error says the repo needs attention.

`settle_conflict` decides per file, in this order:

| Situation | Outcome |
|---|---|
| Both sides have the file, and they differ only in date-times | The later date-times are written, without a prompt. |
| Only one side still has a `.jsonl` file | That side is kept, without a prompt. |
| No terminal (stdin or stdout isn't a TTY) | The merge is aborted. |
| A terminal | A prompt offers `remote`, `local`, `merge` and `stop`. |

- `merge` shows only when both sides have the file and `merge_tool` is set.
- The cursor starts on `local`, or on `merge` with `prefer_merge_tool`. Esc counts as `stop`.
- A chosen side is checked out with `git checkout --ours` or `--theirs` and staged. A chosen side that deleted the file runs `git rm --force`.
- A merge tool's output is written to the file and staged.

Push refuses to run while `MERGE_HEAD` exists (push step 1).

### Later timestamps

`keep_later_timestamps` in `src/later_timestamps.rs` walks both files in step and returns the file with the later date-time at each spot:

- A date-time is ISO 8601 (`yyyy-mm-ddThh:mm:ss`, optional fraction, optional `Z` or `±hh:mm`), or a number of exactly 13 digits read as epoch milliseconds.
- A date-time without an offset counts as UTC. A match can't start right after a digit.
- On a tie the local text stays.
- Any other character must match on both sides. The first mismatch, a length mismatch or non-UTF-8 input returns `None`.

Pull also uses it for artifacts changed on both machines.

### Transcript smart merge

Nothing to do unless you change how pull writes transcripts. A repo transcript and its local destination are a conflict when:

- the content hashes differ, and
- the local file lacks a line of the repo copy.

Lines match by `uuid`. A line without one matches by its parsed entry, serialized back to JSON. A local file that already holds every repo line, in any order, is left as it is: no conflict, no snapshot. A pair whose lines can't be compared counts as a conflict.

Each conflict is merged into the local file (`Conflict::smart_merge_into_local_file`):

- Every local line stays as written, byte for byte, in its order.
- Repo entries the local file lacks are appended in repo order. When both sides hold a uuid, the local line wins.
- The write re-reads the local file and appends only what it still lacks, straight onto the end of the file. A line Claude Code appends at the same moment lands before or after it (see [Files Claude Code is writing](#files-claude-code-is-writing)). When the file changed since that read, the write starts over. After 5 attempts it gives up.
- A local file can end in a half-written line: no newline, and it doesn't parse. The write then waits 100 ms and re-reads, within the same 5 attempts.
- The file is deferred when the line is still unfinished or the file keeps changing. It stays untouched, and the pull prints that the next sync merges it. There's no prompt and no conflict copy.
- The repo copy changes on the next push.

The merge fails when a transcript can't be read or holds a complete line that doesn't parse. Failed transcripts go to a fallback:

- In a terminal, a menu per conversation shows why the merge failed. It offers `local`, `remote`, `both (remote saved as a copy)` and `details`.
- `details` prints both copies' message counts, last update and content hash, then asks again.
- A final `Apply?` confirms the choices. Answering no, or pressing Esc in the menu, stops the pull with `Resolution cancelled by user.`, under the context `Already smart merged <n> of <total> conflicts`.
- `remote` goes through `live_file::rewrite` with `replace_what_was_seen`. When the file's first `local_summarized_bytes` still hash to the conflict's `local_hash`, they're replaced by the repo copy and the bytes written after them stay. Otherwise the file is left as it is, with a message, and the next pull resolves it.
- Without a terminal, every failed transcript gets `both`.

`both` saves the repo copy as `<config dir>/conflicts/<project>/<session>-conflict-<UTC yyyymmdd-HHMMSS>.jsonl`:

- `<project>` is the transcript's folder under `~/.claude/projects`.
- When a `<session>-conflict-*` file there already holds the same content, nothing is written, so each distinct repo version is saved once.
- The repo copy is looked up by its repo path.
- Discovery skips any `.jsonl` whose name contains `-conflict-`, so copies never sync.

`report` reads `<config dir>/latest-conflict-report.json`, which pull step 12 writes.

### Files Claude Code is writing

Nothing to do unless you add a writer to `~/.claude`. A session can write to a file while pull, undo or purge changes it. `live_file::rewrite` picks the write by how Claude Code writes that file:

| File | How Claude Code writes it | How the change is written |
|---|---|---|
| A transcript, `*.jsonl` | It appends lines and takes no lock. | Added lines are appended in place. Any other change is swapped in. |
| `history.jsonl` | It appends and prunes under a lock: the folder `history.jsonl.lock` beside it. | Swapped in, holding that lock. |
| Any other file | It rewrites the whole file and takes no lock. | Swapped in. |

A symlink is resolved first, and the write goes to its target. A link whose target is missing is skipped with `Skipped <path>: link target missing` (`Outcome::LinkTargetMissing`).

Appending in place:

- The file is opened for appending and read again from the start. When it still matches what was read, the new lines go on in one write.
- A write that fails partway removes the piece it wrote, when that piece still ends the file.
- A file that can't be opened for appending, such as a read-only one, is swapped in instead.

Swapping in (`replace_unless_changed`):

1. Stage the new content in a temp file in the same folder, with the old file's permissions.
2. Re-read the file. When it changed since the edit read it, start over.
3. Rename the staged file to `<path>.sync-replaced` without overwriting, then swap it with the live file in one call. The version that was live now sits at `<path>.sync-replaced`.
4. Wait 10 ms, then [wait for writers](#writer-scan) of `<path>.sync-replaced`.
5. Compare `<path>.sync-replaced` with what step 2 read. Lines a transcript gained at the end are appended to the new file, and the copy is deleted.
6. Any other difference, or a writer that's still open, means the file was saved in between. The copy is [put back](#put-back) and the write starts over.

After 5 attempts the file is left as it is (`Outcome::KeptChanging`). A file that didn't exist is created with a no-overwrite rename, so a file that appears meanwhile is never replaced.

| OS | Swap | No-overwrite rename |
|---|---|---|
| Linux | `renameat2` with `RENAME_EXCHANGE` | `renameat2` with `RENAME_NOREPLACE` |
| macOS | `renameatx_np` with `RENAME_SWAP` | `renameatx_np` with `RENAME_EXCL` |
| Windows | `ReplaceFileW`, which keeps the live file as its backup | `tempfile`'s `persist_noclobber` |

The `history.jsonl` lock:

- The lock is `mkdir` of `<canonical path>.lock`. It's taken before the read and removed after the swap.
- While Claude Code holds it, the write waits 50 ms and tries again, 5 attempts in all. It then leaves the file for the next pull.
- A lock whose mtime is more than 10 seconds old was left by a killed process. It's removed, and the next attempt takes it.
- <!-- UNVERIFIED: Holding the lock took 26–27 ms for a 7 MB `history.jsonl` and 130–139 ms for 35 MB. Claude Code waits about 350 ms for it, then retries every 500 ms up to 5 more times, and treats a lock as stale after 10 seconds. Measured once, not checkable in this repo. -->

Deleting files (`live_file::remove_unless_changed`) takes a whole batch:

1. Rename each file to `<path>.sync-aside` without overwriting. A copy already there is [cleaned up](#left-behind-copies) first. When a rename fails, the files already moved are put back.
2. Scan once for writers of every set-aside copy (`find_unchanged_and_left_alone`), and compare each copy with what the caller expects.
3. Scan again only for the copies a writer held in step 2.
4. Delete each copy that's unchanged, has no writer, and whose path nothing re-created. Put every other one back.

`check_filesystem` probes a directory:

1. Create two `claude-code-sync-check.sync-kept-XXXXXX` files in it.
2. Swap them, then try a no-overwrite rename of one onto the other.
3. A swap that fails as unsupported, or a rename that overwrites, refuses the filesystem: `<dir> is on a filesystem without atomic file swaps (FAT or exFAT?). claude-code-sync needs ext4, btrfs, xfs, tmpfs, APFS or NTFS.` The rename failure says `without renames that never overwrite`.

A swap or no-overwrite rename that fails as unsupported during a write returns the same refusal.

Not covered:

- Network filesystems that don't append atomically, such as SMB and NFS.
- A crash or power cut in the middle of an append, which can leave a half-written last line.
- A failed append whose piece can't be removed because a session appended right after it.
- A line a session appends in the instant between the check and the removal of a failed append's piece.
- On Linux, a writer still inside `open()` during the scan, or one in another mount namespace, isn't seen.
- macOS and Windows have no writer scan. A line written through a handle opened before the swap, more than 10 ms after it, goes to the replaced copy and is lost.
- `ReplaceFileW` isn't documented as atomic.
- A third whole-file save between the two swaps of a put-back leaves the newest version in `.sync-kept-*` and an older one live.
- On Linux, a file a process keeps open for writing is never replaced or deleted. Every attempt puts it back, so each undo, purge or `remote` choice reports it as changed or busy.
- A `.sync-aside` copy beside a symlink target outside the [scanned folders](#run-lock) isn't found by the next run.
- On Windows, a put-back killed between its two `ReplaceFileW` calls leaves `<copy>.replaced`, which no run cleans up. Push and pull still deny it.

### Put back

Nothing to do unless you change `live_file`. `put_back` swaps the two files again, waits for writers of the copy that came back, and compares it with what was placed:

- When it only gained bytes at the end (a transcript or `history.jsonl`), or is unchanged, and no writer holds it, those bytes are appended to the restored file and the copy is deleted.
- Otherwise it swaps once more, so the newest save stays live, and keeps the other version as `<path>.sync-kept-XXXXXX` with a warning.

### Writer scan

Nothing to do unless you change `live_file`. `wait_for_writers_to_close` runs on Linux only:

- It reads `/proc/<pid>/fd` of every other process and checks the `flags:` line in `fdinfo`. A descriptor on the file that isn't read-only counts as a writer.
- It scans up to 5 times, 10 ms apart. A batch of paths shares each scan.
- On macOS and Windows it returns at once, with no writers.

### Left-behind copies

A run killed mid-write leaves `<path>.sync-aside` or `<path>.sync-replaced`. `put_back_files_set_aside` resolves them at the start of every locked run (see [Run lock](#run-lock)):

- When `<path>` is free, the copy is renamed back.
- When the live file already holds the copy, the copy is deleted, unless a writer holds it; then it waits for the next run. For transcripts and `history.jsonl` that means every non-blank line, trimmed; for other files, equal bytes.
- A `.sync-aside` copy of a transcript or `history.jsonl` is joined: it's swapped back in, and the live file's content is appended after it.
- Any other copy is kept as `<path>.sync-kept-XXXXXX` with a warning. No run touches `.sync-kept-*` files after that.

Push and pull never sync these names (`is_left_behind_by_a_run`, see [Secrets guard](#secrets-guard)).

### Merge tool

Nothing to do unless you change the external merge. `merge_tool::merge` splits `merge_tool` into words with `split_command` and runs it with four more arguments: `<local> <remote> <base> <output>`.

- Whitespace separates words. Single or double quotes group text with spaces, and the next matching quote closes them.
- There's no escape character: a backslash stays as typed.
- An unclosed quote is an error. `FilterConfig::validate` runs `split_command`, so every `config` setter refuses such a value.

The files sit in a temp dir as `<stem>.local.<ext>`, `<stem>.remote.<ext>`, `<stem>.base.<ext>` and `<stem>.merged.<ext>`. The extension defaults to `txt`.

- `<output>` starts as the local content. Its mtime is set 2 seconds back, so a save that changes nothing still counts.
- `<base>` is git's stage 1 for a repo conflict, or empty when git has none. For an artifact it's always empty, because only the ancestor's hash is recorded.
- The output is polled every 250 ms.

| Tool behavior | Outcome |
|---|---|
| It exits successfully after saving. | The output is applied. |
| It exits successfully within 5 seconds. | A launcher handed off. The save is applied once the output is unchanged across two polls. |
| It exits with a failure, or without saving. | Nothing is applied. |
| It's still running after [`CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS`](#environment-variables). | Nothing is applied, and the tool is killed. |
| It can't be started. | The pull fails with an error. |

Nothing applied means `stop` in a git conflict and keep-local for an artifact.

## Artifacts engine

Nothing to do unless you add a category or change how one syncs. The artifacts engine (`src/artifacts/`) syncs everything in `~/.claude` except transcripts. Each category is one row in `REGISTRY`:

| Category | Source in `~/.claude` | Repo location | Merge | Path tokens | Mirrors deletions |
|---|---|---|---|---|---|
| `settings` | `settings.json`, `keybindings.json` | `artifacts/settings/` | Overwrite | Yes | No |
| `memory` | `CLAUDE.md` | `artifacts/memory/` | Overwrite | No | No |
| `skills` | `skills/` | `artifacts/skills/` | Overwrite | No | Every file |
| `agents` | `agents/` | `artifacts/agents/` | Overwrite | No | Every file |
| `commands` | `commands/` | `artifacts/commands/` | Overwrite | No | Every file |
| `rules` | `rules/` | `artifacts/rules/` | Overwrite | No | Every file |
| `hooks` | `hooks/` | `artifacts/hooks/` | Overwrite | No | Every file |
| `plugins` | `plugins/installed_plugins.json`, `plugins/known_marketplaces.json` | `artifacts/plugins/` | Overwrite | Yes | No |
| `plans` | `plans/` | `artifacts/plans/` | Overwrite | No | No |
| `todos` | `todos/` | `artifacts/todos/` | Overwrite | No | No |
| `prompt-history` | `history.jsonl` | `artifacts/prompt-history/` | Union JSONL | No | No |
| `attachments` | `projects/` except `*.jsonl` | `<sync_subdirectory>/<project>/` | Overwrite; `MEMORY.md` three-way | No | `<project>/memory/<file>` only |

- Toggles live in `[sync_artifacts]` and default to off.
- `--enable-artifacts all` leaves `hooks` as it is, and the wizard doesn't preselect it. It turns on only by name.
- `attachments` has no toggle. It's on unless `exclude_attachments` is set, and it covers only projects that sync on this side.
- A repo project with no local folder is skipped on pull and reported with the transcripts skipped for the same reason.
- File sources are stored by file name, so `plugins/installed_plugins.json` lands at `artifacts/plugins/installed_plugins.json`.
- Directory walks honor `.gitignore` files inside the source dir. They include hidden files and don't follow symlinks. The repo side is walked the same way, without `.gitignore`.
- A tracked file that a `.gitignore` starts matching while it still exists locally stays in the tracked set. Its repo copy stays unchanged, and other machines never delete it.
- A file in a directory source over `max_file_size_bytes`, attachments included, is skipped with a warning. For transcripts, see pull step 4. It still counts as present, so deletion mirroring leaves its repo copy alone.
- File sources (`settings.json`, `history.jsonl` and the others) have no size limit.

To add a category:

1. Add a `CategoryId` variant.
2. Add a `REGISTRY` row.
3. Add an `ArtifactToggles` field, wired into `is_enabled` and `set_enabled`.
4. Update the category count the registry tests assert (12). Names and repo subdirs must stay unique.

### Push and pull of a file

Nothing to do unless you change when a file is overwritten. Both directions compare against the SHA-256 both machines agreed on at the last sync, the synced hash.

Push (`push_artifacts`; `preview_push_artifacts` runs the same checks without writing) handles each file like this:

| Repo copy | Push |
|---|---|
| It's missing. | It's written. |
| It holds the same bytes. | Only a missing executable bit is added. |
| It differs, the local file still matches the synced hash and the repo copy doesn't. | It stays, because another machine changed it. The next pull takes it. |
| It differs otherwise. | It's overwritten. |

- Push compares in repo form, with path tokens applied to the local file.
- Before push overwrites a repo copy this machine never agreed to, it saves the repo version with a warning. That covers no synced hash, or a repo copy changed since it.
- The saved copy goes to `<config dir>/conflicts/<repo path>.from-repo-<UTC yyyymmdd-HHMMSS>`, with path tokens rendered.
- `MEMORY.md` and `history.jsonl` merge instead. They get no saved copy and no "another machine changed it" check.
- Push writes each repo file through a temp file and a rename.

Pull plans every file first (`plan_pull`), then applies the plan (`apply_pull`). It compares three versions in machine form, with path tokens rendered: the local file, the repo file and the synced hash.

| Since the last synced hash | Pull plan |
|---|---|
| Only the repo changed. | Overwrite the local file. |
| Only the local file changed. | Keep the local file. |
| Both changed, and they differ only in dates. | Write the later dates. |
| Both changed, in a terminal. | Ask `remote`, `local` or `merge`. Esc keeps the local file. |
| Both changed, without a terminal. | Keep the local file and warn. The next push sends it. |
| There's no synced hash. | Treat it as changed on both sides. |
| The local file is missing. | Create it, unless [deletion mirroring](#deletion-mirroring) keeps it deleted. |
| The bytes match, and the executable bit is missing here. | Set the bit. |

`apply_pull` runs in this order:

1. Creates.
2. Overwrites.
3. Files changed on both sides.
4. Union merges of `history.jsonl` and `MEMORY.md`.
5. Executable-bit fixes.
6. Deletions.
7. Pruning of `MEMORY.md` files (see [Memory index merge](#memory-index-merge)).
8. Saving the tracked record.

- With `pull --interactive` in a terminal, every overwrite asks `remote`, `local` or `merge`, and every executable-bit fix and deletion asks for a yes. A no is counted as skipped.
- Before each write or deletion, pull re-hashes the local file. A file that changed since the plan was made is kept and counted as skipped, with a warning. For a create, that's a file that appeared in the meantime.
- Every write and deletion goes through [`live_file`](#files-claude-code-is-writing). Creates, overwrites and files changed on both sides use `write_planned`, which re-checks the planned hash on each attempt. A create never replaces a file that appeared in the meantime.
- Deletions are confirmed first, then set aside and checked as one batch.

After every pull and push, `record_synced_hashes` stores the synced hashes:

- Each repo file whose local copy holds the same bytes gets its SHA-256 stored. A file that differs keeps its previous hash.
- `history.jsonl` gets no hash.
- For `MEMORY.md` the agreed text is stored too, as the base of its [merge](#memory-index-merge).
- Categories turned off on this machine keep their hashes.

### File modes

Only the owner executable bit travels, and only on Unix. Elsewhere modes are left alone.

- A copied file keeps the destination's mode, or gets `0600` when it's new.
- The bit is added when the source has any executable bit. It's never removed.
- A `chmod +x` with no content change counts as a change on push and as a mode fix on pull.
- Symlinks are skipped.

### Path tokens

`settings` and `plugins` are stored with machine paths replaced by tokens (`src/artifacts/tokens.rs`):

- Push replaces the Claude dir with `__CLAUDE_DIR__`, then the home dir with `__HOME__`.
- A match must not sit inside a longer path segment. Letters, digits, `-`, `_`, `.` and `~` on either side block it.
- On Windows, both the `/` spelling and the JSON-escaped `\\` spelling match. Escaped `\\` separators in the rest of a replaced path become `/`.
- Pull renders the tokens back with forward slashes.
- Non-UTF-8 files pass through unchanged.

### Union JSONL

`history.jsonl` is never overwritten; both directions merge it with `merge_history_lines`:

- A line with a `timestamp` or `display` field is identified by its `timestamp`, `project` and `display` fields. Any other line is identified by its raw text.
- Duplicates are dropped and blank lines go. Lines new to the destination are appended.
- All lines are then stably sorted by timestamp, which can be epoch milliseconds or an RFC 3339 string. A line without one takes the timestamp of the line before it.
- Push merges the local file into the repo copy. Pull merges the repo copy into the local file.
- Pull holds Claude Code's `history.jsonl.lock` while it reads, merges and swaps in the file, so no prompt is saved in between. When it can't, the next pull merges it (see [Files Claude Code is writing](#files-claude-code-is-writing)).
- A missing local `history.jsonl` is created under the same lock.

`MEMORY.md` merges and prunes are swapped in the same way, without a lock.

### Memory index merge

`MEMORY.md` under a project's `memory/` gets a three-way merge (`merge_memory_index_3way`) on push and pull alike. This machine's file is local, the repo copy is remote, and the stored agreed text is the base.

- An entry is a list item with a link. The item marker is `-`, `*`, `+`, `1.` or `1)` followed by a space or tab, at any indent.
- An entry's identity is its link target, unescaped and percent-decoded, without angle brackets or a title. Any other line is identified by its text. Repeats of one identity are counted by occurrence.
- The base is the text both sides last agreed on, kept per path in the tracked record as `synced_indexes`.

The merge:

- When only one side changed since the base, that side's file is taken whole.
- Otherwise local lines keep their order. A line local left unchanged takes the remote's edit, or goes when the remote deleted it. A line local edited keeps its text.
- A remote line local lacks is inserted after the nearest preceding line the result keeps. Remote lines before any kept line go in front of the first one.
- A line local deleted stays deleted, unless the remote edited it.
- Without a base, nothing is deleted and local text wins. An empty local file without a base takes the remote verbatim.
- A merged result has LF line endings.

Pruning:

- After merging, push drops entries whose target is a sibling file name (no `/`, `\`, `:`, `#` or `?`) with no file in the repo's `memory/` folder. Push sends `MEMORY.md` after the other files of its category, so this push's memory files are already there.
- Pull prunes every `MEMORY.md` it created or merged, and every one beside a memory file it deleted, against the local `memory/` folder.
- Push writes the result to the repo copy; pull writes it to the local copy.

### Deletion mirroring

Categories marked "Every file" in the table, plus project memory files, propagate deletions. The record is `.claude-code-sync-tracked.json` in the Claude dir (`~/.claude`, or `CLAUDE_CODE_SYNC_CLAUDE_DIR`). It's never synced. It's keyed by the sync repo path:

- `repos`: the repo-relative paths this machine last synced.
- `synced_hashes`: the agreed hash per path. Their keys also count as tracked.
- `synced_indexes`: the agreed `MEMORY.md` text per path.

The record is written through a temp file and a rename. A record that can't be parsed is moved to `.claude-code-sync-tracked.json.corrupt-<unix ms>` with a warning. Until the next sync records it again, every synced file counts as changed on both sides. Paths and hashes of categories turned off on this machine stay in the record.

Push, when the category's source dir exists:

1. Write the empty `.synced` marker into `artifacts/<category>/` (not for `attachments`).
2. Build the pushed set:
   - every local file, oversized ones included;
   - tracked paths of projects that don't sync here or have no local folder;
   - tracked paths whose local file still exists, say one newly matched by a `.gitignore`;
   - tracked paths whose repo copy changed since its synced hash.
3. Delete every tracked path missing from the pushed set from the repo, then save the pushed set as the new record.

Pull:

1. A repo file this machine deleted stays deleted when the repo copy is unchanged since the last sync and the category's source dir exists here. The next push removes it. A repo copy that changed is created again.
2. A tracked path gone from the repo is deleted locally, after a snapshot.
3. A local copy that changed since its synced hash, or has no synced hash, is kept with a warning, and the next push restores it.

Guards:

- No record means nothing is deleted, so a fresh clone can't wipe the repo.
- A category whose source dir is missing locally is skipped on push, and its tracked paths are kept.
- A category missing from the repo is skipped on pull. The `.synced` marker keeps a category that lost its last file present in git.
- An attachment path whose project folder left the repo is never deleted locally.

### Secrets guard

`is_denied` in `src/artifacts/denylist.rs` rejects a path when any component matches:

- `.credentials.json`, `settings.local.json`, `.claude.json`, `stats-cache.json`, `.last-update-result.json` or `mcp-needs-auth-cache.json`
- an extension of `.pem` or `.key`, in any case
- a name starting with `.env` or `daemon`
- the directories `shell-snapshots`, `session-env`, `file-history`, `paste-cache`, `cache`, `debug`, `statsig`, `backups`, `sessions` or `.trash`
- a component that isn't valid UTF-8
- a [left-behind copy](#left-behind-copies): a name ending in `.sync-aside`, `.sync-replaced`, or `.sync-kept-` and six ASCII letters or digits, optionally followed by `.replaced`

What each side does with them:

- Push skips denied files.
- Pull refuses denied or unsafe repo paths (`..`, absolute) with a warning, including tracked paths up for deletion.
- The [managed `.gitignore`](#managed-gitignore) repeats the list, except the left-behind copies.

## Purge

Purge deletes transcripts past a retention window from `~/.claude/projects` and the sync repo together. Usage is in the [README](../README.md#purge). The code is `src/purge.rs`; the commands are in `src/handlers/purge.rs`.

- The window is `--older-than`, else `purge_older_than_days`, else the longer of 180 days and Claude Code's `cleanupPeriodDays`.
- `cleanupPeriodDays` is the larger positive value of `settings.json` and `settings.local.json`. Neither has one → 30.
- `purge --older-than` and `config --purge-older-than` refuse a window under 30 days. A hand-edited `purge_older_than_days` under 30 is raised to 30 with a warning.

Planning:

1. List `<project>/<file>.jsonl` (exactly two levels deep) on both sides. In the repo, only the [checked-out cone](#sparse-checkout) counts.
2. Group by session id across every copy. The id is the file stem, else the first `sessionId` inside.
3. A session's age is the latest `timestamp` in any copy, not the file mtime.
4. Any copy that's unreadable or has no timestamp keeps the whole session.
5. Each copy takes its sidecars: the `<session>/` dir and any `<session>.*` sibling.
6. A session that aged out goes only when every local file in it, sidecars included, is in the sync repo's `HEAD` at the same path below a project folder. The project folder's name may differ between the two sides.
7. A local `.jsonl` file must have every entry in the committed copy, matched by `uuid`, or by exact JSON when the entry has none. A local line that isn't JSON keeps the session.
8. Any other file must match byte for byte. A file or folder that can't be read keeps the session.
9. A session with no local copy goes from the repo without a check.

The plan counts sessions kept by steps 6–8 as not yet synced, and lists up to 10 of the sessions it will delete.

The `HEAD` check reads each committed file once:

- A file the working tree holds unchanged (absent from `git diff HEAD`) is read from disk.
- The rest come from one `git cat-file --batch --filters` run with `GIT_NO_LAZY_FETCH=1`, read in chunks of up to 256 MB.
- In a partial clone, blobs missing locally are fetched first in one `git fetch --filter=blob:none --stdin` from the `extensions.partialClone` remote, else `origin`.
- A failed fetch or read logs a warning, and the sessions it would have checked stay.
- A committed path containing a newline can't go through `cat-file --batch`, so its session stays.

Running it:

| Trigger | Asks first | Commit |
|---|---|---|
| `purge` | Yes, in a terminal. Elsewhere it needs `--yes`. | Its own `Purge <sessions> transcripts older than <days> days` commit, not pushed |
| `purge_after_sync` | No | None. The removals land in the push commit that follows. |

`purge --dry-run` prints the plan and stops.

`purge` refuses to delete while the sync repo has uncommitted changes. It checks this after you confirm. `purge_after_sync` runs inside `sync` between the pull and the push. With uncommitted changes it skips the purge with a message, and the next sync runs it.

Planning first [cleans up left-behind copies](#left-behind-copies) in the whole `~/.claude/projects` tree.

Deleting the sessions (`apply_with`):

1. Compare the size and modification time of each session's files with the plan. Any difference → keep the session and report it as changed.
2. Set aside the local files of every remaining session as `<path>.sync-aside`. A session whose files can't all be moved is put back and reported as failed.
3. Run one [writer scan](#writer-scan) over every set-aside file of the batch and compare each with the plan again. Scan a second time only for the files a writer held.
4. A session whose files are all unchanged, free of writers and not re-created → delete them, delete its repo files directly, then remove its empty sidecar dirs.
5. Any other session → put all its files back. It's kept and reported as changed.

## Undo, snapshots and history

### Snapshots

A snapshot is `<config dir>/snapshots/<uuid>.json`. It holds the files' bytes, base64-encoded, keyed by absolute path (`src/undo/snapshot.rs`).

A pull snapshots only when it has transcript conflicts, transcripts to copy in or artifact changes. It holds:

- the local copies of conflicting transcripts, including those discovery skipped
- every artifact file the pull overwrites, unions or deletes
- `MEMORY.md` files beside deleted memory files
- the tracked record
- a transcript Claude Code created during the pull, as it was right before the repo lines went in; it's added when the pull ends

The other fields:

| Field | Holds |
|---|---|
| `deleted_files` | The transcripts, keep-both copies and artifact files the pull created, and the tracked record when the pull created it. Only paths that exist when the pull ends are listed. |
| `written_hashes` | The SHA-256 of every snapshotted and created file as the pull left it. |
| `absent_after_operation` | The snapshotted files the pull left missing. |
| `lines_added_by_pull` | Per snapshotted `.jsonl` file (a transcript or `history.jsonl`), the lines the pull added that its repo copy holds. |

A line in `lines_added_by_pull` is stored as the SHA-256 of its `uuid`, or of the raw line when it has none.

The snapshot is written to disk after `Pull?` and before the first write. A failed save stops the pull before it writes anything. At the end of the pull, even one that failed partway, the snapshot is rewritten with the hashes.

Push takes no file snapshot. Its history record stores the commit hash before the push.

A snapshot is deleted once it's past the 5 newest, pulls and pushes counted together, and older than 7 days (`src/undo/cleanup.rs`). `cleanup-snapshots` runs the same rule; `--max-count` and `--max-age-days` change the limits.

- Pull prunes after its summary, so a pull declined at `Pull?` or failed in its write phase doesn't prune.
- Push prunes after its summary, also when `git push` failed. A push cancelled at `Push?` doesn't prune.
- A failed prune only logs a warning.

### Undo

`undo pull`:

1. Find the newest pull in the history that has a snapshot, and load it. Pulls that wrote nothing have none and are passed over.
2. Check every path in `deleted_files` and the snapshotted files. A path with `..`, or one that doesn't resolve inside the home directory or `<config dir>/conflicts`, stops the undo before it touches anything.
3. Delete the `deleted_files` as one batch, skipping any that changed since the pull.
4. From each snapshotted `.jsonl` file that still exists and has `lines_added_by_pull`, remove only those lines. Lines written since the pull stay. When the file keeps changing through 5 attempts, the undo fails.
5. Write back every other snapshotted file, skipping any that changed since the pull: its hash differs from `written_hashes`, or it's in `absent_after_operation` and exists again. A file the pull left missing is only created if nothing has appeared there. Skipped files are kept with a warning.
6. Drop that history entry and delete the snapshot file.

Steps 3–5 follow [Files Claude Code is writing](#files-claude-code-is-writing).

`--preview` lists the files steps 3–5 will delete, restore and keep.

`undo push`:

1. Find the newest push in the history.
2. `git reset --soft` to the commit recorded before it. The pushed files stay in the working tree and index, so the next push commits them again unless they change.
3. Drop that history entry.
4. Forget this machine's [tracked record](#deletion-mirroring) for the repo (`tracked::forget`).
5. With an `origin` remote, print the `git push --force origin <branch>` the remote now needs.

`undo push` reads only the record's `commit_hash`. A record without one can't be undone, and the error names the two causes: the first push into a repo with no commits, or a record an old release wrote.

A failed restore or reset stops the undo before its history entry and snapshot are dropped, so you can run it again.

Both ask first in a terminal, and `--yes` skips the question. Outside a terminal they need `--yes`; without it they print a hint and `Nothing was changed.` and exit 0. Each successful undo drops its entry, so the next one goes one operation further back while history and snapshots last.

### Operation history

`operation-history.json` holds up to 20 pulls and 20 pushes, newest first (`src/history/`).

- Past 20 of a type, the oldest record of that type without a snapshot or commit hash goes first, else the oldest.
- Each record holds its type, time, branch, per-conversation summaries, artifact counts, and the snapshot path or commit hash.
- Every pull records itself, even one that failed partway. A push records only when it committed something.
- An evicted record's snapshot stays until snapshot cleanup removes it.

When a pull or push records itself and the file can't be parsed, the file is moved to `operation-history.json.corrupt-<unix ms>` with a warning and a new history starts. Undo and `history` report the parse error instead.

## Self-update

`sync` updates itself before it pulls; `self-update` does the same work on request (`src/self_update.rs`).

1. `CLAUDE_CODE_SYNC_NO_UPDATE` set to any value, even empty, skips the check.
2. `GET <repository>/releases/latest` without following redirects, with a 10-second timeout. The tag comes from the `Location` header (`/releases/tag/<tag>`).
3. A tag that isn't newer than the running version by semver ends the check.
4. A binary whose path contains `/.cargo/bin/` only prints `cargo install --locked --git <repository>` and syncs on.
5. A platform without a release asset syncs on silently.
6. Download `<repository>/releases/download/<tag>/<asset>` and `<asset>.sha256`, with a 120-second timeout and a 200 MB cap. The checksum file's first word must be a 64-digit hex SHA-256 equal to the archive's.
7. Extract `claude-code-sync` (`claude-code-sync.exe` on Windows), mark it executable on Unix, and replace the running binary with `self_replace`.
8. Restart with the same arguments and `CLAUDE_CODE_SYNC_NO_UPDATE=1`. Unix uses `exec`. Windows waits for the child and exits with its code.

Any failure, the restart included, is logged as a warning and the sync continues on the current version. `<repository>` is `CARGO_PKG_REPOSITORY`. The path check uses the canonical path of the running binary.

The assets come from `.github/workflows/build.yml`, which `release.yml` calls for each tag:

| OS | Arch | Asset |
|---|---|---|
| Linux (glibc 2.28+, built with cargo-zigbuild) | x86_64, aarch64 | `claude-code-sync-linux-<arch>.tar.gz` |
| macOS | x86_64, aarch64 | `claude-code-sync-macos-<arch>.tar.gz` |
| Windows | x86_64, aarch64 | `claude-code-sync-windows-<arch>.exe.zip` |

`self-update` differs from the `sync` path:

- `--check` only reports whether an update is available.
- It asks first. Outside a terminal it needs `--yes`.
- It refuses a cargo-owned binary without `--force`. `--force` also reinstalls the current version.
- A platform without a release asset is an error that prints the `cargo install` command.
- `--to <version>` accepts a missing `v` and allows downgrades.
- It doesn't restart.

Windows builds use native TLS (schannel); others use rustls.

## Environment variables

| Variable | Effect |
|---|---|
| `CLAUDE_CODE_SYNC_CONFIG_DIR` | The config dir becomes `<value>/claude-code-sync`. Tests rely on it, which is why the suite runs with `--test-threads=1`. |
| `CLAUDE_CODE_SYNC_CLAUDE_DIR` | Replaces `~/.claude`. Path tokens keep using the real home dir. |
| `CLAUDE_CODE_SYNC_INIT_CONFIG` | Path of the init TOML. It's used only if the file exists. |
| `CLAUDE_CODE_SYNC_NO_UPDATE` | Skips the [update check](#self-update) in `sync`. |
| `CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS` | How long to wait for the merge tool. A missing or non-numeric value means 900. |
| `XDG_CONFIG_HOME` | The config dir base on Linux. A value that isn't an absolute path, an empty one included, is ignored. |
| `RUST_LOG` | The log level of stdout and the log file. Defaults to `info`. |

The first three go through `config::read_path_env`: an empty value counts as unset, and a relative one is made absolute against the current directory (`std::path::absolute`).

## Config and state files

The config dir (`src/config.rs`) is:

| OS | Path |
|---|---|
| Linux | `$XDG_CONFIG_HOME/claude-code-sync` when that's absolute, else `~/.config/claude-code-sync` |
| macOS | `~/Library/Application Support/claude-code-sync` |
| Windows | `%APPDATA%\claude-code-sync` |
| Other | `~/.claude-code-sync` |

| File | Holds |
|---|---|
| `config.toml` | `FilterConfig`: transcript filters, LFS, repo layout, artifacts, project map, purge, merge tool. A missing file means defaults. See the [README](../README.md#configuration). |
| `state.json` | The sync repos. Its presence means "initialized". |
| `operation-history.json` | The [operation history](#operation-history). |
| `snapshots/` | Undo snapshots. |
| `conflicts/` | [Keep-both transcript copies](#transcript-smart-merge) and [repo versions of artifacts a push replaced](#push-and-pull-of-a-file). |
| `latest-conflict-report.json` | The last transcript conflict report. |
| `session-summaries.json` | The transcript summary cache. |
| `claude-code-sync.log`, `.log.1`–`.log.4` | The log file and its [rotated copies](#logging). |
| `claude-code-sync.lock` | The [run lock](#run-lock). |
| `repo/` | The default clone location. |
| `init.toml` | The init TOML, third in lookup order. |

`state.json` v2 is `{version, active_repo, repos: {<name>: {name, sync_repo_path, has_remote, is_cloned_repo, remote_url, description}}}`. Any other shape fails with `Unsupported sync state format in <path>. Run 'claude-code-sync init' to set up sync again.`

Outside the config dir:

- `.claude-code-sync-tracked.json` in the Claude dir is the [deletion-mirroring](#deletion-mirroring) record.
- The init TOML lookup order is `$CLAUDE_CODE_SYNC_INIT_CONFIG`, then `~/.claude-code-sync-init.toml`, then `<config dir>/init.toml`. `config --export` writes `./.claude-code-sync-init.toml`. The format is in the [README](../README.md#non-interactive-setup).
- An init TOML sets the repo, remote, clone, `exclude_attachments`, `exclude_older_than_days`, `enable_lfs`, `sync_subdirectory`, `use_project_name_only` and `sync_artifacts`.

### Summary cache

Discovery and purge summarize transcripts in parallel with rayon (`src/sync/summary_cache.rs`). A summary holds the session id, the latest timestamp, the message count, the project name taken from the first `cwd`, the content hash and the number of bytes read.

- `session-summaries.json` caches summaries by path.
- An entry is reused while the file's length and mtime match.
- The whole cache is dropped when the hash of `src/parser.rs`'s source, compiled into the binary, changes.
- Only discovery writes the cache; purge reads it. Each write adds or replaces the summaries it read and skips non-UTF-8 paths. Entries stay while their file exists, so pull's narrower walk keeps push's entries.

### Logging

`StdoutAndFileLogger` in `src/logger.rs` sends every record that passes the `RUST_LOG` level to both outputs:

- stdout through `env_logger`, as `HH:MM:SS [LEVEL] message`
- `claude-code-sync.log`, as `[YYYY-MM-DD HH:MM:SS] [LEVEL] message`, in local time; a failed file write is dropped

`rotate_log_of_locked_run` runs only under the [run lock](#run-lock), because two runs rotating at once would lose old logs:

- It rotates when the first line's timestamp is a week old, or can't be read. An empty or missing log isn't rotated.
- `.log.4` is deleted, `.log.1`–`.log.3` move up one, and the log becomes `.log.1`.
- The new log starts with a `Log file rotated to …` line.
- A failed rotation logs a warning.
