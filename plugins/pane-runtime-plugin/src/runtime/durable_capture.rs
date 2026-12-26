//! Execution-owned single ordered capture. V4 raw reads are projections only.
//!
//! The capture keeps the newest output within a limit ([`Limits`]). It is stored in
//! segments: `events.bin`, then `events-<stream offset>.bin` for each later one. A capture past
//! its limit drops its oldest segment whole and says so in its boundary, so readers see an
//! explicit gap and nothing calls it complete. Offsets never change: they count from the
//! capture's start, dropped output included.
use bmux_pane_runtime_plugin_api::pane_runtime_presentation_v1::{
    TerminalCaptureEvent, TerminalCaptureEventKind,
};
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Raw output a capture keeps unless `execution.capture_limit_bytes` says otherwise.
pub(super) const DEFAULT_LIMIT_BYTES: u64 = 64 * 1024 * 1024;
/// The smallest limit: one segment then holds one full output event.
pub(super) const MIN_LIMIT_BYTES: u64 = 64 * 1024;
/// The largest limit: a recording reads its whole framed capture into memory to finish.
pub(super) const MAX_LIMIT_BYTES: u64 = 256 * 1024 * 1024;
/// Segments a full capture is divided into: a full one always keeps about the newest seven
/// eighths of its limit.
const SEGMENTS: u64 = 8;
/// Largest output one event holds.
const EVENT_BYTES: usize = 8192;
/// Attempts of a read whose segment the writer drops meanwhile.
const READ_ATTEMPTS: usize = 8;

/// How much a capture keeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Limits {
    /// Raw output bytes.
    pub raw: u64,
    /// Bytes stored for them: JSON takes up to four for each raw one.
    pub stream: u64,
}

impl Limits {
    pub(super) const fn of(raw: u64) -> Self {
        Self {
            raw,
            stream: raw.saturating_mul(4),
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::of(DEFAULT_LIMIT_BYTES)
    }
}

/// Where one stored segment starts, in the capture's offsets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Segment {
    pub stream: u64,
    pub raw: u64,
}

impl Segment {
    fn path(self, root: &Path) -> PathBuf {
        if self.stream == 0 {
            root.join("events.bin")
        } else {
            root.join(format!("events-{}.bin", self.stream))
        }
    }
}

fn first_segment() -> Vec<Segment> {
    vec![Segment::default()]
}

fn is_first_segment(segments: &[Segment]) -> bool {
    segments == [Segment::default()]
}

/// The durable end of a capture and what it still holds. Version 1 is one segment holding
/// everything; version 2 names its segments, the oldest possibly dropped.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Boundary {
    pub version: u32,
    pub bytes: u64,
    pub stream_bytes: u64,
    pub eof: bool,
    pub error: Option<String>,
    #[serde(
        default = "first_segment",
        skip_serializing_if = "is_first_segment"
    )]
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub limits: Limits,
}

impl Boundary {
    /// The oldest output still held. What came before it was dropped.
    pub(super) fn oldest(&self) -> Segment {
        self.segments.first().copied().unwrap_or_default()
    }

    /// Whether the capture dropped output to stay within its limit.
    pub(super) fn cut(&self) -> bool {
        self.oldest().stream > 0
    }

    /// Whether the capture ended cleanly, holding everything or only its newest output.
    pub(super) const fn ended(&self) -> bool {
        self.eof && self.error.is_none()
    }

    /// Whether the capture ended cleanly and holds everything.
    pub(super) fn complete(&self) -> bool {
        self.ended() && !self.cut()
    }

    fn valid(&self) -> bool {
        !self.segments.is_empty()
            && (self.version == 2 || is_first_segment(&self.segments))
            && self
                .segments
                .windows(2)
                .all(|pair| pair[0].stream < pair[1].stream && pair[0].raw <= pair[1].raw)
            && self
                .segments
                .last()
                .is_some_and(|last| last.stream <= self.stream_bytes && last.raw <= self.bytes)
            && !(self.eof && self.error.is_some())
    }

    /// The end of the segment at `index`, in the stream.
    fn segment_end(&self, index: usize) -> u64 {
        self.segments
            .get(index + 1)
            .map_or(self.stream_bytes, |next| next.stream)
    }

