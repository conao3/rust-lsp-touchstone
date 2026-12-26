//! Publish dated check reports in a stable order, independent of the input paths.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use lsp_touchstone::check::{Outcome, Party, RuleResult};
use serde::{Deserialize, Serialize};

use crate::party_name;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Report {
    target: Party,
    errors: usize,
    warnings: usize,
    timed_out: bool,
    record_file: String,
    command: Vec<String>,
    command_exit_code: Option<i32>,
    rules: Vec<RuleResult>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "PascalCase")]
struct Score {
    passed: usize,
    total: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Run {
    date: String,
    name: String,
    target: Party,
    passed: bool,
    errors: usize,
    warnings: usize,
    timed_out: bool,
    capabilities: BTreeMap<String, Score>,
    artifact: String,
    record_file: String,
    command: Vec<String>,
    command_exit_code: Option<i32>,
}

fn valid_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    if bytes.len() != 10
        || bytes.iter().enumerate().any(|(i, b)| match i {
            4 | 7 => *b != b'-',
            _ => !b.is_ascii_digit(),
        })
    {
        return false;
    }
    let year = date[..4].parse::<u32>().unwrap();
    let leap = year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400));
    let days = match &date[5..7] {
        "02" if leap => 29,
        "02" => 28,
        "04" | "06" | "09" | "11" => 30,
        "01" | "03" | "05" | "07" | "08" | "10" | "12" => 31,
        _ => return false,
    };
    year > 0 && (1..=days).contains(&date[8..].parse::<u32>().unwrap())
}

fn read_run(path: &Path) -> io::Result<Run> {
    let invalid = |msg: &str| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {msg}", path.display()),
        )
    };
    let artifact = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let (date, name) = artifact
        .strip_suffix(".json")
        .and_then(|stem| stem.split_at_checked(10))
        .and_then(|(date, rest)| Some((date, rest.strip_prefix('-')?)))
        .filter(|(date, name)| valid_date(date) && !name.trim().is_empty())
        .ok_or_else(|| invalid("expected YYYY-MM-DD-NAME.json"))?;
    let report: Report =
        serde_json::from_slice(&fs::read(path)?).map_err(|err| invalid(&err.to_string()))?;
    let mut capabilities = BTreeMap::<String, Score>::new();
    let mut seen = BTreeSet::new();
    for rule in &report.rules {
        let (area, _) = rule
            .code
            .split_once('/')
            .filter(|(area, key)| !area.is_empty() && !key.is_empty())
            .ok_or_else(|| invalid("invalid rule code"))?;
        if !seen.insert(&rule.code) {
            return Err(invalid("duplicate rule code"));
        }
        let score = capabilities.entry(area.to_owned()).or_default();
        score.total += 1;
        score.passed += usize::from(rule.outcome != Outcome::Violated);
    }
    if capabilities.is_empty() {
        return Err(invalid("empty rule list"));
    }
    Ok(Run {
        date: date.into(),
        name: name.into(),
        target: report.target,
        passed: report.errors == 0 && !report.timed_out,
        errors: report.errors,
        warnings: report.warnings,
        timed_out: report.timed_out,
        capabilities,
        artifact: artifact.into(),
        record_file: report.record_file,
        command: report.command,
        command_exit_code: report.command_exit_code,
    })
}

fn cell(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        if r"\\|`*_~[]<>&".contains(c) {
            out.push('\\');
        }
        out.push(if c.is_control() { ' ' } else { c });
    }
    out
}

