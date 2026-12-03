mod common;

use std::fs;
use std::path::Path;

use claude_code_sync::artifacts::engine::{apply_pull, plan_pull, record_synced_hashes};
use claude_code_sync::artifacts::registry::ArtifactToggles;
use claude_code_sync::filter::FilterConfig;
use common::{isolated_config_dir, push_artifacts};
use tempfile::TempDir;

fn all_on_filter() -> FilterConfig {
    FilterConfig {
        sync_artifacts: ArtifactToggles::all_enabled(),
        mapped_projects_only: false,
        ..Default::default()
    }
}

fn saved_repo_versions(repo_relative: &str) -> Vec<String> {
    let saved_path = isolated_config_dir()
        .join("claude-code-sync/conflicts/artifacts")
        .join(repo_relative);
    let Ok(entries) = fs::read_dir(saved_path.parent().unwrap()) else {
        return Vec::new();
    };
    let file_name = saved_path.file_name().unwrap().to_string_lossy();
    let copy_prefix = format!("{file_name}.from-repo-");
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(&copy_prefix)
        })
        .map(|path| read(&path))
        .collect()
}

fn push_with(claude: &Path, repo: &Path, filter: &FilterConfig) {
    push_artifacts(claude, repo, filter).unwrap();
    record_synced_hashes(claude, repo, filter).unwrap();
}

fn push(claude: &Path, repo: &Path) {
    push_with(claude, repo, &all_on_filter());
}

fn pull(claude: &Path, repo: &Path) {
    let plan = plan_pull(claude, repo, &all_on_filter()).unwrap();
    apply_pull(&plan, false).unwrap();
    record_synced_hashes(claude, repo, &all_on_filter()).unwrap();
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn two_machines_in_sync(seed: &[(&str, &str)]) -> (TempDir, TempDir, TempDir) {
    let repo = TempDir::new().unwrap();
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    for (relative, text) in seed {
        write(&a.path().join(relative), text);
    }
    push(a.path(), repo.path());
    pull(b.path(), repo.path());
    (repo, a, b)
}

#[test]
fn a_file_both_machines_changed_is_settled_not_overwritten() {
    let (repo, a, b) = two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n")]);
    write(&b.path().join("skills/s/SKILL.md"), "edited on B\n");
    write(&a.path().join("skills/s/SKILL.md"), "edited on A\n");
    push(a.path(), repo.path());

    let plan = plan_pull(b.path(), repo.path(), &all_on_filter()).unwrap();
    assert_eq!(plan.changed_on_both_sides.len(), 1);
    assert!(plan.overwrites.is_empty());
    apply_pull(&plan, false).unwrap();

    assert_eq!(
        read(&b.path().join("skills/s/SKILL.md")),
        "edited on B\n",
        "with nobody to ask, this machine's edit is kept for the push"
    );
}

#[test]
fn a_push_over_a_version_both_machines_changed_saves_the_repo_version() {
    let index_dir = "projects/-both-edited/memory";
    let (repo, a, b) = two_machines_in_sync(&[
        ("skills/both-edited/SKILL.md", "v1\n"),
        (&format!("{index_dir}/MEMORY.md"), INDEX_SEED),
        (&format!("{index_dir}/a.md"), "a\n"),
    ]);
    write(
        &a.path().join("skills/both-edited/SKILL.md"),
        "edited on A\n",
    );
    write(
        &a.path().join(index_dir).join("MEMORY.md"),
        "- [A](a.md) a edited on A\n",
    );
    push(a.path(), repo.path());
    write(
        &b.path().join("skills/both-edited/SKILL.md"),
        "edited on B\n",
    );
    write(
        &b.path().join(index_dir).join("MEMORY.md"),
        "- [A](a.md) a edited on B\n",
    );
    pull(b.path(), repo.path());

    push(b.path(), repo.path());

    assert_eq!(
        read(&repo.path().join("artifacts/skills/both-edited/SKILL.md")),
        "edited on B\n"
    );
    assert_eq!(
        saved_repo_versions("artifacts/skills/both-edited/SKILL.md"),
        ["edited on A\n"]
    );
    assert!(saved_repo_versions(&format!("{index_dir}/MEMORY.md")).is_empty());
}

#[test]
fn a_push_over_a_differing_version_without_a_base_saves_the_repo_version() {
    let (repo, a, b) = two_machines_in_sync(&[("rules/no-base.md", "v1\n")]);
    claude_code_sync::artifacts::tracked::forget(b.path(), repo.path()).unwrap();
    write(&a.path().join("rules/no-base.md"), "edited on A\n");
    push(a.path(), repo.path());
    write(&b.path().join("rules/no-base.md"), "edited on B\n");
    pull(b.path(), repo.path());

    push(b.path(), repo.path());

    assert_eq!(
        read(&repo.path().join("artifacts/rules/no-base.md")),
        "edited on B\n"
    );
    assert_eq!(
        saved_repo_versions("artifacts/rules/no-base.md"),
        ["edited on A\n"]
    );
}

#[test]
fn a_remote_change_to_a_path_bearing_setting_arrives_rendered_for_this_machine() {
    let repo = TempDir::new().unwrap();
    let a = TempDir::new().unwrap();
    let b = TempDir::new().unwrap();
    let setting = |claude_dir: &str, model: &str| {
        let hook = format!("{claude_dir}/hooks/run.sh");
        serde_json::json!({ "model": model, "hook": hook }).to_string()
    };
    let native = |claude: &Path| claude.display().to_string();
    let rendered = |claude: &Path| claude.to_string_lossy().replace('\\', "/");
    write(
        &a.path().join("settings.json"),
        &setting(&native(a.path()), "opus"),
    );
    push(a.path(), repo.path());
    pull(b.path(), repo.path());
    write(
        &a.path().join("settings.json"),
        &setting(&native(a.path()), "sonnet"),
    );
    push(a.path(), repo.path());

    let plan = plan_pull(b.path(), repo.path(), &all_on_filter()).unwrap();
    assert!(
        plan.changed_on_both_sides.is_empty(),
        "B never touched it, so only the remote changed it"
    );
    apply_pull(&plan, false).unwrap();

    assert_eq!(
        read(&b.path().join("settings.json")),
        setting(&rendered(b.path()), "sonnet")
    );
}

#[test]
fn a_machine_upgraded_from_a_version_without_hashes_keeps_its_skill_edit() {
    let (repo, a, b) = two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n")]);
    let record_path = b.path().join(".claude-code-sync-tracked.json");
    let mut record: serde_json::Value = serde_json::from_str(&read(&record_path)).unwrap();
    record.as_object_mut().unwrap().remove("synced_hashes");
    fs::write(&record_path, record.to_string()).unwrap();
    write(&b.path().join("skills/s/SKILL.md"), "edited on B\n");
    write(&a.path().join("skills/s/SKILL.md"), "edited on A\n");
    push(a.path(), repo.path());

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "edited on B\n");
}

