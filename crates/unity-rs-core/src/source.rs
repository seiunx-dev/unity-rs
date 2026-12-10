use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;
#[cfg(not(unix))]
use std::sync::Mutex;

use crate::{Error, Result};

/// How far a [`RegionCursor`] reads ahead of a small read on a source that
/// does not say otherwise.
///
/// A parser asks for one field at a time, and on a file each of those was its
/// own `pread`: opening one 120 MB serialized file made 4.7 million of them.
/// 32 KiB turns a run of fields into one call while staying small enough that
/// a cursor opened for a single probe wastes little.
const DEFAULT_READ_AHEAD_BYTES: usize = 32 * 1024;

/// Random-access byte source used by parsers and lazy asset payloads.
pub trait Source: Send + Sync {
    fn len(&self) -> u64;

    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()>;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most bytes a [`RegionCursor`] should fetch in one call when it is
    /// asked for fewer, so that the small sequential reads of a parser share
    /// one `read_exact_at`. 32 KiB unless a source says otherwise.
    ///
    /// Zero turns read-ahead off, which is right for a source whose reads are
    /// already no more than a copy. The bytes of a source never change, so
    /// reading ahead cannot return different data; it only reads sooner.
    fn read_ahead_bytes(&self) -> usize {
        DEFAULT_READ_AHEAD_BYTES
    }
}

/// A source-bound, strictly bounded byte range.
///
/// Cloning a region is cheap. Cursors created from separate clones have
/// independent logical positions and may be consumed concurrently.
#[derive(Clone)]
pub struct Region {
    source: Arc<dyn Source>,
    source_offset: u64,
    length: u64,
}

impl Region {
    pub fn new(source: Arc<dyn Source>, source_offset: u64, length: u64) -> Result<Self> {
        let end = source_offset
            .checked_add(length)
            .ok_or_else(|| Error::invalid_data("source region range overflowed"))?;
        if end > source.len() {
            return Err(Error::invalid_data(format!(
                "source region {source_offset}..{end} exceeds source length {}",
                source.len()
            )));
        }
        Ok(Self {
            source,
            source_offset,
            length,
        })
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path)?;
        let length = file.metadata()?.len();
        Self::new(Arc::new(FileSource::new(file, length)), 0, length)
    }

    /// Concatenates bounded regions into one lazy random-access source.
    ///
    /// Segment bytes remain in their original sources and are read only when a
    /// consumer crosses the corresponding logical range.
    pub fn concatenate(segments: Vec<Self>, maximum_length: u64) -> Result<Self> {
        if segments.is_empty() {
            return Err(Error::invalid_data(
                "segmented source requires at least one region",
            ));
        }
        let source = SegmentedSource::new(segments, maximum_length)?;
        let length = source.length;
        Self::new(Arc::new(source), 0, length)
    }

    #[must_use]
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Self {
        Self::from_memory(MemorySource {
            bytes: bytes.into(),
        })
    }

    /// [`Self::from_bytes`] for an owned buffer, taking it over in place.
    ///
    /// `Vec<u8>` into `Arc<[u8]>` allocates and copies the whole buffer, so
    /// the decompressed entries and blocks this crate produces would briefly
    /// exist twice.
    #[must_use]
    pub(crate) fn from_vec(bytes: Vec<u8>) -> Self {
        Self::from_memory(MemorySource { bytes })
    }

    fn from_memory<B: AsRef<[u8]> + Send + Sync + 'static>(source: MemorySource<B>) -> Self {
        let source = Arc::new(source);
        Self {
            length: source.len(),
            source,
            source_offset: 0,
        }
    }

    #[must_use]
    pub const fn len(&self) -> u64 {
        self.length
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.length == 0
    }

    #[must_use]
    pub const fn source_offset(&self) -> u64 {
        self.source_offset
    }

    pub fn subregion(&self, offset: u64, length: u64) -> Result<Self> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| Error::invalid_data("subregion range overflowed"))?;
        if end > self.length {
            return Err(Error::invalid_data(format!(
                "subregion {offset}..{end} exceeds region length {}",
                self.length
            )));
        }
        let source_offset = self
            .source_offset
            .checked_add(offset)
            .ok_or_else(|| Error::invalid_data("subregion source offset overflowed"))?;
        Self::new(Arc::clone(&self.source), source_offset, length)
    }

    #[must_use]
    pub fn cursor(&self) -> RegionCursor {
        RegionCursor {
            read_ahead: self.source.read_ahead_bytes(),
            region: self.clone(),
            position: 0,
            buffer: Vec::new(),
            buffer_offset: 0,
        }
    }

    pub fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> Result<()> {
        self.read_exact_at_io(offset, output)?;
        Ok(())
    }

    pub fn copy_range<W: Write>(&self, offset: u64, length: u64, output: &mut W) -> Result<u64> {
        self.check_range(offset, length)?;
        let mut copied = 0_u64;
        let mut buffer = [0_u8; 16 * 1024];
        while copied < length {
            let remaining = length - copied;
            let chunk_length = usize::try_from(
                remaining.min(u64::try_from(buffer.len()).expect("buffer length fits in u64")),
            )
            .expect("chunk length is bounded by the fixed buffer");
            self.read_exact_at(offset + copied, &mut buffer[..chunk_length])?;
            output.write_all(&buffer[..chunk_length])?;
            copied += u64::try_from(chunk_length).expect("chunk length fits in u64");
        }
        Ok(copied)
    }

    pub fn read_to_vec(&self, maximum_length: u64) -> Result<Vec<u8>> {
        if self.length > maximum_length {
            return Err(Error::invalid_data(format!(
                "region is {} bytes, exceeding materialization limit {maximum_length}",
                self.length
            )));
        }
        let length = usize::try_from(self.length)
            .map_err(|_| Error::invalid_data("region is too large for this platform"))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|error| {
            Error::invalid_data(format!("cannot allocate {length} region bytes: {error}"))
        })?;
        bytes.resize(length, 0);
        self.read_exact_at(0, &mut bytes)?;
        Ok(bytes)
    }

    fn check_range(&self, offset: u64, length: u64) -> Result<()> {
        let end = offset
            .checked_add(length)
            .ok_or_else(|| Error::invalid_data("region read range overflowed"))?;
        if end > self.length {
            return Err(Error::invalid_data(format!(
                "region read {offset}..{end} exceeds length {}",
                self.length
            )));
        }
        Ok(())
    }

    fn read_exact_at_io(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        let length = u64::try_from(output.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer length overflowed"))?;
        let end = offset
            .checked_add(length)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read range overflowed"))?;
        if end > self.length {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("region read {offset}..{end} exceeds length {}", self.length),
            ));
        }
        let source_offset = self.source_offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "source offset overflowed")
        })?;
        self.source.read_exact_at(source_offset, output)
    }
}

