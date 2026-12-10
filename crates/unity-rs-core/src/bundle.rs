use std::cmp::{max, min};
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Cursor, Read, Seek, Write};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};

use crate::endian::{Endian, EndianReader, checked_length};
use crate::source::{Region, Source, check_source_read};
use crate::unity_cn::{
    ARCHIVE_ENCRYPTED_FLAG as UNITY_CN_ENCRYPTED_FLAG, ArchiveDecryptor,
    HEADER_BYTES as UNITY_CN_HEADER_BYTES, UnityCnHeader, UnityCnKey,
};
use crate::unity_version::UnityVersion;
use crate::{Error, Result};

const ARCHIVE_COMPRESSION_MASK: u32 = 0x3f;
const BLOCKS_AND_DIRECTORY_INFO_COMBINED: u32 = 0x40;
const BLOCKS_INFO_AT_END: u32 = 0x80;
const BLOCK_INFO_NEEDS_PADDING_AT_START: u32 = 0x200;
const UNITY_CN_V1_FLAG: u32 = 0x200;
const UNITY_CN_V2_V3_FLAGS: u32 = 0x1400;
const STORAGE_BLOCK_COMPRESSION_MASK: u16 = 0x3f;

/// Common prefix shared by `UnityWeb`, `UnityRaw`, `UnityArchive`, and `UnityFS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleHeader {
    pub signature: String,
    pub version: u32,
    pub unity_version: String,
    pub unity_revision: UnityVersion,
}

impl BundleHeader {
    pub fn read<R: Read + Seek>(reader: &mut EndianReader<R>) -> Result<Self> {
        reader.set_endian(Endian::Big);
        let signature = reader.read_c_string_required(32_767, "bundle signature")?;
        if !matches!(
            signature.as_str(),
            "UnityWeb" | "UnityRaw" | "UnityArchive" | "UnityFS"
        ) {
            return Err(Error::invalid_data(format!(
                "unsupported Unity bundle signature: {signature:?}"
            )));
        }
        let version = reader.read_u32()?;
        let unity_version = reader.read_c_string_required(32_767, "bundle generator version")?;
        let revision = reader.read_c_string_required(32_767, "bundle Unity revision")?;
        let unity_revision = if revision.is_empty() {
            UnityVersion::default()
        } else {
            UnityVersion::from_str(&revision).map_err(|error| {
                Error::invalid_data(format!("invalid bundle Unity revision: {error}"))
            })?
        };

        Ok(Self {
            signature,
            version,
            unity_version,
            unity_revision,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressionType {
    None,
    Lzma,
    Lz4,
    Lz4Hc,
    Lzham,
    Zstd,
    Oodle,
    Unknown(u8),
}

impl CompressionType {
    #[must_use]
    pub const fn from_code(code: u8) -> Self {
        match code {
            0 => Self::None,
            1 => Self::Lzma,
            2 => Self::Lz4,
            3 => Self::Lz4Hc,
            4 => Self::Lzham,
            5 => Self::Zstd,
            6 => Self::Oodle,
            value => Self::Unknown(value),
        }
    }

    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::None => 0,
            Self::Lzma => 1,
            Self::Lz4 => 2,
            Self::Lz4Hc => 3,
            Self::Lzham => 4,
            Self::Zstd => 5,
            Self::Oodle => 6,
            Self::Unknown(value) => value,
        }
    }
}

/// Safe boundary for an externally supplied Oodle implementation.
///
/// The core allocates an initialized destination of the exact declared size
/// and verifies the returned byte count. Implementations should translate the
/// native decoder's signed result into either a byte count or an error.
pub trait OodleDecoder: Send + Sync {
    fn decompress(&self, input: &[u8], output: &mut [u8]) -> Result<usize>;
}

#[derive(Clone, Default)]
struct OodleDecoderSlot(Option<Arc<dyn OodleDecoder>>);

impl OodleDecoderSlot {
    fn as_deref(&self) -> Option<&dyn OodleDecoder> {
        self.0.as_deref()
    }
}

impl fmt::Debug for OodleDecoderSlot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("OodleDecoderSlot")
            .field(&self.0.as_ref().map(|_| "<configured>"))
            .finish()
    }
}

impl PartialEq for OodleDecoderSlot {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

impl Eq for OodleDecoderSlot {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveFlags(pub u32);

impl ArchiveFlags {
    #[must_use]
    pub const fn compression(self) -> CompressionType {
        CompressionType::from_code((self.0 & ARCHIVE_COMPRESSION_MASK) as u8)
    }

    #[must_use]
    pub const fn blocks_info_at_end(self) -> bool {
        self.0 & BLOCKS_INFO_AT_END != 0
    }

