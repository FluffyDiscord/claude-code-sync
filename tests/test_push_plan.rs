mod common;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use claude_code_sync::filter::FilterConfig;
use claude_code_sync::history::SyncOperation;
use claude_code_sync::sync::discovery::{discover_sessions, discover_sessions_and_filtered_out};
use claude_code_sync::sync::push::{needs_copy, plan_push, push_session};
use common::ConfigEnv;
use serial_test::serial;
use tempfile::TempDir;

const PARENT_SESSION_ID: &str = "56d02190-2a2d-4a55-9ec1-38e34fb25e84";

fn write_transcript(path: &Path, session_id: &str, marker: &str) {
    let mut file = fs::File::create(path).unwrap();
    writeln!(
        file,
        r#"{{"type":"user","sessionId":"{session_id}","uuid":"{marker}-1","timestamp":"2025-01-01T00:00:00Z","cwd":"/home/user/myproj","message":{{"text":"{marker} hello"}}}}"#
    )
    .unwrap();
    writeln!(
        file,
        r#"{{"type":"assistant","sessionId":"{session_id}","uuid":"{marker}-2","timestamp":"2025-01-01T00:01:00Z","message":{{"text":"{marker} reply"}}}}"#
    )
    .unwrap();
}

fn seed_claude_projects(claude_dir: &Path) {
    let project = claude_dir.join("-home-user-myproj");
    let subagents = project.join(PARENT_SESSION_ID).join("subagents");
    fs::create_dir_all(&subagents).unwrap();

    write_transcript(
        &project.join(format!("{PARENT_SESSION_ID}.jsonl")),
        PARENT_SESSION_ID,
        "parent",
    );
    write_transcript(
        &subagents.join("agent-a16263cbf10e1ad0b.jsonl"),
        PARENT_SESSION_ID,
        "sub-a",
    );
    write_transcript(
        &subagents.join("agent-b7f2915d40c88e221.jsonl"),
        PARENT_SESSION_ID,
        "sub-b",
    );
}

#[test]
#[serial]
fn test_second_push_plan_is_all_unchanged_despite_shared_session_id() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    seed_claude_projects(claude.path());
    let filter = common::every_project_filter();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    assert_eq!(sessions.len(), 3, "parent + two subagents discovered");

    let plan1 = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan1.added, 3);
    assert_eq!(plan1.modified, 0);
    assert_eq!(plan1.unchanged, 0);

    for entry in &plan1.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        sessions[entry.session_index].copy_to(&dest).unwrap();
    }

    let sessions2 = discover_sessions(claude.path(), &filter).unwrap();
    let plan2 = plan_push(&sessions2, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan2.added, 0, "second push must add nothing");
    assert_eq!(
        plan2.modified, 0,
        "second push must modify nothing (issue #68)"
    );
    assert_eq!(plan2.unchanged, 3, "all three files are unchanged");
}

#[test]
#[serial]
fn sessions_waiting_to_move_under_their_id_plan_as_unchanged() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    seed_claude_projects(claude.path());
    let filter = common::every_project_filter();
    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    for entry in &plan.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        sessions[entry.session_index].copy_to(&dest).unwrap();
    }

    let mut mapped = filter.clone();
    mapped
        .project_map
        .insert("myproj".to_string(), "/home/user/myproj".into());
    let plan = plan_push(&sessions, claude.path(), repo_projects.path(), &mapped).unwrap();

    assert_eq!(plan.added, 0, "the repo copies only change folder");
    assert_eq!(plan.unchanged, 3);
}

#[test]
#[serial]
fn an_unchanged_session_is_left_in_the_repository_as_it_is() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    seed_claude_projects(claude.path());
    let filter = common::every_project_filter();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();

    for entry in &plan.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        let entries = sessions[entry.session_index].load_entries().unwrap();
        claude_code_sync::parser::write_entries_to_file(&dest, &entries).unwrap();
    }
    let normalized: Vec<Vec<u8>> = plan
        .entries
        .iter()
        .map(|entry| fs::read(repo_projects.path().join(&entry.relative_path)).unwrap())
        .collect();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan.unchanged, 3, "normalizing does not change a session");

    for entry in &plan.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        if needs_copy(entry, &dest) {
            sessions[entry.session_index].copy_to(&dest).unwrap();
        }
    }

    let after: Vec<Vec<u8>> = plan
        .entries
        .iter()
        .map(|entry| fs::read(repo_projects.path().join(&entry.relative_path)).unwrap())
        .collect();
    assert_eq!(after, normalized, "an unchanged session is not rewritten");
}

