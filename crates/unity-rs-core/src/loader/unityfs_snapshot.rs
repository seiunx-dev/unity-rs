//! Opt-in, bounded loading of one owned immutable `UnityFS` v8 root snapshot.
//!
//! [`AssetCollection::load_unityfs_v8_snapshot`] runs the same loader as the
//! ordinary `load*` entry points, with three additions that exist only on this
//! path:
//!
//! * a fail-closed [`UnityFsRuntimeBudget`] that bounds block lookups and
//!   decodes, entry materialization, cross-file serialized parsing and the
//!   post-load indexing work, charged before the work it pays for and never
//!   refunded;
//! * verification of the caller's expected SHA-256 against the exact owned
//!   bytes that are then parsed; and
//! * a companion mapping from each root `UnityFS` entry ordinal to the place
//!   the real loader appended that entry, captured at the real enqueue and the
//!   real append and returned inside the immutable [`UnityFsSnapshotLoad`].
//!
//! The ordinary loader never receives a budget or a recorder, so its behavior
//! is unchanged. Nested or wrapped inputs (a bundle, web file, gzip, Brotli or
//! zip inside the root or an entry) are rejected. There is no failure policy
//! to choose: the equivalent of [`LoadFailurePolicy::Abort`] always applies,
//! so any failure discards the whole partial load together with its mapping,
//! and `SkipInput` cannot be requested.
//!
//! # What this does not establish
//!
//! The mapping says only where each root entry was appended. It does not
//! resolve resources to the serialized files that reference them, interpret
//! serialized externals, use `AssetBundle.dependencies`, or assert that the
//! bundle, any object, or any `AnimationClip` set is complete. An entry
//! ordinal is not a `file_index`, and neither entry paths nor names are
//! identities: duplicate paths and identical payloads are loaded as distinct
//! entries with distinct positions.

use std::cell::RefCell;
use std::error::Error as StdError;
use std::fmt;

use super::{
    AssetCollection, AssetLoadBudget, AssetLoadLimits, DEFAULT_MAXIMUM_LOAD_PATH_BYTES,
    DEFAULT_MAXIMUM_TOTAL_LOAD_PATH_BYTES, LoadFailurePolicy, LoadPath, PendingInput,
    RootLoadSettings, detect_region,
};
use crate::bundle::{
    AuditBlockBudget, BlockDecodeCache, BundleHeader, BundleParseLimits, CompressionType,
    UnityFsBundle,
};
use crate::endian::{Endian, EndianReader};
use crate::file_type::{FileDetection, FileType, HEADER_SCAN_LENGTH, embedded_unity_fs_v8_offset};
use crate::serialized::{
    SerializedFile, SerializedObservationBudget, SerializedObservationLimits, SerializedOpenOptions,
};
use crate::sha256::sha256;
use crate::source::Region;
use crate::unity_cn::ARCHIVE_ENCRYPTED_FLAG;
use crate::unity_version::UnityVersion;
use crate::unityfs_audit::{UnityFsAuditLimits, observation_serialized_limits};
use crate::{Error, Result};

/// Fail-closed work budget for [`AssetCollection::load_unityfs_v8_snapshot`].
///
/// Every field named like a [`UnityFsAuditLimits`] field starts at that field's
/// default, and every field is clamped to those defaults, so a caller can
/// lower a limit but cannot raise one. The `maximum_post_load_*` fields have
/// no audit counterpart; their defaults are documented on each field. All
/// limits are charged before the bounded work they pay for and are never
/// refunded when a parse fails. Allocation figures are conservative logical
/// reservations, not process memory.
///
/// Limits on the bundle's own block, entry and metadata structure
/// (`maximum_blocks`, `maximum_entries`, `maximum_metadata_bytes`) are enforced
/// while the bundle header is parsed and surface as
/// [`UnityFsSnapshotError::Load`], like the same limits in the ordinary loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnityFsRuntimeBudget {
    /// Maximum owned root snapshot size.
    pub maximum_snapshot_bytes: u64,
    /// Maximum total uncompressed storage-block stream size.
    pub maximum_uncompressed_bundle_bytes: u64,
    /// Maximum bytes materialized from one `UnityFS` entry.
    pub maximum_entry_bytes: u64,
    /// Maximum cumulative entry bytes materialized across the load.
    pub maximum_total_entry_bytes: u64,
    /// Maximum metadata bytes parsed from the bundle or one serialized entry.
    pub maximum_metadata_bytes: u64,
    /// Maximum storage blocks parsed from the root bundle.
    pub maximum_blocks: usize,
    /// Maximum entries parsed from the root bundle.
    pub maximum_entries: usize,
    /// Maximum object-table rows parsed from one serialized entry.
    pub maximum_objects_per_entry: usize,
    /// Maximum object-table rows attempted across all serialized entries.
    pub maximum_total_objects: usize,
    /// Maximum cumulative serialized metadata bytes across entries.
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
    /// Maximum cumulative compressed bytes read for block decode attempts.
    pub maximum_compressed_block_bytes: u64,
    /// Maximum cumulative declared decompressed bytes for block attempts.
    pub maximum_decompressed_block_bytes: u64,
    /// Maximum block read or decompression attempts, repeats included.
    pub maximum_block_attempts: usize,
    /// Maximum interval-search and intersecting-block checks across entries.
    pub maximum_block_checks: usize,
    /// Maximum cumulative declared bytes of every loaded object, charged in
    /// full before post-load indexing may read any object payload. Reads
    /// cannot leave an object's declared range, so this bounds the payload
    /// bytes post-load work can touch, including through overlapping objects.
    /// Defaults to the audit's cumulative entry-byte ceiling (256 MiB).
    pub maximum_post_load_object_bytes: u64,
    /// Maximum `AssetBundle` and `ResourceManager` container reference
    /// assignments made while indexing. Defaults to 1,000,000.
    pub maximum_post_load_container_assignments: usize,
    /// Maximum object-name assignments made while indexing. Defaults to the
    /// ordinary loader's 1,000,000.
    pub maximum_post_load_name_assignments: usize,
    /// Maximum cumulative object-name string bytes retained while indexing.
    /// Defaults to the audit's 32 MiB materialized-string ceiling.
    pub maximum_post_load_name_bytes: usize,
    /// Maximum logical bytes retained by the object-metadata index. Defaults
    /// to the audit's 256 MiB parser-allocation ceiling.
    pub maximum_post_load_index_bytes: usize,
    /// Maximum `SpriteAtlas` index entries, one per readable atlas plus one
    /// per resolved packed-Sprite assignment. Independent of the object-row
    /// limits, because one Sprite packed by several atlases needs an entry
    /// per atlas. Defaults to the ordinary loader's 10,000,000.
    pub maximum_post_load_sprite_atlas_entries: usize,
}

impl Default for UnityFsRuntimeBudget {
    fn default() -> Self {
        let audit = UnityFsAuditLimits::default();
        Self {
            maximum_snapshot_bytes: audit.maximum_snapshot_bytes,
            maximum_uncompressed_bundle_bytes: audit.maximum_uncompressed_bundle_bytes,
            maximum_entry_bytes: audit.maximum_entry_bytes,
            maximum_total_entry_bytes: audit.maximum_total_entry_bytes,
            maximum_metadata_bytes: audit.maximum_metadata_bytes,
            maximum_blocks: audit.maximum_blocks,
            maximum_entries: audit.maximum_entries,
            maximum_objects_per_entry: audit.maximum_objects_per_entry,
            maximum_total_objects: audit.maximum_total_objects,
            maximum_total_serialized_metadata_bytes: audit.maximum_total_serialized_metadata_bytes,
            maximum_total_types: audit.maximum_total_types,
            maximum_total_script_types: audit.maximum_total_script_types,
            maximum_total_externals: audit.maximum_total_externals,
            maximum_total_reference_types: audit.maximum_total_reference_types,
            maximum_total_type_dependencies: audit.maximum_total_type_dependencies,
            maximum_total_type_tree_nodes: audit.maximum_total_type_tree_nodes,
            maximum_total_type_tree_string_buffer_bytes: audit
                .maximum_total_type_tree_string_buffer_bytes,
            maximum_total_materialized_string_bytes: audit.maximum_total_materialized_string_bytes,
            maximum_total_resolved_string_bytes: audit.maximum_total_resolved_string_bytes,
            maximum_total_parser_allocation_bytes: audit.maximum_total_parser_allocation_bytes,
            maximum_compressed_block_bytes: audit.maximum_compressed_block_bytes,
            maximum_decompressed_block_bytes: audit.maximum_decompressed_block_bytes,
            maximum_block_attempts: audit.maximum_block_attempts,
            maximum_block_checks: audit.maximum_block_checks,
            maximum_post_load_object_bytes: audit.maximum_total_entry_bytes,
            maximum_post_load_container_assignments: 1_000_000,
            maximum_post_load_name_assignments: 1_000_000,
            maximum_post_load_name_bytes: audit.maximum_total_materialized_string_bytes,
            maximum_post_load_index_bytes: 256 * 1024 * 1024,
            maximum_post_load_sprite_atlas_entries: AssetLoadLimits::default()
                .maximum_sprite_atlas_index_entries,
        }
    }
}

impl UnityFsRuntimeBudget {
    /// Lowers every field to at most its default; the defaults are the ceiling.
    fn hard_clamped(self) -> Self {
        let ceiling = Self::default();
        Self {
            maximum_snapshot_bytes: self
                .maximum_snapshot_bytes
                .min(ceiling.maximum_snapshot_bytes),
            maximum_uncompressed_bundle_bytes: self
                .maximum_uncompressed_bundle_bytes
                .min(ceiling.maximum_uncompressed_bundle_bytes),
            maximum_entry_bytes: self.maximum_entry_bytes.min(ceiling.maximum_entry_bytes),
            maximum_total_entry_bytes: self
                .maximum_total_entry_bytes
                .min(ceiling.maximum_total_entry_bytes),
            maximum_metadata_bytes: self
                .maximum_metadata_bytes
                .min(ceiling.maximum_metadata_bytes),
            maximum_blocks: self.maximum_blocks.min(ceiling.maximum_blocks),
            maximum_entries: self.maximum_entries.min(ceiling.maximum_entries),
            maximum_objects_per_entry: self
                .maximum_objects_per_entry
                .min(ceiling.maximum_objects_per_entry),
            maximum_total_objects: self
                .maximum_total_objects
                .min(ceiling.maximum_total_objects),
            maximum_total_serialized_metadata_bytes: self
                .maximum_total_serialized_metadata_bytes
                .min(ceiling.maximum_total_serialized_metadata_bytes),
            maximum_total_types: self.maximum_total_types.min(ceiling.maximum_total_types),
            maximum_total_script_types: self
                .maximum_total_script_types
                .min(ceiling.maximum_total_script_types),
            maximum_total_externals: self
                .maximum_total_externals
                .min(ceiling.maximum_total_externals),
            maximum_total_reference_types: self
                .maximum_total_reference_types
                .min(ceiling.maximum_total_reference_types),
            maximum_total_type_dependencies: self
                .maximum_total_type_dependencies
                .min(ceiling.maximum_total_type_dependencies),
            maximum_total_type_tree_nodes: self
                .maximum_total_type_tree_nodes
                .min(ceiling.maximum_total_type_tree_nodes),
            maximum_total_type_tree_string_buffer_bytes: self
                .maximum_total_type_tree_string_buffer_bytes
                .min(ceiling.maximum_total_type_tree_string_buffer_bytes),
            maximum_total_materialized_string_bytes: self
                .maximum_total_materialized_string_bytes
                .min(ceiling.maximum_total_materialized_string_bytes),
            maximum_total_resolved_string_bytes: self
                .maximum_total_resolved_string_bytes
                .min(ceiling.maximum_total_resolved_string_bytes),
            maximum_total_parser_allocation_bytes: self
                .maximum_total_parser_allocation_bytes
                .min(ceiling.maximum_total_parser_allocation_bytes),
            maximum_compressed_block_bytes: self
                .maximum_compressed_block_bytes
                .min(ceiling.maximum_compressed_block_bytes),
            maximum_decompressed_block_bytes: self
                .maximum_decompressed_block_bytes
                .min(ceiling.maximum_decompressed_block_bytes),
            maximum_block_attempts: self
                .maximum_block_attempts
                .min(ceiling.maximum_block_attempts),
            maximum_block_checks: self.maximum_block_checks.min(ceiling.maximum_block_checks),
            maximum_post_load_object_bytes: self
                .maximum_post_load_object_bytes
                .min(ceiling.maximum_post_load_object_bytes),
            maximum_post_load_container_assignments: self
                .maximum_post_load_container_assignments
                .min(ceiling.maximum_post_load_container_assignments),
            maximum_post_load_name_assignments: self
                .maximum_post_load_name_assignments
                .min(ceiling.maximum_post_load_name_assignments),
            maximum_post_load_name_bytes: self
                .maximum_post_load_name_bytes
                .min(ceiling.maximum_post_load_name_bytes),
            maximum_post_load_index_bytes: self
                .maximum_post_load_index_bytes
                .min(ceiling.maximum_post_load_index_bytes),
            maximum_post_load_sprite_atlas_entries: self
                .maximum_post_load_sprite_atlas_entries
                .min(ceiling.maximum_post_load_sprite_atlas_entries),
        }
    }