#[test]
fn a_category_removed_here_entirely_is_restored_by_the_next_pull() {
    let (repo, _a, b) = two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n")]);
    fs::remove_dir_all(b.path().join("skills")).unwrap();

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "v1\n");
}

const MEMORY_DIR: &str = "projects/-work-app/memory";
const MEMORY_INDEX: &str = "- [Keep](keep.md) — stays\n- [Gone](gone.md) — deleted on A\n";

fn forget_tracked_paths(claude: &Path) {
    let record_path = claude.join(".claude-code-sync-tracked.json");
    let mut record: serde_json::Value = serde_json::from_str(&read(&record_path)).unwrap();
    record.as_object_mut().unwrap().remove("repos");
    fs::write(&record_path, record.to_string()).unwrap();
}

#[test]
fn a_project_memory_deleted_on_one_machine_stays_deleted_everywhere() {
    let (repo, a, b) = two_machines_in_sync(&[
        (&format!("{MEMORY_DIR}/MEMORY.md"), MEMORY_INDEX),
        (&format!("{MEMORY_DIR}/keep.md"), "keep\n"),
        (&format!("{MEMORY_DIR}/gone.md"), "gone\n"),
    ]);
    forget_tracked_paths(a.path());
    forget_tracked_paths(b.path());
    fs::remove_file(a.path().join(MEMORY_DIR).join("gone.md")).unwrap();
    write(
        &a.path().join(MEMORY_DIR).join("MEMORY.md"),
        "- [Keep](keep.md) — stays\n",
    );

    pull(a.path(), repo.path());
    push(a.path(), repo.path());
    pull(b.path(), repo.path());
    push(b.path(), repo.path());
    pull(a.path(), repo.path());

    for machine in [a.path(), b.path(), repo.path()] {
        let memory_dir = machine.join(MEMORY_DIR);
        assert!(
            !memory_dir.join("gone.md").exists(),
            "{}",
            machine.display()
        );
        assert_eq!(read(&memory_dir.join("keep.md")), "keep\n");
        assert_eq!(
            read(&memory_dir.join("MEMORY.md")),
            "- [Keep](keep.md) — stays\n",
            "{}",
            machine.display()
        );
    }
}

