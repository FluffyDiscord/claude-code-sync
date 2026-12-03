mod common;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

use claude_code_sync::filter::FilterConfig;
use claude_code_sync::git::GitRepo;
use claude_code_sync::live_file;
use claude_code_sync::purge::{self, PurgePlan, DEFAULT_RETENTION_DAYS};
use claude_code_sync::sync::{sync_bidirectional, MultiRepoState};
use claude_code_sync::VerbosityLevel;
use common::EnvRestore;
use serial_test::serial;
use tempfile::TempDir;
use time::format_description::well_known::Rfc3339;

const PROJECT: &str = "-home-user-app";

struct Machines {
    claude: TempDir,
    repo: TempDir,
}

impl Machines {
    fn new() -> Machines {
        let repo = TempDir::new().unwrap();
        GitRepo::init(repo.path()).unwrap();
        Machines {
            claude: TempDir::new().unwrap(),
            repo,
        }
    }

    fn local(&self) -> &Path {
        self.claude.path()
    }

    fn stored(&self) -> PathBuf {
        self.repo.path().join("projects")
    }

    fn commit(&self) {
        let repo = GitRepo::open(self.repo.path()).unwrap();
        repo.stage_all().unwrap();
        repo.commit("push").unwrap();
    }

    fn pushed(&self, session: &str, age_days: i64) -> (PathBuf, PathBuf) {
        let local = transcript(self.local(), PROJECT, session, age_days);
        let stored = self.stored().join(PROJECT).join(format!("{session}.jsonl"));
        fs::create_dir_all(stored.parent().unwrap()).unwrap();
        fs::copy(&local, &stored).unwrap();
        self.commit();
        (local, stored)
    }

    fn plan(&self, days: u32) -> PurgePlan {
        purge::plan(self.local(), &self.stored(), days).unwrap()
    }

    fn purge(&self, days: u32) -> usize {
        let plan = self.plan(days);
        let planned_bytes = plan.total_bytes();
        let report = purge::apply(&plan).unwrap();
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(
            report.bytes, planned_bytes,
            "what was freed is what the plan said it would free"
        );
        report.sessions
    }
}

fn entry(session: &str, uuid: &str, age_days: i64) -> String {
    let last_message = time::OffsetDateTime::now_utc() - time::Duration::days(age_days);
    format!(
        "{{\"type\":\"user\",\"uuid\":\"{uuid}\",\"sessionId\":\"{session}\",\
         \"cwd\":\"/home/user/app\",\"timestamp\":\"{}\"}}\n",
        last_message.format(&Rfc3339).unwrap()
    )
}

fn transcript(projects_dir: &Path, project: &str, session: &str, age_days: i64) -> PathBuf {
    write_transcript(
        projects_dir,
        project,
        session,
        &entry(session, "u1", age_days),
    )
}

fn write_transcript(projects_dir: &Path, project: &str, session: &str, body: &str) -> PathBuf {
    let dir = projects_dir.join(project);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{session}.jsonl"));
    fs::write(&path, body).unwrap();
    path
}

#[test]
fn an_aged_out_transcript_goes_from_both_sides_at_once() {
    let machines = Machines::new();
    let (local, stored) = machines.pushed("old-session", 400);

    let purged = machines.purge(DEFAULT_RETENTION_DAYS);

    assert_eq!(purged, 1, "one session, both copies");
    assert!(!local.exists());
    assert!(!stored.exists());
}

#[test]
fn a_transcript_inside_the_window_is_untouched() {
    let machines = Machines::new();
    let (recent, _) = machines.pushed("recent", 179);

    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    purge::apply(&plan).unwrap();

    assert!(plan.is_empty());
    assert!(recent.is_file());
}

#[test]
fn age_comes_from_the_last_message_not_the_files_mtime() {
    let machines = Machines::new();
    let (pulled, _) = machines.pushed("pulled-today", 400);
    let mtime = fs::metadata(&pulled).unwrap().modified().unwrap();
    assert!(
        mtime.elapsed().unwrap().as_secs() < 60,
        "the file itself is brand new"
    );

    let purged = machines.purge(DEFAULT_RETENTION_DAYS);

    assert_eq!(purged, 1);
    assert!(!pulled.exists());
}

#[test]
fn a_transcript_with_no_timestamp_is_never_purged() {
    let machines = Machines::new();
    let undated = write_transcript(
        machines.local(),
        PROJECT,
        "undated",
        "{\"type\":\"user\",\"uuid\":\"u1\",\"sessionId\":\"undated\"}\n",
    );

    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    purge::apply(&plan).unwrap();

    assert_eq!(plan.undated, 1);
    assert!(plan.is_empty());
    assert!(undated.is_file(), "an unknown age is not an old age");
}

