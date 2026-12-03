use std::collections::HashSet;

use serde::Deserialize;

#[derive(Deserialize)]
struct LineIdentity {
    uuid: Option<String>,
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

fn settled_len(content: &[u8]) -> usize {
    content
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |newline| newline + 1)
}

fn push_line(content: &mut Vec<u8>, line: &[u8]) {
    if content.last().is_some_and(|byte| *byte != b'\n') {
        content.push(b'\n');
    }
    content.extend_from_slice(line);
}

pub(super) fn without_pull_lines(
    snapshot: &[u8],
    current: &[u8],
    added: &HashSet<String>,
) -> Vec<u8> {
    let (settled, fragment) = snapshot.split_at(settled_len(snapshot));

    if current.starts_with(snapshot) {
        let rest = &current[settled.len()..];
        let kept_rest = lines(rest).filter(|line| !was_added_by_pull(line, added));
        return std::iter::once(settled)
            .chain(kept_rest)
            .collect::<Vec<_>>()
            .concat();
    }

    let in_snapshot = identities(settled);
    let mut restored = settled.to_vec();
    let mut fragment_replaced = fragment.is_empty();
    for line in lines(current) {
        let Some(identity) = identity_of(line) else {
            continue;
        };
        if in_snapshot.contains(&identity) || added.contains(&identity) {
            continue;
        }
        fragment_replaced |= line.starts_with(fragment);
        push_line(&mut restored, line);
    }
    if !fragment_replaced {
        push_line(&mut restored, fragment);
    }
    restored
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTLED: &[u8] = b"{\"uuid\":\"a\"}\n";
    const FRAGMENT: &[u8] = b"{\"uuid\":\"b\",\"te";
    const COMPLETED: &[u8] = b"{\"uuid\":\"b\",\"text\":\"done\"}\n";
    const PULLED: &[u8] = b"{\"uuid\":\"pulled\"}\n";
    const LIVE: &[u8] = b"{\"uuid\":\"live\"}\n";

    fn snapshot_ending_in_a_fragment() -> Vec<u8> {
        [SETTLED, FRAGMENT].concat()
    }

    #[test]
    fn rewritten_transcript_keeps_the_completed_line_in_place_of_the_snapshot_fragment() {
        let current = [SETTLED, PULLED, COMPLETED].concat();

        let restored = without_pull_lines(
            &snapshot_ending_in_a_fragment(),
            &current,
            &identities(PULLED),
        );

        assert_eq!(restored, [SETTLED, COMPLETED].concat());
    }

    #[test]
    fn rewritten_transcript_puts_an_unreplaced_snapshot_fragment_after_the_kept_lines() {
        let current = [SETTLED, PULLED, LIVE].concat();

        let restored = without_pull_lines(
            &snapshot_ending_in_a_fragment(),
            &current,
            &identities(PULLED),
        );

        assert_eq!(restored, [SETTLED, LIVE, FRAGMENT].concat());
    }
}
