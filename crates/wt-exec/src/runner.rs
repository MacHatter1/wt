use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use wt_core::{ErrorCode, WtResult};

use crate::log::{create_regular_log_no_follow, open_read_no_follow};
use crate::redact::{CHUNK_SIZE, Redactor};
use crate::reduce::reduce_segments;
use crate::{error, validate_component};

const HEAD_LIMIT: usize = 64 * 1024;
const TAIL_LIMIT: usize = 192 * 1024;

#[derive(Default)]
struct Preview {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted_lines: usize,
    omitted: bool,
}

impl Preview {
    fn push(&mut self, bytes: &[u8]) {
        let (head, rest) = bytes.split_at(bytes.len().min(HEAD_LIMIT - self.head.len()));
        self.head.extend_from_slice(head);

        let overflow = (self.tail.len() + rest.len()).saturating_sub(TAIL_LIMIT);
        let from_tail = overflow.min(self.tail.len());
        let from_rest = overflow - from_tail;
        for byte in self
            .tail
            .drain(..from_tail)
            .chain(rest[..from_rest].iter().copied())
        {
            self.omitted = true;
            self.omitted_lines += usize::from(byte == b'\n');
        }
        self.tail.extend(&rest[from_rest..]);
    }

    fn reduce(
        mut self,
        redactor: &Redactor,
        cmd: &str,
        exit_code: i32,
        ms: u64,
        relative_log: PathBuf,
    ) -> wt_core::RunOutput {
        if !self.omitted {
            self.head.extend(self.tail);
            return reduce_segments(
                cmd,
                exit_code,
                &[(&String::from_utf8_lossy(&self.head), 0)],
                None,
                ms,
                relative_log,
                Some(redactor),
            );
        }

        let first_omitted_line = self.head.iter().filter(|&&byte| byte == b'\n').count();
        let tail_line = first_omitted_line + self.omitted_lines;
        let tail = self.tail.make_contiguous();
        reduce_segments(
            cmd,
            exit_code,
            &[
                (&String::from_utf8_lossy(&self.head), 0),
                (&String::from_utf8_lossy(tail), tail_line),
            ],
            Some(first_omitted_line),
            ms,
            relative_log,
            Some(redactor),
        )
    }
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub cwd: PathBuf,
    pub cmd: String,
    pub run_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogPage {
    pub lines: Vec<String>,
    pub next_cursor: Option<usize>,
    pub eof: bool,
    /// Exact at EOF, otherwise the number of lines observed through the lookahead line.
    pub total_lines: usize,
    pub truncated: bool,
}

const EXECUTION_ENV_KEYS: &[&str] = &[
    "PATH",
    "IFS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "SHELL",
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "PYTHONHOME",
    "PYTHONUSERBASE",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTFLAGS",
    "CARGO_BUILD_RUSTC",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_HOME",
    "RUBYOPT",
    "RUBYLIB",
    "PERL5OPT",
    "PERL5LIB",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "GOFLAGS",
    "GOPATH",
    "GOBIN",
    "CC",
    "CXX",
    "LD",
    "AR",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "BROWSER",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
];

const EXECUTION_ENV_PREFIXES: &[&str] = &[
    "DYLD_",
    "LD_",
    "GIT_",
    "NPM_CONFIG_",
    "YARN_",
    "PNPM_",
    "UV_",
];

fn is_execution_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    EXECUTION_ENV_KEYS.contains(&upper.as_str())
        || EXECUTION_ENV_PREFIXES
            .iter()
            .any(|prefix| upper.starts_with(prefix))
}

pub fn load_env_file(path: &Path) -> WtResult<BTreeMap<String, String>> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err.into()),
    };
    let mut env = BTreeMap::new();
    for (index, line) in raw.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let invalid = || {
            error(
                ErrorCode::InvalidArgs,
                format!("Invalid .env.wt line {}", index + 1),
            )
        };
        let line = line.strip_prefix("export ").unwrap_or(line);
        let (key, value) = line.split_once('=').ok_or_else(invalid)?;
        let key = key.trim();
        if key.is_empty()
            || key.as_bytes()[0].is_ascii_digit()
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            || value.contains('\0')
        {
            return Err(invalid());
        }
        let value = value.trim();
        let value = match value.chars().next() {
            Some(quote @ ('\'' | '"')) => value
                .strip_prefix(quote)
                .and_then(|rest| rest.rsplit_once(quote))
                .filter(|(_, tail)| tail.trim().is_empty() || tail.trim_start().starts_with('#'))
                .map(|(content, _)| content)
                .ok_or_else(invalid)?,
            _ => value
                .char_indices()
                .zip(value.char_indices().skip(1))
                .find(|((_, previous), (_, ch))| previous.is_whitespace() && *ch == '#')
                .map_or(value, |(_, (index, _))| value[..index].trim_end()),
        };
        if path.file_name().is_some_and(|name| name == ".env.wt") && is_execution_env_key(key) {
            continue;
        }
        env.insert(key.to_owned(), value.to_owned());
    }
    Ok(env)
}

pub fn run_in_workspace(opts: RunOptions) -> WtResult<wt_core::RunOutput> {
    run_in_workspace_with_redactions(opts, &[])
}