fn escape(value: &str) -> String {
    let mut out = String::new();
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

const NOTE: &str =
    "Scores count rules without errors out of listed rules. A rule may be unexercised.";

struct Table {
    header: Vec<String>,
    rows: Vec<Vec<String>>,
}

fn strings<const N: usize>(values: [&str; N]) -> Vec<String> {
    values.map(str::to_owned).to_vec()
}

fn scores(runs: &[Run]) -> Table {
    let areas: BTreeSet<_> = runs.iter().flat_map(|r| r.capabilities.keys()).collect();
    let mut header = strings(["Date", "Name", "Target", "Result", "Errors", "Warnings"]);
    header.extend(areas.iter().map(|area| area.to_string()));
    let rows = runs.iter().map(|run| {
        let result = if run.passed {
            "PASS"
        } else if run.timed_out {
            "FAIL (timeout)"
        } else {
            "FAIL"
        };
        let mut row = vec![
            run.date.clone(),
            run.name.clone(),
            party_name(run.target).into(),
            result.into(),
            run.errors.to_string(),
            run.warnings.to_string(),
        ];
        row.extend(areas.iter().map(|area| {
            run.capabilities
                .get(*area)
                .map_or_else(|| "n/a".into(), |s| format!("{}/{}", s.passed, s.total))
        }));
        row
    });
    Table {
        rows: rows.collect(),
        header,
    }
}

fn reproduction(runs: &[Run]) -> Table {
    let rows = runs.iter().map(|run| {
        let replay = [
            "lsp-touchstone",
            "check",
            "check-record",
            "--record-file",
            &run.record_file,
            "--target",
            party_name(run.target),
        ];
        vec![
            run.artifact.clone(),
            run.record_file.clone(),
            serde_json::to_string(&run.command).unwrap(),
            run.command_exit_code
                .map_or_else(|| "n/a".into(), |n| n.to_string()),
            serde_json::to_string(&replay).unwrap(),
        ]
    });
    Table {
        header: strings([
            "Artifact",
            "Record",
            "Command arguments (JSON)",
            "Exit",
            "Replay arguments (JSON)",
        ]),
        rows: rows.collect(),
    }
}

fn markdown(runs: &[Run]) -> String {
    let table = |table: Table| {
        let row = |cells: &[String]| {
            let cells: Vec<_> = cells.iter().map(|c| cell(c)).collect();
            format!("| {} |\n", cells.join(" | "))
        };
        let mut out = row(&table.header);
        out.push_str(&format!("|{}\n", "---|".repeat(table.header.len())));
        out.extend(table.rows.iter().map(|cells| row(cells)));
        out
    };
    format!(
        "# Conformance scoreboard\n\n{NOTE}\n\n{}\n## Reproduction\n\n{}",
        table(scores(runs)),
        table(reproduction(runs))
    )
}

fn html(runs: &[Run]) -> String {
    let table = |table: Table| {
        let row = |tag: &str, cells: &[String]| {
            let cells: String = cells
                .iter()
                .map(|c| format!("<{tag}>{}</{tag}>", escape(c)))
                .collect();
            format!("<tr>{cells}</tr>\n")
        };
        let body: String = table.rows.iter().map(|cells| row("td", cells)).collect();
        format!(
            "<table>\n<thead>\n{}</thead>\n<tbody>\n{body}</tbody>\n</table>\n",
            row("th", &table.header)
        )
    };
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>Conformance scoreboard</title>
<style>
:root {{ color-scheme: light dark; }}
body {{ font-family: sans-serif; margin: 2rem; }}
div {{ overflow-x: auto; }}
table {{ border-collapse: collapse; }}
th, td {{ border: 1px solid gray; padding: 0.3rem 0.6rem; text-align: left; }}
</style>
</head>
<body>
<h1>Conformance scoreboard</h1>
<p>{NOTE}</p>
<div>
{}</div>
<h2>Reproduction</h2>
<div>
{}</div>
</body>
</html>
"#,
        table(scores(runs)),
        table(reproduction(runs))
    )
}

pub fn generate(paths: &[PathBuf], dir: &Path) -> io::Result<()> {
    let mut runs = paths
        .iter()
        .map(|p| read_run(p))
        .collect::<io::Result<Vec<_>>>()?;
    runs.sort_by(|a, b| a.artifact.cmp(&b.artifact));
    for pair in runs.windows(2) {
        if pair[0].artifact == pair[1].artifact {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("duplicate artifact {}", pair[0].artifact),
            ));
        }
    }
    fs::create_dir_all(dir)?;
    fs::write(
        dir.join("scoreboard.json"),
        serde_json::to_string_pretty(&runs)? + "\n",
    )?;
    fs::write(dir.join("scoreboard.md"), markdown(&runs))?;
    fs::write(dir.join("scoreboard.html"), html(&runs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calendar_dates() {
        assert!(valid_date("2000-02-29"));
        for bad in [
            "1900-02-29",
            "2025-04-31",
            "2025-13-01",
            "2025-01-00",
            "2025-1-12",
            "2025-0é-1",
        ] {
            assert!(!valid_date(bad));
        }
    }

    #[test]
    fn markdown_keeps_untrusted_text_in_one_cell() {
        assert_eq!(cell("a|b\n<c>"), r"a\|b \<c\>");
    }

    #[test]
    fn html_escapes_untrusted_text() {
        assert_eq!(
            escape("<a href=\"x\">'&\n"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp; "
        );
    }
}
