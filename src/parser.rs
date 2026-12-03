use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};

use crate::live_file::{self, Edit, Outcome};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationEntry {
    #[serde(rename = "type")]
    pub entry_type: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub uuid: Option<String>,

    #[serde(rename = "parentUuid", skip_serializing_if = "Option::is_none")]
    pub parent_uuid: Option<String>,

    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    #[serde(rename = "gitBranch", skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,

    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Debug, Clone)]
pub struct TranscriptLine {
    pub entry: ConversationEntry,

    pub raw: String,
}

impl Deref for TranscriptLine {
    type Target = ConversationEntry;

    fn deref(&self) -> &ConversationEntry {
        &self.entry
    }
}

pub trait JsonLine {
    fn entry(&self) -> &ConversationEntry;

    fn json_line(&self) -> Result<Cow<'_, str>>;
}

impl JsonLine for ConversationEntry {
    fn entry(&self) -> &ConversationEntry {
        self
    }

    fn json_line(&self) -> Result<Cow<'_, str>> {
        let json = serde_json::to_string(self).context("Failed to serialize conversation entry")?;
        Ok(Cow::Owned(json))
    }
}

impl JsonLine for TranscriptLine {
    fn entry(&self) -> &ConversationEntry {
        &self.entry
    }

    fn json_line(&self) -> Result<Cow<'_, str>> {
        Ok(Cow::Borrowed(&self.raw))
    }
}

#[derive(Default)]
pub(crate) struct MessageCounter {
    seen_uuids: HashSet<String>,
    count: usize,
}

impl MessageCounter {
    pub(crate) fn add(&mut self, entry: &ConversationEntry) {
        if !is_message(entry) {
            return;
        }
        let is_first_sighting = entry
            .uuid
            .as_ref()
            .is_none_or(|uuid| self.seen_uuids.insert(uuid.clone()));
        if is_first_sighting {
            self.count += 1;
        }
    }

    pub(crate) fn count(&self) -> usize {
        self.count
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationSession {
    pub session_id: String,

    pub file_path: PathBuf,

    latest_timestamp: Option<String>,
    message_count: usize,
    content_hash: String,
    project_name: Option<String>,

    summarized_bytes: u64,
}

impl ConversationSession {
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let mut entry_session_id = None;
        let mut latest_timestamp: Option<String> = None;
        let mut messages = MessageCounter::default();
        let mut first_cwd: Option<String> = None;
        let mut hasher = ContentHasher::new();

        let summarized_bytes = for_each_entry(path, |entry, _| {
            if entry_session_id.is_none() {
                if let Some(ref sid) = entry.session_id {
                    entry_session_id = Some(sid.clone());
                }
            }

            if let Some(ref timestamp) = entry.timestamp {
                let is_later = latest_timestamp
                    .as_ref()
                    .is_none_or(|latest| timestamp > latest);
                if is_later {
                    latest_timestamp = Some(timestamp.clone());
                }
            }

            messages.add(&entry);

            if first_cwd.is_none() {
                first_cwd.clone_from(&entry.cwd);
            }

            hash_entry(&entry, &mut hasher);

            Ok(())
        })?;

        let session_id = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string())
            .or(entry_session_id)
            .with_context(|| {
                format!(
                    "No session ID found in file or filename: {}",
                    path.display()
                )
            })?;

        let project_name = first_cwd
            .as_deref()
            .and_then(|cwd| Path::new(cwd).file_name())
            .and_then(|name| name.to_str())
            .map(|name| name.to_string());

        Ok(ConversationSession {
            session_id,
            file_path: path.to_path_buf(),
            latest_timestamp,
            message_count: messages.count(),
            content_hash: hasher.finish(),
            project_name,
            summarized_bytes,
        })
    }

    pub fn load_entries(&self) -> Result<Vec<TranscriptLine>> {
        let path = &self.file_path;
        let file =
            File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
        let (lines, _) = collect_lines(BufReader::new(file.take(self.summarized_bytes)), path)?;
        Ok(lines)
    }

