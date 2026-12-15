//! Bounded step logs on disk.
//!
//! One stream is a sequence of segment files `<stream>.<start offset>` in the
//! step's log directory, where the offset (20 decimal digits) counts bytes
//! of the stream as the step wrote it after redaction. The first segment
//! holds the head (`head_bytes`); later segments hold `segment_bytes` each.
//! Once a segment lies entirely before the last `tail_bytes`, it is deleted,
//! so disk use per stream stays below `head + tail + segment`. The last
//! segment is never deleted, so the stream's total size is always
//! `last.start + last.len`.
//!
//! Readers need no coordination with the writer: they list the segments,
//! derive the total and the retained window `[0, head) ∪ [total - tail,
//! total)`, and read only inside it. A segment deleted between listing and
//! reading makes the reader list again.

use crate::domain::execution::store::{LogRange, LogSlice, RunStoreError, MAX_LOG_SLICE_BYTES};
use crate::domain::execution::{OutputLimits, OutputStream};
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Largest segment.
const MAX_SEGMENT_BYTES: u64 = 1024 * 1024;
/// How often a read retries when a segment vanished under it.
const READ_ATTEMPTS: usize = 4;

/// File-name stem of a stream.
pub(super) fn stream_name(stream: OutputStream) -> &'static str {
    match stream {
        OutputStream::Stdout => "stdout",
        OutputStream::Stderr => "stderr",
    }
}

fn segment_bytes(limits: OutputLimits) -> u64 {
    let tail = limits.tail_bytes as u64;
    if tail == 0 {
        MAX_SEGMENT_BYTES
    } else {
        (tail / 4).clamp(1, MAX_SEGMENT_BYTES)
    }
}

/// Options for a file that is only ever written at its end and whose failed
/// writes are truncated back with `set_len`.
///
/// On Unix this is `O_APPEND`. On Windows, std opens an append-mode file
/// with `FILE_APPEND_DATA` but without `FILE_WRITE_DATA`, and setting the
/// end of file needs `FILE_WRITE_DATA`, so `set_len` fails with "Access is
/// denied". There the file is opened for writing instead, and
/// [`seek_to_end`] positions every write.
pub(super) fn append_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    if cfg!(unix) {
        options.append(true);
    } else {
        options.write(true);
    }
    options
}

/// Move to the end of a file opened with [`append_options`] before a write.
/// A no-op on Unix, where `O_APPEND` writes at the end anyway; on Windows
/// it also covers a handle whose position lies past an end that `set_len`
/// moved back.
pub(super) fn seek_to_end(file: &mut File) -> std::io::Result<()> {
    if !cfg!(unix) {
        file.seek(SeekFrom::End(0))?;
    }
    Ok(())
}

fn segment_path(dir: &Path, stream: &str, start: u64) -> PathBuf {
    dir.join(format!("{stream}.{start:020}"))
}

/// Writes one stream.
#[derive(Debug)]
pub(super) struct SegmentWriter {
    dir: PathBuf,
    stream: &'static str,
    head: u64,
    tail: u64,
    segment: u64,
    total: u64,
    /// Start of the segment written last. Its file is opened per write and
    /// closed again, so a run with many steps holds no descriptor per step.
    current: Option<u64>,
    /// A failed write could not be undone: the segment may hold bytes the
    /// offsets do not account for, so nothing more is written.
    broken: bool,
    /// Starts of the tail segments still on disk, oldest first (excluding
    /// the head segment).
    tail_segments: VecDeque<u64>,
}

impl SegmentWriter {
    pub(super) fn new(dir: PathBuf, stream: OutputStream, limits: OutputLimits) -> Self {
        Self {
            dir,
            stream: stream_name(stream),
            head: limits.head_bytes as u64,
            tail: limits.tail_bytes as u64,
            segment: segment_bytes(limits),
            total: 0,
            current: None,
            broken: false,
            tail_segments: VecDeque::new(),
        }
    }

    /// The segment that holds stream offset `offset`: `(start, end)`.
    fn segment_of(&self, offset: u64) -> (u64, u64) {
        if offset < self.head {
            (0, self.head)
        } else {
            let index = (offset - self.head) / self.segment;
            let start = self.head + index * self.segment;
            (start, start + self.segment)
        }
    }