#[test]
fn everything_claude_code_keeps_beside_a_transcript_goes_with_it() {
    let machines = Machines::new();
    let old = transcript(machines.local(), PROJECT, "old-session", 400);
    let project = old.parent().unwrap().to_path_buf();
    fs::create_dir_all(project.join("old-session/subagents")).unwrap();
    fs::write(project.join("old-session/subagents/sub.jsonl"), "{}\n").unwrap();
    fs::create_dir_all(project.join("old-session/tool-results")).unwrap();
    fs::write(project.join("old-session/tool-results/out.txt"), "output").unwrap();
    fs::write(project.join("old-session.orphaned-123-a.jsonl"), "{}\n").unwrap();
    fs::write(project.join("old-session.jsonl.superseded-123"), "{}\n").unwrap();
    let stored_project = machines.stored().join(PROJECT);
    fs::create_dir_all(stored_project.join("old-session/subagents")).unwrap();
    fs::create_dir_all(stored_project.join("old-session/tool-results")).unwrap();
    for pushed in [
        "old-session.jsonl",
        "old-session/subagents/sub.jsonl",
        "old-session/tool-results/out.txt",
        "old-session.orphaned-123-a.jsonl",
        "old-session.jsonl.superseded-123",
    ] {
        fs::copy(project.join(pushed), stored_project.join(pushed)).unwrap();
    }
    machines.commit();
    let keep = transcript(machines.local(), PROJECT, "recent", 10);

    machines.purge(DEFAULT_RETENTION_DAYS);

    assert!(!old.exists());
    assert!(!project.join("old-session").exists());
    assert!(!project.join("old-session.orphaned-123-a.jsonl").exists());
    assert!(!project.join("old-session.jsonl.superseded-123").exists());
    assert!(keep.is_file());
}

#[test]
fn a_subagent_transcript_never_ages_out_on_its_own() {
    let machines = Machines::new();
    let parent = transcript(machines.local(), PROJECT, "parent", 10);
    let session_dir = parent.parent().unwrap().join("parent");
    fs::create_dir_all(session_dir.join("subagents")).unwrap();
    let subagent = session_dir.join("subagents/agent.jsonl");
    fs::write(&subagent, entry("agent", "u9", 400)).unwrap();

    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    purge::apply(&plan).unwrap();

    assert!(
        plan.is_empty(),
        "the parent session is well inside the window"
    );
    assert!(parent.is_file());
    assert!(
        subagent.is_file(),
        "a subagent belongs to its session, not to its own age"
    );
}

#[test]
fn a_session_used_recently_elsewhere_is_not_old_here() {
    for (local_age, repo_age) in [(400, 3), (3, 400)] {
        let machines = Machines::new();
        let local = transcript(machines.local(), PROJECT, "shared", local_age);
        let remote = transcript(&machines.stored(), PROJECT, "shared", repo_age);
        machines.commit();

        let plan = machines.plan(DEFAULT_RETENTION_DAYS);
        purge::apply(&plan).unwrap();

        assert!(plan.is_empty(), "local {local_age}d, repo {repo_age}d");
        assert!(local.is_file(), "local {local_age}d, repo {repo_age}d");
        assert!(remote.is_file(), "local {local_age}d, repo {repo_age}d");
    }
}

#[test]
fn an_unreadable_copy_keeps_the_whole_session() {
    let machines = Machines::new();
    let old = transcript(machines.local(), PROJECT, "corrupted", 400);
    let corrupted = write_transcript(&machines.stored(), PROJECT, "corrupted", "{\"type\"\n");
    machines.commit();

    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    purge::apply(&plan).unwrap();

    assert_eq!(plan.unreadable, 1);
    assert!(plan.is_empty());
    assert!(old.is_file(), "a copy that cannot be read dates nothing");
    assert!(corrupted.is_file());
}

#[test]
fn a_sessions_companion_files_go_with_it() {
    let machines = Machines::new();
    let (old, stored) = machines.pushed("old-session", 400);
    let stopoffset = old.parent().unwrap().join("old-session.jsonl.stopoffset");
    fs::write(&stopoffset, "42").unwrap();
    fs::write(
        stored
            .parent()
            .unwrap()
            .join("old-session.jsonl.stopoffset"),
        "42",
    )
    .unwrap();
    machines.commit();

    machines.purge(DEFAULT_RETENTION_DAYS);

    assert!(!old.exists());
    assert!(!stopoffset.exists());
}