#[test]
fn project_memory_stays_in_the_repo_when_the_project_is_missing_here() {
    let (repo, _a, b) = two_machines_in_sync(&[(&format!("{MEMORY_DIR}/keep.md"), "keep\n")]);
    fs::remove_dir_all(b.path().join("projects/-work-app")).unwrap();

    push(b.path(), repo.path());

    assert_eq!(
        read(&repo.path().join(MEMORY_DIR).join("keep.md")),
        "keep\n"
    );
}

#[test]
fn a_file_the_remote_deleted_survives_here_when_edited_here_since() {
    let (repo, a, b) = two_machines_in_sync(&[
        ("skills/s/SKILL.md", "v1\n"),
        ("skills/keep/SKILL.md", "keep\n"),
    ]);
    fs::remove_dir_all(a.path().join("skills/s")).unwrap();
    push(a.path(), repo.path());
    write(&b.path().join("skills/s/SKILL.md"), "edited on B\n");

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "edited on B\n");
}

const INDEX_SEED: &str = "- [A](a.md) a\n";

fn two_machines_with_an_index() -> (TempDir, TempDir, TempDir) {
    two_machines_in_sync(&[
        (&format!("{MEMORY_DIR}/MEMORY.md"), INDEX_SEED),
        (&format!("{MEMORY_DIR}/a.md"), "a\n"),
    ])
}

#[test]
fn a_pull_keeps_a_local_index_edit_and_adds_the_remote_entry() {
    let (repo, a, b) = two_machines_with_an_index();
    write(
        &b.path().join(MEMORY_DIR).join("MEMORY.md"),
        "- [A](a.md) a edited on B\n",
    );
    write(&a.path().join(MEMORY_DIR).join("r.md"), "r\n");
    write(
        &a.path().join(MEMORY_DIR).join("MEMORY.md"),
        "- [A](a.md) a\n- [R](r.md) r\n",
    );
    push(a.path(), repo.path());

    pull(b.path(), repo.path());

    assert_eq!(
        read(&b.path().join(MEMORY_DIR).join("MEMORY.md")),
        "- [A](a.md) a edited on B\n- [R](r.md) r\n"
    );
}

#[test]
fn a_push_keeps_an_index_edit_another_machine_pushed() {
    let (repo, a, b) = two_machines_with_an_index();
    write(
        &a.path().join(MEMORY_DIR).join("MEMORY.md"),
        "- [A](a.md) a edited on A\n",
    );
    push(a.path(), repo.path());
    write(&b.path().join(MEMORY_DIR).join("n.md"), "n\n");
    write(
        &b.path().join(MEMORY_DIR).join("MEMORY.md"),
        "- [A](a.md) a\n- [N](n.md) n\n",
    );

    push(b.path(), repo.path());

    assert_eq!(
        read(&repo.path().join(MEMORY_DIR).join("MEMORY.md")),
        "- [A](a.md) a edited on A\n- [N](n.md) n\n"
    );
}

#[test]
fn an_index_heading_change_reaches_the_repo_and_the_other_machine() {
    let (repo, a, b) = two_machines_with_an_index();
    let renamed = format!("# New heading\n\n{INDEX_SEED}");
    write(&a.path().join(MEMORY_DIR).join("MEMORY.md"), &renamed);

    push(a.path(), repo.path());
    pull(b.path(), repo.path());

    assert_eq!(
        read(&repo.path().join(MEMORY_DIR).join("MEMORY.md")),
        renamed
    );
    assert_eq!(read(&b.path().join(MEMORY_DIR).join("MEMORY.md")), renamed);
}

