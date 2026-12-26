//! Publish dated check reports in a stable order, independent of the input paths.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use lsp_touchstone::check::{Outcome, Party, RuleResult};
use serde::{Deserialize, Serialize};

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

fn markdown(runs: &[Run]) -> String {
    let areas: BTreeSet<_> = runs.iter().flat_map(|r| r.capabilities.keys()).collect();
    let mut out = String::from(
        "# Conformance scoreboard\n\nScores count rules without errors out of listed rules. A rule may be unexercised.\n\n| Date | Name | Target | Result | Errors | Warnings |",
    );
    for area in &areas {
        out.push_str(&format!(" {} |", cell(area)));
    }
    out.push_str(&format!("\n|{}\n", "---|".repeat(6 + areas.len())));
    for run in runs {
        let result = if run.passed {
            "PASS"
        } else if run.timed_out {
            "FAIL (timeout)"
        } else {
            "FAIL"
        };
        let target = match run.target {
            Party::Server => "server",
            Party::Client => "client",
            Party::Both => "both",
        };
        out.push_str(&format!(
            "| {} | {} | {target} | {result} | {} | {} |",
            run.date,
            cell(&run.name),
            run.errors,
            run.warnings
        ));
        for area in &areas {
            match run.capabilities.get(*area) {
                Some(s) => out.push_str(&format!(" {}/{} |", s.passed, s.total)),
                None => out.push_str(" n/a |"),
            }
        }
        out.push('\n');
    }
    out.push_str("\n## Reproduction\n\n| Artifact | Record | Command arguments (JSON) | Exit |\n|---|---|---|---|\n");
    for run in runs {
        let command = serde_json::to_string(&run.command).unwrap();
        let exit = run
            .command_exit_code
            .map_or_else(|| "n/a".into(), |n| n.to_string());
        out.push_str(&format!(
            "| {} | {} | {} | {exit} |\n",
            cell(&run.artifact),
            cell(&run.record_file),
            cell(&command)
        ));
    }
    out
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
    fs::write(dir.join("scoreboard.md"), markdown(&runs))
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
}