    pub(super) fn write(&mut self, mut data: &[u8]) -> Result<(), RunStoreError> {
        if data.is_empty() {
            return Ok(());
        }
        if self.broken {
            return Err(RunStoreError::io(
                format!("write log {}", self.dir.join(self.stream).display()),
                "an earlier failed write could not be undone",
            ));
        }
        if self.current.is_none() && !self.dir.exists() {
            fs::create_dir_all(&self.dir).map_err(|e| {
                RunStoreError::io(format!("create log directory {}", self.dir.display()), e)
            })?;
        }
        while !data.is_empty() {
            let (start, end) = self.segment_of(self.total);
            let path = segment_path(&self.dir, self.stream, start);
            let mut file = append_options()
                .create(true)
                .open(&path)
                .and_then(|mut file| seek_to_end(&mut file).map(|()| file))
                .map_err(|e| {
                    RunStoreError::io(format!("open log segment {}", path.display()), e)
                })?;
            if self.current != Some(start) {
                if start >= self.head {
                    self.tail_segments.push_back(start);
                }
                self.current = Some(start);
            }
            let room = usize::try_from(end - self.total).unwrap_or(usize::MAX);
            let take = room.min(data.len());
            if let Err(error) = file.write_all(&data[..take]) {
                // Readers derive offsets from segment sizes: remove whatever
                // part of the write reached the file.
                let written = self.total - start;
                let message = match file.set_len(written) {
                    Ok(()) => error.to_string(),
                    Err(truncate) => {
                        self.broken = true;
                        format!(
                            "{error}; truncating back to {written} bytes also failed: {truncate}"
                        )
                    }
                };
                return Err(RunStoreError::io(
                    format!("write log segment {}", path.display()),
                    message,
                ));
            }
            self.total += take as u64;
            data = &data[take..];
        }
        self.prune()
    }

    /// Delete tail segments that end before the retained tail, keeping the
    /// current one.
    fn prune(&mut self) -> Result<(), RunStoreError> {
        let keep_from = self.total.saturating_sub(self.tail);
        while self.tail_segments.len() > 1 {
            let start = self.tail_segments[0];
            if start + self.segment > keep_from {
                break;
            }
            let path = segment_path(&self.dir, self.stream, start);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(RunStoreError::io(
                        format!("remove log segment {}", path.display()),
                        e,
                    ))
                }
            }
            self.tail_segments.pop_front();
        }
        Ok(())
    }
}

/// The segments of a stream on disk: `(start, len)`, by start.
fn list_segments(dir: &Path, stream: &str) -> Result<Vec<(u64, u64)>, RunStoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(RunStoreError::io(
                format!("list log directory {}", dir.display()),
                e,
            ))
        }
    };
    let prefix = format!("{stream}.");
    let mut segments = Vec::new();
    for entry in entries {
        let entry = entry
            .map_err(|e| RunStoreError::io(format!("list log directory {}", dir.display()), e))?;
        let name = entry.file_name();
        let Some(start) = name
            .to_str()
            .and_then(|n| n.strip_prefix(&prefix))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        match entry.metadata() {
            Ok(meta) => segments.push((start, meta.len())),
            // Deleted by the writer since the listing.
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(RunStoreError::io(
                    format!("stat log segment {}", entry.path().display()),
                    e,
                ))
            }
        }
    }
    segments.sort_unstable();
    Ok(segments)
}

/// The retained parts of a stream: `[0, head_end)` and `[tail_start, total)`.
#[derive(Debug, Clone, Copy)]
struct Window {
    total: u64,
    head_end: u64,
    tail_start: u64,
}

impl Window {
    fn new(total: u64, limits: OutputLimits) -> Self {
        let head = limits.head_bytes as u64;
        let tail = limits.tail_bytes as u64;
        let head_end = head.min(total);
        let tail_start = total.saturating_sub(tail).max(head_end);
        Self {
            total,
            head_end,
            tail_start,
        }
    }

    fn is_dropped(&self, offset: u64) -> bool {
        offset >= self.head_end && offset < self.tail_start
    }

    /// End of the contiguous retained region that contains `offset`.
    fn region_end(&self, offset: u64) -> u64 {
        if offset < self.head_end && self.head_end < self.tail_start {
            self.head_end
        } else {
            self.total
        }
    }
}

enum ReadError {
    Vanished,
    Store(RunStoreError),
}

/// Read `[from, to)` of the stream from its segments.
fn read_range(
    dir: &Path,
    stream: &str,
    segments: &[(u64, u64)],
    from: u64,
    to: u64,
) -> Result<Vec<u8>, ReadError> {
    let mut out = Vec::with_capacity(usize::try_from(to - from).unwrap_or(0));
    let mut offset = from;
    for &(start, len) in segments {
        let end = start + len;
        if end <= offset || start >= to {
            continue;
        }
        if start > offset {
            // A gap in what should be retained: the writer pruned it.
            return Err(ReadError::Vanished);
        }
        let path = segment_path(dir, stream, start);
        let mut file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Err(ReadError::Vanished),
            Err(e) => {
                return Err(ReadError::Store(RunStoreError::io(
                    format!("open log segment {}", path.display()),
                    e,
                )))
            }
        };
        let read_to = end.min(to);
        file.seek(SeekFrom::Start(offset - start))
            .and_then(|_| {
                let want = usize::try_from(read_to - offset).unwrap_or(0);
                let mut buffer = vec![0; want];
                file.read_exact(&mut buffer)?;
                out.extend_from_slice(&buffer);
                Ok(())
            })
            .map_err(|e| {
                ReadError::Store(RunStoreError::io(
                    format!("read log segment {}", path.display()),
                    e,
                ))
            })?;
        offset = read_to;
        if offset >= to {
            break;
        }
    }
    if offset < to {
        return Err(ReadError::Vanished);
    }
    Ok(out)
}