#[test]
#[serial]
fn workflow_journals_sharing_a_filename_are_unchanged_on_second_push() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    let workflows = claude
        .path()
        .join("-home-user-myproj")
        .join(PARENT_SESSION_ID)
        .join("subagents")
        .join("workflows");
    for (workflow, label) in [
        ("wf_03f64cd3-6a5", "slice 28"),
        ("wf_18a134cc-860", "slice 29"),
    ] {
        fs::create_dir_all(workflows.join(workflow)).unwrap();
        fs::write(
            workflows.join(workflow).join("journal.jsonl"),
            format!("{{\"type\":\"launched\"}}\n{{\"type\":\"started\",\"label\":\"{label}\"}}\n"),
        )
        .unwrap();
    }
    let filter = common::every_project_filter();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan1 = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan1.added, 2);
    for entry in &plan1.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        sessions[entry.session_index].copy_to(&dest).unwrap();
    }

    let sessions2 = discover_sessions(claude.path(), &filter).unwrap();
    let plan2 = plan_push(&sessions2, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(
        plan2.modified, 0,
        "identical journals must not be reported as modified"
    );
    assert_eq!(plan2.unchanged, 2);
}

#[test]
#[serial]
fn test_push_plan_detects_real_modification() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    seed_claude_projects(claude.path());
    let filter = common::every_project_filter();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan1 = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    for entry in &plan1.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        sessions[entry.session_index].copy_to(&dest).unwrap();
    }

    let subagent_path = claude
        .path()
        .join("-home-user-myproj")
        .join(PARENT_SESSION_ID)
        .join("subagents")
        .join("agent-a16263cbf10e1ad0b.jsonl");
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&subagent_path)
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"assistant","sessionId":"{PARENT_SESSION_ID}","uuid":"sub-a-3","timestamp":"2025-01-01T00:02:00Z","message":{{"text":"more"}}}}"#
    )
    .unwrap();

    let sessions2 = discover_sessions(claude.path(), &filter).unwrap();
    let plan2 = plan_push(&sessions2, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan2.added, 0);
    assert_eq!(
        plan2.modified, 1,
        "only the appended transcript is modified"
    );
    assert_eq!(plan2.unchanged, 2);
}

#[test]
#[serial]
fn an_older_local_copy_never_replaces_a_later_repo_copy() {
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo_projects = TempDir::new().unwrap();
    seed_claude_projects(claude.path());
    let filter = common::every_project_filter();

    let sessions = discover_sessions(claude.path(), &filter).unwrap();
    let plan1 = plan_push(&sessions, claude.path(), repo_projects.path(), &filter).unwrap();
    for entry in &plan1.entries {
        let dest = repo_projects.path().join(&entry.relative_path);
        sessions[entry.session_index].copy_to(&dest).unwrap();
    }

    let repo_parent = repo_projects
        .path()
        .join("-home-user-myproj")
        .join(format!("{PARENT_SESSION_ID}.jsonl"));
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(&repo_parent)
        .unwrap();
    writeln!(
        file,
        r#"{{"type":"assistant","sessionId":"{PARENT_SESSION_ID}","uuid":"parent-3","timestamp":"2025-01-02T00:00:00Z","message":{{"text":"added on another machine"}}}}"#
    )
    .unwrap();

    let sessions2 = discover_sessions(claude.path(), &filter).unwrap();
    let plan2 = plan_push(&sessions2, claude.path(), repo_projects.path(), &filter).unwrap();
    assert_eq!(plan2.modified, 0, "the later repo copy is kept");
    assert_eq!(plan2.unchanged, 3);
}

fn append_parent_line(transcript: &Path, uuid: &str, timestamp: &str) -> String {
    let line = format!(
        r#"{{"type":"assistant","sessionId":"{PARENT_SESSION_ID}","uuid":"{uuid}","timestamp":"{timestamp}","message":{{"text":"{uuid}"}}}}"#
    );
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(transcript)
        .unwrap();
    writeln!(file, "{line}").unwrap();
    format!("{line}\n")
}

