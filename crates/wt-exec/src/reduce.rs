use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};
use wt_core::{MAX_RUN_FAIL_TOKENS, MAX_RUN_PASS_TOKENS, RunOutput, estimate_tokens};

use crate::redact::Redactor;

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
}

static TSC_ERROR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\berror TS\d+:").expect("valid TypeScript diagnostic regex"));
static ESLINT_RULE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\d+:\d+\s+(error|warning)\s+").expect("valid ESLint rule regex")
});
static PYTEST_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^(?:.+\.py:\d+(?::|$)|File ".+\.py", line \d+)"#)
        .expect("valid pytest frame regex")
});
static RUST_FRAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d+:\s+(.+)").expect("valid Rust frame regex"));

fn lines(
    kind: ReducerKind,
    raw: &str,
    offset: usize,
    redactor: Option<&Redactor>,
) -> Vec<(usize, String)> {
    let mut lines = Vec::new();
    let clean = |line: &str| {
        let line = strip_ansi_and_progress(line);
        match redactor {
            Some(redactor) => redactor.redact_text(line),
            None => line,
        }
    };
    for (index, raw) in raw.lines().enumerate() {
        let index = offset + index;
        if kind == ReducerKind::GoTest
            && raw.starts_with('{')
            && let Ok(event) = serde_json::from_str::<serde_json::Value>(raw)
        {
            if let Some(output) = event.get("Output").and_then(serde_json::Value::as_str) {
                lines.extend(output.lines().map(|line| (index, clean(line))));
            }
        } else {
            lines.push((index, clean(raw)));
        }
    }
    lines
}

fn diagnostics(kind: ReducerKind, lines: &[(usize, String)]) -> Vec<(usize, String)> {
    let wrapped = matches!(kind, ReducerKind::Generic | ReducerKind::PackageManager);
    let mut selected = Vec::new();
    let mut jest_failure = false;
    let mut jest_frame = false;
    let mut rust_message = false;
    let mut rust_frame = false;
    let mut rust_location = false;
    let mut pytest_frame = None;
    let mut eslint_file = None;
    let mut tsc_continuation = false;

    for (index, raw) in lines {
        let line = raw.trim();
        let indented = raw.starts_with(char::is_whitespace);
        let lower = line.to_ascii_lowercase();
        let mut keep = lower.starts_with("error")
            || lower.contains("assertionerror")
            || lower.contains("fatal:");

        if kind == ReducerKind::VitestJest || wrapped {
            let fail_header = line.starts_with("FAIL ") || line.starts_with(['×', '✕', '●']);
            if fail_header || line == "FAIL" {
                jest_failure = true;
                jest_frame = false;
                keep |= fail_header;
            }
            if jest_failure {
                keep |= ["TypeError:", "Error:", "AssertionError:"]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
                    || lower.starts_with("expected:")
                    || lower.starts_with("received:");
                if !jest_frame
                    && (line.starts_with("at ") || line.starts_with('❯'))
                    && !line.contains("node:internal")
                    && !line.contains("node_modules/")
                {
                    keep = true;
                    jest_frame = true;
                }
                if line.starts_with("Test Suites:") || line.starts_with("Tests:") {
                    jest_failure = false;
                }
            }
        }

        if kind == ReducerKind::Cargo || wrapped {
            keep |= rust_location && line.starts_with("at ");
            rust_location = false;
            if line.contains("panicked at") {
                rust_message = line.ends_with(':');
                rust_frame = true;
                keep = true;
            } else if line.starts_with("stack backtrace:") || line.starts_with("note:") {
                rust_message = false;
            } else if let Some(frame) = RUST_FRAME.captures(line) {
                rust_message = false;
                let symbol = &frame[1];
                if rust_frame
                    && !["std::", "core::", "alloc::", "__rustc", "__rust_"]
                        .iter()
                        .any(|prefix| symbol.starts_with(prefix))
                {
                    keep = true;
                    rust_frame = false;
                    rust_location = true;
                }
            } else if rust_message {
                rust_message = !line.is_empty();
                keep |= rust_message;
            }
            keep |= line.starts_with("-->") || line.ends_with(" ... FAILED");
        }

        if kind == ReducerKind::Pytest {
            if PYTEST_FRAME.is_match(line) {
                pytest_frame = Some((*index, line.to_owned()));
            }
            if line.starts_with("E ") {
                selected.extend(pytest_frame.take());
                keep = true;
            }
            keep |= line.starts_with("FAILED ");
        }

        if kind == ReducerKind::GoTest {
            keep |= line.starts_with("--- FAIL:")
                || line.starts_with("FAIL\t")
                || line.starts_with("panic:")
                || line.contains("WARNING: DATA RACE")
                || line.starts_with("Read at ")
                || line.starts_with("Write at ")
                || line.starts_with("Previous write at ")
                || line.starts_with("Previous read at ")
                || line.contains(".go:");
        }

        if kind == ReducerKind::Tsc || wrapped {
            let tsc_error = TSC_ERROR.is_match(line);
            tsc_continuation = tsc_error || (tsc_continuation && indented && !line.is_empty());
            keep |= tsc_continuation;
        }

        if kind == ReducerKind::Eslint || wrapped {
            if ESLINT_RULE.is_match(line) {
                let context =
                    eslint_file.map_or_else(|| line.to_owned(), |file| format!("{file}: {line}"));
                selected.push((*index, context));
                continue;
            }
            if !indented {
                eslint_file = (!line.is_empty()
                    && (kind == ReducerKind::Eslint || line.contains(['/', '.'])))
                .then_some(line);
            }
            keep |=
                kind == ReducerKind::Eslint && lower.split_whitespace().any(|word| word == "error");
        }

        if wrapped {
            let npm_error = lower
                .strip_prefix("npm err! ")
                .or_else(|| lower.strip_prefix("npm error "));
            keep |= lower.contains("err_")
                || npm_error.is_some_and(|message| {
                    !["code ", "command ", "path ", "lifecycle ", "a complete log"]
                        .iter()
                        .any(|prefix| message.starts_with(prefix))
                });
        }
        keep |= kind == ReducerKind::Generic && lower.starts_with("fail") && lower.len() > 4;
        if keep {
            selected.push((*index, line.to_owned()));
        }
    }
    selected
}