#[test]
fn an_index_deleted_remotely_survives_here_when_edited_here_since() {
    let (repo, a, b) = two_machines_with_an_index();
    fs::remove_file(a.path().join(MEMORY_DIR).join("MEMORY.md")).unwrap();
    push(a.path(), repo.path());
    write(&b.path().join(MEMORY_DIR).join("n.md"), "n\n");
    let edited = "- [A](a.md) a\n- [N](n.md) new on B\n";
    write(&b.path().join(MEMORY_DIR).join("MEMORY.md"), edited);

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join(MEMORY_DIR).join("MEMORY.md")), edited);
}

fn drop_synced_state(claude: &Path) {
    let record_path = claude.join(".claude-code-sync-tracked.json");
    let mut record: serde_json::Value = serde_json::from_str(&read(&record_path)).unwrap();
    let fields = record.as_object_mut().unwrap();
    fields.remove("synced_hashes");
    fields.remove("synced_indexes");
    fs::write(&record_path, record.to_string()).unwrap();
}

#[test]
fn an_index_without_a_base_survives_a_remote_deletion() {
    let (repo, a, b) = two_machines_with_an_index();
    drop_synced_state(b.path());
    fs::remove_file(a.path().join(MEMORY_DIR).join("MEMORY.md")).unwrap();
    push(a.path(), repo.path());

    pull(b.path(), repo.path());

    assert_eq!(
        read(&b.path().join(MEMORY_DIR).join("MEMORY.md")),
        INDEX_SEED
    );
}

#[test]
fn a_local_edit_without_a_base_is_kept_by_a_pull() {
    let (repo, _a, b) =
        two_machines_in_sync(&[("settings.json", "v1\n"), ("skills/s/SKILL.md", "v1\n")]);
    claude_code_sync::artifacts::tracked::forget(b.path(), repo.path()).unwrap();
    write(&b.path().join("settings.json"), "edited on B\n");
    write(&b.path().join("skills/s/SKILL.md"), "edited on B\n");

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("settings.json")), "edited on B\n");
    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "edited on B\n");
}

#[test]
fn a_corrupt_record_is_set_aside_and_local_edits_survive_the_pull() {
    let (repo, _a, b) = two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n")]);
    fs::write(
        b.path().join(".claude-code-sync-tracked.json"),
        "{ truncated",
    )
    .unwrap();
    write(&b.path().join("skills/s/SKILL.md"), "edited on B\n");

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "edited on B\n");
    let set_aside: Vec<String> = fs::read_dir(b.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().to_string())
        .filter(|name| name.starts_with(".claude-code-sync-tracked.json.corrupt-"))
        .collect();
    assert_eq!(set_aside.len(), 1, "{set_aside:?}");
}

#[test]
fn a_skill_without_a_base_survives_a_remote_deletion() {
    let (repo, a, b) = two_machines_in_sync(&[
        ("skills/s/SKILL.md", "v1\n"),
        ("skills/keep/SKILL.md", "keep\n"),
    ]);
    drop_synced_state(b.path());
    fs::remove_dir_all(a.path().join("skills/s")).unwrap();
    push(a.path(), repo.path());

    pull(b.path(), repo.path());

    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "v1\n");
}

#[test]
fn a_push_keeps_a_repo_copy_only_the_other_machine_changed() {
    let (repo, a, b) = two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n")]);
    write(&a.path().join("skills/s/SKILL.md"), "edited on A\n");
    push(a.path(), repo.path());

    push(b.path(), repo.path());

    let repo_skill = repo.path().join("artifacts/skills/s/SKILL.md");
    assert_eq!(read(&repo_skill), "edited on A\n");
    pull(b.path(), repo.path());
    assert_eq!(read(&b.path().join("skills/s/SKILL.md")), "edited on A\n");
}

#[test]
fn a_push_keeps_a_repo_copy_the_other_machine_changed_and_this_one_deleted() {
    let (repo, a, b) = two_machines_in_sync(&[
        ("skills/s/SKILL.md", "v1\n"),
        ("skills/keep/SKILL.md", "keep\n"),
    ]);
    write(&a.path().join("skills/s/SKILL.md"), "edited on A\n");
    push(a.path(), repo.path());
    fs::remove_dir_all(b.path().join("skills/s")).unwrap();

    push(b.path(), repo.path());

    let repo_skill = repo.path().join("artifacts/skills/s/SKILL.md");
    assert_eq!(read(&repo_skill), "edited on A\n");
}