struct PushedParent {
    claude: TempDir,
    repo: TempDir,
    local_parent: std::path::PathBuf,
    repo_parent: std::path::PathBuf,
}

impl PushedParent {
    fn new() -> Self {
        let claude = TempDir::new().unwrap();
        let repo = TempDir::new().unwrap();
        seed_claude_projects(claude.path());
        let parent = Path::new("-home-user-myproj").join(format!("{PARENT_SESSION_ID}.jsonl"));
        let pushed = Self {
            local_parent: claude.path().join(&parent),
            repo_parent: repo.path().join(&parent),
            claude,
            repo,
        };
        pushed.push();
        pushed
    }

    fn push(&self) -> claude_code_sync::sync::push::PushPlan {
        let claude = self.claude.path();
        let repo = self.repo.path();
        let filter = common::every_project_filter();
        let sessions = discover_sessions(claude, &filter).unwrap();
        let plan = plan_push(&sessions, claude, repo, &filter).unwrap();
        for entry in &plan.entries {
            let dest = repo.join(&entry.relative_path);
            if needs_copy(entry, &dest) {
                push_session(&sessions[entry.session_index], &dest).unwrap();
            }
        }
        plan
    }

    fn push_parent(&self) -> SyncOperation {
        let filter = common::every_project_filter();
        let sessions = discover_sessions(self.claude.path(), &filter).unwrap();
        let local_parent = sessions
            .iter()
            .find(|session| session.file_path == self.local_parent)
            .unwrap();
        push_session(local_parent, &self.repo_parent).unwrap()
    }
}

#[test]
#[serial]
fn local_lines_the_repo_lacks_are_pushed_even_when_the_repo_copy_is_later() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let original = fs::read_to_string(&pushed.repo_parent).unwrap();
    let repo_line = append_parent_line(&pushed.repo_parent, "repo-3", "2025-01-02T00:00:00Z");
    let local_line = append_parent_line(&pushed.local_parent, "local-3", "2025-01-01T00:05:00Z");

    let plan = pushed.push();

    assert_eq!(plan.modified, 1, "the kept local line is pushed");
    assert_eq!(
        fs::read_to_string(&pushed.repo_parent).unwrap(),
        format!("{original}{repo_line}{local_line}")
    );
}

#[test]
#[serial]
fn repo_lines_local_lacks_survive_a_push_of_a_later_local_copy() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let original = fs::read_to_string(&pushed.repo_parent).unwrap();
    let repo_line = append_parent_line(&pushed.repo_parent, "repo-3", "2025-01-01T00:02:00Z");
    let local_line = append_parent_line(&pushed.local_parent, "local-3", "2025-01-03T00:00:00Z");

    pushed.push();

    assert_eq!(
        fs::read_to_string(&pushed.repo_parent).unwrap(),
        format!("{original}{repo_line}{local_line}")
    );
}

#[test]
#[serial]
fn a_half_written_last_line_in_the_repo_copy_is_dropped_by_the_push() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    append_parent_line(&pushed.repo_parent, "repo-3", "2025-01-02T00:00:00Z");
    let complete_lines = fs::read_to_string(&pushed.repo_parent).unwrap();
    let mut repo_copy = fs::OpenOptions::new()
        .append(true)
        .open(&pushed.repo_parent)
        .unwrap();
    write!(repo_copy, r#"{{"type":"assistant","uuid":"repo-4","time"#).unwrap();
    drop(repo_copy);
    let local_line = append_parent_line(&pushed.local_parent, "local-3", "2025-01-03T00:00:00Z");

    let plan = pushed.push();

    assert_eq!(plan.modified, 1);
    assert_eq!(
        fs::read_to_string(&pushed.repo_parent).unwrap(),
        format!("{complete_lines}{local_line}")
    );
}