    /// Ordinary-loader limits for the shared traversal, derived from this
    /// budget so the real loader's own checks agree with the ledger.
    fn asset_load_limits(&self) -> AssetLoadLimits {
        AssetLoadLimits {
            maximum_input_files: 1,
            maximum_input_directories: 0,
            maximum_directory_entries: 0,
            // The root is depth 0; its entries are depth 1 and may not nest.
            maximum_nesting_depth: 1,
            maximum_discovered_files: self.maximum_entries.saturating_add(1),
            maximum_expanded_bytes: self.maximum_total_entry_bytes,
            maximum_single_entry_bytes: self.maximum_entry_bytes,
            maximum_path_bytes: DEFAULT_MAXIMUM_LOAD_PATH_BYTES,
            maximum_total_path_bytes: DEFAULT_MAXIMUM_TOTAL_LOAD_PATH_BYTES,
            maximum_diagnostic_bytes: 0,
            maximum_container_assignments: self.maximum_post_load_container_assignments,
            maximum_object_name_assignments: self.maximum_post_load_name_assignments,
            maximum_total_object_name_bytes: self.maximum_post_load_name_bytes,
            maximum_object_metadata_entries: self.maximum_total_objects,
            maximum_object_metadata_index_bytes: self.maximum_post_load_index_bytes,
            maximum_reference_index_entries: self
                .maximum_entries
                .saturating_add(self.maximum_total_objects),
            maximum_resource_index_entries: self.maximum_entries.saturating_mul(2),
            maximum_sprite_atlas_index_entries: self.maximum_post_load_sprite_atlas_entries,
            ..AssetLoadLimits::default()
        }
    }

    fn observation_limits(&self) -> SerializedObservationLimits {
        SerializedObservationLimits {
            metadata_bytes: self.maximum_total_serialized_metadata_bytes,
            types: self.maximum_total_types,
            script_types: self.maximum_total_script_types,
            externals: self.maximum_total_externals,
            reference_types: self.maximum_total_reference_types,
            type_dependencies: self.maximum_total_type_dependencies,
            type_tree_nodes: self.maximum_total_type_tree_nodes,
            type_tree_string_buffer_bytes: self.maximum_total_type_tree_string_buffer_bytes,
            materialized_string_bytes: self.maximum_total_materialized_string_bytes,
            resolved_string_bytes: self.maximum_total_resolved_string_bytes,
            allocation_bytes: self.maximum_total_parser_allocation_bytes,
        }
    }
}

/// How one snapshot load is performed. There is deliberately no failure
/// policy, Oodle decoder or `UnityCN` key: every failure aborts the load, and
/// blocks that need a caller-supplied decoder are refused.
#[derive(Debug, Clone, Default)]
pub struct UnityFsRuntimeOptions {
    /// Work budget; each field is clamped to its default.
    pub budget: UnityFsRuntimeBudget,
    /// Unity version used where a serialized file's own version is stripped,
    /// exactly as `AssetLoadOptions::unity_version_override` is used by the
    /// ordinary loader. Caller-supplied data; `None` keeps the file's own
    /// version or the bundle revision.
    pub unity_version_override: Option<UnityVersion>,
    /// Reject classes whose standard-Unity version is above the verified
    /// ceiling instead of attempting the newest known layout.
    pub strict_unity_versions: bool,
}

/// Which budget a [`UnityFsSnapshotError::BudgetExceeded`] refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnityFsBudgetCategory {
    /// The owned snapshot is larger than `maximum_snapshot_bytes`.
    SnapshotBytes,
    /// The declared uncompressed block stream is too large.
    UncompressedBundleBytes,
    /// One entry is larger than `maximum_entry_bytes`.
    EntryBytes,
    /// Cumulative entry bytes exceed `maximum_total_entry_bytes`.
    TotalEntryBytes,
    /// A serialized object table exceeds the per-entry or shared object budget.
    Objects,
    /// Block lookups, decodes, or their byte totals exceed the shared budget.
    BlockWork,
    /// A shared serialized-parser category is exhausted.
    SerializedParserWork,
    /// Loaded objects declare more payload bytes than the post-load budget.
    PostLoadObjectBytes,
}

/// Why an input shape is refused rather than loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnityFsUnsupportedInput {
    /// The root is a bundle, but not `UnityFS` format version 8.
    RootNotUnityFsV8 { signature: String, version: u32 },
    /// The root is a serialized file or an opaque resource, not a bundle.
    RootNotBundle { file_type: FileType },
    /// The root is gzip, Brotli, a web file, a zip, or a bundle embedded at a
    /// nonzero offset rather than a plain `UnityFS` bundle starting at byte
    /// zero.
    WrappedOrEmbeddedRoot { file_type: FileType },
    /// An entry is itself a container (bundle, web file, gzip, Brotli or
    /// zip). Nested inputs have no proven budget or rollback semantics yet.
    ///
    /// "Container" means what the loader's file detection would open as one:
    /// a signature at offset zero, or an embedded `UnityFS` header within the
    /// detection window (for v8 too, which ordinary detection does not
    /// recognize there). Bytes past that window are never interpreted as a
    /// container by any loader path; they stay opaque resource or object
    /// payload, so they are not refused.
    NestedContainer {
        entry_ordinal: Option<usize>,
        file_type: FileType,
    },
}

impl fmt::Display for UnityFsUnsupportedInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootNotUnityFsV8 { signature, version } => write!(
                formatter,
                "root is {signature:?} version {version}, not UnityFS version 8"
            ),
            Self::RootNotBundle { file_type } => {
                write!(formatter, "root is a {file_type}, not a UnityFS bundle")
            }
            Self::WrappedOrEmbeddedRoot { file_type } => write!(
                formatter,
                "root is a wrapped or embedded {file_type}, not a plain UnityFS bundle at offset zero"
            ),
            Self::NestedContainer {
                entry_ordinal,
                file_type,
            } => write!(
                formatter,
                "root entry {entry_ordinal:?} is a nested {file_type} container"
            ),
        }
    }
}

/// Failure of [`AssetCollection::load_unityfs_v8_snapshot`]. No partial
/// collection or mapping is ever returned alongside an error.
#[derive(Debug)]
pub enum UnityFsSnapshotError {
    /// The SHA-256 of the owned bytes differs from the expected digest. Nothing
    /// was parsed.
    DigestMismatch {
        expected: [u8; 32],
        actual: [u8; 32],
    },
    /// The input shape is intentionally refused.
    UnsupportedInput(UnityFsUnsupportedInput),
    /// A budget was exhausted. Classified from ledger state, never from error
    /// text.
    BudgetExceeded {
        category: UnityFsBudgetCategory,
        detail: String,
    },
    /// The shared loader failed: malformed or unsupported bytes, a structural
    /// limit, a limit applied while indexing, or an I/O failure.
    Load(Error),
}

struct Hex<'a>(&'a [u8; 32]);

impl fmt::Display for Hex<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl fmt::Display for UnityFsSnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DigestMismatch { expected, actual } => write!(
                formatter,
                "UnityFS snapshot SHA-256 {} does not match the expected {}",
                Hex(actual),
                Hex(expected)
            ),
            Self::UnsupportedInput(reason) => {
                write!(formatter, "unsupported UnityFS snapshot input: {reason}")
            }
            Self::BudgetExceeded { category, detail } => {
                write!(
                    formatter,
                    "UnityFS runtime budget exceeded ({category:?}): {detail}"
                )
            }
            Self::Load(error) => write!(formatter, "UnityFS snapshot load failed: {error}"),
        }
    }
}

impl StdError for UnityFsSnapshotError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Load(error) => Some(error),
            _ => None,
        }
    }
}

/// Where the real loader appended one root `UnityFS` entry.
///
/// This is a position, not an identity: it carries no path or name, and two
/// entries with the same path or identical bytes are separate rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnityFsEntryDisposition {
    /// Appended to the collection's serialized files at this index, which is
    /// the runtime `file_index` of its objects.
    SerializedFile { file_index: usize },
    /// Appended to the collection's resources at this index. No serialized
    /// file's references to it are resolved.
    Resource { resource_index: usize },
}

/// One root `UnityFS` entry-table row and where it was appended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnityFsLoadedEntry {
    /// Zero-based position in the root entry table. Not a `file_index`.
    pub entry_ordinal: usize,
    /// Declared size of the entry in bytes.
    pub entry_size: u64,
    /// The table position the real loader gave this entry.
    pub disposition: UnityFsEntryDisposition,
}

/// Budget consumed by one successful load, for calibrating limits. All
/// figures count work charged, including repeated decodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnityFsRuntimeUsage {
    /// Entry bytes materialized.
    pub entry_bytes: u64,
    /// Object-table rows attempted across serialized entries.
    pub objects: usize,
    /// Declared object bytes charged before post-load indexing.
    pub post_load_object_bytes: u64,
    /// Compressed block bytes read, repeats included.
    pub block_compressed_bytes: u64,
    /// Declared decompressed block bytes, repeats included.
    pub block_decompressed_bytes: u64,
    /// Block read or decompression attempts, repeats included.
    pub block_attempts: usize,
    /// Interval-search and intersecting-block checks.
    pub block_checks: usize,
    /// Serialized metadata bytes parsed across entries.
    pub serialized_metadata_bytes: u64,
    /// Conservative serialized-parser allocation reservation (not RSS).
    pub serialized_parser_allocation_bytes: u64,
    /// `SpriteAtlas` objects left out of the atlas index because they could
    /// not be read. Like the ordinary loader, the load still succeeds; those
    /// atlases resolve no packed Sprites.
    pub omitted_sprite_atlases: usize,
}

/// An immutable bounded load: the collection together with the mapping that
/// describes it.
///
/// The mapping is positional, so it is only meaningful for this exact
/// collection. The collection is exposed only by shared reference and cannot
/// be taken apart through this type; table mutation needs
/// [`AssetCollection::into_parts`], which this type does not offer:
///
/// ```compile_fail
/// use unity_rs_core::loader::unityfs_snapshot::UnityFsSnapshotLoad;
///
/// fn take_apart(load: &UnityFsSnapshotLoad) {
///     let _ = load.collection().into_parts();
/// }
/// ```
///
/// A caller who clones the collection and rebuilds it from parts owns a
/// different collection; its indexes are no longer described by this mapping.
#[derive(Debug)]
pub struct UnityFsSnapshotLoad {
    collection: AssetCollection,
    entries: Vec<UnityFsLoadedEntry>,
    /// Root entry ordinal per serialized `file_index`.
    ordinals_by_file: Vec<Option<usize>>,
    snapshot_sha256: [u8; 32],
    snapshot_bytes: u64,
    usage: UnityFsRuntimeUsage,
}

