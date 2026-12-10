//! Saved compiler timing reports.

use std::{
    fmt::Write,
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

use serde::Deserialize;

use super::{file_link, markdown};
use crate::grouped_integer;

#[derive(Deserialize)]
struct Sarif {
    runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    #[serde(default)]
    invocations: Vec<Invocation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Invocation {
    execution_successful: Option<bool>,
    end_time_utc: Option<String>,
    properties: Option<Properties>,
}

#[derive(Deserialize)]
struct Properties {
    #[serde(rename = "gcc/timeReport")]
    timing: Option<Report>,
}

#[derive(Deserialize)]
struct Report {
    timevars: Vec<Timer>,
}

#[derive(Deserialize)]
struct Timer {
    name: String,
    elapsed: Elapsed,
}

#[derive(Deserialize)]
struct Elapsed {
    wall: Option<f64>,
}

impl Timer {
    fn milliseconds(&self) -> Option<u64> {
        let seconds = self.elapsed.wall?;
        (seconds >= 0.0 && seconds.is_finite()).then(|| (seconds * 1_000.0).round() as u64)
    }
}

/// A report deliberately named after the complete object filename.
pub(super) fn sidecar(output: &Path) -> PathBuf {
    output.with_added_extension("sarif")
}

/// SARIF paths associated with the compile command, in order of preference.
pub(super) fn compiler_reports(output: &Path, source: &Path, args: &[String]) -> Vec<PathBuf> {
    let mut reports = args
        .iter()
        .rev()
        .filter_map(|arg| {
            let options = arg
                .strip_prefix("-fdiagnostics-add-output=sarif:")
                .or_else(|| arg.strip_prefix("-fdiagnostics-set-output=sarif:"))?;
            let file = options
                .split(',')
                .find_map(|option| option.strip_prefix("file="))?;
            (!file.is_empty()).then(|| PathBuf::from(file))
        })
        .collect::<Vec<_>>();

    // GCC's default SARIF basename is the output stem plus the source suffix.
    let mut default = output.with_extension("");
    if let Some(extension) = source.extension() {
        default = default.with_added_extension(extension);
    }
    reports.push(default.with_added_extension("sarif"));
    reports
}

fn read_report(path: &Path) -> Option<(Option<String>, Report)> {
    if !path.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let sarif: Sarif = serde_json::from_reader(BufReader::new(file)).ok()?;
    sarif
        .runs
        .into_iter()
        .flat_map(|run| run.invocations)
        .filter(|invocation| invocation.execution_successful != Some(false))
        .filter_map(|invocation| {
            let report = invocation.properties?.timing?;
            report
                .timevars
                .iter()
                .any(|timer| timer.milliseconds().is_some())
                .then_some((invocation.end_time_utc, report))
        })
        .max_by(|(left, _), (right, _)| left.cmp(right))
}

pub(super) fn render<'a>(out: &mut String, mut paths: impl Iterator<Item = &'a Path>) -> bool {
    let Some((path, (date, report))) =
        paths.find_map(|path| read_report(path).map(|report| (path, report)))
    else {
        return false;
    };

    let label = path.file_name().unwrap_or_default().to_string_lossy();
    writeln!(out, "GCC timing report · {}\n", file_link(&label, path)).unwrap();
    if let Some(date) = date {
        writeln!(out, "Captured {}\n", markdown(&date)).unwrap();
    }
    let mut phases = Vec::new();
    let mut passes = Vec::new();
    for timer in &report.timevars {
        let Some(ms) = timer.milliseconds() else {
            continue;
        };
        if timer.name == "TOTAL" {
            writeln!(out, "Compiler wall time: {} ms\n", grouped_integer(ms)).unwrap();
        } else if let Some(phase) = timer.name.strip_prefix("phase ") {
            phases.push((phase, ms));
        } else {
            passes.push((timer.name.as_str(), ms));
        }
    }

    table(out, "Phases", "Phase", &phases);
    passes.sort_by_key(|&(_, ms)| std::cmp::Reverse(ms));
    table(out, "Passes and other timers", "Timer", &passes);
    true
}

fn table(out: &mut String, title: &str, column: &str, rows: &[(&str, u64)]) {
    if rows.is_empty() {
        return;
    }
    writeln!(out, "## {title}\n\n| {column} | Wall ms |\n| --- | ---: |").unwrap();
    for &(name, ms) in rows {
        writeln!(out, "| {} | {} |", markdown(name), grouped_integer(ms)).unwrap();
    }
    out.push('\n');
}