    /// Whether what is held is past `eighths` eighths of either limit.
    fn past(&self, eighths: u64) -> bool {
        let oldest = self.oldest();
        (self.bytes - oldest.raw) * 8 > self.limits.raw * eighths
            || (self.stream_bytes - oldest.stream) * 8 > self.limits.stream * eighths
    }

    /// Whether the capture is past three quarters of its limit: it may soon drop output.
    pub(super) fn nearly_full(&self) -> bool {
        self.past(6)
    }
}

pub(super) struct DurableCapture {
    root: PathBuf,
    file: switchy_fs::sync::File,
    boundary: Boundary,
    origin: switchy_time::Instant,
    failed: bool,
    warned: bool,
}
fn persistence_error(stage: &'static str, error: &std::io::Error) -> std::io::Error {
    std::io::Error::new(error.kind(), format!("{stage}: {error}"))
}

fn create_segment(path: &Path) -> std::io::Result<switchy_fs::sync::File> {
    let options = crate::platform::files::private_file(
        switchy_fs::sync::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true),
    );
    options.open(path)
}

impl DurableCapture {
    #[cfg(test)]
    pub(super) fn create(root: &Path) -> std::io::Result<Self> {
        Self::create_limited(root, Limits::default())
    }
    pub(super) fn create_limited(root: &Path, limits: Limits) -> std::io::Result<Self> {
        switchy_fs::sync::create_dir_all(root)?;
        let file = create_segment(&Segment::default().path(root))?;
        let capture = Self {
            root: root.to_path_buf(),
            file,
            boundary: Boundary {
                version: 1,
                bytes: 0,
                stream_bytes: 0,
                eof: false,
                error: None,
                segments: first_segment(),
                limits,
            },
            origin: switchy_time::Instant::now(),
            failed: false,
            warned: false,
        };
        capture.commit()?;
        Ok(capture)
    }
    fn commit(&self) -> std::io::Result<()> {
        crate::atomic_state::commit(&self.root.join("capture.json"), &self.boundary)
    }
    pub(super) fn raw_bytes(&self) -> u64 {
        self.boundary.bytes
    }
    fn append_event(
        &mut self,
        event: TerminalCaptureEventKind,
        raw_bytes: u64,
    ) -> std::io::Result<()> {
        let mono_ns =
            u64::try_from(self.origin.elapsed().as_nanos()).map_err(std::io::Error::other)?;
        self.append_admitted(event, raw_bytes, mono_ns)
    }
    /// The boundary after an event of `raw` output bytes stored in `frame` bytes, the segments
    /// it drops, and whether the event starts a new segment.
    fn after_event(&self, raw: u64, frame: u64) -> std::io::Result<(Boundary, Vec<Segment>, bool)> {
        let mut next = self.boundary.clone();
        let current = next.segments.last().copied().unwrap_or_default();
        let starts_segment = next.stream_bytes > current.stream
            && (next.bytes - current.raw + raw > next.limits.raw / SEGMENTS
                || next.stream_bytes - current.stream + frame > next.limits.stream / SEGMENTS);
        if starts_segment {
            next.version = 2;
            next.segments.push(Segment {
                stream: next.stream_bytes,
                raw: next.bytes,
            });
        }
        next.bytes = next
            .bytes
            .checked_add(raw)
            .ok_or_else(|| std::io::Error::other("raw length overflow"))?;
        next.stream_bytes = next
            .stream_bytes
            .checked_add(frame)
            .ok_or_else(|| std::io::Error::other("capture length overflow"))?;
        let mut dropped = Vec::new();
        while next.segments.len() > 1 && next.past(8) {
            dropped.push(next.segments.remove(0));
        }
        Ok((next, dropped, starts_segment))
    }
    /// Tell the log before the capture drops output, and when it first does.
    fn warn_of_limit(&mut self, dropped: &[Segment]) {
        let limit_bytes = self.boundary.limits.raw;
        if dropped.iter().any(|segment| segment.stream == 0) {
            switchy_log::warn!(
                limit_bytes,
                "output capture is full: from now on it drops its oldest output and is not complete"
            );
        } else if !self.warned && self.boundary.nearly_full() {
            self.warned = true;
            switchy_log::warn!(
                limit_bytes,
                "output capture is three quarters full; past its limit it drops its oldest output"
            );
        }
    }
    // Called by the ordered writer with the timestamp assigned at admission.
    pub(super) fn append_admitted(
        &mut self,
        event: TerminalCaptureEventKind,
        raw_bytes: u64,
        mono_ns: u64,
    ) -> std::io::Result<()> {
        if self.failed || self.boundary.eof || self.boundary.error.is_some() {
            return Err(std::io::Error::other("capture is closed or incomplete"));
        }
        let valid = match &event {
            TerminalCaptureEventKind::Output { data } => {
                data.len() <= EVENT_BYTES && u64::try_from(data.len()).ok() == Some(raw_bytes)
            }
            TerminalCaptureEventKind::Resize { cols, rows } => {
                raw_bytes == 0 && *cols > 0 && *rows > 0 && *cols <= 1000 && *rows <= 1000
            }
        };
        if !valid {
            self.failed = true;
            return Err(std::io::Error::other("invalid admitted capture event"));
        }
        let frame = serde_json::to_vec(&TerminalCaptureEvent { mono_ns, event })
            .map_err(std::io::Error::other)?;
        let frame_bytes = u64::try_from(frame.len()).map_err(std::io::Error::other)? + 4;
        let (candidate, dropped, starts_segment) = self.after_event(raw_bytes, frame_bytes)?;
        // A failed append may leave a tail, but must never advance acknowledged
        // progress or permit later appends behind that uncertain tail.
        let result = (|| {
            if starts_segment {
                // The segment before it was synchronized with its last event.
                let segment = candidate.segments.last().copied().unwrap_or_default();
                self.file = create_segment(&segment.path(&self.root))
                    .map_err(|error| persistence_error("start capture segment", &error))?;
            }
            self.file
                .write_all(
                    &u32::try_from(frame.len())
                        .map_err(std::io::Error::other)?
                        .to_le_bytes(),
                )
                .map_err(|error| persistence_error("write capture frame header", &error))?;
            self.file
                .write_all(&frame)
                .map_err(|error| persistence_error("write capture frame payload", &error))?;
            self.file
                .sync_data()
                .map_err(|error| persistence_error("flush capture append", &error))?;
            crate::atomic_state::commit(&self.root.join("capture.json"), &candidate)
        })();
        match result {
            Ok(()) => {
                self.boundary = candidate;
                self.warn_of_limit(&dropped);
                // Only now that no committed boundary names them.
                for segment in dropped {
                    if let Err(error) = switchy_fs::sync::remove_file(segment.path(&self.root)) {
                        switchy_log::warn!(%error, "a dropped capture segment was not removed");
                    }
                }
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    pub(super) fn append(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        // Keep the framed representation bounded even for test/private callers.
        if bytes.len() > EVENT_BYTES {
            for chunk in bytes.chunks(EVENT_BYTES) {
                self.append(chunk)?;
            }
            return Ok(());
        }
        let count = u64::try_from(bytes.len()).map_err(std::io::Error::other)?;
        self.append_event(
            TerminalCaptureEventKind::Output {
                data: bytes.to_vec(),
            },
            count,
        )
    }
    pub(super) fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.append_event(TerminalCaptureEventKind::Resize { cols, rows }, 0)
    }
    pub(super) fn end(&mut self, error: Option<String>) -> std::io::Result<()> {
        if self.failed || self.boundary.eof || self.boundary.error.is_some() {
            return Err(std::io::Error::other("capture is closed or incomplete"));
        }
        let mut candidate = self.boundary.clone();
        candidate.eof = error.is_none();
        candidate.error = error;
        let result = self
            .file
            .sync_all()
            .map_err(|error| persistence_error("flush capture terminal boundary", &error))
            .and_then(|()| {
                crate::atomic_state::commit(&self.root.join("capture.json"), &candidate)
            });
        match result {
            Ok(()) => {
                self.boundary = candidate;
                Ok(())
            }
            Err(error) => {
                self.failed = true;
                Err(error)
            }
        }
    }
    pub(super) fn committed_boundary(&self) -> Boundary {
        self.boundary.clone()
    }
    /// Recovery admission validates the entire committed prefix once, before
    /// exposing an abandoned capture. Uncommitted tails are deliberately ignored.
    /// Not a per-keystroke read path and never reopens the spool for append.
    pub(super) fn validate_recovery(root: &Path) -> std::io::Result<Boundary> {
        let boundary = Self::boundary(root)?;
        let mut raw = boundary.oldest().raw;
        let mut previous_time = 0;
        for index in 0..boundary.segments.len() {
            if boundary.segments[index].raw != raw {
                return Err(std::io::Error::other("capture segment boundary mismatch"));
            }
            let mut frames = Frames::open(root, &boundary, index)?;
            while let Some(event) = frames.next_event()? {
                if event.mono_ns < previous_time {
                    return Err(std::io::Error::other("capture timestamps out of order"));
                }
                previous_time = event.mono_ns;
                match event.event {
                    TerminalCaptureEventKind::Output { data } => {
                        if data.len() > EVENT_BYTES {
                            return Err(std::io::Error::other("oversized committed output"));
                        }
                        raw = raw
                            .checked_add(u64::try_from(data.len()).map_err(std::io::Error::other)?)
                            .ok_or_else(|| std::io::Error::other("capture raw length overflow"))?;
                    }
                    TerminalCaptureEventKind::Resize { cols, rows } => {
                        if cols == 0 || rows == 0 || cols > 1000 || rows > 1000 {
                            return Err(std::io::Error::other("invalid committed geometry"));
                        }
                    }
                }
            }
        }
        if raw != boundary.bytes {
            return Err(std::io::Error::other("capture raw boundary mismatch"));
        }
        Ok(boundary)
    }
    /// The committed boundary of the capture at `root`.
    pub(super) fn boundary(root: &Path) -> std::io::Result<Boundary> {
        let boundary: Boundary =
            serde_json::from_slice(&switchy_fs::sync::read(root.join("capture.json"))?)
                .map_err(std::io::Error::other)?;
        if !matches!(boundary.version, 1 | 2) {
            return Err(std::io::Error::other(
                "unsupported ordered capture schema; raw-only capture requires explicit migration",
            ));
        }
        if !boundary.valid() {
            return Err(std::io::Error::other("invalid ordered capture boundary"));
        }
        Ok(boundary)
    }
    /// Read under one boundary, and again under a newer one when the writer dropped a segment
    /// it names meanwhile.
    fn read_with<T>(
        root: &Path,
        read: impl Fn(&Boundary) -> std::io::Result<T>,
    ) -> std::io::Result<(Boundary, T)> {
        let mut attempt = 1;
        loop {
            let boundary = Self::boundary(root)?;
            match read(&boundary) {
                Ok(value) => return Ok((boundary, value)),
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound && attempt < READ_ATTEMPTS =>
                {
                    attempt += 1;
                }
                Err(error) => return Err(error),
            }
        }
    }
    /// Stored bytes from stream `offset`: at most `max`, and never past the end of a segment.
    /// An `offset` in dropped output reads from the oldest held ([`Boundary::oldest`]).
    pub(super) fn read_events(
        root: &Path,
        offset: u64,
        max: u32,
    ) -> std::io::Result<(Boundary, Vec<u8>)> {
        Self::read_with(root, |boundary| {
            if offset > boundary.stream_bytes || max == 0 || max > 262_144 {
                return Err(std::io::Error::other(
                    "invalid ordered capture cursor or read limit",
                ));
            }
            let offset = offset.max(boundary.oldest().stream);
            let index = boundary
                .segments
                .iter()
                .rposition(|segment| segment.stream <= offset)
                .unwrap_or_default();
            let (mut file, end) = open_segment(root, boundary, index)?;
            file.seek(SeekFrom::Start(offset - boundary.segments[index].stream))?;
            let mut bytes = vec![
                0;
                usize::try_from((end - offset).min(u64::from(max)))
                    .map_err(std::io::Error::other)?
            ];
            file.read_exact(&mut bytes)?;
            Ok(bytes)
        })
    }
    /// Raw output from raw `offset`, at most `max` bytes. An `offset` in dropped output reads
    /// from the oldest held ([`Boundary::oldest`]).
    pub(super) fn read(root: &Path, offset: u64, max: u32) -> std::io::Result<(Boundary, Vec<u8>)> {
        Self::read_with(root, |boundary| {
            if offset > boundary.bytes || max == 0 || max > 262_144 {
                return Err(std::io::Error::other(
                    "invalid capture cursor or read limit",
                ));
            }
            let max = usize::try_from(max).map_err(std::io::Error::other)?;
            let offset = offset.max(boundary.oldest().raw);
            let first = boundary
                .segments
                .iter()
                .rposition(|segment| segment.raw <= offset)
                .unwrap_or_default();
            let mut raw = boundary.segments[first].raw;
            let mut output = Vec::new();
            for index in first..boundary.segments.len() {
                if output.len() == max {
                    break;
                }
                let mut frames = Frames::open(root, boundary, index)?;
                while output.len() < max
                    && let Some(event) = frames.next_event()?
                {
                    let TerminalCaptureEventKind::Output { data } = event.event else {
                        continue;
                    };
                    let end = raw + u64::try_from(data.len()).map_err(std::io::Error::other)?;
                    if end > offset {
                        let start = usize::try_from(offset.saturating_sub(raw))
                            .map_err(std::io::Error::other)?;
                        let count = (data.len() - start).min(max - output.len());
                        output.extend_from_slice(&data[start..start + count]);
                    }
                    raw = end;
                }
            }
            Ok(output)
        })
    }
}

/// The segment at `index` of `boundary`, and where it ends in the stream.
fn open_segment(
    root: &Path,
    boundary: &Boundary,
    index: usize,
) -> std::io::Result<(switchy_fs::sync::File, u64)> {
    let segment = boundary.segments[index];
    let end = boundary.segment_end(index);
    let file = switchy_fs::sync::File::open(segment.path(root))?;
    if file.metadata()?.len() < end - segment.stream {
        return Err(std::io::Error::other(
            "capture shorter than durable boundary",
        ));
    }
    Ok((file, end))
}

/// The committed events of one segment, in order.
struct Frames {
    file: switchy_fs::sync::File,
    left: u64,
}

impl Frames {
    fn open(root: &Path, boundary: &Boundary, index: usize) -> std::io::Result<Self> {
        let (file, end) = open_segment(root, boundary, index)?;
        Ok(Self {
            file,
            left: end - boundary.segments[index].stream,
        })
    }

    fn next_event(&mut self) -> std::io::Result<Option<TerminalCaptureEvent>> {
        if self.left == 0 {
            return Ok(None);
        }
        if self.left < 4 {
            return Err(std::io::Error::other("partial committed capture length"));
        }
        let mut length = [0; 4];
        self.file.read_exact(&mut length)?;
        let length = u32::from_le_bytes(length);
        let frame = 4 + u64::from(length);
        if length == 0 || length > 65536 || frame > self.left {
            return Err(std::io::Error::other("invalid committed capture frame"));
        }
        self.left -= frame;
        let mut bytes = vec![0; usize::try_from(length).map_err(std::io::Error::other)?];
        self.file.read_exact(&mut bytes)?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(std::io::Error::other)
    }
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    /// Numbered lines of 100 bytes: where each byte came from can be read from it.
    fn line(index: usize) -> Vec<u8> {
        format!("{index:099}\n").into_bytes()
    }

    fn read_all(root: &Path, mut offset: u64) -> Vec<u8> {
        let mut output = Vec::new();
        loop {
            let (boundary, bytes) = DurableCapture::read(root, offset, 10_000).unwrap();
            offset = offset.max(boundary.oldest().raw) + u64::try_from(bytes.len()).unwrap();
            output.extend(bytes);
            if offset == boundary.bytes {
                return output;
            }
        }
    }

    #[test]
    fn a_full_capture_drops_its_oldest_output_and_keeps_the_newest() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let limits = Limits::of(MIN_LIMIT_BYTES);
        let mut capture = DurableCapture::create_limited(root.path(), limits).unwrap();
        let mut written = Vec::new();
        for index in 0..2000 {
            capture.append(&line(index)).unwrap();
            written.extend(line(index));
        }
        let boundary = capture.committed_boundary();
        assert!(boundary.cut());
        assert_eq!(boundary.bytes, u64::try_from(written.len()).unwrap());
        let held = boundary.bytes - boundary.oldest().raw;
        assert!(held <= limits.raw && boundary.stream_bytes - boundary.oldest().stream <= limits.stream);
        // Whichever of the two limits applies, a full capture keeps most of it.
        assert!(
            held * 4 > limits.raw * 3
                || (boundary.stream_bytes - boundary.oldest().stream) * 4 > limits.stream * 3
        );
        assert_eq!(
            read_all(root.path(), 0),
            written[written.len() - usize::try_from(held).unwrap()..]
        );
        // One file for each segment held, and the boundary.
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            boundary.segments.len() + 1
        );

        capture.end(None).unwrap();
        let ended = DurableCapture::validate_recovery(root.path()).unwrap();
        assert!(ended.ended() && !ended.complete());
    }

