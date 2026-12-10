//! Read-only `UnityFS` v8 / serialized-file v22 coverage observations.
//!
//! This opt-in audit is deliberately separate from ordinary loading. It accepts
//! an owned byte snapshot, applies hard ceilings to parser, decode, and report
//! budgets, and returns observations plus explicit unknowns.
//! It does not establish format completeness, runtime mapping, output identity,
//! or artifact coverage. In particular, it does not calculate an input digest.

use std::cmp::{Ordering, min};
use std::ops::Range;

use crate::bundle::{
    AuditBlockBudget, BlockDecodeCache, BlocksInfoObservation, BundleHeader, BundleOpenOptions,
    BundleParseLimits, CompressionType, UnityFsBundle,
};
use crate::endian::{Endian, EndianReader};
use crate::serialized::{
    ObjectTableDenial, SerializedFile, SerializedFileObservation, SerializedObservationBudget,
    SerializedObservationLimits, SerializedOpenOptions, SerializedParseLimits,
};
use crate::serialized_file::SerializedFileHeader;
use crate::source::Region;
use crate::{Error, Result};

const HARD_MAXIMUM_SNAPSHOT_BYTES: u64 = 512 * 1024 * 1024;
const HARD_MAXIMUM_UNCOMPRESSED_BUNDLE_BYTES: u64 = 256 * 1024 * 1024;
const HARD_MAXIMUM_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const HARD_MAXIMUM_TOTAL_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
const HARD_MAXIMUM_METADATA_BYTES: u64 = 16 * 1024 * 1024;
const HARD_MAXIMUM_BLOCKS: usize = 100_000;
const HARD_MAXIMUM_ENTRIES: usize = 100_000;
const HARD_MAXIMUM_OBJECTS_PER_ENTRY: usize = 100_000;
const HARD_MAXIMUM_TOTAL_OBJECTS: usize = 250_000;
const HARD_MAXIMUM_TOTAL_SERIALIZED_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const HARD_MAXIMUM_TOTAL_TYPES: usize = 250_000;
const HARD_MAXIMUM_TOTAL_SCRIPT_TYPES: usize = 100_000;
const HARD_MAXIMUM_TOTAL_EXTERNALS: usize = 100_000;
const HARD_MAXIMUM_TOTAL_REFERENCE_TYPES: usize = 100_000;
const HARD_MAXIMUM_TOTAL_TYPE_DEPENDENCIES: usize = 500_000;
const HARD_MAXIMUM_TOTAL_TYPE_TREE_NODES: usize = 500_000;
const HARD_MAXIMUM_TOTAL_TYPE_TREE_STRING_BUFFER_BYTES: usize = 32 * 1024 * 1024;
const HARD_MAXIMUM_TOTAL_MATERIALIZED_STRING_BYTES: usize = 32 * 1024 * 1024;
const HARD_MAXIMUM_TOTAL_RESOLVED_STRING_BYTES: usize = 32 * 1024 * 1024;
const HARD_MAXIMUM_TOTAL_PARSER_ALLOCATION_BYTES: u64 = 256 * 1024 * 1024;
const HARD_MAXIMUM_COMPRESSED_BLOCK_BYTES: u64 = HARD_MAXIMUM_SNAPSHOT_BYTES;
const HARD_MAXIMUM_DECOMPRESSED_BLOCK_BYTES: u64 = HARD_MAXIMUM_UNCOMPRESSED_BUNDLE_BYTES;
const HARD_MAXIMUM_BLOCK_ATTEMPTS: usize = 100_000;
const HARD_MAXIMUM_BLOCK_CHECKS: usize = 2_000_000;
const HARD_MAXIMUM_FINDINGS: usize = 20_000;
const HARD_MAXIMUM_FINDING_BYTES: usize = 4 * 1024 * 1024;
const HARD_MAXIMUM_INDEX_BYTES: usize = 32 * 1024 * 1024;
const MAXIMUM_FINDING_DETAIL_BYTES: usize = 256;
const ZERO_SCAN_BYTES: usize = 4096;

/// Caller-lowerable bounds for this opt-in observer. Every field is clamped to
/// a fixed hard ceiling; setting a large value cannot widen parser budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnityFsAuditLimits {
    /// Maximum owned root snapshot size.
    pub maximum_snapshot_bytes: u64,
    /// Maximum total uncompressed storage-block stream size.
    pub maximum_uncompressed_bundle_bytes: u64,
    /// Maximum bytes materialized from one `UnityFS` entry.
    pub maximum_entry_bytes: u64,
    /// Maximum cumulative entry bytes materialized across this audit.
    pub maximum_total_entry_bytes: u64,
    /// Maximum metadata bytes parsed from one bundle or serialized entry.
    pub maximum_metadata_bytes: u64,
    /// Maximum storage blocks parsed from the root bundle.
    pub maximum_blocks: usize,
    /// Maximum entries parsed from the root bundle.
    pub maximum_entries: usize,
    /// Maximum object-table rows parsed from one serialized entry.
    pub maximum_objects_per_entry: usize,
    /// Maximum shared object-table rows attempted across entries.
    pub maximum_total_objects: usize,
    /// Maximum cumulative serialized metadata bytes parsed across entries.
    pub maximum_total_serialized_metadata_bytes: u64,
    /// Maximum cumulative serialized type rows across entries.
    pub maximum_total_types: usize,
    /// Maximum cumulative serialized script-type rows across entries.
    pub maximum_total_script_types: usize,
    /// Maximum cumulative serialized external rows across entries.
    pub maximum_total_externals: usize,
    /// Maximum cumulative serialized reference-type rows across entries.
    pub maximum_total_reference_types: usize,
    /// Maximum cumulative type-dependency rows across entries.
    pub maximum_total_type_dependencies: usize,
    /// Maximum cumulative type-tree nodes across entries.
    pub maximum_total_type_tree_nodes: usize,
    /// Maximum cumulative type-tree string-buffer bytes across entries.
    pub maximum_total_type_tree_string_buffer_bytes: usize,
    /// Maximum cumulative UTF-8-expanded materialized metadata string reservation.
    pub maximum_total_materialized_string_bytes: usize,
    /// Maximum cumulative UTF-8-expanded resolved type-tree string reservation.
    pub maximum_total_resolved_string_bytes: usize,
    /// Maximum cumulative conservative parser-allocation reservation.
    pub maximum_total_parser_allocation_bytes: u64,
    /// Maximum cumulative compressed bytes read for block attempts.
    pub maximum_compressed_block_bytes: u64,
    /// Maximum cumulative declared decompressed bytes for block attempts.
    pub maximum_decompressed_block_bytes: u64,
    /// Maximum block read/decompression attempts across entries.
    pub maximum_block_attempts: usize,
    /// Maximum interval-search and intersecting-block checks across entries.
    pub maximum_block_checks: usize,
    /// Maximum findings retained in the report.
    pub maximum_findings: usize,
    /// Maximum cumulative finding records and UTF-8 detail bytes.
    pub maximum_finding_bytes: usize,
    /// Maximum cumulative bytes reserved for audit result and scratch indexes.
    pub maximum_index_bytes: usize,
}

impl Default for UnityFsAuditLimits {
    fn default() -> Self {
        Self {
            maximum_snapshot_bytes: HARD_MAXIMUM_SNAPSHOT_BYTES,
            maximum_uncompressed_bundle_bytes: HARD_MAXIMUM_UNCOMPRESSED_BUNDLE_BYTES,
            maximum_entry_bytes: HARD_MAXIMUM_ENTRY_BYTES,
            maximum_total_entry_bytes: HARD_MAXIMUM_TOTAL_ENTRY_BYTES,
            maximum_metadata_bytes: HARD_MAXIMUM_METADATA_BYTES,
            maximum_blocks: HARD_MAXIMUM_BLOCKS,
            maximum_entries: HARD_MAXIMUM_ENTRIES,
            maximum_objects_per_entry: HARD_MAXIMUM_OBJECTS_PER_ENTRY,
            maximum_total_objects: HARD_MAXIMUM_TOTAL_OBJECTS,
            maximum_total_serialized_metadata_bytes: HARD_MAXIMUM_TOTAL_SERIALIZED_METADATA_BYTES,
            maximum_total_types: HARD_MAXIMUM_TOTAL_TYPES,
            maximum_total_script_types: HARD_MAXIMUM_TOTAL_SCRIPT_TYPES,
            maximum_total_externals: HARD_MAXIMUM_TOTAL_EXTERNALS,
            maximum_total_reference_types: HARD_MAXIMUM_TOTAL_REFERENCE_TYPES,
            maximum_total_type_dependencies: HARD_MAXIMUM_TOTAL_TYPE_DEPENDENCIES,
            maximum_total_type_tree_nodes: HARD_MAXIMUM_TOTAL_TYPE_TREE_NODES,
            maximum_total_type_tree_string_buffer_bytes:
                HARD_MAXIMUM_TOTAL_TYPE_TREE_STRING_BUFFER_BYTES,
            maximum_total_materialized_string_bytes: HARD_MAXIMUM_TOTAL_MATERIALIZED_STRING_BYTES,
            maximum_total_resolved_string_bytes: HARD_MAXIMUM_TOTAL_RESOLVED_STRING_BYTES,
            maximum_total_parser_allocation_bytes: HARD_MAXIMUM_TOTAL_PARSER_ALLOCATION_BYTES,
            maximum_compressed_block_bytes: HARD_MAXIMUM_COMPRESSED_BLOCK_BYTES,
            maximum_decompressed_block_bytes: HARD_MAXIMUM_DECOMPRESSED_BLOCK_BYTES,
            maximum_block_attempts: HARD_MAXIMUM_BLOCK_ATTEMPTS,
            maximum_block_checks: HARD_MAXIMUM_BLOCK_CHECKS,
            maximum_findings: 10_000,
            maximum_finding_bytes: HARD_MAXIMUM_FINDING_BYTES,
            maximum_index_bytes: HARD_MAXIMUM_INDEX_BYTES,
        }
    }
}