#[test]
fn a_pull_keeps_local_changes_made_after_it_was_planned() {
    let (repo, a, b) =
        two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n"), ("skills/d/SKILL.md", "d\n")]);
    write(&a.path().join("skills/s/SKILL.md"), "edited on A\n");
    fs::remove_dir_all(a.path().join("skills/d")).unwrap();
    write(&a.path().join("skills/n/SKILL.md"), "new on A\n");
    push(a.path(), repo.path());
    let plan = plan_pull(b.path(), repo.path(), &all_on_filter()).unwrap();
    assert_eq!(
        (
            plan.overwrites.len(),
            plan.deletes.len(),
            plan.creates.len()
        ),
        (1, 1, 1)
    );

    write(
        &b.path().join("skills/s/SKILL.md"),
        "edited on B meanwhile\n",
    );
    write(
        &b.path().join("skills/d/SKILL.md"),
        "edited on B meanwhile\n",
    );
    write(
        &b.path().join("skills/n/SKILL.md"),
        "created on B meanwhile\n",
    );
    let report = apply_pull(&plan, false).unwrap();

    assert_eq!(
        read(&b.path().join("skills/s/SKILL.md")),
        "edited on B meanwhile\n"
    );
    assert_eq!(
        read(&b.path().join("skills/d/SKILL.md")),
        "edited on B meanwhile\n"
    );
    assert_eq!(
        read(&b.path().join("skills/n/SKILL.md")),
        "created on B meanwhile\n"
    );
    let kept: usize = report.counts.iter().map(|counts| counts.skipped).sum();
    assert_eq!(kept, 3);
    assert!(report.changes.is_empty(), "{:?}", report.changes);
}

#[test]
fn a_file_a_gitignore_newly_excludes_stays_in_the_repo_and_on_other_machines() {
    let (repo, a, b) = two_machines_in_sync(&[
        ("skills/s/SKILL.md", "v1\n"),
        ("skills/s/__pycache__/stats.pyc", "bytecode\n"),
    ]);
    write(&a.path().join("skills/s/.gitignore"), "__pycache__/\n");
    write(
        &a.path().join("skills/s/__pycache__/stats.pyc"),
        "rebuilt on A\n",
    );

    push(a.path(), repo.path());
    pull(b.path(), repo.path());

    let repo_bytecode = repo.path().join("artifacts/skills/s/__pycache__/stats.pyc");
    assert_eq!(read(&repo_bytecode), "bytecode\n");
    assert_eq!(
        read(&b.path().join("skills/s/__pycache__/stats.pyc")),
        "bytecode\n"
    );
    assert_eq!(
        read(&b.path().join("skills/s/.gitignore")),
        "__pycache__/\n"
    );
}

#[test]
fn a_skill_deleted_here_stays_deleted_after_a_push_with_skills_off() {
    let (repo, _a, b) =
        two_machines_in_sync(&[("skills/s/SKILL.md", "v1\n"), ("rules/r.md", "r\n")]);
    fs::remove_dir_all(b.path().join("skills/s")).unwrap();
    let mut skills_off = all_on_filter();
    skills_off.sync_artifacts.skills = false;
    push_with(b.path(), repo.path(), &skills_off);

    pull(b.path(), repo.path());

    assert!(!b.path().join("skills/s/SKILL.md").exists());
}

#[test]
fn a_project_memory_deleted_here_stays_deleted_after_a_push_without_attachments() {
    let (repo, _a, b) = two_machines_in_sync(&[
        (&format!("{MEMORY_DIR}/MEMORY.md"), MEMORY_INDEX),
        (&format!("{MEMORY_DIR}/keep.md"), "keep\n"),
        (&format!("{MEMORY_DIR}/gone.md"), "gone\n"),
        ("skills/s/SKILL.md", "v1\n"),
    ]);
    fs::remove_file(b.path().join(MEMORY_DIR).join("gone.md")).unwrap();
    let mut without_attachments = all_on_filter();
    without_attachments.exclude_attachments = true;
    push_with(b.path(), repo.path(), &without_attachments);

    pull(b.path(), repo.path());

    assert!(!b.path().join(MEMORY_DIR).join("gone.md").exists());
}
