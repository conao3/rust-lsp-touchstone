//! docs/rules.md lists every finding code of src/codes.rs, and nothing else, with valid severities
//! and non-empty descriptions. No other module spells a code out, and the compiler reports a code
//! that no module uses.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

const AREAS: &[&str] = &[
    "framing",
    "jsonrpc",
    "lifecycle",
    "types",
    "capability",
    "sync",
    "positions",
    "cancel",
    "progress",
    "semantic-tokens",
    "client",
];

const VALID_SEVERITIES: &[&str] = &[
    "error",
    "warning",
    "error for requests, warning for notifications",
];

/// The `<area>/<name>` codes in `text` that start right after `quote` and end at the next one.
fn codes(text: &str, quote: char) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    for area in AREAS {
        let opening = format!("{quote}{area}/");
        for (start, _) in text.match_indices(&opening) {
            let rest = &text[start + 1..];
            let Some(end) = rest.find(quote) else {
                continue;
            };
            let name = &rest[area.len() + 1..end];
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                found.insert(rest[..end].to_string());
            }
        }
    }
    found
}

fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn strip_cfg_test(source: &str) -> &str {
    match source.find("#[cfg(test)]") {
        Some(pos) => &source[..pos],
        None => source,
    }
}

#[test]
fn every_code_is_documented() {
    let mut files = Vec::new();
    collect_rs_files(Path::new("src"), &mut files);
    files.sort();
    let table = Path::new("src/codes.rs");
    for path in files {
        if path == table || path.ends_with("tests.rs") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let spelled = codes(strip_cfg_test(&source), '"');
        assert!(
            spelled.is_empty(),
            "{} spells out codes that belong in src/codes.rs: {spelled:?}",
            path.display()
        );
    }
    let used = codes(&fs::read_to_string(table).unwrap(), '"');
    let rules = fs::read_to_string("docs/rules.md").unwrap();
    let documented = codes(&rules, '`');
    let missing: Vec<_> = used.difference(&documented).collect();
    let stale: Vec<_> = documented.difference(&used).collect();
    assert!(
        missing.is_empty(),
        "codes missing from docs/rules.md: {missing:?}"
    );
    assert!(
        stale.is_empty(),
        "codes in docs/rules.md that src/codes.rs does not have: {stale:?}"
    );

    let mut rows = 0usize;
    for line in rules.lines() {
        if !line.starts_with("| `") {
            continue;
        }
        let cols: Vec<&str> = line
            .trim()
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        assert_eq!(cols.len(), 3, "unexpected rule row format: {line}");
        assert!(
            VALID_SEVERITIES.contains(&cols[1]),
            "invalid severity {:?} in row: {line}",
            cols[1]
        );
        assert!(!cols[2].is_empty(), "empty description in row: {line}");
        rows += 1;
    }
    assert_eq!(
        rows,
        documented.len(),
        "table row count ({rows}) must match documented code count ({})",
        documented.len()
    );
}