    #[must_use]
    pub const fn block_info_needs_padding(self) -> bool {
        self.0 & BLOCK_INFO_NEEDS_PADDING_AT_START != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityFsHeader {
    pub common: BundleHeader,
    pub size: u64,
    pub compressed_blocks_info_size: u32,
    pub uncompressed_blocks_info_size: u32,
    pub flags: ArchiveFlags,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageBlock {
    pub uncompressed_size: u32,
    pub compressed_size: u32,
    pub flags: u16,
    pub compression: CompressionType,
    /// Offset of this block's compressed bytes within the bound bundle region.
    pub compressed_offset: u64,
    /// Logical offset of this block in the concatenated uncompressed stream.
    pub uncompressed_offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleEntry {
    pub offset: u64,
    pub size: u64,
    pub flags: u32,
    pub path: String,
    pub file_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityFsBundle {
    pub header: UnityFsHeader,
    pub blocks_info_hash: [u8; 16],
    pub blocks: Vec<StorageBlock>,
    pub entries: Vec<BundleEntry>,
    /// Position within the bundle region at which block bytes begin.
    pub data_offset: u64,
    /// Position immediately after this bundle, relative to its bound region.
    pub bundle_end: u64,
    entry_read_limit: u64,
    decoder: BlockDecoder,
    pub(crate) blocks_info_observation: BlocksInfoObservation,
    pub(crate) header_end: u64,
    pub(crate) blocks_info_return_position: u64,
    pub(crate) blocks_info_offset: u64,
    pub(crate) blocks_info_end: u64,
    pub(crate) block_data_limit: u64,
    pub(crate) compressed_block_data_end: u64,
}

/// Bytes consumed by the known fields of the decompressed blocks-info table.
/// A remainder is intentionally not interpreted as parsed metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlocksInfoObservation {
    /// Total decompressed blocks-info bytes declared by the bundle header.
    pub declared_bytes: u64,
    /// Cursor position after the parser consumed all currently known fields.
    pub known_bytes_consumed: u64,
    /// Uninterpreted suffix length after the known fields.
    pub remaining_bytes: u64,
    /// Whether the uninterpreted suffix contains only zero bytes.
    pub remainder_is_all_zero: bool,
}

/// Shared work budget used only by the opt-in `UnityFS` coverage observer and
/// the opt-in bounded runtime snapshot loader. Ordinary entry reads
/// deliberately do not use or mutate this budget.
#[derive(Debug)]
pub(crate) struct AuditBlockBudget {
    compressed_bytes: u64,
    uncompressed_bytes: u64,
    attempts: usize,
    checks: usize,
}

impl AuditBlockBudget {
    pub(crate) const fn new(
        compressed_bytes: u64,
        uncompressed_bytes: u64,
        attempts: usize,
        checks: usize,
    ) -> Self {
        Self {
            compressed_bytes,
            uncompressed_bytes,
            attempts,
            checks,
        }
    }

    fn check_block(&mut self) -> bool {
        if self.checks == 0 {
            return false;
        }
        self.checks -= 1;
        true
    }

    fn charge_block_attempt(&mut self, compressed_bytes: u64, uncompressed_bytes: u64) -> bool {
        if self.attempts == 0
            || compressed_bytes > self.compressed_bytes
            || uncompressed_bytes > self.uncompressed_bytes
        {
            return false;
        }
        self.attempts -= 1;
        self.compressed_bytes -= compressed_bytes;
        self.uncompressed_bytes -= uncompressed_bytes;
        true
    }

    fn charge_uncompressed_copy(&mut self, bytes: u64) -> bool {
        self.charge_block_attempt(bytes, bytes)
    }

    /// Unspent `(compressed bytes, uncompressed bytes, attempts, checks)`.
    pub(crate) const fn remaining(&self) -> (u64, u64, usize, usize) {
        (
            self.compressed_bytes,
            self.uncompressed_bytes,
            self.attempts,
            self.checks,
        )
    }
}

/// Everything needed to turn one storage block back into its bytes: the
/// bundle's bound region, the decompression limits, the injected Oodle
/// decoder and the `UnityCN` decryptor. Cheap to clone, so a lazily decoded
/// entry region can own one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BlockDecoder {
    region: Region,
    max_lzma_memory_kib: u32,
    max_zstd_window_log: u32,
    oodle_decoder: OodleDecoderSlot,
    decryptor: Option<ArchiveDecryptor>,
}

impl BlockDecoder {
    /// Reads one block's stored bytes, decrypting them when the block is
    /// marked encrypted.
    ///
    /// `UnityCN` obfuscates only compressed blocks; an uncompressed block is
    /// stored in the clear and never reaches here.
    fn block_bytes(&self, block: &StorageBlock, block_index: usize) -> Result<Vec<u8>> {
        let mut bytes = self
            .region
            .subregion(block.compressed_offset, u64::from(block.compressed_size))?
            .read_to_vec(u64::from(block.compressed_size))?;
        if let Some(decryptor) = &self.decryptor
            && u32::from(block.flags) & UNITY_CN_ENCRYPTED_FLAG != 0
        {
            decryptor.decrypt_block(&mut bytes, block_index)?;
        }
        Ok(bytes)
    }

    /// Decodes one LZ4 or LZ4HC block straight into `output`, which must be
    /// exactly the block's declared size.
    fn decode_lz4_into(
        &self,
        block: &StorageBlock,
        block_index: usize,
        output: &mut [u8],
    ) -> Result<()> {
        let compressed = self.block_bytes(block, block_index)?;
        decompress_lz4_into(&compressed, output, "UnityFS data block")
    }

    /// Decodes one compressed storage block to exactly its declared size.
    /// LZHAM and unknown codes are refused as `Unsupported`, as
    /// `copy_entry` refuses them.
    fn decode(&self, block: &StorageBlock, block_index: usize) -> Result<Vec<u8>> {
        if !matches!(
            block.compression,
            CompressionType::Lz4
                | CompressionType::Lz4Hc
                | CompressionType::Lzma
                | CompressionType::Zstd
                | CompressionType::Oodle
        ) {
            return Err(Error::unsupported(format!(
                "UnityFS {:?} data block decompression",
                block.compression
            )));
        }
        let compressed = self.block_bytes(block, block_index)?;
        match block.compression {
            CompressionType::Lz4 | CompressionType::Lz4Hc => decompress_lz4(
                &compressed,
                u64::from(block.uncompressed_size),
                "UnityFS data block",
            ),
            _ => decompress_unity_block(
                block.compression,
                &compressed,
                u64::from(block.uncompressed_size),
                BundleParseLimits {
                    max_lzma_memory_kib: self.max_lzma_memory_kib,
                    max_zstd_window_log: self.max_zstd_window_log,
                    ..BundleParseLimits::default()
                },
                "UnityFS data block",
                self.oodle_decoder.as_deref(),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleParseLimits {
    pub max_blocks_info_size: u64,
    pub max_blocks: usize,
    pub max_entries: usize,
    pub max_path_length: usize,
    pub max_entry_read_size: u64,
    pub max_compressed_block_size: u64,
    pub max_uncompressed_block_size: u64,
    pub max_lzma_memory_kib: u32,
    pub max_zstd_window_log: u32,
}

impl Default for BundleParseLimits {
    fn default() -> Self {
        Self {
            max_blocks_info_size: 256 * 1024 * 1024,
            max_blocks: 1_000_000,
            max_entries: 1_000_000,
            max_path_length: 32_767,
            max_entry_read_size: 256 * 1024 * 1024,
            max_compressed_block_size: 512 * 1024 * 1024,
            max_uncompressed_block_size: 512 * 1024 * 1024,
            max_lzma_memory_kib: 512 * 1024,
            max_zstd_window_log: 29,
        }
    }
}

/// Options used both while opening a `UnityFS` bundle and while lazily reading
/// its entries.
#[derive(Clone, Default)]
pub struct BundleOpenOptions {
    pub limits: BundleParseLimits,
    pub oodle_decoder: Option<Arc<dyn OodleDecoder>>,
    /// Key for UnityCN-encrypted bundles. Without one they stay refused.
    pub unity_cn_key: Option<UnityCnKey>,
}

impl fmt::Debug for BundleOpenOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BundleOpenOptions")
            .field("limits", &self.limits)
            .field(
                "oodle_decoder",
                &self.oodle_decoder.as_ref().map(|_| "<configured>"),
            )
            .field("unity_cn_key", &self.unity_cn_key)
            .finish()
    }
}

struct UnityFsLayout {
    size: u64,
    compressed_blocks_info_size: u32,
    uncompressed_blocks_info_size: u32,
    flags: ArchiveFlags,
    bundle_end: u64,
    compressed_size: u64,
    uncompressed_size: u64,
    decryptor: Option<ArchiveDecryptor>,
}

fn read_unity_fs_layout<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    bundle_start: u64,
    common: &BundleHeader,
    is_legacy_v6: bool,
    limits: BundleParseLimits,
    unity_cn_key: Option<UnityCnKey>,
) -> Result<UnityFsLayout> {
    let size = non_negative_i64(reader.read_i64()?, "UnityFS bundle size")?;
    let compressed_blocks_info_size = reader.read_u32()?;
    let uncompressed_blocks_info_size = reader.read_u32()?;
    let flags = ArchiveFlags(reader.read_u32()?);
    if is_legacy_v6 {
        reader.read_u8()?;
    }
    let bundle_end = bundle_start
        .checked_add(size)
        .ok_or_else(|| Error::invalid_data("UnityFS bundle end overflowed"))?;
    let stream_length = reader.len()?;
    if bundle_end > stream_length {
        return Err(Error::invalid_data(format!(
            "UnityFS bundle ends at {bundle_end}, beyond stream length {stream_length}"
        )));
    }
    if bundle_end < reader.position()? {
        return Err(Error::invalid_data(
            "UnityFS declared size is smaller than its header",
        ));
    }
    let compressed_size = u64::from(compressed_blocks_info_size);
    let uncompressed_size = u64::from(uncompressed_blocks_info_size);
    validate_blocks_info_sizes(compressed_size, uncompressed_size, limits)?;
    let decryptor = read_unity_cn_decryptor(reader, common, flags, unity_cn_key)?;
    Ok(UnityFsLayout {
        size,
        compressed_blocks_info_size,
        uncompressed_blocks_info_size,
        flags,
        bundle_end,
        compressed_size,
        uncompressed_size,
        decryptor,
    })
}

fn read_unity_cn_decryptor<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    common: &BundleHeader,
    flags: ArchiveFlags,
    unity_cn_key: Option<UnityCnKey>,
) -> Result<Option<ArchiveDecryptor>> {
    if !has_unity_cn_flag(common, flags) {
        return Ok(None);
    }
    let key = unity_cn_key.ok_or_else(|| {
        Error::unsupported("UnityCN-encrypted UnityFS bundles need a caller-supplied key")
    })?;
    let length = usize::try_from(UNITY_CN_HEADER_BYTES)
        .map_err(|_| Error::invalid_data("UnityCN header size does not fit this platform"))?;
    let header = UnityCnHeader::parse(reader.read_bytes(length)?.as_slice())?;
    Ok(Some(ArchiveDecryptor::new(&header, key)?))
}

#[allow(clippy::too_many_arguments)]
fn read_compressed_blocks_info<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    bundle_start: u64,
    bundle_end: u64,
    compressed_size: u64,
    return_position: u64,
    flags: ArchiveFlags,
) -> Result<(Vec<u8>, u64)> {
    let offset = if flags.blocks_info_at_end() {
        bundle_end
            .checked_sub(compressed_size)
            .ok_or_else(|| Error::invalid_data("UnityFS blocks info exceeds bundle size"))?
    } else {
        return_position
    };
    let end = offset
        .checked_add(compressed_size)
        .ok_or_else(|| Error::invalid_data("UnityFS blocks info range overflowed"))?;
    if offset < bundle_start || end > bundle_end {
        return Err(Error::invalid_data(
            "UnityFS blocks info is outside the declared bundle range",
        ));
    }
    if flags.blocks_info_at_end() && offset < return_position {
        return Err(Error::invalid_data(
            "tail UnityFS blocks info overlaps the bundle header",
        ));
    }
    reader.set_position(offset)?;
    let length = usize::try_from(compressed_size)
        .map_err(|_| Error::invalid_data("UnityFS blocks info is too large for this platform"))?;
    let bytes = reader.read_bytes(length)?;
    if flags.blocks_info_at_end() {
        reader.set_position(return_position)?;
    }
    Ok((bytes, offset))
}

fn decrypt_blocks_info(
    bytes: &mut [u8],
    decryptor: Option<&ArchiveDecryptor>,
    flags: ArchiveFlags,
) -> Result<()> {
    if let Some(decryptor) = decryptor
        && flags.0 & UNITY_CN_ENCRYPTED_FLAG != 0
        && flags.compression() != CompressionType::None
    {
        decryptor.decrypt_block(bytes, 0)?;
    }
    Ok(())
}

impl UnityFsBundle {
    pub fn open(region: &Region) -> Result<Self> {
        Self::open_with_options(region, BundleOpenOptions::default())
    }

    pub fn open_with_limits(region: &Region, limits: BundleParseLimits) -> Result<Self> {
        Self::open_with_options(
            region,
            BundleOpenOptions {
                limits,
                ..BundleOpenOptions::default()
            },
        )
    }

    pub fn open_with_options(region: &Region, options: BundleOpenOptions) -> Result<Self> {
        Self::open_inner(region, options, RemainderScan::Skip)
    }

    /// Opens a bundle for the opt-in coverage audit, which also reports
    /// whether the uninterpreted blocks-info suffix is all zero. Ordinary
    /// opens never scan that suffix.
    pub(crate) fn open_for_audit(region: &Region, options: BundleOpenOptions) -> Result<Self> {
        Self::open_inner(region, options, RemainderScan::Scan)
    }

    // Keeping the header, blocks-info location, and logical block mapping in one
    // linear routine makes the format's position transitions auditable.
    #[allow(clippy::too_many_lines)]
    fn open_inner(
        region: &Region,
        options: BundleOpenOptions,
        remainder_scan: RemainderScan,
    ) -> Result<Self> {
        let BundleOpenOptions {
            limits,
            oodle_decoder,
            unity_cn_key,
        } = options;
        let mut reader = EndianReader::new(region.cursor(), Endian::Big);
        let bundle_start = reader.position()?;
        let common = BundleHeader::read(&mut reader)?;
        // 8 is the version modern Unity writes, and its header and blocks
        // info are v7's -- the managed reader does not distinguish them at
        // all, branching only on `>= 7`. Refusing it meant refusing every
        // bundle a current game ships; four real ones read identically to
        // UnityPy once it is accepted. Later versions stay refused rather
        // than assumed compatible, because that is the difference between
        // reading a file and guessing at it.
        let is_legacy_v6 = validate_unity_fs_signature(&common)?;
        let layout = read_unity_fs_layout(
            &mut reader,
            bundle_start,
            &common,
            is_legacy_v6,
            limits,
            unity_cn_key,
        )?;
        let UnityFsLayout {
            size,
            compressed_blocks_info_size,
            uncompressed_blocks_info_size,
            flags,
            bundle_end,
            compressed_size,
            uncompressed_size,
            decryptor,
        } = layout;

        let header_end = reader.position()?;
        align_blocks_info(&mut reader, bundle_start, &common, flags, bundle_end)?;
        let blocks_info_return_position = reader.position()?;

        let (mut blocks_info_bytes, blocks_info_offset) = read_compressed_blocks_info(
            &mut reader,
            bundle_start,
            bundle_end,
            compressed_size,
            blocks_info_return_position,
            flags,
        )?;
        decrypt_blocks_info(&mut blocks_info_bytes, decryptor.as_ref(), flags)?;
        let blocks_info = decompress_blocks_info(
            flags.compression(),
            blocks_info_bytes,
            uncompressed_size,
            limits,
            oodle_decoder.as_deref(),
        )?;
        let parsed_blocks_info = parse_blocks_info_observed(&blocks_info, limits, remainder_scan)?;
        let BlocksInfoParse {
            hash: blocks_info_hash,
            mut blocks,
            entries,
            observation: blocks_info_observation,
        } = parsed_blocks_info;
        let blocks_info_end = blocks_info_offset
            .checked_add(compressed_size)
            .ok_or_else(|| Error::invalid_data("UnityFS blocks info range overflowed"))?;

        if block_info_needs_padding(&common, flags) {
            align_relative(&mut reader, bundle_start, 16, bundle_end)?;
        }
        let data_offset = reader.position()?;
        let block_data_limit = if flags.blocks_info_at_end() {
            blocks_info_offset
        } else {
            bundle_end
        };

        let (compressed_offset, uncompressed_offset) =
            layout_storage_blocks(&mut blocks, data_offset, limits)?;
        if compressed_offset > block_data_limit {
            return Err(Error::invalid_data(format!(
                "UnityFS block data ends at {compressed_offset}, beyond its limit {block_data_limit}"
            )));
        }
        validate_bundle_entries(&entries, uncompressed_offset)?;

        let bundle_region = region.subregion(bundle_start, size)?;

        Ok(Self {
            header: UnityFsHeader {
                common,
                size,
                compressed_blocks_info_size,
                uncompressed_blocks_info_size,
                flags,
            },
            blocks_info_hash,
            blocks,
            entries,
            data_offset,
            bundle_end,
            entry_read_limit: limits.max_entry_read_size,
            blocks_info_observation,
            header_end,
            blocks_info_return_position,
            blocks_info_offset,
            blocks_info_end,
            block_data_limit,
            compressed_block_data_end: compressed_offset,
            decoder: BlockDecoder {
                region: bundle_region,
                max_lzma_memory_kib: limits.max_lzma_memory_kib,
                max_zstd_window_log: limits.max_zstd_window_log,
                oodle_decoder: OodleDecoderSlot(oodle_decoder),
                decryptor,
            },
        })
    }

    #[must_use]
    pub fn entry_by_path(&self, path: &str) -> Option<&BundleEntry> {
        self.entries.iter().find(|entry| entry.path == path)
    }

    /// Opens one entry as a random-access [`Region`] that decodes storage
    /// blocks on demand.
    ///
    /// [`Self::copy_entry`] and [`Self::read_entry`] walk an entry front to
    /// back, so reading one small object deep inside a large entry decodes
    /// (and, over a remote source, fetches) every block before it. A read
    /// from the returned region touches only the blocks it overlaps.
    /// Uncompressed blocks are read in place; compressed ones (LZ4/LZ4HC,
    /// LZMA, Zstd, injected Oodle, `UnityCN`-decrypted) are decoded whole and
    /// kept in a small least-recently-used cache of at most
    /// [`ENTRY_REGION_CACHE_BYTES`] and 64 blocks, always holding the latest
    /// block, so a single-block LZMA entry is decoded once rather than once
    /// per read.
    ///
    /// Nothing is materialized up front, so [`BundleParseLimits::max_entry_read_size`]
    /// does not apply; each decoded block stays bounded by
    /// `max_uncompressed_block_size`. Errors while reading the region surface
    /// as I/O errors whose kind keeps the family: `InvalidData` for corrupt
    /// blocks, `Unsupported` for a compression `copy_entry` refuses too
    /// (LZHAM, unknown codes).
    pub fn entry_region(&self, index: usize) -> Result<Region> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        let source = EntryBlockSource::new(&self.decoder, &self.blocks, entry)?;
        let length = source.length;
        Region::new(Arc::new(source), 0, length)
    }

    /// Streams one bundle entry to `output` without materializing the complete
    /// uncompressed bundle.
    pub fn copy_entry<W: Write>(&self, index: usize, output: &mut W) -> Result<u64> {
        self.copy_entry_with_cache(index, output, &mut BlockDecodeCache::new())
    }

    /// [`Self::copy_entry`] reusing the caller's decoded-block cache across
    /// calls.
    pub fn copy_entry_with_cache<W: Write>(
        &self,
        index: usize,
        output: &mut W,
        cache: &mut BlockDecodeCache,
    ) -> Result<u64> {
        self.copy_entry_range(index, u64::MAX, output, cache)
    }

    /// Copies at most the first `limit` bytes of one entry.
    ///
    /// The walk stops as soon as the prefix is covered, so a header probe of
    /// a many-block entry touches one block instead of all of them. Unlike
    /// the full copy, the caller is responsible for knowing that a short
    /// result is intentional; the returned count always equals
    /// `min(limit, entry.size)` or the copy failed.
    pub fn copy_entry_prefix<W: Write>(
        &self,
        index: usize,
        limit: u64,
        output: &mut W,
        cache: &mut BlockDecodeCache,
    ) -> Result<u64> {
        self.copy_entry_range(index, limit, output, cache)
    }

    fn copy_entry_range<W: Write>(
        &self,
        index: usize,
        limit: u64,
        output: &mut W,
        cache: &mut BlockDecodeCache,
    ) -> Result<u64> {
        self.walk_entry_blocks(index, limit, |block, block_index, overlap, length| {
            self.copy_block_overlap(block, block_index, overlap, length, output, cache)
        })
    }

    /// Calls `visit` with each storage block overlapping the first `limit`
    /// bytes of an entry, in order: the block, its index, where the overlap
    /// starts in uncompressed bundle space, and how long it is.
    fn walk_entry_blocks(
        &self,
        index: usize,
        limit: u64,
        mut visit: impl FnMut(&StorageBlock, usize, u64, u64) -> Result<()>,
    ) -> Result<u64> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        let wanted = entry.size.min(limit);
        let entry_end = entry
            .offset
            .checked_add(wanted)
            .ok_or_else(|| Error::invalid_data("UnityFS entry range overflowed"))?;
        let mut written = 0_u64;

        for (block_index, block) in self.blocks.iter().enumerate() {
            let block_end = block
                .uncompressed_offset
                .checked_add(u64::from(block.uncompressed_size))
                .ok_or_else(|| Error::invalid_data("UnityFS block range overflowed"))?;
            let overlap_start = max(entry.offset, block.uncompressed_offset);
            let overlap_end = min(entry_end, block_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let length = overlap_end - overlap_start;
            visit(block, block_index, overlap_start, length)?;
            written += length;
            if written >= wanted {
                break;
            }
        }

        if written != wanted {
            return Err(Error::invalid_data(format!(
                "UnityFS entry {:?} mapped {written} bytes but declares {} bytes",
                entry.path, entry.size
            )));
        }
        Ok(written)
    }

    /// Reads one entry for the opt-in coverage observer. The shared budget is
    /// charged before every block check and before each actual block read or
    /// decompression attempt. Failed decoder calls remain charged. `None`
    /// means a shared budget was exhausted; parser and I/O errors stay `Err`.
    pub(crate) fn read_entry_for_audit(
        &self,
        index: usize,
        cache: &mut BlockDecodeCache,
        budget: &mut AuditBlockBudget,
    ) -> Result<Option<Vec<u8>>> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        if entry.size > self.entry_read_limit {
            return Err(Error::invalid_data(format!(
                "UnityFS entry is {} bytes, exceeding the configured read limit {}",
                entry.size, self.entry_read_limit
            )));
        }
        let length = usize::try_from(entry.size)
            .map_err(|_| Error::invalid_data("UnityFS entry is too large for this platform"))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|error| {
            Error::invalid_data(format!("cannot allocate UnityFS entry: {error}"))
        })?;
        let Some(copied) = self.copy_entry_range_for_audit(index, &mut bytes, cache, budget)?
        else {
            return Ok(None);
        };
        if copied != entry.size {
            return Err(Error::invalid_data(format!(
                "UnityFS entry {:?} mapped {copied} bytes but declares {} bytes",
                entry.path, entry.size
            )));
        }
        Ok(Some(bytes))
    }