/// Runs a command with additional literal secrets to redact from captured output.
pub fn run_in_workspace_with_redactions(
    opts: RunOptions,
    extra_redactions: &[String],
) -> WtResult<wt_core::RunOutput> {
    validate_component(&opts.run_id)?;
    if opts.run_id.len() > 128 {
        return Err(error(ErrorCode::InvalidArgs, "Run ID exceeds 128 bytes"));
    }
    let env = load_env_file(&opts.cwd.join(".env.wt"))?;
    let relative_log = PathBuf::from(".wt/logs").join(format!("{}.log", opts.run_id));
    let mut redactor = Redactor::new(&env, extra_redactions, 4);
    let mut log = BufWriter::new(create_regular_log_no_follow(&opts.cwd, &relative_log)?);
    let mut preview = Preview::default();
    let mut capture = |bytes: &[u8]| {
        log.write_all(bytes)?;
        preview.push(bytes);
        Ok(())
    };
    let start = Instant::now();
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let stderr = OwnedFd::from(writer.try_clone()?);
    let stdout = OwnedFd::from(writer);
    let mut child = Command::new("/bin/sh")
        .args(["-c", &opts.cmd])
        .current_dir(&opts.cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .spawn()?;
    let mut buf = [0; CHUNK_SIZE];
    let status = loop {
        if let Some(status) = child.try_wait()? {
            // Read bytes already queued at exit without waiting for descendants
            // that inherited a copy of stdout or stderr.
            let mut queued: libc::c_int = 0;
            if unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut queued) } == -1 {
                return Err(io::Error::last_os_error().into());
            }
            let mut queued = (&mut reader).take(queued as u64);
            loop {
                let n = queued.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                redactor.push(&buf[..n], false, &mut capture)?;
            }
            break status;
        }
        match reader.read(&mut buf) {
            Ok(0) => break child.wait()?,
            Ok(n) => {
                redactor.push(&buf[..n], false, &mut capture)?;
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err.into()),
        }
    };
    let ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    redactor.push(&[], true, &mut capture)?;
    log.flush()?;
    Ok(preview.reduce(
        &redactor,
        &opts.cmd,
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)),
        ms,
        relative_log,
    ))
}

/// Reads a zero-based raw line cursor. A zero-sized page leaves the cursor unchanged.
pub fn read_log_page(log_path: &Path, cursor: usize, max_lines: usize) -> WtResult<LogPage> {
    read_page(
        BufReader::new(open_read_no_follow(log_path)?),
        cursor,
        max_lines,
    )
}

fn read_page(mut reader: impl BufRead, cursor: usize, max_lines: usize) -> WtResult<LogPage> {
    let mut lines = Vec::new();
    const MAX_LINE_CHARS: usize = 512;
    const MARKER: &str = "... [truncated]";
    let mut total_lines = 0;
    let mut truncated = false;
    const PREFIX_BYTES: usize = (MAX_LINE_CHARS + 1) * 4 + 1;
    let mut prefix = Vec::with_capacity(PREFIX_BYTES);
    let mut partial_line = false;
    loop {
        let chunk = reader.fill_buf()?;
        let end = chunk.is_empty();
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let body_len = newline.unwrap_or(chunk.len());
        let selected = total_lines >= cursor && lines.len() < max_lines;
        if selected {
            let keep = body_len.min(PREFIX_BYTES - prefix.len());
            prefix.extend_from_slice(&chunk[..keep]);
        }
        partial_line |= body_len != 0;
        reader.consume(body_len + usize::from(newline.is_some()));
        if newline.is_some() || (end && partial_line) {
            if selected {
                let body = if prefix.len() < PREFIX_BYTES {
                    prefix.strip_suffix(b"\r").unwrap_or(&prefix)
                } else {
                    &prefix
                };
                let line = String::from_utf8_lossy(body);
                if line.chars().nth(MAX_LINE_CHARS).is_some() {
                    let mut excerpt: String =
                        line.chars().take(MAX_LINE_CHARS - MARKER.len()).collect();
                    excerpt.push_str(MARKER);
                    lines.push(excerpt);
                    truncated = true;
                } else {
                    lines.push(line.into_owned());
                }
                prefix.clear();
            }
            total_lines += 1;
            partial_line = false;
        }
        if end || total_lines > cursor.saturating_add(max_lines) {
            break;
        }
    }
    let next = cursor.saturating_add(lines.len());
    let eof = next >= total_lines;
    Ok(LogPage {
        lines,
        next_cursor: (!eof).then_some(next),
        eof,
        total_lines,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_page_stops_after_lookahead_without_reading_to_eof() {
        struct Unreadable;
        impl Read for Unreadable {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read past page lookahead"))
            }
        }

        for (offset, limit, input) in [
            (0, 0, "next\n"),
            (0, 1, "first\nnext\n"),
            (2, 1, "skip\nskip\nfirst\nnext\n"),
        ] {
            let page = read_page(
                BufReader::new(input.as_bytes().chain(Unreadable)),
                offset,
                limit,
            )
            .unwrap();
            assert!(!page.eof);
            assert_eq!(page.next_cursor, Some(offset + limit));
            assert_eq!(page.total_lines, offset + limit + 1);
            assert_eq!(page.lines.len(), limit);
        }
    }

    #[test]
    fn capture_truncates_only_above_exact_capacity() {
        let mut preview = Preview::default();
        preview.push(&[]);
        assert!(!preview.omitted);
        preview.push(&vec![b'x'; HEAD_LIMIT + TAIL_LIMIT]);
        assert!(!preview.omitted);
        assert_eq!(preview.head.len(), HEAD_LIMIT);
        assert_eq!(preview.tail.len(), TAIL_LIMIT);
        preview.push(b"!");
        assert!(preview.omitted);
        assert_eq!(preview.tail.len(), TAIL_LIMIT);
        assert_eq!(preview.tail.back(), Some(&b'!'));
    }
}