#[test]
fn a_file_beside_a_transcript_that_no_commit_holds_keeps_the_whole_session() {
    for committed_copy in [None, Some("41")] {
        let machines = Machines::new();
        let (old, stored) = machines.pushed("old-session", 400);
        let session_dir = old.parent().unwrap().join("old-session");
        fs::create_dir_all(session_dir.join("tool-results")).unwrap();
        let attachment = session_dir.join("tool-results/out.txt");
        fs::write(&attachment, "42").unwrap();
        if let Some(committed) = committed_copy {
            let stored_attachment = stored
                .parent()
                .unwrap()
                .join("old-session/tool-results/out.txt");
            fs::create_dir_all(stored_attachment.parent().unwrap()).unwrap();
            fs::write(&stored_attachment, committed).unwrap();
            machines.commit();
        }

        let plan = machines.plan(DEFAULT_RETENTION_DAYS);
        purge::apply(&plan).unwrap();

        assert!(plan.is_empty(), "committed copy {committed_copy:?}");
        assert_eq!(plan.unsynced, 1, "committed copy {committed_copy:?}");
        assert!(old.is_file(), "committed copy {committed_copy:?}");
        assert!(attachment.is_file(), "committed copy {committed_copy:?}");
    }
}

#[test]
fn a_session_resumed_between_the_check_and_the_purge_is_kept() {
    let machines = Machines::new();
    let (resumed, resumed_stored) = machines.pushed("resumed", 400);
    let (untouched, _) = machines.pushed("untouched", 400);
    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    assert_eq!(plan.targets.len(), 2);

    let mut transcript = fs::OpenOptions::new().append(true).open(&resumed).unwrap();
    transcript
        .write_all(entry("resumed", "u2", 0).as_bytes())
        .unwrap();
    drop(transcript);
    let report = purge::apply(&plan).unwrap();

    assert_eq!(report.changed, vec!["resumed".to_string()]);
    assert_eq!(report.sessions, 1);
    assert!(fs::read_to_string(&resumed).unwrap().contains("\"u2\""));
    assert!(resumed_stored.is_file());
    assert!(!untouched.exists());
}