    fn copy_entry_range_for_audit<W: Write>(
        &self,
        index: usize,
        output: &mut W,
        cache: &mut BlockDecodeCache,
        budget: &mut AuditBlockBudget,
    ) -> Result<Option<u64>> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        if entry.size == 0 {
            return Ok(Some(0));
        }
        let entry_end = entry
            .offset
            .checked_add(entry.size)
            .ok_or_else(|| Error::invalid_data("UnityFS entry range overflowed"))?;
        let Some(first_block) = self.first_block_ending_after(entry.offset, budget)? else {
            return Ok(None);
        };
        let Some(end_block) = self.first_block_starting_at_or_after(entry_end, budget) else {
            return Ok(None);
        };
        let mut written = 0_u64;

        for block_index in first_block..end_block {
            if !budget.check_block() {
                return Ok(None);
            }
            let block = &self.blocks[block_index];
            let block_end = block
                .uncompressed_offset
                .checked_add(u64::from(block.uncompressed_size))
                .ok_or_else(|| Error::invalid_data("UnityFS block range overflowed"))?;
            let overlap_start = max(entry.offset, block.uncompressed_offset);
            let overlap_end = min(entry_end, block_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let length = overlap_end - overlap_start;
            match block.compression {
                CompressionType::None => {
                    if !budget.charge_uncompressed_copy(length) {
                        return Ok(None);
                    }
                    let source_offset = block
                        .compressed_offset
                        .checked_add(overlap_start - block.uncompressed_offset)
                        .ok_or_else(|| Error::invalid_data("UnityFS source offset overflowed"))?;
                    self.decoder
                        .region
                        .copy_range(source_offset, length, output)?;
                }
                CompressionType::Lz4
                | CompressionType::Lz4Hc
                | CompressionType::Lzma
                | CompressionType::Zstd
                | CompressionType::Oodle => {
                    let Some(decoded) =
                        self.decoded_block_for_audit(block, block_index, cache, budget)?
                    else {
                        return Ok(None);
                    };
                    let relative_start = usize::try_from(overlap_start - block.uncompressed_offset)
                        .map_err(|_| Error::invalid_data("UnityFS block overlap is too large"))?;
                    let overlap_length = usize::try_from(length)
                        .map_err(|_| Error::invalid_data("UnityFS block overlap is too large"))?;
                    let relative_end = relative_start
                        .checked_add(overlap_length)
                        .ok_or_else(|| Error::invalid_data("UnityFS overlap range overflowed"))?;
                    output.write_all(decoded.get(relative_start..relative_end).ok_or_else(
                        || Error::invalid_data("UnityFS overlap exceeds decoded block"),
                    )?)?;
                }
                compression => {
                    return Err(Error::unsupported(format!(
                        "UnityFS {compression:?} data block decompression"
                    )));
                }
            }
            written = written
                .checked_add(length)
                .ok_or_else(|| Error::invalid_data("UnityFS entry byte count overflowed"))?;
        }
        Ok(Some(written))
    }

    fn first_block_ending_after(
        &self,
        offset: u64,
        budget: &mut AuditBlockBudget,
    ) -> Result<Option<usize>> {
        first_block_ending_after(&self.blocks, offset, budget)
    }

    fn first_block_starting_at_or_after(
        &self,
        offset: u64,
        budget: &mut AuditBlockBudget,
    ) -> Option<usize> {
        first_block_starting_at_or_after(&self.blocks, offset, budget)
    }

    fn decoded_block_for_audit<'cache>(
        &self,
        block: &StorageBlock,
        block_index: usize,
        cache: &'cache mut BlockDecodeCache,
        budget: &mut AuditBlockBudget,
    ) -> Result<Option<&'cache [u8]>> {
        if cache.slot.as_ref().map(|(cached, _)| *cached) != Some(block_index) {
            let Some(decoded) = decode_under_audit_budget(
                budget,
                u64::from(block.compressed_size),
                u64::from(block.uncompressed_size),
                || self.decoder.decode(block, block_index),
            )?
            else {
                return Ok(None);
            };
            cache.slot = Some((block_index, decoded));
        }
        let Some((cached_index, decoded)) = cache.slot.as_ref() else {
            return Err(Error::invalid_data("UnityFS observer block cache is empty"));
        };
        if *cached_index != block_index {
            return Err(Error::invalid_data(
                "UnityFS observer block cache changed unexpectedly",
            ));
        }
        Ok(Some(decoded))
    }

    /// Writes the `length` bytes of `block` starting at `overlap_start`.
    fn copy_block_overlap<W: Write>(
        &self,
        block: &StorageBlock,
        block_index: usize,
        overlap_start: u64,
        length: u64,
        output: &mut W,
        cache: &mut BlockDecodeCache,
    ) -> Result<()> {
        match block.compression {
            CompressionType::None => {
                let source_offset = block
                    .compressed_offset
                    .checked_add(overlap_start - block.uncompressed_offset)
                    .ok_or_else(|| Error::invalid_data("UnityFS source offset overflowed"))?;
                self.decoder
                    .region
                    .copy_range(source_offset, length, output)?;
            }
            CompressionType::Lz4
            | CompressionType::Lz4Hc
            | CompressionType::Lzma
            | CompressionType::Zstd
            | CompressionType::Oodle => {
                let decoded = self.decoded_block(block, block_index, cache)?;
                let relative_start = usize::try_from(overlap_start - block.uncompressed_offset)
                    .map_err(|_| Error::invalid_data("UnityFS block overlap is too large"))?;
                let overlap_length = usize::try_from(length)
                    .map_err(|_| Error::invalid_data("UnityFS block overlap is too large"))?;
                let relative_end = relative_start
                    .checked_add(overlap_length)
                    .ok_or_else(|| Error::invalid_data("UnityFS overlap range overflowed"))?;
                output.write_all(decoded.get(relative_start..relative_end).ok_or_else(
                    || Error::invalid_data("UnityFS overlap exceeds decoded block"),
                )?)?;
            }
            compression => {
                return Err(Error::unsupported(format!(
                    "UnityFS {compression:?} data block decompression"
                )));
            }
        }
        Ok(())
    }

    /// Reads a whole entry into `bytes`, which must be empty and already hold
    /// the entry's capacity.
    ///
    /// An LZ4 block lying wholly inside the entry is decoded in place at the
    /// end of `bytes`. Going through the block cache instead decoded it into
    /// a buffer of its own and then copied that across, and no other entry
    /// can ask for a block this one covers completely. A block the entry only
    /// partly covers still goes through the cache, where its neighbour finds
    /// it.
    fn fill_entry(
        &self,
        index: usize,
        bytes: &mut Vec<u8>,
        cache: &mut BlockDecodeCache,
    ) -> Result<u64> {
        self.walk_entry_blocks(index, u64::MAX, |block, block_index, overlap, length| {
            let whole = overlap == block.uncompressed_offset
                && length == u64::from(block.uncompressed_size);
            let cached = cache.slot.as_ref().map(|(cached, _)| *cached) == Some(block_index);
            if whole
                && !cached
                && matches!(
                    block.compression,
                    CompressionType::Lz4 | CompressionType::Lz4Hc
                )
            {
                let start = bytes.len();
                let end = usize::try_from(length)
                    .ok()
                    .and_then(|length| start.checked_add(length))
                    .filter(|end| *end <= bytes.capacity())
                    .ok_or_else(|| {
                        Error::invalid_data("UnityFS entry blocks exceed its declared size")
                    })?;
                bytes.resize(end, 0);
                return self
                    .decoder
                    .decode_lz4_into(block, block_index, &mut bytes[start..]);
            }
            self.copy_block_overlap(block, block_index, overlap, length, bytes, cache)
        })
    }

    /// Decodes one compressed storage block, reusing the cache slot when the
    /// caller's walk asks for the same block again.
    fn decoded_block<'cache>(
        &self,
        block: &StorageBlock,
        block_index: usize,
        cache: &'cache mut BlockDecodeCache,
    ) -> Result<&'cache [u8]> {
        if cache.slot.as_ref().map(|(cached, _)| *cached) != Some(block_index) {
            let decoded = self.decoder.decode(block, block_index)?;
            cache.slot = Some((block_index, decoded));
        }
        Ok(&cache.slot.as_ref().expect("slot was just filled").1)
    }

    pub fn read_entry(&self, index: usize) -> Result<Vec<u8>> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        if entry.size > self.entry_read_limit {
            return Err(Error::invalid_data(format!(
                "UnityFS entry is {} bytes, exceeding the configured read limit {}",
                entry.size, self.entry_read_limit
            )));
        }
        let length = usize::try_from(entry.size)
            .map_err(|_| Error::invalid_data("UnityFS entry is too large for this platform"))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|error| {
            Error::invalid_data(format!("cannot allocate UnityFS entry: {error}"))
        })?;
        self.fill_entry(index, &mut bytes, &mut BlockDecodeCache::new())?;
        Ok(bytes)
    }

    /// [`Self::read_entry`] reusing the caller's decoded-block cache.
    pub fn read_entry_with_cache(
        &self,
        index: usize,
        cache: &mut BlockDecodeCache,
    ) -> Result<Vec<u8>> {
        let entry = self.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        if entry.size > self.entry_read_limit {
            return Err(Error::invalid_data(format!(
                "UnityFS entry is {} bytes, exceeding the configured read limit {}",
                entry.size, self.entry_read_limit
            )));
        }
        let length = usize::try_from(entry.size)
            .map_err(|_| Error::invalid_data("UnityFS entry is too large for this platform"))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(length).map_err(|error| {
            Error::invalid_data(format!("cannot allocate UnityFS entry: {error}"))
        })?;
        self.fill_entry(index, &mut bytes, cache)?;
        Ok(bytes)
    }
}