#[test]
#[serial]
fn a_git_lfs_pointer_in_the_repo_is_left_as_it_is() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let pointer = "version https://git-lfs.github.com/spec/v1\noid sha256:0000\nsize 42\n";
    fs::write(&pushed.repo_parent, pointer).unwrap();
    append_parent_line(&pushed.local_parent, "local-3", "2025-01-02T00:00:00Z");

    let plan = pushed.push();

    assert_eq!(fs::read_to_string(&pushed.repo_parent).unwrap(), pointer);
    assert_eq!(
        (plan.added, plan.modified),
        (0, 0),
        "a skipped repo copy is neither added nor modified"
    );
    assert_eq!(pushed.push_parent(), SyncOperation::Unchanged);
}

#[test]
#[serial]
fn a_repo_copy_with_a_line_the_parser_rejects_keeps_every_line_and_gains_the_local_ones() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let original = fs::read_to_string(&pushed.repo_parent).unwrap();
    let rejected = r#"{"uuid":"other-machine","note":"a line without a type"}"#;
    let repo_line = append_parent_line(&pushed.repo_parent, "repo-3", "2025-01-02T00:00:00Z");
    let mut repo_copy = fs::OpenOptions::new()
        .append(true)
        .open(&pushed.repo_parent)
        .unwrap();
    writeln!(repo_copy, "{rejected}").unwrap();
    drop(repo_copy);
    let repo_before = format!("{original}{repo_line}{rejected}\n");
    append_parent_line(&pushed.local_parent, "repo-3", "2025-01-02T00:00:00Z");
    let local_line = append_parent_line(&pushed.local_parent, "local-3", "2025-01-03T00:00:00Z");

    let first_push = pushed.push();
    let second_push = pushed.push();

    assert_eq!(
        fs::read_to_string(&pushed.repo_parent).unwrap(),
        format!("{repo_before}{local_line}")
    );
    assert_eq!((first_push.added, first_push.modified), (0, 1));
    assert_eq!(
        (second_push.added, second_push.modified),
        (0, 0),
        "the repo copy already holds every local line"
    );
}

struct StopOnDrop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

#[test]
#[serial]
fn a_repo_copy_that_keeps_changing_is_skipped_without_failing_the_push() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let original = fs::read_to_string(&pushed.repo_parent).unwrap();
    append_parent_line(&pushed.local_parent, "local-3", "2025-01-02T00:00:00Z");
    let filter = common::every_project_filter();
    let sessions = discover_sessions(pushed.claude.path(), &filter).unwrap();
    let local_parent = sessions
        .iter()
        .find(|session| session.file_path == pushed.local_parent)
        .unwrap();
    let stop = AtomicBool::new(false);
    let swaps = AtomicUsize::new(0);

    let pushed_session = std::thread::scope(|scope| {
        let _stop_writers = StopOnDrop(&stop);
        for writer in 0..2 {
            let staging = pushed.repo.path().join(format!("staging-{writer}.jsonl"));
            let (stop, swaps, original) = (&stop, &swaps, &original);
            let repo_parent = &pushed.repo_parent;
            scope.spawn(move || {
                let _stop_test = StopOnDrop(stop);
                while !stop.load(Ordering::Relaxed) {
                    let swap = swaps.fetch_add(1, Ordering::Relaxed);
                    let live_line = format!(
                        r#"{{"type":"user","sessionId":"{PARENT_SESSION_ID}","uuid":"live-{swap:012}"}}"#
                    );
                    fs::write(&staging, format!("{original}{live_line}\n")).unwrap();
                    fs::rename(&staging, repo_parent).unwrap();
                }
            });
        }
        while swaps.load(Ordering::Relaxed) < 10 && !stop.load(Ordering::Relaxed) {
            std::thread::yield_now();
        }
        push_session(local_parent, &pushed.repo_parent)
    });

    pushed_session.unwrap();
}

#[test]
#[serial]
fn a_line_still_being_written_after_discovery_does_not_stop_the_push() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    let original = fs::read_to_string(&pushed.repo_parent).unwrap();
    let local_line = append_parent_line(&pushed.local_parent, "local-3", "2025-01-02T00:00:00Z");
    let filter = common::every_project_filter();
    let claude = pushed.claude.path();
    let repo = pushed.repo.path();
    let sessions = discover_sessions(claude, &filter).unwrap();
    let mut live = fs::OpenOptions::new()
        .append(true)
        .open(&pushed.local_parent)
        .unwrap();
    write!(live, r#"{{"type":"assistant","uuid":"local-4","time"#).unwrap();
    drop(live);

    let plan = plan_push(&sessions, claude, repo, &filter).unwrap();
    for entry in &plan.entries {
        let dest = repo.join(&entry.relative_path);
        if needs_copy(entry, &dest) {
            push_session(&sessions[entry.session_index], &dest).unwrap();
        }
    }

    assert_eq!(plan.modified, 1);
    assert_eq!(
        fs::read_to_string(&pushed.repo_parent).unwrap(),
        format!("{original}{local_line}")
    );
}