    pub fn copy_to<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        let path = path.as_ref();

        if is_same_file(&self.file_path, path) {
            return Ok(());
        }

        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create directory: {}", parent.display()))?;

        let source = File::open(&self.file_path)
            .with_context(|| format!("Failed to open file: {}", self.file_path.display()))?;
        let permissions = std::fs::metadata(path)
            .or_else(|_| source.metadata())
            .with_context(|| format!("Failed to read permissions for {}", path.display()))?
            .permissions();

        let mut staged = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("Failed to create a temp file in {}", parent.display()))?;
        std::io::copy(&mut source.take(self.summarized_bytes), &mut staged).with_context(|| {
            format!(
                "Failed to copy {} to {}",
                self.file_path.display(),
                path.display()
            )
        })?;
        std::fs::set_permissions(staged.path(), permissions)?;
        staged
            .persist(path)
            .with_context(|| format!("Failed to replace {}", path.display()))?;

        Ok(())
    }

    pub(crate) fn read_summarized_content(&self) -> Result<Vec<u8>> {
        let path = &self.file_path;
        let file =
            File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
        let mut content = Vec::new();
        file.take(self.summarized_bytes)
            .read_to_end(&mut content)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        Ok(content)
    }

    pub(crate) fn summarized_bytes(&self) -> u64 {
        self.summarized_bytes
    }

    pub fn latest_timestamp(&self) -> Option<&str> {
        self.latest_timestamp.as_deref()
    }

    pub fn message_count(&self) -> usize {
        self.message_count
    }

    pub fn project_name(&self) -> Option<&str> {
        self.project_name.as_deref()
    }

    pub fn content_hash(&self) -> &str {
        &self.content_hash
    }
}

const MAX_RETAINED_LINE_BUFFER: usize = 1024 * 1024;

pub fn is_message(entry: &ConversationEntry) -> bool {
    entry.entry_type == "user" || entry.entry_type == "assistant"
}

fn is_same_file(source: &Path, destination: &Path) -> bool {
    let (Ok(source), Ok(destination)) = (source.canonicalize(), destination.canonicalize()) else {
        return false;
    };
    source == destination
}

struct ContentHasher {
    state: u64,
}

const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

const ENTRY_TERMINATOR: u8 = 0xff;

