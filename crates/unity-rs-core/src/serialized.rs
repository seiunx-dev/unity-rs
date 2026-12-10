use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{Read, Seek};
use std::rc::Rc;
use std::str::FromStr;

use crate::endian::{Endian, EndianReader, checked_length};
use crate::serialized_file::{SerializedFileFormatVersion, SerializedFileHeader};
use crate::source::{Region, RegionCursor};
use crate::unity_version::UnityVersion;
use crate::{Error, Result};

const UNKNOWN_PLATFORM: i32 = 9_999;
const NO_TARGET_PLATFORM: i32 = -2;
const TEXT_ASSET_CLASS_ID: i32 = 49;
pub const ASSET_BUNDLE_CLASS_ID: i32 = 142;
pub const RESOURCE_MANAGER_CLASS_ID: i32 = 147;
pub const PRELOAD_DATA_CLASS_ID: i32 = 150;

/// Defensive limits for the object payload metadata that supplies `AssetStudio`'s container index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerMetadataReadLimits {
    pub maximum_preload_references: usize,
    pub maximum_container_entries: usize,
    pub maximum_dependencies: usize,
    pub maximum_class_version_entries: usize,
    pub maximum_string_bytes: usize,
    pub maximum_total_string_bytes: usize,
}

impl Default for ContainerMetadataReadLimits {
    fn default() -> Self {
        Self {
            maximum_preload_references: 1_000_000,
            maximum_container_entries: 1_000_000,
            maximum_dependencies: 1_000_000,
            maximum_class_version_entries: 1_000_000,
            maximum_string_bytes: 16 * 1024 * 1024,
            maximum_total_string_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Defensive limits for untrusted serialized-file metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SerializedParseLimits {
    pub maximum_metadata_bytes: u64,
    pub maximum_types: usize,
    pub maximum_objects: usize,
    pub maximum_script_types: usize,
    pub maximum_externals: usize,
    pub maximum_reference_types: usize,
    pub maximum_type_tree_nodes: usize,
    pub maximum_total_type_tree_nodes: usize,
    pub maximum_type_tree_depth: usize,
    pub maximum_string_buffer_bytes: usize,
    pub maximum_total_string_buffer_bytes: usize,
    pub maximum_string_bytes: usize,
    pub maximum_materialized_metadata_string_bytes: usize,
    pub maximum_resolved_type_tree_string_bytes: usize,
    pub maximum_type_dependencies: usize,
}

#[derive(Debug, Clone, Default)]
pub struct SerializedOpenOptions {
    pub limits: SerializedParseLimits,
    /// A caller-supplied version, equivalent to the managed reader's
    /// `CustomUnityVersion`. It outranks everything the file itself declares.
    pub unity_version_override: Option<UnityVersion>,
    /// The revision recorded by the enclosing bundle, if this file came from
    /// one. Unlike the override, this is only consulted when the file cannot
    /// speak for itself: see [`SerializedFile::open_with_options`].
    pub bundle_version_hint: Option<UnityVersion>,
    /// Reject classes whose standard-Unity version is above the verified
    /// ceiling instead of attempting the newest known layout. The default is
    /// lenient; see `version_gate` for the exact error contract.
    pub strict_unity_versions: bool,
}

impl Default for SerializedParseLimits {
    fn default() -> Self {
        Self {
            maximum_metadata_bytes: 512 * 1024 * 1024,
            maximum_types: 1_000_000,
            maximum_objects: 10_000_000,
            maximum_script_types: 1_000_000,
            maximum_externals: 1_000_000,
            maximum_reference_types: 1_000_000,
            maximum_type_tree_nodes: 2_000_000,
            maximum_total_type_tree_nodes: 2_000_000,
            maximum_type_tree_depth: 256,
            maximum_string_buffer_bytes: 256 * 1024 * 1024,
            maximum_total_string_buffer_bytes: 256 * 1024 * 1024,
            maximum_string_bytes: 16 * 1024 * 1024,
            maximum_materialized_metadata_string_bytes: 64 * 1024 * 1024,
            maximum_resolved_type_tree_string_bytes: 64 * 1024 * 1024,
            maximum_type_dependencies: 2_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerializedType {
    pub class_id: i32,
    pub is_stripped_type: bool,
    pub script_type_index: i16,
    pub script_id: Option<[u8; 16]>,
    pub old_type_hash: Option<[u8; 16]>,
    pub type_tree: Option<TypeTree>,
    pub type_dependencies: Vec<i32>,
    pub class_name: Option<String>,
    pub namespace: Option<String>,
    pub assembly_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeTree {
    pub nodes: Vec<TypeTreeNode>,
    pub string_buffer: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeTreeNode {
    pub type_name: String,
    pub field_name: String,
    pub byte_size: i32,
    pub index: i32,
    pub type_flags: i32,
    pub version: i32,
    pub meta_flags: i32,
    pub level: u32,
    pub type_string_offset: Option<u32>,
    pub name_string_offset: Option<u32>,
    pub reference_type_hash: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub path_id: i64,
    pub byte_start: u64,
    pub byte_size: u64,
    pub type_id: i32,
    pub class_id: i32,
    pub serialized_type_index: Option<usize>,
    pub destroyed: u16,
    pub stripped: u8,
    pub script_type_index: Option<i16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptIdentifier {
    pub local_serialized_file_index: i32,
    pub local_identifier_in_file: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalFile {
    pub prefix: Option<String>,
    pub guid: Option<[u8; 16]>,
    pub kind: Option<i32>,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextAsset {
    pub path_id: i64,
    pub name: String,
    pub script: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectReference {
    pub file_id: i32,
    pub path_id: i64,
}

impl ObjectReference {
    #[must_use]
    pub const fn is_null(self) -> bool {
        self.path_id == 0 || self.file_id < 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBundleContainerEntry {
    pub key: String,
    pub preload_index: usize,
    pub preload_size: usize,
    pub asset: ObjectReference,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetBundleMetadata {
    /// Effective bundle name used by the loader: `asset_bundle_name` when it
    /// is present and non-empty, otherwise the inherited `NamedObject` name.
    pub name: String,
    pub object_name: String,
    pub asset_bundle_name: Option<String>,
    pub preload_table: Vec<ObjectReference>,
    pub container: Vec<AssetBundleContainerEntry>,
    pub dependencies: Vec<String>,
    pub is_streamed_scene_asset_bundle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceManagerContainerEntry {
    pub key: String,
    pub asset: ObjectReference,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceManagerMetadata {
    pub container: Vec<ResourceManagerContainerEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreloadDataMetadata {
    pub name: String,
    pub assets: Vec<ObjectReference>,
}

/// A parsed Unity serialized file whose lazy object payloads remain bound to
/// the exact source region from which the metadata was read.
#[derive(Debug, Clone)]
pub struct SerializedFile {
    region: Region,
    pub header: SerializedFileHeader,
    pub unity_version_string: String,
    pub unity_version: UnityVersion,
    pub target_platform: i32,
    pub type_tree_enabled: bool,
    pub types: Vec<SerializedType>,
    pub big_id_enabled: i32,
    pub objects: Vec<ObjectInfo>,
    pub script_types: Vec<ScriptIdentifier>,
    pub externals: Vec<ExternalFile>,
    pub reference_types: Vec<SerializedType>,
    pub user_information: String,
    /// Carried from [`SerializedOpenOptions::strict_unity_versions`] so every
    /// per-class version gate sees the caller's choice.
    pub strict_unity_versions: bool,
}

/// Why an object table was refused under a caller-supplied object budget.
/// The declared rows were charged against the shared budget either way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectTableDenial {
    /// The table declares more rows than the per-entry ceiling allows; the
    /// shared budget still covered them.
    PerEntry { declared: usize, limit: usize },
    /// The table declares more rows than the shared budget had left.
    Shared { declared: usize, remaining: usize },
}

impl std::fmt::Display for ObjectTableDenial {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PerEntry { declared, limit } => write!(
                formatter,
                "serialized object table declares {declared} rows; the per-entry ceiling is {limit}"
            ),
            Self::Shared {
                declared,
                remaining,
            } => write!(
                formatter,
                "serialized object table declares {declared} rows; the shared object budget has {remaining} left"
            ),
        }
    }
}

/// The result of an open under an object budget: the parsed value, or the
/// object-table denial that stopped it.
pub(crate) type ObjectBudgeted<T> = std::result::Result<T, ObjectTableDenial>;

pub(crate) struct SerializedFileObservation {
    pub(crate) file: SerializedFile,
    pub(crate) metadata_known_bytes_consumed: u64,
    pub(crate) metadata_declared_bytes: u64,
}

/// Hard-capped cumulative parser-work ceilings for a sequence of observation
/// parses. The ordinary loader never receives this budget. Individual files
/// retain their `SerializedParseLimits`; these totals also bound repeated work
/// across files before record vectors or strings are allocated. Row vectors
/// reserve twice their element-size estimate, the type index reserves three
/// times its key/value estimate, string bytes reserve up to 3x raw UTF-8 bytes
/// (replacement expansion), and all such allocations consume
/// `allocation_bytes`. These are conservative logical reservations, not RSS.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SerializedObservationLimits {
    pub(crate) metadata_bytes: u64,
    pub(crate) types: usize,
    pub(crate) script_types: usize,
    pub(crate) externals: usize,
    pub(crate) reference_types: usize,
    pub(crate) type_dependencies: usize,
    pub(crate) type_tree_nodes: usize,
    pub(crate) type_tree_string_buffer_bytes: usize,
    /// String-byte reservations include a 3x upper bound for UTF-8 replacement.
    pub(crate) materialized_string_bytes: usize,
    pub(crate) resolved_string_bytes: usize,
    /// Conservative cumulative allocation reservation, not RSS measurement.
    pub(crate) allocation_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum ObservationBudgetKind {
    MetadataBytes,
    Types,
    ScriptTypes,
    Externals,
    ReferenceTypes,
    TypeDependencies,
    TypeTreeNodes,
    TypeTreeStringBufferBytes,
    MaterializedStringBytes,
    ResolvedStringBytes,
    AllocationBytes,
}

impl ObservationBudgetKind {
    const COUNT: usize = 11;

    const fn label(self) -> &'static str {
        match self {
            Self::MetadataBytes => "serialized metadata bytes",
            Self::Types => "serialized types",
            Self::ScriptTypes => "serialized script types",
            Self::Externals => "serialized externals",
            Self::ReferenceTypes => "serialized reference types",
            Self::TypeDependencies => "serialized type dependencies",
            Self::TypeTreeNodes => "serialized type-tree nodes",
            Self::TypeTreeStringBufferBytes => "serialized type-tree string-buffer bytes",
            Self::MaterializedStringBytes => "serialized materialized-string bytes",
            Self::ResolvedStringBytes => "serialized resolved-string bytes",
            Self::AllocationBytes => "serialized parser allocation bytes",
        }
    }
}

#[derive(Debug)]
struct SerializedObservationBudgetState {
    limits: [u64; ObservationBudgetKind::COUNT],
    used: [u64; ObservationBudgetKind::COUNT],
    exhausted: Option<ObservationBudgetKind>,
}

/// One shared, non-refundable work ledger for all serialized entries in an
/// audit. Clones refer to the same counters; a failed parse never resets them.
#[derive(Debug, Clone)]
pub(crate) struct SerializedObservationBudget {
    state: Rc<RefCell<SerializedObservationBudgetState>>,
}

impl SerializedObservationBudget {
    pub(crate) fn new(limits: SerializedObservationLimits) -> Self {
        let limits = [
            limits.metadata_bytes,
            usize_as_u64(limits.types),
            usize_as_u64(limits.script_types),
            usize_as_u64(limits.externals),
            usize_as_u64(limits.reference_types),
            usize_as_u64(limits.type_dependencies),
            usize_as_u64(limits.type_tree_nodes),
            usize_as_u64(limits.type_tree_string_buffer_bytes),
            usize_as_u64(limits.materialized_string_bytes),
            usize_as_u64(limits.resolved_string_bytes),
            limits.allocation_bytes,
        ];
        Self {
            state: Rc::new(RefCell::new(SerializedObservationBudgetState {
                limits,
                used: [0; ObservationBudgetKind::COUNT],
                exhausted: None,
            })),
        }
    }

    fn charge(&self, kind: ObservationBudgetKind, amount: u64) -> Result<()> {
        let mut state = self.state.borrow_mut();
        if let Some(exhausted) = state.exhausted {
            return Err(observation_budget_error(exhausted));
        }
        let index = kind as usize;
        let limit = state.limits[index];
        let Some(next) = state.used[index].checked_add(amount) else {
            state.used[index] = limit;
            state.exhausted = Some(kind);
            return Err(observation_budget_error(kind));
        };
        if next > limit {
            // Reserve the entire remaining quota on denial. Later entries may
            // not retry a denied amount or make a failed parse look complete.
            state.used[index] = limit;
            state.exhausted = Some(kind);
            return Err(observation_budget_error(kind));
        }
        state.used[index] = next;
        Ok(())
    }

    pub(crate) fn exceeded(&self) -> Option<(&'static str, u64, u64)> {
        let state = self.state.borrow();
        let kind = state.exhausted?;
        let index = kind as usize;
        Some((kind.label(), state.used[index], state.limits[index]))
    }

    fn used(&self, kind: ObservationBudgetKind) -> u64 {
        self.state.borrow().used[kind as usize]
    }

    /// Serialized metadata bytes charged so far, including bytes spent by
    /// failed parses. Reported by the opt-in bounded runtime loader.
    pub(crate) fn metadata_bytes_used(&self) -> u64 {
        self.used(ObservationBudgetKind::MetadataBytes)
    }

    /// Conservative parser-allocation bytes charged so far (a logical
    /// estimate, not RSS).
    pub(crate) fn allocation_bytes_used(&self) -> u64 {
        self.used(ObservationBudgetKind::AllocationBytes)
    }
}

fn observation_budget_error(kind: ObservationBudgetKind) -> Error {
    Error::invalid_data(format!(
        "shared serialized observation {} budget exceeded",
        kind.label()
    ))
}

fn usize_as_u64(value: usize) -> u64 {
    u64::try_from(value).unwrap_or(u64::MAX)
}

#[derive(Debug, Default)]
struct SerializedParseBudget {
    type_tree_nodes: usize,
    type_tree_string_buffer_bytes: usize,
    resolved_type_tree_string_bytes: usize,
    materialized_metadata_string_bytes: usize,
    type_dependencies: usize,
    materialized_string_reservation_bytes: usize,
    resolved_string_reservation_bytes: usize,
    observation: Option<SerializedObservationBudget>,
}

impl SerializedParseBudget {
    fn charge_rows<T>(&self, kind: ObservationBudgetKind, count: usize) -> Result<()> {
        let Some(observation) = &self.observation else {
            return Ok(());
        };
        observation.charge(kind, usize_as_u64(count))?;
        self.charge_array_allocation::<T>(count)
    }

    fn charge_array_allocation<T>(&self, count: usize) -> Result<()> {
        let Some(observation) = &self.observation else {
            return Ok(());
        };
        let allocation_bytes = count
            .checked_mul(std::mem::size_of::<T>())
            .and_then(|bytes| bytes.checked_mul(2))
            .ok_or_else(|| {
                Error::invalid_data("serialized observation allocation estimate overflowed")
            })?;
        observation.charge(
            ObservationBudgetKind::AllocationBytes,
            usize_as_u64(allocation_bytes),
        )
    }

    fn charge_allocation(&self, bytes: usize) -> Result<()> {
        if let Some(observation) = &self.observation {
            observation.charge(ObservationBudgetKind::AllocationBytes, usize_as_u64(bytes))?;
        }
        Ok(())
    }

    fn charge_type_dependencies(&mut self, count: usize, per_file_limit: usize) -> Result<()> {
        if self.observation.is_some() {
            let next = self
                .type_dependencies
                .checked_add(count)
                .ok_or_else(|| Error::invalid_data("per-file type dependency count overflowed"))?;
            if next > per_file_limit {
                return Err(Error::invalid_data(format!(
                    "serialized file type dependencies exceed the {per_file_limit} per-file observation limit"
                )));
            }
            self.type_dependencies = next;
        }
        self.charge_rows::<i32>(ObservationBudgetKind::TypeDependencies, count)
    }
}

struct OpenSerializedMetadata {
    header: SerializedFileHeader,
    metadata_start: u64,
    reader: EndianReader<RegionCursor>,
    budget: SerializedParseBudget,
}

struct SerializedPreamble {
    unity_version_string: String,
    unity_version: UnityVersion,
    target_platform: i32,
    type_tree_enabled: bool,
}

fn open_serialized_metadata(
    region: &Region,
    limits: SerializedParseLimits,
    observation: Option<SerializedObservationBudget>,
) -> Result<OpenSerializedMetadata> {
    let mut root_reader = EndianReader::new(region.cursor(), Endian::Big);
    let header = SerializedFileHeader::read(&mut root_reader)?;
    validate_serialized_format(header.version)?;
    let declared = header.metadata_range()?;
    let metadata_start = root_reader.position()?;
    let metadata_length = declared
        .end
        .checked_sub(metadata_start)
        .ok_or_else(|| Error::invalid_data("serialized metadata ends before it starts"))?;
    if metadata_length > limits.maximum_metadata_bytes {
        return Err(Error::invalid_data(format!(
            "serialized metadata is {metadata_length} bytes, exceeding limit {}",
            limits.maximum_metadata_bytes
        )));
    }
    if let Some(budget) = &observation {
        budget.charge(ObservationBudgetKind::MetadataBytes, metadata_length)?;
    }
    let metadata = region.subregion(metadata_start, metadata_length)?;
    let endian = if header.endianness == 0 {
        Endian::Little
    } else {
        Endian::Big
    };
    Ok(OpenSerializedMetadata {
        header,
        metadata_start,
        reader: EndianReader::new(metadata.cursor(), endian),
        budget: SerializedParseBudget {
            observation,
            ..SerializedParseBudget::default()
        },
    })
}

fn validate_serialized_format(version: SerializedFileFormatVersion) -> Result<()> {
    if version.0 < 5 {
        return Err(Error::unsupported(format!(
            "serialized format version {version} metadata"
        )));
    }
    if version > SerializedFileFormatVersion::LARGE_FILES_SUPPORT {
        return Err(Error::unsupported(format!(
            "serialized format version {version} metadata; newest implemented version is {}",
            SerializedFileFormatVersion::LARGE_FILES_SUPPORT
        )));
    }
    Ok(())
}

fn read_serialized_preamble(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
    unity_version_override: Option<UnityVersion>,
    bundle_version_hint: Option<UnityVersion>,
) -> Result<SerializedPreamble> {
    let unity_version_string = if version.0 >= 7 {
        read_metadata_string(reader, "serialized Unity version", limits, budget)?
    } else {
        "2.5.0f1".to_owned()
    };
    let detected = parse_declared_unity_version(&unity_version_string);
    let unity_version = unity_version_override
        .or_else(|| {
            (version.0 < 7 || detected.is_none())
                .then_some(bundle_version_hint)
                .flatten()
        })
        .or(detected)
        .unwrap_or_default();
    let target_platform = if version.0 >= 8 {
        reader.read_i32()?
    } else {
        UNKNOWN_PLATFORM
    };
    let type_tree_enabled = if version >= SerializedFileFormatVersion::HAS_TYPE_TREE_HASHES {
        reader.read_bool()?
    } else {
        true
    };
    Ok(SerializedPreamble {
        unity_version_string,
        unity_version,
        target_platform,
        type_tree_enabled,
    })
}

fn parse_declared_unity_version(value: &str) -> Option<UnityVersion> {
    if value.is_empty() || value == "0.0.0" {
        None
    } else {
        UnityVersion::from_str(value).ok()
    }
}

fn read_serialized_types(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    type_tree_enabled: bool,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<(Vec<SerializedType>, HashMap<i32, usize>)> {
    let count = read_record_count(
        reader,
        limits.maximum_types,
        "serialized type",
        minimum_serialized_type_size(version, type_tree_enabled, false),
    )?;
    budget.charge_rows::<SerializedType>(ObservationBudgetKind::Types, count)?;
    let mut types = reserve_vec(count, "serialized types")?;
    for _ in 0..count {
        types.push(read_serialized_type(
            reader,
            version,
            type_tree_enabled,
            false,
            limits,
            budget,
        )?);
    }
    let mut index = HashMap::new();
    let index_allocation_bytes = types
        .len()
        .checked_mul(std::mem::size_of::<(i32, usize)>())
        .and_then(|bytes| bytes.checked_mul(3))
        .ok_or_else(|| Error::invalid_data("serialized type index estimate overflowed"))?;
    budget.charge_allocation(index_allocation_bytes)?;
    index
        .try_reserve(types.len())
        .map_err(|error| Error::invalid_data(format!("cannot allocate type index: {error}")))?;
    for (position, kind) in types.iter().enumerate() {
        index.entry(kind.class_id).or_insert(position);
    }
    Ok((types, index))
}

fn read_big_id_enabled(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
) -> Result<i32> {
    if (7..14).contains(&version.0) {
        reader.read_i32()
    } else {
        Ok(0)
    }
}

#[allow(clippy::too_many_arguments)]
fn read_serialized_objects(
    reader: &mut EndianReader<RegionCursor>,
    header: &SerializedFileHeader,
    metadata_start: u64,
    big_id_enabled: i32,
    types: &[SerializedType],
    type_index_by_class_id: &HashMap<i32, usize>,
    limits: &SerializedParseLimits,
    reject_duplicates: bool,
    remaining_observed_objects: Option<&mut usize>,
    budget: &SerializedParseBudget,
) -> Result<ObjectBudgeted<Vec<ObjectInfo>>> {
    let minimum_record_size = minimum_object_info_size(header.version, big_id_enabled);
    let count = if let Some(remaining) = remaining_observed_objects {
        let count = checked_length(reader.read_i32()?, "serialized object")?;
        let available = *remaining;
        let charged = count.min(available);
        *remaining -= charged;
        // A shared shortfall names the shared budget even when the per-entry
        // ceiling is also exceeded: raising only the latter cannot help.
        if charged != count {
            return Ok(Err(ObjectTableDenial::Shared {
                declared: count,
                remaining: available,
            }));
        }
        if count > limits.maximum_objects {
            return Ok(Err(ObjectTableDenial::PerEntry {
                declared: count,
                limit: limits.maximum_objects,
            }));
        }
        let required = u64::try_from(count)
            .map_err(|_| Error::invalid_data("serialized object count does not fit u64"))?
            .checked_mul(minimum_record_size)
            .ok_or_else(|| Error::invalid_data("serialized object minimum size overflowed"))?;
        if required > reader.remaining()? {
            return Err(Error::invalid_data(format!(
                "serialized object count {count} requires at least {required} bytes but fewer remain"
            )));
        }
        count
    } else {
        read_record_count(
            reader,
            limits.maximum_objects,
            "serialized object",
            minimum_record_size,
        )?
    };
    budget.charge_array_allocation::<ObjectInfo>(count)?;
    let mut objects = reserve_vec(count, "serialized objects")?;
    for _ in 0..count {
        objects.push(read_serialized_object(
            reader,
            header,
            metadata_start,
            big_id_enabled,
            types,
            type_index_by_class_id,
        )?);
    }
    if reject_duplicates {
        reject_duplicate_path_ids(&objects)?;
    }
    Ok(Ok(objects))
}

#[allow(clippy::too_many_arguments)]
fn read_serialized_object(
    reader: &mut EndianReader<RegionCursor>,
    header: &SerializedFileHeader,
    metadata_start: u64,
    big_id_enabled: i32,
    types: &[SerializedType],
    type_index_by_class_id: &HashMap<i32, usize>,
) -> Result<ObjectInfo> {
    let path_id = read_object_path_id(reader, header.version, metadata_start, big_id_enabled)?;
    let relative_start = if header.version >= SerializedFileFormatVersion::LARGE_FILES_SUPPORT {
        positive_i64(reader.read_i64()?, "serialized object byte start")?
    } else {
        u64::from(reader.read_u32()?)
    };
    let byte_start = header
        .data_offset
        .checked_add(relative_start)
        .ok_or_else(|| Error::invalid_data("serialized object byte start overflowed"))?;
    let byte_size = u64::from(reader.read_u32()?);
    validate_object_range(
        byte_start,
        byte_size,
        header.data_offset,
        header.object_data_end()?,
    )?;
    let type_id = reader.read_i32()?;
    let (class_id, serialized_type_index) = resolve_object_type(
        reader,
        header.version,
        type_id,
        types,
        type_index_by_class_id,
    )?;
    let destroyed = if header.version < SerializedFileFormatVersion::HAS_SCRIPT_TYPE_INDEX {
        reader.read_u16()?
    } else {
        0
    };
    let script_type_index = if header.version >= SerializedFileFormatVersion::HAS_SCRIPT_TYPE_INDEX
        && header.version.0 < 17
    {
        Some(reader.read_i16()?)
    } else {
        None
    };
    let stripped = if matches!(header.version.0, 15 | 16) {
        reader.read_u8()?
    } else {
        0
    };
    Ok(ObjectInfo {
        path_id,
        byte_start,
        byte_size,
        type_id,
        class_id,
        serialized_type_index,
        destroyed,
        stripped,
        script_type_index,
    })
}

fn read_object_path_id(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    metadata_start: u64,
    big_id_enabled: i32,
) -> Result<i64> {
    if big_id_enabled != 0 {
        reader.read_i64()
    } else if version.0 < 14 {
        Ok(i64::from(reader.read_i32()?))
    } else {
        align_absolute(reader, metadata_start, 4)?;
        reader.read_i64()
    }
}

fn resolve_object_type(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    type_id: i32,
    types: &[SerializedType],
    type_index_by_class_id: &HashMap<i32, usize>,
) -> Result<(i32, Option<usize>)> {
    if version.0 < 16 {
        return Ok((
            i32::from(reader.read_u16()?),
            type_index_by_class_id.get(&type_id).copied(),
        ));
    }
    let index = usize::try_from(type_id).map_err(|_| {
        Error::invalid_data(format!(
            "serialized object type index cannot be negative: {type_id}"
        ))
    })?;
    let kind = types.get(index).ok_or_else(|| {
        Error::invalid_data(format!(
            "serialized object type index {index} exceeds {} types",
            types.len()
        ))
    })?;
    Ok((kind.class_id, Some(index)))
}

fn read_script_types(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    metadata_start: u64,
    limits: &SerializedParseLimits,
    budget: &SerializedParseBudget,
) -> Result<Vec<ScriptIdentifier>> {
    if version < SerializedFileFormatVersion::HAS_SCRIPT_TYPE_INDEX {
        return Ok(Vec::new());
    }
    let count = read_record_count(
        reader,
        limits.maximum_script_types,
        "serialized script type",
        if version.0 < 14 { 8 } else { 12 },
    )?;
    budget.charge_rows::<ScriptIdentifier>(ObservationBudgetKind::ScriptTypes, count)?;
    let mut values = reserve_vec(count, "serialized script types")?;
    for _ in 0..count {
        let local_serialized_file_index = reader.read_i32()?;
        let local_identifier_in_file = if version.0 < 14 {
            i64::from(reader.read_i32()?)
        } else {
            align_absolute(reader, metadata_start, 4)?;
            reader.read_i64()?
        };
        values.push(ScriptIdentifier {
            local_serialized_file_index,
            local_identifier_in_file,
        });
    }
    Ok(values)
}

fn read_externals(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<Vec<ExternalFile>> {
    let count = read_record_count(
        reader,
        limits.maximum_externals,
        "serialized external",
        if version.0 >= 6 { 22 } else { 21 },
    )?;
    budget.charge_rows::<ExternalFile>(ObservationBudgetKind::Externals, count)?;
    let mut externals = reserve_vec(count, "serialized externals")?;
    for _ in 0..count {
        externals.push(read_external(reader, version, limits, budget)?);
    }
    Ok(externals)
}

fn read_external(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<ExternalFile> {
    let prefix = if version.0 >= 6 {
        Some(read_metadata_string(
            reader,
            "serialized external prefix",
            limits,
            budget,
        )?)
    } else {
        None
    };
    let (guid, kind) = if version.0 >= 5 {
        (Some(read_hash(reader)?), Some(reader.read_i32()?))
    } else {
        (None, None)
    };
    Ok(ExternalFile {
        prefix,
        guid,
        kind,
        path: read_metadata_string(reader, "serialized external path", limits, budget)?,
    })
}

fn read_reference_types(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    type_tree_enabled: bool,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<Vec<SerializedType>> {
    if version < SerializedFileFormatVersion::SUPPORTS_REF_OBJECT {
        return Ok(Vec::new());
    }
    let count = read_record_count(
        reader,
        limits.maximum_reference_types,
        "serialized reference type",
        minimum_serialized_type_size(version, type_tree_enabled, true),
    )?;
    budget.charge_rows::<SerializedType>(ObservationBudgetKind::ReferenceTypes, count)?;
    let mut values = reserve_vec(count, "serialized reference types")?;
    for _ in 0..count {
        values.push(read_serialized_type(
            reader,
            version,
            type_tree_enabled,
            true,
            limits,
            budget,
        )?);
    }
    Ok(values)
}

fn read_user_information(
    reader: &mut EndianReader<RegionCursor>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<String> {
    if version.0 >= 5 {
        read_metadata_string(reader, "serialized user information", limits, budget)
    } else {
        Ok(String::new())
    }
}

impl SerializedFile {
    pub fn open(region: Region) -> Result<Self> {
        Self::open_with_options(region, SerializedOpenOptions::default())
    }

    pub fn open_with_limits(region: Region, limits: SerializedParseLimits) -> Result<Self> {
        Self::open_with_options(
            region,
            SerializedOpenOptions {
                limits,
                ..SerializedOpenOptions::default()
            },
        )
    }

    /// Opens one serialized file.
    ///
    /// The effective Unity version follows the managed reader's precedence: an
    /// explicit [`SerializedOpenOptions::unity_version_override`] always wins,
    /// then a [`SerializedOpenOptions::bundle_version_hint`] but only where the
    /// managed reader would apply one, and otherwise the version the file
    /// declares. `AssetsManager.LoadAssetsFromMemory` overrides with the bundle
    /// revision only for format versions below 7, which carry no version string
    /// of their own.
    ///
    /// One deliberate deviation: where the file's own version is stripped and no
    /// override was supplied, the managed reader raises `NotSupportedException`
    /// and refuses to load. This reader falls back to the bundle revision, which
    /// is the value the managed error message itself suggests, and only reports
    /// a missing version when no source has one.
    // Metadata is deliberately kept as one linear transaction: every version
    // gate changes the byte position consumed by all fields that follow.
    pub fn open_with_options(region: Region, options: SerializedOpenOptions) -> Result<Self> {
        Self::open_with_options_internal(region, options, true, None, None).and_then(
            |observation| {
                observation
                    .map(|observation| observation.file)
                    .map_err(|denial| {
                        Error::invalid_data(format!(
                            "legacy serialized open exhausted an audit budget: {denial}"
                        ))
                    })
            },
        )
    }

    /// Opens a serialized file for read-only coverage observations.
    ///
    /// Unlike normal loading, this retains duplicate Path IDs so the observer
    /// can report every table row and identify the duplicate explicitly. This
    /// is crate-private and is not used by legacy loading.
    pub(crate) fn open_for_observation(
        region: Region,
        options: SerializedOpenOptions,
        remaining_objects: &mut usize,
        observation_budget: SerializedObservationBudget,
    ) -> Result<ObjectBudgeted<SerializedFileObservation>> {
        Self::open_with_options_internal(
            region,
            options,
            false,
            Some(remaining_objects),
            Some(observation_budget),
        )
    }

    /// Opens one serialized file for the opt-in bounded runtime loader.
    ///
    /// Unlike [`Self::open_for_observation`], duplicate Path IDs are rejected
    /// exactly as [`Self::open_with_options`] rejects them, so a file this
    /// accepts is a file the default loader would also accept. The shared
    /// budget is charged before each bounded read and is never refunded.
    /// `Ok(Err(_))` names the object budget that refused the table, the
    /// shared one or the per-file ceiling; the caller must fail closed.
    ///
    /// Metadata bytes after the known fields are refused as `Unsupported`
    /// unless they are zero padding: their meaning is not verified. The
    /// ordinary parser keeps accepting them and the audit reports them.
    pub(crate) fn open_with_shared_budget(
        region: Region,
        options: SerializedOpenOptions,
        remaining_objects: &mut usize,
        observation_budget: SerializedObservationBudget,
    ) -> Result<ObjectBudgeted<Self>> {
        let observation = match Self::open_with_options_internal(
            region,
            options,
            true,
            Some(remaining_objects),
            Some(observation_budget),
        )? {
            Ok(observation) => observation,
            Err(denial) => return Ok(Err(denial)),
        };
        let tail_bytes = observation
            .metadata_declared_bytes
            .checked_sub(observation.metadata_known_bytes_consumed)
            .ok_or_else(|| Error::invalid_data("serialized metadata cursor exceeds its range"))?;
        if tail_bytes > 0 {
            let metadata = observation.file.header.metadata_range()?;
            let tail_start = metadata
                .start
                .checked_add(observation.metadata_known_bytes_consumed)
                .ok_or_else(|| Error::invalid_data("serialized metadata tail start overflowed"))?;
            if !crate::unityfs_audit::range_is_all_zero(
                observation.file.region(),
                tail_start,
                metadata.end,
            )? {
                return Err(Error::unsupported(format!(
                    "bounded serialized load: {tail_bytes} metadata bytes after the known fields \
                     are not zero padding and are not verified"
                )));
            }
        }
        Ok(Ok(observation.file))
    }

    // Keeping the header, metadata cursor, and object table in one linear
    // routine makes the format's position transitions auditable.
    #[allow(clippy::too_many_lines)]
    fn open_with_options_internal(
        region: Region,
        options: SerializedOpenOptions,
        reject_duplicate_path_ids: bool,
        remaining_observed_objects: Option<&mut usize>,
        observation_budget: Option<SerializedObservationBudget>,
    ) -> Result<ObjectBudgeted<SerializedFileObservation>> {
        let SerializedOpenOptions {
            limits,
            unity_version_override,
            bundle_version_hint,
            strict_unity_versions,
        } = options;
        let mut metadata = open_serialized_metadata(&region, limits, observation_budget)?;
        let preamble = read_serialized_preamble(
            &mut metadata.reader,
            metadata.header.version,
            &limits,
            &mut metadata.budget,
            unity_version_override,
            bundle_version_hint,
        )?;
        let (types, type_index_by_class_id) = read_serialized_types(
            &mut metadata.reader,
            metadata.header.version,
            preamble.type_tree_enabled,
            &limits,
            &mut metadata.budget,
        )?;
        let big_id_enabled = read_big_id_enabled(&mut metadata.reader, metadata.header.version)?;
        let objects = match read_serialized_objects(
            &mut metadata.reader,
            &metadata.header,
            metadata.metadata_start,
            big_id_enabled,
            &types,
            &type_index_by_class_id,
            &limits,
            reject_duplicate_path_ids,
            remaining_observed_objects,
            &metadata.budget,
        )? {
            Ok(objects) => objects,
            Err(denial) => return Ok(Err(denial)),
        };
        let script_types = read_script_types(
            &mut metadata.reader,
            metadata.header.version,
            metadata.metadata_start,
            &limits,
            &metadata.budget,
        )?;
        let externals = read_externals(
            &mut metadata.reader,
            metadata.header.version,
            &limits,
            &mut metadata.budget,
        )?;
        let reference_types = read_reference_types(
            &mut metadata.reader,
            metadata.header.version,
            preamble.type_tree_enabled,
            &limits,
            &mut metadata.budget,
        )?;
        let user_information = read_user_information(
            &mut metadata.reader,
            metadata.header.version,
            &limits,
            &mut metadata.budget,
        )?;
        let metadata_known_bytes_consumed = metadata.reader.position()?;
        let metadata_declared_bytes = metadata.reader.len()?;
        consume_metadata_tail(&mut metadata.reader)?;

        Ok(Ok(SerializedFileObservation {
            file: Self {
                region,
                header: metadata.header,
                unity_version_string: preamble.unity_version_string,
                unity_version: preamble.unity_version,
                target_platform: preamble.target_platform,
                type_tree_enabled: preamble.type_tree_enabled,
                types,
                big_id_enabled,
                objects,
                script_types,
                externals,
                reference_types,
                user_information,
                strict_unity_versions,
            },
            metadata_known_bytes_consumed,
            metadata_declared_bytes,
        }))
    }
    #[must_use]
    pub const fn region(&self) -> &Region {
        &self.region
    }

    pub fn object_region(&self, index: usize) -> Result<Region> {
        let object = self.objects.get(index).ok_or_else(|| {
            Error::invalid_data(format!("serialized object index {index} is out of range"))
        })?;
        self.region.subregion(object.byte_start, object.byte_size)
    }

    /// Returns the non-empty embedded `TypeTree` selected by one object's
    /// serialized type metadata.
    pub fn object_type_tree(&self, index: usize) -> Result<&TypeTree> {
        let object = self.objects.get(index).ok_or_else(|| {
            Error::invalid_data(format!("serialized object index {index} is out of range"))
        })?;
        let type_index = object.serialized_type_index.ok_or_else(|| {
            Error::unsupported(format!(
                "serialized object {} has no matching type metadata",
                object.path_id
            ))
        })?;
        self.types
            .get(type_index)
            .and_then(|kind| kind.type_tree.as_ref())
            .filter(|tree| !tree.nodes.is_empty())
            .ok_or_else(|| {
                Error::unsupported(format!(
                    "serialized object {} has no embedded TypeTree",
                    object.path_id
                ))
            })
    }

    pub fn object_region_by_path_id(&self, path_id: i64) -> Result<Region> {
        let index = self
            .objects
            .iter()
            .position(|object| object.path_id == path_id)
            .ok_or_else(|| {
                Error::invalid_data(format!("serialized object path ID {path_id} was not found"))
            })?;
        self.object_region(index)
    }

    pub fn read_object_bytes(&self, index: usize, maximum_length: u64) -> Result<Vec<u8>> {
        self.object_region(index)?.read_to_vec(maximum_length)
    }

    pub fn read_text_asset(&self, index: usize, maximum_script_bytes: usize) -> Result<TextAsset> {
        let object = self.objects.get(index).ok_or_else(|| {
            Error::invalid_data(format!("serialized object index {index} is out of range"))
        })?;
        if object.class_id != TEXT_ASSET_CLASS_ID {
            return Err(Error::unsupported(format!(
                "object {} has class ID {}, not TextAsset ({TEXT_ASSET_CLASS_ID})",
                object.path_id, object.class_id
            )));
        }

        let payload = self.object_region(index)?;
        let endian = if self.header.endianness == 0 {
            Endian::Little
        } else {
            Endian::Big
        };
        let mut reader = EndianReader::new(payload.cursor(), endian);
        if self.target_platform == NO_TARGET_PLATFORM {
            let _object_hide_flags = reader.read_u32()?;
            for _ in 0..2 {
                let _file_id = reader.read_i32()?;
                if self.header.version.0 < 14 {
                    let _path_id = reader.read_i32()?;
                } else {
                    let _path_id = reader.read_i64()?;
                }
            }
        }

        let name = read_aligned_string_limited(
            &mut reader,
            object.byte_start,
            maximum_script_bytes,
            "TextAsset name",
        )?;
        let script_length = checked_length(reader.read_i32()?, "TextAsset script")?;
        if script_length > maximum_script_bytes {
            return Err(Error::invalid_data(format!(
                "TextAsset script is {script_length} bytes, exceeding limit {maximum_script_bytes}"
            )));
        }
        let script = reader.read_bytes(script_length)?;

        Ok(TextAsset {
            path_id: object.path_id,
            name,
            script,
        })
    }

    pub fn read_asset_bundle_metadata(
        &self,
        index: usize,
        limits: ContainerMetadataReadLimits,
    ) -> Result<AssetBundleMetadata> {
        let mut reader = ContainerObjectReader::new(self, index, ASSET_BUNDLE_CLASS_ID, limits)?;
        reader.skip_editor_extension()?;
        let object_name = reader.read_string("AssetBundle m_Name")?;
        let preload_count = reader.read_count(
            "AssetBundle preload table",
            limits.maximum_preload_references,
            reader.pptr_size(),
        )?;
        let mut preload_table = reserve_vec(preload_count, "AssetBundle preload table")?;
        for _ in 0..preload_count {
            preload_table.push(reader.read_pptr()?);
        }

        let container_count =
            reader.read_count("AssetBundle container", limits.maximum_container_entries, 4)?;
        let mut container = reserve_vec(container_count, "AssetBundle container")?;
        for _ in 0..container_count {
            let key = reader.read_string("AssetBundle container key")?;
            let preload_index = checked_length(
                reader.reader.read_i32()?,
                "AssetBundle container preload index",
            )?;
            let preload_size = checked_length(
                reader.reader.read_i32()?,
                "AssetBundle container preload size",
            )?;
            let asset = reader.read_pptr()?;
            container.push(AssetBundleContainerEntry {
                key,
                preload_index,
                preload_size,
                asset,
            });
        }

        let _main_asset_preload_index = reader.reader.read_i32()?;
        let _main_asset_preload_size = reader.reader.read_i32()?;
        let _main_asset = reader.read_pptr()?;
        if self.unity_version.components().0 == 5 && self.unity_version.components().1 == 4 {
            let count = reader.read_count(
                "AssetBundle class version map",
                limits.maximum_class_version_entries,
                8,
            )?;
            for _ in 0..count {
                let _class_id = reader.reader.read_i32()?;
                let _class_version = reader.reader.read_i32()?;
            }
        }
        if self.unity_version.components() >= (4, 2, 0) {
            let _runtime_compatibility = reader.reader.read_u32()?;
        }

        let mut asset_bundle_name = None;
        let mut dependencies = Vec::new();
        let mut is_streamed_scene_asset_bundle = false;
        if self.unity_version.components().0 >= 5 {
            asset_bundle_name = Some(reader.read_string("AssetBundle name")?);
            let dependency_count =
                reader.read_count("AssetBundle dependencies", limits.maximum_dependencies, 4)?;
            dependencies = reserve_vec(dependency_count, "AssetBundle dependencies")?;
            for _ in 0..dependency_count {
                dependencies.push(reader.read_string("AssetBundle dependency")?);
            }
            is_streamed_scene_asset_bundle = reader.reader.read_bool()?;
        }
        let name = match asset_bundle_name
            .as_deref()
            .filter(|value| !value.is_empty())
        {
            Some(value) => reader.copy_string(value, "AssetBundle effective name")?,
            None => reader.copy_string(&object_name, "AssetBundle effective name")?,
        };

        Ok(AssetBundleMetadata {
            name,
            object_name,
            asset_bundle_name,
            preload_table,
            container,
            dependencies,
            is_streamed_scene_asset_bundle,
        })
    }

    pub fn read_resource_manager_metadata(
        &self,
        index: usize,
        limits: ContainerMetadataReadLimits,
    ) -> Result<ResourceManagerMetadata> {
        let mut reader =
            ContainerObjectReader::new(self, index, RESOURCE_MANAGER_CLASS_ID, limits)?;
        let container_count = reader.read_count(
            "ResourceManager container",
            limits.maximum_container_entries,
            4,
        )?;
        let mut container = reserve_vec(container_count, "ResourceManager container")?;
        for _ in 0..container_count {
            container.push(ResourceManagerContainerEntry {
                key: reader.read_string("ResourceManager container key")?,
                asset: reader.read_pptr()?,
            });
        }
        Ok(ResourceManagerMetadata { container })
    }

    pub fn read_preload_data_metadata(
        &self,
        index: usize,
        limits: ContainerMetadataReadLimits,
    ) -> Result<PreloadDataMetadata> {
        let mut reader = ContainerObjectReader::new(self, index, PRELOAD_DATA_CLASS_ID, limits)?;
        reader.skip_editor_extension()?;
        let name = reader.read_string("PreloadData m_Name")?;
        let count = reader.read_count(
            "PreloadData assets",
            limits.maximum_preload_references,
            reader.pptr_size(),
        )?;
        let mut assets = reserve_vec(count, "PreloadData assets")?;
        for _ in 0..count {
            assets.push(reader.read_pptr()?);
        }
        Ok(PreloadDataMetadata { name, assets })
    }
}

struct ContainerObjectReader {
    reader: EndianReader<RegionCursor>,
    format_version: u32,
    no_target: bool,
    limits: ContainerMetadataReadLimits,
    total_string_bytes: usize,
}

impl ContainerObjectReader {
    fn new(
        file: &SerializedFile,
        index: usize,
        expected_class_id: i32,
        limits: ContainerMetadataReadLimits,
    ) -> Result<Self> {
        let object = file.objects.get(index).ok_or_else(|| {
            Error::invalid_data(format!("serialized object index {index} is out of range"))
        })?;
        if object.class_id != expected_class_id {
            return Err(Error::unsupported(format!(
                "object {} has class ID {}, not expected class {expected_class_id}",
                object.path_id, object.class_id
            )));
        }
        let payload = file.object_region(index)?;
        let endian = if file.header.endianness == 0 {
            Endian::Little
        } else {
            Endian::Big
        };
        let mut result = Self {
            reader: EndianReader::new(payload.cursor(), endian),
            format_version: file.header.version.0,
            no_target: file.target_platform == NO_TARGET_PLATFORM,
            limits,
            total_string_bytes: 0,
        };
        if result.no_target {
            let _object_hide_flags = result.reader.read_u32()?;
        }
        Ok(result)
    }

    const fn pptr_size(&self) -> usize {
        if self.format_version < 14 { 8 } else { 12 }
    }

    fn skip_editor_extension(&mut self) -> Result<()> {
        // EditorExtension serializes two PPtrs only for the NoTarget editor layout. The caller
        // reaches this method only after Object's hide flags have already been consumed.
        if self.no_target {
            let _prefab_parent_object = self.read_pptr()?;
            let _prefab_internal = self.read_pptr()?;
        }
        Ok(())
    }

    fn read_pptr(&mut self) -> Result<ObjectReference> {
        let file_id = self.reader.read_i32()?;
        let path_id = if self.format_version < 14 {
            i64::from(self.reader.read_i32()?)
        } else {
            self.reader.read_i64()?
        };
        Ok(ObjectReference { file_id, path_id })
    }

    fn read_count(&mut self, field: &str, maximum: usize, minimum_size: usize) -> Result<usize> {
        let count = checked_length(self.reader.read_i32()?, field)?;
        if count > maximum {
            return Err(Error::invalid_data(format!(
                "{field} has {count} entries, exceeding limit {maximum}"
            )));
        }
        let minimum_bytes = count
            .checked_mul(minimum_size)
            .ok_or_else(|| Error::invalid_data(format!("{field} byte length overflowed")))?;
        if u64::try_from(minimum_bytes).unwrap_or(u64::MAX) > self.reader.remaining()? {
            return Err(Error::invalid_data(format!(
                "{field} needs at least {minimum_bytes} bytes beyond the bounded payload"
            )));
        }
        Ok(count)
    }

    fn read_string(&mut self, field: &str) -> Result<String> {
        let length = checked_length(self.reader.read_i32()?, field)?;
        if length > self.limits.maximum_string_bytes {
            return Err(Error::invalid_data(format!(
                "{field} is {length} bytes, exceeding limit {}",
                self.limits.maximum_string_bytes
            )));
        }
        self.charge_string_bytes(length)?;
        let value = self.reader.read_utf8(length)?;
        if length != 0 {
            align_absolute(&mut self.reader, 0, 4)?;
        }
        Ok(value)
    }

    fn copy_string(&mut self, value: &str, field: &str) -> Result<String> {
        self.charge_string_bytes(value.len())?;
        let mut copy = String::new();
        copy.try_reserve_exact(value.len()).map_err(|error| {
            Error::invalid_data(format!("cannot allocate {field} string: {error}"))
        })?;
        copy.push_str(value);
        Ok(copy)
    }

    fn charge_string_bytes(&mut self, length: usize) -> Result<()> {
        self.total_string_bytes = self
            .total_string_bytes
            .checked_add(length)
            .ok_or_else(|| Error::invalid_data("container metadata string budget overflowed"))?;
        if self.total_string_bytes > self.limits.maximum_total_string_bytes {
            return Err(Error::invalid_data(format!(
                "container metadata strings total {} bytes, exceeding limit {}",
                self.total_string_bytes, self.limits.maximum_total_string_bytes
            )));
        }
        Ok(())
    }
}

fn read_serialized_type<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    type_tree_enabled: bool,
    is_reference_type: bool,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<SerializedType> {
    let header = read_serialized_type_header(reader, version, is_reference_type)?;
    let details = read_serialized_type_details(
        reader,
        version,
        type_tree_enabled,
        is_reference_type,
        limits,
        budget,
    )?;

    Ok(SerializedType {
        class_id: header.class_id,
        is_stripped_type: header.is_stripped_type,
        script_type_index: header.script_type_index,
        script_id: header.script_id,
        old_type_hash: header.old_type_hash,
        type_tree: details.type_tree,
        type_dependencies: details.type_dependencies,
        class_name: details.class_name,
        namespace: details.namespace,
        assembly_name: details.assembly_name,
    })
}

struct SerializedTypeHeader {
    class_id: i32,
    is_stripped_type: bool,
    script_type_index: i16,
    script_id: Option<[u8; 16]>,
    old_type_hash: Option<[u8; 16]>,
}

fn read_serialized_type_header<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    is_reference_type: bool,
) -> Result<SerializedTypeHeader> {
    let class_id = reader.read_i32()?;
    let is_stripped_type = if version.0 >= 16 {
        reader.read_bool()?
    } else {
        false
    };
    let script_type_index = if version.0 >= 17 {
        reader.read_i16()?
    } else {
        -1
    };
    let (script_id, old_type_hash) = read_serialized_type_hashes(
        reader,
        version,
        is_reference_type,
        class_id,
        script_type_index,
    )?;
    Ok(SerializedTypeHeader {
        class_id,
        is_stripped_type,
        script_type_index,
        script_id,
        old_type_hash,
    })
}

type SerializedTypeHashes = (Option<[u8; 16]>, Option<[u8; 16]>);

fn read_serialized_type_hashes<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    is_reference_type: bool,
    class_id: i32,
    script_type_index: i16,
) -> Result<SerializedTypeHashes> {
    if version < SerializedFileFormatVersion::HAS_TYPE_TREE_HASHES {
        return Ok((None, None));
    }
    let has_script_id = (is_reference_type && script_type_index >= 0)
        || (version.0 < 16 && class_id < 0)
        || (version.0 >= 16 && class_id == 114);
    Ok((
        has_script_id.then(|| read_hash(reader)).transpose()?,
        Some(read_hash(reader)?),
    ))
}

struct SerializedTypeDetails {
    type_tree: Option<TypeTree>,
    type_dependencies: Vec<i32>,
    class_name: Option<String>,
    namespace: Option<String>,
    assembly_name: Option<String>,
}

fn read_serialized_type_details<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    type_tree_enabled: bool,
    is_reference_type: bool,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<SerializedTypeDetails> {
    if !type_tree_enabled {
        return Ok(SerializedTypeDetails {
            type_tree: None,
            type_dependencies: Vec::new(),
            class_name: None,
            namespace: None,
            assembly_name: None,
        });
    }
    let type_tree = if version.0 >= 12 || version.0 == 10 {
        read_type_tree_blob(reader, version, limits, budget)?
    } else {
        read_type_tree_recursive(reader, version, limits, budget)?
    };
    let (type_dependencies, class_name, namespace, assembly_name) =
        read_serialized_type_dependencies(reader, version, is_reference_type, limits, budget)?;
    Ok(SerializedTypeDetails {
        type_tree: Some(type_tree),
        type_dependencies,
        class_name,
        namespace,
        assembly_name,
    })
}

type SerializedTypeDependencies = (Vec<i32>, Option<String>, Option<String>, Option<String>);

fn read_serialized_type_dependencies<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    is_reference_type: bool,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<SerializedTypeDependencies> {
    if version < SerializedFileFormatVersion::STORES_TYPE_DEPENDENCIES {
        return Ok((Vec::new(), None, None, None));
    }
    if is_reference_type {
        return Ok((
            Vec::new(),
            Some(read_metadata_string(
                reader,
                "reference type class name",
                limits,
                budget,
            )?),
            Some(read_metadata_string(
                reader,
                "reference type namespace",
                limits,
                budget,
            )?),
            Some(read_metadata_string(
                reader,
                "reference type assembly name",
                limits,
                budget,
            )?),
        ));
    }
    let count = read_record_count(
        reader,
        limits.maximum_type_dependencies,
        "type dependency",
        4,
    )?;
    budget.charge_type_dependencies(count, limits.maximum_type_dependencies)?;
    let mut dependencies = reserve_vec(count, "type dependencies")?;
    for _ in 0..count {
        dependencies.push(reader.read_i32()?);
    }
    Ok((dependencies, None, None, None))
}

fn read_type_tree_blob<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<TypeTree> {
    let node_count = read_count(reader, limits.maximum_type_tree_nodes, "type tree node")?;
    let string_buffer_size = read_count(
        reader,
        limits.maximum_string_buffer_bytes,
        "type tree string buffer",
    )?;
    charge_type_tree_nodes(node_count, limits, budget)?;
    charge_type_tree_string_buffer(string_buffer_size, limits, budget)?;
    budget.charge_rows::<TypeTreeNode>(ObservationBudgetKind::TypeTreeNodes, node_count)?;
    if let Some(observation) = &budget.observation {
        observation.charge(
            ObservationBudgetKind::TypeTreeStringBufferBytes,
            usize_as_u64(string_buffer_size),
        )?;
        let allocation_bytes = string_buffer_size.checked_mul(2).ok_or_else(|| {
            Error::invalid_data("type-tree string-buffer allocation estimate overflowed")
        })?;
        budget.charge_allocation(allocation_bytes)?;
    }
    let node_size = if version >= SerializedFileFormatVersion::TYPE_TREE_NODE_WITH_TYPE_FLAGS {
        32_u64
    } else {
        24_u64
    };
    let required_nodes = u64::try_from(node_count)
        .expect("node count fits in u64")
        .checked_mul(node_size)
        .ok_or_else(|| Error::invalid_data("type tree node byte size overflowed"))?;
    let required = required_nodes
        .checked_add(u64::try_from(string_buffer_size).expect("buffer size fits in u64"))
        .ok_or_else(|| Error::invalid_data("type tree byte size overflowed"))?;
    if required > reader.remaining()? {
        return Err(Error::invalid_data(format!(
            "type tree requires {required} bytes but only {} remain",
            reader.remaining()?
        )));
    }

    let mut nodes = reserve_vec(node_count, "type tree nodes")?;
    for _ in 0..node_count {
        let node_version = i32::from(reader.read_u16()?);
        let level = u32::from(reader.read_u8()?);
        let type_flags = i32::from(reader.read_u8()?);
        let type_string_offset = reader.read_u32()?;
        let name_string_offset = reader.read_u32()?;
        let byte_size = reader.read_i32()?;
        let index = reader.read_i32()?;
        let meta_flags = reader.read_i32()?;
        let reference_type_hash =
            if version >= SerializedFileFormatVersion::TYPE_TREE_NODE_WITH_TYPE_FLAGS {
                reader.read_u64()?
            } else {
                0
            };
        nodes.push(TypeTreeNode {
            type_name: String::new(),
            field_name: String::new(),
            byte_size,
            index,
            type_flags,
            version: node_version,
            meta_flags,
            level,
            type_string_offset: Some(type_string_offset),
            name_string_offset: Some(name_string_offset),
            reference_type_hash,
        });
    }
    let string_buffer = reader.read_bytes(string_buffer_size)?;
    for node in &mut nodes {
        node.type_name = resolve_type_tree_string_for_parse(
            &string_buffer,
            node.type_string_offset.expect("blob nodes have an offset"),
            limits,
            budget,
            limits.maximum_string_bytes,
        )?;
        node.field_name = resolve_type_tree_string_for_parse(
            &string_buffer,
            node.name_string_offset.expect("blob nodes have an offset"),
            limits,
            budget,
            limits.maximum_string_bytes,
        )?;
    }
    validate_blob_type_tree_levels(&nodes)?;

    Ok(TypeTree {
        nodes,
        string_buffer,
    })
}

fn read_type_tree_recursive<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<TypeTree> {
    let mut nodes = Vec::new();
    let (root, root_children) = read_recursive_type_tree_node(reader, version, limits, budget, 0)?;
    nodes.try_reserve(1).map_err(|error| {
        Error::invalid_data(format!("cannot allocate a type tree node: {error}"))
    })?;
    nodes.push(root);

    let mut remaining_children = Vec::new();
    if root_children != 0 {
        budget.charge_array_allocation::<usize>(1)?;
        remaining_children.try_reserve(1).map_err(|error| {
            Error::invalid_data(format!("cannot allocate the type tree stack: {error}"))
        })?;
        remaining_children.push(root_children);
    }
    while !remaining_children.is_empty() {
        let level = remaining_children.len();
        if level > limits.maximum_type_tree_depth {
            return Err(Error::invalid_data(format!(
                "type tree exceeds depth limit {}",
                limits.maximum_type_tree_depth
            )));
        }
        if nodes.len() >= limits.maximum_type_tree_nodes {
            return Err(Error::invalid_data(format!(
                "type tree exceeds node limit {}",
                limits.maximum_type_tree_nodes
            )));
        }

        let (node, child_count) =
            read_recursive_type_tree_node(reader, version, limits, budget, level)?;
        let parent_remaining = remaining_children
            .last_mut()
            .expect("the iterative type tree stack is non-empty");
        *parent_remaining = parent_remaining
            .checked_sub(1)
            .ok_or_else(|| Error::invalid_data("type tree child count underflowed"))?;
        nodes.try_reserve(1).map_err(|error| {
            Error::invalid_data(format!("cannot allocate a type tree node: {error}"))
        })?;
        nodes.push(node);
        if child_count != 0 {
            budget.charge_array_allocation::<usize>(1)?;
            remaining_children.try_reserve(1).map_err(|error| {
                Error::invalid_data(format!("cannot grow the type tree stack: {error}"))
            })?;
            remaining_children.push(child_count);
        }
        while remaining_children.last() == Some(&0) {
            remaining_children.pop();
        }
    }

    Ok(TypeTree {
        nodes,
        string_buffer: Vec::new(),
    })
}

fn read_recursive_type_tree_node<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    version: SerializedFileFormatVersion,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
    level: usize,
) -> Result<(TypeTreeNode, usize)> {
    charge_type_tree_nodes(1, limits, budget)?;
    budget.charge_rows::<TypeTreeNode>(ObservationBudgetKind::TypeTreeNodes, 1)?;
    let type_name = read_type_tree_metadata_string(reader, "type tree type name", limits, budget)?;
    let field_name =
        read_type_tree_metadata_string(reader, "type tree field name", limits, budget)?;
    if budget.observation.is_none() {
        charge_type_tree_string_budget(type_name.len(), limits, budget)?;
        charge_type_tree_string_budget(field_name.len(), limits, budget)?;
    }
    let byte_size = reader.read_i32()?;
    if version.0 == 2 {
        let _variable_count = reader.read_i32()?;
    }
    let index = if version.0 == 3 {
        0
    } else {
        reader.read_i32()?
    };
    let type_flags = reader.read_i32()?;
    let node_version = reader.read_i32()?;
    let meta_flags = if version.0 == 3 {
        0
    } else {
        reader.read_i32()?
    };
    let child_count = read_record_count(
        reader,
        limits.maximum_type_tree_nodes,
        "type tree child",
        26,
    )?;
    Ok((
        TypeTreeNode {
            type_name,
            field_name,
            byte_size,
            index,
            type_flags,
            version: node_version,
            meta_flags,
            level: u32::try_from(level).expect("type tree depth limit fits in u32"),
            type_string_offset: None,
            name_string_offset: None,
            reference_type_hash: 0,
        },
        child_count,
    ))
}

fn resolve_type_tree_string(
    buffer: &[u8],
    value: u32,
    maximum_string_bytes: usize,
) -> Result<String> {
    if value & 0x8000_0000 != 0 {
        let offset = value & 0x7fff_ffff;
        return Ok(
            common_type_tree_string(offset).map_or_else(|| offset.to_string(), str::to_owned)
        );
    }

    let offset = usize::try_from(value)
        .map_err(|_| Error::invalid_data("type tree string offset does not fit in usize"))?;
    let suffix = buffer.get(offset..).ok_or_else(|| {
        Error::invalid_data(format!(
            "type tree string offset {offset} exceeds {} bytes",
            buffer.len()
        ))
    })?;
    let length = suffix.iter().position(|byte| *byte == 0).ok_or_else(|| {
        Error::invalid_data(format!(
            "type tree string at offset {offset} is not nul-terminated"
        ))
    })?;
    if length > maximum_string_bytes {
        return Err(Error::invalid_data(format!(
            "type tree string at offset {offset} is {length} bytes, exceeding limit {maximum_string_bytes}"
        )));
    }
    utf8_lossy_fallible(&suffix[..length])
}

/// `String::from_utf8_lossy(bytes).into_owned()` with the output reserved
/// fallibly first, so an input-sized string never aborts on allocation.
fn utf8_lossy_fallible(bytes: &[u8]) -> Result<String> {
    let mut output = String::new();
    output
        .try_reserve_exact(utf8_lossy_output_length(bytes)?)
        .map_err(|error| {
            Error::invalid_data(format!("cannot allocate type tree string: {error}"))
        })?;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        match std::str::from_utf8(remaining) {
            Ok(valid) => {
                output.push_str(valid);
                break;
            }
            Err(error) => {
                let (valid, rest) = remaining.split_at(error.valid_up_to());
                output.push_str(std::str::from_utf8(valid).map_err(|_| {
                    Error::invalid_data("type tree string prefix is not valid UTF-8")
                })?);
                output.push(char::REPLACEMENT_CHARACTER);
                remaining = rest
                    .get(error.error_len().unwrap_or(rest.len())..)
                    .unwrap_or(&[]);
            }
        }
    }
    Ok(output)
}

fn resolve_type_tree_string_for_parse(
    buffer: &[u8],
    value: u32,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
    maximum_string_bytes: usize,
) -> Result<String> {
    // Only an observation ledger charges the conservative reservation, so an
    // ordinary parse skips the extra scan and sizing of the string.
    if budget.observation.is_some() {
        let (output_upper_bound, scratch_bytes) =
            type_tree_string_allocation_bounds(buffer, value, maximum_string_bytes)?;
        reserve_string_work(budget, limits, output_upper_bound, scratch_bytes, true)?;
    }
    let value = resolve_type_tree_string(buffer, value, maximum_string_bytes)?;
    charge_materialized_metadata_string(value.len(), limits, budget)?;
    charge_type_tree_string_budget(value.len(), limits, budget)?;
    Ok(value)
}

fn type_tree_string_allocation_bounds(
    buffer: &[u8],
    value: u32,
    maximum_string_bytes: usize,
) -> Result<(usize, usize)> {
    if value & 0x8000_0000 != 0 {
        let offset = value & 0x7fff_ffff;
        let length =
            common_type_tree_string(offset).map_or_else(|| offset.to_string().len(), str::len);
        return Ok((length, 0));
    }
    let offset = usize::try_from(value)
        .map_err(|_| Error::invalid_data("type tree string offset does not fit in usize"))?;
    let suffix = buffer.get(offset..).ok_or_else(|| {
        Error::invalid_data(format!(
            "type tree string offset {offset} exceeds {} bytes",
            buffer.len()
        ))
    })?;
    let length = suffix.iter().position(|byte| *byte == 0).ok_or_else(|| {
        Error::invalid_data(format!(
            "type tree string at offset {offset} is not nul-terminated"
        ))
    })?;
    if length > maximum_string_bytes {
        return Err(Error::invalid_data(format!(
            "type tree string at offset {offset} is {length} bytes, exceeding limit {maximum_string_bytes}"
        )));
    }
    let output_length = utf8_lossy_output_length(&suffix[..length])?;
    Ok((output_length, 0))
}

fn utf8_lossy_output_length(mut bytes: &[u8]) -> Result<usize> {
    let mut output_length = 0_usize;
    loop {
        match std::str::from_utf8(bytes) {
            Ok(value) => {
                output_length = output_length
                    .checked_add(value.len())
                    .ok_or_else(|| Error::invalid_data("replacement string length overflowed"))?;
                return Ok(output_length);
            }
            Err(error) => {
                output_length = output_length
                    .checked_add(error.valid_up_to())
                    .and_then(|length| length.checked_add('\u{fffd}'.len_utf8()))
                    .ok_or_else(|| Error::invalid_data("replacement string length overflowed"))?;
                let Some(invalid_length) = error.error_len() else {
                    return Ok(output_length);
                };
                let consumed = error
                    .valid_up_to()
                    .checked_add(invalid_length)
                    .ok_or_else(|| Error::invalid_data("replacement string offset overflowed"))?;
                bytes = bytes.get(consumed..).ok_or_else(|| {
                    Error::invalid_data("replacement string offset exceeds its input")
                })?;
            }
        }
    }
}

fn charge_type_tree_string_budget(
    length: usize,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<()> {
    budget.resolved_type_tree_string_bytes = budget
        .resolved_type_tree_string_bytes
        .checked_add(length)
        .ok_or_else(|| Error::invalid_data("resolved type tree string budget overflowed"))?;
    if budget.resolved_type_tree_string_bytes > limits.maximum_resolved_type_tree_string_bytes {
        return Err(Error::invalid_data(format!(
            "resolved type tree strings exceed the {} byte limit",
            limits.maximum_resolved_type_tree_string_bytes
        )));
    }
    Ok(())
}

fn read_metadata_string<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    field: &str,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<String> {
    read_metadata_string_internal(reader, field, limits, budget, false)
}

fn read_type_tree_metadata_string<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    field: &str,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<String> {
    if budget.observation.is_some() {
        read_metadata_string_internal(reader, field, limits, budget, true)
    } else {
        read_metadata_string(reader, field, limits, budget)
    }
}

fn read_metadata_string_internal<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    field: &str,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
    is_type_tree_string: bool,
) -> Result<String> {
    if budget.observation.is_some() {
        let length = inspect_required_c_string_length(reader, limits.maximum_string_bytes, field)?;
        let output_upper_bound = length
            .checked_mul(3)
            .ok_or_else(|| Error::invalid_data("serialized string bound overflowed"))?;
        let scratch_bytes =
            256_usize
                .checked_add(length.checked_mul(2).ok_or_else(|| {
                    Error::invalid_data("serialized string scratch bound overflowed")
                })?)
                .ok_or_else(|| Error::invalid_data("serialized string scratch bound overflowed"))?;
        reserve_string_work(
            budget,
            limits,
            output_upper_bound,
            scratch_bytes,
            is_type_tree_string,
        )?;
    }
    let value = reader.read_c_string_required(limits.maximum_string_bytes, field)?;
    charge_materialized_metadata_string(value.len(), limits, budget)?;
    if is_type_tree_string && budget.observation.is_some() {
        charge_type_tree_string_budget(value.len(), limits, budget)?;
    }
    Ok(value)
}

fn inspect_required_c_string_length<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    maximum_length: usize,
    field: &str,
) -> Result<usize> {
    let start = reader.position()?;
    let available = usize::try_from(reader.remaining()?.min(usize_as_u64(maximum_length)))
        .map_err(|_| Error::invalid_data("available string length does not fit this platform"))?;
    let mut length = None;
    for index in 0..available {
        if reader.read_u8()? == 0 {
            length = Some(index);
            break;
        }
    }
    reader.set_position(start)?;
    length.ok_or_else(|| {
        Error::invalid_data(format!(
            "{field} is not nul-terminated within {maximum_length} bytes"
        ))
    })
}

fn reserve_string_work(
    budget: &mut SerializedParseBudget,
    limits: &SerializedParseLimits,
    output_upper_bound: usize,
    scratch_bytes: usize,
    is_type_tree_string: bool,
) -> Result<()> {
    let Some(observation) = &budget.observation else {
        return Ok(());
    };
    let maximum_materialized_reservation = limits
        .maximum_materialized_metadata_string_bytes
        .checked_mul(3)
        .ok_or_else(|| Error::invalid_data("materialized-string reservation limit overflowed"))?;
    let next_materialized = budget
        .materialized_string_reservation_bytes
        .checked_add(output_upper_bound)
        .ok_or_else(|| Error::invalid_data("materialized-string reservation overflowed"))?;
    if next_materialized > maximum_materialized_reservation {
        return Err(Error::invalid_data(
            "serialized materialized-string reservation exceeds the per-file ceiling",
        ));
    }
    budget.materialized_string_reservation_bytes = next_materialized;
    observation.charge(
        ObservationBudgetKind::MaterializedStringBytes,
        usize_as_u64(output_upper_bound),
    )?;

    if is_type_tree_string {
        let maximum_resolved_reservation = limits
            .maximum_resolved_type_tree_string_bytes
            .checked_mul(3)
            .ok_or_else(|| Error::invalid_data("resolved-string reservation limit overflowed"))?;
        let next_resolved = budget
            .resolved_string_reservation_bytes
            .checked_add(output_upper_bound)
            .ok_or_else(|| Error::invalid_data("resolved-string reservation overflowed"))?;
        if next_resolved > maximum_resolved_reservation {
            return Err(Error::invalid_data(
                "serialized resolved-string reservation exceeds the per-file ceiling",
            ));
        }
        budget.resolved_string_reservation_bytes = next_resolved;
        observation.charge(
            ObservationBudgetKind::ResolvedStringBytes,
            usize_as_u64(output_upper_bound),
        )?;
    }

    let allocation_bytes = scratch_bytes
        .checked_add(output_upper_bound.checked_mul(2).ok_or_else(|| {
            Error::invalid_data("serialized string allocation estimate overflowed")
        })?)
        .ok_or_else(|| Error::invalid_data("serialized string allocation estimate overflowed"))?;
    budget.charge_allocation(allocation_bytes)
}

fn charge_materialized_metadata_string(
    length: usize,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<()> {
    budget.materialized_metadata_string_bytes = budget
        .materialized_metadata_string_bytes
        .checked_add(length)
        .ok_or_else(|| Error::invalid_data("metadata string budget overflowed"))?;
    if budget.materialized_metadata_string_bytes > limits.maximum_materialized_metadata_string_bytes
    {
        return Err(Error::invalid_data(format!(
            "serialized metadata strings exceed the {} byte limit",
            limits.maximum_materialized_metadata_string_bytes
        )));
    }
    Ok(())
}

fn charge_type_tree_nodes(
    count: usize,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<()> {
    budget.type_tree_nodes = budget
        .type_tree_nodes
        .checked_add(count)
        .ok_or_else(|| Error::invalid_data("type tree node budget overflowed"))?;
    if budget.type_tree_nodes > limits.maximum_total_type_tree_nodes {
        return Err(Error::invalid_data(format!(
            "serialized file exceeds the {} total type tree node limit",
            limits.maximum_total_type_tree_nodes
        )));
    }
    Ok(())
}

fn charge_type_tree_string_buffer(
    length: usize,
    limits: &SerializedParseLimits,
    budget: &mut SerializedParseBudget,
) -> Result<()> {
    budget.type_tree_string_buffer_bytes = budget
        .type_tree_string_buffer_bytes
        .checked_add(length)
        .ok_or_else(|| Error::invalid_data("type tree string buffer budget overflowed"))?;
    if budget.type_tree_string_buffer_bytes > limits.maximum_total_string_buffer_bytes {
        return Err(Error::invalid_data(format!(
            "serialized file exceeds the {} byte total type tree string-buffer limit",
            limits.maximum_total_string_buffer_bytes
        )));
    }
    Ok(())
}

fn validate_blob_type_tree_levels(nodes: &[TypeTreeNode]) -> Result<()> {
    let Some(root) = nodes.first() else {
        return Ok(());
    };
    if root.level != 0 {
        return Err(Error::invalid_data(format!(
            "type tree root has level {}, expected 0",
            root.level
        )));
    }
    let mut previous_level = root.level;
    for node in &nodes[1..] {
        if node.level == 0 {
            return Err(Error::invalid_data("type tree contains more than one root"));
        }
        if node.level > previous_level.saturating_add(1) {
            return Err(Error::invalid_data(format!(
                "type tree level jumps from {previous_level} to {}",
                node.level
            )));
        }
        previous_level = node.level;
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn common_type_tree_string(offset: u32) -> Option<&'static str> {
    Some(match offset {
        0 => "AABB",
        5 => "AnimationClip",
        19 => "AnimationCurve",
        34 => "AnimationState",
        49 => "Array",
        55 => "Base",
        60 => "BitField",
        69 => "bitset",
        76 => "bool",
        81 => "char",
        86 => "ColorRGBA",
        96 => "Component",
        106 => "data",
        111 => "deque",
        117 => "double",
        124 => "dynamic_array",
        138 => "FastPropertyName",
        155 => "first",
        161 => "float",
        167 => "Font",
        172 => "GameObject",
        183 => "Generic Mono",
        196 => "GradientNEW",
        208 => "GUID",
        213 => "GUIStyle",
        222 => "int",
        226 => "list",
        231 => "long long",
        241 => "map",
        245 => "Matrix4x4f",
        256 => "MdFour",
        263 => "MonoBehaviour",
        277 => "MonoScript",
        288 => "m_ByteSize",
        299 => "m_Curve",
        307 => "m_EditorClassIdentifier",
        331 => "m_EditorHideFlags",
        349 => "m_Enabled",
        359 => "m_ExtensionPtr",
        374 => "m_GameObject",
        387 => "m_Index",
        395 => "m_IsArray",
        405 => "m_IsStatic",
        416 => "m_MetaFlag",
        427 => "m_Name",
        434 => "m_ObjectHideFlags",
        452 => "m_PrefabInternal",
        469 => "m_PrefabParentObject",
        490 => "m_Script",
        499 => "m_StaticEditorFlags",
        519 => "m_Type",
        526 => "m_Version",
        536 => "Object",
        543 => "pair",
        548 => "PPtr<Component>",
        564 => "PPtr<GameObject>",
        581 => "PPtr<Material>",
        596 => "PPtr<MonoBehaviour>",
        616 => "PPtr<MonoScript>",
        633 => "PPtr<Object>",
        646 => "PPtr<Prefab>",
        659 => "PPtr<Sprite>",
        672 => "PPtr<TextAsset>",
        688 => "PPtr<Texture>",
        702 => "PPtr<Texture2D>",
        718 => "PPtr<Transform>",
        734 => "Prefab",
        741 => "Quaternionf",
        753 => "Rectf",
        759 => "RectInt",
        767 => "RectOffset",
        778 => "second",
        785 => "set",
        789 => "short",
        795 => "size",
        800 => "SInt16",
        807 => "SInt32",
        814 => "SInt64",
        821 => "SInt8",
        827 => "staticvector",
        840 => "string",
        847 => "TextAsset",
        857 => "TextMesh",
        866 => "Texture",
        874 => "Texture2D",
        884 => "Transform",
        894 => "TypelessData",
        907 => "UInt16",
        914 => "UInt32",
        921 => "UInt64",
        928 => "UInt8",
        934 => "unsigned int",
        947 => "unsigned long long",
        966 => "unsigned short",
        981 => "vector",
        988 => "Vector2f",
        997 => "Vector3f",
        1006 => "Vector4f",
        1015 => "m_ScriptingClassIdentifier",
        1042 => "Gradient",
        1051 => "Type*",
        1057 => "int2_storage",
        1070 => "int3_storage",
        1083 => "BoundsInt",
        1093 => "m_CorrespondingSourceObject",
        1121 => "m_PrefabInstance",
        1138 => "m_PrefabAsset",
        1152 => "FileSize",
        1161 => "Hash128",
        1169 => "RenderingLayerMask",
        1188 => "fixed_array",
        1200 => "EntityId",
        _ => return None,
    })
}

fn read_hash<R: Read + Seek>(reader: &mut EndianReader<R>) -> Result<[u8; 16]> {
    reader
        .read_bytes(16)?
        .try_into()
        .map_err(|_| Error::invalid_data("failed to read a 16-byte hash"))
}

fn read_count<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    maximum: usize,
    field: &str,
) -> Result<usize> {
    let value = checked_length(reader.read_i32()?, field)?;
    if value > maximum {
        return Err(Error::invalid_data(format!(
            "{field} count {value} exceeds limit {maximum}"
        )));
    }
    Ok(value)
}

fn read_record_count<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    maximum: usize,
    field: &str,
    minimum_record_size: u64,
) -> Result<usize> {
    let count = read_count(reader, maximum, field)?;
    let required = u64::try_from(count)
        .expect("record count fits in u64")
        .checked_mul(minimum_record_size)
        .ok_or_else(|| Error::invalid_data(format!("{field} minimum byte size overflowed")))?;
    let remaining = reader.remaining()?;
    if required > remaining {
        return Err(Error::invalid_data(format!(
            "{field} count {count} requires at least {required} bytes but only {remaining} remain"
        )));
    }
    Ok(count)
}

const fn minimum_serialized_type_size(
    version: SerializedFileFormatVersion,
    type_tree_enabled: bool,
    is_reference_type: bool,
) -> u64 {
    let mut size = 4;
    if version.0 >= 16 {
        size += 1;
    }
    if version.0 >= 17 {
        size += 2;
    }
    if version.0 >= 13 {
        size += 16;
    }
    if type_tree_enabled {
        size += if version.0 >= 12 || version.0 == 10 {
            8
        } else {
            26
        };
        if version.0 >= 21 {
            size += if is_reference_type { 3 } else { 4 };
        }
    }
    size
}

const fn minimum_object_info_size(
    version: SerializedFileFormatVersion,
    big_id_enabled: i32,
) -> u64 {
    let mut size = if big_id_enabled != 0 || version.0 >= 14 {
        8
    } else {
        4
    };
    size += if version.0 >= 22 { 8 } else { 4 };
    size += 8;
    if version.0 < 16 {
        size += 2;
    }
    if version.0 < 11 {
        size += 2;
    }
    if version.0 >= 11 && version.0 < 17 {
        size += 2;
    }
    if version.0 == 15 || version.0 == 16 {
        size += 1;
    }
    size
}

fn reject_duplicate_path_ids(objects: &[ObjectInfo]) -> Result<()> {
    let mut path_ids = Vec::new();
    path_ids.try_reserve_exact(objects.len()).map_err(|error| {
        Error::invalid_data(format!("cannot allocate the Path ID index: {error}"))
    })?;
    path_ids.extend(objects.iter().map(|object| object.path_id));
    path_ids.sort_unstable();
    if let Some(duplicate) = path_ids
        .windows(2)
        .find(|pair| pair[0] == pair[1])
        .map(|pair| pair[0])
    {
        return Err(Error::invalid_data(format!(
            "serialized file contains duplicate Path ID {duplicate}"
        )));
    }
    Ok(())
}

fn reserve_vec<T>(capacity: usize, field: &str) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(capacity).map_err(|error| {
        Error::invalid_data(format!("cannot allocate {capacity} {field}: {error}"))
    })?;
    Ok(values)
}

fn consume_metadata_tail<R: Read + Seek>(reader: &mut EndianReader<R>) -> Result<()> {
    // Unity generators may retain reserved or forward-version bytes inside the
    // declared metadata range. The reader is already bounded to that range, so
    // accepting the unparsed tail cannot cross into object data.
    let end = reader.len()?;
    reader.set_position(end)
}

fn positive_i64(value: i64, field: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| Error::invalid_data(format!("{field} cannot be negative")))
}

fn validate_object_range(start: u64, size: u64, data_start: u64, data_end: u64) -> Result<()> {
    if start < data_start {
        return Err(Error::invalid_data(format!(
            "serialized object starts at {start}, before data offset {data_start}"
        )));
    }
    let end = start
        .checked_add(size)
        .ok_or_else(|| Error::invalid_data("serialized object range overflowed"))?;
    if end > data_end {
        return Err(Error::invalid_data(format!(
            "serialized object range {start}..{end} exceeds object-data end {data_end}"
        )));
    }
    Ok(())
}

fn align_absolute<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    base_offset: u64,
    alignment: u64,
) -> Result<()> {
    let position = reader.position()?;
    let absolute = base_offset
        .checked_add(position)
        .ok_or_else(|| Error::invalid_data("absolute alignment position overflowed"))?;
    let remainder = absolute % alignment;
    if remainder == 0 {
        return Ok(());
    }
    let padding = alignment - remainder;
    let target = position
        .checked_add(padding)
        .ok_or_else(|| Error::invalid_data("aligned reader position overflowed"))?;
    if target > reader.len()? {
        return Err(Error::invalid_data("alignment exceeds the bounded input"));
    }
    reader.set_position(target)
}

fn read_aligned_string_limited<R: Read + Seek>(
    reader: &mut EndianReader<R>,
    base_offset: u64,
    maximum: usize,
    field: &str,
) -> Result<String> {
    let length = checked_length(reader.read_i32()?, field)?;
    if length > maximum {
        return Err(Error::invalid_data(format!(
            "{field} is {length} bytes, exceeding limit {maximum}"
        )));
    }
    let value = reader.read_utf8(length)?;
    if length != 0 {
        align_absolute(reader, base_offset, 4)?;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{
        ObservationBudgetKind, SerializedFile, SerializedObservationBudget,
        SerializedObservationLimits, SerializedOpenOptions, SerializedParseLimits,
    };
    use crate::Error;
    use crate::source::Region;
    use crate::unity_version::UnityVersion;

    #[test]
    fn rejects_pre_v5_formats_as_explicitly_unsupported() {
        for version in 1..=4_u32 {
            // Legacy headers put the endian byte at file_size - metadata_size.
            // No invented metadata follows: the production parser must reject
            // the unsupported format immediately after validating its header.
            let mut bytes = vec![0_u8; 17];
            bytes[0..4].copy_from_slice(&1_u32.to_be_bytes());
            bytes[4..8].copy_from_slice(&17_u32.to_be_bytes());
            bytes[8..12].copy_from_slice(&version.to_be_bytes());
            bytes[12..16].copy_from_slice(&16_u32.to_be_bytes());
            bytes[16] = 0;

            match SerializedFile::open(Region::from_bytes(bytes)) {
                Err(Error::Unsupported(message)) => assert!(
                    message.contains(&format!("version {version}")),
                    "format {version} error did not identify its version: {message}"
                ),
                Err(other) => {
                    panic!("format {version} must be unsupported rather than malformed: {other}")
                }
                Ok(_) => panic!("format {version} unexpectedly parsed without a verified layout"),
            }
        }
    }

    #[test]
    fn parses_v22_metadata_object_index_type_tree_and_text_asset() {
        let bytes = synthetic_v22_text_asset(false);
        let file = SerializedFile::open(Region::from_bytes(bytes)).unwrap();

        assert_eq!(file.header.version.0, 22);
        assert_eq!(file.unity_version.to_string(), "2022.3.62f1");
        assert_eq!(file.target_platform, 13);
        assert!(file.type_tree_enabled);
        assert_eq!(file.types.len(), 1);
        assert_eq!(file.types[0].class_id, 49);
        let tree = file.types[0].type_tree.as_ref().unwrap();
        assert_eq!(tree.nodes[0].type_name, "TextAsset");
        assert_eq!(tree.nodes[0].field_name, "m_Name");
        assert_eq!(file.objects.len(), 1);
        assert_eq!(file.objects[0].path_id, 7);

        let text = file.read_text_asset(0, 1024).unwrap();
        assert_eq!(text.path_id, 7);
        assert_eq!(text.name, "demo");
        assert_eq!(text.script, b"payload");
        assert_eq!(
            file.object_region_by_path_id(7)
                .unwrap()
                .read_to_vec(1024)
                .unwrap(),
            file.read_object_bytes(0, 1024).unwrap()
        );
    }

    #[test]
    fn parses_no_target_text_asset_prefix() {
        let bytes = synthetic_v22_text_asset(true);
        let file = SerializedFile::open(Region::from_bytes(bytes)).unwrap();
        let text = file.read_text_asset(0, 1024).unwrap();
        assert_eq!(text.name, "demo");
        assert_eq!(text.script, b"payload");
    }

    #[test]
    fn accepts_reserved_nonzero_bytes_at_the_end_of_declared_metadata() {
        let mut bytes = synthetic_v22_text_asset(false);
        let metadata_size = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        let metadata_end = 48_usize + usize::try_from(metadata_size).unwrap();
        let data_offset =
            usize::try_from(i64::from_be_bytes(bytes[32..40].try_into().unwrap())).unwrap();
        assert!(metadata_end < data_offset);
        bytes[metadata_end] = 0xa5;
        bytes[20..24].copy_from_slice(&(metadata_size + 1).to_be_bytes());

        let file = SerializedFile::open(Region::from_bytes(bytes)).unwrap();
        assert_eq!(file.objects[0].path_id, 7);
        assert_eq!(file.read_text_asset(0, 1024).unwrap().script, b"payload");
    }

    #[test]
    fn rejects_object_ranges_outside_the_source() {
        let mut bytes = synthetic_v22_text_asset(false);
        let data_offset = i64::from_be_bytes(bytes[32..40].try_into().unwrap());
        let metadata_start = 48_usize;
        let path_marker = 7_i64.to_le_bytes();
        let path_position = bytes[metadata_start..usize::try_from(data_offset).unwrap()]
            .windows(path_marker.len())
            .position(|window| window == path_marker)
            .unwrap()
            + metadata_start;
        let relative_start_position = path_position + 8;
        bytes[relative_start_position..relative_start_position + 8]
            .copy_from_slice(&i64::MAX.to_le_bytes());

        assert!(SerializedFile::open(Region::from_bytes(bytes)).is_err());
    }

    #[test]
    fn enforces_metadata_count_limits_before_allocation() {
        let bytes = synthetic_v22_text_asset(false);
        let limits = SerializedParseLimits {
            maximum_types: 0,
            ..SerializedParseLimits::default()
        };
        assert!(SerializedFile::open_with_limits(Region::from_bytes(bytes), limits).is_err());
    }

    #[test]
    fn observation_parser_budgets_are_shared_non_refundable_and_precharged() {
        let bytes = synthetic_v22_observation_budget_fields();
        let mut baseline = observation_limits();
        baseline.allocation_bytes = u64::MAX;
        let baseline_budget = SerializedObservationBudget::new(baseline);
        let mut remaining_objects = 2;
        assert!(run_observation(&bytes, &baseline_budget, &mut remaining_objects).unwrap());

        let categories = [
            ObservationBudgetKind::MetadataBytes,
            ObservationBudgetKind::Types,
            ObservationBudgetKind::ScriptTypes,
            ObservationBudgetKind::Externals,
            ObservationBudgetKind::ReferenceTypes,
            ObservationBudgetKind::TypeDependencies,
            ObservationBudgetKind::TypeTreeNodes,
            ObservationBudgetKind::TypeTreeStringBufferBytes,
            ObservationBudgetKind::MaterializedStringBytes,
            ObservationBudgetKind::ResolvedStringBytes,
            ObservationBudgetKind::AllocationBytes,
        ];
        for category in categories {
            let used = baseline_budget.used(category);
            assert!(
                used > 0,
                "{} must be exercised by the fixture",
                category.label()
            );

            let mut exact_limits = observation_limits();
            exact_limits.allocation_bytes = u64::MAX;
            set_observation_limit(&mut exact_limits, category, used);
            let exact_budget = SerializedObservationBudget::new(exact_limits);
            let mut remaining_objects = 2;
            assert!(run_observation(&bytes, &exact_budget, &mut remaining_objects).unwrap());
            assert_eq!(
                exact_budget.used(category),
                used,
                "{} boundary",
                category.label()
            );

            let mut short_limits = observation_limits();
            short_limits.allocation_bytes = u64::MAX;
            set_observation_limit(&mut short_limits, category, used - 1);
            let short_budget = SerializedObservationBudget::new(short_limits);
            let mut remaining_objects = 2;
            assert!(run_observation(&bytes, &short_budget, &mut remaining_objects).is_err());
            assert_eq!(
                short_budget.exceeded().map(|(name, _, _)| name),
                Some(category.label()),
                "{} over-limit",
                category.label()
            );
            assert_eq!(short_budget.used(category), used - 1);
        }

        let mut shared_limits = observation_limits();
        shared_limits.allocation_bytes = u64::MAX;
        shared_limits.types = 1;
        let shared = SerializedObservationBudget::new(shared_limits);
        let mut remaining_objects = 2;
        assert!(run_observation(&bytes, &shared, &mut remaining_objects).unwrap());
        assert!(run_observation(&bytes, &shared, &mut remaining_objects).is_err());
        assert_eq!(shared.used(ObservationBudgetKind::Types), 1);
        assert_eq!(
            shared.exceeded().map(|(name, _, _)| name),
            Some(ObservationBudgetKind::Types.label())
        );
    }

    #[test]
    fn failed_observation_parse_keeps_precharged_usage() {
        let mut malformed = synthetic_v22_observation_budget_fields();
        let data_offset =
            usize::try_from(i64::from_be_bytes(malformed[32..40].try_into().unwrap())).unwrap();
        let path_marker = 7_i64.to_le_bytes();
        let path_position = malformed[48..data_offset]
            .windows(path_marker.len())
            .position(|window| window == path_marker)
            .unwrap()
            + 48;
        malformed[path_position + 8..path_position + 16].copy_from_slice(&i64::MAX.to_le_bytes());

        let mut limits = observation_limits();
        limits.types = 1;
        limits.metadata_bytes =
            2 * u64::from(u32::from_be_bytes(malformed[20..24].try_into().unwrap()));
        limits.allocation_bytes = u64::MAX;
        let budget = SerializedObservationBudget::new(limits);
        let mut remaining_objects = 2;
        assert!(run_observation(&malformed, &budget, &mut remaining_objects).is_err());
        assert_eq!(budget.used(ObservationBudgetKind::Types), 1);

        let valid = synthetic_v22_observation_budget_fields();
        assert!(run_observation(&valid, &budget, &mut remaining_objects).is_err());
        assert_eq!(
            budget.exceeded().map(|(name, _, _)| name),
            Some(ObservationBudgetKind::Types.label()),
            "a failed parse cannot refund its type-table reservation"
        );
    }

    #[test]
    fn observation_budget_does_not_change_default_serialized_loading() {
        let bytes = synthetic_v22_observation_budget_fields();
        let ordinary = SerializedFile::open(Region::from_bytes(bytes.clone())).unwrap();
        let mut limits = observation_limits();
        limits.types = 0;
        let budget = SerializedObservationBudget::new(limits);
        let mut remaining_objects = 1;
        assert!(run_observation(&bytes, &budget, &mut remaining_objects).is_err());
        assert_eq!(ordinary.objects.len(), 1);
        assert_eq!(ordinary.types.len(), 1);
    }

    #[test]
    fn a_bundle_revision_only_overrides_files_that_cannot_state_their_own_version() {
        let hint = UnityVersion::new(2022, 3, 62);
        let explicit = UnityVersion::new(6000, 2, 0);
        let options = |bundle_version_hint, unity_version_override| SerializedOpenOptions {
            unity_version_override,
            bundle_version_hint,
            ..SerializedOpenOptions::default()
        };

        // Format 6 stores no version string, so the managed reader substitutes
        // the enclosing bundle's revision and so does this one.
        let legacy = synthetic_versioned_file(SyntheticOptions {
            version: 6,
            ..SyntheticOptions::default()
        });
        let file = SerializedFile::open_with_options(
            Region::from_bytes(legacy.bytes.clone()),
            options(Some(hint.clone()), None),
        )
        .unwrap();
        assert_eq!(file.unity_version_string, "2.5.0f1");
        assert_eq!(file.unity_version, hint);

        // Format 13 declares 2018.4.0f1. The managed reader leaves that alone
        // for anything at or above format 7, so the bundle revision must not
        // silently shift every downstream version gate.
        let modern = synthetic_versioned_file(SyntheticOptions {
            version: 13,
            ..SyntheticOptions::default()
        });
        let file = SerializedFile::open_with_options(
            Region::from_bytes(modern.bytes.clone()),
            options(Some(hint.clone()), None),
        )
        .unwrap();
        assert_eq!(file.unity_version_string, "2018.4.0f1");
        assert_eq!(file.unity_version.full_version, "2018.4.0f1");

        // An explicit caller override outranks both, at either format version.
        for fixture in [&legacy, &modern] {
            let file = SerializedFile::open_with_options(
                Region::from_bytes(fixture.bytes.clone()),
                options(Some(hint.clone()), Some(explicit.clone())),
            )
            .unwrap();
            assert_eq!(file.unity_version, explicit);
        }
    }

    #[test]
    fn parses_v5_and_v8_legacy_eof_metadata_in_both_endiannesses() {
        let v5 = synthetic_versioned_file(SyntheticOptions {
            version: 5,
            endian: SyntheticEndian::Little,
            ..SyntheticOptions::default()
        });
        let v5_file = SerializedFile::open(Region::from_bytes(v5.bytes)).unwrap();
        assert_eq!(v5_file.header.metadata_range().unwrap().start, 20);
        assert_eq!(v5_file.header.object_data_end().unwrap(), 20);
        assert_eq!(v5_file.unity_version_string, "2.5.0f1");
        assert_eq!(v5_file.target_platform, 9_999);
        assert_eq!(v5_file.objects[0].path_id, v5.path_id);
        assert_eq!(v5_file.objects[0].destroyed, 9);
        assert_eq!(v5_file.objects[0].serialized_type_index, Some(0));
        assert_eq!(v5_file.read_object_bytes(0, 16).unwrap(), v5.object);

        let v8 = synthetic_versioned_file(SyntheticOptions {
            version: 8,
            endian: SyntheticEndian::Big,
            big_id_enabled: true,
            ..SyntheticOptions::default()
        });
        let v8_file = SerializedFile::open(Region::from_bytes(v8.bytes)).unwrap();
        assert_eq!(v8_file.header.metadata_range().unwrap().start, 20);
        assert_eq!(v8_file.header.endianness, 1);
        assert_eq!(v8_file.unity_version_string, "2018.4.0f1");
        assert_eq!(v8_file.target_platform, 13);
        assert_eq!(v8_file.big_id_enabled, 1);
        assert_eq!(v8_file.objects[0].path_id, v8.path_id);
        assert_eq!(v8_file.objects[0].byte_start, 16);
        assert_eq!(v8_file.read_object_bytes(0, 16).unwrap(), v8.object);
    }

    #[test]
    fn selects_recursive_and_blob_type_trees_across_v10_v11_v12() {
        for version in [10, 11, 12] {
            let fixture = synthetic_versioned_file(SyntheticOptions {
                version,
                big_id_enabled: true,
                ..SyntheticOptions::default()
            });
            let file = SerializedFile::open(Region::from_bytes(fixture.bytes)).unwrap();
            let tree = file.types[0].type_tree.as_ref().unwrap();
            let uses_blob = version == 10 || version == 12;

            assert_eq!(tree.nodes.len(), 1);
            assert_eq!(tree.nodes[0].type_name, "TextAsset");
            assert_eq!(tree.nodes[0].field_name, "m_Name");
            assert_eq!(tree.nodes[0].type_string_offset.is_some(), uses_blob);
            assert_eq!(tree.string_buffer.is_empty(), !uses_blob);
            assert_eq!(file.objects[0].path_id, fixture.path_id);
            assert_eq!(file.objects[0].destroyed, if version == 10 { 9 } else { 0 });
            assert_eq!(
                file.objects[0].script_type_index,
                (version >= 11).then_some(-3)
            );
            assert_eq!(file.script_types.len(), usize::from(version >= 11));
        }
    }

    #[test]
    fn parses_v13_with_type_tree_disabled() {
        let fixture = synthetic_versioned_file(SyntheticOptions {
            version: 13,
            type_tree_enabled: false,
            ..SyntheticOptions::default()
        });
        let file = SerializedFile::open(Region::from_bytes(fixture.bytes)).unwrap();

        assert!(!file.type_tree_enabled);
        assert!(file.types[0].type_tree.is_none());
        assert_eq!(file.types[0].old_type_hash, Some([0xa5; 16]));
        assert_eq!(file.big_id_enabled, 0);
        assert_eq!(file.objects[0].path_id, fixture.path_id);
        assert_eq!(file.objects[0].script_type_index, Some(-3));
    }

    #[test]
    fn parses_v14_aligned_64_bit_path_ids() {
        let fixture = synthetic_versioned_file(SyntheticOptions {
            version: 14,
            type_tree_enabled: false,
            ..SyntheticOptions::default()
        });
        let file = SerializedFile::open(Region::from_bytes(fixture.bytes)).unwrap();

        assert_eq!(file.big_id_enabled, 0);
        assert_eq!(file.objects[0].path_id, fixture.path_id);
        assert_eq!(file.objects[0].path_id, 0x0102_0304_0506_0708);
        assert_eq!(file.script_types.len(), 1);
        assert_eq!(
            file.script_types[0].local_identifier_in_file,
            0x1112_1314_1516_1718
        );
        assert_eq!(file.read_object_bytes(0, 16).unwrap(), fixture.object);
    }

    #[test]
    fn switches_from_v16_object_script_fields_to_v17_type_indexing() {
        for version in [16, 17] {
            let fixture = synthetic_versioned_file(SyntheticOptions {
                version,
                type_tree_enabled: false,
                ..SyntheticOptions::default()
            });
            let file = SerializedFile::open(Region::from_bytes(fixture.bytes)).unwrap();
            let kind = &file.types[0];
            let object = &file.objects[0];

            assert!(kind.is_stripped_type);
            assert_eq!(kind.script_type_index, if version == 16 { -1 } else { 3 });
            assert_eq!(object.type_id, 0);
            assert_eq!(object.class_id, 49);
            assert_eq!(object.serialized_type_index, Some(0));
            assert_eq!(object.script_type_index, (version == 16).then_some(-3));
            assert_eq!(object.stripped, u8::from(version == 16));
        }
    }

    #[test]
    fn parses_v19_v20_v21_type_tree_reference_and_dependency_gates() {
        let v19 = synthetic_versioned_file(SyntheticOptions {
            version: 19,
            ..SyntheticOptions::default()
        });
        let v19_file = SerializedFile::open(Region::from_bytes(v19.bytes)).unwrap();
        let v19_tree = v19_file.types[0].type_tree.as_ref().unwrap();
        assert_eq!(v19_tree.nodes[0].reference_type_hash, 0x0102_0304_0506_0708);
        assert!(v19_file.reference_types.is_empty());
        assert!(v19_file.types[0].type_dependencies.is_empty());

        let v20 = synthetic_versioned_file(SyntheticOptions {
            version: 20,
            type_tree_enabled: false,
            include_reference_type: true,
            ..SyntheticOptions::default()
        });
        let v20_file = SerializedFile::open(Region::from_bytes(v20.bytes)).unwrap();
        assert_eq!(v20_file.reference_types.len(), 1);
        assert_eq!(v20_file.reference_types[0].class_id, 47);
        assert!(v20_file.reference_types[0].type_tree.is_none());
        assert!(v20_file.reference_types[0].class_name.is_none());

        let v21 = synthetic_versioned_file(SyntheticOptions {
            version: 21,
            include_reference_type: true,
            ..SyntheticOptions::default()
        });
        let v21_file = SerializedFile::open(Region::from_bytes(v21.bytes)).unwrap();
        assert_eq!(v21_file.types[0].type_dependencies, [77]);
        assert_eq!(v21_file.reference_types.len(), 1);
        assert_eq!(
            v21_file.reference_types[0].class_name.as_deref(),
            Some("ReferenceClass")
        );
        assert_eq!(
            v21_file.reference_types[0].namespace.as_deref(),
            Some("Tests")
        );
        assert_eq!(
            v21_file.reference_types[0].assembly_name.as_deref(),
            Some("Tests.dll")
        );
        assert!(v21_file.reference_types[0].type_dependencies.is_empty());
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SyntheticEndian {
        Little,
        Big,
    }

    impl SyntheticEndian {
        const fn marker(self) -> u8 {
            match self {
                Self::Little => 0,
                Self::Big => 1,
            }
        }

        fn push_i16(self, output: &mut Vec<u8>, value: i16) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }

        fn push_u16(self, output: &mut Vec<u8>, value: u16) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }

        fn push_i32(self, output: &mut Vec<u8>, value: i32) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }

        fn push_u32(self, output: &mut Vec<u8>, value: u32) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }

        fn push_i64(self, output: &mut Vec<u8>, value: i64) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }

        fn push_u64(self, output: &mut Vec<u8>, value: u64) {
            match self {
                Self::Little => output.extend_from_slice(&value.to_le_bytes()),
                Self::Big => output.extend_from_slice(&value.to_be_bytes()),
            }
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct SyntheticOptions {
        version: u32,
        endian: SyntheticEndian,
        type_tree_enabled: bool,
        big_id_enabled: bool,
        include_reference_type: bool,
    }

    impl Default for SyntheticOptions {
        fn default() -> Self {
            Self {
                version: 21,
                endian: SyntheticEndian::Little,
                type_tree_enabled: true,
                big_id_enabled: false,
                include_reference_type: false,
            }
        }
    }

    struct SyntheticFixture {
        bytes: Vec<u8>,
        object: Vec<u8>,
        path_id: i64,
    }

    fn synthetic_versioned_file(options: SyntheticOptions) -> SyntheticFixture {
        assert!((5..=21).contains(&options.version));
        assert!(options.version >= 20 || !options.include_reference_type);
        let object = vec![0xde, 0xad, 0xbe, 0xef];
        let layout = SyntheticLayout::new(options);
        let mut metadata = Vec::new();
        push_synthetic_metadata_header(&mut metadata, options, layout);
        push_synthetic_object_info(&mut metadata, options, layout, object.len());
        push_synthetic_script_types(&mut metadata, options, layout.metadata_base);
        push_synthetic_metadata_tail(&mut metadata, options, layout.type_tree_enabled);

        let bytes = assemble_synthetic_file(options, &metadata, &object);
        SyntheticFixture {
            bytes,
            object,
            path_id: layout.path_id,
        }
    }

    #[derive(Clone, Copy)]
    struct SyntheticLayout {
        metadata_base: usize,
        type_tree_enabled: bool,
        big_id_enabled: bool,
        path_id: i64,
    }

    impl SyntheticLayout {
        fn new(options: SyntheticOptions) -> Self {
            let big_id_enabled = (7..14).contains(&options.version) && options.big_id_enabled;
            Self {
                metadata_base: if options.version < 9 { 0 } else { 20 },
                type_tree_enabled: options.version < 13 || options.type_tree_enabled,
                big_id_enabled,
                path_id: if big_id_enabled || options.version >= 14 {
                    0x0102_0304_0506_0708
                } else {
                    0x0102_0304
                },
            }
        }
    }

    fn push_synthetic_metadata_header(
        metadata: &mut Vec<u8>,
        options: SyntheticOptions,
        layout: SyntheticLayout,
    ) {
        if options.version >= 7 {
            push_c_string(metadata, "2018.4.0f1");
        }
        if options.version >= 8 {
            options.endian.push_i32(metadata, 13);
        }
        if options.version >= 13 {
            metadata.push(u8::from(layout.type_tree_enabled));
        }
        options.endian.push_i32(metadata, 1);
        push_synthetic_type(metadata, options, false, layout.type_tree_enabled);
        if (7..14).contains(&options.version) {
            options
                .endian
                .push_i32(metadata, i32::from(layout.big_id_enabled));
        }
    }

    fn push_synthetic_object_info(
        metadata: &mut Vec<u8>,
        options: SyntheticOptions,
        layout: SyntheticLayout,
        object_length: usize,
    ) {
        options.endian.push_i32(metadata, 1);
        push_synthetic_path_id(metadata, options, layout);
        options.endian.push_u32(metadata, 0);
        options.endian.push_u32(
            metadata,
            u32::try_from(object_length).expect("synthetic object length fits in u32"),
        );
        options
            .endian
            .push_i32(metadata, if options.version < 16 { 49 } else { 0 });
        if options.version < 16 {
            options.endian.push_u16(metadata, 49);
        }
        if options.version < 11 {
            options.endian.push_u16(metadata, 9);
        }
        if (11..17).contains(&options.version) {
            options.endian.push_i16(metadata, -3);
        }
        if matches!(options.version, 15 | 16) {
            metadata.push(1);
        }
    }

    fn push_synthetic_path_id(
        metadata: &mut Vec<u8>,
        options: SyntheticOptions,
        layout: SyntheticLayout,
    ) {
        if layout.big_id_enabled {
            options.endian.push_i64(metadata, layout.path_id);
        } else if options.version < 14 {
            options.endian.push_i32(
                metadata,
                i32::try_from(layout.path_id).expect("short synthetic path ID fits in i32"),
            );
        } else {
            align_vec_with_base(metadata, layout.metadata_base, 4);
            options.endian.push_i64(metadata, layout.path_id);
        }
    }

    fn push_synthetic_script_types(
        metadata: &mut Vec<u8>,
        options: SyntheticOptions,
        metadata_base: usize,
    ) {
        if options.version < 11 {
            return;
        }
        options.endian.push_i32(metadata, 1);
        options.endian.push_i32(metadata, 2);
        if options.version < 14 {
            options.endian.push_i32(metadata, 0x1112_1314);
        } else {
            align_vec_with_base(metadata, metadata_base, 4);
            options.endian.push_i64(metadata, 0x1112_1314_1516_1718);
        }
    }

    fn push_synthetic_metadata_tail(
        metadata: &mut Vec<u8>,
        options: SyntheticOptions,
        type_tree_enabled: bool,
    ) {
        options.endian.push_i32(metadata, 0);
        if options.version >= 20 {
            options
                .endian
                .push_i32(metadata, i32::from(options.include_reference_type));
            if options.include_reference_type {
                push_synthetic_type(metadata, options, true, type_tree_enabled);
            }
        }
        push_c_string(metadata, "fixture-user");
    }

    fn push_synthetic_type(
        output: &mut Vec<u8>,
        options: SyntheticOptions,
        is_reference_type: bool,
        type_tree_enabled: bool,
    ) {
        let endian = options.endian;
        let class_id = if is_reference_type { 47 } else { 49 };
        endian.push_i32(output, class_id);
        if options.version >= 16 {
            output.push(u8::from(!is_reference_type));
        }
        let script_type_index = if is_reference_type { -1 } else { 3 };
        if options.version >= 17 {
            endian.push_i16(output, script_type_index);
        }
        if options.version >= 13 {
            output.extend_from_slice(&[0xa5; 16]);
        }
        if !type_tree_enabled {
            return;
        }

        if options.version >= 12 || options.version == 10 {
            push_synthetic_blob_type_tree(output, options);
        } else {
            push_synthetic_recursive_type_tree(output, options);
        }
        if options.version >= 21 {
            if is_reference_type {
                push_c_string(output, "ReferenceClass");
                push_c_string(output, "Tests");
                push_c_string(output, "Tests.dll");
            } else {
                endian.push_i32(output, 1);
                endian.push_i32(output, 77);
            }
        }
    }

    fn push_synthetic_blob_type_tree(output: &mut Vec<u8>, options: SyntheticOptions) {
        let endian = options.endian;
        endian.push_i32(output, 1);
        endian.push_i32(output, 1);
        endian.push_u16(output, 2);
        output.push(0);
        output.push(1);
        endian.push_u32(output, 0x8000_0000 | 0x034f);
        endian.push_u32(output, 0x8000_0000 | 0x01ab);
        endian.push_i32(output, -1);
        endian.push_i32(output, 0);
        endian.push_i32(output, 0x4000);
        if options.version >= 19 {
            endian.push_u64(output, 0x0102_0304_0506_0708);
        }
        output.push(0);
    }

    fn push_synthetic_recursive_type_tree(output: &mut Vec<u8>, options: SyntheticOptions) {
        let endian = options.endian;
        push_c_string(output, "TextAsset");
        push_c_string(output, "m_Name");
        endian.push_i32(output, -1);
        endian.push_i32(output, 0);
        endian.push_i32(output, 1);
        endian.push_i32(output, 2);
        endian.push_i32(output, 0x4000);
        endian.push_i32(output, 0);
    }

    fn assemble_synthetic_file(
        options: SyntheticOptions,
        metadata: &[u8],
        object: &[u8],
    ) -> Vec<u8> {
        if options.version < 9 {
            let metadata_size = 1 + metadata.len();
            let file_size = 16 + object.len() + metadata_size;
            let mut bytes = vec![0_u8; 16];
            bytes[0..4].copy_from_slice(
                &u32::try_from(metadata_size)
                    .expect("synthetic metadata size fits in u32")
                    .to_be_bytes(),
            );
            bytes[4..8].copy_from_slice(
                &u32::try_from(file_size)
                    .expect("synthetic file size fits in u32")
                    .to_be_bytes(),
            );
            bytes[8..12].copy_from_slice(&options.version.to_be_bytes());
            bytes[12..16].copy_from_slice(&16_u32.to_be_bytes());
            bytes.extend_from_slice(object);
            bytes.push(options.endian.marker());
            bytes.extend_from_slice(metadata);
            return bytes;
        }

        let data_offset = (20 + metadata.len()).next_multiple_of(16);
        let file_size = data_offset + object.len();
        let mut bytes = vec![0_u8; 20];
        bytes[0..4].copy_from_slice(
            &u32::try_from(metadata.len())
                .expect("synthetic metadata size fits in u32")
                .to_be_bytes(),
        );
        bytes[4..8].copy_from_slice(
            &u32::try_from(file_size)
                .expect("synthetic file size fits in u32")
                .to_be_bytes(),
        );
        bytes[8..12].copy_from_slice(&options.version.to_be_bytes());
        bytes[12..16].copy_from_slice(
            &u32::try_from(data_offset)
                .expect("synthetic data offset fits in u32")
                .to_be_bytes(),
        );
        bytes[16] = options.endian.marker();
        bytes.extend_from_slice(metadata);
        bytes.resize(data_offset, 0);
        bytes.extend_from_slice(object);
        bytes
    }

    fn push_c_string(output: &mut Vec<u8>, value: &str) {
        output.extend_from_slice(value.as_bytes());
        output.push(0);
    }

    fn observation_limits() -> SerializedObservationLimits {
        SerializedObservationLimits {
            metadata_bytes: u64::MAX,
            types: usize::MAX,
            script_types: usize::MAX,
            externals: usize::MAX,
            reference_types: usize::MAX,
            type_dependencies: usize::MAX,
            type_tree_nodes: usize::MAX,
            type_tree_string_buffer_bytes: usize::MAX,
            materialized_string_bytes: usize::MAX,
            resolved_string_bytes: usize::MAX,
            allocation_bytes: u64::MAX,
        }
    }

    fn set_observation_limit(
        limits: &mut SerializedObservationLimits,
        category: ObservationBudgetKind,
        value: u64,
    ) {
        let count = usize::try_from(value).unwrap();
        match category {
            ObservationBudgetKind::MetadataBytes => limits.metadata_bytes = value,
            ObservationBudgetKind::Types => limits.types = count,
            ObservationBudgetKind::ScriptTypes => limits.script_types = count,
            ObservationBudgetKind::Externals => limits.externals = count,
            ObservationBudgetKind::ReferenceTypes => limits.reference_types = count,
            ObservationBudgetKind::TypeDependencies => limits.type_dependencies = count,
            ObservationBudgetKind::TypeTreeNodes => limits.type_tree_nodes = count,
            ObservationBudgetKind::TypeTreeStringBufferBytes => {
                limits.type_tree_string_buffer_bytes = count;
            }
            ObservationBudgetKind::MaterializedStringBytes => {
                limits.materialized_string_bytes = count;
            }
            ObservationBudgetKind::ResolvedStringBytes => limits.resolved_string_bytes = count,
            ObservationBudgetKind::AllocationBytes => limits.allocation_bytes = value,
        }
    }

    #[test]
    fn fallible_lossy_conversion_matches_the_standard_library() {
        for input in [
            &b""[..],
            b"plain",
            b"\xff",
            b"a\xffb",
            b"\xe2\x82",
            b"\xe2\x82x\xf0\x9f\x98",
            "ハロー".as_bytes(),
            b"\xc3\x28\xa0\xa1\xed\xa0\x80",
        ] {
            let converted = super::utf8_lossy_fallible(input).unwrap();
            assert_eq!(converted, String::from_utf8_lossy(input));
            assert_eq!(converted.capacity(), converted.len());
        }
    }

    fn run_observation(
        bytes: &[u8],
        budget: &SerializedObservationBudget,
        remaining_objects: &mut usize,
    ) -> crate::Result<bool> {
        let observation = SerializedFile::open_for_observation(
            Region::from_bytes(bytes.to_vec()),
            SerializedOpenOptions {
                limits: observation_parse_limits(),
                ..SerializedOpenOptions::default()
            },
            remaining_objects,
            budget.clone(),
        )?;
        Ok(observation.is_ok())
    }

    fn observation_parse_limits() -> SerializedParseLimits {
        SerializedParseLimits {
            maximum_metadata_bytes: 16 * 1024 * 1024,
            maximum_types: 100_000,
            maximum_objects: 100_000,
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

    fn synthetic_v22_observation_budget_fields() -> Vec<u8> {
        let mut metadata = Vec::new();
        push_c_string(&mut metadata, "2022.3.62f1");
        push_i32_le(&mut metadata, 13);
        metadata.push(1); // TypeTrees enabled

        push_i32_le(&mut metadata, 1); // serialized types
        push_i32_le(&mut metadata, 49);
        metadata.push(0); // not stripped
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0x11; 16]); // old type hash
        push_i32_le(&mut metadata, 1); // one type-tree node
        let string_buffer = b"TextAsset\0m_Name\0";
        push_i32_le(&mut metadata, i32::try_from(string_buffer.len()).unwrap());
        metadata.extend_from_slice(&2_u16.to_le_bytes()); // type-tree node version
        metadata.push(0); // level
        metadata.push(0); // type flags
        push_u32_le(&mut metadata, 0); // type name offset
        push_u32_le(&mut metadata, 10); // field name offset
        push_i32_le(&mut metadata, -1); // byte size
        push_i32_le(&mut metadata, 0); // node index
        push_i32_le(&mut metadata, 0); // meta flags
        metadata.extend_from_slice(&0_u64.to_le_bytes()); // reference hash
        metadata.extend_from_slice(string_buffer);
        push_i32_le(&mut metadata, 1); // type dependencies
        push_i32_le(&mut metadata, 0);

        push_i32_le(&mut metadata, 1); // object rows
        align_vec_with_base(&mut metadata, 48, 4);
        push_i64_le(&mut metadata, 7);
        push_i64_le(&mut metadata, 0); // object data relative offset
        push_u32_le(&mut metadata, 1); // object payload bytes
        push_i32_le(&mut metadata, 0); // type-table index

        push_i32_le(&mut metadata, 1); // script types
        push_i32_le(&mut metadata, 0); // local serialized-file index
        align_vec_with_base(&mut metadata, 48, 4);
        push_i64_le(&mut metadata, 7);

        push_i32_le(&mut metadata, 1); // externals
        push_c_string(&mut metadata, "prefix");
        metadata.extend_from_slice(&[0x22; 16]);
        push_i32_le(&mut metadata, 1);
        push_c_string(&mut metadata, "external.assets");

        push_i32_le(&mut metadata, 1); // reference types
        push_i32_le(&mut metadata, 49);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0x33; 16]);
        push_i32_le(&mut metadata, 0); // reference type tree nodes
        push_i32_le(&mut metadata, 0); // reference type string buffer
        push_c_string(&mut metadata, "ReferenceClass");
        push_c_string(&mut metadata, "Namespace");
        push_c_string(&mut metadata, "Assembly");
        push_c_string(&mut metadata, "user-info");

        let metadata_length = u32::try_from(metadata.len()).unwrap();
        let metadata_end = 48_usize.checked_add(metadata.len()).unwrap();
        let data_offset = metadata_end.checked_add(15).unwrap() / 16 * 16;
        let file_size = data_offset.checked_add(1).unwrap();
        let mut bytes = vec![0_u8; 48];
        bytes[8..12].copy_from_slice(&22_u32.to_be_bytes());
        bytes[16] = 0;
        bytes[20..24].copy_from_slice(&metadata_length.to_be_bytes());
        bytes[24..32].copy_from_slice(&i64::try_from(file_size).unwrap().to_be_bytes());
        bytes[32..40].copy_from_slice(&i64::try_from(data_offset).unwrap().to_be_bytes());
        bytes.extend_from_slice(&metadata);
        bytes.resize(data_offset, 0);
        bytes.push(0x5a);
        bytes
    }

    fn synthetic_v22_text_asset(no_target: bool) -> Vec<u8> {
        let mut object = Vec::new();
        if no_target {
            push_u32_le(&mut object, 0);
            for _ in 0..2 {
                push_i32_le(&mut object, 0);
                push_i64_le(&mut object, 0);
            }
        }
        push_i32_le(&mut object, 4);
        object.extend_from_slice(b"demo");
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 7);
        object.extend_from_slice(b"payload");

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, if no_target { -2 } else { 13 });
        metadata.push(1);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 49);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0_u8; 16]);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 0);
        metadata.extend_from_slice(&2_u16.to_le_bytes());
        metadata.push(0);
        metadata.push(0);
        push_u32_le(&mut metadata, 0x8000_0000 | 0x034f);
        push_u32_le(&mut metadata, 0x8000_0000 | 0x01ab);
        push_i32_le(&mut metadata, -1);
        push_i32_le(&mut metadata, 0);
        push_i32_le(&mut metadata, 0);
        metadata.extend_from_slice(&0_u64.to_le_bytes());
        push_i32_le(&mut metadata, 0);
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        push_i64_le(&mut metadata, 7);
        push_i64_le(&mut metadata, 0);
        push_u32_le(
            &mut metadata,
            u32::try_from(object.len()).expect("test object length fits in u32"),
        );
        push_i32_le(&mut metadata, 0);
        push_i32_le(&mut metadata, 0);
        push_i32_le(&mut metadata, 0);
        push_i32_le(&mut metadata, 0);
        metadata.push(0);

        let metadata_end = 48_u64 + u64::try_from(metadata.len()).unwrap();
        let data_offset = metadata_end
            .checked_add(15)
            .expect("test data offset does not overflow")
            / 16
            * 16;
        let file_size = data_offset + u64::try_from(object.len()).unwrap();
        let mut bytes = vec![0_u8; 48];
        bytes[8..12].copy_from_slice(&22_u32.to_be_bytes());
        bytes[16] = 0;
        bytes[20..24].copy_from_slice(
            &u32::try_from(metadata.len())
                .expect("test metadata length fits in u32")
                .to_be_bytes(),
        );
        bytes[24..32].copy_from_slice(
            &i64::try_from(file_size)
                .expect("test file size fits in i64")
                .to_be_bytes(),
        );
        bytes[32..40].copy_from_slice(
            &i64::try_from(data_offset)
                .expect("test data offset fits in i64")
                .to_be_bytes(),
        );
        bytes.extend_from_slice(&metadata);
        bytes.resize(
            usize::try_from(data_offset).expect("test data offset fits in usize"),
            0,
        );
        bytes.extend_from_slice(&object);
        bytes
    }

    fn push_i32_le(output: &mut Vec<u8>, value: i32) {
        output.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32_le(output: &mut Vec<u8>, value: u32) {
        output.extend_from_slice(&value.to_le_bytes());
    }

    fn push_i64_le(output: &mut Vec<u8>, value: i64) {
        output.extend_from_slice(&value.to_le_bytes());
    }

    fn align_vec(output: &mut Vec<u8>, alignment: usize) {
        while !output.len().is_multiple_of(alignment) {
            output.push(0);
        }
    }

    fn align_vec_with_base(output: &mut Vec<u8>, base: usize, alignment: usize) {
        while !(base + output.len()).is_multiple_of(alignment) {
            output.push(0);
        }
    }
}
