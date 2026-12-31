use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};
use wt_core::{MAX_RUN_FAIL_TOKENS, MAX_RUN_PASS_TOKENS, RunOutput, estimate_tokens};

static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[PX^_][^\x1b]*\x1b\\|[ -/]*[@-Z\\-_])")
        .expect("valid ANSI regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReducerKind {
    VitestJest,
    Pytest,
    Cargo,
    GoTest,
    Tsc,
    Eslint,
    PackageManager,
    Generic,
}

pub fn detect_reducer(cmd: &str) -> ReducerKind {
    let words: Vec<&str> = cmd
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | ';' | '&' | '|'))
        .filter(|word| !word.is_empty())
        .collect();
    if words
        .windows(2)
        .any(|pair| pair[0].rsplit('/').next() == Some("go") && pair[1] == "test")
    {
        return ReducerKind::GoTest;
    }
    words
        .into_iter()
        .filter_map(|word| word.rsplit('/').next())
        .find_map(|word| match word {
            "vitest" | "jest" => Some(ReducerKind::VitestJest),
            "pytest" | "py.test" => Some(ReducerKind::Pytest),
            "cargo" => Some(ReducerKind::Cargo),
            "tsc" => Some(ReducerKind::Tsc),
            "eslint" => Some(ReducerKind::Eslint),
            _ => None,
        })
        .unwrap_or_else(|| {
            if cmd.split_whitespace().any(|word| {
                matches!(
                    word.rsplit('/').next(),
                    Some("npm" | "pnpm" | "yarn" | "bun" | "bunx" | "uv" | "pip" | "pip3")
                )
            }) {
                ReducerKind::PackageManager
            } else {
                ReducerKind::Generic
            }
        })
}

pub fn strip_ansi_and_progress(raw: &str) -> String {
    ANSI.replace_all(raw, "")
        .split_inclusive('\n')
        .flat_map(|line| {
            let (body, newline) = line.strip_suffix('\n').map_or((line, ""), |body| {
                (body.strip_suffix('\r').unwrap_or(body), "\n")
            });
            let visible = body
                .rsplit('\r')
                .find(|part| !part.is_empty())
                .unwrap_or("");
            [visible, newline]
        })
        .collect()
}

pub fn compute_fingerprint(errors: &[String]) -> String {
    static VOLATILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b\d{4}-\d{2}-\d{2}[T\x20]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
            r"|\b\d{2}:\d{2}:\d{2}(?:[.,]\d+)?\b",
            r"|\b\d+(?:\.\d+)?\s*(?:ms|s|µs|us|ns|seconds?|milliseconds?)\b",
            r"|\b(?:pid\s*[:=#]?\s*\d+|(?:node|process)\s*\(\d+\))",
            r#"|(?:/(?:private/)?(?:tmp|var/tmp|var/folders|dev/shm)/)[^\s:'"<>(),;\x60]+"#,
        ))
        .expect("valid failure normalization regex")
    });
    let mut hash = Sha256::new();
    for error in errors {
        let clean = strip_ansi_and_progress(error);
        let normalized = VOLATILE.replace_all(&clean, "<volatile>");
        let normalized = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
        hash.update(normalized.as_bytes());
        hash.update(b"\n");
    }
    format!("{:x}", hash.finalize())
}

impl ReducerKind {
    fn pass_summary(self, line: &str) -> bool {
        match self {
            Self::VitestJest => line.starts_with("Tests:") || line.starts_with("Tests "),
            Self::Pytest => line.contains(" passed") && line.contains(" in "),
            Self::Cargo => line.starts_with("test result:") || line.starts_with("Finished "),
            Self::GoTest => {
                line == "PASS" || line.starts_with("ok\t") || line.starts_with("ok  \t")
            }
            Self::Tsc | Self::Eslint | Self::Generic => false,
            Self::PackageManager => line.starts_with("Done in") || line.starts_with("Resolved "),
        }
    }

