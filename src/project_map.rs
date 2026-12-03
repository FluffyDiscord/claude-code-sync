use anyhow::{bail, Context, Result};
use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::filter::FilterConfig;
use crate::sync::discovery::{extract_project_name, find_local_project_by_name};

pub type ProjectMap = BTreeMap<String, PathBuf>;

pub fn encode_project_path(path: &Path) -> String {
    path.to_string_lossy()
        .encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(byte) if byte.is_ascii_alphanumeric() => byte as char,
            _ => '-',
        })
        .collect()
}

pub fn normalize_project_path(path: &Path) -> PathBuf {
    path.components().collect()
}

pub fn validate(map: &ProjectMap) -> Result<()> {
    for (id, path) in map {
        if id.is_empty() || id.contains('/') || id.contains('\\') || id == "." || id == ".." {
            bail!("project_map id {id:?} must be a plain directory name");
        }
        if !path.is_absolute() {
            bail!(
                "project_map entry {id:?} must be an absolute path, got {}",
                path.display()
            );
        }
        if normalize_project_path(path).to_string_lossy() != path.to_string_lossy() {
            bail!(
                "project_map entry {id:?} must be written exactly as the project's path, got {} \
                 (try {})",
                path.display(),
                normalize_project_path(path).display()
            );
        }
    }
    ensure_no_encoding_collisions(map)
}

pub fn add_mapping(map: &mut ProjectMap, entry: &str) -> Result<()> {
    let (explicit_id, raw_path) = match entry.split_once('=') {
        Some((id, path)) if !id.contains('/') => (Some(id.trim()), path),
        _ => (None, entry),
    };
    let path = normalize_project_path(Path::new(raw_path.trim()));
    let id = match explicit_id {
        Some(id) => id.to_string(),
        None => {
            let Some(folder_name) = path.file_name() else {
                bail!(
                    "{entry:?} has no folder name to use as an id; use --map-project <id>=<path>"
                );
            };
            folder_name.to_string_lossy().into_owned()
        }
    };

    if let Some(existing) = map.get(&id) {
        if *existing != path {
            bail!(
                "project_map id {id:?} already maps to {}; pick another id: \
                 --map-project <id>={}, or --unmap-project {id} first",
                existing.display(),
                path.display()
            );
        }
    }
    map.insert(id, path);
    Ok(())
}

pub fn ensure_no_encoding_collisions(map: &ProjectMap) -> Result<()> {
    let mut seen: BTreeMap<String, &String> = BTreeMap::new();
    for (id, path) in map {
        let encoded = encode_project_path(path);
        if let Some(previous) = seen.insert(encoded.clone(), id) {
            bail!("project_map entries {previous:?} and {id:?} both encode to {encoded:?}");
        }
    }
    Ok(())
}

pub fn canonical_id(map: &ProjectMap, encoded_dir: &str) -> Option<String> {
    map.iter()
        .find(|(_, path)| encode_project_path(path) == encoded_dir)
        .map(|(id, _)| id.clone())
}

pub fn is_synced(filter: &FilterConfig, project_dir_name: &str) -> bool {
    if !filter.mapped_projects_only {
        return true;
    }
    let is_mapped_id = filter.project_map.contains_key(project_dir_name);
    if is_mapped_id {
        return true;
    }
    canonical_id(&filter.project_map, project_dir_name).is_some()
}

pub fn is_synced_path(filter: &FilterConfig, relative: &Path) -> bool {
    if !filter.mapped_projects_only {
        return true;
    }
    match split_project_path(relative) {
        Some((project, _)) => is_synced(filter, project),
        None => false,
    }
}

pub fn is_pushed_from_here(filter: &FilterConfig, encoded_dir: &str, encoded_home: &str) -> bool {
    if !filter.mapped_projects_only {
        return true;
    }
    let is_mapped = canonical_id(&filter.project_map, encoded_dir).is_some();
    if is_mapped {
        return true;
    }
    !names_another_machine(encoded_dir, encoded_home)
}

