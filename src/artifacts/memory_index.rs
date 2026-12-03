use std::collections::{HashMap, HashSet};

pub const MEMORY_INDEX_FILE: &str = "MEMORY.md";

enum IndexLine {
    Entry { target: String, text: String },
    Other(String),
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum LineIdentity {
    Entry(String),
    Other(String),
}

type LineKey = (LineIdentity, usize);

pub fn is_memory_index(path: &std::path::Path) -> bool {
    path.file_name().map(|name| name == MEMORY_INDEX_FILE) == Some(true)
}

fn is_list_item(line: &str) -> bool {
    let item = line.trim_start();
    let after_bullet = item.strip_prefix(['-', '*', '+']);
    let after_marker = match after_bullet {
        Some(rest) => rest,
        None => {
            let after_digits =
                item.trim_start_matches(|character: char| character.is_ascii_digit());
            let has_digits = after_digits.len() < item.len();
            if !has_digits {
                return false;
            }
            match after_digits.strip_prefix(['.', ')']) {
                Some(rest) => rest,
                None => return false,
            }
        }
    };
    after_marker.starts_with([' ', '\t'])
}

fn link_destination(line: &str) -> Option<&str> {
    let mut search_from = 0;
    while let Some(offset) = line[search_from..].find("](") {
        let open = search_from + offset + 2;
        let close = closing_paren(&line[open..]);
        if let Some(close) = close {
            return Some(&line[open..open + close]);
        }
        search_from = open;
    }
    None
}

fn closing_paren(rest: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_angle_brackets = rest.trim_start().starts_with('<');
    let mut characters = rest.char_indices();
    while let Some((index, character)) = characters.next() {
        match character {
            '\\' => {
                characters.next();
            }
            '>' if in_angle_brackets => in_angle_brackets = false,
            _ if in_angle_brackets => {}
            '(' => depth += 1,
            ')' if depth == 0 => return Some(index),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

fn strip_title(destination: &str) -> &str {
    let Some(quote) = destination
        .chars()
        .last()
        .filter(|last| matches!(last, '"' | '\''))
    else {
        return destination;
    };
    let before_closing_quote = &destination[..destination.len() - 1];
    let Some(opening) = before_closing_quote.rfind(quote) else {
        return destination;
    };
    let path = &destination[..opening];
    let separated_by_whitespace = path.ends_with(char::is_whitespace);
    if !separated_by_whitespace {
        return destination;
    }
    path.trim_end()
}

fn unescape(text: &str) -> String {
    let mut unescaped = String::with_capacity(text.len());
    let mut characters = text.chars().peekable();
    while let Some(character) = characters.next() {
        let escaped = characters
            .peek()
            .copied()
            .filter(char::is_ascii_punctuation);
        match escaped {
            Some(next) if character == '\\' => {
                unescaped.push(next);
                characters.next();
            }
            _ => unescaped.push(character),
        }
    }
    unescaped
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) if bytes[index] == b'%' => {
                decoded.push(byte);
                index += 3;
            }
            _ => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).unwrap_or_else(|_| text.to_string())
}

fn destination_path(destination: &str) -> &str {
    let trimmed = destination.trim();
    match trimmed.strip_prefix('<') {
        Some(inner) => inner.split('>').next().unwrap_or(inner),
        None => strip_title(trimmed),
    }
}

fn link_target(line: &str) -> Option<String> {
    let destination = link_destination(line)?;
    Some(percent_decode(&unescape(destination_path(destination))))
}

fn target_candidates(line: &str) -> Vec<String> {
    let Some(destination) = link_destination(line) else {
        return Vec::new();
    };
    let path = unescape(destination_path(destination));
    let first_word = destination.split_whitespace().next().unwrap_or_default();
    vec![
        percent_decode(&path),
        path.clone(),
        percent_decode(first_word),
    ]
}

fn parse(text: &str) -> Vec<IndexLine> {
    text.lines()
        .map(|line| match link_target(line) {
            Some(target) if is_list_item(line) => IndexLine::Entry {
                target,
                text: line.to_string(),
            },
            _ => IndexLine::Other(line.to_string()),
        })
        .collect()
}

fn keyed_lines(bytes: &[u8]) -> Vec<(LineKey, String)> {
    let mut occurrences: HashMap<LineIdentity, usize> = HashMap::new();
    parse(&String::from_utf8_lossy(bytes))
        .into_iter()
        .map(|line| {
            let (identity, text) = match line {
                IndexLine::Entry { target, text } => (LineIdentity::Entry(target), text),
                IndexLine::Other(text) => (LineIdentity::Other(text.clone()), text),
            };
            let occurrence = occurrences.entry(identity.clone()).or_default();
            let key = (identity, *occurrence);
            *occurrence += 1;
            (key, text)
        })
        .collect()
}

fn texts_by_key(lines: &[(LineKey, String)]) -> HashMap<&LineKey, &str> {
    lines
        .iter()
        .map(|(key, text)| (key, text.as_str()))
        .collect()
}

fn count_new_entries(local: &[u8], merged: &[u8]) -> usize {
    let local_lines = keyed_lines(local);
    let local_keys: HashSet<&LineKey> = local_lines.iter().map(|(key, _)| key).collect();
    keyed_lines(merged)
        .iter()
        .filter(|(key, _)| matches!(key.0, LineIdentity::Entry(_)))
        .filter(|(key, _)| !local_keys.contains(key))
        .count()
}

pub fn merge_memory_index_3way(
    base: Option<&[u8]>,
    local: &[u8],
    remote: &[u8],
) -> (Vec<u8>, usize) {
    let remote_is_unchanged = base == Some(remote);
    if local == remote || remote_is_unchanged {
        return (local.to_vec(), 0);
    }
    let local_is_unchanged = base == Some(local);
    let local_is_new = base.is_none() && local.is_empty();
    if local_is_unchanged || local_is_new {
        return (remote.to_vec(), count_new_entries(local, remote));
    }

    let base_lines = base.map(keyed_lines).unwrap_or_default();
    let local_lines = keyed_lines(local);
    let remote_lines = keyed_lines(remote);
    let base_texts = texts_by_key(&base_lines);
    let local_texts = texts_by_key(&local_lines);
    let remote_texts = texts_by_key(&remote_lines);

    let resolved: Vec<(&LineKey, &str)> = local_lines
        .iter()
        .filter_map(|(key, local_text)| {
            let base_text = base_texts.get(key).copied();
            let local_is_unchanged = base_text == Some(local_text.as_str());
            match remote_texts.get(key).copied() {
                Some(remote_text) if local_is_unchanged => Some((key, remote_text)),
                Some(_) => Some((key, local_text.as_str())),
                None if local_is_unchanged => None,
                None => Some((key, local_text.as_str())),
            }
        })
        .collect();
    let kept: HashSet<&LineKey> = resolved.iter().map(|(key, _)| *key).collect();

    let mut first_anchor: Option<&LineKey> = None;
    let mut anchor: Option<&LineKey> = None;
    let mut before_first_anchor: Vec<&str> = Vec::new();
    let mut after_anchor: HashMap<&LineKey, Vec<&str>> = HashMap::new();
    let mut added = 0;
    for (key, remote_text) in &remote_lines {
        if kept.contains(key) {
            anchor = Some(key);
            first_anchor = first_anchor.or(Some(key));
            continue;
        }
        let is_in_local = local_texts.contains_key(key);
        let base_text = base_texts.get(key).copied();
        let local_deleted_it = base_text == Some(remote_text.as_str());
        if is_in_local || local_deleted_it {
            continue;
        }
        if matches!(key.0, LineIdentity::Entry(_)) {
            added += 1;
        }
        match anchor {
            Some(anchor) => after_anchor.entry(anchor).or_default().push(remote_text),
            None => before_first_anchor.push(remote_text),
        }
    }

    let mut merged_lines: Vec<&str> = Vec::new();
    for (key, text) in &resolved {
        if first_anchor == Some(*key) {
            merged_lines.append(&mut before_first_anchor);
        }
        merged_lines.push(text);
        if let Some(inserted) = after_anchor.get_mut(*key) {
            merged_lines.append(inserted);
        }
    }
    merged_lines.append(&mut before_first_anchor);

    let mut merged = String::new();
    for line in merged_lines {
        merged.push_str(line);
        merged.push('\n');
    }
    (merged.into_bytes(), added)
}

pub fn merge_memory_index(dest: &[u8], incoming: &[u8]) -> (Vec<u8>, usize) {
    let dest_lines = keyed_lines(dest);
    let incoming_entries: Vec<(LineKey, String)> = keyed_lines(incoming)
        .into_iter()
        .filter(|(key, _)| matches!(key.0, LineIdentity::Entry(_)))
        .collect();
    let incoming_texts = texts_by_key(&incoming_entries);

    if dest.is_empty() {
        return (incoming.to_vec(), incoming_entries.len());
    }

    let mut merged = String::new();
    for (key, text) in &dest_lines {
        let text = incoming_texts.get(key).copied().unwrap_or(text);
        merged.push_str(text);
        merged.push('\n');
    }

    let dest_keys: HashSet<&LineKey> = dest_lines.iter().map(|(key, _)| key).collect();
    let mut added = 0;
    for (key, text) in &incoming_entries {
        if dest_keys.contains(key) {
            continue;
        }
        merged.push_str(text);
        merged.push('\n');
        added += 1;
    }

    (merged.into_bytes(), added)
}

pub fn drop_entries_without_file(index: &[u8], memory_dir: &std::path::Path) -> Vec<u8> {
    let mut kept = String::new();
    let mut dropped_any = false;
    for line in parse(&String::from_utf8_lossy(index)) {
        let text = match line {
            IndexLine::Entry { text, .. } => {
                let file_is_gone = names_missing_sibling(&target_candidates(&text), memory_dir);
                if file_is_gone {
                    dropped_any = true;
                    continue;
                }
                text
            }
            IndexLine::Other(text) => text,
        };
        kept.push_str(&text);
        kept.push('\n');
    }
    if !dropped_any {
        return index.to_vec();
    }
    kept.into_bytes()
}

fn is_sibling_file_name(target: &str) -> bool {
    !target.is_empty() && !target.contains(['/', '\\', ':', '#', '?'])
}

fn names_missing_sibling(candidates: &[String], memory_dir: &std::path::Path) -> bool {
    let all_are_sibling_names = candidates
        .iter()
        .all(|candidate| is_sibling_file_name(candidate));
    if candidates.is_empty() || !all_are_sibling_names {
        return false;
    }
    !candidates
        .iter()
        .any(|candidate| memory_dir.join(candidate).is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn merge3(base: Option<&str>, local: &str, remote: &str) -> (String, usize) {
        let (merged, added) =
            merge_memory_index_3way(base.map(str::as_bytes), local.as_bytes(), remote.as_bytes());
        (String::from_utf8(merged).unwrap(), added)
    }

    #[test]
    fn recognizes_the_index_by_file_name() {
        assert!(is_memory_index(Path::new("projects/p/memory/MEMORY.md")));
        assert!(!is_memory_index(Path::new("projects/p/memory/fact.md")));
    }

    #[test]
    fn merging_the_same_entries_again_changes_nothing() {
        let one = b"# Memory index\n\n- [a](a.md) hook A\n- [b](b.md) hook B\n";
        let two = b"# Memory index\n\n- [b](b.md) hook B\n- [a](a.md) hook A\n";

        let (merged, added) = merge_memory_index(one, two);

        assert_eq!(merged, one.to_vec(), "same entries, so nothing to add");
        assert_eq!(added, 0);
        assert_eq!(merge_memory_index(&merged, one).0, merged);
        assert_eq!(merge_memory_index(&merged, two).0, merged);
    }

    #[test]
    fn both_machines_end_up_with_every_entry() {
        let mut machine_a = b"# Index\n\n- [a](a.md) from A\n".to_vec();
        let mut repo = machine_a.clone();
        let machine_b = b"# Index\n\n- [b](b.md) from B\n".to_vec();

        repo = merge_memory_index(&repo, &machine_b).0;
        let machine_b = merge_memory_index(&machine_b, &repo).0;
        machine_a = merge_memory_index(&machine_a, &repo).0;

        for index in [&machine_a, &machine_b, &repo] {
            let text = String::from_utf8(index.clone()).unwrap();
            assert!(text.contains("[a](a.md)"), "{text}");
            assert!(text.contains("[b](b.md)"), "{text}");
        }
        assert_eq!(merge_memory_index(&repo, &machine_a).0, repo);
        assert_eq!(merge_memory_index(&machine_a, &repo).0, machine_a);
    }

    #[test]
    fn headings_blank_lines_and_prose_are_kept_where_they_are() {
        let dest = b"# Memory index\n\n## Work\n- [a](a.md) hook A\n\n## Personal\n- [b](b.md) hook B\n\nSee also the README.\n";
        let incoming = b"- [a](a.md) hook A\n- [c](c.md) hook C\n";

        let (merged, added) = merge_memory_index(dest, incoming);

        assert_eq!(
            String::from_utf8(merged).unwrap(),
            "# Memory index\n\n## Work\n- [a](a.md) hook A\n\n## Personal\n- [b](b.md) hook B\n\nSee also the README.\n- [c](c.md) hook C\n"
        );
        assert_eq!(added, 1);
    }

    #[test]
    fn an_empty_index_takes_the_other_side_verbatim() {
        let incoming = b"# Index\n\n- [a](a.md) hook A\n";
        let (merged, added) = merge_memory_index(b"", incoming);
        assert_eq!(merged, incoming.to_vec());
        assert_eq!(added, 1);
    }

    #[test]
    fn a_sparser_index_cannot_drop_entries() {
        let rich = b"# Memory index\n\n- [a](a.md) hook A\n- [z](z.md) hook Z\n";
        let sparse = b"- [a](a.md) hook A\n";
        let (merged, added) = merge_memory_index(rich, sparse);
        let text = String::from_utf8(merged).unwrap();
        assert!(text.contains("[z](z.md)"));
        assert!(text.contains("# Memory index"));
        assert_eq!(added, 0);
    }

    #[test]
    fn only_entries_naming_a_missing_sibling_file_are_dropped() {
        let memory_dir = tempfile::TempDir::new().unwrap();
        std::fs::write(memory_dir.path().join("a.md"), "a").unwrap();
        let index = b"# Index\n- [a](a.md) kept\n- [gone](gone.md) dropped\n- [web](https://x.y/z.md) kept\n";

        let pruned = drop_entries_without_file(index, memory_dir.path());

        assert_eq!(
            String::from_utf8(pruned).unwrap(),
            "# Index\n- [a](a.md) kept\n- [web](https://x.y/z.md) kept\n"
        );
    }

    #[test]
    fn incoming_wins_per_entry_and_new_entries_are_counted() {
        let dest = b"- [a](a.md) OLD\n";
        let incoming = b"- [a](a.md) NEW\n- [b](b.md) added\n";
        let (merged, added) = merge_memory_index(dest, incoming);
        let text = String::from_utf8(merged).unwrap();
        assert!(text.contains("NEW") && !text.contains("OLD"));
        assert_eq!(added, 1);
    }

    #[test]
    fn two_entries_naming_the_same_file_both_survive_an_incoming_merge() {
        let dest = "- [q](b.md) plain\n- [y](b.md \"t\") titled\n";
        let incoming = "- [q](b.md) plain\n- [c](c.md) c\n";

        let (merged, added) = merge_memory_index(dest.as_bytes(), incoming.as_bytes());

        assert_eq!(
            String::from_utf8(merged).unwrap(),
            "- [q](b.md) plain\n- [y](b.md \"t\") titled\n- [c](c.md) c\n"
        );
        assert_eq!(added, 1);
    }

    #[test]
    fn entries_with_encoded_titled_angled_or_parenthesized_targets_are_kept() {
        let memory_dir = tempfile::TempDir::new().unwrap();
        for name in ["my note.md", "a (old).md", "b.md", "c(1).md"] {
            std::fs::write(memory_dir.path().join(name), "x").unwrap();
        }
        let index = "- [x](my%20note.md) enc\n- [y](b.md \"title\") titled\n- [z](<my note.md>) angle\n- [p](a (old).md) paren\n- [e](c\\(1\\).md) escaped\n- [t](b.md 'single') single\n- [q](b.md) plain\n";

        let pruned = drop_entries_without_file(index.as_bytes(), memory_dir.path());

        assert_eq!(String::from_utf8(pruned).unwrap(), index);
    }

    #[test]
    fn entries_with_any_list_marker_or_indent_are_pruned_when_their_file_is_gone() {
        let memory_dir = tempfile::TempDir::new().unwrap();
        let index = "# Index\n* [a](gone-a.md) star\n1. [b](gone-b.md) numbered\n  - [c](gone-c.md) indented\n- [d](gone%20d.md) encoded\nprose [e](gone-e.md)\n";

        let pruned = drop_entries_without_file(index.as_bytes(), memory_dir.path());

        assert_eq!(
            String::from_utf8(pruned).unwrap(),
            "# Index\nprose [e](gone-e.md)\n"
        );
    }

    #[test]
    fn a_pull_keeps_a_local_edit_to_an_existing_entry() {
        let base = "- [a](a.md) original\n";
        let local = "- [a](a.md) edited locally\n";

        assert_eq!(merge3(Some(base), local, base).0, local);
    }

    #[test]
    fn a_remote_edit_reaches_an_unchanged_local_entry() {
        let base = "- [a](a.md) original\n- [b](b.md) local note\n";
        let local = "- [a](a.md) original\n- [b](b.md) local note\n- [n](n.md) new\n";
        let remote = "- [a](a.md) edited remotely\n- [b](b.md) local note\n";

        assert_eq!(
            merge3(Some(base), local, remote).0,
            "- [a](a.md) edited remotely\n- [b](b.md) local note\n- [n](n.md) new\n"
        );
    }

    #[test]
    fn an_entry_edited_on_both_sides_keeps_the_local_text() {
        let base = "- [a](a.md) original\n- [b](b.md) b\n";
        let local = "- [a](a.md) local\n- [b](b.md) b\n- [l](l.md) l\n";
        let remote = "- [a](a.md) remote\n- [b](b.md) b\n";

        assert_eq!(
            merge3(Some(base), local, remote).0,
            "- [a](a.md) local\n- [b](b.md) b\n- [l](l.md) l\n"
        );
    }

    #[test]
    fn an_entry_deleted_on_one_side_and_unchanged_on_the_other_is_dropped() {
        let base = "- [a](a.md) a\n- [b](b.md) b\n- [c](c.md) c\n";
        let local = "- [a](a.md) a\n- [c](c.md) c\n- [l](l.md) l\n";
        let remote = "- [b](b.md) b\n- [c](c.md) c\n- [r](r.md) r\n";

        assert_eq!(
            merge3(Some(base), local, remote).0,
            "- [c](c.md) c\n- [r](r.md) r\n- [l](l.md) l\n"
        );
    }

    #[test]
    fn an_entry_edited_on_one_side_and_deleted_on_the_other_is_kept() {
        let base = "- [a](a.md) a\n- [b](b.md) b\n- [c](c.md) c\n";
        let local = "- [a](a.md) edited\n- [c](c.md) c\n- [l](l.md) l\n";
        let remote = "- [b](b.md) edited\n- [c](c.md) c\n- [r](r.md) r\n";

        let (merged, _) = merge3(Some(base), local, remote);

        assert!(merged.contains("- [a](a.md) edited\n"), "{merged}");
        assert!(merged.contains("- [b](b.md) edited\n"), "{merged}");
    }

    #[test]
    fn entries_added_on_both_sides_are_kept_and_remote_ones_are_counted() {
        let base = "- [q](b.md) plain\n";
        let local = "- [q](b.md) plain\n- [x](my%20note.md) enc\n- [y](b.md \"t\") titled\n";
        let remote = "- [q](b.md) plain\n- [c](c.md) from B\n";

        assert_eq!(
            merge3(Some(base), local, remote),
            (
                "- [q](b.md) plain\n- [c](c.md) from B\n- [x](my%20note.md) enc\n- [y](b.md \"t\") titled\n".to_string(),
                1
            )
        );
    }

    #[test]
    fn a_remote_heading_change_reaches_local() {
        let base = "# Old heading\n- [k](k.md) x\n";
        let local = "# Old heading\n- [k](k.md) x\n- [n](n.md) local\n";
        let remote = "# New heading\n\n## Section\n- [k](k.md) x\n";

        assert_eq!(
            merge3(Some(base), local, remote).0,
            "# New heading\n\n## Section\n- [k](k.md) x\n- [n](n.md) local\n"
        );
    }

    #[test]
    fn a_remote_entry_lands_under_its_section() {
        let base = "## Work\n- [a](a.md) a\n\n## Personal\n- [b](b.md) b\n";
        let local = "## Work\n- [a](a.md) a\n\n## Personal\n- [b](b.md) b\n- [l](l.md) l\n";
        let remote = "## Work\n- [a](a.md) a\n- [r](r.md) r\n\n## Personal\n- [b](b.md) b\n";

        assert_eq!(
            merge3(Some(base), local, remote).0,
            "## Work\n- [a](a.md) a\n- [r](r.md) r\n\n## Personal\n- [b](b.md) b\n- [l](l.md) l\n"
        );
    }

    #[test]
    fn without_a_base_both_sides_are_united_and_local_wins() {
        let local = "# Index\n- [a](a.md) local\n";
        let remote = "- [b](b.md) remote only\n- [a](a.md) remote\n";

        assert_eq!(
            merge3(None, local, remote),
            (
                "# Index\n- [b](b.md) remote only\n- [a](a.md) local\n".to_string(),
                1
            )
        );
    }

    #[test]
    fn an_empty_local_index_without_a_base_takes_the_remote_verbatim() {
        let remote = "# Index\n\n- [a](a.md) a";

        assert_eq!(merge3(None, "", remote), (remote.to_string(), 1));
    }

    #[test]
    fn merging_the_result_again_changes_nothing() {
        let base =
            "# Index\n\n## Work\n- [a](a.md) a\n- [b](b.md) b\n\n## Personal\n- [c](c.md) c\n";
        let local = "# My index\n\n## Work\n- [a](a.md) a local\n\n## Personal\n- [c](c.md) c\n- [l](l.md) l\n\n";
        let remote = "# Index\n\n## Work\n- [a](a.md) a\n- [b](b.md) b remote\n- [r](r.md) r\n\n## Personal\n\n- [c](c.md) c remote\n";

        let (merged, _) = merge3(Some(base), local, remote);

        assert_eq!(merge3(Some(base), &merged, remote), (merged.clone(), 0));
        assert_eq!(merge3(None, &merged, &merged), (merged.clone(), 0));
    }
}