#[test]
fn a_line_written_right_before_a_transcript_is_deleted_keeps_it() {
    let machines = Machines::new();
    let (resumed, stored) = machines.pushed("resumed", 400);
    let tool_result = resumed
        .parent()
        .unwrap()
        .join("resumed/tool-results/out.txt");
    let stored_tool_result = stored
        .parent()
        .unwrap()
        .join("resumed/tool-results/out.txt");
    for sidecar in [&tool_result, &stored_tool_result] {
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        fs::write(sidecar, "output").unwrap();
    }
    machines.commit();
    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    assert_eq!(plan.targets.len(), 1);

    let report = purge::apply_with(&plan, |about_to_go| {
        if about_to_go == resumed {
            let mut transcript = fs::OpenOptions::new().append(true).open(&resumed).unwrap();
            transcript
                .write_all(entry("resumed", "u2", 0).as_bytes())
                .unwrap();
        }
    })
    .unwrap();

    assert_eq!(report.changed, vec!["resumed".to_string()]);
    assert_eq!(report.sessions, 0);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    assert!(fs::read_to_string(&resumed).unwrap().contains("\"u2\""));
    for kept in [&tool_result, &stored_tool_result, &stored] {
        assert!(
            kept.is_file(),
            "{} went with a kept session",
            kept.display()
        );
    }
    let files_left: Vec<PathBuf> = [machines.local().to_path_buf(), machines.stored()]
        .iter()
        .flat_map(walkdir::WalkDir::new)
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(files_left.len(), 4, "{files_left:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_line_written_through_a_handle_opened_before_the_purge_keeps_the_session() {
    let machines = Machines::new();
    let (resumed, stored) = machines.pushed("resumed", 400);
    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    assert_eq!(plan.targets.len(), 1);
    let opened_before_the_purge = fs::OpenOptions::new().append(true).open(&resumed).unwrap();
    let mut session = std::process::Command::new("cat")
        .stdin(std::process::Stdio::piped())
        .stdout(opened_before_the_purge)
        .spawn()
        .unwrap();

    let report = purge::apply(&plan).unwrap();
    let mut session_input = session.stdin.take().unwrap();
    session_input
        .write_all(entry("resumed", "u2", 0).as_bytes())
        .unwrap();
    drop(session_input);
    session.wait().unwrap();

    assert_eq!(report.changed, vec!["resumed".to_string()]);
    assert!(report.failures.is_empty(), "{:?}", report.failures);
    let kept = fs::read_to_string(&resumed).unwrap();
    assert!(kept.contains("\"u1\"") && kept.contains("\"u2\""), "{kept}");
    assert!(stored.is_file());
}

#[test]
fn a_purge_killed_midway_leaves_every_file_at_its_own_name_or_gone() {
    for killed_at_step in 1..=4 {
        let machines = Machines::new();
        let (old, stored) = machines.pushed("old-session", 400);
        for transcript in [&old, &stored] {
            let tool_result = transcript
                .parent()
                .unwrap()
                .join("old-session/tool-results/out.txt");
            fs::create_dir_all(tool_result.parent().unwrap()).unwrap();
            fs::write(tool_result, "output").unwrap();
        }
        machines.commit();
        let plan = machines.plan(DEFAULT_RETENTION_DAYS);
        assert_eq!(plan.targets.len(), 1);
        let planned: HashSet<PathBuf> = plan.targets[0]
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect();

        let mut steps = 0;
        let killed = std::panic::catch_unwind(AssertUnwindSafe(|| {
            purge::apply_with(&plan, |_| {
                steps += 1;
                if steps == killed_at_step {
                    panic!("killed before step {killed_at_step}");
                }
            })
        }));
        assert!(killed.is_err(), "the purge ran past step {killed_at_step}");
        live_file::put_back_files_set_aside(machines.local(), usize::MAX);

        let stranded: Vec<PathBuf> = [machines.local().to_path_buf(), machines.stored()]
            .iter()
            .flat_map(walkdir::WalkDir::new)
            .map(|entry| entry.unwrap().into_path())
            .filter(|path| path.is_file() && !planned.contains(path))
            .collect();
        assert!(
            stranded.is_empty(),
            "killed before step {killed_at_step}, stranded: {stranded:?}"
        );
    }
}

#[test]
fn a_file_written_into_a_session_after_the_check_keeps_the_session() {
    let machines = Machines::new();
    let (old, stored) = machines.pushed("old-session", 400);
    let session_dir = old.parent().unwrap().join("old-session");
    let stored_session_dir = stored.parent().unwrap().join("old-session");
    for dir in [&session_dir, &stored_session_dir] {
        fs::create_dir_all(dir.join("tool-results")).unwrap();
        fs::write(dir.join("tool-results/out.txt"), "output").unwrap();
    }
    machines.commit();
    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    assert_eq!(plan.targets.len(), 1);

    let unchecked = session_dir.join("subagents/agent-new.jsonl");
    fs::create_dir_all(unchecked.parent().unwrap()).unwrap();
    fs::write(&unchecked, entry("agent-new", "u3", 0)).unwrap();
    let report = purge::apply(&plan).unwrap();

    assert_eq!(report.changed, vec!["old-session".to_string()]);
    assert_eq!(report.sessions, 0);
    assert!(unchecked.is_file(), "no commit was ever checked for it");
    assert!(session_dir.join("tool-results/out.txt").is_file());
    assert!(old.is_file());
    assert!(stored.is_file());
}

fn git(directory: &Path, arguments: &[&str]) {
    let status = std::process::Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .status()
        .unwrap();
    assert!(status.success(), "git {arguments:?}");
}

#[test]
fn a_partial_clone_reads_the_committed_copies_it_never_downloaded() {
    let machines = Machines::new();
    let (local, stored) = machines.pushed("old-session", 400);
    let attachment = local.parent().unwrap().join("old-session/out.txt");
    fs::create_dir_all(attachment.parent().unwrap()).unwrap();
    fs::write(&attachment, "output").unwrap();
    fs::create_dir_all(stored.parent().unwrap().join("old-session")).unwrap();
    fs::write(
        stored.parent().unwrap().join("old-session/out.txt"),
        "output",
    )
    .unwrap();
    transcript(&machines.stored(), "-home-user-other", "elsewhere", 3);
    machines.commit();
    git(
        machines.repo.path(),
        &["config", "uploadpack.allowFilter", "true"],
    );
    let clone_root = TempDir::new().unwrap();
    let origin_url = format!("file://{}", machines.repo.path().display());
    git(
        clone_root.path(),
        &[
            "clone",
            "-q",
            "--filter=blob:none",
            "--sparse",
            &origin_url,
            "clone",
        ],
    );
    let clone = clone_root.path().join("clone");
    git(
        &clone,
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "projects/-home-user-other",
        ],
    );
    assert!(!clone.join("projects").join(PROJECT).exists());

    let plan = purge::plan(
        machines.local(),
        &clone.join("projects"),
        DEFAULT_RETENTION_DAYS,
    )
    .unwrap();

    assert_eq!(plan.unsynced, 0);
    assert_eq!(plan.targets.len(), 1);
}

