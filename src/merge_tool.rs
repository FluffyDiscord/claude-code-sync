use anyhow::{Context, Result};
use inquire::Select;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use crate::git::{ConflictChoice, ConflictedFile};

#[derive(Debug, PartialEq, Eq)]
pub enum Resolution {
    Written(Vec<u8>),
    Abandoned,
}

const TAKE_REMOTE: &str = "remote";
const KEEP_LOCAL: &str = "local";
const MERGE_EXTERNALLY: &str = "merge";
const STOP_THE_PULL: &str = "stop";
const QUOTE_CHARACTERS: [char; 2] = ['"', '\''];

pub fn resolve_overwrite(
    merge_tool: &str,
    prefer_merge_tool: bool,
    question: &str,
    local_path: &Path,
    remote_bytes: &[u8],
) -> Result<Option<Vec<u8>>> {
    let mut options = vec![TAKE_REMOTE, KEEP_LOCAL];
    if has_merge_tool(merge_tool) {
        options.push(MERGE_EXTERNALLY);
    }

    let choice = ask(question, options, prefer_merge_tool, KEEP_LOCAL);

    match choice {
        TAKE_REMOTE => Ok(Some(remote_bytes.to_vec())),
        MERGE_EXTERNALLY => {
            let local_bytes = std::fs::read(local_path)
                .with_context(|| format!("Failed to read {}", local_path.display()))?;
            let no_recorded_ancestor: &[u8] = b"";
            let resolution = merge(
                merge_tool,
                local_path,
                &local_bytes,
                remote_bytes,
                no_recorded_ancestor,
                configured_timeout(),
            )?;
            match resolution {
                Resolution::Written(merged) => Ok(Some(merged)),
                Resolution::Abandoned => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

pub fn resolve_conflict(
    merge_tool: &str,
    prefer_merge_tool: bool,
    file: &ConflictedFile,
) -> Result<ConflictChoice> {
    let mut options = vec![TAKE_REMOTE, KEEP_LOCAL];
    let both_machines_have_it = file.local.is_some() && file.remote.is_some();
    if both_machines_have_it && has_merge_tool(merge_tool) {
        options.push(MERGE_EXTERNALLY);
    }
    options.push(STOP_THE_PULL);

    let question = format!("'{}' {}:", file.path, describe_conflict(file));
    let choice = ask(&question, options, prefer_merge_tool, STOP_THE_PULL);

    match choice {
        KEEP_LOCAL => Ok(ConflictChoice::KeepLocal),
        TAKE_REMOTE => Ok(ConflictChoice::TakeRemote),
        MERGE_EXTERNALLY => {
            let resolution = merge(
                merge_tool,
                Path::new(&file.path),
                file.local.as_deref().unwrap_or_default(),
                file.remote.as_deref().unwrap_or_default(),
                file.base.as_deref().unwrap_or_default(),
                configured_timeout(),
            )?;
            match resolution {
                Resolution::Written(merged) => Ok(ConflictChoice::WriteMerged(merged)),
                Resolution::Abandoned => Ok(ConflictChoice::AbortMerge),
            }
        }
        _ => Ok(ConflictChoice::AbortMerge),
    }
}

pub fn has_merge_tool(merge_tool: &str) -> bool {
    !merge_tool.trim().is_empty()
}

pub fn describe_starting_option(prefer_merge_tool: bool, has_merge_tool: bool) -> String {
    let when_merge_is_offered = pick_starting_option(prefer_merge_tool, has_merge_tool);
    let when_merge_is_not_offered = pick_starting_option(prefer_merge_tool, false);
    let is_always_the_same = when_merge_is_offered == when_merge_is_not_offered;
    if is_always_the_same {
        return when_merge_is_offered.to_string();
    }
    format!("{when_merge_is_offered} when it's offered, otherwise {when_merge_is_not_offered}")
}

fn pick_starting_option(prefer_merge_tool: bool, offers_merge: bool) -> &'static str {
    let starts_on_merge = prefer_merge_tool && offers_merge;
    if starts_on_merge {
        MERGE_EXTERNALLY
    } else {
        KEEP_LOCAL
    }
}

fn describe_conflict(file: &ConflictedFile) -> &'static str {
    match (&file.local, &file.remote) {
        (None, None) => "renamed on both sides",
        (None, _) => "deleted locally, changed remotely",
        (_, None) => "changed locally, deleted remotely",
        _ => "changed on both sides",
    }
}

fn ask(
    question: &str,
    options: Vec<&'static str>,
    prefer_merge_tool: bool,
    fallback: &'static str,
) -> &'static str {
    let offers_merge = options.contains(&MERGE_EXTERNALLY);
    let first_choice = pick_starting_option(prefer_merge_tool, offers_merge);
    let starting_cursor = options
        .iter()
        .position(|option| *option == first_choice)
        .unwrap_or_default();

    Select::new(question, options)
        .with_starting_cursor(starting_cursor)
        .prompt()
        .unwrap_or(fallback)
}

pub fn merge(
    merge_tool: &str,
    path: &Path,
    local_bytes: &[u8],
    remote_bytes: &[u8],
    base_bytes: &[u8],
    timeout: Duration,
) -> Result<Resolution> {
    let extension = path
        .extension()
        .map(|e| e.to_string_lossy().to_string())
        .unwrap_or_else(|| "txt".to_string());
    let workspace = tempfile::tempdir()?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "artifact".to_string());

    let pane =
        |side: &str| -> PathBuf { workspace.path().join(format!("{stem}.{side}.{extension}")) };
    let local_pane = pane("local");
    let remote_pane = pane("remote");
    let base_pane = pane("base");
    let output = pane("merged");

    std::fs::write(&local_pane, local_bytes)?;
    std::fs::write(&remote_pane, remote_bytes)?;
    std::fs::write(&base_pane, base_bytes)?;
    std::fs::write(&output, local_bytes)?;
    let before_any_save = std::time::SystemTime::now() - Duration::from_secs(2);
    std::fs::File::options()
        .write(true)
        .open(&output)?
        .set_modified(before_any_save)?;
    let output_written_at = read_modified_time(&output);

    let command_words = split_command(merge_tool)?;
    let (program, arguments) = command_words.split_first().context("merge_tool is empty")?;
    let mut child = Command::new(program)
        .args(arguments)
        .arg(&local_pane)
        .arg(&remote_pane)
        .arg(&base_pane)
        .arg(&output)
        .spawn()
        .with_context(|| format!("Failed to start merge tool {program}"))?;

    let started = Instant::now();
    let handoff_grace = Duration::from_secs(5);
    let mut handed_off = false;
    let mut previous = local_bytes.to_vec();

    let outcome = loop {
        std::thread::sleep(Duration::from_millis(250));

        let current = std::fs::read(&output).unwrap_or_default();
        let saved = current != local_bytes || read_modified_time(&output) != output_written_at;

        if handed_off {
            if saved && current == previous {
                break Resolution::Written(current);
            }
        } else {
            match child.try_wait().ok().flatten() {
                None => {}
                Some(status) if status.success() && started.elapsed() <= handoff_grace => {
                    handed_off = true;
                    println!(
                        "  Waiting for the merge of '{}'. Save the merged file to continue \
                         (giving up in {}).",
                        path.display(),
                        describe(timeout)
                    );
                    if saved && current == previous {
                        break Resolution::Written(current);
                    }
                }
                Some(status) if status.success() && saved => break Resolution::Written(current),
                Some(status) => {
                    log::warn!(
                        "The merge tool exited ({status}) without saving; nothing from it is applied"
                    );
                    break Resolution::Abandoned;
                }
            }
        }
        previous = current;

        if started.elapsed() > timeout {
            log::warn!("Merge tool did not finish within the timeout; keeping the local file");
            break Resolution::Abandoned;
        }
    };

    if matches!(child.try_wait(), Ok(None)) {
        let _ = child.kill();
    }
    let _ = child.wait();

    Ok(outcome)
}

