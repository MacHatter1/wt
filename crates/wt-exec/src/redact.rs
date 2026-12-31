use std::collections::BTreeMap;
use std::io;

pub(crate) const CHUNK_SIZE: usize = 8192;
const REDACTED: &[u8] = b"[REDACTED]";

pub(crate) struct Redactor {
    by_first_byte: [Vec<Vec<u8>>; 256],
    pending: Vec<u8>,
    buffered: usize,
    has_secrets: bool,
}

impl Redactor {
    pub(crate) fn new(
        env: &BTreeMap<String, String>,
        extra: &[String],
        min_env_chars: usize,
    ) -> Self {
        let secrets = env
            .values()
            .filter(|value| value.chars().take(min_env_chars).count() == min_env_chars)
            .chain(extra);
        let mut by_first_byte = std::array::from_fn(|_| Vec::new());
        let mut overlap = 0;
        for secret in secrets {
            if let Some(&first) = secret.as_bytes().first() {
                by_first_byte[first as usize].push(secret.as_bytes().to_vec());
                overlap = overlap.max(secret.len() - 1);
            }
        }
        for bucket in &mut by_first_byte {
            bucket.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            bucket.dedup();
        }
        Self {
            has_secrets: by_first_byte.iter().any(|bucket| !bucket.is_empty()),
            by_first_byte,
            pending: vec![0; CHUNK_SIZE + overlap],
            buffered: 0,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.has_secrets
    }

    fn replace_prefix(
        &self,
        bytes: &[u8],
        eof: bool,
        mut write: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<usize> {
        let mut position = 0;
        let mut written = 0;
        'stream: while position < bytes.len() {
            let rest = &bytes[position..];
            let bucket = &self.by_first_byte[rest[0] as usize];
            for secret in bucket {
                if rest.starts_with(secret) {
                    write(&bytes[written..position])?;
                    write(REDACTED)?;
                    position += secret.len();
                    written = position;
                    continue 'stream;
                }
                if !eof && secret.starts_with(rest) {
                    break 'stream;
                }
            }
            position += 1;
        }
        write(&bytes[written..position])?;
        Ok(position)
    }

    // The detached log reader uses this after fork. Keep this path allocation-free.
    pub(crate) fn push(
        &mut self,
        chunk: &[u8],
        eof: bool,
        mut write: impl FnMut(&[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.is_empty() {
            return write(chunk);
        }
        let len = self.buffered + chunk.len();
        self.pending[self.buffered..len].copy_from_slice(chunk);
        let consumed = self.replace_prefix(&self.pending[..len], eof, write)?;
        self.pending.copy_within(consumed..len, 0);
        self.buffered = len - consumed;
        Ok(())
    }

    pub(crate) fn redact_text(&self, text: String) -> String {
        if self.is_empty() {
            return text;
        }
        let mut redacted = Vec::with_capacity(text.len());
        self.replace_prefix(text.as_bytes(), true, |bytes| {
            redacted.extend_from_slice(bytes);
            Ok(())
        })
        .expect("writing to a vector is infallible");
        String::from_utf8(redacted).expect("literal UTF-8 replacement preserves UTF-8")
    }
}