impl UnityFsSnapshotLoad {
    /// The loaded collection, exactly as the shared loader produced it.
    #[must_use]
    pub const fn collection(&self) -> &AssetCollection {
        &self.collection
    }

    /// One row per root `UnityFS` entry, in entry-table order.
    #[must_use]
    pub fn entries(&self) -> &[UnityFsLoadedEntry] {
        &self.entries
    }

    /// The serialized-file index the real loader gave root entry
    /// `entry_ordinal`, or `None` for an out-of-range ordinal or an entry
    /// that was loaded as a resource.
    #[must_use]
    pub fn file_index_for_entry(&self, entry_ordinal: usize) -> Option<usize> {
        match self.entries.get(entry_ordinal)?.disposition {
            UnityFsEntryDisposition::SerializedFile { file_index } => Some(file_index),
            UnityFsEntryDisposition::Resource { .. } => None,
        }
    }

    /// The root entry ordinal that produced serialized file `file_index`.
    #[must_use]
    pub fn entry_ordinal_for_file(&self, file_index: usize) -> Option<usize> {
        self.ordinals_by_file.get(file_index).copied().flatten()
    }

    /// SHA-256 of the exact owned bytes that were parsed. It equals the
    /// caller's expected digest; the load fails otherwise.
    #[must_use]
    pub const fn snapshot_sha256(&self) -> &[u8; 32] {
        &self.snapshot_sha256
    }

    /// Size of the owned snapshot in bytes.
    #[must_use]
    pub const fn snapshot_bytes(&self) -> u64 {
        self.snapshot_bytes
    }

    /// Budget consumed by this load.
    #[must_use]
    pub const fn usage(&self) -> UnityFsRuntimeUsage {
        self.usage
    }
}

#[derive(Debug, Clone, Copy)]
struct EntrySlot {
    size: u64,
    disposition: Option<UnityFsEntryDisposition>,
}

/// Mutable state of one bounded load, shared with the real loader through
/// [`RootLoadSettings::bounded`]. The ordinary loader never sees one.
pub(super) struct BoundedLoadState {
    budget: UnityFsRuntimeBudget,
    block_cache: BlockDecodeCache,
    block_budget: AuditBlockBudget,
    serialized_budget: SerializedObservationBudget,
    remaining_objects: usize,
    materialized_entry_bytes: u64,
    post_load_object_bytes: u64,
    slots: Vec<EntrySlot>,
    exhausted: Option<(UnityFsBudgetCategory, String)>,
    rejection: Option<UnityFsUnsupportedInput>,
}

impl BoundedLoadState {
    fn new(budget: UnityFsRuntimeBudget) -> Self {
        Self {
            budget,
            block_cache: BlockDecodeCache::new(),
            block_budget: AuditBlockBudget::new(
                budget.maximum_compressed_block_bytes,
                budget.maximum_decompressed_block_bytes,
                budget.maximum_block_attempts,
                budget.maximum_block_checks,
            ),
            serialized_budget: SerializedObservationBudget::new(budget.observation_limits()),
            remaining_objects: budget.maximum_total_objects,
            materialized_entry_bytes: 0,
            post_load_object_bytes: 0,
            slots: Vec::new(),
            exhausted: None,
            rejection: None,
        }
    }

    /// Records the first exhausted budget and returns the loader error that
    /// stops the load. The first cause wins.
    fn exhaust(&mut self, category: UnityFsBudgetCategory, detail: String) -> Error {
        let error = Error::invalid_data(format!(
            "UnityFS runtime budget exceeded ({category:?}): {detail}"
        ));
        self.exhausted.get_or_insert((category, detail));
        error
    }

    fn reject(&mut self, reason: UnityFsUnsupportedInput) -> Error {
        let error = Error::unsupported(format!("bounded UnityFS snapshot load: {reason}"));
        self.rejection.get_or_insert(reason);
        error
    }

    /// Parse limits for the one root bundle, taken from this budget.
    pub(super) fn bundle_limits(&self) -> BundleParseLimits {
        let defaults = BundleParseLimits::default();
        BundleParseLimits {
            max_blocks_info_size: self.budget.maximum_metadata_bytes,
            max_blocks: self.budget.maximum_blocks,
            max_entries: self.budget.maximum_entries,
            max_path_length: DEFAULT_MAXIMUM_LOAD_PATH_BYTES.min(defaults.max_path_length),
            max_entry_read_size: self.budget.maximum_entry_bytes,
            max_compressed_block_size: self.budget.maximum_snapshot_bytes,
            // A fixed structural ceiling per block. The caller's lower
            // aggregate limit is applied in `begin_bundle`, so a bundle over
            // it reports `UncompressedBundleBytes` whatever its block layout.
            max_uncompressed_block_size: UnityFsRuntimeBudget::default()
                .maximum_uncompressed_bundle_bytes,
            ..defaults
        }
    }

    /// Admits only a plain root bundle and its flat serialized or resource
    /// entries; every container inside is refused.
    pub(super) fn check_input_shape(
        &mut self,
        input: &PendingInput,
        detection: FileDetection,
    ) -> Result<()> {
        match (input.depth, detection.file_type) {
            (0, FileType::BundleFile) if detection.data_offset == 0 => Ok(()),
            (0, file_type) => {
                Err(self.reject(UnityFsUnsupportedInput::WrappedOrEmbeddedRoot { file_type }))
            }
            (_, FileType::AssetsFile | FileType::ResourceFile) => {
                // Ordinary detection does not recognize a v8 bundle embedded
                // after a prefix, so the same bundle that is refused at
                // offset zero would otherwise load as a flat entry.
                if hides_embedded_v8_bundle(&input.region)? {
                    return Err(self.reject(UnityFsUnsupportedInput::NestedContainer {
                        entry_ordinal: input.entry_ordinal,
                        file_type: FileType::BundleFile,
                    }));
                }
                Ok(())
            }
            (_, file_type) => Err(self.reject(UnityFsUnsupportedInput::NestedContainer {
                entry_ordinal: input.entry_ordinal,
                file_type,
            })),
        }
    }

    /// Checks the storage table and the declared block stream against the
    /// budget, then prepares one unplaced slot per root entry.
    pub(super) fn begin_bundle(&mut self, bundle: &UnityFsBundle) -> Result<()> {
        if !self.slots.is_empty() {
            return Err(Error::invalid_data(
                "bounded UnityFS load saw more than one root entry table",
            ));
        }
        check_blocks_info_suffix(bundle)?;
        check_storage_blocks(bundle)?;
        let uncompressed_bytes = bundle.blocks.last().map_or(Ok(0_u64), |block| {
            block
                .uncompressed_offset
                .checked_add(u64::from(block.uncompressed_size))
                .ok_or_else(|| Error::invalid_data("uncompressed bundle size overflowed"))
        })?;
        if uncompressed_bytes > self.budget.maximum_uncompressed_bundle_bytes {
            return Err(self.exhaust(
                UnityFsBudgetCategory::UncompressedBundleBytes,
                format!(
                    "bundle expands to {uncompressed_bytes} bytes; ceiling is {}",
                    self.budget.maximum_uncompressed_bundle_bytes
                ),
            ));
        }
        self.slots
            .try_reserve_exact(bundle.entries.len())
            .map_err(|error| {
                Error::invalid_data(format!("cannot allocate UnityFS entry mapping: {error}"))
            })?;
        self.slots
            .extend(bundle.entries.iter().map(|entry| EntrySlot {
                size: entry.size,
                disposition: None,
            }));
        Ok(())
    }

    /// Materializes one entry under the shared budget. The entry size is
    /// charged before any block lookup or decode and is not refunded.
    pub(super) fn read_entry(&mut self, bundle: &UnityFsBundle, index: usize) -> Result<Vec<u8>> {
        let entry = bundle.entries.get(index).ok_or_else(|| {
            Error::invalid_data(format!("UnityFS entry index {index} is out of range"))
        })?;
        if entry.size > self.budget.maximum_entry_bytes {
            return Err(self.exhaust(
                UnityFsBudgetCategory::EntryBytes,
                format!(
                    "entry {index} is {} bytes; per-entry ceiling is {}",
                    entry.size, self.budget.maximum_entry_bytes
                ),
            ));
        }
        let next = self.materialized_entry_bytes.checked_add(entry.size);
        let Some(next) = next.filter(|total| *total <= self.budget.maximum_total_entry_bytes)
        else {
            return Err(self.exhaust(
                UnityFsBudgetCategory::TotalEntryBytes,
                format!(
                    "entry {index} would exceed the cumulative materialization ceiling {}",
                    self.budget.maximum_total_entry_bytes
                ),
            ));
        };
        self.materialized_entry_bytes = next;
        match bundle.read_entry_for_audit(index, &mut self.block_cache, &mut self.block_budget)? {
            Some(bytes) => Ok(bytes),
            None => Err(self.exhaust(
                UnityFsBudgetCategory::BlockWork,
                format!("shared block lookup or decode budget is exhausted at entry {index}"),
            )),
        }
    }