fn names_another_machine(encoded_dir: &str, encoded_home: &str) -> bool {
    let encoded_dir = encoded_dir.to_ascii_lowercase();
    let encoded_home = encoded_home.to_ascii_lowercase();
    let is_this_home = encoded_dir == encoded_home;
    let is_under_this_home = encoded_dir.starts_with(&format!("{encoded_home}-"));
    if is_this_home || is_under_this_home {
        return false;
    }
    let names_a_windows_share = encoded_dir.starts_with("--");
    if names_a_windows_share {
        return !cfg!(windows);
    }
    let names_a_windows_drive = names_windows_drive(&encoded_dir);
    let names_a_home = encoded_dir.starts_with("-home-")
        || encoded_dir.starts_with("-users-")
        || (names_a_windows_drive && encoded_dir[3..].starts_with("users-"));
    if names_a_home {
        return true;
    }
    names_a_windows_drive != cfg!(windows)
}

fn names_windows_drive(encoded_dir: &str) -> bool {
    let bytes = encoded_dir.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b'-' && bytes[2] == b'-'
}

pub fn checkout_directories(filter: &FilterConfig, local_projects_dir: &Path) -> Vec<String> {
    let mut project_dirs = Vec::new();
    for (id, path) in &filter.project_map {
        project_dirs.push(id.clone());
        project_dirs.push(encode_project_path(path));
    }
    let local_entries = std::fs::read_dir(local_projects_dir).into_iter().flatten();
    for entry in local_entries.filter_map(|entry| entry.ok()) {
        let is_project = entry.path().is_dir();
        if !is_project {
            continue;
        }
        let file_name = entry.file_name();
        let Some(encoded) = file_name.to_str() else {
            continue;
        };
        project_dirs.push(repo_dir_name_in(filter, local_projects_dir, encoded));
    }

    let mut directories = vec![crate::artifacts::registry::ARTIFACTS_SUBDIR.to_string()];
    for project_dir in project_dirs {
        let repo_path = Path::new(&filter.sync_subdirectory).join(project_dir);
        let directory = slash_separated(&repo_path);
        let is_listed = directories.contains(&directory);
        if !is_listed {
            directories.push(directory);
        }
    }
    directories
}

pub fn pending_mapped_moves(
    filter: &FilterConfig,
    repo_projects_dir: &Path,
) -> Vec<(String, String)> {
    let mut moves = Vec::new();
    for (id, path) in &filter.project_map {
        let encoded = encode_project_path(path);
        if encoded == *id {
            continue;
        }
        let has_encoded_copy = repo_projects_dir.join(&encoded).is_dir();
        if !has_encoded_copy {
            continue;
        }
        moves.push((encoded, id.clone()));
    }
    moves
}

pub fn move_into_mapped_ids(
    filter: &FilterConfig,
    repo_projects_dir: &Path,
) -> Result<Vec<(String, String)>> {
    let moves = pending_mapped_moves(filter, repo_projects_dir);
    for (encoded, id) in &moves {
        let encoded_dir = repo_projects_dir.join(encoded);
        move_files(&encoded_dir, &repo_projects_dir.join(id))?;
        std::fs::remove_dir_all(&encoded_dir)
            .with_context(|| format!("Failed to remove {}", encoded_dir.display()))?;
    }
    Ok(moves)
}