impl fmt::Debug for Region {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Region")
            .field("source_offset", &self.source_offset)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Region {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.source, &other.source)
            && self.source_offset == other.source_offset
            && self.length == other.length
    }
}

impl Eq for Region {}

/// A sequential reader over a [`Region`].
///
/// Reads smaller than the source's [`Source::read_ahead_bytes`] are served
/// from one buffered window, so a parser's field-sized reads do not each
/// reach the source. Seeking only moves the position: a window that still
/// covers the new position keeps being used.
pub struct RegionCursor {
    region: Region,
    position: u64,
    /// Zero when the source asked for no read-ahead, or once a window could
    /// not be filled and the cursor went back to exact reads.
    read_ahead: usize,
    /// Region bytes `buffer_offset..buffer_offset + buffer.len()`.
    buffer: Vec<u8>,
    buffer_offset: u64,
}

impl RegionCursor {
    #[must_use]
    pub const fn region(&self) -> &Region {
        &self.region
    }

    #[must_use]
    pub const fn position(&self) -> u64 {
        self.position
    }

    /// The buffered bytes at the current position, if the window covers it.
    fn buffered(&self) -> Option<&[u8]> {
        let skip = usize::try_from(self.position.checked_sub(self.buffer_offset)?).ok()?;
        self.buffer.get(skip..).filter(|bytes| !bytes.is_empty())
    }

    /// Reads a window starting at the current position.
    ///
    /// `false` leaves the cursor unbuffered. The caller then reads exactly
    /// what was asked for, so a window that cannot be allocated or read never
    /// fails a read the source could have served, and never changes which
    /// error that read reports.
    fn fill(&mut self, remaining: u64) -> bool {
        let length = usize::try_from(remaining)
            .unwrap_or(usize::MAX)
            .min(self.read_ahead);
        self.buffer.clear();
        if self.buffer.try_reserve_exact(length).is_err() {
            self.read_ahead = 0;
            return false;
        }
        self.buffer.resize(length, 0);
        if self
            .region
            .read_exact_at_io(self.position, &mut self.buffer)
            .is_err()
        {
            self.buffer = Vec::new();
            self.read_ahead = 0;
            return false;
        }
        self.buffer_offset = self.position;
        true
    }
}