    fn diagnostic(self, line: &str) -> bool {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("error")
            || lower.contains("assertionerror")
            || lower.contains("fatal:")
        {
            return true;
        }
        match self {
            Self::VitestJest => {
                line.starts_with("FAIL")
                    || line.starts_with(['×', '✕', '●'])
                    || lower.starts_with("expected:")
                    || lower.starts_with("received:")
            }
            Self::Pytest => line.starts_with("FAILED ") || line.starts_with("E "),
            Self::Cargo => {
                line.starts_with("panicked at")
                    || line.contains(" panicked at ")
                    || line.starts_with("-->")
                    || line.ends_with(" ... FAILED")
            }
            Self::GoTest => {
                line.starts_with("--- FAIL:")
                    || line.starts_with("FAIL\t")
                    || line.starts_with("panic:")
                    || line.contains("WARNING: DATA RACE")
                    || line.contains(".go:")
            }
            Self::Tsc => lower.contains("error ts"),
            Self::Eslint => lower.split_whitespace().any(|word| word == "error"),
            Self::PackageManager => lower.contains("err_") || lower.starts_with("npm err!"),
            Self::Generic => lower.starts_with("fail"),
        }
    }
}

pub fn reduce_output(
    cmd: &str,
    exit_code: i32,
    raw: &str,
    duration_ms: u64,
    log_path: PathBuf,
) -> RunOutput {
    let kind = detect_reducer(cmd);
    let mut output = RunOutput {
        ok: exit_code == 0,
        exit: exit_code,
        ms: duration_ms,
        summary: None,
        fingerprint: None,
        repeat_count: None,
        same_as: None,
        errors: Vec::new(),
        cursor: None,
        truncated: false,
        log: log_path,
    };
    let lines = raw.lines().enumerate().filter_map(|(index, line)| {
        let clean = strip_ansi_and_progress(line);
        let line = clean.trim();
        (!line.is_empty()).then(|| (index, line.to_owned()))
    });
    if output.ok {
        output.summary = Some(
            lines
                .filter(|(_, line)| kind.pass_summary(line))
                .last()
                .map_or_else(|| "Passed".into(), |(_, line)| line),
        );
        if !fits(&output, MAX_RUN_PASS_TOKENS) {
            output.summary = Some("Passed".into());
            if !fits(&output, MAX_RUN_PASS_TOKENS) {
                output.summary = None;
            }
        }
        return output;
    }

    let lines: Vec<_> = lines.collect();
    let mut diagnostics: Vec<_> = lines
        .iter()
        .filter(|(_, line)| kind.diagnostic(line))
        .collect();
    if diagnostics.is_empty() {
        diagnostics.extend(&lines);
    }
    let errors: Vec<_> = diagnostics.iter().map(|(_, line)| line.clone()).collect();
    output.fingerprint = Some(compute_fingerprint(&errors));

    for (position, (index, line)) in diagnostics.iter().enumerate() {
        output.truncated = position + 1 < diagnostics.len();
        output.cursor = diagnostics.get(position + 1).map(|(next, _)| *next);
        output.errors.push(line.clone());
        if !fits(&output, MAX_RUN_FAIL_TOKENS) {
            output.errors.pop();
            output.truncated = true;
            output.cursor = Some(*index);
            if output.errors.is_empty() {
                output.errors.push(line.chars().take(160).collect());
                if !fits(&output, MAX_RUN_FAIL_TOKENS) {
                    output.errors.clear();
                }
            }
            break;
        }
    }
    output
}

fn fits(output: &RunOutput, limit: usize) -> bool {
    // PathBuf JSON serialization requires UTF-8. Count its lossy display for budgeting.
    serde_json::to_string(output).map_or_else(
        |_| {
            let mut output = output.clone();
            output.log = output.log.to_string_lossy().into_owned().into();
            fits(&output, limit)
        },
        |json| estimate_tokens(&json) <= limit,
    )
}
