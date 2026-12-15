//! Step output: the chunk stream a runner emits and a bounded in-memory store.
//!
//! The runner hands every chunk it reads to an [`OutputSink`]. The application
//! redacts chunks and passes them to storage (spec 08, "Secrets and
//! redaction"); [`BoundedOutput`] is a ready-made sink that keeps the head and
//! tail of each stream within [`OutputLimits`], for callers that do not
//! persist logs.

use super::step::{LogSummary, OutputLimits, StepOutcome};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

/// Which output stream of a step a chunk came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    /// Standard output.
    Stdout,
    /// Standard error.
    Stderr,
}

/// One chunk of output, in the order the step wrote it to its stream.
#[derive(Debug, Clone, Copy)]
pub struct OutputChunk<'a> {
    /// Name of the job the step belongs to.
    pub job: &'a str,
    /// 1-based attempt number.
    pub attempt: u32,
    /// 0-based index of the step within its job.
    pub step: usize,
    /// The stream the bytes were read from.
    pub stream: OutputStream,
    /// The raw bytes (not necessarily valid UTF-8, not line-aligned).
    pub data: &'a [u8],
}

/// A sink refused or failed to store output.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("output sink failed: {0}")]
pub struct OutputSinkError(pub String);

/// A step's process was spawned (reported by the runner before any of its
/// output).
#[derive(Debug, Clone, Copy)]
pub struct StepStart<'a> {
    /// Name of the job the step belongs to.
    pub job: &'a str,
    /// 1-based attempt number.
    pub attempt: u32,
    /// 0-based index of the step within its job.
    pub step: usize,
    /// The step's process group ID, when the runner created one (Unix). Run
    /// state records it so that recovery can list it under
    /// `possibly_orphaned`; nothing ever signals a recorded ID.
    pub process_group: Option<u32>,
}

/// A step ended and its output is complete (reported by
/// [`run_attempt`](super::attempt::run_attempt) for every step it records,
/// including steps that were never spawned).
#[derive(Debug, Clone, Copy)]
pub struct StepEnd<'a> {
    /// Name of the job the step belongs to.
    pub job: &'a str,
    /// 1-based attempt number.
    pub attempt: u32,
    /// The step's outcome as the runner reported it.
    pub outcome: &'a StepOutcome,
}

/// Receives the output chunks of running steps.
///
/// Both streams of a step are drained concurrently, so `write` may be called
/// concurrently from two futures; implementations use interior mutability.
/// A slow sink delays reading the step's pipes, so implementations should
/// return quickly.
///
/// The two step hooks default to doing nothing. For one step,
/// [`OutputSink::step_started`] comes before its chunks and
/// [`OutputSink::step_finished`] after the last one.
#[async_trait]
pub trait OutputSink: Send + Sync {
    /// Accept one chunk. An error stops forwarding for the step; the runner
    /// keeps draining the pipes and reports the error in the step outcome.
    async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError>;

    /// A step's process was spawned. An error is reported like a failed
    /// write: the step's `output_error` is set and its attempt ends `error`.
    async fn step_started(&self, _start: StepStart<'_>) -> Result<(), OutputSinkError> {
        Ok(())
    }

    /// A step ended; no further chunk of it follows. An error sets the
    /// step's `output_error` and ends its attempt with status `error`.
    async fn step_finished(&self, _end: StepEnd<'_>) -> Result<(), OutputSinkError> {
        Ok(())
    }
}

/// A sink that drops every chunk.
#[derive(Debug, Clone, Copy, Default)]
pub struct DiscardOutput;

#[async_trait]
impl OutputSink for DiscardOutput {
    async fn write(&self, _chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
        Ok(())
    }
}