fn first_block_ending_after(
    blocks: &[StorageBlock],
    offset: u64,
    budget: &mut AuditBlockBudget,
) -> Result<Option<usize>> {
    let mut low = 0;
    let mut high = blocks.len();
    while low < high {
        if !budget.check_block() {
            return Ok(None);
        }
        let middle = low + (high - low) / 2;
        let block = &blocks[middle];
        let end = block
            .uncompressed_offset
            .checked_add(u64::from(block.uncompressed_size))
            .ok_or_else(|| Error::invalid_data("UnityFS block range overflowed"))?;
        if end <= offset {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Ok(Some(low))
}

fn first_block_starting_at_or_after(
    blocks: &[StorageBlock],
    offset: u64,
    budget: &mut AuditBlockBudget,
) -> Option<usize> {
    let mut low = 0;
    let mut high = blocks.len();
    while low < high {
        if !budget.check_block() {
            return None;
        }
        let middle = low + (high - low) / 2;
        if blocks[middle].uncompressed_offset < offset {
            low = middle + 1;
        } else {
            high = middle;
        }
    }
    Some(low)
}

fn decode_under_audit_budget<T>(
    budget: &mut AuditBlockBudget,
    compressed_bytes: u64,
    uncompressed_bytes: u64,
    decode: impl FnOnce() -> Result<T>,
) -> Result<Option<T>> {
    if !budget.charge_block_attempt(compressed_bytes, uncompressed_bytes) {
        return Ok(None);
    }
    decode().map(Some)
}

fn validate_unity_fs_signature(common: &BundleHeader) -> Result<bool> {
    let is_unity_fs = common.signature == "UnityFS" && matches!(common.version, 6..=8);
    let is_legacy_v6 =
        matches!(common.signature.as_str(), "UnityWeb" | "UnityRaw") && common.version == 6;
    if !is_unity_fs && !is_legacy_v6 {
        return Err(Error::unsupported(format!(
            "bundle signature {:?} format version {}; expected UnityFS v6/v7/v8 or UnityWeb/UnityRaw v6",
            common.signature, common.version
        )));
    }
    Ok(is_legacy_v6)
}

fn validate_blocks_info_sizes(
    compressed: u64,
    uncompressed: u64,
    limits: BundleParseLimits,
) -> Result<()> {
    if compressed > limits.max_blocks_info_size || uncompressed > limits.max_blocks_info_size {
        return Err(Error::invalid_data(format!(
            "UnityFS blocks info exceeds the configured {} byte limit",
            limits.max_blocks_info_size
        )));
    }
    Ok(())
}

fn layout_storage_blocks(
    blocks: &mut [StorageBlock],
    data_offset: u64,
    limits: BundleParseLimits,
) -> Result<(u64, u64)> {
    let mut compressed_offset = data_offset;
    let mut uncompressed_offset = 0_u64;
    for block in blocks {
        if u64::from(block.compressed_size) > limits.max_compressed_block_size {
            return Err(Error::invalid_data(format!(
                "UnityFS compressed block size {} exceeds configured limit {}",
                block.compressed_size, limits.max_compressed_block_size
            )));
        }
        if u64::from(block.uncompressed_size) > limits.max_uncompressed_block_size {
            return Err(Error::invalid_data(format!(
                "UnityFS uncompressed block size {} exceeds configured limit {}",
                block.uncompressed_size, limits.max_uncompressed_block_size
            )));
        }
        block.compressed_offset = compressed_offset;
        block.uncompressed_offset = uncompressed_offset;
        compressed_offset = compressed_offset
            .checked_add(u64::from(block.compressed_size))
            .ok_or_else(|| Error::invalid_data("UnityFS compressed block range overflowed"))?;
        uncompressed_offset = uncompressed_offset
            .checked_add(u64::from(block.uncompressed_size))
            .ok_or_else(|| Error::invalid_data("UnityFS uncompressed size overflowed"))?;
        if block.compression == CompressionType::None
            && block.compressed_size != block.uncompressed_size
        {
            return Err(Error::invalid_data(
                "uncompressed UnityFS block has different compressed and uncompressed sizes",
            ));
        }
    }
    Ok((compressed_offset, uncompressed_offset))
}

fn validate_bundle_entries(entries: &[BundleEntry], uncompressed_length: u64) -> Result<()> {
    for entry in entries {
        let entry_end = entry
            .offset
            .checked_add(entry.size)
            .ok_or_else(|| Error::invalid_data("UnityFS entry range overflowed"))?;
        if entry_end > uncompressed_length {
            return Err(Error::invalid_data(format!(
                "UnityFS entry {:?} ends at {entry_end}, beyond uncompressed data length {uncompressed_length}",
                entry.path
            )));
        }
    }
    Ok(())
}

/// One-slot cache of the most recently decoded storage block, shared across
/// the entry reads of a single bundle walk.
///
/// Real LZMA bundles hold every entry in one block, so without sharing, each
/// entry read decodes the whole stream again — a two-entry bundle paid the
/// full LZMA decode twice. The cache never holds more than one decoded
/// block, which the per-entry read path already materialized transiently, so
/// peak memory is unchanged; only the decode count drops. A fresh cache
/// holds nothing.
#[derive(Debug, Default)]
pub struct BlockDecodeCache {
    slot: Option<(usize, Vec<u8>)>,
}

impl BlockDecodeCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

/// Decoded-block budget of one [`UnityFsBundle::entry_region`]. The most
/// recently decoded block is always kept, even when it alone is larger.
pub const ENTRY_REGION_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Most decoded blocks one entry region keeps, whatever their size, so a
/// bundle of many tiny blocks cannot make every cache lookup a long scan.
const ENTRY_REGION_CACHE_BLOCKS: usize = 64;

/// The [`Source`] behind [`UnityFsBundle::entry_region`]: the storage blocks
/// covering one entry, decoded only when a read overlaps them.
struct EntryBlockSource {
    decoder: BlockDecoder,
    /// Logical (uncompressed-stream) offset of the entry.
    entry_offset: u64,
    length: u64,
    /// Index in the bundle of `blocks[0]`; `UnityCN` keys decryption on it.
    first_block: usize,
    /// The contiguous run of blocks covering the entry.
    blocks: Vec<StorageBlock>,
    cache: Mutex<DecodedBlocks>,
}

/// Least-recently-used decoded blocks, most recent last.
#[derive(Default)]
struct DecodedBlocks {
    blocks: VecDeque<(usize, Arc<Vec<u8>>)>,
    bytes: usize,
}

impl EntryBlockSource {
    fn new(decoder: &BlockDecoder, blocks: &[StorageBlock], entry: &BundleEntry) -> Result<Self> {
        let entry_end = entry
            .offset
            .checked_add(entry.size)
            .ok_or_else(|| Error::invalid_data("UnityFS entry range overflowed"))?;
        // The last block starting at or before the entry: zero-sized blocks
        // sharing that offset are skipped.
        let first_block = blocks
            .partition_point(|block| block.uncompressed_offset <= entry.offset)
            .saturating_sub(1);
        let mut covered = blocks
            .get(first_block)
            .map_or(0, |block| block.uncompressed_offset);
        let mut run = Vec::new();
        if entry.size > 0 {
            if covered > entry.offset {
                return Err(Error::invalid_data(format!(
                    "UnityFS entry {:?} starts before the first data block",
                    entry.path
                )));
            }
            for block in &blocks[first_block..] {
                if covered >= entry_end {
                    break;
                }
                if block.uncompressed_offset != covered {
                    return Err(Error::invalid_data(format!(
                        "UnityFS blocks covering entry {:?} are not contiguous",
                        entry.path
                    )));
                }
                covered = covered
                    .checked_add(u64::from(block.uncompressed_size))
                    .ok_or_else(|| Error::invalid_data("UnityFS block range overflowed"))?;
                run.try_reserve(1).map_err(|error| {
                    Error::invalid_data(format!("cannot allocate UnityFS block table: {error}"))
                })?;
                run.push(block.clone());
            }
            if covered < entry_end {
                return Err(Error::invalid_data(format!(
                    "UnityFS entry {:?} ends at {entry_end}, beyond its data blocks at {covered}",
                    entry.path
                )));
            }
        }
        Ok(Self {
            decoder: decoder.clone(),
            entry_offset: entry.offset,
            length: entry.size,
            first_block,
            blocks: run,
            cache: Mutex::new(DecodedBlocks::default()),
        })
    }

    /// The decoded bytes of `blocks[index]`, from the cache when present.
    fn decoded(&self, index: usize) -> io::Result<Arc<Vec<u8>>> {
        {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(position) = cache.blocks.iter().position(|(cached, _)| *cached == index) {
                let hit = cache.blocks.remove(position).expect("position is in range");
                let data = Arc::clone(&hit.1);
                cache.blocks.push_back(hit);
                return Ok(data);
            }
        }
        // Decode outside the lock: concurrent readers of different blocks do
        // not wait on each other. Two readers of the same block may both
        // decode it; the cache keeps one copy.
        let block_index = self
            .first_block
            .checked_add(index)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "block index overflowed"))?;
        let data = Arc::new(
            self.decoder
                .decode(&self.blocks[index], block_index)
                .map_err(into_io_error)?,
        );
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        if !cache.blocks.iter().any(|(cached, _)| *cached == index) {
            cache.bytes = cache.bytes.saturating_add(data.len());
            cache.blocks.push_back((index, Arc::clone(&data)));
            while (cache.bytes > ENTRY_REGION_CACHE_BYTES
                || cache.blocks.len() > ENTRY_REGION_CACHE_BLOCKS)
                && cache.blocks.len() > 1
            {
                if let Some((_, evicted)) = cache.blocks.pop_front() {
                    cache.bytes = cache.bytes.saturating_sub(evicted.len());
                }
            }
        }
        Ok(data)
    }
}

/// Keeps the error family visible through the `io::Error` a [`Source`]
/// returns.
fn into_io_error(error: Error) -> io::Error {
    match error {
        Error::Io(error) => error,
        Error::InvalidData(message) => io::Error::new(io::ErrorKind::InvalidData, message),
        Error::Unsupported(message) => io::Error::new(io::ErrorKind::Unsupported, message),
    }
}

impl Source for EntryBlockSource {
    fn len(&self) -> u64 {
        self.length
    }

    /// A read is a copy out of a decoded block, and a window reaching past
    /// the block a caller asked about would decode the next one for nothing.
    fn read_ahead_bytes(&self) -> usize {
        0
    }

    fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> io::Result<()> {
        let output_length =
            check_source_read(offset, output.len(), self.length, "entry read", "entry")?;
        let invalid =
            |message: &str| io::Error::new(io::ErrorKind::InvalidData, message.to_owned());
        let mut logical = self
            .entry_offset
            .checked_add(offset)
            .ok_or_else(|| invalid("entry read offset overflowed"))?;
        let mut written = 0_usize;
        while written < output.len() {
            let index = self
                .blocks
                .partition_point(|block| block.uncompressed_offset <= logical)
                .checked_sub(1)
                .ok_or_else(|| invalid("entry read does not map to a data block"))?;
            let block = &self.blocks[index];
            let within = logical - block.uncompressed_offset;
            let available = u64::from(block.uncompressed_size)
                .checked_sub(within)
                .filter(|available| *available > 0)
                .ok_or_else(|| invalid("entry read does not map to a data block"))?;
            let remaining = output_length
                - u64::try_from(written).map_err(|_| invalid("entry read is too large"))?;
            let take = usize::try_from(available.min(remaining))
                .map_err(|_| invalid("entry read chunk is too large"))?;
            let target = &mut output[written..written + take];
            if block.compression == CompressionType::None {
                let source_offset = block
                    .compressed_offset
                    .checked_add(within)
                    .ok_or_else(|| invalid("UnityFS source offset overflowed"))?;
                self.decoder
                    .region
                    .read_exact_at(source_offset, target)
                    .map_err(into_io_error)?;
            } else {
                let data = self.decoded(index)?;
                let start =
                    usize::try_from(within).map_err(|_| invalid("block offset is too large"))?;
                let stop = start
                    .checked_add(take)
                    .ok_or_else(|| invalid("entry read range overflowed"))?;
                target.copy_from_slice(
                    data.get(start..stop)
                        .ok_or_else(|| invalid("entry read exceeds the decoded block"))?,
                );
            }
            written += take;
            logical = logical
                .checked_add(u64::try_from(take).map_err(|_| invalid("chunk is too large"))?)
                .ok_or_else(|| invalid("entry read offset overflowed"))?;
        }
        Ok(())
    }
}

fn uses_legacy_flag_vocabulary(common: &BundleHeader) -> bool {
    if common.unity_revision.is_stripped() {
        return false;
    }
    let revision = &common.unity_revision;
    revision.components().0 < 2020
        || revision.is_in_range((2020, 0, 0), (2020, 3, 34))
        || revision.is_in_range((2021, 0, 0), (2021, 3, 2))
        || revision.is_in_range((2022, 0, 0), (2022, 1, 1))
}

/// Reports whether the block data is preceded by 16-byte alignment padding.
///
/// Only meaningful under the newer flag vocabulary; where 0x200 marks `UnityCN`
/// encryption it says nothing about padding.
fn block_info_needs_padding(common: &BundleHeader, flags: ArchiveFlags) -> bool {
    !uses_legacy_flag_vocabulary(common) && flags.block_info_needs_padding()
}

fn has_unity_cn_flag(common: &BundleHeader, flags: ArchiveFlags) -> bool {
    if common.unity_revision.is_stripped() {
        return false;
    }
    // The managed reader spells these as IsInRange(major, upper), which is
    // `major >= lower && version < upper`: the upper bound is exclusive. Using
    // an inclusive bound here misread the three boundary releases themselves,
    // where 0x200 is an ordinary BlockInfoNeedPaddingAtStart rather than the
    // UnityCN V1 marker, so a perfectly good bundle could be probed as
    // encrypted. is_in_range already implements the half-open comparison.
    let uses_v1_flag = uses_legacy_flag_vocabulary(common);
    let mask = if uses_v1_flag {
        UNITY_CN_V1_FLAG
    } else {
        UNITY_CN_V2_V3_FLAGS
    };
    flags.0 & mask != 0
}

fn align_blocks_info<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    bundle_start: u64,
    common: &BundleHeader,
    flags: ArchiveFlags,
    bundle_end: u64,
) -> Result<()> {
    if common.version >= 7 {
        return align_relative(reader, bundle_start, 16, bundle_end);
    }
    if common.unity_revision.components() < (2019, 4, 0)
        || flags.0 == BLOCKS_AND_DIRECTORY_INFO_COMBINED
    {
        return Ok(());
    }

    let position = reader.position()?;
    let padding = relative_padding(position, bundle_start, 16)?;
    if padding == 0 {
        return Ok(());
    }
    let target = position
        .checked_add(padding)
        .ok_or_else(|| Error::invalid_data("UnityFS optional alignment overflowed"))?;
    if target > bundle_end {
        return Err(Error::invalid_data(
            "UnityFS optional header alignment exceeds bundle size",
        ));
    }
    let bytes = reader.read_bytes(usize::try_from(padding).expect("padding is less than 16"))?;
    if bytes.iter().any(|byte| *byte != 0) {
        reader.set_position(position)?;
    }
    Ok(())
}

fn align_relative<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    origin: u64,
    alignment: u64,
    limit: u64,
) -> Result<()> {
    let position = reader.position()?;
    let padding = relative_padding(position, origin, alignment)?;
    let target = position
        .checked_add(padding)
        .ok_or_else(|| Error::invalid_data("UnityFS aligned position overflowed"))?;
    if target > limit {
        return Err(Error::invalid_data(
            "UnityFS alignment exceeds the bundle boundary",
        ));
    }
    reader.set_position(target)
}

fn relative_padding(position: u64, origin: u64, alignment: u64) -> Result<u64> {
    let relative = position
        .checked_sub(origin)
        .ok_or_else(|| Error::invalid_data("reader position precedes UnityFS origin"))?;
    let remainder = relative % alignment;
    Ok(if remainder == 0 {
        0
    } else {
        alignment - remainder
    })
}

fn decompress_blocks_info(
    compression: CompressionType,
    bytes: Vec<u8>,
    expected_size: u64,
    limits: BundleParseLimits,
    oodle_decoder: Option<&dyn OodleDecoder>,
) -> Result<Vec<u8>> {
    match compression {
        CompressionType::None => {
            if u64::try_from(bytes.len()).ok() != Some(expected_size) {
                return Err(Error::invalid_data(format!(
                    "uncompressed UnityFS blocks info has {} bytes; expected {expected_size}",
                    bytes.len()
                )));
            }
            Ok(bytes)
        }
        CompressionType::Lz4 | CompressionType::Lz4Hc => {
            decompress_lz4(&bytes, expected_size, "UnityFS blocks info")
        }
        CompressionType::Lzma | CompressionType::Zstd | CompressionType::Oodle => {
            decompress_unity_block(
                compression,
                &bytes,
                expected_size,
                limits,
                "UnityFS blocks info",
                oodle_decoder,
            )
        }
        compression => Err(Error::unsupported(format!(
            "UnityFS {compression:?} blocks-info decompression"
        ))),
    }
}

fn decompress_unity_block(
    compression: CompressionType,
    input: &[u8],
    expected_size: u64,
    limits: BundleParseLimits,
    context: &str,
    oodle_decoder: Option<&dyn OodleDecoder>,
) -> Result<Vec<u8>> {
    match compression {
        CompressionType::Lzma => {
            decompress_lzma(input, expected_size, limits.max_lzma_memory_kib, context)
        }
        CompressionType::Zstd => {
            decompress_zstd(input, expected_size, limits.max_zstd_window_log, context)
        }
        CompressionType::Oodle => decompress_oodle(input, expected_size, oodle_decoder, context),
        _ => Err(Error::invalid_data(format!(
            "{context} received non-stream compression {compression:?}"
        ))),
    }
}

fn decompress_oodle(
    input: &[u8],
    expected_size: u64,
    decoder: Option<&dyn OodleDecoder>,
    context: &str,
) -> Result<Vec<u8>> {
    let decoder = decoder.ok_or_else(|| {
        Error::unsupported(format!(
            "{context} Oodle decompression requires a configured decoder"
        ))
    })?;
    let output_length = usize::try_from(expected_size)
        .map_err(|_| Error::invalid_data(format!("{context} is too large for this platform")))?;
    let mut output = allocate_zeroed(output_length, context)?;
    let written = decoder.decompress(input, &mut output)?;
    if written != output_length {
        return Err(Error::invalid_data(format!(
            "{context} Oodle decoder wrote {written} bytes; expected {output_length}"
        )));
    }
    Ok(output)
}