pub fn split_command(command: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut is_in_word = false;
    let mut open_quote = None;
    for character in command.chars() {
        match open_quote {
            Some(quote) if character == quote => open_quote = None,
            Some(_) => word.push(character),
            None if QUOTE_CHARACTERS.contains(&character) => {
                open_quote = Some(character);
                is_in_word = true;
            }
            None if character.is_whitespace() => {
                if is_in_word {
                    words.push(std::mem::take(&mut word));
                }
                is_in_word = false;
            }
            None => {
                word.push(character);
                is_in_word = true;
            }
        }
    }
    if open_quote.is_some() {
        anyhow::bail!("merge_tool has an unclosed quote: {command}");
    }
    if is_in_word {
        words.push(word);
    }
    Ok(words)
}

fn read_modified_time(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

fn describe(timeout: Duration) -> String {
    let seconds = timeout.as_secs();
    if seconds < 60 {
        return format!("{seconds} seconds");
    }
    format!("{} minutes", seconds / 60)
}

fn configured_timeout() -> Duration {
    let seconds = std::env::var("CLAUDE_CODE_SYNC_MERGE_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(900);
    Duration::from_secs(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local_file(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("SKILL.md");
        std::fs::write(&path, contents).unwrap();
        (dir, path)
    }

    #[cfg(unix)]
    fn shell_tool(dir: &Path, name: &str, body: &str) -> String {
        let script = dir.join(name);
        std::fs::write(&script, body).unwrap();
        format!("sh {}", script.display())
    }

    #[test]
    #[cfg(unix)]
    fn a_tool_that_writes_the_output_pane_resolves_the_conflict() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(dir.path(), "merge-tool.sh", "cat \"$2\" > \"$4\"\n");

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote side\n",
            b"",
            Duration::from_secs(10),
        )
        .unwrap();

        match resolution {
            Resolution::Written(bytes) => assert_eq!(bytes, b"remote side\n".to_vec()),
            Resolution::Abandoned => panic!("expected the merged output to be picked up"),
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_merge_that_settles_on_the_local_version_is_applied() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(
            dir.path(),
            "take-local.sh",
            "sleep 6\ncat \"$1\" > \"$4\"\n",
        );

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote side\n",
            b"",
            Duration::from_secs(30),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Written(b"local side\n".to_vec()));
    }

    #[test]
    #[cfg(unix)]
    fn an_editor_that_saves_the_local_version_after_the_handoff_is_applied() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(
            dir.path(),
            "handoff-take-local.sh",
            "(sleep 1; cat \"$1\" > \"$4\") &\nexit 0\n",
        );

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote side\n",
            b"",
            Duration::from_secs(10),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Written(b"local side\n".to_vec()));
    }

    #[test]
    #[cfg(unix)]
    fn a_tool_closed_without_saving_applies_nothing() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(dir.path(), "closed-unsaved.sh", "sleep 6\nexit 0\n");

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote side\n",
            b"",
            Duration::from_secs(30),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Abandoned);
    }

    #[test]
    #[cfg(unix)]
    fn the_base_pane_holds_the_version_both_sides_started_from() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(dir.path(), "take-base.sh", "cat \"$3\" > \"$4\"\n");

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote side\n",
            b"common start\n",
            Duration::from_secs(10),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Written(b"common start\n".to_vec()));
    }

    #[test]
    #[cfg(unix)]
    fn a_tool_that_writes_nothing_leaves_the_local_file_alone() {
        let (_dir, path) = local_file("local side\n");

        let resolution = merge(
            "true",
            &path,
            b"local side\n",
            b"remote\n",
            b"",
            Duration::from_secs(1),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Abandoned);
        assert_eq!(std::fs::read(&path).unwrap(), b"local side\n".to_vec());
    }

    #[test]
    #[cfg(unix)]
    fn a_tool_still_open_after_a_save_is_waited_for() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(
            dir.path(),
            "slow-merge-tool.sh",
            "printf 'half\\n' > \"$4\"\nsleep 6\nprintf 'final\\n' > \"$4\"\n",
        );

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote\n",
            b"",
            Duration::from_secs(30),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Written(b"final\n".to_vec()));
    }

    #[test]
    #[cfg(unix)]
    fn a_tool_that_exits_with_a_failure_after_saving_applies_nothing() {
        let (dir, path) = local_file("local side\n");
        let tool = shell_tool(
            dir.path(),
            "cancelled-merge-tool.sh",
            "printf 'partial\\n' > \"$4\"\nsleep 6\nexit 1\n",
        );

        let resolution = merge(
            &tool,
            &path,
            b"local side\n",
            b"remote\n",
            b"",
            Duration::from_secs(30),
        )
        .unwrap();

        assert_eq!(resolution, Resolution::Abandoned);
    }

    #[test]
    fn a_missing_tool_is_an_error_not_a_silent_keep() {
        let (_dir, path) = local_file("local side\n");
        let attempt = merge(
            "definitely-not-a-real-merge-tool",
            &path,
            b"local side\n",
            b"remote\n",
            b"",
            Duration::from_secs(1),
        );
        assert!(attempt.is_err());
    }
}
