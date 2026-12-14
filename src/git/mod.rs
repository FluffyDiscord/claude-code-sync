pub mod attributes;
pub mod lfs;

use anyhow::{anyhow, Context, Result};
use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Default)]
pub struct ConflictedFile {
    pub path: String,
    pub base: Option<Vec<u8>>,
    pub local: Option<Vec<u8>>,
    pub remote: Option<Vec<u8>>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    KeepLocal,
    TakeRemote,
    WriteMerged(Vec<u8>),
    AbortMerge,
}

pub type ConflictResolver<'a> = &'a dyn Fn(&ConflictedFile) -> Result<ConflictChoice>;

pub(crate) fn build_git_command() -> Command {
    let mut command = Command::new("git");
    let runs_alone = crate::run_lock::is_held();
    if !runs_alone {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    command
}

pub fn is_repo(path: &Path) -> bool {
    path.join(".git").exists()
}

pub struct GitRepo {
    workdir: PathBuf,
}

impl GitRepo {
    pub fn open(path: &Path) -> Result<Self> {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

        if !is_repo(&path) {
            return Err(anyhow!(
                "Not a git repository: '{}' (no .git directory)",
                path.display()
            ));
        }

        Ok(Self { workdir: path })
    }

    pub fn init(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path)
            .with_context(|| format!("Failed to create directory '{}'", path.display()))?;

        let output = build_git_command()
            .args(["init"])
            .current_dir(path)
            .output()
            .context("Failed to run 'git init'")?;

        if !output.status.success() {
            return Err(anyhow!(
                "git init failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        let _ = build_git_command()
            .args(["config", "user.name", "Claude Code Sync"])
            .current_dir(path)
            .output();
        let _ = build_git_command()
            .args(["config", "user.email", "claude-code-sync@local"])
            .current_dir(path)
            .output();

        Self::open(path)
    }

    pub fn clone(url: &str, path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create parent directory for '{}'", path.display())
            })?;
        }

        let output = build_git_command()
            .args([
                "clone",
                "--filter=blob:none",
                "--sparse",
                url,
                &path.to_string_lossy(),
            ])
            .output()
            .context("Failed to run 'git clone'")?;

        if !output.status.success() {
            return Err(anyhow!(
                "git clone failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Self::open(path)
    }

    fn run_git(&self, args: &[&str]) -> Result<String> {
        let output = self.git_output(args)?;

        if !output.status.success() {
            return Err(anyhow!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    fn run_git_ok(&self, args: &[&str]) -> Result<()> {
        self.run_git(args)?;
        Ok(())
    }

    fn run_git_with_progress(&self, args: &[&str]) -> Result<()> {
        let mut child = build_git_command()
            .args(args)
            .arg("--progress")
            .current_dir(&self.workdir)
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to run 'git {}'", args.join(" ")))?;

        let stderr = child.stderr.take().expect("stderr is piped");
        let messages = show_git_progress(stderr);
        let status = child
            .wait()
            .with_context(|| format!("Failed to run 'git {}'", args.join(" ")))?;

        if !status.success() {
            return Err(anyhow!(
                "git {} failed:\n{}",
                args.join(" "),
                messages.join("\n")
            ));
        }

        Ok(())
    }

    fn git_output(&self, args: &[&str]) -> Result<std::process::Output> {
        build_git_command()
            .args(args)
            .current_dir(&self.workdir)
            .output()
            .with_context(|| format!("Failed to run 'git {}'", args.join(" ")))
    }

    fn remote_has_branch(&self, remote: &str, branch: &str) -> Result<bool> {
        let output = self.git_output(&["ls-remote", "--exit-code", "--heads", remote, branch])?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(2) => Ok(false),
            _ => Err(anyhow!(
                "Failed to reach remote '{remote}': {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )),
        }
    }

    fn only_sync_attributes_pending(&self) -> Result<bool> {
        let output = self.git_output(&["status", "--porcelain", "--untracked-files=all"])?;
        let status = String::from_utf8_lossy(&output.stdout);
        let mut lines = status.lines().filter(|l| !l.trim().is_empty()).peekable();
        Ok(lines.peek().is_some() && lines.all(|l| l.get(3..) == Some(".gitattributes")))
    }

    fn settle_conflicts(&self, resolve_conflict: ConflictResolver) -> Result<bool> {
        for file in self.read_conflicted_files()? {
            let choice = resolve_conflict(&file)?;
            match choice {
                ConflictChoice::KeepLocal => {
                    self.take_side("--ours", file.local.is_some(), &file.path)?;
                }
                ConflictChoice::TakeRemote => {
                    self.take_side("--theirs", file.remote.is_some(), &file.path)?;
                }
                ConflictChoice::WriteMerged(bytes) => {
                    std::fs::write(self.workdir.join(&file.path), bytes)
                        .with_context(|| format!("Failed to write the merged {}", file.path))?;
                    self.run_git_ok(&["--literal-pathspecs", "add", "--", &file.path])?;
                }
                ConflictChoice::AbortMerge => return Ok(false),
            }
        }

        self.run_git_ok(&["commit", "--no-edit"])?;
        Ok(true)
    }

    fn take_side(&self, side: &str, side_has_file: bool, path: &str) -> Result<()> {
        if !side_has_file {
            return self.run_git_ok(&[
                "--literal-pathspecs",
                "rm",
                "--quiet",
                "--force",
                "--",
                path,
            ]);
        }
        self.run_git_ok(&["--literal-pathspecs", "checkout", side, "--", path])?;
        self.run_git_ok(&["--literal-pathspecs", "add", "--", path])
    }

    fn read_conflicted_files(&self) -> Result<Vec<ConflictedFile>> {
        const COMMON_ANCESTOR_STAGE: &str = "1";
        const LOCAL_STAGE: &str = "2";
        const REMOTE_STAGE: &str = "3";

        let output = self.git_output(&["ls-files", "--unmerged", "-z"])?;
        let listed = output.status.success();
        if !listed {
            return Err(anyhow!(
                "git ls-files --unmerged failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        let listing = String::from_utf8_lossy(&output.stdout).into_owned();
        let mut files: BTreeMap<String, ConflictedFile> = BTreeMap::new();
        for entry in listing.split('\0').filter(|entry| !entry.is_empty()) {
            let (stage_entry, path) = entry
                .split_once('\t')
                .with_context(|| format!("Unexpected ls-files entry: {entry}"))?;
            let mut fields = stage_entry.split(' ');
            let object = fields.nth(1).context("ls-files entry without an object")?;
            let stage = fields.next().context("ls-files entry without a stage")?;
            let content = Some(self.read_blob(object, path)?);

            let file = files
                .entry(path.to_string())
                .or_insert_with(|| ConflictedFile {
                    path: path.to_string(),
                    ..Default::default()
                });
            match stage {
                COMMON_ANCESTOR_STAGE => file.base = content,
                LOCAL_STAGE => file.local = content,
                REMOTE_STAGE => file.remote = content,
                _ => return Err(anyhow!("Unexpected merge stage {stage} for {path}")),
            }
        }

        Ok(files.into_values().collect())
    }

    fn read_blob(&self, object: &str, path: &str) -> Result<Vec<u8>> {
        let path_argument = format!("--path={path}");
        let output = self.git_output(&["cat-file", "--filters", &path_argument, object])?;
        let read = output.status.success();
        if !read {
            return Err(anyhow!(
                "Failed to read {path} from the merge: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        Ok(output.stdout)
    }

    fn git_succeeds(&self, args: &[&str]) -> bool {
        build_git_command()
            .args(args)
            .current_dir(&self.workdir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    pub fn current_branch(&self) -> Result<String> {
        self.run_git(&["branch", "--show-current"])
    }

    pub fn checked_out_branch(&self) -> Result<String> {
        let branch_name = self.current_branch()?;
        let on_detached_head = branch_name.is_empty();
        if on_detached_head {
            return Err(anyhow!(
                "The sync repository has no branch checked out (detached HEAD), so there is \
                 no branch to sync with origin. Check its branch out with \
                 `git -C {} switch <branch>`, then run this again.",
                self.workdir.display()
            ));
        }
        Ok(branch_name)
    }

    pub fn has_unpushed_commits(&self, remote: &str, branch: &str) -> Result<bool> {
        let local_ref = format!("refs/heads/{branch}");
        let has_branch = self.git_succeeds(&["rev-parse", "--verify", "--quiet", &local_ref]);
        if !has_branch {
            return Ok(false);
        }
        let tracking_ref = format!("refs/remotes/{remote}/{branch}");
        let tracks_remote = self.git_succeeds(&["rev-parse", "--verify", "--quiet", &tracking_ref]);
        if !tracks_remote {
            return Ok(true);
        }
        let range = format!("{tracking_ref}..{local_ref}");
        let unpushed = self.run_git(&["rev-list", "--count", &range])?;
        Ok(unpushed != "0")
    }

    pub fn current_commit_hash(&self) -> Result<String> {
        self.run_git(&["rev-parse", "HEAD"])
    }

    pub fn stage_all(&self) -> Result<()> {
        let merge_is_unfinished = self.has_unfinished_merge();
        if merge_is_unfinished {
            return Err(anyhow!(
                "The sync repository has a merge an interrupted pull left unfinished. \
                 Run `claude-code-sync pull` to settle or undo it first."
            ));
        }
        let is_sparse = self.is_sparse();
        if is_sparse {
            return self.run_git_ok(&["-c", "core.safecrlf=false", "add", "-A", "--sparse"]);
        }
        self.run_git_ok(&["-c", "core.safecrlf=false", "add", "-A"])
    }

    fn is_sparse(&self) -> bool {
        let sparse_setting = self
            .run_git(&["config", "--get", "core.sparseCheckout"])
            .unwrap_or_default();
        sparse_setting == "true"
    }

    pub fn limit_checkout(&self, directories: Option<&[String]>) -> Result<()> {
        let is_sparse = self.is_sparse();

        let Some(directories) = directories else {
            if is_sparse {
                self.run_git_ok(&["sparse-checkout", "disable"])?;
            }
            return Ok(());
        };

        self.fetch_contents_on_demand()?;

        if is_sparse {
            let listed = self.run_git(&["sparse-checkout", "list"])?;
            let mut current: Vec<&str> = listed.lines().collect();
            current.sort_unstable();
            let mut wanted: Vec<&str> = directories.iter().map(String::as_str).collect();
            wanted.sort_unstable();
            wanted.dedup();
            if current == wanted {
                return Ok(());
            }
        }

        let mut arguments = vec!["sparse-checkout", "set", "--cone", "--skip-checks", "--"];
        arguments.extend(directories.iter().map(String::as_str));
        self.run_git_ok(&arguments)
    }

    fn fetch_contents_on_demand(&self) -> Result<()> {
        let has_origin = self.has_remote("origin");
        if !has_origin {
            return Ok(());
        }
        let filter = self
            .run_git(&["config", "--get", "remote.origin.partialclonefilter"])
            .unwrap_or_default();
        let is_partial_clone = filter == "blob:none";
        if is_partial_clone {
            return Ok(());
        }
        self.run_git_ok(&["config", "remote.origin.promisor", "true"])?;
        self.run_git_ok(&["config", "remote.origin.partialclonefilter", "blob:none"])
    }

    pub fn stage_renormalized(&self) -> Result<()> {
        let committed = self
            .run_git(&["show", "HEAD:.gitattributes"])
            .unwrap_or_default();
        let staged = self
            .run_git(&["show", ":.gitattributes"])
            .unwrap_or_default();
        let Some(pathspec) = attributes::renormalized_pathspec(&committed, &staged) else {
            return Ok(());
        };
        let tracked = self.run_git(&["ls-files", "--", pathspec])?;
        if tracked.is_empty() {
            return Ok(());
        }
        self.run_git_ok(&[
            "-c",
            "core.safecrlf=false",
            "add",
            "--renormalize",
            "--",
            pathspec,
        ])
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        self.run_git_ok(&["commit", "-m", message])
    }

    pub fn has_changes(&self) -> Result<bool> {
        let output = self.run_git(&["status", "--porcelain"])?;
        Ok(!output.is_empty())
    }

    pub fn add_remote(&self, name: &str, url: &str) -> Result<()> {
        self.run_git_ok(&["remote", "add", name, url])?;
        self.follow_remote_default_branch(name);
        Ok(())
    }

    fn follow_remote_default_branch(&self, remote: &str) {
        let has_commits = self.git_succeeds(&["rev-parse", "--verify", "--quiet", "HEAD"]);
        if has_commits {
            return;
        }
        let followed = self.adopt_remote_default_branch(remote);
        if let Err(error) = followed {
            log::warn!(
                "Kept the local branch name; failed to read the default branch of \
                 remote '{remote}': {error:#}"
            );
        }
    }

    fn adopt_remote_default_branch(&self, remote: &str) -> Result<()> {
        let listing = build_git_command()
            .args(["ls-remote", "--symref", remote, "HEAD"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .current_dir(&self.workdir)
            .output()
            .context("Failed to run 'git ls-remote'")?;
        if !listing.status.success() {
            return Err(anyhow!(
                "{}",
                String::from_utf8_lossy(&listing.stderr).trim()
            ));
        }
        let advertised = String::from_utf8_lossy(&listing.stdout);
        let remote_branch = advertised.lines().find_map(|line| {
            line.strip_prefix("ref: refs/heads/")
                .and_then(|rest| rest.strip_suffix("\tHEAD"))
        });
        let Some(remote_branch) = remote_branch else {
            return Ok(());
        };
        self.run_git_ok(&[
            "symbolic-ref",
            "HEAD",
            &format!("refs/heads/{remote_branch}"),
        ])
    }

    pub fn has_remote(&self, name: &str) -> bool {
        self.git_succeeds(&["remote", "get-url", name])
    }

    pub fn get_remote_url(&self, name: &str) -> Result<String> {
        self.run_git(&["remote", "get-url", name])
    }

    pub fn set_remote_url(&self, name: &str, url: &str) -> Result<()> {
        self.run_git_ok(&["remote", "set-url", name, url])?;
        self.follow_remote_default_branch(name);
        Ok(())
    }

    pub fn remove_remote(&self, name: &str) -> Result<()> {
        self.run_git_ok(&["remote", "remove", name])
    }

    pub fn list_remotes(&self) -> Result<Vec<String>> {
        let output = self.run_git(&["remote"])?;
        if output.is_empty() {
            Ok(Vec::new())
        } else {
            Ok(output.lines().map(|s| s.to_string()).collect())
        }
    }

    pub fn push(&self, remote: &str, branch: &str) -> Result<()> {
        self.send_to_remote(remote, branch)?;
        let tidied = self
            .limit_pack_memory()
            .and_then(|()| self.mark_pushed_objects_as_promised(remote));
        if let Err(error) = tidied {
            log::warn!("Pushed, but failed to tidy the sync repository's packs: {error:#}");
        }
        Ok(())
    }

    fn limit_pack_memory(&self) -> Result<()> {
        const PACK_MEMORY_BUDGET_MB: usize = 4096;
        const PACK_FIXED_MEMORY_MB: usize = 1024;

        let is_configured = self.git_succeeds(&["config", "--get", "pack.windowMemory"]);
        if is_configured {
            return Ok(());
        }
        let threads = std::thread::available_parallelism().map_or(1, usize::from);
        let window_memory_mb = ((PACK_MEMORY_BUDGET_MB - PACK_FIXED_MEMORY_MB) / threads).max(1);
        self.run_git_ok(&[
            "config",
            "pack.windowMemory",
            &format!("{window_memory_mb}m"),
        ])
    }

    // @invariant In a partial clone, pushed objects must sit in .promisor packs: every fetch
    // otherwise copies the full snapshot they reach into a new pack (git index-pack --promisor).
    fn mark_pushed_objects_as_promised(&self, remote: &str) -> Result<()> {
        let promisor_setting = self
            .run_git(&["config", "--get", &format!("remote.{remote}.promisor")])
            .unwrap_or_default();
        let is_partial_clone = promisor_setting == "true";
        if !is_partial_clone {
            return Ok(());
        }

        self.run_git_ok(&["repack", "-d", "-q"])?;
        let pack_directory =
            self.workdir
                .join(self.run_git(&["rev-parse", "--git-path", "objects/pack"])?);
        let entries = std::fs::read_dir(&pack_directory)
            .with_context(|| format!("Failed to list '{}'", pack_directory.display()))?;
        for entry in entries {
            let pack = entry?.path();
            let is_pack = pack.extension() == Some("pack".as_ref());
            if !is_pack {
                continue;
            }
            let holds_expiring_objects = pack.with_extension("mtimes").exists();
            if holds_expiring_objects {
                continue;
            }
            let marker = pack.with_extension("promisor");
            let is_marked = marker.exists();
            if !is_marked {
                std::fs::write(&marker, "")
                    .with_context(|| format!("Failed to write '{}'", marker.display()))?;
            }
        }

        self.compact_duplicated_objects()
    }

    fn compact_duplicated_objects(&self) -> Result<()> {
        const DUPLICATION_FACTOR: usize = 2;

        let counts = self.run_git(&["count-objects", "-v"])?;
        let packed_objects: usize = counts
            .lines()
            .find_map(|line| line.strip_prefix("in-pack: "))
            .and_then(|count| count.parse().ok())
            .context("git count-objects printed no in-pack count")?;
        let listing = self.run_git(&[
            "cat-file",
            "--batch-all-objects",
            "--batch-check",
            "--unordered",
        ])?;
        let distinct_objects = listing.lines().count();

        let mostly_duplicates = packed_objects > distinct_objects * DUPLICATION_FACTOR;
        if !mostly_duplicates {
            return Ok(());
        }
        log::info!(
            "The sync repository stores {packed_objects} packed objects for {distinct_objects} \
             distinct ones; repacking it once"
        );
        self.run_git_ok(&["repack", "-a", "-d", "-q"])
    }

    fn send_to_remote(&self, remote: &str, branch: &str) -> Result<()> {
        self.run_git_with_progress(&["push", remote, branch])
            .with_context(|| {
                format!(
                    "Failed to push to remote '{remote}'\n\n\
                    Possible causes:\n\
                    1. Authentication failed - ensure credentials are configured\n\
                    2. No permission to push to this repository\n\
                    3. Network connectivity issues\n\
                    4. Remote branch protection rules\n\n\
                    For HTTPS: Run 'git config --global credential.helper store' and try again\n\
                    For SSH: Ensure SSH keys are set up with 'ssh -T git@github.com'"
                )
            })
    }

    pub fn pull(
        &self,
        remote: &str,
        branch: &str,
        resolve_conflict: ConflictResolver,
    ) -> Result<()> {
        let interrupted_merge_left = self.has_unfinished_merge();
        if interrupted_merge_left {
            self.run_git_ok(&["merge", "--abort"])
                .context("Failed to undo the merge an interrupted pull left unfinished")?;
            log::warn!("Undid the merge an interrupted pull left unfinished; merging again");
        }

        if !self.remote_has_branch(remote, branch)? {
            log::info!("Remote '{remote}' has no branch '{branch}' yet; nothing to pull");
            return Ok(());
        }

        self.run_git_with_progress(&["fetch", remote, branch])
            .with_context(|| format!("Failed to fetch from remote '{remote}'"))?;

        if !self.git_succeeds(&["rev-parse", "--verify", "HEAD"]) {
            if self.only_sync_attributes_pending()? {
                let _ = self.git_output(&["rm", "--cached", "--quiet", ".gitattributes"]);
                std::fs::remove_file(self.workdir.join(".gitattributes"))
                    .context("Failed to set aside the uncommitted .gitattributes")?;
            }
            if self.has_changes()? {
                return Err(anyhow!(
                    "Failed to check out '{remote}/{branch}': the sync repository has no commit \
                     of its own yet, and taking the remote's history would discard the files \
                     waiting in it. Move them out of {}, then pull again.",
                    self.workdir.display()
                ));
            }
            return self
                .run_git_ok(&["reset", "--hard", "FETCH_HEAD"])
                .with_context(|| format!("Failed to check out '{remote}/{branch}'"));
        }

        let merge = self.git_output(&[
            "merge",
            "--no-stat",
            "--no-edit",
            "-X",
            "no-renames",
            "FETCH_HEAD",
        ])?;
        if merge.status.success() {
            return Ok(());
        }

        let merge_started = self.has_unfinished_merge();
        let settled = if merge_started {
            self.settle_conflicts(resolve_conflict)
        } else {
            Ok(false)
        };
        if let Ok(true) = settled {
            return Ok(());
        }

        let details = match settled {
            Err(error) => format!("{error:#}"),
            _ => format!(
                "{}{}",
                String::from_utf8_lossy(&merge.stdout),
                String::from_utf8_lossy(&merge.stderr)
            ),
        };
        let state = if !merge_started {
            "Nothing was merged; the sync repository is as it was."
        } else if self.git_succeeds(&["merge", "--abort"]) {
            "The merge was undone; the sync repository is as it was."
        } else {
            "The merge could not be undone; the sync repository needs attention."
        };

        Err(anyhow!(
            "Failed to merge '{remote}/{branch}' into the sync repository: {}\n{state}",
            details.trim()
        ))
    }

    pub fn has_unfinished_merge(&self) -> bool {
        self.git_succeeds(&["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
    }

    pub fn reset_soft(&self, commit: &str) -> Result<()> {
        self.run_git_ok(&["reset", "--soft", commit])
    }
}

fn show_git_progress(stderr: impl Read) -> Vec<String> {
    let mut bar = None;
    let mut messages = Vec::new();
    let mut line = Vec::new();

    for byte in BufReader::new(stderr).bytes() {
        let Ok(byte) = byte else {
            break;
        };
        let ends_line = byte == b'\r' || byte == b'\n';
        if !ends_line {
            line.push(byte);
            continue;
        }
        show_git_progress_line(&String::from_utf8_lossy(&line), &mut bar, &mut messages);
        line.clear();
    }
    show_git_progress_line(&String::from_utf8_lossy(&line), &mut bar, &mut messages);

    messages
}

fn show_git_progress_line(
    line: &str,
    bar: &mut Option<indicatif::ProgressBar>,
    messages: &mut Vec<String>,
) {
    let line = line.trim_end();
    if line.is_empty() {
        return;
    }
    match parse_git_progress(line) {
        Some((phase, done, total)) => {
            let bar = bar.get_or_insert_with(|| crate::progress::bar(0, phase.to_string()));
            bar.set_length(total);
            bar.set_position(done);
            bar.set_message(phase.to_string());
        }
        None => messages.push(line.to_string()),
    }
}

fn parse_git_progress(line: &str) -> Option<(&str, u64, u64)> {
    let line = line.strip_prefix("remote: ").unwrap_or(line);
    let (phase, rest) = line.split_once(": ")?;
    let (_, counted) = rest.split_once('(')?;
    let (counts, _) = counted.split_once(')')?;
    let (done, total) = counts.split_once('/')?;
    let done = done.trim().parse().ok()?;
    let total = total.trim().parse().ok()?;
    Some((phase, done, total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_is_repo() {
        let temp = TempDir::new().unwrap();
        assert!(!is_repo(temp.path()));

        std::fs::create_dir(temp.path().join(".git")).unwrap();
        assert!(is_repo(temp.path()));
    }

    #[test]
    fn test_open_non_repo_fails() {
        let temp = TempDir::new().unwrap();
        assert!(GitRepo::open(temp.path()).is_err());
    }

    #[test]
    fn test_git_init_and_open() {
        let temp = TempDir::new().unwrap();
        let _repo = GitRepo::init(temp.path()).unwrap();

        assert!(temp.path().join(".git").exists());

        let _reopened = GitRepo::open(temp.path()).unwrap();
    }

    #[test]
    fn test_git_stage_commit() {
        let temp = TempDir::new().unwrap();
        let repo = GitRepo::init(temp.path()).unwrap();

        assert!(!repo.has_changes().unwrap());

        std::fs::write(temp.path().join("test.txt"), "hello").unwrap();
        assert!(repo.has_changes().unwrap());

        repo.stage_all().unwrap();
        repo.commit("Initial commit").unwrap();
        assert!(!repo.has_changes().unwrap());

        let hash = repo.current_commit_hash().unwrap();
        assert!(!hash.is_empty());
        assert_eq!(hash.len(), 40);
    }

    #[test]
    fn test_git_branch() {
        let temp = TempDir::new().unwrap();
        let repo = GitRepo::init(temp.path()).unwrap();

        std::fs::write(temp.path().join("test.txt"), "hello").unwrap();
        repo.stage_all().unwrap();
        repo.commit("Initial commit").unwrap();

        let branch = repo.current_branch().unwrap();
        assert!(!branch.is_empty());
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn commit_file(machine: &GitRepo, dir: &Path, name: &str, contents: &str) {
        std::fs::write(dir.join(name), contents).unwrap();
        machine.stage_all().unwrap();
        machine.commit(&format!("add {name}")).unwrap();
    }

    fn use_git_for_windows_line_endings(dir: &Path) {
        git_in(dir, &["config", "core.autocrlf", "true"]);
    }

    fn stop_at_conflicts(_file: &ConflictedFile) -> Result<ConflictChoice> {
        Ok(ConflictChoice::AbortMerge)
    }

    fn two_diverged_machines(shared_file: Option<&str>) -> (TempDir, GitRepo, PathBuf, String) {
        let root = TempDir::new().unwrap();
        git_in(root.path(), &["init", "--bare", "--quiet", "origin"]);

        let first = root.path().join("first");
        git_in(root.path(), &["clone", "--quiet", "origin", "first"]);
        let machine_first = GitRepo::open(&first).unwrap();
        git_in(&first, &["config", "user.name", "First"]);
        git_in(&first, &["config", "user.email", "first@local"]);
        use_git_for_windows_line_endings(&first);
        crate::git::attributes::ensure_sync_attributes(&first).unwrap();
        commit_file(&machine_first, &first, "shared-start.txt", "start\n");
        let branch = machine_first.current_branch().unwrap();
        machine_first.push("origin", &branch).unwrap();

        let second = root.path().join("second");
        git_in(root.path(), &["clone", "--quiet", "origin", "second"]);
        let machine_second = GitRepo::open(&second).unwrap();
        git_in(&second, &["config", "user.name", "Second"]);
        git_in(&second, &["config", "user.email", "second@local"]);
        use_git_for_windows_line_endings(&second);
        let second_file = shared_file.unwrap_or("only-second.txt");
        commit_file(&machine_second, &second, second_file, "from the second\r\n");
        machine_second.push("origin", &branch).unwrap();

        let first_file = shared_file.unwrap_or("only-first.txt");
        commit_file(&machine_first, &first, first_file, "from the first\n");

        (root, machine_first, first, branch)
    }

    #[test]
    fn pull_reconciles_a_repository_that_both_machines_moved() {
        let (_root, machine, workdir, branch) = two_diverged_machines(None);

        machine.pull("origin", &branch, &stop_at_conflicts).unwrap();

        let only_second = std::fs::read_to_string(workdir.join("only-second.txt")).unwrap();
        let only_first = std::fs::read_to_string(workdir.join("only-first.txt")).unwrap();
        assert_eq!(
            only_second, "from the second\n",
            "the other machine's commit is merged in, with LF line endings"
        );
        assert_eq!(
            only_first, "from the first\n",
            "this machine's own commit survives"
        );
        assert!(!machine.has_changes().unwrap(), "the merge is committed");
    }

    #[test]
    fn a_conflicting_pull_fails_and_leaves_the_repository_as_it_was() {
        let (_root, machine, workdir, branch) = two_diverged_machines(Some("both-touched.txt"));
        let before = machine.current_commit_hash().unwrap();

        let error = machine
            .pull("origin", &branch, &stop_at_conflicts)
            .expect_err("a conflict nobody settled stops the pull")
            .to_string();

        assert!(error.contains("both-touched.txt"), "unexpected: {error}");
        assert_eq!(
            machine.current_commit_hash().unwrap(),
            before,
            "a failed pull moves nothing"
        );
        assert!(
            !machine.has_changes().unwrap(),
            "no conflict markers are left in the working tree"
        );
        assert_eq!(
            std::fs::read_to_string(workdir.join("both-touched.txt")).unwrap(),
            "from the first\n"
        );
    }

    #[test]
    fn a_conflict_settled_per_file_completes_the_merge_with_the_chosen_version() {
        let (_root, machine, workdir, branch) = two_diverged_machines(Some("both-touched.txt"));
        let before = machine.current_commit_hash().unwrap();
        let offered = std::cell::RefCell::new(Vec::new());
        let take_the_remote = |file: &ConflictedFile| {
            offered.borrow_mut().push(format!(
                "{} base={:?} local={:?} remote={:?}",
                file.path,
                file.base.as_deref().map(String::from_utf8_lossy),
                file.local.as_deref().map(String::from_utf8_lossy),
                file.remote.as_deref().map(String::from_utf8_lossy),
            ));
            Ok(ConflictChoice::WriteMerged(file.remote.clone().unwrap()))
        };

        machine.pull("origin", &branch, &take_the_remote).unwrap();

        assert_eq!(
            offered.into_inner(),
            vec![
                "both-touched.txt base=None local=Some(\"from the first\\n\") \
                 remote=Some(\"from the second\\n\")"
                    .to_string()
            ]
        );
        assert_eq!(
            std::fs::read_to_string(workdir.join("both-touched.txt")).unwrap(),
            "from the second\n"
        );
        assert!(!machine.has_changes().unwrap(), "the merge is committed");
        let merge_parents = machine.run_git(&["rev-parse", "HEAD^1", "HEAD^2"]).unwrap();
        assert!(
            merge_parents.starts_with(&before),
            "a merge commit on top of this machine's history: {merge_parents}"
        );
    }

    #[test]
    fn a_file_deleted_on_one_machine_and_changed_on_the_other_can_be_deleted() {
        let (root, machine, workdir, branch) = two_diverged_machines(None);
        let second = root.path().join("second");
        let machine_second = GitRepo::open(&second).unwrap();
        git_in(&second, &["rm", "--quiet", "shared-start.txt"]);
        machine_second.commit("remove shared-start.txt").unwrap();
        machine_second.push("origin", &branch).unwrap();
        commit_file(&machine, &workdir, "shared-start.txt", "changed here\n");
        let offered = std::cell::RefCell::new(Vec::new());
        let take_the_remote = |file: &ConflictedFile| {
            offered.borrow_mut().push((
                file.path.clone(),
                file.base.is_some(),
                file.local.is_some(),
                file.remote.is_some(),
            ));
            Ok(ConflictChoice::TakeRemote)
        };

        machine.pull("origin", &branch, &take_the_remote).unwrap();

        assert_eq!(
            offered.into_inner(),
            vec![("shared-start.txt".to_string(), true, true, false)]
        );
        assert!(!workdir.join("shared-start.txt").exists());
        assert!(workdir.join("only-second.txt").is_file());
        assert!(!machine.has_changes().unwrap(), "the merge is committed");
    }

    #[test]
    fn a_merge_an_interrupted_pull_left_blocks_a_push_and_is_redone_by_the_next_pull() {
        let (_root, machine, workdir, branch) = two_diverged_machines(Some("both-touched.txt"));
        git_in(&workdir, &["fetch", "--quiet", "origin", &branch]);
        let interrupted = machine.git_output(&["merge", "FETCH_HEAD"]).unwrap();
        assert!(
            !interrupted.status.success(),
            "the merge stops at the conflict"
        );

        let push_error = machine
            .stage_all()
            .expect_err("conflict markers must not be committed")
            .to_string();
        assert!(push_error.contains("pull"), "unexpected: {push_error}");

        let keep_local = |_file: &ConflictedFile| Ok(ConflictChoice::KeepLocal);
        machine.pull("origin", &branch, &keep_local).unwrap();

        assert_eq!(
            std::fs::read_to_string(workdir.join("both-touched.txt")).unwrap(),
            "from the first\n"
        );
        assert!(!machine.has_unfinished_merge());
        assert!(!machine.has_changes().unwrap(), "the merge is committed");
    }

    #[test]
    fn a_log_both_machines_wrote_to_is_merged_rather_than_refused() {
        let (_root, machine, workdir, branch) = two_diverged_machines(Some("history.jsonl"));

        machine.pull("origin", &branch, &stop_at_conflicts).unwrap();

        let merged = std::fs::read_to_string(workdir.join("history.jsonl")).unwrap();
        assert!(merged.contains("from the first"), "kept: {merged}");
        assert!(merged.contains("from the second"), "kept: {merged}");
        assert!(!merged.contains("<<<<"), "no conflict markers: {merged}");
        let has_carriage_return = merged.contains('\r');
        assert!(!has_carriage_return, "LF line endings only: {merged:?}");
    }

    #[test]
    fn the_first_pull_of_a_repository_with_no_commits_checks_the_branch_out() {
        let (root, _machine, _first, branch) = two_diverged_machines(None);

        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        use_git_for_windows_line_endings(&fresh);
        machine
            .add_remote("origin", root.path().join("origin").to_str().unwrap())
            .unwrap();

        machine.pull("origin", &branch, &stop_at_conflicts).unwrap();

        let shared_start = std::fs::read_to_string(fresh.join("shared-start.txt")).unwrap();
        assert_eq!(
            shared_start, "start\n",
            "the remote's history is checked out with LF line endings"
        );
    }

    #[test]
    fn a_first_pull_is_not_blocked_by_the_attributes_init_wrote() {
        let (root, _machine, _first, branch) = two_diverged_machines(None);

        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        crate::git::attributes::ensure_sync_attributes(&fresh).unwrap();
        machine
            .add_remote("origin", root.path().join("origin").to_str().unwrap())
            .unwrap();

        machine.pull("origin", &branch, &stop_at_conflicts).unwrap();

        assert!(fresh.join("shared-start.txt").is_file());
        assert!(!machine.has_changes().unwrap());
    }

    #[test]
    fn a_new_repository_takes_the_branch_name_of_the_remote_it_syncs_with() {
        let root = TempDir::new().unwrap();
        let remote_branch = "sync-trunk";
        git_in(
            root.path(),
            &["init", "--bare", "--quiet", "-b", remote_branch, "origin"],
        );
        let seed = root.path().join("seed");
        git_in(root.path(), &["clone", "--quiet", "origin", "seed"]);
        git_in(&seed, &["config", "user.name", "Seed"]);
        git_in(&seed, &["config", "user.email", "seed@local"]);
        commit_file(
            &GitRepo::open(&seed).unwrap(),
            &seed,
            "from-remote.txt",
            "x\n",
        );
        git_in(&seed, &["push", "--quiet", "origin", remote_branch]);

        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        machine
            .add_remote("origin", root.path().join("origin").to_str().unwrap())
            .unwrap();
        let branch = machine.current_branch().unwrap();
        machine.pull("origin", &branch, &stop_at_conflicts).unwrap();

        assert_eq!(branch, remote_branch);
        assert!(fresh.join("from-remote.txt").is_file());
    }

    #[test]
    fn a_pull_from_a_remote_nobody_pushed_to_yet_is_a_no_op() {
        let root = TempDir::new().unwrap();
        git_in(root.path(), &["init", "--bare", "--quiet", "origin"]);
        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        crate::git::attributes::ensure_sync_attributes(&fresh).unwrap();
        machine
            .add_remote("origin", root.path().join("origin").to_str().unwrap())
            .unwrap();

        machine.pull("origin", "main", &stop_at_conflicts).unwrap();

        assert!(
            fresh.join(".gitattributes").is_file(),
            "nothing was touched"
        );
    }

    #[test]
    fn a_pull_from_an_unreachable_remote_is_an_error() {
        let root = TempDir::new().unwrap();
        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        machine
            .add_remote("origin", root.path().join("missing").to_str().unwrap())
            .unwrap();

        assert!(machine.pull("origin", "main", &stop_at_conflicts).is_err());
    }

    #[test]
    fn a_push_to_an_unreachable_remote_is_an_error() {
        let root = TempDir::new().unwrap();
        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        commit_file(&machine, &fresh, "a.txt", "a\n");
        machine
            .add_remote("origin", root.path().join("missing").to_str().unwrap())
            .unwrap();
        let branch = machine.current_branch().unwrap();

        let error = machine.push("origin", &branch).unwrap_err();

        assert!(format!("{error:#}").contains("Failed to push to remote 'origin'"));
    }

    #[test]
    fn a_push_to_a_reachable_remote_updates_its_branch() {
        let root = TempDir::new().unwrap();
        let remote = root.path().join("remote.git");
        git_in(
            root.path(),
            &["init", "--quiet", "--bare", remote.to_str().unwrap()],
        );
        let fresh = root.path().join("fresh");
        let machine = GitRepo::init(&fresh).unwrap();
        commit_file(&machine, &fresh, "a.txt", "a\n");
        machine
            .add_remote("origin", remote.to_str().unwrap())
            .unwrap();
        let branch = machine.current_branch().unwrap();

        machine.push("origin", &branch).unwrap();

        let local_head = machine.current_commit_hash().unwrap();
        let remote_rev_parse = Command::new("git")
            .args(["rev-parse", &branch])
            .current_dir(&remote)
            .output()
            .unwrap();
        let remote_head = String::from_utf8_lossy(&remote_rev_parse.stdout);
        assert_eq!(remote_head.trim(), local_head);
    }

    const SNAPSHOT_FILES: usize = 20;

    fn partial_clone_machines() -> (TempDir, GitRepo, PathBuf, GitRepo, PathBuf, String) {
        let root = TempDir::new().unwrap();
        let origin = root.path().join("origin.git");
        git_in(
            root.path(),
            &["init", "--quiet", "--bare", origin.to_str().unwrap()],
        );
        git_in(&origin, &["config", "uploadpack.allowFilter", "true"]);
        git_in(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );

        let seed = root.path().join("seed");
        let seeding = GitRepo::init(&seed).unwrap();
        for index in 0..SNAPSHOT_FILES {
            std::fs::write(
                seed.join(format!("session-{index}.jsonl")),
                format!("{index}\n"),
            )
            .unwrap();
        }
        seeding.stage_all().unwrap();
        seeding.commit("seed").unwrap();
        seeding
            .add_remote("origin", origin.to_str().unwrap())
            .unwrap();
        let branch = seeding.current_branch().unwrap();
        seeding.push("origin", &branch).unwrap();

        let url = format!("file://{}", origin.display());
        let [(first, first_dir), (second, second_dir)] = ["first", "second"].map(|name| {
            let workdir = root.path().join(name);
            let machine = GitRepo::clone(&url, &workdir).unwrap();
            git_in(&workdir, &["config", "user.name", name]);
            git_in(&workdir, &["config", "user.email", "machine@local"]);
            git_in(&workdir, &["config", "gc.auto", "0"]);
            (machine, workdir)
        });
        (root, first, first_dir, second, second_dir, branch)
    }

    fn sync_round(
        round: usize,
        (first, first_dir): (&GitRepo, &Path),
        (second, second_dir): (&GitRepo, &Path),
        branch: &str,
        push_first: &dyn Fn(),
    ) {
        commit_file(first, first_dir, &format!("first-{round}.jsonl"), "first\n");
        push_first();
        second.pull("origin", branch, &stop_at_conflicts).unwrap();
        commit_file(
            second,
            second_dir,
            &format!("second-{round}.jsonl"),
            "second\n",
        );
        second.push("origin", branch).unwrap();
        first.pull("origin", branch, &stop_at_conflicts).unwrap();
    }

    fn count_duplicated_objects(dir: &Path) -> usize {
        let pack_directory = dir.join(".git/objects/pack");
        let mut packed_objects = 0;
        for entry in std::fs::read_dir(pack_directory).unwrap() {
            let path = entry.unwrap().path();
            let is_index = path.extension() == Some("idx".as_ref());
            if !is_index {
                continue;
            }
            let index = std::fs::File::open(&path).unwrap();
            let listing = Command::new("git")
                .args(["show-index"])
                .current_dir(dir)
                .stdin(index)
                .output()
                .unwrap();
            packed_objects += String::from_utf8_lossy(&listing.stdout).lines().count();
        }
        let distinct = Command::new("git")
            .args([
                "cat-file",
                "--batch-all-objects",
                "--batch-check",
                "--unordered",
            ])
            .current_dir(dir)
            .output()
            .unwrap();
        let distinct_objects = String::from_utf8_lossy(&distinct.stdout).lines().count();
        packed_objects.saturating_sub(distinct_objects)
    }

    #[test]
    fn a_partial_clone_does_not_store_a_snapshot_copy_on_every_pull() {
        let (_root, first, first_dir, second, second_dir, branch) = partial_clone_machines();

        for round in 0..3 {
            sync_round(
                round,
                (&first, &first_dir),
                (&second, &second_dir),
                &branch,
                &|| first.push("origin", &branch).unwrap(),
            );
        }

        let duplicated = count_duplicated_objects(&first_dir);
        assert!(
            duplicated < SNAPSHOT_FILES,
            "{duplicated} objects are stored twice; pulls copied whole snapshots"
        );
    }

    fn store_snapshot_copy_like_older_pulls(dir: &Path) {
        git_in(
            dir,
            &[
                "pack-objects",
                "--revs",
                "--all",
                "--missing=allow-promisor",
                "-q",
                ".git/objects/pack/pack",
            ],
        );
    }

    #[test]
    fn a_push_compacts_a_partial_clone_that_older_pulls_filled_with_copies() {
        let (_root, first, first_dir, second, second_dir, branch) = partial_clone_machines();
        for round in 0..4 {
            sync_round(
                round,
                (&first, &first_dir),
                (&second, &second_dir),
                &branch,
                &|| git_in(&first_dir, &["push", "--quiet", "origin", &branch]),
            );
            store_snapshot_copy_like_older_pulls(&first_dir);
        }
        let duplicated_before = count_duplicated_objects(&first_dir);
        assert!(
            duplicated_before >= 2 * SNAPSHOT_FILES,
            "setup made {duplicated_before}"
        );

        commit_file(&first, &first_dir, "after.jsonl", "after\n");
        first.push("origin", &branch).unwrap();

        assert_eq!(count_duplicated_objects(&first_dir), 0);
    }

    #[test]
    fn a_pull_git_refuses_to_start_says_the_repository_was_left_alone() {
        let (_root, machine, workdir, branch) = two_diverged_machines(None);

        std::fs::write(workdir.join("only-second.txt"), "half a push\n").unwrap();

        let error = machine
            .pull("origin", &branch, &stop_at_conflicts)
            .expect_err("a dirty sync repository cannot be merged into")
            .to_string();

        assert!(
            error.contains("Nothing was merged; the sync repository is as it was."),
            "unexpected: {error}"
        );
        assert_eq!(
            std::fs::read_to_string(workdir.join("only-second.txt")).unwrap(),
            "half a push\n",
            "the uncommitted work is untouched"
        );
    }

    #[test]
    fn test_git_remote() {
        let temp = TempDir::new().unwrap();
        let repo = GitRepo::init(temp.path()).unwrap();

        assert!(!repo.has_remote("origin"));

        let missing_remote = temp.path().join("missing-remote.git");
        repo.add_remote("origin", missing_remote.to_str().unwrap())
            .unwrap();
        assert!(repo.has_remote("origin"));
        assert!(!repo.has_remote("upstream"));
    }
}