fn decompress_lzma(
    input: &[u8],
    expected_size: u64,
    maximum_memory_kib: u32,
    context: &str,
) -> Result<Vec<u8>> {
    let header = input.get(..5).ok_or_else(|| {
        Error::invalid_data(format!(
            "{context} LZMA data is shorter than its 5-byte header"
        ))
    })?;
    let properties = header[0];
    let dictionary_size = u32::from_le_bytes(
        header[1..5]
            .try_into()
            .expect("the LZMA header slice is exactly four bytes"),
    );
    let required_memory = lzma_rust2::lzma_get_memory_usage_by_props(dictionary_size, properties)
        .map_err(|error| {
        Error::invalid_data(format!("invalid {context} LZMA properties: {error}"))
    })?;
    if required_memory > maximum_memory_kib {
        return Err(Error::invalid_data(format!(
            "{context} LZMA decoder needs {required_memory} KiB, exceeding limit {maximum_memory_kib} KiB"
        )));
    }

    let output_length = usize::try_from(expected_size)
        .map_err(|_| Error::invalid_data(format!("{context} is too large for this platform")))?;
    let mut output = allocate_zeroed(output_length, context)?;
    let mut decoder = lzma_rust2::LzmaReader::new_with_props(
        std::io::Cursor::new(&input[5..]),
        expected_size,
        properties,
        dictionary_size,
        None,
    )
    .map_err(|error| Error::invalid_data(format!("invalid {context} LZMA stream: {error}")))?;
    decoder.read_exact(&mut output).map_err(|error| {
        Error::invalid_data(format!("truncated {context} LZMA stream: {error}"))
    })?;
    let mut trailing_output = [0_u8; 1];
    if decoder
        .read(&mut trailing_output)
        .map_err(|error| Error::invalid_data(format!("invalid {context} LZMA ending: {error}")))?
        != 0
    {
        return Err(Error::invalid_data(format!(
            "{context} LZMA decoder produced more than {expected_size} bytes"
        )));
    }
    Ok(output)
}

fn decompress_zstd(
    input: &[u8],
    expected_size: u64,
    maximum_window_log: u32,
    context: &str,
) -> Result<Vec<u8>> {
    let output_length = usize::try_from(expected_size)
        .map_err(|_| Error::invalid_data(format!("{context} is too large for this platform")))?;
    let mut output = allocate_zeroed(output_length, context)?;
    let mut decoder = zstd::bulk::Decompressor::new().map_err(|error| {
        Error::invalid_data(format!("cannot initialize {context} Zstd decoder: {error}"))
    })?;
    decoder
        .window_log_max(maximum_window_log)
        .map_err(|error| {
            Error::invalid_data(format!("cannot limit {context} Zstd window: {error}"))
        })?;
    let written = decoder
        .decompress_to_buffer(input, &mut output[..])
        .map_err(|error| Error::invalid_data(format!("invalid {context} Zstd data: {error}")))?;
    if written != output_length {
        return Err(Error::invalid_data(format!(
            "{context} Zstd decoder wrote {written} bytes; expected {output_length}"
        )));
    }
    Ok(output)
}

fn allocate_zeroed(length: usize, context: &str) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    output.try_reserve_exact(length).map_err(|error| {
        Error::invalid_data(format!("cannot allocate {context} output: {error}"))
    })?;
    output.resize(length, 0);
    Ok(output)
}

fn decompress_lz4(input: &[u8], expected_size: u64, context: &str) -> Result<Vec<u8>> {
    let output_length = usize::try_from(expected_size)
        .map_err(|_| Error::invalid_data(format!("{context} is too large for this platform")))?;
    let mut output = Vec::new();
    output.try_reserve_exact(output_length).map_err(|error| {
        Error::invalid_data(format!("cannot allocate {context} output: {error}"))
    })?;
    // Keep the destination initialized and zeroed even though the selected
    // lz4_flex release contains the offset-validation fix from RUSTSEC-2026-0041.
    output.resize(output_length, 0);
    decompress_lz4_into(input, &mut output, context)?;
    Ok(output)
}

/// Decodes LZ4 block data into `output`, which the data must fill exactly.
fn decompress_lz4_into(input: &[u8], output: &mut [u8], context: &str) -> Result<()> {
    let written = lz4_flex::block::decompress_into(input, output)
        .map_err(|error| Error::invalid_data(format!("invalid {context} LZ4 data: {error}")))?;
    if written != output.len() {
        return Err(Error::invalid_data(format!(
            "{context} LZ4 decoder wrote {written} bytes; expected {}",
            output.len()
        )));
    }
    Ok(())
}

struct BlocksInfoParse {
    hash: [u8; 16],
    blocks: Vec<StorageBlock>,
    entries: Vec<BundleEntry>,
    observation: BlocksInfoObservation,
}

#[cfg(test)]
fn parse_blocks_info(
    bytes: &[u8],
    limits: BundleParseLimits,
) -> Result<([u8; 16], Vec<StorageBlock>, Vec<BundleEntry>)> {
    let parsed = parse_blocks_info_observed(bytes, limits, RemainderScan::Skip)?;
    Ok((parsed.hash, parsed.blocks, parsed.entries))
}

/// Whether a blocks-info parse checks its uninterpreted suffix for zeros.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemainderScan {
    Skip,
    Scan,
}

fn parse_blocks_info_observed(
    bytes: &[u8],
    limits: BundleParseLimits,
    remainder_scan: RemainderScan,
) -> Result<BlocksInfoParse> {
    let mut reader = EndianReader::new(Cursor::new(bytes), Endian::Big);
    let hash_bytes = reader.read_bytes(16)?;
    let blocks_info_hash = hash_bytes
        .as_slice()
        .try_into()
        .map_err(|_| Error::invalid_data("failed to read UnityFS blocks-info hash"))?;

    let blocks_count = checked_count(reader.read_i32()?, "UnityFS block", limits.max_blocks)?;
    let maximum_blocks_in_input = usize::try_from(reader.remaining()? / 10).unwrap_or(usize::MAX);
    if blocks_count > maximum_blocks_in_input {
        return Err(Error::invalid_data(format!(
            "UnityFS block count {blocks_count} exceeds metadata capacity {maximum_blocks_in_input}"
        )));
    }
    let mut blocks = Vec::new();
    blocks
        .try_reserve_exact(blocks_count)
        .map_err(|error| Error::invalid_data(format!("cannot allocate block table: {error}")))?;
    for _ in 0..blocks_count {
        let uncompressed_size = reader.read_u32()?;
        let compressed_size = reader.read_u32()?;
        let flags = reader.read_u16()?;
        let code = u8::try_from(flags & STORAGE_BLOCK_COMPRESSION_MASK)
            .expect("storage compression mask fits in u8");
        blocks.push(StorageBlock {
            uncompressed_size,
            compressed_size,
            flags,
            compression: CompressionType::from_code(code),
            compressed_offset: 0,
            uncompressed_offset: 0,
        });
    }

    let entries_count = checked_count(reader.read_i32()?, "UnityFS entry", limits.max_entries)?;
    let maximum_entries_in_input = usize::try_from(reader.remaining()? / 21).unwrap_or(usize::MAX);
    if entries_count > maximum_entries_in_input {
        return Err(Error::invalid_data(format!(
            "UnityFS entry count {entries_count} exceeds metadata capacity {maximum_entries_in_input}"
        )));
    }
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(entries_count)
        .map_err(|error| Error::invalid_data(format!("cannot allocate entry table: {error}")))?;
    for _ in 0..entries_count {
        let offset = non_negative_i64(reader.read_i64()?, "UnityFS entry offset")?;
        let size = non_negative_i64(reader.read_i64()?, "UnityFS entry size")?;
        let flags = reader.read_u32()?;
        let path = reader.read_c_string_required(limits.max_path_length, "UnityFS path")?;
        let file_name = copy_portable_file_name(&path, "UnityFS file name")?;
        entries.push(BundleEntry {
            offset,
            size,
            flags,
            path,
            file_name,
        });
    }

    let known_bytes_consumed = reader.position()?;
    let declared_bytes = reader.len()?;
    let remaining_bytes = declared_bytes
        .checked_sub(known_bytes_consumed)
        .ok_or_else(|| Error::invalid_data("UnityFS blocks-info cursor exceeds its input"))?;
    let remainder_is_all_zero = match remainder_scan {
        // Ordinary opens never read the suffix; the field is crate-internal
        // there and only the audit, which scans, reports it.
        RemainderScan::Skip => false,
        RemainderScan::Scan => {
            let consumed_length = usize::try_from(known_bytes_consumed)
                .map_err(|_| Error::invalid_data("UnityFS blocks-info cursor is too large"))?;
            bytes
                .get(consumed_length..)
                .is_some_and(|tail| tail.iter().all(|byte| *byte == 0))
        }
    };

    Ok(BlocksInfoParse {
        hash: blocks_info_hash,
        blocks,
        entries,
        observation: BlocksInfoObservation {
            declared_bytes,
            known_bytes_consumed,
            remaining_bytes,
            remainder_is_all_zero,
        },
    })
}

fn checked_count(value: i32, field: &str, maximum: usize) -> Result<usize> {
    let count = checked_length(value, field)?;
    if count > maximum {
        return Err(Error::invalid_data(format!(
            "{field} count {count} exceeds configured limit {maximum}"
        )));
    }
    Ok(count)
}

fn non_negative_i64(value: i64, field: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::invalid_data(format!("{field} cannot be negative")))
}

