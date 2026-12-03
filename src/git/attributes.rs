use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::path::Path;

const SYNC_ATTRIBUTE_RULES: &[&str] = &[
    "* text=auto eol=lf",
    "*.pdf binary",
    "*.bat text eol=crlf",
    "*.cmd text eol=crlf",
    "*.jsonl merge=union",
    "MEMORY.md merge=union",
];

const TRANSCRIPT_PATHSPEC: &str = "*.jsonl";
const WHOLE_REPOSITORY_PATHSPEC: &str = ".";

pub fn renormalized_pathspec(committed: &str, staged: &str) -> Option<&'static str> {
    if committed == staged {
        return None;
    }
    let committed_lines: HashSet<&str> = committed.lines().collect();
    let staged_lines: HashSet<&str> = staged.lines().collect();
    let changed_lines: Vec<&&str> = committed_lines
        .symmetric_difference(&staged_lines)
        .collect();
    let some_line_changed = !changed_lines.is_empty();
    let only_transcript_rules_changed = some_line_changed
        && changed_lines
            .iter()
            .all(|line| names_only_transcripts(line));
    if only_transcript_rules_changed {
        return Some(TRANSCRIPT_PATHSPEC);
    }
    Some(WHOLE_REPOSITORY_PATHSPEC)
}

fn names_only_transcripts(line: &str) -> bool {
    line.split_whitespace()
        .next()
        .is_some_and(super::lfs::matches_transcripts)
}

pub fn ensure_sync_attributes(repo_path: &Path) -> Result<bool> {
    let path = repo_path.join(".gitattributes");
    let removed = remove_transcript_lfs_lines(&path)?;
    let rules: Vec<String> = SYNC_ATTRIBUTE_RULES.iter().map(|s| s.to_string()).collect();
    let added = ensure_lines(&path, &rules)?;
    Ok(removed || added)
}

fn tracks_transcripts_in_lfs(line: &str) -> bool {
    let mut fields = line.split_whitespace();
    let pattern = fields.next().unwrap_or_default();
    let matches_transcripts = super::lfs::matches_transcripts(pattern);
    matches_transcripts && fields.any(|field| field == "filter=lfs")
}

fn remove_transcript_lfs_lines(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    let content =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let kept: Vec<&str> = content
        .lines()
        .filter(|line| !tracks_transcripts_in_lfs(line))
        .collect();
    let removed_count = content.lines().count() - kept.len();
    if removed_count == 0 {
        return Ok(false);
    }
    log::warn!(
        "Removed {removed_count} Git LFS rule(s) for transcripts from {}; transcripts merge \
         line by line instead",
        path.display()
    );
    let mut rewritten = kept.join("\n");
    if !rewritten.is_empty() {
        rewritten.push('\n');
    }
    fs::write(path, rewritten).with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(true)
}

pub fn ensure_lines(path: &Path, lines: &[String]) -> Result<bool> {
    let mut content = if path.exists() {
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?
    } else {
        String::new()
    };

    let mut added = false;
    for line in lines {
        if content.lines().any(|existing| existing == line) {
            continue;
        }
        if !content.is_empty() && !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str(line);
        content.push('\n');
        added = true;
    }

    if added {
        fs::write(path, content).with_context(|| format!("Failed to write {}", path.display()))?;
    }

    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn the_sync_rules_are_written_once() {
        let repo = TempDir::new().unwrap();

        assert!(ensure_sync_attributes(repo.path()).unwrap());
        let written = fs::read_to_string(repo.path().join(".gitattributes")).unwrap();
        assert!(written.contains("* text=auto eol=lf"));
        assert!(written.contains("*.jsonl merge=union"));
        assert!(written.contains("MEMORY.md merge=union"));

        assert!(
            !ensure_sync_attributes(repo.path()).unwrap(),
            "a second run has nothing to add"
        );
        assert_eq!(
            fs::read_to_string(repo.path().join(".gitattributes")).unwrap(),
            written
        );
    }

    #[test]
    fn rules_are_added_beside_what_is_already_there() {
        let repo = TempDir::new().unwrap();
        let attributes = repo.path().join(".gitattributes");
        fs::write(&attributes, "*.png filter=lfs diff=lfs merge=lfs -text").unwrap();

        assert!(ensure_sync_attributes(repo.path()).unwrap());

        let written = fs::read_to_string(&attributes).unwrap();
        assert!(written.starts_with("*.png filter=lfs"));
        assert!(written.contains("*.jsonl merge=union"));
    }

    #[test]
    fn an_earlier_lfs_rule_for_transcripts_is_removed() {
        let repo = TempDir::new().unwrap();
        let attributes = repo.path().join(".gitattributes");
        fs::write(
            &attributes,
            "*.jsonl merge=union\n\
             *.jsonl filter=lfs diff=lfs merge=lfs -text\n\
             *.png filter=lfs diff=lfs merge=lfs -text\n",
        )
        .unwrap();

        assert!(ensure_sync_attributes(repo.path()).unwrap());

        let written = fs::read_to_string(&attributes).unwrap();
        assert!(!written.contains("*.jsonl filter=lfs"), "{written}");
        assert!(written.contains("*.png filter=lfs diff=lfs merge=lfs -text"));
        assert!(written.contains("*.jsonl merge=union"));
    }
}