fn move_files(from: &Path, to: &Path) -> Result<()> {
    let encoded_dir_name = from.file_name().unwrap_or_default().to_string_lossy();
    for entry in walkdir::WalkDir::new(from) {
        let entry = entry?;
        let is_file = entry.file_type().is_file();
        if !is_file {
            continue;
        }
        let target = to.join(entry.path().strip_prefix(from)?);
        let id_copy_exists = target.exists();
        if id_copy_exists {
            merge_into_id_copy(entry.path(), &target, &encoded_dir_name)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(entry.path(), &target)
            .with_context(|| format!("Failed to move {}", entry.path().display()))?;
    }
    Ok(())
}

fn merge_into_id_copy(encoded_copy: &Path, id_copy: &Path, encoded_dir_name: &str) -> Result<()> {
    let encoded_bytes = std::fs::read(encoded_copy)
        .with_context(|| format!("Failed to read {}", encoded_copy.display()))?;
    let id_bytes =
        std::fs::read(id_copy).with_context(|| format!("Failed to read {}", id_copy.display()))?;
    if encoded_bytes == id_bytes {
        return Ok(());
    }
    let is_transcript = encoded_copy.extension().is_some_and(|ext| ext == "jsonl");
    if is_transcript {
        return append_missing_entries(encoded_copy, &encoded_bytes, id_copy, &id_bytes);
    }
    let is_memory_index = crate::artifacts::memory_index::is_memory_index(id_copy);
    if is_memory_index {
        return merge_memory_indexes(&encoded_bytes, id_copy, &id_bytes);
    }
    keep_beside_id_copy(encoded_copy, id_copy, encoded_dir_name)
}

fn merge_memory_indexes(encoded_bytes: &[u8], id_copy: &Path, id_bytes: &[u8]) -> Result<()> {
    use crate::artifacts::memory_index::merge_memory_index;

    let (union_with_id_entries, _) = merge_memory_index(encoded_bytes, id_bytes);
    let (merged, _) = merge_memory_index(id_bytes, &union_with_id_entries);
    std::fs::write(id_copy, merged)
        .with_context(|| format!("Failed to write {}", id_copy.display()))
}

fn keep_beside_id_copy(encoded_copy: &Path, id_copy: &Path, encoded_dir_name: &str) -> Result<()> {
    let stem = id_copy.file_stem().unwrap_or_default().to_string_lossy();
    let beside_name = match id_copy.extension() {
        Some(ext) => format!("{stem}.from-{encoded_dir_name}.{}", ext.to_string_lossy()),
        None => format!("{stem}.from-{encoded_dir_name}"),
    };
    let beside = id_copy.with_file_name(beside_name);
    std::fs::rename(encoded_copy, &beside)
        .with_context(|| format!("Failed to move {}", encoded_copy.display()))?;
    log::warn!(
        "{} differs from {}; kept it as {}",
        encoded_copy.display(),
        id_copy.display(),
        beside.display()
    );
    Ok(())
}

fn append_missing_entries(
    encoded_copy: &Path,
    encoded_bytes: &[u8],
    id_copy: &Path,
    id_bytes: &[u8],
) -> Result<()> {
    let mut known: HashSet<EntryKey> = transcript_lines(id_bytes).map(entry_key).collect();
    let missing: Vec<&[u8]> = transcript_lines(encoded_bytes)
        .filter(|line| known.insert(entry_key(line)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }

    let mut appended = Vec::new();
    let id_copy_ends_mid_line = id_bytes.last().is_some_and(|last| *last != b'\n');
    if id_copy_ends_mid_line {
        appended.push(b'\n');
    }
    for line in missing {
        appended.extend_from_slice(line);
        appended.push(b'\n');
    }
    std::fs::OpenOptions::new()
        .append(true)
        .open(id_copy)
        .and_then(|mut file| file.write_all(&appended))
        .with_context(|| {
            format!(
                "Failed to merge {} into {}",
                encoded_copy.display(),
                id_copy.display()
            )
        })
}

#[derive(PartialEq, Eq, Hash)]
enum EntryKey<'a> {
    Uuid(String),
    Line(&'a [u8]),
}

fn transcript_lines(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
}

fn entry_key(line: &[u8]) -> EntryKey<'_> {
    let uuid = serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .and_then(|entry| entry.get("uuid")?.as_str().map(str::to_string));
    match uuid {
        Some(uuid) => EntryKey::Uuid(uuid),
        None => EntryKey::Line(line),
    }
}

fn slash_separated(path: &Path) -> String {
    let parts: Vec<String> = path
        .components()
        .filter(|part| *part != std::path::Component::CurDir)
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    parts.join("/")
}

pub fn repo_dir_name(filter: &FilterConfig, encoded_dir: &str) -> String {
    if let Some(id) = canonical_id(&filter.project_map, encoded_dir) {
        return id;
    }
    if filter.use_project_name_only {
        return extract_project_name(encoded_dir).to_string();
    }
    encoded_dir.to_string()
}

pub fn repo_dir_name_in(filter: &FilterConfig, projects_dir: &Path, encoded_dir: &str) -> String {
    if filter.use_project_name_only && canonical_id(&filter.project_map, encoded_dir).is_none() {
        if let Some(name) = project_name_from_transcripts(&projects_dir.join(encoded_dir)) {
            return name;
        }
    }
    repo_dir_name(filter, encoded_dir)
}

fn project_name_from_transcripts(project_dir: &Path) -> Option<String> {
    use std::io::BufRead;

    let mut transcripts: Vec<PathBuf> = std::fs::read_dir(project_dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e == "jsonl"))
        .collect();
    transcripts.sort();

    for transcript in transcripts {
        let Ok(file) = std::fs::File::open(&transcript) else {
            continue;
        };
        for line in std::io::BufReader::new(file).lines().map_while(|l| l.ok()) {
            let Ok(entry) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if let Some(name) = entry
                .get("cwd")
                .and_then(|cwd| cwd.as_str())
                .and_then(|cwd| Path::new(cwd).file_name())
                .and_then(|name| name.to_str())
            {
                return Some(name.to_string());
            }
        }
    }
    None
}