/// Count `\n` in the retained bytes before `offset` (for line numbers).
fn lines_before(
    dir: &Path,
    stream: &str,
    segments: &[(u64, u64)],
    window: Window,
    offset: u64,
) -> Result<u64, ReadError> {
    let mut count = 0;
    let mut regions = vec![(0, window.head_end.min(offset))];
    if window.tail_start < offset {
        regions.push((window.tail_start.max(window.head_end), offset));
    }
    for (from, to) in regions {
        let mut at = from;
        while at < to {
            let next = (at + MAX_LOG_SLICE_BYTES).min(to);
            let bytes = read_range(dir, stream, segments, at, next)?;
            count += bytes.iter().fold(0, |n, b| n + u64::from(*b == b'\n'));
            at = next;
        }
    }
    Ok(count)
}

/// Read a slice of the stream stored in `dir`. `finished` says whether the
/// step has ended (read before the data, so `eof` is never claimed early).
pub(super) fn read_slice(
    dir: &Path,
    stream: OutputStream,
    limits: OutputLimits,
    range: LogRange,
    finished: bool,
) -> Result<LogSlice, RunStoreError> {
    let name = stream_name(stream);
    for _ in 0..READ_ATTEMPTS {
        let segments = list_segments(dir, name)?;
        let total = segments.last().map_or(0, |(start, len)| start + len);
        let window = Window::new(total, limits);
        let attempt = match range {
            LogRange::Bytes { offset, limit } => {
                read_bytes(dir, name, &segments, window, offset, limit)
            }
            LogRange::Tail { lines } => read_tail(dir, name, &segments, window, lines),
        };
        match attempt {
            Ok(mut slice) => {
                slice.total_bytes = total;
                slice.eof = finished && slice.next_offset >= total;
                return Ok(slice);
            }
            Err(ReadError::Vanished) => {}
            Err(ReadError::Store(error)) => return Err(error),
        }
    }
    Err(RunStoreError::io(
        format!("read log {}", dir.join(name).display()),
        "the log kept changing while it was read",
    ))
}

fn empty_slice(offset: u64, next_offset: u64, dropped: bool) -> LogSlice {
    LogSlice {
        data: Vec::new(),
        offset,
        next_offset,
        eof: false,
        dropped,
        total_bytes: 0,
        first_line: None,
    }
}

fn read_bytes(
    dir: &Path,
    stream: &str,
    segments: &[(u64, u64)],
    window: Window,
    offset: u64,
    limit: u64,
) -> Result<LogSlice, ReadError> {
    if offset >= window.total {
        return Ok(empty_slice(offset, offset, false));
    }
    if window.is_dropped(offset) {
        return Ok(empty_slice(offset, window.tail_start, true));
    }
    let to = window
        .region_end(offset)
        .min(offset.saturating_add(limit.min(MAX_LOG_SLICE_BYTES)));
    let data = read_range(dir, stream, segments, offset, to)?;
    Ok(LogSlice {
        data,
        offset,
        next_offset: to,
        ..empty_slice(offset, to, false)
    })
}