#[test]
#[serial]
fn a_repo_copy_holding_every_local_line_is_left_even_when_local_is_later() {
    let _env = ConfigEnv::new();
    let pushed = PushedParent::new();
    append_parent_line(&pushed.repo_parent, "repo-3", "2025-01-01T00:00:30Z");
    let repo_copy = fs::read_to_string(&pushed.repo_parent).unwrap();

    let plan = pushed.push();

    assert_eq!(plan.modified, 0);
    assert_eq!(fs::read_to_string(&pushed.repo_parent).unwrap(), repo_copy);
}

#[test]
#[serial]
fn mapped_projects_only_discovers_just_the_mapped_projects() {
    let _env = ConfigEnv::new();
    let projects = TempDir::new().unwrap();
    for project in ["-home-user-myproj", "-home-user-other", "myproj", "other"] {
        fs::create_dir_all(projects.path().join(project)).unwrap();
        write_transcript(
            &projects.path().join(project).join("s.jsonl"),
            PARENT_SESSION_ID,
            project,
        );
    }
    let mut filter = common::every_project_filter();
    filter
        .project_map
        .insert("myproj".to_string(), "/home/user/myproj".into());

    let everything = discover_sessions(projects.path(), &filter).unwrap();
    assert_eq!(everything.len(), 4, "switched off: every project syncs");

    filter.mapped_projects_only = true;
    let mut discovered: Vec<String> = discover_sessions(projects.path(), &filter)
        .unwrap()
        .iter()
        .map(|session| {
            let project_dir = session.file_path.parent().unwrap();
            project_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    discovered.sort();

    assert_eq!(
        discovered,
        ["-home-user-myproj", "myproj"],
        "the mapped project by its local encoded path and by its repo id"
    );
}

fn seed_mapped_project_on_both_sides() -> (TempDir, TempDir, FilterConfig) {
    let local = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    let local_project = local.path().join("-home-user-myproj");
    let repo_project = repo.path().join("myproj");
    for project_dir in [&local_project, &repo_project] {
        fs::create_dir_all(project_dir).unwrap();
        write_transcript(&project_dir.join("s.jsonl"), PARENT_SESSION_ID, "s");
    }
    let mut filter = common::every_project_filter();
    filter
        .project_map
        .insert("myproj".to_string(), "/home/user/myproj".into());
    (local, repo, filter)
}

fn count_local_and_repo(local: &Path, repo: &Path, filter: &FilterConfig) -> (usize, usize) {
    let local_found = discover_sessions(local, filter).unwrap().len();
    let repo_found = discover_sessions(repo, filter).unwrap().len();
    (local_found, repo_found)
}

#[test]
#[serial]
fn project_patterns_see_a_mapped_project_by_its_local_path_on_both_sides() {
    let _env = ConfigEnv::new();
    let (local, repo, mut filter) = seed_mapped_project_on_both_sides();

    filter.exclude_patterns = vec!["home-user".to_string()];
    assert_eq!(
        count_local_and_repo(local.path(), repo.path(), &filter),
        (0, 0),
        "excluded locally, so excluded in the repository too"
    );

    filter.exclude_patterns.clear();
    filter.include_patterns = vec!["home-user".to_string()];
    assert_eq!(
        count_local_and_repo(local.path(), repo.path(), &filter),
        (1, 1),
        "included locally, so included in the repository too"
    );
}

#[test]
#[serial]
fn project_patterns_see_a_project_stored_by_name_by_its_local_path_on_both_sides() {
    let _restore = common::EnvRestore::capture();
    let _env = ConfigEnv::new();
    let claude = TempDir::new().unwrap();
    let repo = TempDir::new().unwrap();
    std::env::set_var("CLAUDE_CODE_SYNC_CLAUDE_DIR", claude.path());
    let local = claude.path().join("projects");
    for project_dir in [local.join("-home-user-myproj"), repo.path().join("myproj")] {
        fs::create_dir_all(&project_dir).unwrap();
        write_transcript(&project_dir.join("s.jsonl"), PARENT_SESSION_ID, "s");
    }
    let mut filter = common::every_project_filter();
    filter.use_project_name_only = true;

    filter.include_patterns = vec!["-home-user-myproj".to_string()];
    assert_eq!(count_local_and_repo(&local, repo.path(), &filter), (1, 1));

    filter.include_patterns.clear();
    filter.exclude_patterns = vec!["-home-user-myproj".to_string()];
    assert_eq!(count_local_and_repo(&local, repo.path(), &filter), (0, 0));
}

#[test]
#[serial]
fn project_patterns_ignore_the_directories_above_the_projects_root() {
    let _env = ConfigEnv::new();
    let (local, repo, mut filter) = seed_mapped_project_on_both_sides();
    let repo_root_name = repo.path().file_name().unwrap().to_string_lossy();
    filter.exclude_patterns = vec![repo_root_name.into_owned()];

    assert_eq!(
        count_local_and_repo(local.path(), repo.path(), &filter),
        (1, 1)
    );
}

fn load_filter_with_exclude(claude: &Path, exclude: &str) -> anyhow::Result<FilterConfig> {
    std::env::set_var("CLAUDE_CODE_SYNC_CLAUDE_DIR", claude);
    let env = ConfigEnv::new();
    let config = format!("mapped_projects_only = false\nexclude_patterns = [{exclude:?}]\n");
    fs::write(env.config_dir().join("config.toml"), config).unwrap();
    FilterConfig::load()
}

#[test]
#[serial]
fn an_absolute_exclude_under_the_projects_root_still_excludes_its_project() {
    let _restore = common::EnvRestore::capture();
    let claude = TempDir::new().unwrap();
    let projects_dir = claude.path().join("projects");
    seed_claude_projects(&projects_dir);
    let private_project = projects_dir.join("-home-user-myproj");
    let exclude = format!("{}/*", private_project.display());

    let filter = load_filter_with_exclude(claude.path(), &exclude).unwrap();

    let transcript = private_project.join(format!("{PARENT_SESSION_ID}.jsonl"));
    let mut local_folder_names = claude_code_sync::filter::LocalFolderNames::new();
    assert!(!filter.should_include_transcript(&projects_dir, &transcript, &mut local_folder_names));
    assert!(discover_sessions(&projects_dir, &filter)
        .unwrap()
        .is_empty());
}

#[test]
#[serial]
fn an_absolute_exclude_outside_the_projects_root_refuses_to_load() {
    let _restore = common::EnvRestore::capture();
    let claude = TempDir::new().unwrap();
    let exclude = "/srv/elsewhere/-home-user-private";

    let error = load_filter_with_exclude(claude.path(), exclude).unwrap_err();

    assert!(error.to_string().contains(exclude), "{error}");
}

#[test]
#[serial]
fn discovery_reports_the_transcripts_the_filter_dropped() {
    let _env = ConfigEnv::new();
    let (local, _repo, mut filter) = seed_mapped_project_on_both_sides();
    let project = local.path().join("-home-user-myproj");
    let kept = project.join("s.jsonl");
    let oversized = project.join("big.jsonl");
    write_transcript(&oversized, PARENT_SESSION_ID, &"x".repeat(500));
    let excluded = project.join("secret.jsonl");
    write_transcript(&excluded, PARENT_SESSION_ID, "secret");
    let keep_both_copy = project.join("s-conflict-20250101-000000.jsonl");
    write_transcript(&keep_both_copy, PARENT_SESSION_ID, "copy");
    filter.max_file_size_bytes = fs::metadata(&kept).unwrap().len() + 100;
    filter.exclude_patterns = vec!["secret".to_string()];

    let discovered = discover_sessions_and_filtered_out(local.path(), &filter).unwrap();

    let sessions: Vec<_> = discovered
        .sessions
        .iter()
        .map(|session| session.file_path.clone())
        .collect();
    assert_eq!(sessions, [kept]);
    assert_eq!(
        discovered.filtered_out,
        HashSet::from([oversized, excluded])
    );
}