pub fn local_project_dir(
    filter: &FilterConfig,
    projects_dir: &Path,
    repo_dir_name: &str,
) -> Option<PathBuf> {
    if let Some(path) = filter.project_map.get(repo_dir_name) {
        return Some(projects_dir.join(encode_project_path(path)));
    }
    if filter.use_project_name_only {
        return find_local_project_by_name(projects_dir, repo_dir_name);
    }
    let candidate = projects_dir.join(repo_dir_name);
    if candidate.is_dir() || is_encoded_project_path(repo_dir_name) {
        return Some(candidate);
    }
    None
}

pub type SkippedByProject = BTreeMap<String, Vec<PathBuf>>;

pub fn split_project_path(relative: &Path) -> Option<(&str, &Path)> {
    let mut parts = relative.components();
    let project = parts.next()?.as_os_str().to_str()?;
    let inside_project = parts.as_path();
    if inside_project.as_os_str().is_empty() {
        return None;
    }
    Some((project, inside_project))
}

pub fn merge_skipped(into: &mut SkippedByProject, more: &SkippedByProject) {
    for (project, files) in more {
        into.entry(project.clone())
            .or_default()
            .extend(files.iter().cloned());
    }
}

const MAPPING_REMEDY: &str = "Map each one: claude-code-sync config --map-project <id>=<path>.";

const PROJECT_HEADER: &str = "Project";

const FILES_HEADER: &str = "Files";

pub fn skipped_project_warnings(skipped: &SkippedByProject, each_file: bool) -> Vec<String> {
    if skipped.is_empty() {
        return Vec::new();
    }

    if each_file {
        let mut lines: Vec<String> = skipped
            .iter()
            .flat_map(|(project, files)| {
                files.iter().map(move |file| {
                    format!(
                        "Skipping {} (no local project for '{project}')",
                        file.display()
                    )
                })
            })
            .collect();
        lines.push(MAPPING_REMEDY.to_string());
        return lines;
    }

    let total_files: usize = skipped.values().map(Vec::len).sum();
    let project_width = skipped
        .keys()
        .map(|project| project.chars().count())
        .chain([PROJECT_HEADER.len()])
        .max()
        .unwrap_or_default();
    let files_width = FILES_HEADER.len().max(total_files.to_string().len());

    let mut lines = vec![
        format!("Skipped {total_files} file(s) with no local project:"),
        format!("  {PROJECT_HEADER:<project_width$}  {FILES_HEADER:>files_width$}"),
    ];
    for (project, files) in skipped {
        lines.push(format!(
            "  {project:<project_width$}  {:>files_width$}",
            files.len()
        ));
    }
    lines.push(MAPPING_REMEDY.to_string());
    lines.push(
        "A line per file: claude-code-sync config --warn-each-skipped-file true.".to_string(),
    );

    vec![lines.join("\n")]
}