impl ContentHasher {
    fn new() -> Self {
        ContentHasher {
            state: FNV_OFFSET_BASIS,
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u64::from(*byte);
            self.state = self.state.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(&self) -> String {
        format!("{:016x}", self.state)
    }
}

impl std::io::Write for ContentHasher {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.write_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn get_parser_source_hash() -> String {
    let mut hasher = ContentHasher::new();
    hasher.write_bytes(include_bytes!("parser.rs"));
    hasher.finish()
}

fn hash_entry(entry: &ConversationEntry, hasher: &mut ContentHasher) {
    let serialized = serde_json::to_writer(&mut *hasher, entry);
    hasher.write_bytes(&[ENTRY_TERMINATOR]);

    if let Err(error) = serialized {
        log::warn!("Hashing an entry that would not serialize: {error}");
    }
}

pub(crate) fn hash_content(content: &[u8], path: &Path) -> Result<String> {
    let mut hasher = ContentHasher::new();
    for_each_entry_in(content, path, |entry, _| {
        hash_entry(&entry, &mut hasher);
        Ok(())
    })?;
    Ok(hasher.finish())
}

fn for_each_entry<F>(path: &Path, visit: F) -> Result<u64>
where
    F: FnMut(ConversationEntry, &str) -> Result<()>,
{
    let file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
    for_each_entry_in(BufReader::new(file), path, visit)
}

fn for_each_entry_in<R, F>(mut reader: R, path: &Path, mut visit: F) -> Result<u64>
where
    R: BufRead,
    F: FnMut(ConversationEntry, &str) -> Result<()>,
{
    let mut line = String::new();
    let mut line_num = 0;
    let mut read_bytes = 0u64;
    let mut parsed_bytes = 0u64;

    loop {
        line.clear();
        if line.capacity() > MAX_RETAINED_LINE_BUFFER {
            line.shrink_to(MAX_RETAINED_LINE_BUFFER);
        }
        let bytes_read = reader.read_line(&mut line).with_context(|| {
            format!("Failed to read line {} in {}", line_num + 1, path.display())
        })?;
        if bytes_read == 0 {
            break;
        }
        line_num += 1;
        read_bytes += bytes_read as u64;

        if line.trim().is_empty() {
            continue;
        }

        let parsed: serde_json::Result<ConversationEntry> = serde_json::from_str(&line);
        let is_half_written_last_line = parsed.is_err() && !line.ends_with('\n');
        if is_half_written_last_line {
            break;
        }
        let entry = parsed.with_context(|| {
            format!(
                "Failed to parse JSON at line {} in {}",
                line_num,
                path.display()
            )
        })?;

        let raw = line.strip_suffix('\n').unwrap_or(&line);
        visit(entry, raw)?;
        parsed_bytes = read_bytes;
    }

    Ok(parsed_bytes)
}

const WAIT_FOR_LINE_BEING_WRITTEN: std::time::Duration = std::time::Duration::from_millis(100);

#[derive(Debug)]
pub struct TranscriptBusy {
    pub path: PathBuf,
    pub ends_in_line_being_written: bool,
}

impl std::fmt::Display for TranscriptBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = if self.ends_in_line_being_written {
            "ends in a line still being written"
        } else {
            "kept changing while it was being merged"
        };
        write!(
            formatter,
            "{} {reason}, so it was left as it is; the next sync merges it",
            self.path.display()
        )
    }
}

impl std::error::Error for TranscriptBusy {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HalfWrittenLastLine {
    WaitForIt,
    Drop,
}

pub fn write_entries_to_file<P: AsRef<Path>, L: JsonLine>(path: P, entries: &[L]) -> Result<()> {
    write_entries_with(
        path.as_ref(),
        entries,
        HalfWrittenLastLine::WaitForIt,
        live_file::wait_for_late_writers,
    )?;
    Ok(())
}

pub fn write_entries_dropping_half_written_line<P: AsRef<Path>, L: JsonLine>(
    path: P,
    entries: &[L],
) -> Result<bool> {
    write_entries_with(
        path.as_ref(),
        entries,
        HalfWrittenLastLine::Drop,
        live_file::wait_for_late_writers,
    )
}

fn write_entries_with<L: JsonLine>(
    path: &Path,
    entries: &[L],
    half_written_last_line: HalfWrittenLastLine,
    on_step: impl FnMut(live_file::Step),
) -> Result<bool> {
    let mut ends_in_line_being_written = false;
    let add_missing_entries = |held: Option<&[u8]>| {
        let held = held.unwrap_or_default();
        let (held_lines, parsed_len) = collect_lines(held, path)?;
        ends_in_line_being_written = held[parsed_len..]
            .iter()
            .any(|byte| !byte.is_ascii_whitespace());
        let waits_for_the_line =
            ends_in_line_being_written && half_written_last_line == HalfWrittenLastLine::WaitForIt;
        if waits_for_the_line {
            std::thread::sleep(WAIT_FOR_LINE_BEING_WRITTEN);
            return Ok(Edit::ReadAgain);
        }
        let kept = if ends_in_line_being_written {
            log::warn!("Dropping the half-written last line of {}", path.display());
            &held[..parsed_len]
        } else {
            held
        };
        let appended = crate::merge::lines_to_append(&held_lines, entries)?;
        Ok(Edit::Replace(append_lines_to(kept, &appended)?))
    };

    let outcome = live_file::rewrite_with(path, add_missing_entries, on_step)?;
    match outcome {
        Outcome::Written => Ok(true),
        Outcome::Kept | Outcome::LinkTargetMissing => Ok(false),
        Outcome::KeptChanging => Err(report_busy(path, ends_in_line_being_written)),
    }
}

fn report_busy(path: &Path, ends_in_line_being_written: bool) -> anyhow::Error {
    let busy = TranscriptBusy {
        path: path.to_path_buf(),
        ends_in_line_being_written,
    };
    log::warn!("{busy}");
    busy.into()
}

fn append_lines_to<L: JsonLine>(content: &[u8], appended: &[&L]) -> Result<Vec<u8>> {
    let mut content = content.to_vec();
    let ends_mid_line = content.last().is_some_and(|byte| *byte != b'\n');
    let needs_line_break = ends_mid_line && !appended.is_empty();
    if needs_line_break {
        content.push(b'\n');
    }
    for line in appended {
        content.extend_from_slice(line.json_line()?.as_bytes());
        content.push(b'\n');
    }
    Ok(content)
}

const GIT_LFS_POINTER_START: &[u8] = b"version https://git-lfs";

pub fn is_git_lfs_pointer(path: &Path) -> Result<bool> {
    let file =
        File::open(path).with_context(|| format!("Failed to open file: {}", path.display()))?;
    let mut start = Vec::with_capacity(GIT_LFS_POINTER_START.len());
    file.take(GIT_LFS_POINTER_START.len() as u64)
        .read_to_end(&mut start)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(start == GIT_LFS_POINTER_START)
}

#[derive(PartialEq, Eq, Hash)]
enum LineIdentity {
    Uuid(String),
    RawText(Vec<u8>),
}

fn identity_of_raw_line(line: &[u8]) -> LineIdentity {
    let uuid = serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|value| value.get("uuid")?.as_str().map(str::to_string));
    match uuid {
        Some(uuid) => LineIdentity::Uuid(uuid),
        None => LineIdentity::RawText(line.to_vec()),
    }
}

fn identity_of_entry<L: JsonLine>(line: &L) -> Result<LineIdentity> {
    match &line.entry().uuid {
        Some(uuid) => Ok(LineIdentity::Uuid(uuid.clone())),
        None => Ok(LineIdentity::RawText(line.json_line()?.as_bytes().to_vec())),
    }
}

fn find_lines_missing_from_raw_copy<'a, L: JsonLine>(
    raw_copy: &[u8],
    entries: &'a [L],
) -> Result<Vec<&'a L>> {
    let mut held: HashSet<LineIdentity> = raw_copy
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.trim_ascii().is_empty())
        .map(identity_of_raw_line)
        .collect();

    let mut missing = Vec::new();
    for entry in entries {
        let is_new = held.insert(identity_of_entry(entry)?);
        if is_new {
            missing.push(entry);
        }
    }
    Ok(missing)
}