impl Read for RegionCursor {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let remaining = self.region.length - self.position;
        let count = usize::try_from(remaining.min(u64::try_from(output.len()).unwrap_or(u64::MAX)))
            .expect("read count is bounded by the output slice");
        if count == 0 {
            return Ok(0);
        }
        // A read at least as large as the window gains nothing from passing
        // through it, and would cost a second copy.
        if count < self.read_ahead && (self.buffered().is_some() || self.fill(remaining)) {
            let buffered = self.buffered().expect("the window covers the position");
            let count = count.min(buffered.len());
            output[..count].copy_from_slice(&buffered[..count]);
            self.position += u64::try_from(count).expect("read count fits in u64");
            return Ok(count);
        }
        self.region
            .read_exact_at_io(self.position, &mut output[..count])?;
        self.position += u64::try_from(count).expect("read count fits in u64");
        Ok(count)
    }
}

impl Seek for RegionCursor {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let target = match position {
            SeekFrom::Start(position) => i128::from(position),
            SeekFrom::Current(delta) => i128::from(self.position) + i128::from(delta),
            SeekFrom::End(delta) => i128::from(self.region.length) + i128::from(delta),
        };
        if target < 0 || target > i128::from(self.region.length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek target is outside the bounded region",
            ));
        }
        self.position = u64::try_from(target).expect("validated seek target fits in u64");
        Ok(self.position)
    }
}

/// A file read by absolute offset.
///
/// Parsing a serialized file is thousands of small reads, and pairing a seek
/// with each one costs a second syscall every time and forces the shared file
/// position under a lock. Unix `pread` takes the offset directly and leaves the
/// position alone, so neither is needed there. Platforms without it keep the
/// seek, and keep the lock that the shared position then requires.
struct PositionalFile {
    #[cfg(unix)]
    file: File,
    #[cfg(not(unix))]
    file: Mutex<File>,
}

impl PositionalFile {
    #[cfg(unix)]
    const fn new(file: File) -> Self {
        Self { file }
    }

    #[cfg(not(unix))]
    const fn new(file: File) -> Self {
        Self {
            file: Mutex::new(file),
        }
    }

    #[cfg(unix)]
    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        std::os::unix::fs::FileExt::read_exact_at(&self.file, output, offset)
    }

    #[cfg(not(unix))]
    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        let mut file = self
            .file
            .lock()
            .map_err(|_| io::Error::other("source file lock was poisoned"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(output)
    }
}

struct FileSource {
    file: PositionalFile,
    length: u64,
}

impl FileSource {
    const fn new(file: File, length: u64) -> Self {
        Self {
            file: PositionalFile::new(file),
            length,
        }
    }
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.length
    }

    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(offset, output)
    }
}

struct MemorySource<B> {
    bytes: B,
}

impl<B: AsRef<[u8]> + Send + Sync> Source for MemorySource<B> {
    fn len(&self) -> u64 {
        u64::try_from(self.bytes.as_ref().len()).unwrap_or(u64::MAX)
    }

    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        let start = usize::try_from(offset).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "memory source offset overflowed",
            )
        })?;
        let end = start.checked_add(output.len()).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "memory read range overflowed")
        })?;
        let source = self.bytes.as_ref().get(start..end).ok_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "memory read exceeds source")
        })?;
        output.copy_from_slice(source);
        Ok(())
    }

    /// A read here is already a bounds check and a copy.
    fn read_ahead_bytes(&self) -> usize {
        0
    }
}

struct SourceSegment {
    start: u64,
    region: Region,
}

/// Checks that a [`Source`] read of `output_length` bytes at `offset` stays
/// within `length`, returning the read's length. Errors name `context` (for
/// example "segmented read") and the `what` whose length was exceeded.
pub(crate) fn check_source_read(
    offset: u64,
    output_length: usize,
    length: u64,
    context: &str,
    what: &str,
) -> io::Result<u64> {
    let output_length = u64::try_from(output_length)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "buffer length overflowed"))?;
    let end = offset.checked_add(output_length).ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("{context} overflowed"))
    })?;
    if end > length {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{context} {offset}..{end} exceeds {what} length {length}"),
        ));
    }
    Ok(output_length)
}