    #[test]
    fn events_read_in_parts_across_segments_and_a_gap() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture =
            DurableCapture::create_limited(root.path(), Limits::of(MIN_LIMIT_BYTES)).unwrap();
        for index in 0..2000 {
            capture.append(&line(index)).unwrap();
        }
        let oldest = capture.committed_boundary().oldest();
        let mut bytes = Vec::new();
        let mut offset = 0;
        loop {
            let (boundary, part) = DurableCapture::read_events(root.path(), offset, 777).unwrap();
            offset = offset.max(boundary.oldest().stream);
            assert!(!part.is_empty() || offset == boundary.stream_bytes);
            offset += u64::try_from(part.len()).unwrap();
            bytes.extend(part);
            if offset == boundary.stream_bytes {
                break;
            }
        }
        let mut rest = bytes.as_slice();
        let mut index = usize::try_from(oldest.raw / 100).unwrap();
        while !rest.is_empty() {
            let length = usize::try_from(u32::from_le_bytes(rest[..4].try_into().unwrap())).unwrap();
            let event: TerminalCaptureEvent = serde_json::from_slice(&rest[4..4 + length]).unwrap();
            let TerminalCaptureEventKind::Output { data } = event.event else {
                panic!("only output was captured");
            };
            assert_eq!(data, line(index));
            index += 1;
            rest = &rest[4 + length..];
        }
        assert_eq!(index, 2000);
    }

    #[test]
    fn a_capture_within_its_limit_stays_complete_and_warns_before_it() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture =
            DurableCapture::create_limited(root.path(), Limits::of(MIN_LIMIT_BYTES)).unwrap();
        capture.append(&vec![b'a'; 40_000]).unwrap();
        assert!(!capture.committed_boundary().nearly_full());
        capture.append(&vec![b'a'; 12_000]).unwrap();
        let boundary = capture.committed_boundary();
        assert!(boundary.nearly_full() && !boundary.cut());
        capture.end(None).unwrap();
        assert!(DurableCapture::boundary(root.path()).unwrap().complete());
        assert_eq!(read_all(root.path(), 0).len(), 52_000);
    }

    #[test]
    fn one_segment_keeps_the_first_format() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        capture.append(b"small").unwrap();
        let path = root.path().join("capture.json");
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["version"], 1);
        assert!(stored.get("segments").is_none());
        // As written before captures had segments and limits.
        let stream_bytes = stored["stream_bytes"].as_u64().unwrap();
        std::fs::write(
            &path,
            format!(
                r#"{{"version":1,"bytes":5,"stream_bytes":{stream_bytes},"eof":true,"error":null}}"#
            ),
        )
        .unwrap();
        assert!(
            DurableCapture::validate_recovery(root.path())
                .unwrap()
                .complete()
        );
    }
}

