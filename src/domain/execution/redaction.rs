//! Secret redaction (spec 08, "Secrets and redaction").
//!
//! Every occurrence of a granted secret value is replaced with `***` before
//! output, events or documents are persisted or returned. Output is redacted
//! as a byte stream: a secret split across two chunks is still replaced,
//! because [`StreamRedactor`] holds back a possible secret prefix at the end
//! of a chunk (at most the longest secret minus one byte) until the next
//! chunk or the end of the stream decides it.
//!
//! The secret values come from the `SecretSource` port (#101); until #101
//! lands the set is empty and redaction passes everything through.

use serde_json::Value;
use std::sync::Arc;

/// What every secret occurrence is replaced with.
pub const REDACTED: &str = "***";
/// Shortest secret value that can be granted (spec 08: a shorter one is
/// refused with `secret_too_short`).
pub const MIN_SECRET_BYTES: usize = 4;

/// A secret value shorter than [`MIN_SECRET_BYTES`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("a secret value is shorter than {MIN_SECRET_BYTES} bytes and cannot be redacted")]
pub struct SecretTooShort;

/// The set of secret values to redact. Cheap to clone.
#[derive(Clone, Default)]
pub struct Redactor {
    /// Longest first, so that a secret containing another is replaced whole.
    secrets: Arc<Vec<Vec<u8>>>,
}

impl std::fmt::Debug for Redactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the values.
        f.debug_struct("Redactor")
            .field("secrets", &self.secrets.len())
            .finish()
    }
}

