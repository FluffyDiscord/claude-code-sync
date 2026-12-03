# claude-code-sync

[![CI](https://github.com/FluffyDiscord/claude-code-sync/actions/workflows/ci.yml/badge.svg)](https://github.com/FluffyDiscord/claude-code-sync/actions/workflows/ci.yml)
[![Release](https://github.com/FluffyDiscord/claude-code-sync/actions/workflows/release.yml/badge.svg)](https://github.com/FluffyDiscord/claude-code-sync/actions/workflows/release.yml)

Sync Claude Code conversations, settings, skills and rules between machines through a git repository you own.

New here: follow [Usage](#usage). Second machine: see [Add another machine](#add-another-machine).

## Features

- [Conversation sync](#how-a-pull-merges) — the same session continued on two machines merges into one transcript
- [Artifact sync](#artifact-sync) — settings, memory, skills, agents, commands, rules, hooks, plugin manifests, plans, todos and prompt history follow you
- [Project map](#project-map) — a project kept at a different path on each machine stays one project; unmapped projects never download
- [Machine-neutral paths](#machine-neutral-paths) — hook commands and status lines that name a path work on every machine
- [Deletions that propagate](#deletions-that-propagate) — delete a skill once, it's gone everywhere; a fresh machine can't wipe the repo
- [External merge tool](#external-merge-tool) — resolve a differing file in a three-way merge window instead of picking a side
- [Purge](#purge) — drop old transcripts from the machine and the repo together; by default never sooner than Claude Code would
- [Secrets guard](#what-is-never-synced) — credentials, local settings and keys never leave the machine, whatever the config says
- [Undo](#undo) — reverse the last pull or push from an automatic snapshot
- [Self-update](#self-update) — `sync` installs the latest release before it runs

## Install

Download the build for your platform. Linux x86_64:

```bash
mkdir -p ~/.local/bin
curl -fsSL https://github.com/FluffyDiscord/claude-code-sync/releases/latest/download/claude-code-sync-linux-x86_64-musl.tar.gz \
  | tar -xz -C ~/.local/bin
```

`~/.local/bin` must be on your `PATH`. To update, run [`claude-code-sync self-update`](#self-update).

Every [release](https://github.com/FluffyDiscord/claude-code-sync/releases) has these assets, each with a `.sha256` file:

| Platform | Asset |
|---|---|
| Linux x86_64, static | `claude-code-sync-linux-x86_64-musl.tar.gz` |
| Linux x86_64, glibc | `claude-code-sync-linux-x86_64.tar.gz` |
| Linux ARM64, static | `claude-code-sync-linux-aarch64-musl.tar.gz` |
| Linux ARM64, glibc | `claude-code-sync-linux-aarch64.tar.gz` |
| macOS Apple Silicon | `claude-code-sync-macos-aarch64.tar.gz` |
| macOS Intel | `claude-code-sync-macos-x86_64.tar.gz` |
| Windows x86_64 | `claude-code-sync-windows-x86_64.exe.zip` |
| Windows ARM64 | `claude-code-sync-windows-aarch64.exe.zip` |

The static musl builds have no dependencies and run on any distro, Alpine and NixOS included.

You also need `git` on your `PATH`. Git LFS is optional; see [Git LFS](#git-lfs).

**Keep `~/.claude` and the sync repo on ext4, btrfs, xfs, tmpfs, APFS or NTFS.** claude-code-sync swaps files atomically. On a filesystem that can't, such as FAT or exFAT, every command that changes data stops with `<dir> is on a filesystem without atomic file swaps (FAT or exFAT?). claude-code-sync needs ext4, btrfs, xfs, tmpfs, APFS or NTFS.`

### Cargo

```bash
cargo install --locked --git https://github.com/FluffyDiscord/claude-code-sync
```

To update, run the same command again. For how `self-update` and `sync` treat this binary, see [`self-update`](#self-update).

> The `claude-code-sync` crate on crates.io is the original upstream project, not this fork.

## Usage

1. Create an empty **private** repository on GitHub, GitLab or any git host, and check that git can reach it:

   ```bash
   ssh -T git@github.com
   ```

   No access yet → see [Remote repository access](#remote-repository-access).

2. Run the setup wizard:

   ```bash
   claude-code-sync init
   ```

   It asks for:

   - the remote URL, or a local directory with an optional remote
   - where to clone the remote: the [config directory](#files-and-directories)`/repo`, or a path you give
   - whether to skip attachments (default: yes)
   - whether to skip old conversations, and how many days old (default: no; 30 days when you say yes)
   - which [artifact categories](#artifact-sync) to sync (default: all except hooks)

   On a machine that isn't set up yet, other commands run this setup too; see [Commands](#commands).

3. Map each project you want to sync on this machine:

   ```bash
   claude-code-sync config --map-project /home/user/work/app
   ```

   This maps it under the id `app`. See [Project map](#project-map) for what mapping changes.

4. Sync:

   ```bash
   claude-code-sync sync
   ```

   See [`sync`](#sync) for what it does.

### Add another machine

1. Install, then clone the same repository:

   ```bash
   claude-code-sync init --remote git@github.com:you/claude-history.git
   ```

   The clone goes to the [config directory](#files-and-directories)`/repo`. To put it elsewhere, see [`init`](#init).

2. Turn on the artifact categories you want here. Each machine keeps its own list, and a clone starts with none:

   ```bash
   claude-code-sync config --enable-artifacts all
   ```

   For hooks, see [Hooks run code](#hooks-run-code).

3. Map the projects this machine works on, under the same ids as on the first machine:

   ```bash
   claude-code-sync config --map-project app=/Users/you/src/app
   ```

4. Sync:

   ```bash
   claude-code-sync sync
   ```

The pulled [artifacts](#artifact-sync) land in `~/.claude`.

### Non-interactive setup

For scripts and fresh machines, put the answers in a file:

`~/.claude-code-sync-init.toml`

```toml
repo_path = "~/claude-history-sync"
remote_url = "git@github.com:you/claude-history.git"
clone = true
exclude_attachments = false
# exclude_older_than_days = 30
enable_lfs = false
sync_subdirectory = "projects"
use_project_name_only = false

[sync_artifacts]
settings = true
memory = true
skills = true
agents = true
commands = true
rules = true
hooks = false
plugins = true
plans = true
todos = true
prompt_history = true
```

```bash
claude-code-sync init
```

- Only `repo_path` is required. The other values shown are the defaults, except `remote_url`, `clone` and `[sync_artifacts]`.
- A category left out of `[sync_artifacts]` stays off.
- `clone = true` needs `remote_url`.
- `remote_url` takes the same URLs as [`init --remote`](#init).

`init` with no flags, or any first command, reads the first of these files that exists:

1. `$CLAUDE_CODE_SYNC_INIT_CONFIG`
2. `~/.claude-code-sync-init.toml`
3. `<config dir>/init.toml`

None found → the wizard runs. To name the file, use [`init --config`](#init).

To copy this machine's setup, run [`config --export`](#config), copy the file to `~` on the new machine and run `init` there.

> The file holds this machine's absolute `repo_path`. Change it when the new machine keeps the repo elsewhere, for example on a different OS.

Some settings aren't exported; [`config`](#config) lists them.

## How a pull merges

Claude Code keeps each conversation as a `.jsonl` file under `~/.claude/projects/<project>/`. A pull compares this machine's copy of each conversation with the repo's.

| Situation | What happens |
|---|---|
| The session exists only in the repo | The pull copies it here. If Claude Code creates the file here during the pull, the remote messages are appended to it instead. |
| The session exists only here | The pull leaves it alone, and the next push sends it. |
| Your copy already has every message of the repo's | It stays as it is, with no conflict. |
| Both machines changed the session | Your lines stay exactly as written. Messages only the other machine has are appended. |
| Your copy ends in a line Claude Code is still writing, or keeps changing during the merge | It's left untouched, with no prompt and no copy. The next sync merges it. |
| The merge fails (a damaged file) and you're in a terminal | You see why and pick `local`, `remote`, `both (remote saved as a copy)` or `details`, then confirm with `Apply?`. |
| The merge fails and there's no terminal | Your copy stays. The remote one is saved as `<config dir>/conflicts/<project>/<session>-conflict-<YYYYMMDD-HHMMSS>.jsonl`. |

- A pull replaces a local transcript only when you pick `remote`. Lines Claude Code wrote after the conflict was found stay, after the remote lines. When older lines changed too, the file is left as it is and the next pull resolves it.
- Answering no at `Apply?` stops the pull with `Resolution cancelled by user.`, and the error says how many conflicts were already smart merged. `claude-code-sync undo pull` reverts what the pull wrote.
- `<project>` is the project's folder name under `~/.claude/projects`, and the time is UTC.
- A remote version that's already saved as a `-conflict-` copy isn't saved again. Copies stay on this machine and never sync.
- [`report`](#report) prints the conflicts of the last pull.

Merge internals: [docs/architecture.md](docs/architecture.md).

When both machines pushed since your last pull, the pull first merges the two branches of the sync repo:

| File both machines changed | What happens |
|---|---|
| A transcript (`*.jsonl`) or `MEMORY.md` | Git merges it and keeps both sides' lines, with no prompt. |
| A file that differs only in date-times (`lastUpdated`, `modified: …`, millisecond timestamps) | It keeps the later dates, with no prompt. |
| A transcript one side deleted and the other changed | It keeps the side that still has it, with no prompt. |
| Any other file | It asks per file: `remote`, `local`, `merge` or `stop`. |

- With a [merge tool](#external-merge-tool) set, the prompt offers `merge` too.
- The merge is undone and the pull stops when you pick `stop` or close the prompt, or when there's no terminal to ask in. Nothing reaches `~/.claude`.
- An unreachable remote also stops the pull before anything is merged. `pull --fetch-remote false` merges only what the local sync repo already holds.

## Artifact sync

Each machine picks which parts of `~/.claude` to sync besides conversations. Every category stays off until you turn it on, in the [setup wizard](#usage) or with `config`:

```bash
claude-code-sync config --enable-artifacts all
claude-code-sync config --enable-artifacts settings,skills,agents,commands,plugins,prompt-history
claude-code-sync config --disable-artifacts todos
```

| Category | Covers | Notes |
|---|---|---|
| `settings` | `settings.json`, `keybindings.json` | Paths are made [machine-neutral](#machine-neutral-paths). |
| `memory` | `~/.claude/CLAUDE.md` | Your global user memory. |
| `skills` | `~/.claude/skills/` | The whole tree. |
| `agents` | `~/.claude/agents/` | Subagent definitions. |
| `commands` | `~/.claude/commands/` | Slash commands. |
| `rules` | `~/.claude/rules/` | Rule files. |
| `hooks` | `~/.claude/hooks/` | Scripts that run automatically; see below. |
| `plugins` | `plugins/installed_plugins.json`, `plugins/known_marketplaces.json` | Manifests only, never plugin caches. Paths are made machine-neutral. |
| `plans` | `~/.claude/plans/` | Plan-mode documents. They may hold sensitive text. |
| `todos` | `~/.claude/todos/` | Session task lists. They change often. |
| `prompt-history` | `~/.claude/history.jsonl` | Merged line by line; see [Conflict policy](#conflict-policy). |

- For `all` and the other artifact flags, see [`config`](#config).
- [`status`](#status) shows the drift per category.

Attachments aren't a category. Every other file in a project folder under `~/.claude/projects/` syncs with its project: images, PDFs and the project's `memory/` folder.

To leave them out, set [`exclude_attachments`](#configuration), or pass `--exclude-attachments` to [`push`](#push) or [`sync`](#sync) for one run.

A `.gitignore` inside a synced folder (say `~/.claude/skills/x/.gitignore`) keeps the files it matches out of the repo.

- A file the repo already holds stays there unchanged when a `.gitignore` starts matching it, and other machines keep their copy.
- Symlinks inside synced folders are skipped.
- A symlinked `settings.json`, `keybindings.json` or `CLAUDE.md` stays a link: a pull writes to its target. When the target is missing, the pull skips the file with `link target missing`.
- Files over [`max_file_size_bytes`](#configuration) are skipped with a warning.

### Hooks run code

**Enable `hooks` only for a repository you control.** Every machine that syncs the repo runs the scripts in `~/.claude/hooks/` automatically, and the `settings.json` that registers them syncs too. Enable them by name (`all` leaves them out; see [`config`](#config)):

```bash
claude-code-sync config --enable-artifacts hooks
```

Even under [`pull --interactive`](#pull), a new file from the repo is written without asking, executable bit included.

### The executable bit

- Only the executable bit travels. A `chmod +x` with no content change still syncs.
- It's only ever granted, never removed. Repeat a `chmod -x` on each machine.
- A pull adds only the owner's execute bit and never widens other permissions. A file a pull creates is readable by you only (`0600`, or `0700` when executable).
- It needs `core.fileMode = true` in the sync repo, git's default everywhere but Windows checkouts.
- On Windows the bit is neither read nor set.

### What is never synced

A built-in denylist applies in both directions. Each name matches at any depth:

- Files: `.credentials.json`, `settings.local.json`, `.claude.json`, `stats-cache.json`, `.last-update-result.json`, `mcp-needs-auth-cache.json`, `*.pem`, `*.key` (any case)
- Files or folders starting with `.env` or `daemon`
- Folders: `shell-snapshots/`, `session-env/`, `file-history/`, `paste-cache/`, `cache/`, `debug/`, `statsig/`, `backups/`, `sessions/`, `.trash/`
- Paths that aren't valid UTF-8
- Copies a run left beside a file: names ending in `.sync-aside` or `.sync-replaced`, or in `.sync-kept-` and six letters or digits

A pull refuses these paths with a warning, even when the repo holds them. Every push also keeps a managed block in the repo's `.gitignore` that lists them all except the left-behind copies.

A run leaves a copy beside a file when it's killed mid-write, or when Claude Code saves the file while the run replaces it. The next run that changes data cleans up:

- A `.sync-aside` or `.sync-replaced` copy goes back in place when the file is gone, or is deleted when the file already holds its content.
- A transcript or `history.jsonl` set aside as `.sync-aside` gets its lines back in front of the new ones.
- Any other copy is kept as `<name>.sync-kept-XXXXXX`, with a warning. **Compare it with `<name>` and delete the copy once nothing in it is missing.** No run deletes it.

### Conflict policy

**A pull takes only what the other machine changed.** Each machine remembers the version of each file it last synced and compares all three.

This covers every artifact except `MEMORY.md` and `history.jsonl`, which merge line by line.

| Since the last sync | What the pull does |
|---|---|
| Only the remote changed the file | It takes the remote version. |
| Only this machine changed it | It keeps it, and the next push sends it. |
| This machine deleted it, in a category where [deletions propagate](#deletions-that-propagate) | It leaves it deleted, and the next push removes it from the repo. If the remote edited it meanwhile, the pull restores it. |
| The remote deleted it and this machine edited it, or the pull can't tell | It keeps the file and warns. The next push restores it. |
| Both changed only its dates | It keeps the later dates. |
| Both changed it | In a terminal it asks `remote` / `local`, plus `merge` with a [merge tool](#external-merge-tool). Otherwise it keeps this machine's version and warns, and the next push sends it. |
| This machine never synced it, and it's missing here | It takes the remote version. |
| This machine never synced it, and it differs here | Same as "Both changed it". |

- To reverse a pull, run [`undo pull`](#undo).
- To confirm each change first, run [`pull --interactive`](#pull).
- A file you edit while the pull runs keeps your version.
- A push leaves a repo copy alone when only the other machine changed it since the last sync. The next pull brings it here.
- A push that replaces a repo version this machine never pulled saves that version first, with a warning, as `<config dir>/conflicts/<repo path>.from-repo-<YYYYMMDD-HHMMSS>`, in UTC. For example: `conflicts/artifacts/settings/settings.json.from-repo-…`.
- `history.jsonl` is never overwritten. Push and pull both merge the lines of both sides, drop duplicates and sort by time, so prompt history only grows.

### Memory indexes

A project's `memory/MEMORY.md` merges line by line against the version both machines last agreed on. Push and pull both merge it, so neither side overwrites the other's lines.

- Your edits win: a line you changed keeps your text.
- The other machine's edits reach the lines you didn't touch, headings and prose included. A line it deleted goes, unless you edited it.
- A line only the other side added lands after the line it follows there, so an entry stays in its section.
- A list entry is matched by the file it links to, so an entry with new wording is still the same entry. Other lines are matched by their exact text.
- An entry that links to a file name missing from its `memory/` folder is dropped.
- Before the first sync there's no agreed version: nothing is deleted, your text wins, and the other side's extra lines are added.

### Sync repository layout

```text
<sync repo>/
  .gitignore              # managed never-sync block
  .gitattributes          # LF line endings; line-union merge for *.jsonl and MEMORY.md
  projects/               # transcripts and attachments (sync_subdirectory)
  artifacts/
    settings/  memory/  skills/  agents/  commands/  rules/
    hooks/     plugins/ plans/   todos/   prompt-history/
```

`skills/`, `agents/`, `commands/`, `rules/` and `hooks/` each hold an empty `.synced` marker once a push has synced them.

## Machines that differ

### Project map

Claude Code names a project folder after its absolute path, so one project is `-home-user-work-app` on Linux and `-Users-you-src-app-renamed` on a Mac. Map it once per machine and both store it as `projects/app/`:

```bash
# Linux: id `app`
claude-code-sync config --map-project /home/user/work/app

# Mac, where it lives elsewhere under another name
claude-code-sync config --map-project app=/Users/you/src/app-renamed

# Drop a mapping
claude-code-sync config --unmap-project app
```

Each machine writes the project back into its own folder in `~/.claude/projects`, which keeps its name, because Claude Code reads only that one.

| Rule | Behavior |
|---|---|
| Id | It must be a plain folder name. |
| Path | It must be absolute. `--map-project` normalizes it, dropping a trailing slash. In `config.toml` write it in that normalized form. |
| An id another path already uses | It's refused. Use another id: `--map-project personal-app=/home/user/personal/app`. |
| Two ids whose paths encode to one folder | They're refused. |
| Moving an id to a new path | Run `--unmap-project app --map-project app=/new/path`. |
| The repo already holds the project under its encoded path | The next push moves it into `projects/app/`. |

When that move finds a file in both folders:

- A transcript gets the missing messages appended.
- `MEMORY.md` merges, and the `projects/app/` lines win.
- Any other file is kept as `<name>.from-<encoded folder>.<ext>`.

**Only mapped projects pull.** This machine's clone checks out only the mapped projects, the folders of its own projects and the shared artifacts. `purge` here prunes only the projects checked out here.

**Push sends every transcript of this machine.** Unmapped projects go to the repo under their encoded folder name as a backup, or under the project name with `--use-project-name-only true`.

- The project memory and attachments of unmapped projects stay here.
- Push skips a folder named after another machine's home (`-home-k-…` on a Mac, `C--Users-Admin-…` on Linux) unless it's mapped. Windows drive folders on Linux or macOS, and Unix-path folders on Windows, are skipped the same way.
- A push never drops lines from a repo transcript. When the repo copy has messages this machine lacks, only the new local messages are appended to it.

To sync every project instead:

```bash
claude-code-sync config --mapped-projects-only false
```

- The whole repo is checked out, and the skipping of other machines' folders stops.
- Unmapped projects push their project memory and attachments too.
- A file under an id this machine hasn't mapped is skipped, not written where Claude Code would never read it. Run `--map-project` here.
- For a warning per skipped file, set [`warn_each_skipped_file`](#configuration).

### Machine-neutral paths

`settings` and `plugins` are stored with this machine's paths replaced by `__CLAUDE_DIR__` and `__HOME__`. A pull writes them back with the local paths.

- This covers every value that names a path, in new keys too.
- A path is replaced only as a whole: `/home/k` inside `/home/kevin` stays as it is.
- Windows paths come back with forward slashes.
- Only text files are rewritten.

### Deletions that propagate

Delete a file in `skills`, `agents`, `commands`, `rules`, `hooks` or a project's `memory/` folder, and the next push removes it from the repo. The other machines' next pull removes it there.

Other deletions don't propagate. Delete a transcript, another attachment, a plan, a todo, prompt history, `settings`, `CLAUDE.md` or a plugin manifest here, and the next pull brings it back from the repo.

| Guard | Effect |
|---|---|
| The machine has never synced | Nothing is deleted. |
| The category folder is missing locally | Push skips the category. |
| The category is missing from the repo | Pull skips the category, so an old branch doesn't read as "all deleted". |

- Deleting a category's last file still propagates.
- A file the other machine changed since the last sync stays in the repo, even when you deleted it here.
- To get deleted files back, run [`undo pull`](#undo).
- `undo push` clears this machine's record for the repo. The next sync runs without it, so nothing is deleted and every file that differs counts as changed on both sides. That sync then rebuilds the record.

Where the record lives: [Files and directories](#files-and-directories). How it works: [docs/architecture.md](docs/architecture.md).

## Commands

`claude-code-sync` with no command runs `sync`.

On a machine that isn't set up yet, every command except `init`, `config` and `self-update` sets it up first: from an [init file](#non-interactive-setup) if one exists, otherwise through the wizard.

`push`, `pull`, `sync`, `undo` and `cleanup-snapshots` accept `-v, --verbose` and `-q, --quiet`; you can't pass both.

`push`, `pull` and `sync` use the branch checked out in the sync repo. On a detached HEAD, a push or pull that talks to `origin` stops before changing anything, with `The sync repository has no branch checked out (detached HEAD) …`. With `--push-remote false` or `--fetch-remote false` they still work locally.

**One run that changes data at a time per machine.** A second one stops with `Another claude-code-sync run is in progress on this machine. …`. These run alongside it:

- `status`, `report`, `remote show`, `history list`, `history last` and `history review`
- `config --show` and `config --export`
- previews: `undo --preview`, `purge --dry-run`, `cleanup-snapshots --dry-run` and `self-update --check`

Each run that changes data first checks the [filesystem](#install) and cleans up the [copies an earlier run left](#what-is-never-synced).

### `init`

```bash
claude-code-sync init --remote git@github.com:you/claude-history.git                       # clone into <config dir>/repo
claude-code-sync init --clone --local ~/claude-sync --remote git@github.com:you/claude-history.git
claude-code-sync init --local ~/claude-sync                                                 # new or existing local repo
claude-code-sync init --local ~/claude-sync --remote git@github.com:you/claude-history.git  # adds the remote as origin
claude-code-sync init --config ./init.toml
```

Sets up the sync repository. With no flags it reads an [init file](#non-interactive-setup), or runs the wizard.

| Option | Meaning |
|---|---|
| `-l, --local <LOCAL>` | Where the sync repo lives |
| `-r, --remote <REMOTE>` | Remote URL: `https://`, `http://`, `git@` or `ssh://`. Without `--local` it clones into `<config dir>/repo` |
| `--clone` | Clone `--remote` into `--local`, or into `<config dir>/repo` when `--local` is missing. Fails without `--remote` |
| `-c, --config <CONFIG>` | Read an [init file](#non-interactive-setup); the other flags are ignored |

- `--local` without `--clone` doesn't clone. It opens the repo at that path if it's already a git repo, and creates an empty one otherwise.
- `--local` with `--remote` adds the remote as `origin` unless `origin` exists. A repo with no commits yet takes the remote's default branch name.

### `sync`

```bash
claude-code-sync sync
claude-code-sync sync -m "Daily sync" --exclude-attachments
```

Pulls, runs [purge](#purge) if `purge_after_sync` is on, then pushes to `origin`.

| Option | Meaning |
|---|---|
| `-m, --message <MESSAGE>` | Commit message |
| `--exclude-attachments` | Leave attachments out of this run's push |
| `-i, --interactive` | Preview and confirm; needs a terminal |

Answering no to `Pull?` stops the sync before the push.

**`sync` updates itself first.** When there's a newer release, it downloads it, checks the SHA-256, replaces the binary and restarts with the same arguments.

- When it's offline or the check fails, it logs a warning and syncs on the current version.
- A `cargo install` binary is left alone; `sync` prints the cargo command.
- No prebuilt release for your platform → it syncs on the current version.

To stay on the installed version:

```bash
CLAUDE_CODE_SYNC_NO_UPDATE=1 claude-code-sync sync
```

### `push`

```bash
claude-code-sync push -m "Weekly backup"
claude-code-sync push --push-remote false --exclude-attachments
```

Copies local history into the sync repo, commits, and pushes to `origin`. [Project map](#project-map) says which projects it sends.

| Option | Default | Meaning |
|---|---|---|
| `-m, --message <MESSAGE>` | generated | Commit message |
| `--push-remote [<BOOL>]` | `true` | `false` → commit to the local sync repo only. A bare `--push-remote` means `true` |
| `--exclude-attachments` | off | Leave out [attachments](#artifact-sync) for this run |
| `-i, --interactive` | off | Show the plan and confirm. Answering no copies and commits nothing. Needs a terminal |

The generated message counts the sessions and artifacts this push changed, and leaves out a count of 0: `Sync 2 sessions, 1 artifact at 2026-12-03 09:15:00 UTC`.

**A failed push to the remote fails the command.** The commit stays in the local sync repo, and the next `push` or `sync` sends it, even with no new changes.

- With no `origin`, `push` only commits locally.
- `push` refuses to run while the sync repo holds a merge an interrupted pull left unfinished. Run `pull` to settle or undo it first.
- A session Claude Code is writing right now is pushed up to its last complete line. The next push takes the rest.
- A repo transcript with lines this tool can't parse keeps every line; your messages it lacks are appended, with a warning. A Git LFS pointer is left as it is, with a warning.
- A repo transcript ending in a half-written line loses that fragment when the push adds to it, with a warning.

### `pull`

```bash
claude-code-sync pull
claude-code-sync pull --fetch-remote false
```

Fetches the remote and merges it into `~/.claude`. See [How a pull merges](#how-a-pull-merges) and [Conflict policy](#conflict-policy).

| Option | Default | Meaning |
|---|---|---|
| `--fetch-remote [<BOOL>]` | `true` | `false` → merge only what's already in the local sync repo. A bare `--fetch-remote` means `true` |
| `-i, --interactive` | off | Preview, and confirm each overwrite, each deletion and each new executable bit on an existing file. Needs a terminal |

> Answering no to `Pull?` resets the sync repo to where it was before the pull and leaves `~/.claude` untouched.

If the remote doesn't have the branch yet, there's nothing to pull.

### `status`

```bash
claude-code-sync status --show-conflicts --show-files
```

Shows the repo path, whether a remote is set, the branch, uncommitted changes, local and sync-repo session counts, and, per artifact category, how many files differ from the repo. Sync-repo projects with no local match get a warning.

| Option | Meaning |
|---|---|
| `--show-conflicts` | Conflicts from the last sync |
| `--show-files` | Local session files that would sync, the first 20 with their message counts |

### `config`

```bash
claude-code-sync config --show
claude-code-sync config --interactive      # pick a setting to change
claude-code-sync config --wizard           # step through every setting
claude-code-sync config --exclude-projects "*test*,*temp*"
claude-code-sync config --enable-lfs true --lfs-patterns "*.png,*.pdf"
claude-code-sync config --map-project ~/work/shop
```

Changes settings in [the config file](#configuration). With no flags it opens a menu to switch the active repository or edit filters.

| Option | Config key |
|---|---|
| `--exclude-older-than <DAYS>` | `exclude_older_than_days` |
| `--include-projects <PATTERNS>` | `include_patterns` |
| `--exclude-projects <PATTERNS>` | `exclude_patterns` |
| `--exclude-attachments <BOOL>` | `exclude_attachments` |
| `--enable-lfs <BOOL>` | `enable_lfs` |
| `--lfs-patterns <PATTERNS>` | `lfs_patterns` |
| `--sync-subdirectory <DIR>` | `sync_subdirectory`; can't be empty |
| `--use-project-name-only <BOOL>` | `use_project_name_only` |
| `--enable-artifacts <NAMES>` / `--disable-artifacts <NAMES>` | `[sync_artifacts]`; names or `all` |
| `--map-project [ID=]PATH` / `--unmap-project <ID>` | `[project_map]`; repeatable |
| `--mapped-projects-only <BOOL>` | `mapped_projects_only` |
| `--warn-each-skipped-file <BOOL>` | `warn_each_skipped_file` |
| `--merge-tool <CMD>` | `merge_tool`; `""` clears it |
| `--prefer-merge-tool <BOOL>` | `prefer_merge_tool` |
| `--purge-older-than <DAYS>` | `purge_older_than_days` |
| `--purge-after-sync <BOOL>` | `purge_after_sync` |
| `--show` | Print the current config |
| `-i, --interactive` | Menu of settings |
| `-w, --wizard` | Step-by-step wizard |
| `--export` | Write `.claude-code-sync-init.toml` to the current directory |

- Pattern lists and artifact names are comma-separated.
- `--show`, `--interactive`, `--wizard` and `--export` ignore the setting flags. Given together, the first of `--export`, `--interactive`, `--wizard`, `--show` runs.
- Artifact names: `settings`, `memory`, `skills`, `agents`, `commands`, `rules`, `hooks`, `plugins`, `plans`, `todos`, `prompt-history`.
- `--enable-artifacts all` turns on every category except `hooks`, which keeps its current setting. [Hooks run code](#hooks-run-code), so enable them by name.
- `--disable-artifacts all` turns every category off, `hooks` included.
- `--map-project PATH` uses the folder name as the id. For the other mapping rules, see [Project map](#project-map).
- **Mapping a project runs a sync right away.** If that sync fails, the mapping stays and the command prints `claude-code-sync sync` to retry.
- `--export` writes only what an [init file](#non-interactive-setup) holds. It warns about the patterns, the project map and the merge tool when they're set.

These settings aren't exported. Set them again on the new machine:

- include and exclude patterns
- the project map
- the merge tool and `prefer-merge-tool`
- LFS patterns
- `max_file_size_bytes`
- `mapped-projects-only` and `warn-each-skipped-file`
- the purge window and `purge-after-sync`

### `purge`

```bash
claude-code-sync purge --dry-run          # what would go, and how much space
claude-code-sync purge                    # asks first
claude-code-sync purge --yes              # for scripts
claude-code-sync purge --older-than 365
```

**Deletes transcripts past the retention window from this machine and from the sync repo.** Removing them on one side only would bring them back on the next sync.

| Option | Default | Meaning |
|---|---|---|
| `--older-than <DAYS>` | see below | Window for this run; below 30 → error |
| `--dry-run` | off | Show the plan and stop |
| `-y, --yes` | off | Delete without asking |

**Outside a terminal, `purge` deletes only with `--yes`.** Without it, it prints the plan, deletes nothing and exits 0.

**The default window is the longer of 180 days and this machine's Claude Code retention** (`cleanupPeriodDays` in `settings.json` or `settings.local.json`, 30 days if unset).

`--older-than` wins over `purge_older_than_days`, which wins over the default.

To purge on every [`sync`](#sync):

```bash
claude-code-sync config --purge-older-than 365
claude-code-sync config --purge-after-sync true
```

- A transcript's age is its last message, not the file date: a conversation pulled today is still as old as it was.
- A transcript with no readable timestamp is never purged.
- A session goes only when the sync repo's last commit holds every file of it on this machine: every entry of its transcripts, subagent transcripts included, and an identical copy of every other file. Anything not pushed yet stays until a push commits it.
- Each removal takes the session's `subagents/` and `tool-results/` folders and any superseded or orphaned copies with it.
- `purge` commits the removal on its own and doesn't push it; the next `push` or `sync` sends it. With `purge_after_sync`, the removal lands in the push commit.
- Git history keeps the purged files until you rewrite it.
- `purge` needs a sync repo with no uncommitted changes; run `push` first. With uncommitted changes, `purge_after_sync` skips the purge and the next sync runs it.

### `report`

```bash
claude-code-sync report
claude-code-sync report --format json --output conflicts.json
```

Prints the transcript conflicts of the last pull that got as far as writing to `~/.claude`. A pull that stops before that, declined at `Pull?` or unable to reach the remote, leaves the previous report.

| Option | Default | Meaning |
|---|---|---|
| `-f, --format <FORMAT>` | `markdown` | `json` or `markdown` (`md`), any case. Any other value prints a short summary to the terminal |
| `-o, --output <OUTPUT>` | stdout | Write to a file; `json` or `markdown` only, other formats fail |

### `remote`

```bash
claude-code-sync remote show
claude-code-sync remote set git@github.com:you/claude-history.git
claude-code-sync remote set --name origin https://github.com/you/claude-history.git
claude-code-sync remote remove
```

Shows or changes the sync repo's git remote. Push and pull use `origin`.

| Subcommand | Meaning |
|---|---|
| `show` | Sync directory, branch and each remote's URL |
| `set [-n NAME] <URL>` | Set or change a remote; `NAME` defaults to `origin`. URL starts with `https://`, `http://`, `git@` or `ssh://` |
| `remove [-n NAME]` | Remove a remote; `NAME` defaults to `origin`. An unknown name fails |

Setting or removing `origin` also updates the remote saved in `state.json`.

### `undo`

```bash
claude-code-sync undo pull --preview
claude-code-sync undo pull
claude-code-sync undo push
claude-code-sync undo pull --yes      # for scripts
```

Reverses the last pull or push.

| Subcommand | Effect |
|---|---|
| `pull` | Takes the newest pull that has a snapshot (a pull that wrote nothing has none). From a transcript or prompt history it merged into, removes only the lines the pull added. Restores every other file it changed or deleted and removes the files it created: transcripts, `-conflict-` copies and artifacts |
| `push` | Moves the sync repo back to the commit before the push (`git reset --soft`); the pushed files stay staged |

> Lines written to a transcript since the pull stay. Any other file you've edited or recreated since the pull stays as it is, with a message, even when the edit lands while the undo runs.

A pull that fails halfway is undone the same way.

**Outside a terminal, `undo` changes anything only with `--yes`.** Without it, it prints a hint and `Nothing was changed.` and exits 0. In a terminal it asks first; `-y, --yes` skips the question.

- `--preview` works on both subcommands and needs no `--yes`: it shows what would be restored, deleted and kept, then stops.
- `-v` and `-q` go before or after the subcommand.
- A successful undo deletes its snapshot and removes the operation from the history, so running it again undoes the one before. A failed one keeps both, so you can run it again.
- `undo push` doesn't touch the remote. If the push reached it, run `git push --force origin <branch>` in the sync repo.

### `history`

```bash
claude-code-sync history list
claude-code-sync history last -t pull
claude-code-sync history review
claude-code-sync history clear
```

Lists past pulls and pushes: type, time, branch, conversations affected, added / modified / conflict / unchanged counts, and whether a snapshot for undo exists.

| Subcommand | Meaning |
|---|---|
| `list [-l N]` | Recent operations; `N` defaults to 10 |
| `last [-t pull\|push]` | Details of the last operation, with artifact counts and the first 10 conversations |
| `review [-l N]` | Pick one of the last `N` operations to inspect; `N` defaults to 10. Needs a terminal |
| `clear` | Delete the history |

- The last 20 pulls and 20 pushes are kept.
- The next pull or push renames an unreadable history file to `operation-history.json.corrupt-<time>` and starts a new one.

### `cleanup-snapshots`

```bash
claude-code-sync cleanup-snapshots --dry-run
claude-code-sync cleanup-snapshots --max-count 3 --max-age-days 14
```

Deletes old undo snapshots. A snapshot goes only when it's both past the newest `--max-count` and older than `--max-age-days`.

| Option | Default | Meaning |
|---|---|---|
| `--max-count <MAX_COUNT>` | `5` | Newest snapshots kept, pulls and pushes counted together |
| `--max-age-days <MAX_AGE_DAYS>` | `7` | Snapshots newer than this are kept |
| `--dry-run` | off | List the snapshots that would go and stop |
| `-i, --interactive` | off | Show the snapshot inventory and confirm in a terminal |

- `-v` lists every snapshot as KEEP or DELETE, with its age and size.
- Every pull and push already runs this cleanup with the defaults.

### `self-update`

```bash
claude-code-sync self-update --check      # report only
claude-code-sync self-update
claude-code-sync self-update --to v0.5.4  # any release, downgrades included
claude-code-sync self-update --yes        # for scripts
```

Downloads the release for your platform, checks its SHA-256 and replaces the binary. It shows the version change and asks first.

| Option | Meaning |
|---|---|
| `--check` | Report whether an update exists |
| `--to <VERSION>` | Install this release instead of the latest; the `v` is optional |
| `--force` | Reinstall the current version, or replace a `cargo install` binary |
| `-y, --yes` | Don't ask |

**Outside a terminal, `self-update` installs only with `--yes`.** Without it, it changes nothing and exits 0.

- A binary in `~/.cargo/bin` is refused with the cargo command, so cargo's records stay right; `--force` replaces it anyway.
- No prebuilt release for your platform → it fails and prints the cargo command.
- A binary in a system path may need `sudo` to replace.

## External merge tool

**Get `merge` next to `remote` and `local` in the per-file prompt.**

```bash
claude-code-sync config --merge-tool "phpstorm merge"
claude-code-sync config --prefer-merge-tool true   # prompts start on merge when it's offered
```

The tool runs as `<merge_tool> <local> <remote> <base> <output>`, the JetBrains argument order. The prompt offers `merge` in three cases:

| Case | When you're asked | `<base>` |
|---|---|---|
| Git can't merge a file in the sync repo during a pull | In a terminal, when both sides still have the file | The version both machines started from |
| An artifact changed on both machines | In a terminal | Empty, because nothing records an ancestor |
| A pulled artifact differs from yours | Under `pull --interactive` or `sync --interactive` | Empty |

- `<output>` starts as a copy of your local version. Whatever the tool saves there is used, even the local version unchanged.
- A launcher that hands off to a running IDE and exits within 5 seconds is fine: the prompt then waits until you save `<output>`.
- A tool that exits with an error, or exits without saving, applies nothing.
- The prompt waits 15 minutes. To change that, set [`CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS`](#environment-variables).
- After a timeout or an unsaved exit, an artifact keeps the local version. A git conflict stops the pull.
- Esc in the prompt keeps the local version. For a git conflict it stops the pull.

Quote a program path that has spaces, with single or double quotes. In `config.toml`:

```toml
merge_tool = '"C:\Program Files\JetBrains\PhpStorm\bin\phpstorm64.exe" merge'
```

- There's no escape character. A backslash stays as typed, and the next matching quote always closes the quoted part.
- `config --merge-tool` refuses a command with an unclosed quote.

The panes are temporary files named `<file>.local.<ext>`, `<file>.remote.<ext>`, `<file>.base.<ext>` and `<file>.merged.<ext>`.

## Configuration

Settings live in `config.toml` in the [config directory](#files-and-directories). Set them with the [`config`](#config) flags, `config --interactive`, `config --wizard`, or by editing the file. Defaults:

```toml
# exclude_older_than_days = 30   # unset: no age limit
include_patterns = []
exclude_patterns = []
max_file_size_bytes = 10485760
exclude_attachments = false
enable_lfs = false
lfs_patterns = []
sync_subdirectory = "projects"
use_project_name_only = false
mapped_projects_only = true
# purge_older_than_days = 365    # unset: the purge default window
purge_after_sync = false
warn_each_skipped_file = false
merge_tool = ""
prefer_merge_tool = false

[sync_artifacts]
settings = false
memory = false
skills = false
agents = false
commands = false
rules = false
hooks = false
plugins = false
plans = false
todos = false
prompt_history = false

[project_map]
# app = "/home/user/work/app"
```

| Option | Default | Meaning |
|---|---|---|
| `exclude_older_than_days` | unset | Skip transcripts not modified in this many days |
| `include_patterns` | `[]` | Sync only transcripts whose `<project folder>/<file>` matches one |
| `exclude_patterns` | `[]` | Skip transcripts whose `<project folder>/<file>` matches one |
| `max_file_size_bytes` | `10485760` (10 MB) | Skip larger files, transcripts and artifacts alike |
| `exclude_attachments` | `false` | Skip [attachments](#artifact-sync) |
| `enable_lfs` | `false` | Store files matching `lfs_patterns` in [Git LFS](#git-lfs) |
| `lfs_patterns` | `[]` | Patterns LFS tracks |
| `sync_subdirectory` | `"projects"` | Repo folder that holds transcripts |
| `use_project_name_only` | `false` | Store unmapped projects under their folder name |
| `mapped_projects_only` | `true` | Pull only [mapped projects](#project-map) |
| `purge_older_than_days` | unset | [Purge](#purge) window in days |
| `purge_after_sync` | `false` | Purge during [`sync`](#sync) |
| `warn_each_skipped_file` | `false` | Warn once per file a pull can't place, instead of one combined warning |
| `merge_tool` | `""` | [Merge tool](#external-merge-tool) command |
| `prefer_merge_tool` | `false` | Start each per-file prompt on `merge` when it's offered; otherwise prompts start on `local` |
| `[sync_artifacts]` | all `false` | [Artifact categories](#artifact-sync) to sync |
| `[project_map]` | empty | One `id = "/absolute/path"` line per [mapped project](#project-map) |

- `exclude_older_than_days` and the patterns apply to transcripts only, not to artifacts.
- `max_file_size_bytes = 0` prints a warning, and 10 MB is used instead.
- `max_file_size_bytes` has no flag. Set it in MB under `config --interactive` or `config --wizard`, or edit the file.
- `sync_subdirectory` must be a relative path inside the repo. `.`, `..` and `artifacts` are refused.
- `purge_older_than_days` has a minimum of 30. The flag refuses less, and a smaller value in the file is raised to 30 with a warning.

Include and exclude patterns see the path below `~/.claude/projects`, like `-home-user-work-app/<session>.jsonl`:

- A pattern with `*` must match the whole path; `*` stands for any text.
- A pattern without `*` matches anywhere in the path.
- An exclude match wins over an include match.
- A mapped project, or one stored by its name with `use_project_name_only`, matches by this machine's folder name, on push and pull alike.
- An absolute pattern under `~/.claude/projects` is read as the path below it. Without a `*` it matches as a prefix.

**Any other absolute or `~` pattern stops every command that reads the config**, with an error naming the pattern. Rewrite it with `config --include-projects` / `--exclude-projects`, or in the file.

### Git LFS

```bash
claude-code-sync config --enable-lfs true
claude-code-sync config --lfs-patterns "*.png,*.pdf"
```

Install `git-lfs` first: `brew install git-lfs` on macOS, `apt install git-lfs` on Ubuntu and Debian, or from [git-lfs.com](https://git-lfs.com) on Windows. Without it, a push with LFS on fails with `git-lfs is not installed`.

Every push with `enable_lfs = true` runs `git lfs install --local` in the sync repo and adds a `<pattern> filter=lfs diff=lfs merge=lfs -text` line to `.gitattributes` for each pattern.

Turning LFS off later leaves those lines in place.

**Transcripts and prompt history never go to LFS**, so appends from two machines merge line by line:

- A pattern ending in `.jsonl` is skipped with a warning.
- The next pull or push removes any `*.jsonl filter=lfs` rule from `.gitattributes` and commits the change.
- When only such rules changed, that commit re-reads the transcripts alone, not the whole repo.

### Files and directories

| OS | Config directory |
|---|---|
| Linux | `$XDG_CONFIG_HOME/claude-code-sync` when `XDG_CONFIG_HOME` is an absolute path, otherwise `~/.config/claude-code-sync` |
| macOS | `~/Library/Application Support/claude-code-sync` |
| Windows | `%APPDATA%\claude-code-sync` |
| Other | `~/.claude-code-sync` |

`CLAUDE_CODE_SYNC_CONFIG_DIR` replaces this on every OS. The config directory holds:

| File | Content |
|---|---|
| `config.toml` | [Configuration](#configuration) |
| `state.json` | Each sync repo's path and remote, and which one is active |
| `repo/` | Default clone location |
| `operation-history.json` | Past pulls and pushes for [`history`](#history) |
| `snapshots/` | Undo snapshots |
| `conflicts/` | Remote copies of transcripts that [wouldn't merge](#how-a-pull-merges), and repo versions of artifacts [a push replaced](#conflict-policy) |
| `latest-conflict-report.json` | The last conflict report |
| `claude-code-sync.log`, `claude-code-sync.log.1`–`.4` | The log and the four before it; see [Logging](#logging) |
| `claude-code-sync.lock` | Keeps a second run from changing data at the same time; see [Commands](#commands) |
| `session-summaries.json` | Transcript summary cache |
| `init.toml` | Optional [init file](#non-interactive-setup) |

Two files live outside the config directory:

| File | Content |
|---|---|
| `~/.claude/.claude-code-sync-tracked.json` | What was last synced, for [deletions that propagate](#deletions-that-propagate); never synced |
| `~/.claude-code-sync-init.toml` | Optional [init file](#non-interactive-setup) |

### Environment variables

| Variable | Effect |
|---|---|
| `CLAUDE_CODE_SYNC_NO_UPDATE` | When set to any value, `sync` skips the [update check](#sync) |
| `CLAUDE_CODE_SYNC_INIT_CONFIG` | Path to an [init file](#non-interactive-setup); a missing file falls back to the other locations |
| `CLAUDE_CODE_SYNC_CONFIG_DIR` | Use `<value>/claude-code-sync` as the config directory |
| `CLAUDE_CODE_SYNC_CLAUDE_DIR` | Use this directory instead of `~/.claude` |
| `CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS` | Seconds the prompt waits for the [merge tool](#external-merge-tool) |
| `XDG_CONFIG_HOME` | Linux only: parent of the config directory. Ignored when it's empty or a relative path |
| `RUST_LOG` | Log level; see [Logging](#logging) |
| `NO_COLOR` | When set to any value, output has no colors |
| `CLICOLOR_FORCE` | When set to anything but `0`, output keeps colors even when it isn't a terminal |

- An empty `CLAUDE_CODE_SYNC_CONFIG_DIR`, `CLAUDE_CODE_SYNC_CLAUDE_DIR` or `CLAUDE_CODE_SYNC_INIT_CONFIG` is ignored. A relative one is read from the current directory.
- A `CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS` that isn't a whole number falls back to 15 minutes.

## Logging

Log messages go to stdout as `HH:MM:SS [LEVEL] message`, and to `claude-code-sync.log` in the [config directory](#files-and-directories) with the date. `RUST_LOG` sets the level for both: `trace`, `debug`, `info` (default), `warn`, `error` or `off`.

```bash
RUST_LOG=debug claude-code-sync sync
```

- [`--verbose` and `--quiet`](#commands) change the progress output, not the log level.
- Once the log's first line is a week old, the next run that changes data renames it to `claude-code-sync.log.1` and starts a new one.
- Older logs move up to `.log.2`, `.log.3` and `.log.4`, and the previous `.log.4` is deleted.

## Scheduled sync

Cron, every night at 2:00:

```bash
0 2 * * * $HOME/.local/bin/claude-code-sync sync -m "Nightly sync" >> $HOME/claude-code-sync-cron.log 2>&1
```

Without a terminal nothing can ask you, and output has no colors.

- For transcripts and git conflicts, see the no-terminal cases in [How a pull merges](#how-a-pull-merges).
- Artifacts both machines changed follow [Conflict policy](#conflict-policy).
- To keep cron on one version, see [`sync`](#sync).

## Remote repository access

claude-code-sync runs `git`, so it uses whatever access git already has. **Test with plain git first:** `git -C <sync repo> push origin <branch>`.

### SSH (recommended)

1. Create a key, if you have none:

   ```bash
   ssh-keygen -t ed25519 -C "you@example.com"
   ```

2. Load it into the agent:

   ```bash
   eval "$(ssh-agent -s)"
   ssh-add ~/.ssh/id_ed25519
   ```

3. Add `~/.ssh/id_ed25519.pub` to your host: [GitHub](https://github.com/settings/ssh/new) or [GitLab](https://gitlab.com/-/profile/keys).

4. Test:

   ```bash
   ssh -T git@github.com
   ```

5. Use the `git@…` URL in `init`, or switch an existing repo:

   ```bash
   claude-code-sync remote set git@github.com:you/claude-history.git
   ```

### HTTPS

Use a personal access token as the password (GitHub: a classic token with `repo` scope). Pick a credential helper so git remembers it:

| Platform | Command |
|---|---|
| macOS | `git config --global credential.helper osxkeychain` |
| Linux | `git config --global credential.helper /usr/share/doc/git/contrib/credential/libsecret/git-credential-libsecret` (needs `libsecret`) |
| WSL | `git config --global credential.helper "/mnt/c/Program\ Files/Git/mingw64/bin/git-credential-manager.exe"` |
| Any, in memory | `git config --global credential.helper 'cache --timeout=28800'` |
| Any, on disk | `git config --global credential.helper store` (plain text in `~/.git-credentials`) |

Then push once by hand to store the token:

```bash
git -C <sync repo> push origin <branch>
```

## Troubleshooting

| What you see | Cause | Fix |
|---|---|---|
| A pull takes no transcripts | No project is mapped, and `mapped_projects_only = true` | `config --map-project <path>` |
| `Failed to push to remote 'origin'` with `could not read Username` or `Authentication failed` | Git has no credentials | Set up [SSH or a credential helper](#remote-repository-access) |
| `Permission denied (publickey)` | The SSH key isn't loaded | `eval "$(ssh-agent -s)" && ssh-add ~/.ssh/id_ed25519` |
| A push is rejected by branch protection | The host blocks pushes to that branch | Lift the protection, or `git -C <sync repo> switch` to another branch |
| `The sync repository has no branch checked out (detached HEAD)` | The sync repo is on a detached HEAD | `git -C <sync repo> switch <branch>` |
| `Another claude-code-sync run is in progress on this machine` | Another run, say from cron, is still changing data | Wait for it to finish, then run the command again |
| `… is on a filesystem without atomic file swaps` or `… without renames that never overwrite` | `~/.claude` or the sync repo is on FAT, exFAT or a similar filesystem | Move it to ext4, btrfs, xfs, tmpfs, APFS or NTFS |
| `… changed while it was being written; its other version is kept as <name>.sync-kept-XXXXXX` | Claude Code saved the file while a run replaced it | Compare the copy with `<name>`, then delete it |
| `Nothing was merged into ~/.claude` in cron or CI | A git conflict, and no terminal to ask in | Run `claude-code-sync pull` in a terminal once |
| `the sync repository has uncommitted changes` on purge | The sync repo has changes no push has committed | `claude-code-sync push`, then purge |
| `git-lfs is not installed` | LFS is on, the binary is missing | Install `git-lfs` |
| `Skipping <file> (… MB, over the … MB max_file_size_bytes limit)` | The transcript is larger than `max_file_size_bytes` | Raise it under `config --interactive` |
| `Project patterns [...] are absolute paths outside ...` | An include or exclude pattern points outside `~/.claude/projects` | Rewrite it as `<project folder>/<file>` |
| Conflicts on every pull | One session is open on two machines at once, the clocks differ, or the machines use different filters | Sync before switching machines; align filters |
| A network error on push | The remote is unreachable | `git ls-remote <url>`; check `git -C <sync repo> remote -v` |

More detail: `RUST_LOG=debug`, or `GIT_TRACE=1 GIT_CURL_VERBOSE=1 claude-code-sync push` for git itself.

## Security

- Transcripts can hold anything you pasted into Claude Code. Use a private repository.
- Prefer SSH keys with a passphrase over stored tokens.
- `plans` and `hooks` carry extra risk; see [Artifact sync](#artifact-sync).
- Credentials and keys never sync; see [What is never synced](#what-is-never-synced).

## Contributing

Internals: [docs/architecture.md](docs/architecture.md). Open work and known bugs: [TODO.md](TODO.md).