fn is_encoded_project_path(name: &str) -> bool {
    name.starts_with('-') || name.get(1..3) == Some("--")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped(entries: &[(&str, &str)]) -> FilterConfig {
        FilterConfig {
            project_map: entries
                .iter()
                .map(|(id, path)| ((*id).to_string(), PathBuf::from(path)))
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn encodes_every_non_alphanumeric_unit_as_a_dash() {
        assert_eq!(
            encode_project_path(Path::new("/home/user/.config-dir")),
            "-home-user--config-dir"
        );
        assert_eq!(
            encode_project_path(Path::new("/home/username/projects/site.example")),
            "-home-username-projects-site-example"
        );
    }

    #[test]
    fn encodes_by_utf16_unit_not_by_byte() {
        assert_eq!(encode_project_path(Path::new("a-\u{17e}_b")), "a---b");
    }

    #[test]
    fn mapped_project_uses_its_canonical_id_in_the_repo() {
        let filter = mapped(&[("shop", "/home/user/projects/shop-web")]);
        let encoded = "-home-user-projects-shop-web";
        assert_eq!(repo_dir_name(&filter, encoded), "shop");
    }

    #[test]
    fn mapped_id_resolves_to_this_machines_path_even_when_renamed() {
        let filter = mapped(&[("shop", "/home/username/work/shop")]);
        let projects = PathBuf::from("/home/username/.claude/projects");
        assert_eq!(
            local_project_dir(&filter, &projects, "shop"),
            Some(projects.join("-home-username-work-shop"))
        );
    }

    #[test]
    fn unmapped_project_keeps_the_encoded_directory() {
        let filter = FilterConfig::default();
        let encoded = "-home-user-projects-other";
        assert_eq!(repo_dir_name(&filter, encoded), encoded);
        let projects = PathBuf::from("/home/user/.claude/projects");
        assert_eq!(
            local_project_dir(&filter, &projects, encoded),
            Some(projects.join(encoded))
        );
    }

    #[test]
    fn unmapped_project_still_falls_back_to_name_only() {
        let filter = FilterConfig {
            use_project_name_only: true,
            ..Default::default()
        };
        assert_eq!(repo_dir_name(&filter, "-home-user-work-myapp"), "myapp");
    }

    #[test]
    fn name_only_files_attachments_under_the_same_name_as_sessions() {
        let projects = tempfile::TempDir::new().unwrap();
        let encoded = "-home-user-shop-web";
        std::fs::create_dir_all(projects.path().join(encoded).join("memory")).unwrap();
        std::fs::write(
            projects.path().join(encoded).join("s1.jsonl"),
            "{\"type\":\"summary\"}\n{\"type\":\"user\",\"cwd\":\"/home/user/shop-web\"}\n",
        )
        .unwrap();
        let filter = FilterConfig {
            use_project_name_only: true,
            ..Default::default()
        };

        assert_eq!(
            repo_dir_name_in(&filter, projects.path(), encoded),
            "shop-web",
            "the folder name, not its last dash-separated piece"
        );
        assert_eq!(
            repo_dir_name_in(&filter, projects.path(), "-home-user-no-transcripts"),
            "transcripts",
            "without a transcript it falls back to the old guess"
        );
    }

    #[test]
    fn the_map_wins_over_name_only_so_two_checkouts_stay_apart() {
        let mut filter = mapped(&[("work-myapp", "/home/user/work/myapp")]);
        filter.use_project_name_only = true;
        assert_eq!(
            repo_dir_name(&filter, "-home-user-work-myapp"),
            "work-myapp"
        );
        assert_eq!(repo_dir_name(&filter, "-home-user-personal-myapp"), "myapp");
    }

    #[test]
    fn an_id_that_is_not_a_plain_directory_name_is_refused() {
        for bad in ["../escape", "nested/id", "", "."] {
            let map: ProjectMap = [(bad.to_string(), PathBuf::from("/home/user/app"))]
                .into_iter()
                .collect();
            assert!(validate(&map).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn a_path_spelled_differently_from_the_encoded_one_is_refused() {
        let map: ProjectMap = [("app".to_string(), PathBuf::from("/home/user/work/app/"))]
            .into_iter()
            .collect();
        assert!(
            validate(&map).is_err(),
            "a trailing slash encodes differently"
        );
        assert_eq!(
            normalize_project_path(Path::new("/home/user/work/app/")),
            PathBuf::from("/home/user/work/app")
        );
    }

    #[test]
    fn another_machines_canonical_id_has_no_destination_here() {
        let filter = FilterConfig::default();
        let projects = PathBuf::from("/home/user/.claude/projects");

        for id in ["app", "a-b", "work-myapp"] {
            assert_eq!(local_project_dir(&filter, &projects, id), None, "{id}");
        }
        for encoded in ["-home-user-app", "-x", "C--src-app"] {
            assert_eq!(
                local_project_dir(&filter, &projects, encoded),
                Some(projects.join(encoded)),
                "{encoded}"
            );
        }
    }

    #[test]
    fn the_checkout_holds_artifacts_mapped_projects_and_this_machines_projects() {
        let mut filter = mapped(&[("shop", "/home/user/work/shop")]);
        filter.sync_subdirectory = "history/projects".to_string();
        let local = tempfile::TempDir::new().unwrap();
        for project in ["-home-user-work-shop", "-home-user-other"] {
            std::fs::create_dir(local.path().join(project)).unwrap();
        }

        assert_eq!(
            checkout_directories(&filter, local.path()),
            [
                "artifacts",
                "history/projects/shop",
                "history/projects/-home-user-work-shop",
                "history/projects/-home-user-other"
            ]
        );
    }

    #[test]
    fn mapped_projects_only_syncs_a_mapped_project_by_id_or_encoded_path() {
        let mut filter = mapped(&[("shop", "/home/user/work/shop")]);
        assert!(filter.mapped_projects_only, "on by default");

        assert!(is_synced(&filter, "shop"));
        assert!(is_synced(&filter, "-home-user-work-shop"));
        assert!(!is_synced(&filter, "-home-user-work-other"));
        assert!(!is_synced(&filter, "other"));
        assert!(
            !is_synced_path(&filter, Path::new("stray.jsonl")),
            "a file beside the projects belongs to none"
        );

        filter.mapped_projects_only = false;

        assert!(is_synced(&filter, "-home-user-work-other"));
    }

    #[test]
    fn a_project_directory_this_machine_already_has_is_a_destination() {
        let projects = tempfile::tempdir().unwrap();
        std::fs::create_dir(projects.path().join("app")).unwrap();

        assert_eq!(
            local_project_dir(&FilterConfig::default(), projects.path(), "app"),
            Some(projects.path().join("app")),
            "an existing directory is one Claude Code reads, whatever its name"
        );
    }

    #[test]
    fn a_relative_project_path_is_refused() {
        let map: ProjectMap = [("app".to_string(), PathBuf::from("work/app"))]
            .into_iter()
            .collect();
        assert!(validate(&map).is_err());
    }

    fn skipped(entries: &[(&str, &[&str])]) -> SkippedByProject {
        entries
            .iter()
            .map(|(project, files)| {
                let paths = files.iter().map(PathBuf::from).collect();
                ((*project).to_string(), paths)
            })
            .collect()
    }

    #[test]
    fn every_miss_is_combined_into_one_warning() {
        let misses = skipped(&[
            (
                "shop",
                &["/repo/projects/shop/a.png", "/repo/projects/shop/b.png"],
            ),
            ("blog", &["/repo/projects/blog/c.png"]),
        ]);

        let lines = skipped_project_warnings(&misses, false);

        assert_eq!(
            lines.len(),
            1,
            "one warning, however many files were missed"
        );
        assert!(lines[0].contains("Skipped 3 file(s)"));
        assert!(has_row(&lines[0], "blog", "1"));
        assert!(has_row(&lines[0], "shop", "2"));
        assert!(
            lines[0].contains("--map-project"),
            "the remedy stays visible"
        );
    }

    #[test]
    fn each_file_gets_its_own_warning_when_asked() {
        let misses = skipped(&[
            (
                "shop",
                &["/repo/projects/shop/a.png", "/repo/projects/shop/b.png"],
            ),
            ("blog", &["/repo/projects/blog/c.png"]),
        ]);

        let lines = skipped_project_warnings(&misses, true);

        assert_eq!(lines.len(), 4, "one line per skipped file, plus the remedy");
        assert_eq!(
            lines[0],
            "Skipping /repo/projects/blog/c.png (no local project for 'blog')"
        );
        assert!(
            lines[3].contains("--map-project"),
            "the remedy stays visible in per-file mode too"
        );
    }

    #[test]
    fn a_projects_sessions_and_attachments_share_one_warning() {
        let mut skipped_sessions = skipped(&[("shop", &["/repo/projects/shop/sess-1.jsonl"])]);
        let skipped_attachments = skipped(&[("shop", &["/repo/projects/shop/diagram.png"])]);

        merge_skipped(&mut skipped_sessions, &skipped_attachments);
        let lines = skipped_project_warnings(&skipped_sessions, false);

        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("Skipped 2 file(s)"));
        assert!(has_row(&lines[0], "shop", "2"), "named once, counted twice");
    }

    fn has_row(table: &str, project: &str, files: &str) -> bool {
        table
            .lines()
            .any(|row| row.split_whitespace().eq([project, files]))
    }

    #[test]
    fn nothing_skipped_warns_about_nothing() {
        let nothing = SkippedByProject::new();

        assert!(skipped_project_warnings(&nothing, false).is_empty());
        assert!(skipped_project_warnings(&nothing, true).is_empty());
    }

    #[test]
    fn a_bare_path_is_mapped_under_its_folder_name() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, "/home/user/work/shop-web/").unwrap();
        assert_eq!(
            map.get("shop-web"),
            Some(&PathBuf::from("/home/user/work/shop-web"))
        );
    }

    #[test]
    fn an_explicit_id_still_wins_over_the_folder_name() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, " shop = /home/user/work/shop-web").unwrap();
        assert_eq!(
            map.get("shop"),
            Some(&PathBuf::from("/home/user/work/shop-web"))
        );
    }

    #[test]
    fn an_id_already_mapped_elsewhere_is_refused() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, "/home/user/work/app").unwrap();

        let error = add_mapping(&mut map, "/home/user/personal/app").unwrap_err();

        assert!(error.to_string().contains("pick another id"), "{error}");
        assert_eq!(
            map.get("app"),
            Some(&PathBuf::from("/home/user/work/app")),
            "the first mapping is kept"
        );
    }

    #[test]
    fn a_second_checkout_with_the_same_folder_name_takes_its_own_id() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, "/home/user/work/app").unwrap();
        add_mapping(&mut map, "personal-app=/home/user/personal/app").unwrap();
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn a_bare_path_containing_an_equals_sign_is_a_path() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, "/home/user/a=b").unwrap();
        assert_eq!(map.get("a=b"), Some(&PathBuf::from("/home/user/a=b")));
    }

    #[test]
    fn mapping_the_same_path_again_is_accepted() {
        let mut map = ProjectMap::new();
        add_mapping(&mut map, "/home/user/work/app").unwrap();
        add_mapping(&mut map, "app=/home/user/work/app").unwrap();
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn a_path_without_a_folder_name_needs_an_explicit_id() {
        let mut map = ProjectMap::new();
        let error = add_mapping(&mut map, "/").unwrap_err();
        assert!(error.to_string().contains("no folder name"), "{error}");
    }

    fn repo_with_both_copies(id_copy: &str, encoded_copy: &str) -> (tempfile::TempDir, PathBuf) {
        repo_with_both_copies_of("s1.jsonl", id_copy, encoded_copy)
    }

    fn repo_with_both_copies_of(
        file: &str,
        id_copy: &str,
        encoded_copy: &str,
    ) -> (tempfile::TempDir, PathBuf) {
        let repo = tempfile::TempDir::new().unwrap();
        let id_file = repo.path().join("shop").join(file);
        let encoded_file = repo.path().join("-home-user-work-shop").join(file);
        std::fs::create_dir_all(id_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(encoded_file.parent().unwrap()).unwrap();
        std::fs::write(&id_file, id_copy).unwrap();
        std::fs::write(&encoded_file, encoded_copy).unwrap();
        (repo, id_file)
    }

    #[test]
    fn a_differing_memory_index_is_merged_with_the_id_copys_entries_winning() {
        let (repo, id_copy) = repo_with_both_copies_of(
            "memory/MEMORY.md",
            "# Memory\n- [Shared](shared.md) — id version\n- [Id only](id.md) — kept\n",
            "# Memory\n- [Shared](shared.md) — encoded version\n- [Other machine](other.md) — new\n",
        );
        let filter = mapped(&[("shop", "/home/user/work/shop")]);

        move_into_mapped_ids(&filter, repo.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&id_copy).unwrap(),
            "# Memory\n- [Shared](shared.md) — id version\n- [Id only](id.md) — kept\n\
             - [Other machine](other.md) — new\n"
        );
        assert!(!repo.path().join("-home-user-work-shop").exists());
    }

    #[test]
    fn a_differing_other_file_is_kept_beside_the_id_copy() {
        let (repo, id_copy) =
            repo_with_both_copies_of("memory/notes.md", "id notes\n", "other machine notes\n");
        let filter = mapped(&[("shop", "/home/user/work/shop")]);

        move_into_mapped_ids(&filter, repo.path()).unwrap();

        assert_eq!(std::fs::read_to_string(&id_copy).unwrap(), "id notes\n");
        assert_eq!(
            std::fs::read_to_string(id_copy.with_file_name("notes.from--home-user-work-shop.md"))
                .unwrap(),
            "other machine notes\n"
        );
        assert!(!repo.path().join("-home-user-work-shop").exists());
    }

    #[test]
    fn a_differing_encoded_copy_is_merged_into_the_id_copy_before_removal() {
        let first = r#"{"type":"user","uuid":"1","message":{"text":"a"}}"#;
        let second = r#"{"type":"assistant","uuid":"2","message":{"text":"b"}}"#;
        let edited_second = r#"{"type":"assistant","uuid":"2","message":{"text":"b"} }"#;
        let third = r#"{"type":"user","uuid":"3","message":{"text":"c"}}"#;
        let fourth = r#"{"type":"assistant", "uuid":"4","message":{"text":"d"}}"#;
        let (repo, id_copy) = repo_with_both_copies(
            &format!("{first}\n{second}"),
            &format!("{first}\n{edited_second}\n{third}\n{fourth}\n"),
        );
        let filter = mapped(&[("shop", "/home/user/work/shop")]);

        move_into_mapped_ids(&filter, repo.path()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&id_copy).unwrap(),
            format!("{first}\n{second}\n{third}\n{fourth}\n"),
            "the id copy's lines first, then the other machine's new entries verbatim"
        );
        assert!(!repo.path().join("-home-user-work-shop").exists());
    }

    #[test]
    fn an_identical_encoded_copy_is_just_removed() {
        let transcript = "{\"type\":\"user\",\"uuid\":\"1\"}\n";
        let (repo, id_copy) = repo_with_both_copies(transcript, transcript);
        let filter = mapped(&[("shop", "/home/user/work/shop")]);

        move_into_mapped_ids(&filter, repo.path()).unwrap();

        assert_eq!(std::fs::read_to_string(&id_copy).unwrap(), transcript);
        assert!(!repo.path().join("-home-user-work-shop").exists());
    }

    #[test]
    fn colliding_ids_are_refused() {
        let map: ProjectMap = [
            ("one".to_string(), PathBuf::from("/home/user/app")),
            ("two".to_string(), PathBuf::from("/home/user/app")),
        ]
        .into_iter()
        .collect();
        assert!(ensure_no_encoding_collisions(&map).is_err());
        assert!(ensure_no_encoding_collisions(&ProjectMap::new()).is_ok());
    }
}