#[test]
fn a_shorter_window_purges_more() {
    let machines = Machines::new();
    machines.pushed("a", 400);
    machines.pushed("b", 200);
    machines.pushed("c", 5);

    let plan = machines.plan(30);

    let purged: Vec<&str> = plan
        .targets
        .iter()
        .map(|target| target.session_id.as_str())
        .collect();
    assert_eq!(purged, vec!["a", "b"], "oldest first, newest kept");
    assert_eq!(plan.oldest_age_days(), 400);
}

#[test]
fn a_local_transcript_stays_until_the_last_commit_holds_every_entry() {
    let machines = Machines::new();
    let (local, stored) = machines.pushed("old-session", 400);
    let local_entries = format!(
        "{}{}",
        fs::read_to_string(&local).unwrap(),
        entry("old-session", "u2", 400)
    );
    fs::write(&local, &local_entries).unwrap();
    fs::write(&stored, &local_entries).unwrap();

    let plan = machines.plan(DEFAULT_RETENTION_DAYS);
    purge::apply(&plan).unwrap();

    assert!(
        plan.is_empty(),
        "u2 sits only in the uncommitted working copy"
    );
    assert_eq!(plan.unsynced, 1);
    assert!(local.is_file());
    assert!(stored.is_file());
}

struct SyncMachine {
    _root: TempDir,
    home: PathBuf,
}

impl SyncMachine {
    fn new(sync_repo: &Path, filter: &FilterConfig) -> SyncMachine {
        let root = TempDir::new().unwrap();
        let home = root.path().join("home");
        let config = root.path().join("cfg/claude-code-sync");
        fs::create_dir_all(home.join(".claude/projects")).unwrap();
        fs::create_dir_all(&config).unwrap();
        MultiRepoState::new_default_repo(sync_repo.to_path_buf(), false)
            .save_to(&config.join("state.json"))
            .unwrap();
        fs::write(
            config.join("config.toml"),
            toml::to_string_pretty(filter).unwrap(),
        )
        .unwrap();
        common::point_env_at(&home, &home.join(".claude"), &root.path().join("cfg"));
        SyncMachine { _root: root, home }
    }

    fn projects(&self) -> PathBuf {
        self.home.join(".claude/projects")
    }
}

fn purging_filter(exclude_patterns: Vec<String>) -> FilterConfig {
    FilterConfig {
        exclude_patterns,
        purge_after_sync: true,
        purge_older_than_days: Some(DEFAULT_RETENTION_DAYS),
        ..common::every_project_filter()
    }
}

#[test]
#[serial]
fn sync_keeps_an_old_transcript_it_never_pushed() {
    let _restore = EnvRestore::capture();
    let machines = Machines::new();
    let machine = SyncMachine::new(machines.repo.path(), &purging_filter(vec!["secret".into()]));
    let excluded = claude_code_sync::project_map::encode_project_path(&machine.home.join("secret"));
    let never_pushed = transcript(&machine.projects(), &excluded, "old-secret", 400);

    sync_bidirectional(None, false, false, VerbosityLevel::Quiet).unwrap();

    assert!(never_pushed.is_file(), "no commit ever held it");
}

#[test]
#[serial]
fn sync_skips_the_purge_while_the_sync_repo_has_uncommitted_changes() {
    let _restore = EnvRestore::capture();
    let machines = Machines::new();
    let machine = SyncMachine::new(machines.repo.path(), &purging_filter(Vec::new()));
    let local = transcript(&machine.projects(), PROJECT, "old-session", 400);
    let stored = machines.stored().join(PROJECT).join("old-session.jsonl");
    fs::create_dir_all(stored.parent().unwrap()).unwrap();
    fs::copy(&local, &stored).unwrap();
    machines.commit();
    let uncommitted = transcript(&machines.stored(), PROJECT, "recent", 3);

    sync_bidirectional(None, false, false, VerbosityLevel::Quiet).unwrap();

    let repo = GitRepo::open(machines.repo.path()).unwrap();
    assert!(!repo.has_changes().unwrap(), "the push committed them");
    assert!(uncommitted.is_file());
    assert!(local.is_file(), "the purge waits for the next sync");
}