fn read_tail(
    dir: &Path,
    stream: &str,
    segments: &[(u64, u64)],
    window: Window,
    lines: usize,
) -> Result<LogSlice, ReadError> {
    let total = window.total;
    if lines == 0 || total == 0 {
        return Ok(LogSlice {
            first_line: Some(1),
            ..empty_slice(total, total, false)
        });
    }
    // The last contiguous retained region, at most one slice long.
    let region_start = if window.tail_start > window.head_end {
        window.tail_start
    } else {
        0
    };
    let from = region_start.max(total.saturating_sub(MAX_LOG_SLICE_BYTES));
    let bytes = read_range(dir, stream, segments, from, total)?;
    // Find the start of the `lines`-th last line; a final newline ends the
    // last line rather than starting an empty one.
    let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
    let mut seen = 0;
    let mut start = 0;
    for (index, byte) in body.iter().enumerate().rev() {
        if *byte == b'\n' {
            seen += 1;
            if seen == lines {
                start = index + 1;
                break;
            }
        }
    }
    let offset = from + start as u64;
    let first_line = lines_before(dir, stream, segments, window, offset)? + 1;
    Ok(LogSlice {
        data: bytes[start..].to_vec(),
        offset,
        next_offset: total,
        first_line: Some(first_line),
        ..empty_slice(offset, total, false)
    })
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

    fn bytes(dir: &Path, limits: OutputLimits, offset: u64, limit: u64) -> LogSlice {
        read_slice(
            dir,
            OutputStream::Stdout,
            limits,
            LogRange::Bytes { offset, limit },
            true,
        )
        .unwrap()
    }

    #[test]
    fn small_streams_are_kept_whole_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits(8, 16);
        let mut writer = SegmentWriter::new(dir.path().to_path_buf(), OutputStream::Stdout, limits);
        writer.write(b"hello ").unwrap();
        writer.write(b"world\n").unwrap();
        let slice = bytes(dir.path(), limits, 0, 1024);
        assert_eq!(slice.data, b"hello world\n");
        assert_eq!(slice.total_bytes, 12);
        assert!(slice.eof);
        assert!(!slice.dropped);
        let part = bytes(dir.path(), limits, 3, 4);
        assert_eq!(part.data, b"lo w");
        assert_eq!(part.next_offset, 7);
        assert!(!part.eof);
    }

    #[test]
    fn large_streams_drop_the_middle_and_bound_disk_use() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits(4, 8);
        let mut writer = SegmentWriter::new(dir.path().to_path_buf(), OutputStream::Stdout, limits);
        let data: Vec<u8> = (0..100u8).map(|i| b'a' + (i % 26)).collect();
        for chunk in data.chunks(7) {
            writer.write(chunk).unwrap();
        }
        let on_disk: u64 = list_segments(dir.path(), "stdout")
            .unwrap()
            .iter()
            .map(|(_, len)| len)
            .sum();
        assert!(on_disk <= 4 + 8 + 2, "disk use {on_disk} is bounded");

        let head = bytes(dir.path(), limits, 0, 100);
        assert_eq!(head.data, &data[..4], "a read stops at the gap");
        assert_eq!(head.next_offset, 4);
        let gap = bytes(dir.path(), limits, 10, 5);
        assert!(gap.dropped);
        assert_eq!(gap.data, Vec::<u8>::new());
        assert_eq!(gap.next_offset, 92, "the first retained byte after the gap");
        let tail = bytes(dir.path(), limits, 92, 100);
        assert_eq!(tail.data, &data[92..]);
        assert!(tail.eof);
        assert_eq!(tail.total_bytes, 100);
    }

    #[cfg(unix)]
    #[test]
    fn writers_hold_no_descriptor_between_writes() {
        fn open_descriptors() -> usize {
            fs::read_dir("/dev/fd").unwrap().count()
        }
        let dir = tempfile::tempdir().unwrap();
        let before = open_descriptors();
        // One writer per stream of 256 steps, all alive at once, as in a run.
        let writers: Vec<_> = (0..512)
            .map(|i| {
                let mut writer = SegmentWriter::new(
                    dir.path().join(i.to_string()),
                    OutputStream::Stdout,
                    limits(8, 16),
                );
                writer.write(b"output\n").unwrap();
                writer
            })
            .collect();
        let after = open_descriptors();
        assert!(
            after < before + 128,
            "{} descriptors held by {} writers",
            after.saturating_sub(before),
            writers.len()
        );
        assert_eq!(
            bytes(&dir.path().join("511"), limits(8, 16), 0, 64).data,
            b"output\n"
        );
    }

    #[test]
    fn tail_lines_return_the_last_lines_with_their_number() {
        let dir = tempfile::tempdir().unwrap();
        let limits = limits(1024, 1024);
        let mut writer = SegmentWriter::new(dir.path().to_path_buf(), OutputStream::Stdout, limits);
        for i in 1..=10 {
            writer.write(format!("line {i}\n").as_bytes()).unwrap();
        }
        let slice = read_slice(
            dir.path(),
            OutputStream::Stdout,
            limits,
            LogRange::Tail { lines: 3 },
            false,
        )
        .unwrap();
        assert_eq!(slice.data, b"line 8\nline 9\nline 10\n");
        assert_eq!(slice.first_line, Some(8));
        assert!(!slice.eof, "the step is still running");
        let all = read_slice(
            dir.path(),
            OutputStream::Stdout,
            limits,
            LogRange::Tail { lines: 50 },
            true,
        )
        .unwrap();
        assert_eq!(all.first_line, Some(1));
        assert_eq!(all.offset, 0);
    }

    #[test]
    fn a_missing_stream_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let slice = bytes(&dir.path().join("none"), limits(4, 4), 0, 10);
        assert_eq!(slice.data, Vec::<u8>::new());
        assert_eq!(slice.total_bytes, 0);
        assert!(slice.eof);
    }
}