/// One stream's retained bytes: the first `head` and last `tail` bytes.
///
/// Memory is bounded by `head + tail` whatever the stream's size; the middle
/// is dropped and counted (spec 08, "Logs").
#[derive(Debug, Clone)]
pub struct BoundedLog {
    limits: OutputLimits,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl BoundedLog {
    /// Create an empty log with the given limits.
    pub fn new(limits: OutputLimits) -> Self {
        Self {
            limits,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    /// Append bytes, dropping from the middle once the limits are reached.
    pub fn push(&mut self, mut data: &[u8]) {
        self.total += data.len() as u64;
        let head_room = self.limits.head_bytes.saturating_sub(self.head.len());
        let take = head_room.min(data.len());
        self.head.extend_from_slice(&data[..take]);
        data = &data[take..];
        if data.is_empty() || self.limits.tail_bytes == 0 {
            return;
        }
        if data.len() >= self.limits.tail_bytes {
            self.tail.clear();
            self.tail
                .extend(&data[data.len() - self.limits.tail_bytes..]);
            return;
        }
        let overflow = (self.tail.len() + data.len()).saturating_sub(self.limits.tail_bytes);
        self.tail.drain(..overflow);
        self.tail.extend(data);
    }

    /// The retained head (the first bytes of the stream).
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// The retained tail (the last bytes after the head), in order.
    pub fn tail(&self) -> Vec<u8> {
        self.tail.iter().copied().collect()
    }

    /// Bytes currently retained in memory.
    pub fn retained_len(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    /// Size and truncation summary of the whole stream.
    pub fn summary(&self) -> LogSummary {
        LogSummary::from_total(self.total, self.limits)
    }

    /// The retained bytes with a truncation marker in place of the dropped
    /// middle, when anything was dropped.
    pub fn render(&self) -> Vec<u8> {
        let summary = self.summary();
        let mut out = self.head.clone();
        if summary.truncated {
            out.extend_from_slice(
                format!(
                    "\n[ferrous: {} bytes of output dropped]\n",
                    summary.dropped_bytes
                )
                .as_bytes(),
            );
        }
        out.extend(self.tail.iter().copied());
        out
    }
}

/// A sink that keeps every step's streams in [`BoundedLog`]s.
///
/// Logs are keyed by step index and stream only, so use one sink per job
/// attempt: chunks of another job or attempt would be merged into the same
/// logs. A sink shared across jobs or attempts must key by
/// [`OutputChunk::job`] and [`OutputChunk::attempt`] as well.
#[derive(Debug)]
pub struct BoundedOutput {
    limits: OutputLimits,
    logs: Mutex<BTreeMap<(usize, OutputStream), BoundedLog>>,
}

impl BoundedOutput {
    /// Create a sink that bounds each stream with `limits`.
    pub fn new(limits: OutputLimits) -> Self {
        Self {
            limits,
            logs: Mutex::new(BTreeMap::new()),
        }
    }

    /// A copy of the log of one step's stream, if it wrote anything.
    pub fn log(&self, step: usize, stream: OutputStream) -> Option<BoundedLog> {
        self.lock().get(&(step, stream)).cloned()
    }

    /// The retained text of one step's stream (lossy UTF-8, with a truncation
    /// marker), or an empty string.
    pub fn text(&self, step: usize, stream: OutputStream) -> String {
        self.log(step, stream).map_or_else(String::new, |log| {
            String::from_utf8_lossy(&log.render()).into_owned()
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(usize, OutputStream), BoundedLog>> {
        // A panic while holding the lock cannot leave a log half-updated in a
        // way that matters for output capture, so recover the data.
        self.logs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[async_trait]
impl OutputSink for BoundedOutput {
    async fn write(&self, chunk: OutputChunk<'_>) -> Result<(), OutputSinkError> {
        let limits = self.limits;
        self.lock()
            .entry((chunk.step, chunk.stream))
            .or_insert_with(|| BoundedLog::new(limits))
            .push(chunk.data);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(head: usize, tail: usize) -> OutputLimits {
        OutputLimits {
            head_bytes: head,
            tail_bytes: tail,
        }
    }

    #[test]
    fn small_output_is_kept_whole() {
        let mut log = BoundedLog::new(limits(4, 4));
        log.push(b"abc");
        log.push(b"de");
        assert_eq!(log.head(), b"abcd");
        assert_eq!(log.tail(), b"e");
        let summary = log.summary();
        assert_eq!(summary.bytes, 5);
        assert!(!summary.truncated);
        assert_eq!(summary.dropped_bytes, 0);
        assert_eq!(log.render(), b"abcde");
    }

    #[test]
    fn large_output_keeps_head_and_tail_and_counts_dropped_bytes() {
        let mut log = BoundedLog::new(limits(3, 4));
        for chunk in [&b"0123"[..], b"456789", b"ab", b"cdefgh"] {
            log.push(chunk);
        }
        assert_eq!(log.head(), b"012");
        assert_eq!(log.tail(), b"efgh");
        assert_eq!(log.retained_len(), 7);
        let summary = log.summary();
        assert_eq!(summary.bytes, 18);
        assert!(summary.truncated);
        assert_eq!(summary.dropped_bytes, 11);
        let rendered = String::from_utf8(log.render()).unwrap();
        assert!(rendered.starts_with("012"));
        assert!(rendered.contains("11 bytes of output dropped"));
        assert!(rendered.ends_with("efgh"));
    }

    #[test]
    fn a_single_huge_chunk_is_bounded() {
        let mut log = BoundedLog::new(limits(2, 2));
        log.push(&[7u8; 10_000]);
        assert_eq!(log.retained_len(), 4);
        assert_eq!(log.summary().dropped_bytes, 9_996);
    }

    #[tokio::test]
    async fn bounded_output_separates_steps_and_streams() {
        let sink = BoundedOutput::new(limits(16, 16));
        sink.write(OutputChunk {
            job: "job",
            attempt: 1,
            step: 0,
            stream: OutputStream::Stdout,
            data: b"out",
        })
        .await
        .unwrap();
        sink.write(OutputChunk {
            job: "job",
            attempt: 1,
            step: 1,
            stream: OutputStream::Stderr,
            data: b"err",
        })
        .await
        .unwrap();
        assert_eq!(sink.text(0, OutputStream::Stdout), "out");
        assert_eq!(sink.text(1, OutputStream::Stderr), "err");
        assert_eq!(sink.text(0, OutputStream::Stderr), "");
    }
}