#[cfg(test)]
mod server_loss_tests {
    use super::*;

    #[test]
    fn windows_capture_append_resize_and_eof_persist_with_live_projection_readers() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        // A projection may retain an old metadata snapshot and event-stream
        // handle while the sole writer publishes the next durable boundary.
        let metadata_reader = std::fs::File::open(root.path().join("capture.json")).unwrap();
        let stream_reader = std::fs::File::open(root.path().join("events.bin")).unwrap();
        for _ in 0..16 {
            capture.append(b"tail").unwrap();
            capture.resize(73, 17).unwrap();
            let (boundary, bytes) = DurableCapture::read(root.path(), 0, 1024).unwrap();
            assert_eq!(boundary.bytes, capture.raw_bytes());
            assert_eq!(u64::try_from(bytes.len()).unwrap(), boundary.bytes);
            assert!(!boundary.eof);
        }
        capture.end(None).unwrap();
        let boundary = DurableCapture::validate_recovery(root.path()).unwrap();
        assert_eq!(boundary.bytes, 64);
        assert!(boundary.eof);
        assert!(boundary.error.is_none());
        drop((metadata_reader, stream_reader));
    }

    #[test]
    fn recovery_accepts_committed_v1_and_ignores_complete_uncommitted_frames() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        capture.append(b"committed").unwrap();
        let saved = std::fs::read(root.path().join("capture.json")).unwrap();
        capture.append(b"unacknowledged tail").unwrap();
        drop(capture);
        std::fs::write(root.path().join("capture.json"), saved).unwrap();
        let boundary = DurableCapture::validate_recovery(root.path()).unwrap();
        assert_eq!(boundary.bytes, 9);
        assert!(!boundary.eof);
        assert_eq!(
            DurableCapture::read(root.path(), 0, 64).unwrap().1,
            b"committed"
        );
    }

    #[test]
    fn recovery_rejects_corrupt_committed_frames_and_unknown_versions() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        capture.append(b"committed").unwrap();
        capture.file.seek(SeekFrom::Start(0)).unwrap();
        capture.file.write_all(&u32::MAX.to_le_bytes()).unwrap();
        assert!(DurableCapture::validate_recovery(root.path()).is_err());
        let mut boundary = capture.committed_boundary();
        boundary.version = 99;
        crate::atomic_state::commit(&root.path().join("capture.json"), &boundary).unwrap();
        assert!(DurableCapture::validate_recovery(root.path()).is_err());
    }

    #[test]
    fn failed_boundary_commit_never_advances_memory_or_allows_clean_end() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        capture.append(b"safe").unwrap();
        let boundary = root.path().join("capture.json");
        std::fs::remove_file(&boundary).unwrap();
        std::fs::create_dir(&boundary).unwrap();
        let error = capture.append(b"uncertain").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("publish durable state replacement")
        );
        assert_eq!(capture.raw_bytes(), 4);
        assert!(capture.end(None).is_err());
        assert!(capture.append(b"retry").is_err());
    }

    #[test]
    fn abandoned_writer_preserves_committed_output_without_claiming_eof() {
        let root = switchy_fs::standard::temp_dir::tempdir().unwrap();
        let mut capture = DurableCapture::create(root.path()).unwrap();
        capture.append(b"before server loss").unwrap();
        drop(capture); // No end acknowledgment, as with an interrupted owner.

        // A crash can leave an uncommitted partial frame after the boundary.
        std::fs::OpenOptions::new()
            .append(true)
            .open(root.path().join("events.bin"))
            .unwrap()
            .write_all(&[0xff, 0xff])
            .unwrap();
        let (boundary, bytes) = DurableCapture::read(root.path(), 0, 1024).unwrap();
        assert_eq!(bytes, b"before server loss");
        assert_eq!(boundary.bytes, u64::try_from(bytes.len()).unwrap());
        assert!(!boundary.eof, "owner loss is not a committed capture end");
        assert!(boundary.error.is_none());
        assert!(DurableCapture::create(root.path()).is_err());
        let (retained, bytes_again) = DurableCapture::read(root.path(), 0, 1024).unwrap();
        assert_eq!(bytes_again, bytes);
        assert!(!retained.eof);
    }
}

#[cfg(test)]
include!("durable_capture_tests.rs");