pub fn holds_every_line<L: JsonLine>(path: &Path, entries: &[L]) -> Result<bool> {
    let raw_copy =
        std::fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let missing = find_lines_missing_from_raw_copy(&raw_copy, entries)?;
    Ok(missing.is_empty())
}

pub fn append_missing_lines_keeping_every_line<L: JsonLine>(
    path: &Path,
    entries: &[L],
) -> Result<bool> {
    let add_missing_lines = |held: Option<&[u8]>| {
        let held = held.unwrap_or_default();
        let missing = find_lines_missing_from_raw_copy(held, entries)?;
        Ok(Edit::Replace(append_lines_to(held, &missing)?))
    };

    let outcome = live_file::rewrite(path, add_missing_lines)?;
    match outcome {
        Outcome::Written => Ok(true),
        Outcome::Kept | Outcome::LinkTargetMissing => Ok(false),
        Outcome::KeptChanging => Err(report_busy(path, false)),
    }
}

fn collect_lines<R: BufRead>(reader: R, path: &Path) -> Result<(Vec<TranscriptLine>, usize)> {
    let mut lines = Vec::new();
    let parsed_bytes = for_each_entry_in(reader, path, |entry, raw| {
        lines.push(TranscriptLine {
            entry,
            raw: raw.to_string(),
        });
        Ok(())
    })?;
    let parsed_len = usize::try_from(parsed_bytes)?;
    Ok((lines, parsed_len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn test_parse_conversation_entry() {
        let json =
            r#"{"type":"user","uuid":"123","sessionId":"abc","timestamp":"2025-01-01T00:00:00Z"}"#;
        let entry: ConversationEntry = serde_json::from_str(json).unwrap();
        assert_eq!(entry.entry_type, "user");
        assert_eq!(entry.uuid.unwrap(), "123");
    }

    #[test]
    fn test_read_write_session() {
        use std::fs::File;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("test-123.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(file, r#"{{"type":"user","sessionId":"test-123","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(file, r#"{{"type":"assistant","sessionId":"test-123","uuid":"2","timestamp":"2025-01-01T00:01:00Z"}}"#).unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_path).unwrap();
        assert_eq!(session.session_id, "test-123");
        assert_eq!(session.load_entries().unwrap().len(), 2);
        assert_eq!(session.message_count(), 2);

        let output_dir = TempDir::new().unwrap();
        let output_path = output_dir.path().join("test-123.jsonl");
        session.copy_to(&output_path).unwrap();

        let reloaded = ConversationSession::from_file(&output_path).unwrap();
        assert_eq!(reloaded.session_id, session.session_id);
        assert_eq!(reloaded.content_hash(), session.content_hash());
        assert_eq!(
            std::fs::read(&output_path).unwrap(),
            std::fs::read(&session_path).unwrap(),
            "a copied transcript is the same bytes, not a re-serialized one"
        );
    }

    #[test]
    fn copying_a_transcript_onto_itself_keeps_it() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("self-copy.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_path).unwrap();
        let before = std::fs::read(&session_path).unwrap();

        session.copy_to(&session_path).unwrap();

        assert_eq!(std::fs::read(&session_path).unwrap(), before);
    }

    #[cfg(unix)]
    #[test]
    fn copying_over_a_transcript_swaps_in_a_whole_new_file_with_the_old_permissions() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let remote_path = temp_dir.path().join("remote").join("s1.jsonl");
        std::fs::create_dir_all(remote_path.parent().unwrap()).unwrap();
        let remote = r#"{"type":"user","uuid":"r","timestamp":"2025-01-01T00:00:00Z"}"#;
        std::fs::write(&remote_path, format!("{remote}\n")).unwrap();
        std::fs::set_permissions(&remote_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let local_path = temp_dir.path().join("local").join("s1.jsonl");
        std::fs::create_dir_all(local_path.parent().unwrap()).unwrap();
        let local = r#"{"type":"user","uuid":"l","timestamp":"2025-01-01T00:00:00Z"}"#;
        std::fs::write(&local_path, format!("{local}\n")).unwrap();
        std::fs::set_permissions(&local_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let reader_of_the_old_file = temp_dir.path().join("open-handle.jsonl");
        std::fs::hard_link(&local_path, &reader_of_the_old_file).unwrap();
        let old_inode = std::fs::metadata(&local_path).unwrap().ino();

        let session = ConversationSession::from_file(&remote_path).unwrap();
        session.copy_to(&local_path).unwrap();

        let replaced = std::fs::metadata(&local_path).unwrap();
        assert_ne!(
            replaced.ino(),
            old_inode,
            "the copy is renamed into place, not written into the live file"
        );
        assert_eq!(replaced.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::read_to_string(&local_path).unwrap(),
            format!("{remote}\n")
        );
        assert_eq!(
            std::fs::read_to_string(&reader_of_the_old_file).unwrap(),
            format!("{local}\n")
        );
        let leftovers: Vec<_> = std::fs::read_dir(local_path.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("s1.jsonl")]);
    }

    #[test]
    fn a_last_message_written_without_a_newline_still_travels() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("no-trailing-newline.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        write!(
            file,
            r#"{{"type":"assistant","uuid":"2","timestamp":"2025-01-01T00:01:00Z"}}"#
        )
        .unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_path).unwrap();
        assert_eq!(session.message_count(), 2);

        let copy_path = temp_dir
            .path()
            .join("copy")
            .join("no-trailing-newline.jsonl");
        session.copy_to(&copy_path).unwrap();

        assert_eq!(
            std::fs::read(&copy_path).unwrap(),
            std::fs::read(&session_path).unwrap(),
            "a complete last message is not a half-written one"
        );
    }

    #[test]
    fn a_read_only_transcript_can_still_be_copied() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("read-only.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        drop(file);

        let mut permissions = std::fs::metadata(&session_path).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&session_path, permissions).unwrap();

        let session = ConversationSession::from_file(&session_path).unwrap();
        let copy_path = temp_dir.path().join("copy").join("read-only.jsonl");
        session.copy_to(&copy_path).unwrap();

        assert_eq!(
            ConversationSession::from_file(&copy_path)
                .unwrap()
                .content_hash(),
            session.content_hash()
        );
    }

    #[test]
    fn a_message_still_being_written_is_left_out_of_the_copy() {
        use std::fs::OpenOptions;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("live.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#
        )
        .unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_path).unwrap();

        let mut appending = OpenOptions::new().append(true).open(&session_path).unwrap();
        write!(appending, r#"{{"type":"assistant","uuid":"2","time"#).unwrap();
        drop(appending);

        let copy_path = temp_dir.path().join("copy").join("live.jsonl");
        session.copy_to(&copy_path).unwrap();

        let copied = ConversationSession::from_file(&copy_path).unwrap();
        assert_eq!(copied.load_entries().unwrap().len(), 1);
        assert_eq!(copied.content_hash(), session.content_hash());
    }

    #[test]
    fn a_half_written_last_line_is_skipped_when_reading_and_never_written_over() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("half-written.jsonl");
        let half_written = r#"{"type":"assistant","uuid":"2","time"#;
        let before = format!("{}{half_written}", user_line("1"));
        std::fs::write(&path, &before).unwrap();

        let session = ConversationSession::from_file(&path).unwrap();
        assert_eq!(session.message_count(), 1);
        assert_eq!(session.load_entries().unwrap().len(), 1);

        let result = write_entries_to_file(&path, &lines_of(&user_line("3")));

        let busy = result.unwrap_err();
        let busy = busy.downcast_ref::<TranscriptBusy>().unwrap();
        assert!(busy.ends_in_line_being_written);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }

    #[test]
    fn test_session_id_from_filename() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_file = temp_dir
            .path()
            .join("248a0cdf-1466-48a7-b3d0-00f9e8e6e4ee.jsonl");

        let mut file = File::create(&session_file).unwrap();
        writeln!(file, r#"{{"type":"file-history-snapshot","messageId":"abc","timestamp":"2025-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(file, r#"{{"type":"file-history-snapshot","messageId":"def","timestamp":"2025-01-01T00:01:00Z"}}"#).unwrap();

        let session = ConversationSession::from_file(&session_file).unwrap();
        assert_eq!(session.session_id, "248a0cdf-1466-48a7-b3d0-00f9e8e6e4ee");
        assert_eq!(session.load_entries().unwrap().len(), 2);
    }

    #[test]
    fn test_session_id_from_filename_preferred() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_file = temp_dir.path().join("filename-uuid.jsonl");

        let mut file = File::create(&session_file).unwrap();
        writeln!(file, r#"{{"type":"user","sessionId":"entry-uuid","uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#).unwrap();

        let session = ConversationSession::from_file(&session_file).unwrap();
        assert_eq!(session.session_id, "filename-uuid");
    }

    #[test]
    fn test_subagent_does_not_inherit_parent_session_id() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let subagent_file = temp_dir.path().join("agent-a16263cbf10e1ad0b.jsonl");

        let mut file = File::create(&subagent_file).unwrap();
        writeln!(file, r#"{{"type":"user","sessionId":"56d02190-2a2d-4a55-9ec1-38e34fb25e84","isSidechain":true,"uuid":"1","timestamp":"2025-01-01T00:00:00Z"}}"#).unwrap();

        let session = ConversationSession::from_file(&subagent_file).unwrap();
        assert_eq!(session.session_id, "agent-a16263cbf10e1ad0b");
        assert_ne!(session.session_id, "56d02190-2a2d-4a55-9ec1-38e34fb25e84");
    }

    #[test]
    fn test_mixed_entries_with_and_without_session_id() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_file = temp_dir.path().join("test-session.jsonl");

        let mut file = File::create(&session_file).unwrap();
        writeln!(file, r#"{{"type":"file-history-snapshot","messageId":"abc","timestamp":"2025-01-01T00:00:00Z"}}"#).unwrap();
        writeln!(file, r#"{{"type":"user","sessionId":"test-123","uuid":"1","timestamp":"2025-01-01T00:01:00Z"}}"#).unwrap();

        let session = ConversationSession::from_file(&session_file).unwrap();
        assert_eq!(session.session_id, "test-session");
        assert_eq!(session.load_entries().unwrap().len(), 2);
    }

    fn session_from_line(line: &str) -> (tempfile::TempDir, ConversationSession) {
        use std::fs::File;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_file = temp_dir.path().join("test.jsonl");
        let mut file = File::create(&session_file).unwrap();
        writeln!(file, "{line}").unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_file).unwrap();
        (temp_dir, session)
    }

    #[test]
    fn test_project_name_from_cwd() {
        let (_dir, session) =
            session_from_line(r#"{"type":"user","uuid":"1","cwd":"/Users/abc/my-cool-project"}"#);

        assert_eq!(session.project_name(), Some("my-cool-project"));
    }

    #[test]
    fn the_first_working_directory_names_the_project() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_path = temp_dir.path().join("two-cwds.jsonl");
        let mut file = File::create(&session_path).unwrap();
        writeln!(file, r#"{{"type":"user","uuid":"1"}}"#).unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"2","cwd":"/home/me/first"}}"#
        )
        .unwrap();
        writeln!(
            file,
            r#"{{"type":"user","uuid":"3","cwd":"/home/me/second"}}"#
        )
        .unwrap();
        drop(file);

        let session = ConversationSession::from_file(&session_path).unwrap();

        assert_eq!(session.project_name(), Some("first"));
    }

    #[test]
    fn test_project_name_no_cwd() {
        let (_dir, session) = session_from_line(r#"{"type":"user","uuid":"1"}"#);

        assert_eq!(session.project_name(), None);
    }

    #[test]
    fn the_content_hash_never_changes() {
        let (_dir, session) = session_from_line(
            r#"{"type":"assistant","uuid":"1","message":{"text":"hello"},"custom":[1,2]}"#,
        );

        assert_eq!(session.content_hash(), "65439596bed5d900");
        assert_eq!(
            session.content_hash().len(),
            16,
            "the conflict screen prints the first 16 digits of it"
        );
    }

    #[test]
    fn two_transcripts_that_differ_hash_differently() {
        let (_first_dir, first) = session_from_line(r#"{"type":"user","uuid":"1","cwd":"/a"}"#);
        let (_second_dir, second) = session_from_line(r#"{"type":"user","uuid":"2","cwd":"/a"}"#);

        assert_ne!(first.content_hash(), second.content_hash());
    }

    fn user_line(uuid: &str) -> String {
        format!("{{\"parentUuid\":null,\"type\":\"user\",\"uuid\":\"{uuid}\"}}\n")
    }

    fn lines_of(text: &str) -> Vec<TranscriptLine> {
        collect_lines(text.as_bytes(), Path::new("test.jsonl"))
            .unwrap()
            .0
    }

    fn append_to(path: &Path, line: &str) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(line.as_bytes()).unwrap();
    }

    #[test]
    fn a_session_that_opened_the_transcript_before_the_merge_still_writes_into_it() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("live.jsonl");
        std::fs::write(&path, user_line("1")).unwrap();
        let mut opened_before_the_merge = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        let merged = lines_of(&format!("{}{}", user_line("1"), user_line("remote")));

        write_entries_to_file(&path, &merged).unwrap();
        opened_before_the_merge
            .write_all(user_line("live").as_bytes())
            .unwrap();

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!(
                "{}{}{}",
                user_line("1"),
                user_line("remote"),
                user_line("live")
            )
        );
    }

    #[test]
    fn a_line_appended_while_merging_is_kept() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("live.jsonl");
        let held = format!("{}{}", user_line("1"), user_line("2"));
        std::fs::write(&path, &held).unwrap();
        let merged = lines_of(&format!("{held}{}", user_line("3")));

        let mut attempts = 0;
        write_entries_with(&path, &merged, HalfWrittenLastLine::WaitForIt, |_| {
            attempts += 1;
            if attempts == 1 {
                append_to(&path, &user_line("4"));
            }
        })
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{held}{}{}", user_line("4"), user_line("3"))
        );
    }

    #[test]
    fn a_transcript_that_keeps_changing_is_left_as_it_is() {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let path = temp_dir.path().join("busy.jsonl");
        std::fs::write(&path, user_line("1")).unwrap();
        let merged = lines_of(&format!("{}{}", user_line("1"), user_line("2")));

        let mut appended = String::new();
        let mut attempts = 0;
        let result = write_entries_with(&path, &merged, HalfWrittenLastLine::WaitForIt, |_| {
            attempts += 1;
            let line = user_line(&format!("live-{attempts}"));
            append_to(&path, &line);
            appended.push_str(&line);
        });

        assert!(result.is_err());
        assert_eq!(attempts, live_file::MAX_ATTEMPTS);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}{appended}", user_line("1"))
        );
    }

    #[test]
    fn a_session_summary_does_not_grow_with_its_transcript() {
        use std::fs::File;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let session_file = temp_dir.path().join("big.jsonl");
        let mut file = File::create(&session_file).unwrap();
        let padding = "x".repeat(10_000);
        for index in 0..500 {
            writeln!(
                file,
                r#"{{"type":"user","uuid":"{index}","timestamp":"2025-01-01T00:00:00Z","message":{{"text":"{padding}"}}}}"#
            )
            .unwrap();
        }
        drop(file);

        let transcript_bytes = std::fs::metadata(&session_file).unwrap().len();
        assert!(
            transcript_bytes > 5_000_000,
            "a big transcript to summarize"
        );

        let (session, summary_bytes) =
            bytes_retained_by(|| ConversationSession::from_file(&session_file).unwrap());
        assert_eq!(session.message_count(), 500);
        assert!(
            summary_bytes < 10_000,
            "summarizing a {transcript_bytes}-byte transcript kept {summary_bytes} bytes; \
             a summary is ids and counts, never the messages"
        );

        let (entries, entries_bytes) = bytes_retained_by(|| session.load_entries().unwrap());
        assert_eq!(entries.len(), 500);
        assert!(
            entries_bytes > transcript_bytes as isize,
            "loading the messages back kept only {entries_bytes} bytes, so the measurement is broken"
        );
    }

    fn bytes_retained_by<T>(work: impl FnOnce() -> T) -> (T, isize) {
        let before = LIVE_BYTES.with(|live| live.get());
        let produced = work();
        let after = LIVE_BYTES.with(|live| live.get());
        (produced, after - before)
    }

    #[global_allocator]
    static COUNTING_ALLOCATOR: CountingAllocator = CountingAllocator;

    struct CountingAllocator;

    thread_local! {
        static LIVE_BYTES: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }

    unsafe impl std::alloc::GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            let _ = LIVE_BYTES.try_with(|live| live.set(live.get() + layout.size() as isize));
            std::alloc::System.alloc(layout)
        }

        unsafe fn dealloc(&self, pointer: *mut u8, layout: std::alloc::Layout) {
            let _ = LIVE_BYTES.try_with(|live| live.set(live.get() - layout.size() as isize));
            std::alloc::System.dealloc(pointer, layout)
        }
    }
}