struct SegmentedSource {
    segments: Vec<SourceSegment>,
    length: u64,
    /// The largest read-ahead any segment's source asks for: a window is
    /// worth having as soon as one segment is not memory.
    read_ahead: usize,
}

impl SegmentedSource {
    fn new(regions: Vec<Region>, maximum_length: u64) -> Result<Self> {
        let mut length = 0_u64;
        let mut read_ahead = 0_usize;
        let mut segments = Vec::new();
        segments.try_reserve_exact(regions.len()).map_err(|error| {
            Error::invalid_data(format!("cannot allocate segmented source table: {error}"))
        })?;
        for region in regions {
            read_ahead = read_ahead.max(region.source.read_ahead_bytes());
            let start = length;
            length = length
                .checked_add(region.len())
                .ok_or_else(|| Error::invalid_data("segmented source length overflowed"))?;
            if length > maximum_length {
                return Err(Error::invalid_data(format!(
                    "segmented source is {length} bytes, exceeding limit {maximum_length}"
                )));
            }
            segments.push(SourceSegment { start, region });
        }
        Ok(Self {
            segments,
            length,
            read_ahead,
        })
    }
}

impl Source for SegmentedSource {
    fn len(&self) -> u64 {
        self.length
    }

    fn read_ahead_bytes(&self) -> usize {
        self.read_ahead
    }

    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        check_source_read(
            offset,
            output.len(),
            self.length,
            "segmented read",
            "source",
        )?;