impl UnityFsAuditLimits {
    fn hard_clamped(self) -> Self {
        let maximum = Self::default();
        Self {
            maximum_snapshot_bytes: self
                .maximum_snapshot_bytes
                .min(maximum.maximum_snapshot_bytes),
            maximum_uncompressed_bundle_bytes: self
                .maximum_uncompressed_bundle_bytes
                .min(maximum.maximum_uncompressed_bundle_bytes),
            maximum_entry_bytes: self.maximum_entry_bytes.min(maximum.maximum_entry_bytes),
            maximum_total_entry_bytes: self
                .maximum_total_entry_bytes
                .min(maximum.maximum_total_entry_bytes),
            maximum_metadata_bytes: self
                .maximum_metadata_bytes
                .min(maximum.maximum_metadata_bytes),
            maximum_blocks: self.maximum_blocks.min(maximum.maximum_blocks),
            maximum_entries: self.maximum_entries.min(maximum.maximum_entries),
            maximum_objects_per_entry: self
                .maximum_objects_per_entry
                .min(maximum.maximum_objects_per_entry),
            maximum_total_objects: self
                .maximum_total_objects
                .min(maximum.maximum_total_objects),
            maximum_total_serialized_metadata_bytes: self
                .maximum_total_serialized_metadata_bytes
                .min(maximum.maximum_total_serialized_metadata_bytes),
            maximum_total_types: self.maximum_total_types.min(maximum.maximum_total_types),
            maximum_total_script_types: self
                .maximum_total_script_types
                .min(maximum.maximum_total_script_types),
            maximum_total_externals: self
                .maximum_total_externals
                .min(maximum.maximum_total_externals),
            maximum_total_reference_types: self
                .maximum_total_reference_types
                .min(maximum.maximum_total_reference_types),
            maximum_total_type_dependencies: self
                .maximum_total_type_dependencies
                .min(maximum.maximum_total_type_dependencies),
            maximum_total_type_tree_nodes: self
                .maximum_total_type_tree_nodes
                .min(maximum.maximum_total_type_tree_nodes),
            maximum_total_type_tree_string_buffer_bytes: self
                .maximum_total_type_tree_string_buffer_bytes
                .min(maximum.maximum_total_type_tree_string_buffer_bytes),
            maximum_total_materialized_string_bytes: self
                .maximum_total_materialized_string_bytes
                .min(maximum.maximum_total_materialized_string_bytes),
            maximum_total_resolved_string_bytes: self
                .maximum_total_resolved_string_bytes
                .min(maximum.maximum_total_resolved_string_bytes),
            maximum_total_parser_allocation_bytes: self
                .maximum_total_parser_allocation_bytes
                .min(maximum.maximum_total_parser_allocation_bytes),
            maximum_compressed_block_bytes: self
                .maximum_compressed_block_bytes
                .min(maximum.maximum_compressed_block_bytes),
            maximum_decompressed_block_bytes: self
                .maximum_decompressed_block_bytes
                .min(maximum.maximum_decompressed_block_bytes),
            maximum_block_attempts: self
                .maximum_block_attempts
                .min(maximum.maximum_block_attempts),
            maximum_block_checks: self.maximum_block_checks.min(maximum.maximum_block_checks),
            maximum_findings: self.maximum_findings.min(HARD_MAXIMUM_FINDINGS),
            maximum_finding_bytes: self
                .maximum_finding_bytes
                .min(maximum.maximum_finding_bytes),
            maximum_index_bytes: self.maximum_index_bytes.min(maximum.maximum_index_bytes),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Byte coordinate system used by a finding's optional half-open range.
pub enum AuditByteDomain {
    /// Offsets in the owned root bundle snapshot.
    InputSnapshot,
    /// Offsets in the decompressed blocks-info table.
    DecompressedBlocksInfo,
    /// Offsets in one owned serialized-entry snapshot.
    SerializedEntry,
}

/// Stable, explicit reasons why these observations do not imply completeness.
/// Stable explicit reasons why observations remain incomplete or unverified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditReasonCode {
    SnapshotDigestNotComputed,
    RuntimeMappingAndOutputIdentityUnverified,
    AuditBudgetExceeded,
    RootHeaderParseError,
    RootNotUnityFsV8,
    BundleParserError,
    BundleDeclaredLengthMismatch,
    BundleBlocksInfoHashUnverified,
    BundleFlagSemanticsUnverified,
    UnknownBundleFlagBits,
    OpaqueBundleBytes,
    BlocksInfoRemainder,
    CompressedInputExhaustionUnverified,
    StorageBlockFlagSemanticsUnverified,
    UnknownStorageBlockFlagBits,
    BundleEntryFlagSemanticsUnverified,
    DuplicateBundleEntryPath,
    BundleEntryRangeOverlap,
    BundleEntryUnmappedRange,
    EmptyBundleEntry,
    EntryReadError,
    EntryHeaderParseError,
    EntryNotSerializedV22,
    SerializedParserError,
    SerializedMetadataRemainder,
    SerializedHeaderReservedBytesUnverified,
    DuplicateObjectPathId,
    ObjectTypeTableMismatch,
    ObjectPayloadRangeInvalid,
    ObjectPayloadGap,
    ObjectPayloadOverlap,
    ObjectInterpretationUnverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditFinding {
    /// Stable classification for the observed unknown, parse error or budget.
    pub code: AuditReasonCode,
    /// Root `UnityFS` entry-table row associated with this finding, if any.
    pub entry_ordinal: Option<usize>,
    /// Serialized object-table row associated with this finding, if any.
    pub object_ordinal: Option<usize>,
    /// Coordinate space used by `byte_range`, if present.
    pub byte_domain: Option<AuditByteDomain>,
    /// Half-open byte range associated with this finding, if known.
    pub byte_range: Option<Range<u64>>,
    /// Bounded human-readable detail; never a proof or completeness assertion.
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditObjectIdentity {
    /// Zero-based ordinal in the root `UnityFS` entry table.
    pub entry_ordinal: usize,
    /// Zero-based ordinal in the serialized-file object table.
    pub object_ordinal: usize,
    /// Serialized Path ID for this object-table row.
    pub path_id: i64,
    /// Resolved from the v22 serialized type table, not from `type_id` itself.
    pub class_id: i32,
    /// Serialized-file type-table index used to derive `class_id`.
    pub type_index: usize,
    /// Byte range relative to the owned serialized-entry snapshot.
    pub payload_range: Range<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerializedV22Observation {
    /// Root `UnityFS` entry-table row that contains this serialized file.
    pub entry_ordinal: usize,
    /// Serialized header file-size declaration, checked against the entry.
    pub declared_file_bytes: u64,
    /// Bytes consumed by currently known serialized metadata fields.
    pub metadata_known_bytes_consumed: u64,
    /// Serialized metadata-region byte length.
    pub metadata_declared_bytes: u64,
    /// Object-table rows whose type identity and payload range were validated.
    pub objects: Vec<AuditObjectIdentity>,
}

/// Evidence-only report for one owned root `UnityFS` snapshot.
///
/// A report never asserts complete bundle, object, asset, or clip coverage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnityFsAuditReport {
    /// Snapshot size only; no caller-supplied or computed hash is trusted.
    pub snapshot_bytes: u64,
    /// Root bundle format version observed in the header.
    pub bundle_version: Option<u32>,
    /// Bundle-declared byte length, if the root bundle parsed.
    pub bundle_declared_bytes: Option<u64>,
    /// Raw bundle header flags, if the root bundle parsed.
    pub bundle_flags: Option<u32>,
    /// Observed 16-byte blocks-info hash; this value is not verified.
    pub blocks_info_hash: Option<[u8; 16]>,
    /// Exact known-field consumption and uninterpreted remainder observation.
    pub blocks_info_observation: Option<BlocksInfoObservation>,
    /// Candidate `UnityFS` entries parsed as serialized format v22.
    pub serialized_v22: Vec<SerializedV22Observation>,
    /// Explicit unknown, parse-error, and budget findings.
    pub findings: Vec<AuditFinding>,
    finding_bytes_used: usize,
    maximum_findings: usize,
    maximum_finding_bytes: usize,
    index_bytes_used: usize,
    maximum_index_bytes: usize,
}

struct EntryAuditState {
    materialized_entry_bytes: u64,
    remaining_objects: usize,
    block_cache: BlockDecodeCache,
    block_budget: AuditBlockBudget,
    serialized_budget: SerializedObservationBudget,
}

enum EntryAuditControl {
    Continue,
    Stop,
}

enum EntryV22Open {
    Parsed(Box<SerializedFileObservation>),
    Skip,
    Stop,
}

enum EntryV22Region {
    Ready(Region),
    Skip,
    Stop,
}

impl UnityFsAuditReport {
    fn new(snapshot_bytes: u64, limits: UnityFsAuditLimits) -> Self {
        Self {
            snapshot_bytes,
            bundle_version: None,
            bundle_declared_bytes: None,
            bundle_flags: None,
            blocks_info_hash: None,
            blocks_info_observation: None,
            serialized_v22: Vec::new(),
            findings: Vec::new(),
            finding_bytes_used: 0,
            maximum_findings: limits.maximum_findings,
            maximum_finding_bytes: limits.maximum_finding_bytes,
            index_bytes_used: 0,
            maximum_index_bytes: limits.maximum_index_bytes,
        }
    }

    fn charge_index_bytes(&mut self, bytes: usize) -> Result<()> {
        let next = self
            .index_bytes_used
            .checked_add(bytes)
            .ok_or_else(|| Error::invalid_data("audit index-byte budget overflowed"))?;
        if next > self.maximum_index_bytes {
            return Err(Error::invalid_data(format!(
                "audit index allocation budget exceeded: {next} bytes over {}",
                self.maximum_index_bytes
            )));
        }
        self.index_bytes_used = next;
        Ok(())
    }

    /// Makes room for one more serialized observation. Growth is planned
    /// here, not by the vector, so the capacity gained is charged before it
    /// is allocated; a slot already paid for is not charged again.
    fn reserve_serialized_observation(&mut self) -> Result<()> {
        let element_bytes = std::mem::size_of::<SerializedV22Observation>();
        let length = self.serialized_v22.len();
        let before = self.serialized_v22.capacity();
        if length < before {
            return Ok(());
        }
        let target = before.saturating_mul(2).max(4);
        let charge = (target - before)
            .checked_mul(element_bytes)
            .ok_or_else(|| {
                Error::invalid_data("serialized audit result allocation size overflowed")
            })?;
        self.charge_index_bytes(charge)?;
        self.serialized_v22
            .try_reserve_exact(target - length)
            .map_err(|error| {
                Error::invalid_data(format!("cannot grow serialized audit results: {error}"))
            })?;
        // The allocator may round up; charge whatever it added beyond the plan.
        let allocated = self.serialized_v22.capacity();
        if allocated > target {
            let extra = (allocated - target)
                .checked_mul(element_bytes)
                .ok_or_else(|| {
                    Error::invalid_data("serialized audit result allocation size overflowed")
                })?;
            self.charge_index_bytes(extra)?;
        }
        Ok(())
    }
}

/// Audits one owned root-bundle snapshot without changing normal loading.
///
/// The snapshot is moved into a private immutable `Region`; it cannot be backed
/// by a caller-mutable file or custom `Source`. The byte ceiling is checked
/// before parser work, but the caller has necessarily allocated the `Vec`
/// before moving it here. This API calculates no hash and never returns a
/// `complete`/`proven` flag. Parser failures are findings; allocation failures
/// or report-budget failures remain ordinary `Err` results.
pub fn audit_unityfs_v8_snapshot(
    snapshot: Vec<u8>,
    requested_limits: UnityFsAuditLimits,
) -> Result<UnityFsAuditReport> {
    let limits = requested_limits.hard_clamped();
    let snapshot_bytes = u64::try_from(snapshot.len())
        .map_err(|_| Error::invalid_data("audit snapshot length does not fit in u64"))?;
    let mut report = UnityFsAuditReport::new(snapshot_bytes, limits);
    push_finding(
        &mut report,
        AuditReasonCode::SnapshotDigestNotComputed,
        None,
        None,
        None,
        None,
        "no cryptographic digest is computed or accepted as proof",
    )?;
    push_finding(
        &mut report,
        AuditReasonCode::RuntimeMappingAndOutputIdentityUnverified,
        None,
        None,
        None,
        None,
        "runtime mappings and emitted artifact identity are outside this Core observation",
    )?;
    if snapshot_bytes > limits.maximum_snapshot_bytes {
        push_finding(
            &mut report,
            AuditReasonCode::AuditBudgetExceeded,
            None,
            None,
            None,
            None,
            &format!(
                "owned snapshot has {snapshot_bytes} bytes; audit ceiling is {}",
                limits.maximum_snapshot_bytes
            ),
        )?;
        return Ok(report);
    }
    let region = Region::from_vec(snapshot);
    let mut header_reader = EndianReader::new(region.cursor(), Endian::Big);
    let root_header = match BundleHeader::read(&mut header_reader) {
        Ok(header) => header,
        Err(error) => {
            push_error_finding(
                &mut report,
                AuditReasonCode::RootHeaderParseError,
                None,
                None,
                None,
                &error,
            )?;
            return Ok(report);
        }
    };
    report.bundle_version = Some(root_header.version);
    if root_header.signature != "UnityFS" || root_header.version != 8 {
        push_finding(
            &mut report,
            AuditReasonCode::RootNotUnityFsV8,
            None,
            None,
            None,
            None,
            &format!(
                "observed signature {:?}, version {}; only root UnityFS v8 is audited",
                root_header.signature, root_header.version
            ),
        )?;
        return Ok(report);
    }

    let Some(bundle) = open_bundle(&region, limits, &mut report)? else {
        return Ok(report);
    };
    record_root_bundle_findings(&mut report, &region, &bundle)?;
    record_bundle_opaque_ranges(&mut report, &region, &bundle)?;
    record_storage_block_findings(&mut report, &bundle)?;

    audit_bundle_entries(&mut report, &bundle, limits)?;
    Ok(report)
}

fn open_bundle(
    region: &Region,
    limits: UnityFsAuditLimits,
    report: &mut UnityFsAuditReport,
) -> Result<Option<UnityFsBundle>> {
    let bundle_limits = BundleParseLimits {
        max_blocks_info_size: limits.maximum_metadata_bytes,
        max_blocks: limits.maximum_blocks,
        max_entries: limits.maximum_entries,
        max_entry_read_size: limits.maximum_entry_bytes,
        max_compressed_block_size: limits.maximum_snapshot_bytes,
        // A fixed structural ceiling per block. The caller's lower aggregate
        // limit is reported by the stream check before any entry is read, so
        // it is classified alike whatever the block layout.
        max_uncompressed_block_size: HARD_MAXIMUM_UNCOMPRESSED_BUNDLE_BYTES,
        ..BundleParseLimits::default()
    };
    match UnityFsBundle::open_for_audit(
        region,
        BundleOpenOptions {
            limits: bundle_limits,
            ..BundleOpenOptions::default()
        },
    ) {
        Ok(bundle) => Ok(Some(bundle)),
        Err(error) => {
            push_error_finding(
                report,
                AuditReasonCode::BundleParserError,
                None,
                None,
                None,
                &error,
            )?;
            Ok(None)
        }
    }
}

fn record_root_bundle_findings(
    report: &mut UnityFsAuditReport,
    region: &Region,
    bundle: &UnityFsBundle,
) -> Result<()> {
    report.bundle_declared_bytes = Some(bundle.header.size);
    report.bundle_flags = Some(bundle.header.flags.0);
    report.blocks_info_hash = Some(bundle.blocks_info_hash);
    report.blocks_info_observation = Some(bundle.blocks_info_observation);
    if bundle.bundle_end != region.len() {
        push_finding(
            report,
            AuditReasonCode::BundleDeclaredLengthMismatch,
            None,
            None,
            Some(AuditByteDomain::InputSnapshot),
            Some(bundle.bundle_end.min(region.len())..bundle.bundle_end.max(region.len())),
            &format!(
                "UnityFS declares {} bytes but owned root snapshot has {} bytes",
                bundle.bundle_end,
                region.len()
            ),
        )?;
    }
    push_finding(
        report,
        AuditReasonCode::BundleBlocksInfoHashUnverified,
        None,
        None,
        None,
        None,
        "the 16-byte blocks-info hash is observed but not validated",
    )?;
    push_finding(
        report,
        AuditReasonCode::BundleFlagSemanticsUnverified,
        None,
        None,
        None,
        None,
        &format!(
            "UnityFS header flags 0x{:08x} are not fully verified",
            bundle.header.flags.0
        ),
    )?;
    let unrecognized_flags = bundle.header.flags.0 & !0x0000_16ff;
    if unrecognized_flags != 0 {
        push_finding(
            report,
            AuditReasonCode::UnknownBundleFlagBits,
            None,
            None,
            None,
            None,
            &format!("unrecognized UnityFS header flag bits: 0x{unrecognized_flags:08x}"),
        )?;
    }
    Ok(())
}

fn record_bundle_opaque_ranges(
    report: &mut UnityFsAuditReport,
    region: &Region,
    bundle: &UnityFsBundle,
) -> Result<()> {
    record_opaque_bundle_range(
        report,
        region,
        bundle.header_end,
        bundle.blocks_info_return_position,
        "alignment bytes before blocks info are not interpreted",
    )?;
    record_opaque_bundle_range(
        report,
        region,
        bundle.blocks_info_end,
        bundle.data_offset,
        "bytes between blocks info and storage data are not interpreted",
    )?;
    record_opaque_bundle_range(
        report,
        region,
        bundle.compressed_block_data_end,
        bundle.block_data_limit,
        "bytes after declared storage blocks are not interpreted",
    )?;
    if bundle.blocks_info_observation.remaining_bytes > 0 {
        let observation = bundle.blocks_info_observation;
        push_finding(
            report,
            AuditReasonCode::BlocksInfoRemainder,
            None,
            None,
            Some(AuditByteDomain::DecompressedBlocksInfo),
            Some(observation.known_bytes_consumed..observation.declared_bytes),
            &format!(
                "{} blocks-info bytes remain after known fields; all_zero={}",
                observation.remaining_bytes, observation.remainder_is_all_zero
            ),
        )?;
    }
    if bundle.header.flags.compression() != CompressionType::None {
        push_finding(
            report,
            AuditReasonCode::CompressedInputExhaustionUnverified,
            None,
            None,
            Some(AuditByteDomain::InputSnapshot),
            Some(bundle.blocks_info_offset..bundle.blocks_info_end),
            &format!(
                "blocks-info {:?} compressed-input exhaustion is not established",
                bundle.header.flags.compression()
            ),
        )?;
    }
    Ok(())
}

fn record_storage_block_findings(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
) -> Result<()> {
    for (block_ordinal, block) in bundle.blocks.iter().enumerate() {
        let unknown_bits = block.flags & !0x013f;
        push_finding(
            report,
            AuditReasonCode::StorageBlockFlagSemanticsUnverified,
            None,
            None,
            None,
            None,
            &format!(
                "storage block {block_ordinal} flags 0x{:04x} are not fully verified",
                block.flags
            ),
        )?;
        if unknown_bits != 0 {
            push_finding(
                report,
                AuditReasonCode::UnknownStorageBlockFlagBits,
                None,
                None,
                None,
                None,
                &format!(
                    "storage block {block_ordinal} has unknown flag bits 0x{unknown_bits:04x}"
                ),
            )?;
        }
        if block.compression != CompressionType::None {
            let compressed_end = block
                .compressed_offset
                .checked_add(u64::from(block.compressed_size))
                .ok_or_else(|| Error::invalid_data("storage block compressed range overflowed"))?;
            push_finding(
                report,
                AuditReasonCode::CompressedInputExhaustionUnverified,
                None,
                None,
                Some(AuditByteDomain::InputSnapshot),
                Some(block.compressed_offset..compressed_end),
                &format!(
                    "storage block {block_ordinal} {:?} compressed-input exhaustion is not established",
                    block.compression
                ),
            )?;
        }
    }
    Ok(())
}

fn audit_bundle_entries(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    limits: UnityFsAuditLimits,
) -> Result<()> {
    let uncompressed_bundle_bytes = bundle.blocks.last().map_or(Ok(0_u64), |block| {
        block
            .uncompressed_offset
            .checked_add(u64::from(block.uncompressed_size))
            .ok_or_else(|| Error::invalid_data("uncompressed bundle size overflowed"))
    })?;
    inspect_bundle_entries(report, bundle, uncompressed_bundle_bytes)?;
    if uncompressed_bundle_bytes > limits.maximum_uncompressed_bundle_bytes {
        push_finding(
            report,
            AuditReasonCode::AuditBudgetExceeded,
            None,
            None,
            None,
            None,
            &format!(
                "bundle expands to {uncompressed_bundle_bytes} bytes; audit ceiling is {}",
                limits.maximum_uncompressed_bundle_bytes
            ),
        )?;
        return Ok(());
    }
    audit_serialized_entries(report, bundle, limits)
}

fn audit_serialized_entries(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    limits: UnityFsAuditLimits,
) -> Result<()> {
    let mut state = EntryAuditState {
        materialized_entry_bytes: 0,
        remaining_objects: limits.maximum_total_objects,
        block_cache: BlockDecodeCache::new(),
        block_budget: AuditBlockBudget::new(
            limits.maximum_compressed_block_bytes,
            limits.maximum_decompressed_block_bytes,
            limits.maximum_block_attempts,
            limits.maximum_block_checks,
        ),
        serialized_budget: SerializedObservationBudget::new(SerializedObservationLimits {
            metadata_bytes: limits.maximum_total_serialized_metadata_bytes,
            types: limits.maximum_total_types,
            script_types: limits.maximum_total_script_types,
            externals: limits.maximum_total_externals,
            reference_types: limits.maximum_total_reference_types,
            type_dependencies: limits.maximum_total_type_dependencies,
            type_tree_nodes: limits.maximum_total_type_tree_nodes,
            type_tree_string_buffer_bytes: limits.maximum_total_type_tree_string_buffer_bytes,
            materialized_string_bytes: limits.maximum_total_materialized_string_bytes,
            resolved_string_bytes: limits.maximum_total_resolved_string_bytes,
            allocation_bytes: limits.maximum_total_parser_allocation_bytes,
        }),
    };
    for entry_ordinal in 0..bundle.entries.len() {
        if matches!(
            audit_one_entry(report, bundle, entry_ordinal, limits, &mut state)?,
            EntryAuditControl::Stop
        ) {
            break;
        }
    }
    Ok(())
}

fn audit_one_entry(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    entry_ordinal: usize,
    limits: UnityFsAuditLimits,
    state: &mut EntryAuditState,
) -> Result<EntryAuditControl> {
    let entry = &bundle.entries[entry_ordinal];
    if state.remaining_objects == 0 || state.serialized_budget.exceeded().is_some() {
        push_finding(
            report,
            AuditReasonCode::AuditBudgetExceeded,
            Some(entry_ordinal),
            None,
            None,
            None,
            "shared serialized parser or object-table budget is exhausted before entry parsing",
        )?;
        return Ok(EntryAuditControl::Stop);
    }
    if entry.size == 0 {
        return Ok(EntryAuditControl::Continue);
    }

    let next_total = state.materialized_entry_bytes.checked_add(entry.size);
    if entry.size > limits.maximum_entry_bytes
        || next_total.is_none_or(|total| total > limits.maximum_total_entry_bytes)
    {
        push_finding(
            report,
            AuditReasonCode::AuditBudgetExceeded,
            Some(entry_ordinal),
            None,
            None,
            None,
            &format!(
                "entry size {} exceeds per-entry or cumulative materialization ceiling",
                entry.size
            ),
        )?;
        return Ok(
            if next_total.is_none_or(|total| total > limits.maximum_total_entry_bytes) {
                EntryAuditControl::Stop
            } else {
                EntryAuditControl::Continue
            },
        );
    }
    state.materialized_entry_bytes = next_total
        .ok_or_else(|| Error::invalid_data("cumulative materialized entry bytes overflowed"))?;
    push_finding(
        report,
        AuditReasonCode::BundleEntryFlagSemanticsUnverified,
        Some(entry_ordinal),
        None,
        None,
        None,
        &format!(
            "entry flags 0x{:08x} are not fully interpreted",
            entry.flags
        ),
    )?;

    let serialized_observation =
        match inspect_v22_entry(report, bundle, entry_ordinal, limits, state)? {
            EntryV22Open::Parsed(observation) => *observation,
            EntryV22Open::Skip => return Ok(EntryAuditControl::Continue),
            EntryV22Open::Stop => return Ok(EntryAuditControl::Stop),
        };
    let metadata_known_bytes_consumed = serialized_observation.metadata_known_bytes_consumed;
    let metadata_declared_bytes = serialized_observation.metadata_declared_bytes;
    let serialized = serialized_observation.file;
    record_serialized_header_findings(
        report,
        entry_ordinal,
        metadata_known_bytes_consumed,
        metadata_declared_bytes,
        &serialized,
    )?;
    let identities = project_object_table(report, entry_ordinal, &serialized)?;
    report.reserve_serialized_observation()?;
    report.serialized_v22.push(SerializedV22Observation {
        entry_ordinal,
        declared_file_bytes: serialized.header.file_size,
        metadata_known_bytes_consumed,
        metadata_declared_bytes,
        objects: identities,
    });
    Ok(EntryAuditControl::Continue)
}

fn inspect_v22_entry(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    entry_ordinal: usize,
    limits: UnityFsAuditLimits,
    state: &mut EntryAuditState,
) -> Result<EntryV22Open> {
    let entry_region = match read_v22_entry_region(report, bundle, entry_ordinal, state)? {
        EntryV22Region::Ready(region) => region,
        EntryV22Region::Skip => return Ok(EntryV22Open::Skip),
        EntryV22Region::Stop => return Ok(EntryV22Open::Stop),
    };
    match SerializedFile::open_for_observation(
        entry_region,
        SerializedOpenOptions {
            limits: observation_serialized_limits(
                limits.maximum_metadata_bytes,
                limits.maximum_objects_per_entry,
            ),
            ..SerializedOpenOptions::default()
        },
        &mut state.remaining_objects,
        state.serialized_budget.clone(),
    ) {
        Ok(Ok(observation)) => Ok(EntryV22Open::Parsed(Box::new(observation))),
        Ok(Err(denial)) => {
            push_finding(
                report,
                AuditReasonCode::AuditBudgetExceeded,
                Some(entry_ordinal),
                None,
                None,
                None,
                &denial.to_string(),
            )?;
            // Only shared exhaustion ends the audit. The per-entry ceiling
            // refuses this table alone, so later entries are still observed.
            Ok(match denial {
                ObjectTableDenial::Shared { .. } => EntryV22Open::Stop,
                ObjectTableDenial::PerEntry { .. } => EntryV22Open::Skip,
            })
        }
        Err(error) => {
            if record_shared_parser_budget_exhaustion(
                report,
                entry_ordinal,
                &state.serialized_budget,
            )? {
                return Ok(EntryV22Open::Stop);
            }
            push_error_finding(
                report,
                AuditReasonCode::SerializedParserError,
                Some(entry_ordinal),
                None,
                Some(AuditByteDomain::SerializedEntry),
                &error,
            )?;
            Ok(EntryV22Open::Skip)
        }
    }
}

fn read_v22_entry_region(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    entry_ordinal: usize,
    state: &mut EntryAuditState,
) -> Result<EntryV22Region> {
    let entry_bytes = match bundle.read_entry_for_audit(
        entry_ordinal,
        &mut state.block_cache,
        &mut state.block_budget,
    ) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            push_finding(
                report,
                AuditReasonCode::AuditBudgetExceeded,
                Some(entry_ordinal),
                None,
                None,
                None,
                "shared UnityFS block lookup or decode budget is exhausted",
            )?;
            return Ok(EntryV22Region::Stop);
        }
        Err(error) => {
            push_error_finding(
                report,
                AuditReasonCode::EntryReadError,
                Some(entry_ordinal),
                None,
                None,
                &error,
            )?;
            return Ok(EntryV22Region::Skip);
        }
    };
    let entry_region = Region::from_vec(entry_bytes);
    let mut serialized_header_reader = EndianReader::new(entry_region.cursor(), Endian::Big);
    let serialized_header = match SerializedFileHeader::read(&mut serialized_header_reader) {
        Ok(header) => header,
        Err(error) => {
            push_error_finding(
                report,
                AuditReasonCode::EntryHeaderParseError,
                Some(entry_ordinal),
                None,
                Some(AuditByteDomain::SerializedEntry),
                &error,
            )?;
            return Ok(EntryV22Region::Skip);
        }
    };
    if serialized_header.version.0 != 22 {
        push_finding(
            report,
            AuditReasonCode::EntryNotSerializedV22,
            Some(entry_ordinal),
            None,
            None,
            None,
            &format!(
                "entry header declares serialized format {}; only v22 object tables are observed",
                serialized_header.version.0
            ),
        )?;
        return Ok(EntryV22Region::Skip);
    }
    Ok(EntryV22Region::Ready(entry_region))
}

fn record_shared_parser_budget_exhaustion(
    report: &mut UnityFsAuditReport,
    entry_ordinal: usize,
    budget: &SerializedObservationBudget,
) -> Result<bool> {
    let Some((category, used, limit)) = budget.exceeded() else {
        return Ok(false);
    };
    push_finding(
        report,
        AuditReasonCode::AuditBudgetExceeded,
        Some(entry_ordinal),
        None,
        None,
        None,
        &format!(
            "shared {category} budget exhausted at {used} bytes/rows (ceiling {limit}); later entries were not parsed"
        ),
    )?;
    Ok(true)
}

fn record_serialized_header_findings(
    report: &mut UnityFsAuditReport,
    entry_ordinal: usize,
    metadata_known_bytes_consumed: u64,
    metadata_declared_bytes: u64,
    serialized: &SerializedFile,
) -> Result<()> {
    let metadata_tail_bytes = metadata_declared_bytes
        .checked_sub(metadata_known_bytes_consumed)
        .ok_or_else(|| Error::invalid_data("serialized metadata cursor exceeds its range"))?;
    if metadata_tail_bytes > 0 {
        let metadata_range = serialized.header.metadata_range()?;
        let tail_start = metadata_range
            .start
            .checked_add(metadata_known_bytes_consumed)
            .ok_or_else(|| Error::invalid_data("serialized metadata tail start overflowed"))?;
        let all_zero = range_is_all_zero(serialized.region(), tail_start, metadata_range.end)?;
        push_finding(
            report,
            AuditReasonCode::SerializedMetadataRemainder,
            Some(entry_ordinal),
            None,
            Some(AuditByteDomain::SerializedEntry),
            Some(tail_start..metadata_range.end),
            &format!(
                "{metadata_tail_bytes} metadata bytes remain after known fields; all_zero={all_zero}"
            ),
        )?;
    }
    push_finding(
        report,
        AuditReasonCode::SerializedHeaderReservedBytesUnverified,
        Some(entry_ordinal),
        None,
        Some(AuditByteDomain::SerializedEntry),
        Some(17..20),
        &format!(
            "v22 header reserved bytes {:?} are observed but not semantically verified",
            serialized.header.reserved
        ),
    )?;
    if !serialized.type_tree_enabled {
        push_finding(
            report,
            AuditReasonCode::ObjectInterpretationUnverified,
            Some(entry_ordinal),
            None,
            None,
            None,
            "serialized type trees are disabled; object payload interpretation is not established",
        )?;
    }
    Ok(())
}

/// Per-file parser ceilings used whenever a serialized file is opened under a
/// shared [`SerializedObservationBudget`]. The opt-in bounded runtime loader
/// shares these with the audit so both read a file under the same rules.
pub(crate) fn observation_serialized_limits(
    maximum_metadata_bytes: u64,
    maximum_objects_per_entry: usize,
) -> SerializedParseLimits {
    // Per-entry ceilings remain explicit here. Cumulative ceilings (metadata
    // bytes, row categories, string reservations, and estimated allocations)
    // are precharged by SerializedObservationBudget across the whole audit.
    SerializedParseLimits {
        maximum_metadata_bytes,
        maximum_types: 100_000,
        maximum_objects: maximum_objects_per_entry,
        maximum_script_types: 100_000,
        maximum_externals: 100_000,
        maximum_reference_types: 100_000,
        maximum_type_tree_nodes: 200_000,
        maximum_total_type_tree_nodes: 200_000,
        maximum_type_tree_depth: 256,
        maximum_string_buffer_bytes: 8 * 1024 * 1024,
        maximum_total_string_buffer_bytes: 8 * 1024 * 1024,
        maximum_string_bytes: 1024 * 1024,
        maximum_materialized_metadata_string_bytes: 8 * 1024 * 1024,
        maximum_resolved_type_tree_string_bytes: 8 * 1024 * 1024,
        maximum_type_dependencies: 200_000,
    }
}

fn inspect_bundle_entries(
    report: &mut UnityFsAuditReport,
    bundle: &UnityFsBundle,
    uncompressed_bundle_bytes: u64,
) -> Result<()> {
    let mut path_order = reserved_vec(report, bundle.entries.len(), "bundle entry path index")?;
    path_order.extend(0..bundle.entries.len());
    path_order.sort_unstable_by(|left, right| {
        bundle.entries[*left]
            .path
            .cmp(&bundle.entries[*right].path)
            .then_with(|| left.cmp(right))
    });
    for pair in path_order.windows(2) {
        let previous = pair[0];
        let current = pair[1];
        if bundle.entries[previous].path == bundle.entries[current].path {
            push_finding(
                report,
                AuditReasonCode::DuplicateBundleEntryPath,
                Some(current),
                None,
                None,
                None,
                &format!(
                    "entry path duplicates ordinal {previous}; names do not establish identity"
                ),
            )?;
        }
    }

    let mut range_order = reserved_vec(report, bundle.entries.len(), "bundle entry range index")?;
    range_order.extend(0..bundle.entries.len());
    range_order.sort_unstable_by_key(|index| {
        let entry = &bundle.entries[*index];
        (entry.offset, entry.size, *index)
    });
    let mut covered_until = 0_u64;
    let mut covering_ordinal = None;
    for entry_ordinal in range_order {
        let entry = &bundle.entries[entry_ordinal];
        let end = entry
            .offset
            .checked_add(entry.size)
            .ok_or_else(|| Error::invalid_data("bundle entry range overflowed during audit"))?;
        if entry.size == 0 {
            push_finding(
                report,
                AuditReasonCode::EmptyBundleEntry,
                Some(entry_ordinal),
                None,
                None,
                Some(entry.offset..end),
                "zero-length bundle entry is observed but has no payload bytes",
            )?;
            continue;
        }
        match entry.offset.cmp(&covered_until) {
            Ordering::Greater => push_finding(
                report,
                AuditReasonCode::BundleEntryUnmappedRange,
                None,
                None,
                None,
                Some(covered_until..entry.offset),
                "uncompressed bundle bytes are not assigned to an entry",
            )?,
            Ordering::Less => {
                let overlap_end = min(end, covered_until);
                push_finding(
                    report,
                    AuditReasonCode::BundleEntryRangeOverlap,
                    Some(entry_ordinal),
                    None,
                    None,
                    Some(entry.offset..overlap_end),
                    &format!(
                        "entry payload overlaps ordinal {}; entry mapping is not unique",
                        covering_ordinal.unwrap_or(entry_ordinal)
                    ),
                )?;
            }
            Ordering::Equal => {}
        }
        if end > covered_until {
            covered_until = end;
            covering_ordinal = Some(entry_ordinal);
        }
    }
    if covered_until < uncompressed_bundle_bytes {
        push_finding(
            report,
            AuditReasonCode::BundleEntryUnmappedRange,
            None,
            None,
            None,
            Some(covered_until..uncompressed_bundle_bytes),
            "trailing uncompressed bundle bytes are not assigned to an entry",
        )?;
    }
    Ok(())
}

fn project_object_table(
    report: &mut UnityFsAuditReport,
    entry_ordinal: usize,
    serialized: &SerializedFile,
) -> Result<Vec<AuditObjectIdentity>> {
    let mut identities = reserved_vec(
        report,
        serialized.objects.len(),
        "object identity observations",
    )?;
    let mut range_order = reserved_vec(
        report,
        serialized.objects.len(),
        "object payload range index",
    )?;
    let mut path_order = reserved_vec(report, serialized.objects.len(), "object Path ID index")?;
    for (object_ordinal, object) in serialized.objects.iter().enumerate() {
        let Some(type_index) = object.serialized_type_index else {
            push_finding(
                report,
                AuditReasonCode::ObjectTypeTableMismatch,
                Some(entry_ordinal),
                Some(object_ordinal),
                None,
                None,
                "v22 object has no serialized type-table index",
            )?;
            continue;
        };
        let Some(serialized_type) = serialized.types.get(type_index) else {
            push_finding(
                report,
                AuditReasonCode::ObjectTypeTableMismatch,
                Some(entry_ordinal),
                Some(object_ordinal),
                None,
                None,
                &format!("type index {type_index} is outside the parsed v22 type table"),
            )?;
            continue;
        };
        if serialized_type.class_id != object.class_id {
            push_finding(
                report,
                AuditReasonCode::ObjectTypeTableMismatch,
                Some(entry_ordinal),
                Some(object_ordinal),
                None,
                None,
                &format!(
                    "type index {type_index} maps to class ID {}, parser row reports {}",
                    serialized_type.class_id, object.class_id
                ),
            )?;
            continue;
        }
        let Some(end) = object.byte_start.checked_add(object.byte_size) else {
            push_finding(
                report,
                AuditReasonCode::ObjectPayloadRangeInvalid,
                Some(entry_ordinal),
                Some(object_ordinal),
                Some(AuditByteDomain::SerializedEntry),
                Some(object.byte_start..object.byte_start),
                "object payload range is outside the serialized entry data region",
            )?;
            continue;
        };
        if object.byte_start < serialized.header.data_offset || end > serialized.header.file_size {
            push_finding(
                report,
                AuditReasonCode::ObjectPayloadRangeInvalid,
                Some(entry_ordinal),
                Some(object_ordinal),
                Some(AuditByteDomain::SerializedEntry),
                Some(object.byte_start..end),
                "object payload range is outside the serialized entry data region",
            )?;
            continue;
        }
        identities.try_reserve(1).map_err(|error| {
            Error::invalid_data(format!("cannot grow object identity observations: {error}"))
        })?;
        identities.push(AuditObjectIdentity {
            entry_ordinal,
            object_ordinal,
            path_id: object.path_id,
            class_id: serialized_type.class_id,
            type_index,
            payload_range: object.byte_start..end,
        });
        range_order.push(object_ordinal);
        path_order.push((object.path_id, object_ordinal));
    }

    record_duplicate_path_ids(report, entry_ordinal, &mut path_order)?;
    record_object_payload_ranges(report, entry_ordinal, serialized, range_order)?;
    Ok(identities)
}

fn record_duplicate_path_ids(
    report: &mut UnityFsAuditReport,
    entry_ordinal: usize,
    path_order: &mut [(i64, usize)],
) -> Result<()> {
    path_order.sort_unstable();
    let mut start = 0_usize;
    while start < path_order.len() {
        let mut end = start + 1;
        while end < path_order.len() && path_order[end].0 == path_order[start].0 {
            end += 1;
        }
        if end - start > 1 {
            push_finding(
                report,
                AuditReasonCode::DuplicateObjectPathId,
                Some(entry_ordinal),
                Some(path_order[start + 1].1),
                None,
                None,
                &format!(
                    "Path ID {} appears in {} object rows (ordinals are retained separately)",
                    path_order[start].0,
                    end - start
                ),
            )?;
        }
        start = end;
    }
    Ok(())
}

fn record_object_payload_ranges(
    report: &mut UnityFsAuditReport,
    entry_ordinal: usize,
    serialized: &SerializedFile,
    mut range_order: Vec<usize>,
) -> Result<()> {
    range_order.sort_unstable_by_key(|object_ordinal| {
        let object = &serialized.objects[*object_ordinal];
        (object.byte_start, object.byte_size, *object_ordinal)
    });
    let mut covered_until = serialized.header.data_offset;
    let mut covering_ordinal = None;
    for object_ordinal in range_order {
        let object = &serialized.objects[object_ordinal];
        if object.byte_size == 0 {
            continue;
        }
        let end = object
            .byte_start
            .checked_add(object.byte_size)
            .ok_or_else(|| Error::invalid_data("object payload range overflowed during audit"))?;
        match object.byte_start.cmp(&covered_until) {
            Ordering::Greater => push_finding(
                report,
                AuditReasonCode::ObjectPayloadGap,
                Some(entry_ordinal),
                None,
                Some(AuditByteDomain::SerializedEntry),
                Some(covered_until..object.byte_start),
                "serialized object-data bytes are not assigned to an object payload",
            )?,
            Ordering::Less => {
                let overlap_end = min(end, covered_until);
                push_finding(
                    report,
                    AuditReasonCode::ObjectPayloadOverlap,
                    Some(entry_ordinal),
                    Some(object_ordinal),
                    Some(AuditByteDomain::SerializedEntry),
                    Some(object.byte_start..overlap_end),
                    &format!(
                        "payload overlaps object ordinal {}; both table rows are retained",
                        covering_ordinal.unwrap_or(object_ordinal)
                    ),
                )?;
            }
            Ordering::Equal => {}
        }
        if end > covered_until {
            covered_until = end;
            covering_ordinal = Some(object_ordinal);
        }
    }
    if covered_until < serialized.header.file_size {
        push_finding(
            report,
            AuditReasonCode::ObjectPayloadGap,
            Some(entry_ordinal),
            None,
            Some(AuditByteDomain::SerializedEntry),
            Some(covered_until..serialized.header.file_size),
            "trailing serialized object-data bytes are not assigned to a payload",
        )?;
    }
    Ok(())
}

fn record_opaque_bundle_range(
    report: &mut UnityFsAuditReport,
    region: &Region,
    start: u64,
    end: u64,
    detail: &str,
) -> Result<()> {
    if start < end {
        let all_zero = range_is_all_zero(region, start, end)?;
        push_finding(
            report,
            AuditReasonCode::OpaqueBundleBytes,
            None,
            None,
            Some(AuditByteDomain::InputSnapshot),
            Some(start..end),
            &format!("{detail}; all_zero={all_zero}"),
        )?;
    }
    Ok(())
}

pub(crate) fn range_is_all_zero(region: &Region, start: u64, end: u64) -> Result<bool> {
    if start > end || end > region.len() {
        return Err(Error::invalid_data(
            "audit zero-scan range is outside its snapshot",
        ));
    }
    let mut offset = start;
    let mut buffer = [0_u8; ZERO_SCAN_BYTES];
    while offset < end {
        let remaining = end - offset;
        let count = usize::try_from(remaining.min(ZERO_SCAN_BYTES as u64))
            .map_err(|_| Error::invalid_data("audit zero-scan length does not fit usize"))?;
        region.read_exact_at(offset, &mut buffer[..count])?;
        if buffer[..count].iter().any(|byte| *byte != 0) {
            return Ok(false);
        }
        offset =
            offset
                .checked_add(u64::try_from(count).map_err(|_| {
                    Error::invalid_data("audit zero-scan progress does not fit u64")
                })?)
                .ok_or_else(|| Error::invalid_data("audit zero-scan offset overflowed"))?;
    }
    Ok(true)
}

fn push_error_finding(
    report: &mut UnityFsAuditReport,
    code: AuditReasonCode,
    entry_ordinal: Option<usize>,
    object_ordinal: Option<usize>,
    byte_domain: Option<AuditByteDomain>,
    error: &Error,
) -> Result<()> {
    push_finding(
        report,
        code,
        entry_ordinal,
        object_ordinal,
        byte_domain,
        None,
        &error.to_string(),
    )
}

fn push_finding(
    report: &mut UnityFsAuditReport,
    code: AuditReasonCode,
    entry_ordinal: Option<usize>,
    object_ordinal: Option<usize>,
    byte_domain: Option<AuditByteDomain>,
    byte_range: Option<Range<u64>>,
    detail: &str,
) -> Result<()> {
    let next_count = report
        .findings
        .len()
        .checked_add(1)
        .ok_or_else(|| Error::invalid_data("audit finding count overflowed"))?;
    if next_count > report.maximum_findings {
        return Err(Error::invalid_data(
            "audit finding count exceeds its configured ceiling",
        ));
    }
    let detail_bytes = bounded_string_end(detail, MAXIMUM_FINDING_DETAIL_BYTES);
    let finding_bytes = std::mem::size_of::<AuditFinding>()
        .checked_add(detail_bytes)
        .ok_or_else(|| Error::invalid_data("audit finding byte count overflowed"))?;
    let next_finding_bytes = report
        .finding_bytes_used
        .checked_add(finding_bytes)
        .ok_or_else(|| Error::invalid_data("audit finding-byte budget overflowed"))?;
    if next_finding_bytes > report.maximum_finding_bytes {
        return Err(Error::invalid_data(format!(
            "audit finding memory budget exceeded: {next_finding_bytes} bytes over {}",
            report.maximum_finding_bytes
        )));
    }
    let bounded_detail = bounded_string(detail, detail_bytes)?;
    report.findings.try_reserve(1).map_err(|error| {
        Error::invalid_data(format!("cannot grow audit finding table: {error}"))
    })?;
    report.findings.push(AuditFinding {
        code,
        entry_ordinal,
        object_ordinal,
        byte_domain,
        byte_range,
        detail: bounded_detail,
    });
    report.finding_bytes_used = next_finding_bytes;
    Ok(())
}

fn bounded_string_end(value: &str, maximum_bytes: usize) -> usize {
    value
        .char_indices()
        .take_while(|(index, character)| index + character.len_utf8() <= maximum_bytes)
        .map(|(index, character)| index + character.len_utf8())
        .last()
        .unwrap_or(0)
}

fn bounded_string(value: &str, length: usize) -> Result<String> {
    let mut result = String::new();
    result.try_reserve_exact(length).map_err(|error| {
        Error::invalid_data(format!("cannot allocate bounded audit detail: {error}"))
    })?;
    result.push_str(&value[..length]);
    Ok(result)
}

fn reserved_vec<T>(
    report: &mut UnityFsAuditReport,
    capacity: usize,
    field: &str,
) -> Result<Vec<T>> {
    let requested_bytes = capacity
        .checked_mul(std::mem::size_of::<T>())
        .ok_or_else(|| Error::invalid_data(format!("{field} allocation size overflowed")))?;
    report.charge_index_bytes(requested_bytes)?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(capacity)
        .map_err(|error| Error::invalid_data(format!("cannot allocate {field}: {error}")))?;
    let allocated_bytes = result
        .capacity()
        .checked_mul(std::mem::size_of::<T>())
        .ok_or_else(|| Error::invalid_data(format!("{field} allocation size overflowed")))?;
    if allocated_bytes > requested_bytes {
        report.charge_index_bytes(allocated_bytes - requested_bytes)?;
    }
    Ok(result)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{
        AuditReasonCode, UnityFsAuditLimits, UnityFsAuditReport, audit_unityfs_v8_snapshot,
        push_error_finding,
    };
    use crate::bundle::BundleHeader;
    use crate::bundle::UnityFsBundle;
    use crate::endian::{Endian, EndianReader};
    use crate::loader::AssetCollection;
    use crate::serialized::SerializedFile;
    use crate::source::Region;
    use crate::{Error, Result};
    use std::io::Cursor;

    pub(crate) const TYPE_CLASS_ID: i32 = 49;

    pub(crate) fn serialized_v22(
        path_ids: &[i64],
        object_ranges: &[(i64, u32)],
        metadata_tail: &[u8],
    ) -> Vec<u8> {
        serialized_v22_with_payload_length(path_ids, object_ranges, metadata_tail, None)
    }

    pub(crate) fn serialized_v22_with_payload_length(
        path_ids: &[i64],
        object_ranges: &[(i64, u32)],
        metadata_tail: &[u8],
        payload_length_override: Option<usize>,
    ) -> Vec<u8> {
        assert_eq!(path_ids.len(), object_ranges.len());
        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        metadata.extend_from_slice(&(-2_i32).to_le_bytes());
        metadata.push(1); // type tree enabled
        metadata.extend_from_slice(&1_i32.to_le_bytes()); // type count
        metadata.extend_from_slice(&TYPE_CLASS_ID.to_le_bytes());
        metadata.push(0); // not stripped
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0x11; 16]); // old type hash
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // type tree nodes
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // type tree string buffer
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // type dependencies
        metadata.extend_from_slice(
            &i32::try_from(path_ids.len())
                .expect("test object count fits i32")
                .to_le_bytes(),
        );
        for (path_id, (offset, size)) in path_ids.iter().zip(object_ranges) {
            metadata.extend_from_slice(&path_id.to_le_bytes());
            metadata.extend_from_slice(&offset.to_le_bytes());
            metadata.extend_from_slice(&size.to_le_bytes());
            metadata.extend_from_slice(&0_i32.to_le_bytes()); // v22 type index -> table entry 0
        }
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // script types
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // externals
        metadata.extend_from_slice(&0_i32.to_le_bytes()); // reference types
        metadata.push(0); // empty user information C string
        metadata.extend_from_slice(metadata_tail);

        let data_offset = 48_usize
            .checked_add(metadata.len())
            .expect("test metadata offset fits usize");
        let maximum_payload_end = object_ranges
            .iter()
            .map(|(offset, size)| {
                usize::try_from(*offset)
                    .expect("nonnegative test offset")
                    .checked_add(usize::try_from(*size).expect("test size fits usize"))
                    .expect("test payload end fits usize")
            })
            .max()
            .unwrap_or(0);
        let payload_length = payload_length_override.unwrap_or(maximum_payload_end);
        let file_size = data_offset
            .checked_add(payload_length)
            .expect("test file size fits usize");

        let metadata_length = u32::try_from(metadata.len()).expect("test metadata size fits u32");
        let file_size_u32 = u32::try_from(file_size).expect("test file size fits u32");
        let data_offset_u32 = u32::try_from(data_offset).expect("test data offset fits u32");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&metadata_length.to_be_bytes());
        bytes.extend_from_slice(&file_size_u32.to_be_bytes());
        bytes.extend_from_slice(&22_u32.to_be_bytes());
        bytes.extend_from_slice(&data_offset_u32.to_be_bytes());
        bytes.push(0); // little-endian metadata and object data
        bytes.extend_from_slice(&[0; 3]); // reserved
        bytes.extend_from_slice(&metadata_length.to_be_bytes());
        bytes.extend_from_slice(&i64::try_from(file_size).unwrap().to_be_bytes());
        bytes.extend_from_slice(&i64::try_from(data_offset).unwrap().to_be_bytes());
        bytes.extend_from_slice(&0_i64.to_be_bytes()); // unknown v22 header word
        bytes.extend_from_slice(&metadata);
        bytes.resize(file_size, 0x5a);
        bytes
    }

    pub(crate) fn unityfs_v8(serialized_file: &[u8], blocks_info_tail: &[u8]) -> Vec<u8> {
        unityfs_v8_entries(&[("assets/data.assets", serialized_file)], blocks_info_tail)
    }

    pub(crate) fn unityfs_v8_entries(
        entries: &[(&str, &[u8])],
        blocks_info_tail: &[u8],
    ) -> Vec<u8> {
        let mut data = Vec::new();
        let mut directory = Vec::new();
        for (path, entry_bytes) in entries {
            let offset = u64::try_from(data.len()).unwrap();
            data.extend_from_slice(entry_bytes);
            directory.extend_from_slice(&offset.to_be_bytes());
            directory.extend_from_slice(&u64::try_from(entry_bytes.len()).unwrap().to_be_bytes());
            directory.extend_from_slice(&0_u32.to_be_bytes());
            directory.extend_from_slice(path.as_bytes());
            directory.push(0);
        }
        let data_length = u32::try_from(data.len()).unwrap();
        let mut blocks_info = vec![0x33; 16]; // deliberately unvalidated hash bytes
        blocks_info.extend_from_slice(&1_i32.to_be_bytes());
        blocks_info.extend_from_slice(&data_length.to_be_bytes());
        blocks_info.extend_from_slice(&data_length.to_be_bytes());
        blocks_info.extend_from_slice(&0_u16.to_be_bytes());
        blocks_info.extend_from_slice(&i32::try_from(entries.len()).unwrap().to_be_bytes());
        blocks_info.extend_from_slice(&directory);
        blocks_info.extend_from_slice(blocks_info_tail);

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&8_u32.to_be_bytes());
        bytes.extend_from_slice(b"unity-rs test\0");
        bytes.extend_from_slice(b"2022.3.62f1\0");
        let size_position = bytes.len();
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(blocks_info.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(blocks_info.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        while bytes.len() % 16 != 0 {
            bytes.push(0);
        }
        bytes.extend_from_slice(&blocks_info);
        bytes.extend_from_slice(&data);
        let total_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&total_size.to_be_bytes());
        bytes
    }

    pub(crate) fn unityfs_v8_lz4_block(
        uncompressed_size: u32,
        compressed_data: &[u8],
        entries: &[(&str, u64, u64)],
    ) -> Vec<u8> {
        let mut blocks_info = vec![0x33; 16];
        blocks_info.extend_from_slice(&1_i32.to_be_bytes());
        blocks_info.extend_from_slice(&uncompressed_size.to_be_bytes());
        blocks_info.extend_from_slice(&u32::try_from(compressed_data.len()).unwrap().to_be_bytes());
        blocks_info.extend_from_slice(&2_u16.to_be_bytes()); // LZ4 storage block
        blocks_info.extend_from_slice(&i32::try_from(entries.len()).unwrap().to_be_bytes());
        for (path, offset, size) in entries {
            blocks_info.extend_from_slice(&offset.to_be_bytes());
            blocks_info.extend_from_slice(&size.to_be_bytes());
            blocks_info.extend_from_slice(&0_u32.to_be_bytes());
            blocks_info.extend_from_slice(path.as_bytes());
            blocks_info.push(0);
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"UnityFS\0");
        bytes.extend_from_slice(&8_u32.to_be_bytes());
        bytes.extend_from_slice(b"unity-rs test\0");
        bytes.extend_from_slice(b"2022.3.62f1\0");
        let size_position = bytes.len();
        bytes.extend_from_slice(&0_i64.to_be_bytes());
        let info_size = u32::try_from(blocks_info.len()).unwrap();
        bytes.extend_from_slice(&info_size.to_be_bytes());
        bytes.extend_from_slice(&info_size.to_be_bytes());
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        while bytes.len() % 16 != 0 {
            bytes.push(0);
        }
        bytes.extend_from_slice(&blocks_info);
        bytes.extend_from_slice(compressed_data);
        let total_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&total_size.to_be_bytes());
        bytes
    }

    fn observe(file: &[u8], blocks_tail: &[u8]) -> Result<super::UnityFsAuditReport> {
        audit_unityfs_v8_snapshot(unityfs_v8(file, blocks_tail), UnityFsAuditLimits::default())
    }

    fn has_code(report: &super::UnityFsAuditReport, code: AuditReasonCode) -> bool {
        report.findings.iter().any(|finding| finding.code == code)
    }

    #[test]
    fn v22_type_index_resolves_class_id_and_records_exact_consumption() {
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let report = observe(&file, &[]).unwrap();
        let candidate = report.serialized_v22.first().unwrap();
        assert_eq!(candidate.objects.len(), 1);
        assert_eq!(candidate.objects[0].entry_ordinal, 0);
        assert_eq!(candidate.objects[0].object_ordinal, 0);
        assert_eq!(candidate.objects[0].path_id, 77);
        assert_eq!(candidate.objects[0].type_index, 0);
        assert_eq!(candidate.objects[0].class_id, TYPE_CLASS_ID);
        assert_eq!(
            candidate.objects[0].payload_range,
            (48 + candidate.metadata_declared_bytes)..(49 + candidate.metadata_declared_bytes)
        );
        assert_eq!(
            candidate.metadata_known_bytes_consumed,
            candidate.metadata_declared_bytes
        );
        assert!(has_code(
            &report,
            AuditReasonCode::SnapshotDigestNotComputed
        ));
        assert!(has_code(
            &report,
            AuditReasonCode::BundleBlocksInfoHashUnverified
        ));
        assert!(has_code(
            &report,
            AuditReasonCode::RuntimeMappingAndOutputIdentityUnverified
        ));
    }

    #[test]
    fn zero_and_nonzero_tails_remain_unknown_and_consumption_is_not_seek_length() {
        for (tail, all_zero) in [(&[0_u8][..], true), (&[0x7f_u8][..], false)] {
            let file = serialized_v22(&[77], &[(0, 1)], tail);
            let report = observe(&file, tail).unwrap();
            let blocks_tail = report
                .findings
                .iter()
                .find(|finding| finding.code == AuditReasonCode::BlocksInfoRemainder)
                .unwrap();
            assert!(blocks_tail.detail.contains(&format!("all_zero={all_zero}")));
            let metadata_tail = report
                .findings
                .iter()
                .find(|finding| finding.code == AuditReasonCode::SerializedMetadataRemainder)
                .unwrap();
            assert!(
                metadata_tail
                    .detail
                    .contains(&format!("all_zero={all_zero}"))
            );
            let candidate = report.serialized_v22.first().unwrap();
            assert!(candidate.metadata_known_bytes_consumed < candidate.metadata_declared_bytes);
        }
    }

    #[test]
    fn non_v22_entries_are_unknown_not_classified_as_resources() {
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let mut bundle = unityfs_v8(&file, &[]);
        // Change only the serialized version, leaving the root bundle valid.
        let entry_start = bundle
            .windows(file.len())
            .position(|window| window == file)
            .unwrap();
        bundle[entry_start + 8..entry_start + 12].copy_from_slice(&21_u32.to_be_bytes());
        let report = audit_unityfs_v8_snapshot(bundle, UnityFsAuditLimits::default()).unwrap();
        assert!(report.serialized_v22.is_empty());
        assert!(has_code(&report, AuditReasonCode::EntryNotSerializedV22));
    }

    #[test]
    fn unknown_bundle_flag_bits_are_reported_as_unverified() {
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let mut root = unityfs_v8(&file, &[]);
        let mut reader = EndianReader::new(Cursor::new(root.as_slice()), Endian::Big);
        BundleHeader::read(&mut reader).unwrap();
        let flags_offset = usize::try_from(reader.position().unwrap() + 16).unwrap();
        root[flags_offset..flags_offset + 4].copy_from_slice(&0x0000_4000_u32.to_be_bytes());

        let report = audit_unityfs_v8_snapshot(root, UnityFsAuditLimits::default()).unwrap();
        assert!(has_code(&report, AuditReasonCode::UnknownBundleFlagBits));
        assert!(has_code(
            &report,
            AuditReasonCode::BundleFlagSemanticsUnverified
        ));
    }

    #[test]
    fn duplicate_path_ids_are_retained_as_rows_and_legacy_loading_still_rejects_them() {
        let file = serialized_v22(&[77, 77], &[(0, 1), (1, 1)], &[]);
        let report = observe(&file, &[]).unwrap();
        let candidate = report.serialized_v22.first().unwrap();
        assert_eq!(candidate.objects.len(), 2);
        assert_eq!(candidate.objects[0].object_ordinal, 0);
        assert_eq!(candidate.objects[1].object_ordinal, 1);
        assert!(has_code(&report, AuditReasonCode::DuplicateObjectPathId));
        assert!(matches!(
            SerializedFile::open(Region::from_vec(file.clone())),
            Err(Error::InvalidData(message)) if message.contains("duplicate Path ID")
        ));

        let root = Region::from_vec(unityfs_v8(&file, &[]));
        assert!(matches!(
            AssetCollection::load("duplicate.bundle", root),
            Err(Error::InvalidData(message)) if message.contains("duplicate Path ID")
        ));

        let next = serialized_v22(&[88], &[(0, 1)], &[]);
        let root = unityfs_v8_entries(
            &[
                ("assets/duplicate.assets", &file),
                ("assets/next.assets", &next),
            ],
            &[],
        );
        let limits = UnityFsAuditLimits {
            maximum_total_objects: 2,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(root, limits).unwrap();
        assert_eq!(report.serialized_v22[0].objects.len(), 2);
        assert!(report.findings.iter().any(|finding| {
            finding.code == AuditReasonCode::DuplicateObjectPathId
                && finding.entry_ordinal == Some(0)
        }));
        assert!(report.findings.iter().any(|finding| {
            finding.code == AuditReasonCode::AuditBudgetExceeded && finding.entry_ordinal == Some(1)
        }));
    }

    #[test]
    fn a_single_block_over_the_stream_limit_is_a_budget_finding() {
        let file = serialized_v22(&[1], &[(0, 1)], &[]);
        let root = unityfs_v8(&file, &[]);
        let limits = UnityFsAuditLimits {
            maximum_uncompressed_bundle_bytes: u64::try_from(file.len()).unwrap() - 1,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(root, limits).unwrap();
        assert!(has_code(&report, AuditReasonCode::AuditBudgetExceeded));
        assert!(!has_code(&report, AuditReasonCode::BundleParserError));
    }

    #[test]
    fn object_budget_findings_name_the_limit_that_refused_the_table() {
        let two = serialized_v22(&[1, 2], &[(0, 1), (1, 1)], &[]);
        let one = serialized_v22(&[3], &[(0, 1)], &[]);
        let entries = [
            ("assets/two.assets", &two[..]),
            ("assets/one.assets", &one[..]),
        ];

        // The per-entry ceiling refuses only the table it applies to; the
        // shared budget has rows left, so the next entry is still observed.
        let per_entry = UnityFsAuditLimits {
            maximum_objects_per_entry: 1,
            maximum_total_objects: 10,
            ..UnityFsAuditLimits::default()
        };
        let report =
            audit_unityfs_v8_snapshot(unityfs_v8_entries(&entries, &[]), per_entry).unwrap();
        let denial = report
            .findings
            .iter()
            .find(|finding| finding.code == AuditReasonCode::AuditBudgetExceeded)
            .unwrap();
        assert_eq!(denial.entry_ordinal, Some(0));
        assert!(
            denial.detail.contains("per-entry ceiling is 1"),
            "{}",
            denial.detail
        );
        assert_eq!(report.serialized_v22.len(), 1);
        assert_eq!(report.serialized_v22[0].entry_ordinal, 1);

        // A shared shortfall still stops the audit and names the shared budget.
        let shared = UnityFsAuditLimits {
            maximum_objects_per_entry: 1,
            maximum_total_objects: 1,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(unityfs_v8_entries(&entries, &[]), shared).unwrap();
        let denial = report
            .findings
            .iter()
            .find(|finding| finding.code == AuditReasonCode::AuditBudgetExceeded)
            .unwrap();
        assert_eq!(denial.entry_ordinal, Some(0));
        assert!(
            denial.detail.contains("shared object budget has 1 left"),
            "{}",
            denial.detail
        );
        assert!(report.serialized_v22.is_empty());
    }

    #[test]
    fn serialized_observation_reservations_charge_allocated_capacity() {
        let mut report = UnityFsAuditReport::new(0, UnityFsAuditLimits::default());
        let element = std::mem::size_of::<super::SerializedV22Observation>();
        for _ in 0..9 {
            report.reserve_serialized_observation().unwrap();
            report.serialized_v22.push(super::SerializedV22Observation {
                entry_ordinal: 0,
                declared_file_bytes: 0,
                metadata_known_bytes_consumed: 0,
                metadata_declared_bytes: 0,
                objects: Vec::new(),
            });
            assert_eq!(
                report.index_bytes_used,
                report.serialized_v22.capacity() * element,
                "the index budget covers exactly the capacity allocated"
            );
        }

        // Growth that the budget cannot cover fails before any allocation.
        let mut tight = UnityFsAuditReport::new(
            0,
            UnityFsAuditLimits {
                maximum_index_bytes: element,
                ..UnityFsAuditLimits::default()
            },
        );
        let error = tight.reserve_serialized_observation().unwrap_err();
        assert!(error.to_string().contains("index allocation budget"));
        assert_eq!(
            tight.serialized_v22.capacity(),
            0,
            "nothing is allocated unpaid"
        );
        assert_eq!(tight.index_bytes_used, 0);
    }

    #[test]
    fn duplicate_ranges_gaps_and_out_of_bounds_are_reported_or_rejected() {
        let overlapping = serialized_v22(&[1, 2], &[(0, 2), (1, 2)], &[]);
        let report = observe(&overlapping, &[]).unwrap();
        assert!(has_code(&report, AuditReasonCode::ObjectPayloadOverlap));

        let gap = serialized_v22(&[1, 2], &[(0, 1), (2, 1)], &[]);
        let report = observe(&gap, &[]).unwrap();
        assert!(has_code(&report, AuditReasonCode::ObjectPayloadGap));

        let out_of_bounds = serialized_v22_with_payload_length(&[1], &[(1, 2)], &[], Some(2));
        let report = observe(&out_of_bounds, &[]).unwrap();
        assert!(report.serialized_v22.is_empty());
        assert!(report.findings.iter().any(|finding| {
            finding.code == AuditReasonCode::SerializedParserError
                && finding.detail.contains("exceeds object-data end")
        }));
    }

    #[test]
    fn budget_limits_and_malformed_root_are_explicit_findings() {
        let too_small = UnityFsAuditLimits {
            maximum_snapshot_bytes: 1,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(vec![0; 2], too_small).unwrap();
        assert!(has_code(&report, AuditReasonCode::AuditBudgetExceeded));
        assert!(report.serialized_v22.is_empty());

        let malformed =
            audit_unityfs_v8_snapshot(b"UnityFS".to_vec(), UnityFsAuditLimits::default()).unwrap();
        assert!(has_code(&malformed, AuditReasonCode::RootHeaderParseError));
        assert!(malformed.serialized_v22.is_empty());
    }

    #[test]
    fn shared_zero_object_budget_stops_before_reading_or_parsing_an_entry() {
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let limits = UnityFsAuditLimits {
            maximum_total_objects: 0,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(unityfs_v8(&file, &[]), limits).unwrap();
        assert!(report.serialized_v22.is_empty());
        assert!(has_code(&report, AuditReasonCode::AuditBudgetExceeded));
        assert!(!has_code(&report, AuditReasonCode::EntryReadError));
        assert!(!has_code(&report, AuditReasonCode::SerializedParserError));
    }

    #[test]
    fn shared_serialized_parser_budget_reports_and_stops_before_later_entries() {
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let root = unityfs_v8_entries(
            &[
                ("assets/first.assets", &file),
                ("assets/second.assets", &file),
            ],
            &[],
        );
        let report = audit_unityfs_v8_snapshot(
            root,
            UnityFsAuditLimits {
                maximum_total_types: 1,
                ..UnityFsAuditLimits::default()
            },
        )
        .unwrap();

        assert_eq!(report.serialized_v22.len(), 1);
        assert_eq!(report.serialized_v22[0].entry_ordinal, 0);
        let budget = report
            .findings
            .iter()
            .find(|finding| finding.code == AuditReasonCode::AuditBudgetExceeded)
            .unwrap();
        assert_eq!(budget.entry_ordinal, Some(1));
        assert!(budget.detail.contains("shared serialized types budget"));
        assert!(
            !report
                .serialized_v22
                .iter()
                .any(|entry| entry.entry_ordinal == 1)
        );
    }

    #[test]
    fn failed_object_table_parse_spends_declared_rows_before_next_entry() {
        let failing = serialized_v22_with_payload_length(&[1, 2], &[(0, 1), (1, 2)], &[], Some(2));
        let following = serialized_v22(&[3], &[(0, 1)], &[]);
        let root = unityfs_v8_entries(
            &[
                ("assets/budget-failure.assets", &failing),
                ("assets/next.assets", &following),
            ],
            &[],
        );
        let limits = UnityFsAuditLimits {
            maximum_total_objects: 2,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(root, limits).unwrap();
        assert!(report.serialized_v22.is_empty());
        assert!(report.findings.iter().any(|finding| {
            finding.code == AuditReasonCode::SerializedParserError
                && finding.entry_ordinal == Some(0)
        }));
        assert!(report.findings.iter().any(|finding| {
            finding.code == AuditReasonCode::AuditBudgetExceeded && finding.entry_ordinal == Some(1)
        }));
    }

    #[test]
    fn empty_entries_skip_block_lookup_and_zero_lookup_budget_blocks_nonempty_entries() {
        let empty_root = unityfs_v8_entries(&[("assets/empty.assets", &[])], &[]);
        let no_lookup = UnityFsAuditLimits {
            maximum_block_checks: 0,
            ..UnityFsAuditLimits::default()
        };
        let empty_report = audit_unityfs_v8_snapshot(empty_root, no_lookup).unwrap();
        assert!(has_code(&empty_report, AuditReasonCode::EmptyBundleEntry));
        assert!(!has_code(
            &empty_report,
            AuditReasonCode::AuditBudgetExceeded
        ));
        assert!(!has_code(
            &empty_report,
            AuditReasonCode::EntryHeaderParseError
        ));

        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let blocked = audit_unityfs_v8_snapshot(unityfs_v8(&file, &[]), no_lookup).unwrap();
        assert!(blocked.serialized_v22.is_empty());
        assert!(has_code(&blocked, AuditReasonCode::AuditBudgetExceeded));
        assert!(!has_code(&blocked, AuditReasonCode::EntryReadError));
    }

    #[test]
    fn large_failed_lz4_block_is_budgeted_before_decoder_allocation() {
        let root = unityfs_v8_lz4_block(
            256 * 1024 * 1024,
            &[0],
            &[
                ("assets/first.assets", 0, 1),
                ("assets/second.assets", 1, 1),
            ],
        );
        let limits = UnityFsAuditLimits {
            maximum_decompressed_block_bytes: 0,
            ..UnityFsAuditLimits::default()
        };
        let report = audit_unityfs_v8_snapshot(root, limits).unwrap();
        assert!(report.serialized_v22.is_empty());
        assert!(
            report.findings.iter().any(|finding| {
                finding.code == AuditReasonCode::AuditBudgetExceeded
                    && finding.entry_ordinal == Some(0)
            }),
            "{:#?}",
            report.findings
        );
        assert!(!has_code(&report, AuditReasonCode::EntryReadError));
        assert!(!has_code(&report, AuditReasonCode::EntryHeaderParseError));
    }

    #[test]
    fn finding_and_index_budgets_fail_closed_without_suppression() {
        let count_limited = UnityFsAuditLimits {
            maximum_findings: 1,
            ..UnityFsAuditLimits::default()
        };
        let count_error = audit_unityfs_v8_snapshot(b"bad".to_vec(), count_limited).unwrap_err();
        assert!(count_error.to_string().contains("finding count"));

        let detail_limited = UnityFsAuditLimits {
            maximum_finding_bytes: 0,
            ..UnityFsAuditLimits::default()
        };
        let detail_error = audit_unityfs_v8_snapshot(b"bad".to_vec(), detail_limited).unwrap_err();
        assert!(detail_error.to_string().contains("finding memory budget"));

        let index_limited = UnityFsAuditLimits {
            maximum_index_bytes: 0,
            ..UnityFsAuditLimits::default()
        };
        let file = serialized_v22(&[77], &[(0, 1)], &[]);
        let index_error =
            audit_unityfs_v8_snapshot(unityfs_v8(&file, &[]), index_limited).unwrap_err();
        assert!(index_error.to_string().contains("index allocation budget"));
    }

    #[test]
    fn parser_error_text_is_not_used_to_infer_budget_classification() {
        let mut report = UnityFsAuditReport::new(0, UnityFsAuditLimits::default());
        push_error_finding(
            &mut report,
            AuditReasonCode::SerializedParserError,
            Some(0),
            None,
            None,
            &Error::invalid_data("malformed field from path assets/budget-limits.assets"),
        )
        .unwrap();
        assert_eq!(
            report.findings[0].code,
            AuditReasonCode::SerializedParserError
        );
    }

    #[test]
    fn observation_is_opt_in_and_does_not_change_default_loader_behavior() {
        let mut file = serialized_v22(&[77], &[(0, 1)], &[]);
        let class_id_offset = 48 + b"2022.3.62f1\0".len() + 4 + 1 + 4; // version, platform, tree flag, count
        file[class_id_offset..class_id_offset + 4].copy_from_slice(&4_i32.to_le_bytes());
        assert!(SerializedFile::open(Region::from_vec(file.clone())).is_ok());
        let root = Region::from_vec(unityfs_v8(&file, &[]));
        let loaded = AssetCollection::load("normal.bundle", root);
        assert!(
            loaded.is_ok(),
            "{}",
            loaded
                .err()
                .map_or_else(String::new, |error| error.to_string())
        );
    }

    #[test]
    fn actual_blocks_info_consumption_is_bounded_and_reports_tail() {
        let file = serialized_v22(&[1], &[(0, 1)], &[]);
        let root = Region::from_vec(unityfs_v8(&file, &[0]));
        let bundle = UnityFsBundle::open(&root).unwrap();
        assert_eq!(bundle.blocks_info_observation.remaining_bytes, 1);
        assert_eq!(
            bundle.blocks_info_observation.known_bytes_consumed + 1,
            bundle.blocks_info_observation.declared_bytes
        );
        // Only the audit open scans the suffix; an ordinary open skips it.
        assert!(!bundle.blocks_info_observation.remainder_is_all_zero);
        let audited =
            UnityFsBundle::open_for_audit(&root, crate::bundle::BundleOpenOptions::default())
                .unwrap();
        assert_eq!(
            audited.blocks_info_observation,
            crate::bundle::BlocksInfoObservation {
                remainder_is_all_zero: true,
                ..bundle.blocks_info_observation
            }
        );
    }
}