pub fn reduce_output(
    cmd: &str,
    exit_code: i32,
    raw: &str,
    duration_ms: u64,
    log_path: PathBuf,
) -> RunOutput {
    reduce_segments(
        cmd,
        exit_code,
        &[(raw, 0)],
        None,
        duration_ms,
        log_path,
        None,
    )
}

pub(crate) fn reduce_segments(
    cmd: &str,
    exit_code: i32,
    segments: &[(&str, usize)],
    first_omitted_line: Option<usize>,
    duration_ms: u64,
    log_path: PathBuf,
    redactor: Option<&Redactor>,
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
        truncated: first_omitted_line.is_some(),
        log: log_path,
    };
    let segments: Vec<_> = segments
        .iter()
        .map(|(raw, offset)| lines(kind, raw, *offset, redactor))
        .collect();
    if output.ok {
        output.summary = Some(
            segments
                .iter()
                .flatten()
                .rev()
                .map(|(_, line)| line.trim())
                .find(|line| kind.pass_summary(line))
                .unwrap_or("Passed")
                .to_owned(),
        );
        if !fits(&output, MAX_RUN_PASS_TOKENS) {
            output.summary = Some("Passed".into());
            if !fits(&output, MAX_RUN_PASS_TOKENS) {
                output.summary = None;
            }
        }
        return output;
    }

    // For bounded capture, prioritize visible diagnostics nearest the end of the command.
    let mut selected: Vec<_> = segments
        .iter()
        .rev()
        .flat_map(|lines| diagnostics(kind, lines))
        .collect();
    if selected.is_empty() {
        selected = segments
            .iter()
            .rev()
            .flatten()
            .filter(|(_, line)| !line.trim().is_empty())
            .map(|(index, line)| (*index, line.trim().to_owned()))
            .collect();
        // Identical retained progress cannot identify failures in the omitted output.
        if first_omitted_line.is_none() {
            let fallback = selected
                .iter()
                .map(|(_, line)| line.clone())
                .collect::<Vec<_>>();
            output.fingerprint = Some(compute_fingerprint(&fallback));
        }
    } else {
        let mut ordered = selected.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(index, _)| index);
        let errors = ordered
            .into_iter()
            .map(|(_, line)| line.clone())
            .collect::<Vec<_>>();
        output.fingerprint = Some(compute_fingerprint(&errors));
    }

    output.cursor = first_omitted_line;
    for (position, (index, line)) in selected.iter().enumerate() {
        let previous_cursor = output.cursor;
        let next = selected.get(position + 1).map(|(index, _)| *index);
        output.cursor = first_omitted_line.into_iter().chain(next).min();
        output.truncated = output.cursor.is_some();
        output.errors.push(line.clone());
        if !fits(&output, MAX_RUN_FAIL_TOKENS) {
            output.errors.pop();
            output.truncated = true;
            output.cursor = previous_cursor.into_iter().chain(Some(*index)).min();
            if output.errors.is_empty() {
                let lower = line.to_ascii_lowercase();
                let start = lower
                    .find("fatal:")
                    .or_else(|| lower.find("error ts"))
                    .unwrap_or(0);
                output
                    .errors
                    .push(line[start..].chars().take(160).collect());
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