fn copy_portable_file_name(path: &str, field: &str) -> Result<String> {
    let file_name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut copied = String::new();
    copied
        .try_reserve_exact(file_name.len())
        .map_err(|error| Error::invalid_data(format!("cannot allocate {field}: {error}")))?;
    copied.push_str(file_name);
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use lz4_flex::block::compress;

    use crate::Error;
    use crate::endian::{Endian, EndianReader};
    use crate::source::{Region, Source};

    use super::{
        ArchiveFlags, AuditBlockBudget, BLOCK_INFO_NEEDS_PADDING_AT_START,
        BLOCKS_AND_DIRECTORY_INFO_COMBINED, BLOCKS_INFO_AT_END, BundleHeader, BundleOpenOptions,
        BundleParseLimits, CompressionType, OodleDecoder, StorageBlock, UNITY_CN_HEADER_BYTES,
        UNITY_CN_V1_FLAG, UNITY_CN_V2_V3_FLAGS, UnityFsBundle, decode_under_audit_budget,
        first_block_ending_after, first_block_starting_at_or_after, has_unity_cn_flag,
        parse_blocks_info,
    };

    const PAYLOAD: &[u8] = b"native-rust-payload";
    const OODLE_INFO_INPUT: &[u8] = b"fake-oodle-blocks-info";
    const OODLE_DATA_INPUT: &[u8] = b"fake-oodle-data";

    struct FakeOodleResponse {
        output: Vec<u8>,
        reported_size: usize,
    }

    #[derive(Default)]
    struct FakeOodleState {
        responses: VecDeque<FakeOodleResponse>,
        calls: Vec<(Vec<u8>, usize)>,
    }

    #[derive(Default)]
    struct FakeOodleDecoder {
        state: Mutex<FakeOodleState>,
    }

    impl FakeOodleDecoder {
        fn new(responses: Vec<FakeOodleResponse>) -> Self {
            Self {
                state: Mutex::new(FakeOodleState {
                    responses: responses.into(),
                    calls: Vec::new(),
                }),
            }
        }

        fn calls(&self) -> Vec<(Vec<u8>, usize)> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    impl OodleDecoder for FakeOodleDecoder {
        fn decompress(&self, input: &[u8], output: &mut [u8]) -> crate::Result<usize> {
            let mut state = self.state.lock().unwrap();
            state.calls.push((input.to_vec(), output.len()));
            let response = state
                .responses
                .pop_front()
                .ok_or_else(|| Error::invalid_data("fake Oodle decoder has no queued response"))?;
            if response.output.len() != output.len() {
                return Err(Error::invalid_data(format!(
                    "fake Oodle response has {} bytes for a {} byte output",
                    response.output.len(),
                    output.len()
                )));
            }
            output.copy_from_slice(&response.output);
            Ok(response.reported_size)
        }
    }

    #[test]
    fn reads_common_unity_fs_header() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&7_u32.to_be_bytes());
        bytes.extend_from_slice(b"5.x.x\0");
        bytes.extend_from_slice(b"2022.3.62f1\0");

        let mut reader = EndianReader::new(Cursor::new(bytes), Endian::Little);
        let header = BundleHeader::read(&mut reader).unwrap();

        assert_eq!(header.signature, "UnityFS");
        assert_eq!(header.version, 7);
        assert_eq!(header.unity_version, "5.x.x");
        assert_eq!(header.unity_revision.components(), (2022, 3, 62));
    }

    #[test]
    fn preserves_stripped_revision_as_default() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&6_u32.to_be_bytes());
        bytes.extend_from_slice(b"5.x.x\0\0");

        let mut reader = EndianReader::new(Cursor::new(bytes), Endian::Big);
        let header = BundleHeader::read(&mut reader).unwrap();
        assert!(header.unity_revision.is_stripped());
    }

    #[test]
    fn rejects_unterminated_or_invalid_common_header() {
        let mut unterminated = Vec::new();
        unterminated.extend_from_slice(b"UnityFS\0");
        unterminated.extend_from_slice(&6_u32.to_be_bytes());
        unterminated.extend_from_slice(b"5.x.x\0revision-without-nul");
        let mut reader = EndianReader::new(Cursor::new(unterminated), Endian::Big);
        assert!(BundleHeader::read(&mut reader).is_err());

        let mut invalid = Vec::new();
        invalid.extend_from_slice(b"NotUnity\0");
        invalid.extend_from_slice(&6_u32.to_be_bytes());
        invalid.extend_from_slice(b"5.x.x\0\0");
        let mut reader = EndianReader::new(Cursor::new(invalid), Endian::Big);
        assert!(BundleHeader::read(&mut reader).is_err());
    }

    #[test]
    fn reads_inline_uncompressed_bundle_and_entry() {
        let bytes = make_bundle(
            6,
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            u64::try_from(PAYLOAD.len()).unwrap(),
        );
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.header.common.version, 6);
        assert_eq!(bundle.blocks.len(), 1);
        assert_eq!(bundle.blocks[0].compression, CompressionType::None);
        assert_eq!(bundle.entries.len(), 1);
        assert_eq!(bundle.entries[0].path, "folder/data.bin");
        assert_eq!(bundle.entries[0].file_name, "data.bin");
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn copies_a_unicode_file_name_after_a_windows_separator() {
        let path = "folder\\目录\\表.bin";
        let blocks_info = make_blocks_info_record_with_path(
            u64::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(PAYLOAD.len()).unwrap(),
            CompressionType::None,
            path.as_bytes(),
        );
        let (_, _, entries) =
            parse_blocks_info(&blocks_info, BundleParseLimits::default()).unwrap();

        assert_eq!(entries[0].path, path);
        assert_eq!(entries[0].file_name, "表.bin");
        assert!(
            parse_blocks_info(
                &blocks_info,
                BundleParseLimits {
                    max_path_length: 4,
                    ..BundleParseLimits::default()
                }
            )
            .is_err()
        );
    }

    #[test]
    fn reads_unity_web_version_six_fs_layout() {
        let bytes = make_bundle_with_signature(
            b"UnityWeb\0",
            6,
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            u64::try_from(PAYLOAD.len()).unwrap(),
        );
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.header.common.signature, "UnityWeb");
        assert_eq!(bundle.header.common.version, 6);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn reads_blocks_info_at_end() {
        let bytes = make_bundle(7, BLOCKS_INFO_AT_END, u64::try_from(PAYLOAD.len()).unwrap());
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert!(bundle.header.flags.blocks_info_at_end());
        assert_eq!(bundle.data_offset % 16, 0);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn honors_block_data_padding_flag() {
        // 0x200 only means padding under the newer flag vocabulary; on a
        // pre-2020 revision it is the UnityCN marker instead.
        let flags = BLOCKS_AND_DIRECTORY_INFO_COMBINED | BLOCK_INFO_NEEDS_PADDING_AT_START;
        let bytes = make_bundle_with_revision(
            b"UnityFS\0",
            7,
            flags,
            u64::try_from(PAYLOAD.len()).unwrap(),
            "2022.3.62f1",
        );
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.data_offset % 16, 0);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn unity_cn_flag_ranges_use_the_managed_half_open_bounds() {
        // AssetStudio spells these as IsInRange(major, upper), which is
        // `major >= lower && version < upper`. At exactly the upper bounds the
        // newer flag vocabulary already applies, so 0x200 there is an ordinary
        // BlockInfoNeedPaddingAtStart and must not be read as the UnityCN V1
        // marker -- an inclusive bound made those three releases probe a good
        // bundle as encrypted.
        let header = |revision: &str| BundleHeader {
            signature: "UnityFS".to_owned(),
            version: 7,
            unity_version: "5.x.x".to_owned(),
            unity_revision: revision.parse().unwrap(),
        };
        for (revision, expects_v1) in [
            ("2019.4.40f1", true),
            ("2020.3.33f1", true),
            ("2020.3.34f1", false),
            ("2021.3.1f1", true),
            ("2021.3.2f1", false),
            ("2022.1.0f1", true),
            ("2022.1.1f1", false),
            ("2023.1.0f1", false),
        ] {
            assert_eq!(
                has_unity_cn_flag(&header(revision), ArchiveFlags(UNITY_CN_V1_FLAG)),
                expects_v1,
                "{revision} against the V1 flag"
            );
            assert_eq!(
                has_unity_cn_flag(&header(revision), ArchiveFlags(UNITY_CN_V2_V3_FLAGS)),
                !expects_v1,
                "{revision} against the V2/V3 flags"
            );
        }
    }

    #[test]
    fn unity_cn_bundles_report_the_missing_key_rather_than_a_parse_error() {
        // The flag decides this now, not a speculative parse at header+70. That
        // matters because the common case has an encrypted blocks-info table,
        // which the old probe could not read, so it fell through and reported a
        // misleading "invalid LZ4 data" instead of naming UnityCN.
        let bytes = make_unity_cn_bundle();
        let error = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(message) if message.contains("UnityCN") && message.contains("caller-supplied key"))
        );
    }

    #[test]
    fn alignment_is_relative_to_embedded_bundle_start() {
        let prefix = b"thirteen-byte";
        let bundle_bytes =
            make_bundle(7, BLOCKS_INFO_AT_END, u64::try_from(PAYLOAD.len()).unwrap());
        let mut bytes = prefix.to_vec();
        bytes.extend_from_slice(&bundle_bytes);
        let root = Region::from_bytes(bytes);
        let region = root
            .subregion(
                u64::try_from(prefix.len()).unwrap(),
                u64::try_from(bundle_bytes.len()).unwrap(),
            )
            .unwrap();
        let bundle = UnityFsBundle::open(&region).unwrap();

        assert_eq!(bundle.data_offset % 16, 0);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn rejects_entry_outside_uncompressed_blocks() {
        let bytes = make_bundle(6, BLOCKS_AND_DIRECTORY_INFO_COMBINED, 10_000);
        assert!(UnityFsBundle::open(&Region::from_bytes(bytes)).is_err());
    }

    #[test]
    fn rejects_invalid_lzma_blocks_info() {
        let flags = BLOCKS_AND_DIRECTORY_INFO_COMBINED | u32::from(CompressionType::Lzma.code());
        let bytes = make_bundle(6, flags, u64::try_from(PAYLOAD.len()).unwrap());
        let error = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap_err();
        assert!(matches!(error, Error::InvalidData(_)));
    }

    #[test]
    fn decodes_lz4_blocks_info() {
        let bytes = make_lz4_bundle(true, false);
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.header.flags.compression(), CompressionType::Lz4);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn decodes_lz4_data_block() {
        let bytes = make_lz4_bundle(false, true);
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.blocks[0].compression, CompressionType::Lz4);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn decodes_zstd_data_block() {
        let data = zstd::bulk::compress(PAYLOAD, 1).unwrap();
        let bytes = make_encoded_data_bundle(&data, CompressionType::Zstd);
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();

        assert_eq!(bundle.blocks[0].compression, CompressionType::Zstd);
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
    }

    #[test]
    fn decodes_oodle_blocks_info_and_data_through_injected_decoder() {
        let (bytes, blocks_info) = make_oodle_bundle();
        let decoder = Arc::new(FakeOodleDecoder::new(vec![
            FakeOodleResponse {
                reported_size: blocks_info.len(),
                output: blocks_info.clone(),
            },
            FakeOodleResponse {
                reported_size: PAYLOAD.len(),
                output: PAYLOAD.to_vec(),
            },
        ]));
        let options = BundleOpenOptions {
            oodle_decoder: Some(decoder.clone()),
            ..BundleOpenOptions::default()
        };
        assert!(format!("{options:?}").contains("<configured>"));

        let bundle =
            UnityFsBundle::open_with_options(&Region::from_bytes(bytes), options.clone()).unwrap();
        assert_eq!(bundle.read_entry(0).unwrap(), PAYLOAD);
        assert_eq!(
            decoder.calls(),
            vec![
                (OODLE_INFO_INPUT.to_vec(), blocks_info.len()),
                (OODLE_DATA_INPUT.to_vec(), PAYLOAD.len()),
            ]
        );
    }

    #[test]
    fn rejects_oodle_without_a_configured_decoder() {
        let (bytes, _) = make_oodle_bundle();
        let error = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(message) if message.contains("UnityFS blocks info Oodle"))
        );

        let bytes = make_encoded_data_bundle(OODLE_DATA_INPUT, CompressionType::Oodle);
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
        let error = bundle.read_entry(0).unwrap_err();
        assert!(
            matches!(error, Error::Unsupported(message) if message.contains("UnityFS data block Oodle"))
        );
    }

    #[test]
    fn rejects_inexact_oodle_output_sizes_for_info_and_data() {
        let (bytes, blocks_info) = make_oodle_bundle();
        let decoder = Arc::new(FakeOodleDecoder::new(vec![FakeOodleResponse {
            reported_size: blocks_info.len() - 1,
            output: blocks_info,
        }]));
        let error = UnityFsBundle::open_with_options(
            &Region::from_bytes(bytes),
            BundleOpenOptions {
                oodle_decoder: Some(decoder),
                ..BundleOpenOptions::default()
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidData(message) if message.contains("UnityFS blocks info Oodle decoder wrote"))
        );

        let bytes = make_encoded_data_bundle(OODLE_DATA_INPUT, CompressionType::Oodle);
        let decoder = Arc::new(FakeOodleDecoder::new(vec![FakeOodleResponse {
            reported_size: PAYLOAD.len() - 1,
            output: PAYLOAD.to_vec(),
        }]));
        let bundle = UnityFsBundle::open_with_options(
            &Region::from_bytes(bytes),
            BundleOpenOptions {
                oodle_decoder: Some(decoder),
                ..BundleOpenOptions::default()
            },
        )
        .unwrap();
        let error = bundle.read_entry(0).unwrap_err();
        assert!(
            matches!(error, Error::InvalidData(message) if message.contains("UnityFS data block Oodle decoder wrote"))
        );
    }

    #[test]
    fn enforces_oodle_input_and_output_limits_before_calling_decoder() {
        let (bytes, _) = make_oodle_bundle();
        let decoder = Arc::new(FakeOodleDecoder::default());
        let error = UnityFsBundle::open_with_options(
            &Region::from_bytes(bytes),
            BundleOpenOptions {
                limits: BundleParseLimits {
                    max_blocks_info_size: 1,
                    ..BundleParseLimits::default()
                },
                oodle_decoder: Some(decoder.clone()),
                unity_cn_key: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidData(message) if message.contains("blocks info exceeds"))
        );
        assert!(decoder.calls().is_empty());

        let bytes = make_encoded_data_bundle(OODLE_DATA_INPUT, CompressionType::Oodle);
        let error = UnityFsBundle::open_with_options(
            &Region::from_bytes(bytes.clone()),
            BundleOpenOptions {
                limits: BundleParseLimits {
                    max_compressed_block_size: 1,
                    ..BundleParseLimits::default()
                },
                oodle_decoder: Some(decoder.clone()),
                unity_cn_key: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidData(message) if message.contains("compressed block size"))
        );
        assert!(decoder.calls().is_empty());

        let error = UnityFsBundle::open_with_options(
            &Region::from_bytes(bytes),
            BundleOpenOptions {
                limits: BundleParseLimits {
                    max_uncompressed_block_size: 1,
                    ..BundleParseLimits::default()
                },
                oodle_decoder: Some(decoder.clone()),
                unity_cn_key: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::InvalidData(message) if message.contains("uncompressed block size"))
        );
        assert!(decoder.calls().is_empty());
    }

    #[test]
    fn decodes_unity_raw_lzma_block_and_enforces_memory_limit() {
        let mut compressed = vec![0x5d, 0x00, 0x00, 0x10, 0x00];
        compressed.extend_from_slice(&[
            0x00, 0x37, 0x18, 0x4a, 0xef, 0x3f, 0x62, 0x69, 0xc4, 0xb6, 0xbd, 0x10, 0x76, 0x83,
            0xb7, 0x38, 0xcc, 0xc7, 0xfb, 0xdb, 0x81, 0xd2, 0x24, 0x01, 0xff, 0xff, 0xb1, 0xc8,
            0x00, 0x00,
        ]);
        let decoded = super::decompress_lzma(
            &compressed,
            u64::try_from(PAYLOAD.len()).unwrap(),
            64 * 1024,
            "test payload",
        )
        .unwrap();
        assert_eq!(decoded, PAYLOAD);
        assert!(
            super::decompress_lzma(
                &compressed,
                u64::try_from(PAYLOAD.len()).unwrap(),
                1,
                "test payload",
            )
            .is_err()
        );
    }

    #[test]
    fn rejects_truncated_bundle() {
        let mut bytes = make_bundle(
            6,
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            u64::try_from(PAYLOAD.len()).unwrap(),
        );
        bytes.pop();
        assert!(UnityFsBundle::open(&Region::from_bytes(bytes)).is_err());
    }

    #[test]
    fn rejects_record_count_larger_than_metadata_can_hold() {
        let mut blocks_info = vec![0_u8; 16];
        blocks_info.extend_from_slice(&1_000_000_i32.to_be_bytes());
        assert!(parse_blocks_info(&blocks_info, BundleParseLimits::default()).is_err());
    }

    fn make_bundle(version: u32, flags: u32, node_size: u64) -> Vec<u8> {
        make_bundle_with_signature(b"UnityFS\0", version, flags, node_size)
    }

    fn make_bundle_with_signature(
        signature: &[u8],
        version: u32,
        flags: u32,
        node_size: u64,
    ) -> Vec<u8> {
        make_bundle_with_revision(signature, version, flags, node_size, "2018.4.0f1")
    }

    fn make_bundle_with_revision(
        signature: &[u8],
        version: u32,
        flags: u32,
        node_size: u64,
        revision: &str,
    ) -> Vec<u8> {
        let blocks_info = make_blocks_info(node_size);
        let blocks_info_size = u32::try_from(blocks_info.len()).unwrap();

        let mut bytes = Vec::new();
        bytes.extend_from_slice(signature);
        bytes.extend_from_slice(&version.to_be_bytes());
        bytes.extend_from_slice(b"5.x.x\0");
        bytes.extend_from_slice(revision.as_bytes());
        bytes.push(0);
        let size_position = bytes.len();
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        bytes.extend_from_slice(&blocks_info_size.to_be_bytes());
        bytes.extend_from_slice(&blocks_info_size.to_be_bytes());
        bytes.extend_from_slice(&flags.to_be_bytes());
        if signature != b"UnityFS\0" {
            bytes.push(0);
        }

        if version >= 7 {
            pad_to(&mut bytes, 16);
        }
        if flags & BLOCKS_INFO_AT_END != 0 {
            if flags & BLOCK_INFO_NEEDS_PADDING_AT_START != 0 {
                pad_to(&mut bytes, 16);
            }
            bytes.extend_from_slice(PAYLOAD);
            bytes.extend_from_slice(&blocks_info);
        } else {
            bytes.extend_from_slice(&blocks_info);
            if flags & BLOCK_INFO_NEEDS_PADDING_AT_START != 0 {
                pad_to(&mut bytes, 16);
            }
            bytes.extend_from_slice(PAYLOAD);
        }

        let bundle_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&bundle_size.to_be_bytes());
        bytes
    }

    fn make_blocks_info(node_size: u64) -> Vec<u8> {
        let payload_size = u32::try_from(PAYLOAD.len()).unwrap();
        make_blocks_info_record(node_size, payload_size, payload_size, CompressionType::None)
    }

    fn make_unity_cn_bundle() -> Vec<u8> {
        let blocks_info = make_blocks_info(u64::try_from(PAYLOAD.len()).unwrap());
        let blocks_info_size = u32::try_from(blocks_info.len()).unwrap();
        let flags = BLOCKS_AND_DIRECTORY_INFO_COMBINED | BLOCK_INFO_NEEDS_PADDING_AT_START;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&6_u32.to_be_bytes());
        bytes.extend_from_slice(b"5.x.x\0");
        bytes.extend_from_slice(b"2018.4.0f1\0");
        let size_position = bytes.len();
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        bytes.extend_from_slice(&blocks_info_size.to_be_bytes());
        bytes.extend_from_slice(&blocks_info_size.to_be_bytes());
        bytes.extend_from_slice(&flags.to_be_bytes());
        bytes.resize(
            bytes.len() + usize::try_from(UNITY_CN_HEADER_BYTES).unwrap(),
            0xa5,
        );
        bytes.extend_from_slice(&blocks_info);
        bytes.extend_from_slice(PAYLOAD);
        let bundle_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&bundle_size.to_be_bytes());
        bytes
    }

    fn make_blocks_info_record(
        node_size: u64,
        uncompressed_size: u32,
        compressed_size: u32,
        compression: CompressionType,
    ) -> Vec<u8> {
        make_blocks_info_record_with_path(
            node_size,
            uncompressed_size,
            compressed_size,
            compression,
            b"folder/data.bin",
        )
    }

    fn make_blocks_info_record_with_path(
        node_size: u64,
        uncompressed_size: u32,
        compressed_size: u32,
        compression: CompressionType,
        path: &[u8],
    ) -> Vec<u8> {
        let mut bytes = vec![0_u8; 16];
        bytes.extend_from_slice(&1_i32.to_be_bytes());
        bytes.extend_from_slice(&uncompressed_size.to_be_bytes());
        bytes.extend_from_slice(&compressed_size.to_be_bytes());
        bytes.extend_from_slice(&u16::from(compression.code()).to_be_bytes());
        bytes.extend_from_slice(&1_i32.to_be_bytes());
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        bytes.extend_from_slice(&i64::try_from(node_size).unwrap().to_be_bytes());
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        bytes.extend_from_slice(path);
        bytes.push(0);
        bytes
    }

    fn make_lz4_bundle(compress_info: bool, compress_data: bool) -> Vec<u8> {
        let data = if compress_data {
            compress(PAYLOAD)
        } else {
            PAYLOAD.to_vec()
        };
        let data_compression = if compress_data {
            CompressionType::Lz4
        } else {
            CompressionType::None
        };
        let raw_blocks_info = make_blocks_info_record(
            u64::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(data.len()).unwrap(),
            data_compression,
        );
        let stored_blocks_info = if compress_info {
            compress(&raw_blocks_info)
        } else {
            raw_blocks_info.clone()
        };
        let info_compression = if compress_info {
            CompressionType::Lz4
        } else {
            CompressionType::None
        };
        let flags = BLOCKS_AND_DIRECTORY_INFO_COMBINED | u32::from(info_compression.code());

        v6_bundle(flags, &stored_blocks_info, raw_blocks_info.len(), &data)
    }

    fn make_oodle_bundle() -> (Vec<u8>, Vec<u8>) {
        let blocks_info = make_blocks_info_record(
            u64::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(OODLE_DATA_INPUT.len()).unwrap(),
            CompressionType::Oodle,
        );
        let flags = BLOCKS_AND_DIRECTORY_INFO_COMBINED | u32::from(CompressionType::Oodle.code());

        let bytes = v6_bundle(flags, OODLE_INFO_INPUT, blocks_info.len(), OODLE_DATA_INPUT);
        (bytes, blocks_info)
    }

    /// Two entries packed into one compressed block: reads through a shared
    /// decode cache must equal independent full reads, and a prefix copy
    /// stops at the requested count instead of demanding the whole entry.
    #[test]
    fn shared_block_cache_and_prefix_reads_match_full_entry_reads() {
        let payload: Vec<u8> = (0_u32..512).flat_map(u32::to_le_bytes).collect();
        let split = 800_usize;
        let compressed = compress(&payload);

        let mut info = vec![0_u8; 16];
        info.extend_from_slice(&1_i32.to_be_bytes());
        info.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
        info.extend_from_slice(&u32::try_from(compressed.len()).unwrap().to_be_bytes());
        info.extend_from_slice(&u16::from(CompressionType::Lz4.code()).to_be_bytes());
        info.extend_from_slice(&2_i32.to_be_bytes());
        for (offset, size, path) in [
            (0_usize, split, b"a.bin".as_slice()),
            (split, payload.len() - split, b"b.bin".as_slice()),
        ] {
            info.extend_from_slice(&i64::try_from(offset).unwrap().to_be_bytes());
            info.extend_from_slice(&i64::try_from(size).unwrap().to_be_bytes());
            info.extend_from_slice(&0_u32.to_be_bytes());
            info.extend_from_slice(path);
            info.push(0);
        }

        let bytes = v6_bundle(
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            &info,
            info.len(),
            &compressed,
        );

        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
        assert_eq!(bundle.entries.len(), 2);

        let mut cache = super::BlockDecodeCache::new();
        let first = bundle.read_entry_with_cache(0, &mut cache).unwrap();
        let second = bundle.read_entry_with_cache(1, &mut cache).unwrap();
        assert_eq!(first, &payload[..split]);
        assert_eq!(second, &payload[split..]);
        assert_eq!(first, bundle.read_entry(0).unwrap());
        assert_eq!(second, bundle.read_entry(1).unwrap());

        // Prefix copies stop at the requested count, both under and over the
        // entry size, and reuse the same cache.
        let mut prefix = Vec::new();
        let copied = bundle
            .copy_entry_prefix(1, 16, &mut prefix, &mut cache)
            .unwrap();
        assert_eq!(copied, 16);
        assert_eq!(prefix, &payload[split..split + 16]);
        let mut whole = Vec::new();
        let copied = bundle
            .copy_entry_prefix(1, u64::MAX, &mut whole, &mut cache)
            .unwrap();
        assert_eq!(copied, second.len() as u64);
        assert_eq!(whole, second);
        assert!(
            bundle
                .copy_entry_prefix(9, 16, &mut Vec::new(), &mut cache)
                .is_err()
        );
    }

    #[test]
    fn whole_entry_reads_match_streamed_copies_however_blocks_and_entries_align() {
        // Five blocks of differing sizes and codecs. The entries cover a
        // whole block, straddle block boundaries on both sides, sit inside
        // one block, share a block with a neighbour, and are empty.
        let raw: Vec<Vec<u8>> = [700_usize, 300, 512, 64, 900]
            .iter()
            .enumerate()
            .map(|(block, length)| {
                (0..*length)
                    .map(|index| u8::try_from((index / 7 + block * 13) % 251).unwrap())
                    .collect()
            })
            .collect();
        let payload = raw.concat();
        let entries = [
            (0_u64, 700_u64, "whole-block"),
            (700, 150, "front-of-block"),
            (850, 662, "straddles-two-boundaries"),
            (1512, 0, "empty"),
            (1512, 64, "whole-small-block"),
            (1576, 100, "inside-a-block"),
            (1676, 800, "to-the-end"),
        ];
        for kinds in [
            [CompressionType::Lz4; 5],
            [CompressionType::Lz4Hc; 5],
            [
                CompressionType::Lz4,
                CompressionType::None,
                CompressionType::Zstd,
                CompressionType::Lz4Hc,
                CompressionType::Lz4,
            ],
        ] {
            let bytes = make_multi_block_bundle(&blocks_with(&raw, &kinds), &entries);
            let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
            let mut shared = super::BlockDecodeCache::new();
            for (index, (offset, size, path)) in entries.iter().enumerate() {
                let start = usize::try_from(*offset).unwrap();
                let expected = &payload[start..start + usize::try_from(*size).unwrap()];
                let mut streamed = Vec::new();
                bundle.copy_entry(index, &mut streamed).unwrap();
                assert_eq!(streamed, expected, "{path} streamed");
                assert_eq!(bundle.read_entry(index).unwrap(), expected, "{path} read");
                assert_eq!(
                    bundle.read_entry_with_cache(index, &mut shared).unwrap(),
                    expected,
                    "{path} read through a shared cache"
                );
            }
            // In the other order, so a cached block is met before and after
            // the entries that cover it whole.
            for (index, (offset, size, path)) in entries.iter().enumerate().rev() {
                let start = usize::try_from(*offset).unwrap();
                let expected = &payload[start..start + usize::try_from(*size).unwrap()];
                assert_eq!(
                    bundle.read_entry_with_cache(index, &mut shared).unwrap(),
                    expected,
                    "{path} read backwards through a shared cache"
                );
            }
        }
    }

    #[test]
    fn a_corrupt_block_decoded_in_place_is_still_invalid_data() {
        let raw = vec![(0_u32..256).flat_map(u32::to_le_bytes).collect::<Vec<u8>>()];
        let good = make_multi_block_bundle(
            &blocks_with(&raw, &[CompressionType::Lz4]),
            &[(0, 1024, "entry")],
        );
        let bundle = UnityFsBundle::open(&Region::from_bytes(good.clone())).unwrap();
        assert_eq!(bundle.read_entry(0).unwrap(), raw[0]);

        // Cut the compressed stream short without touching the header: the
        // block now decodes to fewer bytes than it declares.
        let block = &bundle.blocks[0];
        let stored_start = usize::try_from(bundle.data_offset).unwrap();
        let stored_end = stored_start + usize::try_from(block.compressed_size).unwrap();
        let mut corrupt = good;
        for byte in &mut corrupt[stored_start + 4..stored_end] {
            *byte = 0;
        }
        let bundle = UnityFsBundle::open(&Region::from_bytes(corrupt)).unwrap();
        let direct = bundle.read_entry(0).unwrap_err();
        let mut streamed = Vec::new();
        let copied = bundle.copy_entry(0, &mut streamed).unwrap_err();
        assert!(matches!(direct, Error::InvalidData(_)), "{direct}");
        assert_eq!(direct.to_string(), copied.to_string());
    }

    /// A version 6 bundle with the given raw blocks (stored as `compression`)
    /// and entries `(offset, size, path)`, block info inline and uncompressed.
    fn make_multi_block_bundle(
        blocks: &[(&[u8], CompressionType)],
        entries: &[(u64, u64, &str)],
    ) -> Vec<u8> {
        let stored: Vec<Vec<u8>> = blocks
            .iter()
            .map(|(raw, compression)| match compression {
                CompressionType::Lz4 | CompressionType::Lz4Hc => compress(raw),
                CompressionType::Zstd => zstd::bulk::compress(raw, 1).unwrap(),
                // Stored as is: uncompressed, or a codec the reader refuses
                // and so never decodes.
                _ => raw.to_vec(),
            })
            .collect();
        let mut info = vec![0_u8; 16];
        info.extend_from_slice(&i32::try_from(blocks.len()).unwrap().to_be_bytes());
        for ((raw, compression), data) in blocks.iter().zip(&stored) {
            info.extend_from_slice(&u32::try_from(raw.len()).unwrap().to_be_bytes());
            info.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
            info.extend_from_slice(&u16::from(compression.code()).to_be_bytes());
        }
        info.extend_from_slice(&i32::try_from(entries.len()).unwrap().to_be_bytes());
        for (offset, size, path) in entries {
            info.extend_from_slice(&i64::try_from(*offset).unwrap().to_be_bytes());
            info.extend_from_slice(&i64::try_from(*size).unwrap().to_be_bytes());
            info.extend_from_slice(&0_u32.to_be_bytes());
            info.extend_from_slice(path.as_bytes());
            info.push(0);
        }

        v6_bundle(
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            &info,
            info.len(),
            &stored.concat(),
        )
    }

    /// Bytes behind a [`Source`] that records every read.
    struct CountingSource {
        bytes: Vec<u8>,
        reads: Mutex<Vec<(u64, usize)>>,
    }

    impl CountingSource {
        fn region(bytes: Vec<u8>) -> (Arc<Self>, Region) {
            let source = Arc::new(Self {
                bytes,
                reads: Mutex::new(Vec::new()),
            });
            let length = source.bytes.len() as u64;
            let region = Region::new(source.clone(), 0, length).unwrap();
            (source, region)
        }

        fn take_reads(&self) -> Vec<(u64, usize)> {
            std::mem::take(&mut *self.reads.lock().unwrap())
        }
    }

    impl Source for CountingSource {
        fn len(&self) -> u64 {
            self.bytes.len() as u64
        }

        fn read_exact_at(&self, offset: u64, output: &mut [u8]) -> std::io::Result<()> {
            self.reads.lock().unwrap().push((offset, output.len()));
            let start = usize::try_from(offset).unwrap();
            output.copy_from_slice(&self.bytes[start..start + output.len()]);
            Ok(())
        }
    }

    fn blocks_with<'raw>(
        raw: &'raw [Vec<u8>],
        kinds: &[CompressionType],
    ) -> Vec<(&'raw [u8], CompressionType)> {
        raw.iter()
            .zip(kinds)
            .map(|(data, kind)| (data.as_slice(), *kind))
            .collect()
    }

    /// Opens entry 0 of a bundle behind a [`CountingSource`] whose reads so
    /// far (header, blocks info) are discarded.
    fn counted_entry(
        blocks: &[(&[u8], CompressionType)],
        entries: &[(u64, u64, &str)],
    ) -> (Arc<CountingSource>, UnityFsBundle, Region) {
        let (source, region) = CountingSource::region(make_multi_block_bundle(blocks, entries));
        let bundle = UnityFsBundle::open(&region).unwrap();
        let entry = bundle.entry_region(0).unwrap();
        source.take_reads();
        (source, bundle, entry)
    }

    fn patterned(length: usize, seed: u32) -> Vec<u8> {
        (0..length)
            .map(|i| u8::try_from((u32::try_from(i).unwrap() * 31 + seed) % 251).unwrap())
            .collect()
    }

    #[test]
    fn entry_regions_read_the_same_bytes_as_full_entry_reads() {
        let raw: Vec<Vec<u8>> = (0..5).map(|seed| patterned(256, seed)).collect();
        let kinds = [
            CompressionType::Lz4,
            CompressionType::None,
            CompressionType::Lz4Hc,
            CompressionType::Zstd,
            CompressionType::None,
        ];
        let blocks = blocks_with(&raw, &kinds);
        let entries = [
            (0, 300, "a"),
            (300, 700, "b"),
            (1000, 280, "c"),
            (1280, 0, "empty"),
        ];
        let bundle_bytes = make_multi_block_bundle(&blocks, &entries);
        // Embedded after unrelated bytes, so the bundle region does not start
        // at offset 0 of its source.
        let mut embedded = vec![0xee_u8; 13];
        embedded.extend_from_slice(&bundle_bytes);
        let length = bundle_bytes.len() as u64;
        let region = Region::from_bytes(embedded).subregion(13, length).unwrap();
        let bundle = UnityFsBundle::open(&region).unwrap();
        let stream: Vec<u8> = raw.concat();

        for (index, (offset, size, _)) in entries.iter().enumerate() {
            let entry = bundle.entry_region(index).unwrap();
            assert_eq!(entry.len(), *size);
            let whole = entry.read_to_vec(u64::MAX).unwrap();
            assert_eq!(whole, bundle.read_entry(index).unwrap());
            let (start, end) = (
                usize::try_from(*offset).unwrap(),
                usize::try_from(offset + size).unwrap(),
            );
            assert_eq!(whole, &stream[start..end]);
            // Reads at every alignment, within and across block boundaries.
            for read_length in [1_usize, 7, 64, 255, 257] {
                for read_offset in (0..*size).step_by(37) {
                    let available = usize::try_from(size - read_offset).unwrap();
                    let take = read_length.min(available);
                    let mut output = vec![0_u8; take];
                    entry.read_exact_at(read_offset, &mut output).unwrap();
                    let from = start + usize::try_from(read_offset).unwrap();
                    assert_eq!(output, &stream[from..from + take]);
                }
            }
            // Past the end is an end-of-input error, not a short read.
            let mut one = [0_u8; 1];
            match entry.read_exact_at(*size, &mut one) {
                Err(Error::Io(error)) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
                }
                other => panic!("expected an end-of-input error, got {other:?}"),
            }
        }
        assert!(matches!(
            bundle.entry_region(entries.len()),
            Err(Error::InvalidData(_))
        ));
    }

    #[test]
    fn entry_regions_decode_only_the_blocks_a_read_overlaps() {
        let raw: Vec<Vec<u8>> = (0..5).map(|seed| patterned(512, seed)).collect();
        let kinds = [
            CompressionType::Lz4,
            CompressionType::Lz4,
            CompressionType::Lz4,
            CompressionType::Lz4,
            CompressionType::None,
        ];
        let blocks = blocks_with(&raw, &kinds);
        let (source, bundle, entry) = counted_entry(&blocks, &[(0, 2560, "all")]);
        let stored = |index: usize| {
            let block = &bundle.blocks[index];
            (block.compressed_offset, block.compressed_size as usize)
        };

        // Ten bytes inside block 3: only block 3's stored bytes are read.
        let mut output = [0_u8; 10];
        entry.read_exact_at(3 * 512 + 100, &mut output).unwrap();
        assert_eq!(output, raw[3][100..110]);
        assert_eq!(source.take_reads(), [stored(3)]);
        // The decoded block is cached.
        entry.read_exact_at(3 * 512 + 400, &mut output).unwrap();
        assert!(source.take_reads().is_empty());
        // An uncompressed block is read in place, exactly the bytes asked for.
        entry.read_exact_at(4 * 512 + 7, &mut output).unwrap();
        assert_eq!(output, raw[4][7..17]);
        assert_eq!(
            source.take_reads(),
            [(bundle.blocks[4].compressed_offset + 7, 10)]
        );
        // A read spanning blocks 0 and 1 decodes exactly those two.
        let mut spanning = [0_u8; 20];
        entry.read_exact_at(502, &mut spanning).unwrap();
        assert_eq!(spanning[..10], raw[0][502..]);
        assert_eq!(spanning[10..], raw[1][..10]);
        assert_eq!(source.take_reads(), [stored(0), stored(1)]);
    }

    #[test]
    fn entry_region_cache_is_bounded_but_keeps_the_latest_block() {
        // Zeros compress to almost nothing, so the stored bundle stays small.
        let big = vec![0_u8; super::ENTRY_REGION_CACHE_BYTES + 1];
        let (source, _, entry) = counted_entry(
            &[(big.as_slice(), CompressionType::Lz4)],
            &[(0, big.len() as u64, "single")],
        );
        let mut output = [1_u8; 8];
        for offset in [0, 4096, big.len() as u64 - 8] {
            entry.read_exact_at(offset, &mut output).unwrap();
            assert_eq!(output, [0; 8]);
        }
        // One block over the budget is still decoded only once.
        assert_eq!(source.take_reads().len(), 1);

        let third = super::ENTRY_REGION_CACHE_BYTES / 3 + 1;
        let block = vec![0_u8; third];
        let (source, _, entry) = counted_entry(
            &[(block.as_slice(), CompressionType::Lz4); 3],
            &[(0, 3 * third as u64, "three")],
        );
        let at = |index: usize| (index * third) as u64;
        for index in 0..3 {
            entry.read_exact_at(at(index), &mut output).unwrap();
        }
        assert_eq!(source.take_reads().len(), 3);
        // Three blocks exceed the budget: the least recently used one went.
        entry.read_exact_at(at(2), &mut output).unwrap();
        entry.read_exact_at(at(1), &mut output).unwrap();
        assert!(source.take_reads().is_empty());
        entry.read_exact_at(at(0), &mut output).unwrap();
        assert_eq!(source.take_reads().len(), 1);
    }

    #[test]
    fn entry_region_cache_holds_a_bounded_number_of_blocks() {
        let raw: Vec<Vec<u8>> = (0..200).map(|seed| patterned(4, seed)).collect();
        let kinds = [CompressionType::Lz4; 200];
        let blocks = blocks_with(&raw, &kinds);
        let (source, _, entry) = counted_entry(&blocks, &[(0, 800, "tiny")]);
        assert_eq!(entry.read_to_vec(800).unwrap(), raw.concat());
        assert_eq!(source.take_reads().len(), 200);
        // Far under the byte budget, the slot cap still evicted block 0.
        let mut output = [0_u8; 4];
        entry.read_exact_at(199 * 4, &mut output).unwrap();
        assert!(source.take_reads().is_empty());
        entry.read_exact_at(0, &mut output).unwrap();
        assert_eq!(output, raw[0][..]);
        assert_eq!(source.take_reads().len(), 1);
    }

    #[test]
    fn entry_regions_refuse_lzham_and_unknown_blocks_as_unsupported() {
        let raw = patterned(64, 3);
        for kind in [CompressionType::Lzham, CompressionType::Unknown(9)] {
            let bytes = make_multi_block_bundle(&[(&raw, kind)], &[(0, 64, "entry")]);
            let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
            let entry = bundle.entry_region(0).unwrap();
            match entry.read_exact_at(0, &mut [0_u8; 8]) {
                Err(Error::Io(error)) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::Unsupported, "{kind:?}");
                }
                other => panic!("{kind:?}: expected unsupported, got {other:?}"),
            }
            assert!(matches!(bundle.read_entry(0), Err(Error::Unsupported(_))));
        }
    }

    #[test]
    fn entry_regions_report_corrupt_blocks_as_invalid_data() {
        let raw = patterned(512, 9);
        let mut bytes = make_multi_block_bundle(
            &[(&raw, CompressionType::None), (&raw, CompressionType::Lz4)],
            &[(0, 1024, "entry")],
        );
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes.clone())).unwrap();
        let start = usize::try_from(bundle.blocks[1].compressed_offset).unwrap();
        // A literal run longer than the block: LZ4 refuses it.
        bytes[start] = 0xf0;
        for byte in &mut bytes[start + 1..] {
            *byte = 0xff;
        }
        let bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
        let entry = bundle.entry_region(0).unwrap();
        let mut output = [0_u8; 16];
        // The intact block still reads.
        entry.read_exact_at(0, &mut output).unwrap();
        assert_eq!(output, raw[..16]);
        match entry.read_exact_at(600, &mut output) {
            Err(Error::Io(error)) => assert_eq!(error.kind(), std::io::ErrorKind::InvalidData),
            other => panic!("expected invalid data, got {other:?}"),
        }
        assert!(bundle.read_entry(0).is_err());
    }

    #[test]
    fn entry_regions_refuse_entries_their_blocks_do_not_cover() {
        let raw = patterned(256, 1);
        let bytes = make_multi_block_bundle(&[(&raw, CompressionType::Lz4)], &[(0, 256, "a")]);
        let mut bundle = UnityFsBundle::open(&Region::from_bytes(bytes)).unwrap();
        // The public fields can be edited after open; the region re-checks
        // them instead of trusting them.
        bundle.entries[0].size = 300;
        let error = bundle.entry_region(0).unwrap_err();
        assert!(
            error.to_string().contains("beyond its data blocks"),
            "{error}"
        );
        bundle.entries[0].size = 256;
        bundle.blocks[0].uncompressed_offset = 8;
        let error = bundle.entry_region(0).unwrap_err();
        assert!(error.to_string().contains("starts before"), "{error}");
        bundle.entries[0].offset = u64::MAX;
        assert!(bundle.entry_region(0).is_err());
    }

    #[test]
    fn audit_decode_budget_charges_failed_and_rotating_attempts_before_decode() {
        let declared_block_size = 256 * 1024 * 1024;
        let mut failure_budget =
            AuditBlockBudget::new(512 * 1024 * 1024, declared_block_size, 100_000, 100);
        let mut calls = 0;
        let failed = decode_under_audit_budget(
            &mut failure_budget,
            1,
            declared_block_size,
            || -> crate::Result<()> {
                calls += 1;
                Err(Error::invalid_data("injected decoder failure"))
            },
        );
        assert!(
            matches!(failed, Err(Error::InvalidData(message)) if message == "injected decoder failure")
        );
        assert_eq!(calls, 1);
        assert_eq!(
            failure_budget.remaining(),
            (512 * 1024 * 1024 - 1, 0, 99_999, 100)
        );

        for _ in 0..100_000 {
            let denied =
                decode_under_audit_budget(&mut failure_budget, 1, declared_block_size, || {
                    calls += 1;
                    Ok(())
                })
                .unwrap();
            if denied.is_none() {
                break;
            }
        }
        assert_eq!(
            calls, 1,
            "a failed large block cannot be retried for every entry"
        );

        let mut rotation_budget = AuditBlockBudget::new(2, 8, 2, 10);
        for _ in 0..2 {
            assert_eq!(
                decode_under_audit_budget(&mut rotation_budget, 1, 4, || Ok(())).unwrap(),
                Some(())
            );
        }
        assert_eq!(
            decode_under_audit_budget(&mut rotation_budget, 1, 4, || Ok(())).unwrap(),
            None,
            "successful cache rotations consume the same shared attempt budget"
        );
        assert_eq!(rotation_budget.remaining(), (0, 0, 0, 10));
    }

    #[test]
    fn audit_entry_block_search_is_logarithmic_and_charged() {
        let blocks: Vec<_> = (0..1024_u64)
            .map(|offset| StorageBlock {
                compressed_size: 1,
                uncompressed_size: 1,
                flags: 0,
                compression: CompressionType::None,
                compressed_offset: offset,
                uncompressed_offset: offset,
            })
            .collect();
        let mut budget = AuditBlockBudget::new(0, 0, 0, 1024 * 32);
        let initial_checks = budget.remaining().3;
        for offset in 0..1024_u64 {
            let before = budget.remaining().3;
            let first = first_block_ending_after(&blocks, offset, &mut budget)
                .unwrap()
                .unwrap();
            let end = first_block_starting_at_or_after(&blocks, offset + 1, &mut budget).unwrap();
            assert_eq!(first, usize::try_from(offset).unwrap());
            assert_eq!(end, first + 1);
            assert!(budget.check_block());
            assert!(before - budget.remaining().3 <= 32);
        }
        let used_checks = initial_checks - budget.remaining().3;
        assert!(used_checks < 1024 * 32);
        assert!(budget.remaining().3 > 0);
    }

    fn make_encoded_data_bundle(data: &[u8], compression: CompressionType) -> Vec<u8> {
        let raw_blocks_info = make_blocks_info_record(
            u64::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(PAYLOAD.len()).unwrap(),
            u32::try_from(data.len()).unwrap(),
            compression,
        );
        v6_bundle(
            BLOCKS_AND_DIRECTORY_INFO_COMBINED,
            &raw_blocks_info,
            raw_blocks_info.len(),
            data,
        )
    }

    /// A version 6 `UnityFS` bundle (revision 2018.4.0f1) with the given
    /// archive flags, stored blocks info (`raw_info_length` bytes once
    /// decompressed) and block data, its size field filled in.
    fn v6_bundle(flags: u32, stored_info: &[u8], raw_info_length: usize, data: &[u8]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&6_u32.to_be_bytes());
        bytes.extend_from_slice(b"5.x.x\0");
        bytes.extend_from_slice(b"2018.4.0f1\0");
        let size_position = bytes.len();
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(stored_info.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(raw_info_length).unwrap().to_be_bytes());
        bytes.extend_from_slice(&flags.to_be_bytes());
        bytes.extend_from_slice(stored_info);
        bytes.extend_from_slice(data);
        let bundle_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&bundle_size.to_be_bytes());
        bytes
    }

    fn pad_to(bytes: &mut Vec<u8>, alignment: usize) {
        let padding = (alignment - bytes.len() % alignment) % alignment;
        bytes.resize(bytes.len() + padding, 0);
    }
}