        let mut source_offset = offset;
        let mut output_offset = 0_usize;
        while output_offset < output.len() {
            let segment_index = self
                .segments
                .partition_point(|segment| segment.start <= source_offset)
                .checked_sub(1)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "segmented read does not map to a source region",
                    )
                })?;
            let segment = &self.segments[segment_index];
            let region_offset = source_offset.checked_sub(segment.start).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "segment offset underflowed")
            })?;
            let available = segment
                .region
                .len()
                .checked_sub(region_offset)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "segment offset exceeds its region",
                    )
                })?;
            if available == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "segmented read selected an empty region",
                ));
            }
            let output_remaining = output.len() - output_offset;
            let count =
                usize::try_from(available.min(u64::try_from(output_remaining).unwrap_or(u64::MAX)))
                    .expect("segment read length is bounded by the output slice");
            let output_end = output_offset.checked_add(count).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "output offset overflowed")
            })?;
            segment
                .region
                .read_exact_at_io(region_offset, &mut output[output_offset..output_end])?;
            source_offset = source_offset
                .checked_add(u64::try_from(count).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "read length overflowed")
                })?)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "source offset overflowed")
                })?;
            output_offset = output_end;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read, Seek, SeekFrom};
    use std::sync::{Arc, Mutex};

    use super::{DEFAULT_READ_AHEAD_BYTES, Region, Source};

    /// Bytes behind a [`Source`] that records every read, reads ahead by
    /// `read_ahead`, and refuses any read reaching `fails_from`.
    struct RecordingSource {
        bytes: Vec<u8>,
        read_ahead: usize,
        fails_from: u64,
        reads: Mutex<Vec<(u64, usize)>>,
    }

    impl RecordingSource {
        fn region(bytes: Vec<u8>, read_ahead: usize, fails_from: u64) -> (Arc<Self>, Region) {
            let length = bytes.len() as u64;
            let source = Arc::new(Self {
                bytes,
                read_ahead,
                fails_from,
                reads: Mutex::new(Vec::new()),
            });
            let region = Region::new(source.clone(), 0, length).unwrap();
            (source, region)
        }

        fn take_reads(&self) -> Vec<(u64, usize)> {
            std::mem::take(&mut *self.reads.lock().unwrap())
        }
    }

    impl Source for RecordingSource {
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
            self.reads.lock().unwrap().push((offset, output.len()));
            if offset + output.len() as u64 > self.fails_from {
                return Err(io::Error::other("this part of the source cannot be read"));
            }
            let start = usize::try_from(offset).unwrap();
            output.copy_from_slice(&self.bytes[start..start + output.len()]);
            Ok(())
        }

        fn read_ahead_bytes(&self) -> usize {
            self.read_ahead
        }
    }

    fn pattern(length: usize) -> Vec<u8> {
        (0..length)
            .map(|index| u8::try_from(index * 31 % 251).unwrap())
            .collect()
    }

    #[test]
    fn small_sequential_reads_share_one_source_read() {
        let bytes = pattern(100);
        let (source, region) = RecordingSource::region(bytes.clone(), 16, u64::MAX);
        let mut cursor = region.cursor();
        let mut field = [0_u8; 4];
        for index in 0..4 {
            cursor.read_exact(&mut field).unwrap();
            assert_eq!(field, bytes[index * 4..index * 4 + 4]);
        }
        assert_eq!(source.take_reads(), [(0, 16)]);

        // Seeking inside the window, in either direction, reads nothing.
        cursor.seek(SeekFrom::Start(2)).unwrap();
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[2..6]);
        cursor.seek(SeekFrom::Current(6)).unwrap();
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[12..16]);
        assert!(source.take_reads().is_empty());

        // A read that starts inside the window and runs past it takes what
        // the window has, then the next window.
        cursor.seek(SeekFrom::Start(14)).unwrap();
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[14..18]);
        assert_eq!(source.take_reads(), [(16, 16)]);

        // A read no smaller than the window goes straight to the source and
        // leaves the window where it was.
        let mut large = [0_u8; 16];
        cursor.seek(SeekFrom::Start(40)).unwrap();
        cursor.read_exact(&mut large).unwrap();
        assert_eq!(large, bytes[40..56]);
        assert_eq!(source.take_reads(), [(40, 16)]);
        cursor.seek(SeekFrom::Start(20)).unwrap();
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[20..24]);
        assert!(source.take_reads().is_empty());

        // The last window stops at the end of the region.
        cursor.seek(SeekFrom::Start(94)).unwrap();
        let mut tail = Vec::new();
        cursor.read_to_end(&mut tail).unwrap();
        assert_eq!(tail, bytes[94..]);
        assert_eq!(source.take_reads(), [(94, 6)]);
        assert_eq!(cursor.read(&mut field).unwrap(), 0);
    }

    #[test]
    fn a_window_never_reaches_outside_its_subregion() {
        let bytes = pattern(64);
        let (source, root) = RecordingSource::region(bytes.clone(), 32, u64::MAX);
        let region = root.subregion(10, 12).unwrap();
        let mut cursor = region.cursor();
        let mut field = [0_u8; 4];
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[10..14]);
        assert_eq!(source.take_reads(), [(10, 12)]);
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, bytes[14..22]);
        assert!(source.take_reads().is_empty());
    }

    #[test]
    fn a_window_that_cannot_be_read_does_not_fail_a_read_that_can() {
        // Bytes 0..8 are readable and the rest is not. Without read-ahead a
        // parser reading the first eight bytes succeeds, so with it that
        // parser must still succeed, and a read of the bad part must report
        // the source's own error.
        let bytes = pattern(64);
        let (source, region) = RecordingSource::region(bytes.clone(), 32, 8);
        let mut cursor = region.cursor();
        let mut field = [0_u8; 4];
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[..4]);
        // The window was tried once, then the exact read.
        assert_eq!(source.take_reads(), [(0, 32), (0, 4)]);
        cursor.read_exact(&mut field).unwrap();
        assert_eq!(field, bytes[4..8]);
        assert_eq!(source.take_reads(), [(4, 4)]);
        let error = cursor.read_exact(&mut field).unwrap_err();
        assert!(error.to_string().contains("cannot be read"), "{error}");
        assert_eq!(cursor.position(), 8);
    }

    #[test]
    fn buffered_and_unbuffered_cursors_read_the_same_bytes() {
        let bytes = pattern(5000);
        let (_, buffered) = RecordingSource::region(bytes.clone(), 97, u64::MAX);
        let (_, direct) = RecordingSource::region(bytes, 0, u64::MAX);
        let mut left = buffered.cursor();
        let mut right = direct.cursor();
        // A fixed pseudo-random walk of seeks and reads of every size class.
        let mut state = 0x9E37_79B9_u32;
        for _ in 0..4000 {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let length = (state >> 8) as usize % 220;
            if state % 5 == 0 {
                let target = u64::from(state >> 12) % 5001;
                assert_eq!(
                    left.seek(SeekFrom::Start(target)).unwrap(),
                    right.seek(SeekFrom::Start(target)).unwrap()
                );
            }
            let mut a = vec![0_u8; length];
            let mut b = vec![0_u8; length];
            let read_a = read_fully(&mut left, &mut a);
            let read_b = read_fully(&mut right, &mut b);
            assert_eq!(read_a, read_b);
            assert_eq!(a, b);
            assert_eq!(left.position(), right.position());
        }
    }

    fn read_fully(reader: &mut impl Read, output: &mut [u8]) -> usize {
        let mut total = 0;
        while total < output.len() {
            match reader.read(&mut output[total..]).unwrap() {
                0 => break,
                count => total += count,
            }
        }
        total
    }

    #[test]
    fn only_sources_that_pay_per_read_ask_for_read_ahead() {
        let memory = Region::from_bytes(pattern(64));
        assert_eq!(memory.source.read_ahead_bytes(), 0);
        let (_, recorded) = RecordingSource::region(pattern(64), 16, u64::MAX);
        // A concatenation reads ahead as soon as one of its parts would.
        let mixed = Region::concatenate(vec![memory.clone(), recorded], u64::MAX).unwrap();
        assert_eq!(mixed.source.read_ahead_bytes(), 16);
        let memory_only = Region::concatenate(vec![memory.clone(), memory], u64::MAX).unwrap();
        assert_eq!(memory_only.source.read_ahead_bytes(), 0);

        let path = std::env::temp_dir().join(format!(
            "unity-rs-read-ahead-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::write(&path, pattern(64)).unwrap();
        let file = Region::from_file(&path).unwrap();
        assert_eq!(file.source.read_ahead_bytes(), DEFAULT_READ_AHEAD_BYTES);
        let mut bytes = Vec::new();
        file.cursor().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, pattern(64));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn subregions_and_cursors_are_strictly_bounded() {
        let root = Region::from_bytes(Vec::from(&b"0123456789"[..]));
        let region = root.subregion(2, 5).unwrap();
        let mut cursor = region.cursor();
        let mut bytes = Vec::new();
        cursor.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"23456");
        assert!(cursor.seek(SeekFrom::Start(6)).is_err());
        assert!(root.subregion(8, 3).is_err());
    }

    #[test]
    fn owned_vector_regions_read_like_shared_byte_regions() {
        let bytes = b"0123456789".to_vec();
        let owned = Region::from_vec(bytes.clone());
        let shared = Region::from_bytes(bytes);
        assert_eq!(owned.len(), shared.len());
        assert_eq!(
            owned.read_to_vec(10).unwrap(),
            shared.read_to_vec(10).unwrap()
        );
        let owned_tail = owned.subregion(4, 6).unwrap();
        let shared_tail = shared.subregion(4, 6).unwrap();
        assert_eq!(
            owned_tail.read_to_vec(6).unwrap(),
            shared_tail.read_to_vec(6).unwrap()
        );
        assert!(owned.subregion(8, 3).is_err());
        assert!(owned.read_to_vec(9).is_err());
    }

    #[test]
    fn cloned_cursors_have_independent_positions() {
        let region = Region::from_bytes(Vec::from(&b"abcdef"[..]));
        let mut first = region.cursor();
        let mut second = region.cursor();
        let mut byte = [0_u8; 1];

        first.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"a");
        second.seek(SeekFrom::Start(3)).unwrap();
        second.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"d");
        first.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"b");
    }

    #[test]
    fn copies_and_materializes_with_limits() {
        let region = Region::from_bytes(Vec::from(&b"payload"[..]));
        let mut output = Vec::new();
        assert_eq!(region.copy_range(1, 3, &mut output).unwrap(), 3);
        assert_eq!(output, b"ayl");
        assert_eq!(region.read_to_vec(7).unwrap(), b"payload");
        assert!(region.read_to_vec(6).is_err());
    }

    #[test]
    fn concatenated_regions_read_lazily_across_segment_boundaries() {
        let region = Region::concatenate(
            vec![
                Region::from_bytes(Vec::from(&b"abc"[..])),
                Region::from_bytes(Vec::<u8>::new()),
                Region::from_bytes(Vec::from(&b"defg"[..])),
            ],
            7,
        )
        .unwrap();

        assert_eq!(region.len(), 7);
        let mut bytes = [0_u8; 5];
        region.read_exact_at(1, &mut bytes).unwrap();
        assert_eq!(&bytes, b"bcdef");
        assert_eq!(
            region.subregion(2, 4).unwrap().read_to_vec(4).unwrap(),
            b"cdef"
        );
        assert!(Region::concatenate(vec![region], 6).is_err());
    }
}
