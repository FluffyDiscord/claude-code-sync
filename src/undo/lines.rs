use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

#[derive(Deserialize)]
struct LineIdentity {
    uuid: Option<String>,
}

pub(super) fn is_transcript(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "jsonl")
}

fn lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    content.split_inclusive(|byte| *byte == b'\n')
}

fn identity_of(line: &[u8]) -> Option<String> {
    let text = line.trim_ascii_end();
    if text.trim_ascii_start().is_empty() {
        return None;
    }
    let uuid = serde_json::from_slice::<LineIdentity>(text)
        .ok()
        .and_then(|identity| identity.uuid);
    let identity = match uuid {
        Some(uuid) => format!("uuid:{uuid}").into_bytes(),
        None => [b"raw:".as_slice(), text].concat(),
    };
    Some(crate::artifacts::tracked::hash_content(&identity))
}

pub(super) fn identities(content: &[u8]) -> HashSet<String> {
    lines(content).filter_map(identity_of).collect()
}

fn was_added_by_pull(line: &[u8], added: &HashSet<String>) -> bool {
    identity_of(line).is_some_and(|identity| added.contains(&identity))
}

pub(super) fn without_pull_lines(
    snapshot: &[u8],
    current: &[u8],
    added: &HashSet<String>,
) -> Vec<u8> {
    if current.starts_with(snapshot) {
        let settled_len = snapshot
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let (settled, rest) = current.split_at(settled_len);
        let kept_rest = lines(rest).filter(|line| !was_added_by_pull(line, added));
        return std::iter::once(settled)
            .chain(kept_rest)
            .collect::<Vec<_>>()
            .concat();
    }

    let in_snapshot = identities(snapshot);
    let mut restored = snapshot.to_vec();
    for line in lines(current) {
        let Some(identity) = identity_of(line) else {
            continue;
        };
        if in_snapshot.contains(&identity) || added.contains(&identity) {
            continue;
        }
        if restored.last().is_some_and(|byte| *byte != b'\n') {
            restored.push(b'\n');
        }
        restored.extend_from_slice(line);
    }
    restored
}