    /// Opens one serialized entry under the shared ledger.
    pub(super) fn open_serialized_file(
        &mut self,
        region: Region,
        options: SerializedOpenOptions,
    ) -> Result<SerializedFile> {
        let options = SerializedOpenOptions {
            limits: observation_serialized_limits(
                self.budget.maximum_metadata_bytes,
                self.budget.maximum_objects_per_entry,
            ),
            ..options
        };
        match SerializedFile::open_with_shared_budget(
            region,
            options,
            &mut self.remaining_objects,
            self.serialized_budget.clone(),
        ) {
            Ok(Ok(file)) => Ok(file),
            Ok(Err(denial)) => {
                Err(self.exhaust(UnityFsBudgetCategory::Objects, denial.to_string()))
            }
            Err(error) => {
                if let Some((label, used, limit)) = self.serialized_budget.exceeded() {
                    Err(self.exhaust(
                        UnityFsBudgetCategory::SerializedParserWork,
                        format!("shared {label} budget exhausted at {used} (ceiling {limit})"),
                    ))
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Called at the real serialized-file append.
    pub(super) fn record_serialized_file(
        &mut self,
        entry_ordinal: Option<usize>,
        file_index: usize,
    ) -> Result<()> {
        self.place(
            entry_ordinal,
            UnityFsEntryDisposition::SerializedFile { file_index },
        )
    }

    /// Called at the real resource append.
    pub(super) fn record_resource(
        &mut self,
        entry_ordinal: Option<usize>,
        resource_index: usize,
    ) -> Result<()> {
        self.place(
            entry_ordinal,
            UnityFsEntryDisposition::Resource { resource_index },
        )
    }

    fn place(
        &mut self,
        entry_ordinal: Option<usize>,
        disposition: UnityFsEntryDisposition,
    ) -> Result<()> {
        let ordinal = entry_ordinal.ok_or_else(|| {
            Error::invalid_data("bounded UnityFS load appended an input with no entry ordinal")
        })?;
        let slot = self.slots.get_mut(ordinal).ok_or_else(|| {
            Error::invalid_data(format!(
                "bounded UnityFS load appended unknown entry ordinal {ordinal}"
            ))
        })?;
        if slot.disposition.replace(disposition).is_some() {
            return Err(Error::invalid_data(format!(
                "bounded UnityFS load appended entry ordinal {ordinal} twice"
            )));
        }
        Ok(())
    }

    /// Charges every loaded object's declared payload bytes against the
    /// post-load budget before the indexing pass may read any payload.
    fn charge_post_load_objects(&mut self, collection: &AssetCollection) -> Result<()> {
        let mut total = 0_u64;
        for loaded in collection.serialized_files() {
            for object in &loaded.file.objects {
                total = total
                    .checked_add(object.byte_size)
                    .filter(|total| *total <= self.budget.maximum_post_load_object_bytes)
                    .ok_or_else(|| {
                        self.exhaust(
                            UnityFsBudgetCategory::PostLoadObjectBytes,
                            format!(
                                "loaded objects declare more than {} payload bytes",
                                self.budget.maximum_post_load_object_bytes
                            ),
                        )
                    })?;
            }
        }
        self.post_load_object_bytes = total;
        Ok(())
    }

    fn usage(&self) -> UnityFsRuntimeUsage {
        let (compressed, decompressed, attempts, checks) = self.block_budget.remaining();
        UnityFsRuntimeUsage {
            entry_bytes: self.materialized_entry_bytes,
            objects: self
                .budget
                .maximum_total_objects
                .saturating_sub(self.remaining_objects),
            post_load_object_bytes: self.post_load_object_bytes,
            block_compressed_bytes: self
                .budget
                .maximum_compressed_block_bytes
                .saturating_sub(compressed),
            block_decompressed_bytes: self
                .budget
                .maximum_decompressed_block_bytes
                .saturating_sub(decompressed),
            block_attempts: self.budget.maximum_block_attempts.saturating_sub(attempts),
            block_checks: self.budget.maximum_block_checks.saturating_sub(checks),
            serialized_metadata_bytes: self.serialized_budget.metadata_bytes_used(),
            serialized_parser_allocation_bytes: self.serialized_budget.allocation_bytes_used(),
            omitted_sprite_atlases: 0,
        }
    }

    fn classify(self, error: Error) -> UnityFsSnapshotError {
        if let Some(reason) = self.rejection {
            UnityFsSnapshotError::UnsupportedInput(reason)
        } else if let Some((category, detail)) = self.exhausted {
            UnityFsSnapshotError::BudgetExceeded { category, detail }
        } else {
            UnityFsSnapshotError::Load(error)
        }
    }

    /// Builds the reverse lookup from serialized `file_index` to root entry
    /// ordinal. Resources take no slot; an index never assigned stays empty.
    fn ordinals_by_file(
        entries: &[UnityFsLoadedEntry],
        serialized_files: usize,
    ) -> Result<Vec<Option<usize>>> {
        let mut ordinals = Vec::new();
        ordinals
            .try_reserve_exact(serialized_files)
            .map_err(|error| {
                Error::invalid_data(format!("cannot allocate UnityFS file mapping: {error}"))
            })?;
        ordinals.resize(serialized_files, None);
        for entry in entries {
            if let UnityFsEntryDisposition::SerializedFile { file_index } = entry.disposition {
                let slot = ordinals.get_mut(file_index).ok_or_else(|| {
                    Error::invalid_data(format!(
                        "bounded UnityFS load mapped an entry to missing file {file_index}"
                    ))
                })?;
                if slot.replace(entry.entry_ordinal).is_some() {
                    return Err(Error::invalid_data(format!(
                        "bounded UnityFS load mapped two entries to file {file_index}"
                    )));
                }
            }
        }
        Ok(ordinals)
    }

    /// Requires every root entry to have been placed exactly once.
    fn finish(&self) -> Result<Vec<UnityFsLoadedEntry>> {
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(self.slots.len())
            .map_err(|error| {
                Error::invalid_data(format!("cannot allocate UnityFS entry mapping: {error}"))
            })?;
        for (entry_ordinal, slot) in self.slots.iter().enumerate() {
            let disposition = slot.disposition.ok_or_else(|| {
                Error::invalid_data(format!(
                    "bounded UnityFS load never placed root entry {entry_ordinal}"
                ))
            })?;
            entries.push(UnityFsLoadedEntry {
                entry_ordinal,
                entry_size: slot.size,
                disposition,
            });
        }
        Ok(entries)
    }
}

/// Whether the detection window of `region` holds an embedded, well-formed
/// `UnityFS` v8 header after byte zero. The window is the same one in which
/// ordinary detection recognizes embedded v6 and v7 bundles.
fn hides_embedded_v8_bundle(region: &Region) -> Result<bool> {
    let window = u64::try_from(HEADER_SCAN_LENGTH)
        .map_err(|_| Error::invalid_data("detection window does not fit in u64"))?;
    let length = usize::try_from(region.len().min(window))
        .map_err(|_| Error::invalid_data("detection window does not fit in usize"))?;
    let mut header = vec![0; length];
    region.read_exact_at(0, &mut header)?;
    Ok(embedded_unity_fs_v8_offset(&header, region.len()).is_some())
}

/// Refuses blocks-info bytes after the known fields unless they are zero
/// padding. Their meaning is not verified, so the bounded path will not load
/// a bundle around them; the ordinary loader and the audit keep their
/// existing behavior and report.
fn check_blocks_info_suffix(bundle: &UnityFsBundle) -> Result<()> {
    let observation = bundle.blocks_info_observation;
    if observation.remaining_bytes > 0 && !observation.remainder_is_all_zero {
        return Err(Error::unsupported(format!(
            "bounded UnityFS snapshot load: {} blocks-info bytes after the known fields are not \
             zero padding and are not verified",
            observation.remaining_bytes
        )));
    }
    Ok(())
}

/// Refuses a storage table this path could not read in full, before any
/// entry is materialized. Entry reads visit only the blocks they intersect,
/// so a block that no entry covers would otherwise never be checked. This
/// path has no Oodle decoder and no `UnityCN` key: an Oodle, LZHAM or
/// unknown block, or a compressed block carrying the `UnityCN` encryption
/// marker, is refused rather than skipped or decoded without its key.
fn check_storage_blocks(bundle: &UnityFsBundle) -> Result<()> {
    for (index, block) in bundle.blocks.iter().enumerate() {
        match block.compression {
            CompressionType::None => {}
            CompressionType::Lz4
            | CompressionType::Lz4Hc
            | CompressionType::Lzma
            | CompressionType::Zstd => {
                if u32::from(block.flags) & ARCHIVE_ENCRYPTED_FLAG != 0 {
                    return Err(Error::unsupported(format!(
                        "bounded UnityFS snapshot load: storage block {index} is marked \
                         UnityCN-encrypted and this path has no key"
                    )));
                }
            }
            compression => {
                return Err(Error::unsupported(format!(
                    "bounded UnityFS snapshot load: storage block {index} uses \
                     {compression:?}, which this path cannot decode"
                )));
            }
        }
    }
    Ok(())
}

impl AssetCollection {
    /// Loads one owned, immutable `UnityFS` v8 root snapshot under a
    /// fail-closed [`UnityFsRuntimeBudget`] and returns the collection with the
    /// root-entry-to-table mapping the real loader produced.
    ///
    /// `snapshot` is moved into a private immutable region, hashed, compared
    /// with `expected_sha256`, and only then parsed, so the verified bytes are
    /// the parsed bytes. `label` names the root in loaded paths; like entry
    /// paths it is descriptive, not an identity.
    ///
    /// Only a plain `UnityFS` v8 root whose entries are serialized files or
    /// opaque resources is accepted. Nested or wrapped containers are refused
    /// with [`UnityFsSnapshotError::UnsupportedInput`]. Any failure, including
    /// a budget, discards everything loaded so far.
    ///
    /// One deliberate exception matches the ordinary loader and the managed
    /// reader: a `SpriteAtlas` object that cannot be read is left out of the
    /// atlas index instead of failing the load. The count is reported in
    /// [`UnityFsRuntimeUsage::omitted_sprite_atlases`].
    ///
    /// The ordinary `load*` functions are unchanged and neither take nor
    /// reveal this mapping.
    pub fn load_unityfs_v8_snapshot(
        label: impl Into<String>,
        snapshot: Vec<u8>,
        expected_sha256: [u8; 32],
        options: UnityFsRuntimeOptions,
    ) -> std::result::Result<UnityFsSnapshotLoad, UnityFsSnapshotError> {
        let UnityFsRuntimeOptions {
            budget,
            unity_version_override,
            strict_unity_versions,
        } = options;
        let budget = budget.hard_clamped();
        let snapshot_bytes = u64::try_from(snapshot.len()).map_err(|_| {
            UnityFsSnapshotError::Load(Error::invalid_data("snapshot length does not fit in u64"))
        })?;
        if snapshot_bytes > budget.maximum_snapshot_bytes {
            return Err(UnityFsSnapshotError::BudgetExceeded {
                category: UnityFsBudgetCategory::SnapshotBytes,
                detail: format!(
                    "owned snapshot has {snapshot_bytes} bytes; ceiling is {}",
                    budget.maximum_snapshot_bytes
                ),
            });
        }
        let actual_sha256 = sha256(&snapshot);
        if actual_sha256 != expected_sha256 {
            return Err(UnityFsSnapshotError::DigestMismatch {
                expected: expected_sha256,
                actual: actual_sha256,
            });
        }

        let region = Region::from_vec(snapshot);
        let detection = detect_region(&region).map_err(UnityFsSnapshotError::Load)?;
        match (detection.file_type, detection.data_offset) {
            (FileType::BundleFile, 0) => {}
            (file_type @ (FileType::AssetsFile | FileType::ResourceFile), _) => {
                return Err(UnityFsSnapshotError::UnsupportedInput(
                    UnityFsUnsupportedInput::RootNotBundle { file_type },
                ));
            }
            (file_type, _) => {
                return Err(UnityFsSnapshotError::UnsupportedInput(
                    UnityFsUnsupportedInput::WrappedOrEmbeddedRoot { file_type },
                ));
            }
        }
        // Detection admitted a short signature at offset zero, so the header
        // read below cannot be asked to materialize an arbitrary-length string.
        let header = BundleHeader::read(&mut EndianReader::new(region.cursor(), Endian::Big))
            .map_err(UnityFsSnapshotError::Load)?;
        if header.signature != "UnityFS" || header.version != 8 {
            return Err(UnityFsSnapshotError::UnsupportedInput(
                UnityFsUnsupportedInput::RootNotUnityFsV8 {
                    signature: header.signature,
                    version: header.version,
                },
            ));
        }

        let limits = budget.asset_load_limits();
        let state = RefCell::new(BoundedLoadState::new(budget));
        let result = (|| {
            let mut load_budget = AssetLoadBudget::default();
            let label = LoadPath::from_owned(label.into(), &limits, &mut load_budget)?;
            let settings = RootLoadSettings {
                limits: &limits,
                unity_version_override: unity_version_override.as_ref(),
                oodle_decoder: None,
                unity_cn_key: None,
                failure_policy: LoadFailurePolicy::Abort,
                strict_unity_versions,
                bounded: Some(&state),
            };
            let mut collection = Self::default();
            collection.load_root_with_policy(label, region, &settings, &mut load_budget)?;
            state.borrow_mut().charge_post_load_objects(&collection)?;
            collection.rebuild_object_metadata(&limits)?;
            let entries = state.borrow().finish()?;
            let ordinals_by_file =
                BoundedLoadState::ordinals_by_file(&entries, collection.serialized_files().len())?;
            Ok((collection, entries, ordinals_by_file))
        })();
        let state = state.into_inner();
        match result {
            Ok((collection, entries, ordinals_by_file)) => {
                let usage = UnityFsRuntimeUsage {
                    omitted_sprite_atlases: collection.omitted_sprite_atlases(),
                    ..state.usage()
                };
                Ok(UnityFsSnapshotLoad {
                    collection,
                    entries,
                    ordinals_by_file,
                    snapshot_sha256: actual_sha256,
                    snapshot_bytes,
                    usage,
                })
            }
            Err(error) => Err(state.classify(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::Compression;
    use flate2::write::GzEncoder;

    use super::super::tests::{
        align_with_base, asset_bundle_object, push_aligned_string, push_i32,
        resource_manager_object, synthetic_v22_file,
    };
    use super::{
        FileType, UnityFsBudgetCategory, UnityFsEntryDisposition, UnityFsRuntimeBudget,
        UnityFsRuntimeOptions, UnityFsSnapshotError, UnityFsSnapshotLoad, UnityFsUnsupportedInput,
    };
    use crate::loader::{AssetCollection, AssetLoadOptions, LoadFailurePolicy};
    use crate::sha256::sha256;
    use crate::source::Region;
    use crate::unityfs_audit::UnityFsAuditLimits;
    use crate::unityfs_audit::tests::{
        TYPE_CLASS_ID, serialized_v22, unityfs_v8, unityfs_v8_entries, unityfs_v8_lz4_block,
    };

    type LoadResult = Result<UnityFsSnapshotLoad, UnityFsSnapshotError>;
    type BudgetSetter = fn(&mut UnityFsRuntimeBudget, u64);
    /// Three entries and, per entry ordinal, the object ids of the serialized
    /// file it must map to (`None` for a resource).
    type OrderCase<'a> = ([(&'a str, &'a [u8]); 3], [Option<Vec<i64>>; 3]);

    /// Byte offset of the single type row's class id in `serialized_v22`: the
    /// 48-byte header, `2022.3.62f1\0`, the target platform, the type-tree flag
    /// and the type count.
    const CLASS_ID_OFFSET: usize = 48 + 12 + 4 + 1 + 4;
    /// `Transform`: loadable without a type tree and never name-resolved, so
    /// the placeholder object payloads need no valid fields.
    const TRANSFORM_CLASS_ID: i32 = 4;

    /// A loadable serialized file whose objects are `object_size` bytes each.
    fn serialized(path_ids: &[i64], object_size: u32) -> Vec<u8> {
        let ranges: Vec<(i64, u32)> = (0..path_ids.len())
            .map(|index| {
                (
                    i64::try_from(index).unwrap() * i64::from(object_size),
                    object_size,
                )
            })
            .collect();
        let mut bytes = serialized_v22(path_ids, &ranges, &[]);
        assert_eq!(
            bytes[CLASS_ID_OFFSET..CLASS_ID_OFFSET + 4],
            TYPE_CLASS_ID.to_le_bytes()
        );
        bytes[CLASS_ID_OFFSET..CLASS_ID_OFFSET + 4]
            .copy_from_slice(&TRANSFORM_CLASS_ID.to_le_bytes());
        bytes
    }

    /// Opaque bytes that detection classifies as a resource.
    fn resource(length: usize) -> Vec<u8> {
        b"opaque-resource-bytes."
            .iter()
            .copied()
            .cycle()
            .take(length)
            .collect()
    }

    /// A valid LZ4 block made only of literals.
    fn lz4_literals(data: &[u8]) -> Vec<u8> {
        let mut block = Vec::new();
        if data.len() < 15 {
            block.push(u8::try_from(data.len()).unwrap() << 4);
        } else {
            block.push(0xf0);
            let mut rest = data.len() - 15;
            while rest >= 255 {
                block.push(255);
                rest -= 255;
            }
            block.push(u8::try_from(rest).unwrap());
        }
        block.extend_from_slice(data);
        block
    }

    /// A `UnityFS` v8 bundle with one storage block per part, each stored or
    /// LZ4 compressed, and one entry covering each part. A part listed in
    /// `corrupt` keeps its declared sizes but loses its last compressed byte.
    fn bundle_with_block_per_entry(
        parts: &[(&str, Vec<u8>)],
        lz4: &[bool],
        corrupt: &[usize],
    ) -> Vec<u8> {
        assert_eq!(parts.len(), lz4.len());
        let mut blocks_info = vec![0x33; 16];
        blocks_info.extend_from_slice(&i32::try_from(parts.len()).unwrap().to_be_bytes());
        let mut stream = Vec::new();
        let mut directory = Vec::new();
        let mut offset = 0_u64;
        for (index, ((path, bytes), compress)) in parts.iter().zip(lz4).enumerate() {
            let mut stored = if *compress {
                lz4_literals(bytes)
            } else {
                bytes.clone()
            };
            if corrupt.contains(&index) {
                stored.pop();
            }
            blocks_info.extend_from_slice(&u32::try_from(bytes.len()).unwrap().to_be_bytes());
            blocks_info.extend_from_slice(&u32::try_from(stored.len()).unwrap().to_be_bytes());
            blocks_info.extend_from_slice(&(if *compress { 2_u16 } else { 0_u16 }).to_be_bytes());
            stream.extend_from_slice(&stored);
            directory.extend_from_slice(&offset.to_be_bytes());
            directory.extend_from_slice(&u64::try_from(bytes.len()).unwrap().to_be_bytes());
            directory.extend_from_slice(&0_u32.to_be_bytes());
            directory.extend_from_slice(path.as_bytes());
            directory.push(0);
            offset += u64::try_from(bytes.len()).unwrap();
        }
        blocks_info.extend_from_slice(&i32::try_from(parts.len()).unwrap().to_be_bytes());
        blocks_info.extend_from_slice(&directory);
        finish_bundle(&blocks_info, &stream)
    }

    /// A bundle whose storage blocks are `(stored bytes, block flags)` and
    /// whose single entry covers only the first block, so every later block
    /// is never read by an entry. Declared sizes equal the stored sizes.
    fn bundle_with_unread_blocks(blocks: &[(Vec<u8>, u16)]) -> Vec<u8> {
        let mut blocks_info = vec![0x33; 16];
        blocks_info.extend_from_slice(&i32::try_from(blocks.len()).unwrap().to_be_bytes());
        let mut stream = Vec::new();
        for (bytes, flags) in blocks {
            let size = u32::try_from(bytes.len()).unwrap().to_be_bytes();
            blocks_info.extend_from_slice(&size);
            blocks_info.extend_from_slice(&size);
            blocks_info.extend_from_slice(&flags.to_be_bytes());
            stream.extend_from_slice(bytes);
        }
        blocks_info.extend_from_slice(&1_i32.to_be_bytes());
        blocks_info.extend_from_slice(&0_u64.to_be_bytes());
        blocks_info.extend_from_slice(&u64::try_from(blocks[0].0.len()).unwrap().to_be_bytes());
        blocks_info.extend_from_slice(&0_u32.to_be_bytes());
        blocks_info.extend_from_slice(b"blob.resS\0");
        finish_bundle(&blocks_info, &stream)
    }

    fn finish_bundle(blocks_info: &[u8], stream: &[u8]) -> Vec<u8> {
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
        while !bytes.len().is_multiple_of(16) {
            bytes.push(0);
        }
        bytes.extend_from_slice(blocks_info);
        bytes.extend_from_slice(stream);
        let total_size = i64::try_from(bytes.len()).unwrap();
        bytes[size_position..size_position + 8].copy_from_slice(&total_size.to_be_bytes());
        bytes
    }

    fn load_with(bytes: &[u8], tune: impl FnOnce(&mut UnityFsRuntimeBudget)) -> LoadResult {
        let mut options = UnityFsRuntimeOptions::default();
        tune(&mut options.budget);
        AssetCollection::load_unityfs_v8_snapshot("root", bytes.to_vec(), sha256(bytes), options)
    }

    fn load(bytes: &[u8]) -> UnityFsSnapshotLoad {
        load_with(bytes, |_| {}).unwrap()
    }

    fn object_ids(load: &UnityFsSnapshotLoad, file_index: usize) -> Vec<i64> {
        load.collection().serialized_files()[file_index]
            .file
            .objects
            .iter()
            .map(|object| object.path_id)
            .collect()
    }

    fn dispositions(load: &UnityFsSnapshotLoad) -> Vec<UnityFsEntryDisposition> {
        load.entries()
            .iter()
            .map(|entry| entry.disposition)
            .collect()
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn padded(prefix: &[u8], length: usize) -> Vec<u8> {
        let mut bytes = prefix.to_vec();
        bytes.resize(length, 0);
        bytes
    }

    #[test]
    fn maps_entry_ordinals_to_runtime_file_indexes_not_to_themselves() {
        let first = serialized(&[1, 2], 8);
        let second = serialized(&[10, 11, 12], 16);
        let bundle = unityfs_v8_entries(
            &[
                ("blob.resS", &resource(40)),
                ("a.assets", &first),
                ("b.assets", &second),
            ],
            &[],
        );
        let load = load(&bundle);

        assert_eq!(
            dispositions(&load),
            [
                UnityFsEntryDisposition::Resource { resource_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 1 },
            ]
        );
        assert_eq!(load.file_index_for_entry(0), None);
        assert_eq!(load.file_index_for_entry(1), Some(0));
        assert_eq!(load.file_index_for_entry(2), Some(1));
        assert_eq!(load.file_index_for_entry(3), None);
        assert_eq!(load.entry_ordinal_for_file(0), Some(1));
        assert_eq!(load.entry_ordinal_for_file(1), Some(2));
        assert_eq!(load.entry_ordinal_for_file(2), None);
        assert_eq!(object_ids(&load, 0), [1, 2]);
        assert_eq!(object_ids(&load, 1), [10, 11, 12]);
        assert_eq!(load.collection().serialized_files().len(), 2);
        assert_eq!(load.collection().resources().len(), 1);
        assert_eq!(
            load.entries()
                .iter()
                .map(|entry| entry.entry_size)
                .collect::<Vec<_>>(),
            [
                40,
                u64::try_from(first.len()).unwrap(),
                u64::try_from(second.len()).unwrap()
            ]
        );
        assert_eq!(load.snapshot_sha256(), &sha256(&bundle));
        assert_eq!(load.snapshot_bytes(), u64::try_from(bundle.len()).unwrap());
    }

    #[test]
    fn reordered_entries_follow_the_payload_not_the_path() {
        let first = serialized(&[1, 2], 8);
        let second = serialized(&[10, 11, 12], 16);
        let blob = resource(40);
        let orders: [OrderCase<'_>; 3] = [
            (
                [
                    ("r.resS", &blob),
                    ("x.assets", &first),
                    ("y.assets", &second),
                ],
                [None, Some(vec![1, 2]), Some(vec![10, 11, 12])],
            ),
            (
                [
                    ("y.assets", &second),
                    ("r.resS", &blob),
                    ("x.assets", &first),
                ],
                [Some(vec![10, 11, 12]), None, Some(vec![1, 2])],
            ),
            (
                // The same paths in a different order, with other payloads.
                [
                    ("x.assets", &second),
                    ("r.resS", &blob),
                    ("y.assets", &first),
                ],
                [Some(vec![10, 11, 12]), None, Some(vec![1, 2])],
            ),
        ];
        for (entries, expected) in orders {
            let load = load(&unityfs_v8_entries(&entries, &[]));
            let mut next_file_index = 0;
            for (ordinal, expected_ids) in expected.iter().enumerate() {
                match expected_ids {
                    Some(ids) => {
                        assert_eq!(load.file_index_for_entry(ordinal), Some(next_file_index));
                        assert_eq!(&object_ids(&load, next_file_index), ids);
                        assert_eq!(load.entry_ordinal_for_file(next_file_index), Some(ordinal));
                        next_file_index += 1;
                    }
                    None => assert_eq!(load.file_index_for_entry(ordinal), None),
                }
            }
            assert_eq!(load.collection().serialized_files().len(), next_file_index);
        }
    }

    #[test]
    fn duplicate_entry_paths_stay_distinct_entries() {
        let first = serialized(&[1], 8);
        let second = serialized(&[2, 3], 8);
        let blob = resource(24);
        let load = load(&unityfs_v8_entries(
            &[
                ("same", &blob),
                ("same", &first),
                ("same", &second),
                ("same", &blob),
            ],
            &[],
        ));

        assert_eq!(
            dispositions(&load),
            [
                UnityFsEntryDisposition::Resource { resource_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 1 },
                UnityFsEntryDisposition::Resource { resource_index: 1 },
            ]
        );
        assert_eq!(object_ids(&load, 0), [1]);
        assert_eq!(object_ids(&load, 1), [2, 3]);
    }

    #[test]
    fn identical_payloads_stay_distinct_entries() {
        let payload = serialized(&[7, 8], 8);
        let blob = resource(24);
        let load = load(&unityfs_v8_entries(
            &[
                ("one.resS", &blob),
                ("one.assets", &payload),
                ("two.assets", &payload),
                ("same.assets", &payload),
                ("same.assets", &payload),
                ("one.resS", &blob),
            ],
            &[],
        ));

        assert_eq!(
            dispositions(&load),
            [
                UnityFsEntryDisposition::Resource { resource_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 1 },
                UnityFsEntryDisposition::SerializedFile { file_index: 2 },
                UnityFsEntryDisposition::SerializedFile { file_index: 3 },
                UnityFsEntryDisposition::Resource { resource_index: 1 },
            ]
        );
        for file_index in 0..4 {
            assert_eq!(object_ids(&load, file_index), [7, 8]);
        }
    }

    #[test]
    fn empty_entry_and_empty_bundle_load_with_exact_mappings() {
        let load_empty_entry = load(&unityfs_v8_entries(&[("empty.bin", &[])], &[]));
        assert_eq!(
            dispositions(&load_empty_entry),
            [UnityFsEntryDisposition::Resource { resource_index: 0 }]
        );
        assert_eq!(load_empty_entry.entries()[0].entry_size, 0);

        let load_empty = load(&unityfs_v8_entries(&[], &[]));
        assert!(load_empty.entries().is_empty());
        assert!(load_empty.collection().serialized_files().is_empty());
        assert!(load_empty.collection().resources().is_empty());
    }

    #[test]
    fn digest_mismatch_is_reported_before_anything_is_parsed() {
        let bundle = unityfs_v8_entries(&[("a.assets", &serialized(&[1], 8))], &[]);
        let mut wrong = sha256(&bundle);
        wrong[0] ^= 1;
        let error = AssetCollection::load_unityfs_v8_snapshot(
            "root",
            bundle.clone(),
            wrong,
            UnityFsRuntimeOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            UnityFsSnapshotError::DigestMismatch { expected, actual }
                if expected == wrong && actual == sha256(&bundle)
        ));
        assert!(error.to_string().contains("does not match"));

        // Even bytes that are not a bundle at all fail on the digest first.
        let garbage = b"not a bundle".to_vec();
        let error = AssetCollection::load_unityfs_v8_snapshot(
            "root",
            garbage,
            [0; 32],
            UnityFsRuntimeOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(error, UnityFsSnapshotError::DigestMismatch { .. }));
    }

    #[test]
    fn rejects_wrapped_and_non_bundle_roots() {
        let bundle = unityfs_v8_entries(&[("a.assets", &serialized(&[1], 8))], &[]);
        let cases = [
            (
                gzip(&bundle),
                UnityFsUnsupportedInput::WrappedOrEmbeddedRoot {
                    file_type: FileType::GzipFile,
                },
            ),
            (
                padded(b"UnityWebData1.0\0", 64),
                UnityFsUnsupportedInput::WrappedOrEmbeddedRoot {
                    file_type: FileType::WebFile,
                },
            ),
            (
                padded(b"PK\x03\x04", 64),
                UnityFsUnsupportedInput::WrappedOrEmbeddedRoot {
                    file_type: FileType::ZipFile,
                },
            ),
            (
                serialized(&[1], 8),
                UnityFsUnsupportedInput::RootNotBundle {
                    file_type: FileType::AssetsFile,
                },
            ),
            (
                resource(64),
                UnityFsUnsupportedInput::RootNotBundle {
                    file_type: FileType::ResourceFile,
                },
            ),
            (
                // A plain bundle behind a prefix is not a root at byte zero.
                [resource(16), bundle].concat(),
                UnityFsUnsupportedInput::RootNotBundle {
                    file_type: FileType::ResourceFile,
                },
            ),
        ];
        for (bytes, expected) in cases {
            let error = load_with(&bytes, |_| {}).unwrap_err();
            match error {
                UnityFsSnapshotError::UnsupportedInput(reason) => assert_eq!(reason, expected),
                other => panic!("expected {expected:?}, got {other}"),
            }
        }
    }

    #[test]
    fn rejects_unityfs_roots_that_are_not_version_8() {
        let mut bundle = unityfs_v8_entries(&[("a.assets", &serialized(&[1], 8))], &[]);
        bundle[8..12].copy_from_slice(&7_u32.to_be_bytes());
        let error = load_with(&bundle, |_| {}).unwrap_err();
        assert!(matches!(
            error,
            UnityFsSnapshotError::UnsupportedInput(UnityFsUnsupportedInput::RootNotUnityFsV8 {
                ref signature,
                version: 7,
            }) if signature == "UnityFS"
        ));
    }

    #[test]
    fn rejects_every_nested_container_with_its_entry_ordinal() {
        let inner = unityfs_v8_entries(&[("inner.assets", &serialized(&[1], 8))], &[]);
        let nested = [
            (inner.clone(), FileType::BundleFile),
            (gzip(&inner), FileType::GzipFile),
            (padded(b"UnityWebData1.0\0", 64), FileType::WebFile),
            (padded(b"PK\x03\x04", 64), FileType::ZipFile),
        ];
        for (nested_bytes, file_type) in nested {
            let first = serialized(&[1], 8);
            let bundle =
                unityfs_v8_entries(&[("ok.assets", &first), ("nested.bin", &nested_bytes)], &[]);
            let error = load_with(&bundle, |_| {}).unwrap_err();
            match error {
                UnityFsSnapshotError::UnsupportedInput(reason) => assert_eq!(
                    reason,
                    UnityFsUnsupportedInput::NestedContainer {
                        entry_ordinal: Some(1),
                        file_type,
                    }
                ),
                other => panic!("expected nested {file_type}, got {other}"),
            }
        }
    }

    #[test]
    fn rejects_a_v8_bundle_hidden_behind_an_opaque_prefix() {
        let inner = unityfs_v8_entries(&[("inner.assets", &serialized(&[1], 8))], &[]);
        let mut prefixed = b"opaque prefix ".to_vec();
        prefixed.extend_from_slice(&inner);
        // Ordinary detection still sees an opaque resource here.
        assert_eq!(
            crate::file_type::detect_file_type(&prefixed, u64::try_from(prefixed.len()).unwrap())
                .file_type,
            FileType::ResourceFile
        );
        let bundle = unityfs_v8_entries(
            &[
                ("ok.assets", &serialized(&[1], 8)),
                ("hidden.bin", &prefixed),
            ],
            &[],
        );
        match load_with(&bundle, |_| {}).unwrap_err() {
            UnityFsSnapshotError::UnsupportedInput(reason) => assert_eq!(
                reason,
                UnityFsUnsupportedInput::NestedContainer {
                    entry_ordinal: Some(1),
                    file_type: FileType::BundleFile,
                }
            ),
            other => panic!("expected a nested bundle, got {other}"),
        }

        // An opaque resource next to it still loads as a resource.
        let bundle = unityfs_v8_entries(
            &[
                ("ok.assets", &serialized(&[1], 8)),
                ("blob.resS", &resource(64)),
            ],
            &[],
        );
        assert_eq!(
            dispositions(&load(&bundle))[1],
            UnityFsEntryDisposition::Resource { resource_index: 0 }
        );
    }

    #[test]
    fn block_decode_failure_discards_the_whole_load() {
        let first = serialized(&[1, 2], 8);
        let second = serialized(&[3], 8);
        let parts = [("a.assets", first), ("b.assets", second)];
        let healthy = bundle_with_block_per_entry(&parts, &[true, true], &[]);
        assert_eq!(load(&healthy).entries().len(), 2);

        // The second block's decode fails while the entries are still being
        // materialized, before either is appended.
        let broken = bundle_with_block_per_entry(&parts, &[true, true], &[1]);
        let error = load_with(&broken, |_| {}).unwrap_err();
        assert!(
            matches!(&error, UnityFsSnapshotError::Load(inner) if inner.to_string().contains("LZ4")),
            "{error}"
        );

        // Both entries materialize and the first is appended; parsing the
        // second then fails on a duplicate Path ID. The partially built
        // collection is discarded with the error.
        let duplicate = [
            ("a.assets", serialized(&[1, 2], 8)),
            ("b.assets", serialized(&[3, 3], 8)),
        ];
        let late = bundle_with_block_per_entry(&duplicate, &[true, true], &[]);
        let error = load_with(&late, |_| {}).unwrap_err();
        assert!(
            matches!(&error, UnityFsSnapshotError::Load(inner)
                if inner.to_string().contains("duplicate Path ID")),
            "{error}"
        );

        // The ordinary loader may skip a failed input; the bounded one never does.
        let ordinary = AssetCollection::load_with_options(
            "root",
            Region::from_vec(broken.clone()),
            AssetLoadOptions {
                failure_policy: LoadFailurePolicy::SkipInput,
                ..AssetLoadOptions::default()
            },
        );
        assert!(ordinary.is_ok());
        assert!(load_with(&broken, |_| {}).is_err());

        // A failed load leaves no state behind for the next one.
        assert_eq!(load(&healthy).entries().len(), 2);
    }

    #[test]
    fn mixed_stored_and_lz4_blocks_map_like_stored_ones() {
        let parts = [
            ("a.assets", serialized(&[1, 2], 8)),
            ("blob.resS", resource(300)),
            ("b.assets", serialized(&[5], 40)),
        ];
        let stored = load(&bundle_with_block_per_entry(&parts, &[false; 3], &[]));
        let mixed = load(&bundle_with_block_per_entry(
            &parts,
            &[true, false, true],
            &[],
        ));
        assert_eq!(dispositions(&stored), dispositions(&mixed));
        assert_eq!(
            dispositions(&mixed),
            [
                UnityFsEntryDisposition::SerializedFile { file_index: 0 },
                UnityFsEntryDisposition::Resource { resource_index: 0 },
                UnityFsEntryDisposition::SerializedFile { file_index: 1 },
            ]
        );
        assert_eq!(object_ids(&mixed, 0), [1, 2]);
        assert_eq!(object_ids(&mixed, 1), [5]);
        assert_eq!(
            mixed.collection().resources()[0].region.len(),
            300,
            "the decoded resource keeps its declared size"
        );
    }

    #[test]
    fn defaults_equal_the_audit_limits_and_every_field_is_clamped() {
        let audit = UnityFsAuditLimits::default();
        let defaults = UnityFsRuntimeBudget::default();
        assert_eq!(
            defaults.maximum_snapshot_bytes,
            audit.maximum_snapshot_bytes
        );
        assert_eq!(
            defaults.maximum_uncompressed_bundle_bytes,
            audit.maximum_uncompressed_bundle_bytes
        );
        assert_eq!(defaults.maximum_entry_bytes, audit.maximum_entry_bytes);
        assert_eq!(
            defaults.maximum_total_entry_bytes,
            audit.maximum_total_entry_bytes
        );
        assert_eq!(
            defaults.maximum_metadata_bytes,
            audit.maximum_metadata_bytes
        );
        assert_eq!(defaults.maximum_blocks, audit.maximum_blocks);
        assert_eq!(defaults.maximum_entries, audit.maximum_entries);
        assert_eq!(
            defaults.maximum_objects_per_entry,
            audit.maximum_objects_per_entry
        );
        assert_eq!(defaults.maximum_total_objects, audit.maximum_total_objects);
        assert_eq!(
            defaults.maximum_total_parser_allocation_bytes,
            audit.maximum_total_parser_allocation_bytes
        );
        assert_eq!(
            defaults.maximum_compressed_block_bytes,
            audit.maximum_compressed_block_bytes
        );
        assert_eq!(
            defaults.maximum_decompressed_block_bytes,
            audit.maximum_decompressed_block_bytes
        );
        assert_eq!(
            defaults.maximum_block_attempts,
            audit.maximum_block_attempts
        );
        assert_eq!(defaults.maximum_block_checks, audit.maximum_block_checks);
        assert_eq!(
            defaults.maximum_post_load_object_bytes,
            audit.maximum_total_entry_bytes
        );
        assert_eq!(defaults.maximum_post_load_container_assignments, 1_000_000);
        assert_eq!(defaults.maximum_post_load_name_assignments, 1_000_000);
        assert_eq!(
            defaults.maximum_post_load_name_bytes,
            audit.maximum_total_materialized_string_bytes
        );
        assert_eq!(defaults.maximum_post_load_index_bytes, 256 * 1024 * 1024);
        assert_eq!(defaults.maximum_post_load_sprite_atlas_entries, 10_000_000);

        let raised = UnityFsRuntimeBudget {
            maximum_snapshot_bytes: u64::MAX,
            maximum_uncompressed_bundle_bytes: u64::MAX,
            maximum_entry_bytes: u64::MAX,
            maximum_total_entry_bytes: u64::MAX,
            maximum_metadata_bytes: u64::MAX,
            maximum_blocks: usize::MAX,
            maximum_entries: usize::MAX,
            maximum_objects_per_entry: usize::MAX,
            maximum_total_objects: usize::MAX,
            maximum_total_serialized_metadata_bytes: u64::MAX,
            maximum_total_types: usize::MAX,
            maximum_total_script_types: usize::MAX,
            maximum_total_externals: usize::MAX,
            maximum_total_reference_types: usize::MAX,
            maximum_total_type_dependencies: usize::MAX,
            maximum_total_type_tree_nodes: usize::MAX,
            maximum_total_type_tree_string_buffer_bytes: usize::MAX,
            maximum_total_materialized_string_bytes: usize::MAX,
            maximum_total_resolved_string_bytes: usize::MAX,
            maximum_total_parser_allocation_bytes: u64::MAX,
            maximum_compressed_block_bytes: u64::MAX,
            maximum_decompressed_block_bytes: u64::MAX,
            maximum_block_attempts: usize::MAX,
            maximum_block_checks: usize::MAX,
            maximum_post_load_object_bytes: u64::MAX,
            maximum_post_load_container_assignments: usize::MAX,
            maximum_post_load_name_assignments: usize::MAX,
            maximum_post_load_name_bytes: usize::MAX,
            maximum_post_load_index_bytes: usize::MAX,
            maximum_post_load_sprite_atlas_entries: usize::MAX,
        };
        assert_eq!(raised.hard_clamped(), defaults);

        let lowered = UnityFsRuntimeBudget {
            maximum_entries: 3,
            ..defaults
        };
        assert_eq!(lowered.hard_clamped(), lowered);
    }

    #[test]
    fn the_sprite_atlas_index_has_its_own_ceiling() {
        // Lowering object rows, which one Sprite packed by several atlases
        // can outgrow, leaves the atlas index ceiling alone.
        let few_rows = UnityFsRuntimeBudget {
            maximum_total_objects: 3,
            maximum_post_load_sprite_atlas_entries: 17,
            ..UnityFsRuntimeBudget::default()
        };
        assert_eq!(
            few_rows
                .asset_load_limits()
                .maximum_sprite_atlas_index_entries,
            17
        );
    }

    #[test]
    fn structural_limits_surface_as_load_errors() {
        let bundle = unityfs_v8_entries(
            &[
                ("a.assets", &serialized(&[1], 8)),
                ("b.assets", &serialized(&[2], 8)),
            ],
            &[],
        );
        load_with(&bundle, |budget| budget.maximum_entries = 2).unwrap();
        let error = load_with(&bundle, |budget| budget.maximum_entries = 1).unwrap_err();
        assert!(matches!(error, UnityFsSnapshotError::Load(_)), "{error}");
        let error = load_with(&bundle, |budget| budget.maximum_blocks = 0).unwrap_err();
        assert!(matches!(error, UnityFsSnapshotError::Load(_)), "{error}");
    }

    /// Source file with an `AssetBundle`, a `ResourceManager` and a named
    /// material plus one external, a target file, and an opaque resource: the
    /// shape that exercises name, container and cross-file indexing.
    fn container_bundle() -> Vec<u8> {
        let mut material = Vec::new();
        push_aligned_string(&mut material, "material");
        align_with_base(
            &mut material,
            asset_bundle_object().len() + resource_manager_object().len(),
            4,
        );
        let source = synthetic_v22_file(
            "2022.3.62f1",
            &[
                (142, 100, asset_bundle_object()),
                (147, 101, resource_manager_object()),
                (21, 1, material),
            ],
            &["archive:/nested/target.assets"],
        );
        let mut text_asset = Vec::new();
        push_aligned_string(&mut text_asset, "text");
        push_i32(&mut text_asset, 0);
        align_with_base(&mut text_asset, 0, 4);
        let mut game_object = Vec::new();
        push_i32(&mut game_object, 0);
        push_i32(&mut game_object, 0);
        push_aligned_string(&mut game_object, "game object");
        let target = synthetic_v22_file(
            "2022.3.62f1",
            &[(49, 2, text_asset), (1, 3, game_object)],
            &[],
        );
        unityfs_v8_entries(
            &[
                ("blob.resS", &resource(32)),
                ("source.assets", &source),
                ("Target.Assets", &target),
            ],
            &[],
        )
    }

    #[test]
    fn bounded_output_equals_the_ordinary_loader_including_indexes() {
        let bundle = container_bundle();
        let ordinary = AssetCollection::load("root", Region::from_vec(bundle.clone())).unwrap();
        let bounded = load(&bundle);

        assert_eq!(
            format!("{ordinary:?}"),
            format!("{:?}", bounded.collection())
        );
        assert_eq!(
            bounded
                .collection()
                .object_metadata(0, 100)
                .and_then(|metadata| metadata.name.as_deref()),
            Some("bundle-name")
        );
        assert_eq!(
            bounded
                .collection()
                .object_metadata(0, 1)
                .and_then(|metadata| metadata.container.as_deref()),
            Some("resource/local")
        );
        assert_eq!(
            bounded
                .collection()
                .object_metadata(1, 3)
                .and_then(|metadata| metadata.container.as_deref()),
            Some("bundle/external")
        );
    }

    #[test]
    fn unityfs_helper_with_default_entry_loads_through_the_mapping() {
        // `unityfs_v8` is the audit's single-entry builder; its entry is the
        // one-object serialized fixture and maps to file index 0.
        let load = load(&unityfs_v8(&serialized(&[77], 4), &[]));
        assert_eq!(load.file_index_for_entry(0), Some(0));
        assert_eq!(object_ids(&load, 0), [77]);
    }

    /// Asserts `limit` set to the measured use succeeds and one below it fails
    /// closed with `category`, discarding the whole load.
    fn assert_exact_boundary(
        bytes: &[u8],
        used: u64,
        category: UnityFsBudgetCategory,
        set: impl Fn(&mut UnityFsRuntimeBudget, u64),
    ) {
        assert!(used > 0, "{category:?} must be exercised by the fixture");
        load_with(bytes, |budget| set(budget, used)).unwrap();
        let error = load_with(bytes, |budget| set(budget, used - 1)).unwrap_err();
        match error {
            UnityFsSnapshotError::BudgetExceeded {
                category: found, ..
            } => {
                assert_eq!(found, category, "{category:?}");
            }
            other => panic!("{category:?}: expected BudgetExceeded, got {other}"),
        }
    }

    fn calibration_bundle() -> Vec<u8> {
        bundle_with_block_per_entry(
            &[
                ("a.assets", serialized(&[1, 2], 8)),
                ("blob.resS", resource(300)),
                ("b.assets", serialized(&[5, 6, 7], 40)),
            ],
            &[true, false, true],
            &[],
        )
    }

    #[test]
    fn size_and_materialization_budgets_are_exact() {
        let bytes = calibration_bundle();
        let usage = load(&bytes).usage();

        assert_exact_boundary(
            &bytes,
            u64::try_from(bytes.len()).unwrap(),
            UnityFsBudgetCategory::SnapshotBytes,
            |budget, value| budget.maximum_snapshot_bytes = value,
        );
        assert_exact_boundary(
            &bytes,
            usage.entry_bytes,
            UnityFsBudgetCategory::TotalEntryBytes,
            |budget, value| budget.maximum_total_entry_bytes = value,
        );
        let largest_entry = load(&bytes)
            .entries()
            .iter()
            .map(|entry| entry.entry_size)
            .max();
        assert_exact_boundary(
            &bytes,
            largest_entry.unwrap(),
            UnityFsBudgetCategory::EntryBytes,
            |budget, value| budget.maximum_entry_bytes = value,
        );
    }

    #[test]
    fn ordinary_loader_still_accepts_what_the_bounded_path_refuses() {
        let inner = unityfs_v8_entries(&[("inner.assets", &serialized(&[1], 8))], &[]);
        let nested = unityfs_v8_entries(&[("inner.bundle", &inner)], &[]);
        for bytes in [gzip(&inner), nested] {
            let ordinary = AssetCollection::load("root", Region::from_vec(bytes.clone())).unwrap();
            assert_eq!(ordinary.serialized_files().len(), 1);
            assert!(matches!(
                load_with(&bytes, |_| {}).unwrap_err(),
                UnityFsSnapshotError::UnsupportedInput(_)
            ));
        }
    }

    /// Entries stacked in one LZ4 block: the block is decoded and charged
    /// once, while every entry lookup is still charged its own checks.
    fn shared_block_bundle(files: usize) -> (Vec<u8>, usize) {
        let parts: Vec<Vec<u8>> = (0..files)
            .map(|index| serialized(&[i64::try_from(index).unwrap() + 1], 8))
            .collect();
        let stream = parts.concat();
        let compressed = lz4_literals(&stream);
        let mut offset = 0_u64;
        let names: Vec<String> = (0..files).map(|index| format!("{index}.assets")).collect();
        let entries: Vec<(&str, u64, u64)> = parts
            .iter()
            .zip(&names)
            .map(|(part, name)| {
                let entry = (name.as_str(), offset, u64::try_from(part.len()).unwrap());
                offset += entry.2;
                entry
            })
            .collect();
        let bundle =
            unityfs_v8_lz4_block(u32::try_from(stream.len()).unwrap(), &compressed, &entries);
        (bundle, compressed.len())
    }

    #[test]
    fn shared_blocks_decode_once_but_every_entry_lookup_is_checked() {
        let (two, compressed_length) = shared_block_bundle(2);
        let (four, _) = shared_block_bundle(4);
        let two_usage = load(&two).usage();
        let four_usage = load(&four).usage();

        assert_eq!(two_usage.block_attempts, 1);
        assert_eq!(four_usage.block_attempts, 1);
        assert_eq!(
            two_usage.block_compressed_bytes,
            u64::try_from(compressed_length).unwrap()
        );
        assert!(two_usage.block_checks > 0);
        assert!(
            four_usage.block_checks > two_usage.block_checks,
            "{four_usage:?} vs {two_usage:?}"
        );
        // Every entry lookup counts, so the check budget is exact too.
        assert_exact_boundary(
            &four,
            u64::try_from(four_usage.block_checks).unwrap(),
            UnityFsBudgetCategory::BlockWork,
            |budget, value| budget.maximum_block_checks = usize::try_from(value).unwrap(),
        );
    }

    #[test]
    fn block_work_budgets_are_exact() {
        let bytes = calibration_bundle();
        let usage = load(&bytes).usage();
        assert_eq!(usage.block_attempts, 3);

        assert_exact_boundary(
            &bytes,
            usage.block_compressed_bytes,
            UnityFsBudgetCategory::BlockWork,
            |budget, value| budget.maximum_compressed_block_bytes = value,
        );
        assert_exact_boundary(
            &bytes,
            usage.block_decompressed_bytes,
            UnityFsBudgetCategory::BlockWork,
            |budget, value| budget.maximum_decompressed_block_bytes = value,
        );
        assert_exact_boundary(
            &bytes,
            u64::try_from(usage.block_attempts).unwrap(),
            UnityFsBudgetCategory::BlockWork,
            |budget, value| budget.maximum_block_attempts = usize::try_from(value).unwrap(),
        );
        assert_exact_boundary(
            &bytes,
            u64::try_from(usage.block_checks).unwrap(),
            UnityFsBudgetCategory::BlockWork,
            |budget, value| budget.maximum_block_checks = usize::try_from(value).unwrap(),
        );
        // The three blocks tile the stream, so the declared uncompressed
        // bundle size equals the bytes decoded.
        assert_exact_boundary(
            &bytes,
            usage.block_decompressed_bytes,
            UnityFsBudgetCategory::UncompressedBundleBytes,
            |budget, value| budget.maximum_uncompressed_bundle_bytes = value,
        );
    }

    #[test]
    fn object_and_serialized_parser_budgets_are_exact() {
        let bytes = calibration_bundle();
        let usage = load(&bytes).usage();
        assert_eq!(usage.objects, 5);

        assert_exact_boundary(
            &bytes,
            u64::try_from(usage.objects).unwrap(),
            UnityFsBudgetCategory::Objects,
            |budget, value| budget.maximum_total_objects = usize::try_from(value).unwrap(),
        );
        // The largest serialized entry has three objects.
        assert_exact_boundary(
            &bytes,
            3,
            UnityFsBudgetCategory::Objects,
            |budget, value| budget.maximum_objects_per_entry = usize::try_from(value).unwrap(),
        );
        assert_exact_boundary(
            &bytes,
            usage.serialized_metadata_bytes,
            UnityFsBudgetCategory::SerializedParserWork,
            |budget, value| budget.maximum_total_serialized_metadata_bytes = value,
        );
        assert_exact_boundary(
            &bytes,
            usage.serialized_parser_allocation_bytes,
            UnityFsBudgetCategory::SerializedParserWork,
            |budget, value| budget.maximum_total_parser_allocation_bytes = value,
        );
        // One type row per serialized file.
        assert_exact_boundary(
            &bytes,
            2,
            UnityFsBudgetCategory::SerializedParserWork,
            |budget, value| budget.maximum_total_types = usize::try_from(value).unwrap(),
        );
        assert_exact_boundary(
            &bytes,
            usage.post_load_object_bytes,
            UnityFsBudgetCategory::PostLoadObjectBytes,
            |budget, value| budget.maximum_post_load_object_bytes = value,
        );
        assert_eq!(usage.post_load_object_bytes, 2 * 8 + 3 * 40);
    }

    #[test]
    fn cross_file_parsing_budgets_count_externals_and_types() {
        let bytes = container_bundle();
        // The source file declares one external; its three and the target's
        // two type rows are five in total.
        assert_exact_boundary(
            &bytes,
            1,
            UnityFsBudgetCategory::SerializedParserWork,
            |budget, value| budget.maximum_total_externals = usize::try_from(value).unwrap(),
        );
        assert_exact_boundary(
            &bytes,
            5,
            UnityFsBudgetCategory::SerializedParserWork,
            |budget, value| budget.maximum_total_types = usize::try_from(value).unwrap(),
        );
    }

    /// Smallest `value` in `0..=upper` for which `passes` holds, assuming the
    /// result is monotonic; the value below it must fail.
    fn smallest_passing(upper: u64, passes: impl Fn(u64) -> bool) -> u64 {
        assert!(passes(upper), "the generous limit {upper} must pass");
        let (mut low, mut high) = (0, upper);
        while low < high {
            let middle = low + (high - low) / 2;
            if passes(middle) {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        low
    }

    #[test]
    fn indexing_limits_fail_closed_at_their_smallest_passing_value() {
        let bytes = container_bundle();
        let cases: [(&str, u64, BudgetSetter); 4] = [
            ("container assignments", 64, |budget, value| {
                budget.maximum_post_load_container_assignments = usize::try_from(value).unwrap();
            }),
            ("name assignments", 64, |budget, value| {
                budget.maximum_post_load_name_assignments = usize::try_from(value).unwrap();
            }),
            ("name bytes", 4096, |budget, value| {
                budget.maximum_post_load_name_bytes = usize::try_from(value).unwrap();
            }),
            ("index bytes", 1 << 20, |budget, value| {
                budget.maximum_post_load_index_bytes = usize::try_from(value).unwrap();
            }),
        ];
        for (label, upper, set) in cases {
            let smallest = smallest_passing(upper, |value| {
                load_with(&bytes, |budget| set(budget, value)).is_ok()
            });
            assert!(smallest > 0, "{label} must be exercised by the fixture");
            let error = load_with(&bytes, |budget| set(budget, smallest - 1)).unwrap_err();
            assert!(
                matches!(error, UnityFsSnapshotError::Load(_)),
                "{label}: {error}"
            );
        }
    }

    /// Bytes of every object name the collection retains.
    fn retained_name_bytes(collection: &AssetCollection) -> usize {
        collection
            .serialized_files()
            .iter()
            .enumerate()
            .flat_map(|(file_index, loaded)| {
                loaded
                    .file
                    .objects
                    .iter()
                    .map(move |object| (file_index, object.path_id))
            })
            .filter_map(|(file_index, path_id)| {
                collection
                    .object_metadata(file_index, path_id)
                    .and_then(|metadata| metadata.name.as_deref())
                    .map(str::len)
            })
            .sum()
    }

    #[test]
    fn retained_names_never_exceed_the_name_byte_budget() {
        let bytes = container_bundle();
        let set = |budget: &mut UnityFsRuntimeBudget, value: u64| {
            budget.maximum_post_load_name_bytes = usize::try_from(value).unwrap();
        };
        let smallest = smallest_passing(4096, |value| {
            load_with(&bytes, |budget| set(budget, value)).is_ok()
        });
        let load = load_with(&bytes, |budget| set(budget, smallest)).unwrap();
        // The AssetBundle's m_AssetBundleName ("bundle-name") replaces its
        // charged m_Name ("root"); the replacement must be paid for as well.
        assert_eq!(
            load.collection()
                .object_metadata(0, 100)
                .and_then(|metadata| metadata.name.as_deref()),
            Some("bundle-name")
        );
        let retained = retained_name_bytes(load.collection());
        assert!(
            retained <= usize::try_from(smallest).unwrap(),
            "{retained} retained name bytes under a {smallest}-byte budget"
        );
    }

    #[test]
    fn uncompressed_stream_limit_is_classified_alike_for_any_block_layout() {
        let one_block = bundle_with_block_per_entry(&[("a", resource(300))], &[false], &[]);
        let two_blocks = bundle_with_block_per_entry(
            &[("a", resource(150)), ("b", resource(150))],
            &[false, false],
            &[],
        );
        for bytes in [&one_block, &two_blocks] {
            load(bytes);
            let error = load_with(bytes, |budget| {
                budget.maximum_uncompressed_bundle_bytes = 299;
            })
            .unwrap_err();
            assert!(
                matches!(
                    error,
                    UnityFsSnapshotError::BudgetExceeded {
                        category: UnityFsBudgetCategory::UncompressedBundleBytes,
                        ..
                    }
                ),
                "{error}"
            );
        }
    }

    #[test]
    fn storage_blocks_this_path_cannot_read_are_refused_even_when_unread() {
        let stored = (resource(16), 0_u16);
        load(&bundle_with_unread_blocks(&[
            stored.clone(),
            (resource(8), 0),
        ]));
        // A valid LZ4 block carrying the UnityCN marker would decode without
        // its key; it is refused instead, read or not.
        let marked_lz4 = (lz4_literals(b"marked"), 0x100 | 2);
        let cases = [
            (vec![stored.clone(), (resource(8), 6)], "Oodle"),
            (vec![stored.clone(), (resource(8), 4)], "Lzham"),
            (vec![stored.clone(), (resource(8), 0x3f)], "Unknown"),
            (vec![stored.clone(), marked_lz4.clone()], "UnityCN"),
            (vec![marked_lz4, stored.clone()], "UnityCN"),
        ];
        for (blocks, expected) in cases {
            let error = load_with(&bundle_with_unread_blocks(&blocks), |_| {}).unwrap_err();
            assert!(
                matches!(&error, UnityFsSnapshotError::Load(crate::Error::Unsupported(message))
                    if message.contains(expected)),
                "{expected}: {error}"
            );
        }
    }

    #[test]
    fn unreadable_sprite_atlases_are_omitted_like_the_ordinary_loader_and_counted() {
        let atlas_class = crate::sprite_atlas::SPRITE_ATLAS_CLASS_ID;
        // A readable name followed by nothing: the atlas body cannot be read.
        let mut payload = Vec::new();
        push_aligned_string(&mut payload, "atlas");
        let file = synthetic_v22_file("2022.3.62f1", &[(atlas_class, 1, payload)], &[]);
        let bundle = unityfs_v8_entries(&[("atlas.assets", &file)], &[]);
        let ordinary = AssetCollection::load("root", Region::from_vec(bundle.clone())).unwrap();
        let bounded = load(&bundle);
        assert_eq!(
            format!("{ordinary:?}"),
            format!("{:?}", bounded.collection())
        );
        assert_eq!(bounded.usage().omitted_sprite_atlases, 1);
        assert_eq!(load(&container_bundle()).usage().omitted_sprite_atlases, 0);
    }

    #[test]
    fn only_zero_padding_may_follow_known_blocks_info_and_metadata_fields() {
        let loadable = |metadata_tail: &[u8]| {
            let mut file = serialized_v22(&[1], &[(0, 8)], metadata_tail);
            file[CLASS_ID_OFFSET..CLASS_ID_OFFSET + 4]
                .copy_from_slice(&TRANSFORM_CLASS_ID.to_le_bytes());
            file
        };
        let unverified = |error: UnityFsSnapshotError| {
            matches!(&error, UnityFsSnapshotError::Load(crate::Error::Unsupported(message))
                if message.contains("not zero padding"))
        };

        // Zero padding after the known fields still loads on both levels.
        load(&unityfs_v8(&loadable(&[]), &[0, 0]));
        load(&unityfs_v8(&loadable(&[0, 0]), &[]));

        // Unverified bytes are refused, before any entry for the bundle.
        let bundle_tail = unityfs_v8(&loadable(&[]), &[0, 0x7f]);
        assert!(unverified(load_with(&bundle_tail, |_| {}).unwrap_err()));
        let metadata_tail = unityfs_v8(&loadable(&[0x7f]), &[]);
        assert!(unverified(load_with(&metadata_tail, |_| {}).unwrap_err()));

        // The ordinary loader keeps accepting both.
        for bytes in [bundle_tail, metadata_tail] {
            AssetCollection::load("root", Region::from_vec(bytes)).unwrap();
        }
    }

    #[test]
    fn a_caller_version_override_reaches_stripped_serialized_files() {
        let stripped = synthetic_v22_file("0.0.0", &[(TRANSFORM_CLASS_ID, 1, vec![0; 8])], &[]);
        let bundle = unityfs_v8_entries(&[("stripped.assets", &stripped)], &[]);
        let version = |load: &UnityFsSnapshotLoad| {
            load.collection().serialized_files()[0]
                .file
                .unity_version
                .clone()
        };

        let hinted = load(&bundle);
        assert_ne!(version(&hinted).full_version, "0.0.0");

        let explicit = crate::unity_version::UnityVersion::new(2022, 3, 62);
        let options = UnityFsRuntimeOptions {
            unity_version_override: Some(explicit.clone()),
            ..UnityFsRuntimeOptions::default()
        };
        let overridden = AssetCollection::load_unityfs_v8_snapshot(
            "root",
            bundle.clone(),
            sha256(&bundle),
            options,
        )
        .unwrap();
        assert_eq!(version(&overridden), explicit);

        // The override matches the ordinary loader's option exactly.
        let ordinary = AssetCollection::load_with_options(
            "root",
            Region::from_vec(bundle),
            AssetLoadOptions {
                unity_version_override: Some(explicit),
                ..AssetLoadOptions::default()
            },
        )
        .unwrap();
        assert_eq!(
            format!("{ordinary:?}"),
            format!("{:?}", overridden.collection())
        );
    }

    #[test]
    fn tiny_metadata_budget_rejects_the_bundle_and_serialized_headers() {
        let bytes = calibration_bundle();
        load(&bytes);
        let error = load_with(&bytes, |budget| budget.maximum_metadata_bytes = 8).unwrap_err();
        assert!(
            matches!(
                error,
                UnityFsSnapshotError::Load(_) | UnityFsSnapshotError::BudgetExceeded { .. }
            ),
            "{error}"
        );
    }
}