impl Redactor {
    /// A redactor for `secrets`. Duplicates are ignored.
    ///
    /// # Errors
    ///
    /// [`SecretTooShort`] when a value is shorter than [`MIN_SECRET_BYTES`].
    pub fn new<I, S>(secrets: I) -> Result<Self, SecretTooShort>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        let mut values: Vec<Vec<u8>> = Vec::new();
        for secret in secrets {
            let secret = secret.as_ref();
            if secret.len() < MIN_SECRET_BYTES {
                return Err(SecretTooShort);
            }
            if !values.iter().any(|v| v == secret) {
                values.push(secret.to_vec());
            }
        }
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        Ok(Self {
            secrets: Arc::new(values),
        })
    }

    /// A redactor with no secrets.
    pub fn none() -> Self {
        Self::default()
    }

    /// Whether there is nothing to redact.
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    /// Redact a complete string.
    pub fn redact_str(&self, text: &str) -> String {
        if self.is_empty() {
            return text.to_string();
        }
        let mut stream = self.stream();
        let mut out = stream.push(text.as_bytes());
        out.extend(stream.finish());
        // Replacing whole UTF-8 sequences (the secrets are matched as bytes
        // of a valid string) by ASCII keeps the text valid UTF-8.
        String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into())
    }

    /// Redact every string (keys included) in a JSON value.
    pub fn redact_value(&self, value: &mut Value) {
        if self.is_empty() {
            return;
        }
        match value {
            Value::String(text) => *text = self.redact_str(text),
            Value::Array(items) => items.iter_mut().for_each(|v| self.redact_value(v)),
            Value::Object(map) => {
                let entries = std::mem::take(map);
                for (key, mut item) in entries {
                    self.redact_value(&mut item);
                    map.insert(self.redact_str(&key), item);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
    }

    /// A streaming redactor for one output stream.
    pub fn stream(&self) -> StreamRedactor {
        StreamRedactor {
            secrets: Arc::clone(&self.secrets),
            carry: Vec::new(),
        }
    }
}

/// Redacts one byte stream chunk by chunk.
#[derive(Debug)]
pub struct StreamRedactor {
    secrets: Arc<Vec<Vec<u8>>>,
    carry: Vec<u8>,
}

impl StreamRedactor {
    /// Redact the next chunk. Returns the bytes that are final; a possible
    /// secret prefix at the end is held back.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if self.secrets.is_empty() {
            return chunk.to_vec();
        }
        let mut input = std::mem::take(&mut self.carry);
        input.extend_from_slice(chunk);
        let (out, carry) = self.scan(&input, false);
        self.carry = carry;
        out
    }

    /// The stream ended: redact and return the held-back bytes.
    pub fn finish(&mut self) -> Vec<u8> {
        let input = std::mem::take(&mut self.carry);
        self.scan(&input, true).0
    }

    /// Replace secrets in `input`. Unless `last`, a remainder that a longer
    /// secret could still complete is returned as the carry instead, even
    /// when a shorter secret already matches it: `abcdef` with the secrets
    /// `abcd` and `abcdefgh` waits for the next chunk rather than emitting
    /// `***ef` and leaking the rest of the longer secret.
    fn scan(&self, input: &[u8], last: bool) -> (Vec<u8>, Vec<u8>) {
        let mut out = Vec::with_capacity(input.len());
        let mut i = 0;
        'scan: while i < input.len() {
            let rest = &input[i..];
            if !last
                && self
                    .secrets
                    .iter()
                    .any(|s| s.len() > rest.len() && s.starts_with(rest))
            {
                return (out, rest.to_vec());
            }
            for secret in self.secrets.iter() {
                if rest.starts_with(secret) {
                    out.extend_from_slice(REDACTED.as_bytes());
                    i += secret.len();
                    continue 'scan;
                }
            }
            out.push(input[i]);
            i += 1;
        }
        (out, Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor(secrets: &[&str]) -> Redactor {
        Redactor::new(secrets.iter().copied()).unwrap()
    }

    #[test]
    fn short_secrets_are_refused() {
        assert_eq!(Redactor::new(["abc"]).unwrap_err(), SecretTooShort);
        assert!(Redactor::new(["abcd"]).is_ok());
    }

    #[test]
    fn whole_strings_are_redacted_longest_first() {
        let r = redactor(&["token", "token-extended"]);
        assert_eq!(
            r.redact_str("a token-extended and a token."),
            "a *** and a ***."
        );
    }

    #[test]
    fn a_secret_split_across_chunks_is_replaced() {
        let r = redactor(&["s3cr3t-value"]);
        let mut stream = r.stream();
        let mut out = Vec::new();
        for chunk in [&b"prefix s3c"[..], b"r3t-v", b"alue suffix s3", b"cr"] {
            out.extend(stream.push(chunk));
        }
        out.extend(stream.finish());
        assert_eq!(String::from_utf8(out).unwrap(), "prefix *** suffix s3cr");
    }

    #[test]
    fn carry_over_is_bounded_by_the_longest_secret() {
        let r = redactor(&["abcdef"]);
        let mut stream = r.stream();
        let out = stream.push(b"xxxxabcde");
        assert_eq!(out, b"xxxx");
        assert_eq!(stream.carry.len(), 5);
        let out = stream.push(b"Z");
        assert_eq!(out, b"abcdeZ");
    }

    #[test]
    fn a_secret_that_starts_with_a_shorter_one_is_replaced_whole() {
        let r = redactor(&["abcd", "abcdefgh"]);
        for split in 1..12 {
            let text = b"x abcdefgh y abcd z abcdef";
            let mut stream = r.stream();
            let mut out = Vec::new();
            for chunk in text.chunks(split) {
                out.extend(stream.push(chunk));
            }
            out.extend(stream.finish());
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "x *** y *** z ***ef",
                "chunks of {split}"
            );
        }
    }

    #[test]
    fn no_secrets_pass_through() {
        let r = Redactor::none();
        let mut stream = r.stream();
        assert_eq!(stream.push(b"anything"), b"anything");
        assert_eq!(stream.finish(), Vec::<u8>::new());
    }

    #[test]
    fn json_values_are_redacted_everywhere() {
        let r = redactor(&["hunter22"]);
        let mut value = serde_json::json!({
            "message": "password hunter22 leaked",
            "list": ["hunter22", 3],
            "hunter22": true,
        });
        r.redact_value(&mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "message": "password *** leaked",
                "list": ["***", 3],
                "***": true,
            })
        );
        assert!(!format!("{r:?}").contains("hunter22"));
    }
}
