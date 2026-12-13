//! Python binding for the bounded loader of one owned `UnityFS` v8 snapshot.
//!
//! [`UnityFsSnapshot`] wraps [`AssetCollection::load_unityfs_v8_snapshot`]. The
//! binding does not parse anything itself: it copies the caller's bytes into
//! owned storage, forwards the caller's expected digest and budget, and exposes
//! the loader's own results. The `UnityRs` it returns is built from a clone of
//! the very collection the loader's entry mapping describes, so the pairing is
//! by construction. Nothing reachable from Python can rebuild or mutate that
//! collection or the mapping: every class here is frozen, and every accessor
//! returns either an immutable object or a fresh copy.

use pyo3::exceptions::{PyException, PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyDict, PyInt, PyMapping, PyString, PyTuple};
use unity_rs_core::Error as CoreError;
use unity_rs_core::loader::unityfs_snapshot::{
    UnityFsBudgetCategory, UnityFsEntryDisposition, UnityFsLoadedEntry, UnityFsRuntimeBudget,
    UnityFsRuntimeOptions, UnityFsRuntimeUsage, UnityFsSnapshotError as CoreSnapshotError,
    UnityFsUnsupportedInput,
};
use unity_rs_core::loader::{
    AssetCollection, DEFAULT_MAXIMUM_LOAD_PATH_BYTES, DEFAULT_MAXIMUM_TOTAL_LOAD_PATH_BYTES,
};
use unity_rs_core::studio::Studio;

use super::{PyUnityRs, copy_python_input, copy_python_input_name, parse_unity_version_override};

pyo3::create_exception!(
    unity_rs,
    UnityFsSnapshotError,
    PyException,
    "Base class of every failure of `UnityFsSnapshot.load` that is not a bad argument.\n\n\
     No partial snapshot is ever returned alongside one of these."
);
pyo3::create_exception!(
    unity_rs,
    UnityFsDigestMismatchError,
    UnityFsSnapshotError,
    "The SHA-256 of the owned bytes differs from the expected digest; nothing was parsed."
);
pyo3::create_exception!(
    unity_rs,
    UnityFsBudgetExceededError,
    UnityFsSnapshotError,
    "A budget the loader charges as it works was exhausted; `category` names which one.\n\n\
     The structural limits (`maximum_metadata_bytes`, `maximum_blocks`, `maximum_entries`) and \
     the post-load limits `maximum_post_load_name_assignments`, \
     `maximum_post_load_name_bytes` and `maximum_post_load_index_bytes` are enforced while \
     parsing or indexing and surface as `UnityFsLoadError` with `kind == \"invalid_data\"`."
);
pyo3::create_exception!(
    unity_rs,
    UnityFsUnsupportedInputError,
    UnityFsSnapshotError,
    "The input shape is intentionally refused; `kind` names the reason."
);
pyo3::create_exception!(
    unity_rs,
    UnityFsLoadError,
    UnityFsSnapshotError,
    "The shared loader failed; `kind` keeps the Core error family."
);

/// Values the budget table moves between Rust fields and Python integers.
trait BudgetCounter: Copy + Ord {
    fn widen(self) -> PyResult<u64>;
    fn narrow(value: u64) -> PyResult<Self>;
}

impl BudgetCounter for u64 {
    fn widen(self) -> PyResult<u64> {
        Ok(self)
    }

    fn narrow(value: u64) -> PyResult<Self> {
        Ok(value)
    }
}

impl BudgetCounter for usize {
    fn widen(self) -> PyResult<u64> {
        u64::try_from(self)
            .map_err(|_| PyOverflowError::new_err("budget value does not fit an unsigned 64-bit"))
    }

    fn narrow(value: u64) -> PyResult<Self> {
        Self::try_from(value)
            .map_err(|_| PyValueError::new_err("budget value does not fit this platform"))
    }
}

/// Lists every `UnityFsRuntimeBudget` field once and derives the Python
/// mapping view and the lowering rule from that list, so a field added to Core
/// cannot silently stay out of the evidence-facing budget.
macro_rules! budget_table {
    ($($field:ident),+ $(,)?) => {
        fn budget_entries(budget: &UnityFsRuntimeBudget) -> PyResult<Vec<(&'static str, u64)>> {
            Ok(vec![$((stringify!($field), BudgetCounter::widen(budget.$field)?)),+])
        }

        /// Lowers one named limit; a value above the Core ceiling is refused
        /// rather than clamped, so the budget the caller reads back is the
        /// budget that applied.
        fn lower_budget_limit(
            budget: &mut UnityFsRuntimeBudget,
            ceiling: &UnityFsRuntimeBudget,
            name: &str,
            value: u64,
        ) -> PyResult<()> {
            $(
                if name == stringify!($field) {
                    budget.$field = lowered(name, value, ceiling.$field)?;
                    return Ok(());
                }
            )+
            Err(PyValueError::new_err(format!("unknown budget limit {name:?}")))
        }

        /// Checked at compile time: a new Core field must be listed above.
        const _: fn(UnityFsRuntimeBudget) = |budget| {
            let UnityFsRuntimeBudget { $($field: _),+ } = budget;
        };
    };
}

budget_table!(
    maximum_snapshot_bytes,
    maximum_uncompressed_bundle_bytes,
    maximum_entry_bytes,
    maximum_total_entry_bytes,
    maximum_metadata_bytes,
    maximum_blocks,
    maximum_entries,
    maximum_objects_per_entry,
    maximum_total_objects,
    maximum_total_serialized_metadata_bytes,
    maximum_total_types,
    maximum_total_script_types,
    maximum_total_externals,
    maximum_total_reference_types,
    maximum_total_type_dependencies,
    maximum_total_type_tree_nodes,
    maximum_total_type_tree_string_buffer_bytes,
    maximum_total_materialized_string_bytes,
    maximum_total_resolved_string_bytes,
    maximum_total_parser_allocation_bytes,
    maximum_compressed_block_bytes,
    maximum_decompressed_block_bytes,
    maximum_block_attempts,
    maximum_block_checks,
    maximum_post_load_object_bytes,
    maximum_post_load_container_assignments,
    maximum_post_load_name_assignments,
    maximum_post_load_name_bytes,
    maximum_post_load_index_bytes,
    maximum_post_load_sprite_atlas_entries,
);

fn lowered<T: BudgetCounter>(name: &str, value: u64, ceiling: T) -> PyResult<T> {
    let requested = T::narrow(value)?;
    if requested > ceiling {
        return Err(PyValueError::new_err(format!(
            "budget limit {name} is {value}, above its ceiling {}; a limit can only be lowered",
            ceiling.widen()?
        )));
    }
    Ok(requested)
}

fn budget_dict<'py>(
    py: Python<'py>,
    budget: &UnityFsRuntimeBudget,
) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    for (name, value) in budget_entries(budget)? {
        dict.set_item(name, value)?;
    }
    Ok(dict)
}

/// The defaults with the caller's lower limits applied.
fn resolve_budget(budget: Option<&Bound<'_, PyMapping>>) -> PyResult<UnityFsRuntimeBudget> {
    let ceiling = UnityFsRuntimeBudget::default();
    let mut resolved = ceiling;
    let Some(requested) = budget else {
        return Ok(resolved);
    };
    for item in requested.items()?.try_iter()? {
        let item = item?;
        let (name, value): (Bound<'_, PyAny>, Bound<'_, PyAny>) = item
            .extract()
            .map_err(|_| PyTypeError::new_err("budget must map limit names to integers"))?;
        if !name.is_instance_of::<PyString>() {
            return Err(PyTypeError::new_err("budget keys must be strings"));
        }
        let name: String = name.extract()?;
        if value.is_instance_of::<PyBool>() {
            return Err(PyTypeError::new_err(format!(
                "budget limit {name} must be an integer, not a bool"
            )));
        }
        if !value.is_instance_of::<PyInt>() {
            return Err(PyTypeError::new_err(format!(
                "budget limit {name} must be an integer"
            )));
        }
        let value: u64 = value.extract().map_err(|_| {
            PyValueError::new_err(format!(
                "budget limit {name} must be a non-negative integer that fits 64 bits"
            ))
        })?;
        lower_budget_limit(&mut resolved, &ceiling, &name, value)?;
    }
    Ok(resolved)
}

fn usage_dict(py: Python<'_>, usage: UnityFsRuntimeUsage) -> PyResult<Bound<'_, PyDict>> {
    // Destructured so that a field added to Core is a compile error here.
    let UnityFsRuntimeUsage {
        entry_bytes,
        objects,
        post_load_object_bytes,
        block_compressed_bytes,
        block_decompressed_bytes,
        block_attempts,
        block_checks,
        serialized_metadata_bytes,
        serialized_parser_allocation_bytes,
        omitted_sprite_atlases,
    } = usage;
    let dict = PyDict::new(py);
    dict.set_item("entry_bytes", entry_bytes)?;
    dict.set_item("objects", objects.widen()?)?;
    dict.set_item("post_load_object_bytes", post_load_object_bytes)?;
    dict.set_item("block_compressed_bytes", block_compressed_bytes)?;
    dict.set_item("block_decompressed_bytes", block_decompressed_bytes)?;
    dict.set_item("block_attempts", block_attempts.widen()?)?;
    dict.set_item("block_checks", block_checks.widen()?)?;
    dict.set_item("serialized_metadata_bytes", serialized_metadata_bytes)?;
    dict.set_item(
        "serialized_parser_allocation_bytes",
        serialized_parser_allocation_bytes,
    )?;
    dict.set_item("omitted_sprite_atlases", omitted_sprite_atlases.widen()?)?;
    Ok(dict)
}

const fn category_name(category: UnityFsBudgetCategory) -> &'static str {
    match category {
        UnityFsBudgetCategory::SnapshotBytes => "snapshot_bytes",
        UnityFsBudgetCategory::UncompressedBundleBytes => "uncompressed_bundle_bytes",
        UnityFsBudgetCategory::EntryBytes => "entry_bytes",
        UnityFsBudgetCategory::TotalEntryBytes => "total_entry_bytes",
        UnityFsBudgetCategory::Objects => "objects",
        UnityFsBudgetCategory::BlockWork => "block_work",
        UnityFsBudgetCategory::SerializedParserWork => "serialized_parser_work",
        UnityFsBudgetCategory::PostLoadObjectBytes => "post_load_object_bytes",
    }
}

/// The stable reason name and, for a nested entry, its root entry ordinal.
const fn unsupported_kind(reason: &UnityFsUnsupportedInput) -> (&'static str, Option<usize>) {
    match reason {
        UnityFsUnsupportedInput::RootNotUnityFsV8 { .. } => ("root_not_unityfs_v8", None),
        UnityFsUnsupportedInput::RootNotBundle { .. } => ("root_not_bundle", None),
        UnityFsUnsupportedInput::WrappedOrEmbeddedRoot { .. } => ("wrapped_or_embedded_root", None),
        UnityFsUnsupportedInput::NestedContainer { entry_ordinal, .. } => {
            ("nested_container", *entry_ordinal)
        }
    }
}

/// The Core error family, so a malformed bundle stays distinguishable from a
/// missing capability and from an I/O failure.
const fn load_kind(error: &CoreError) -> &'static str {
    match error {
        CoreError::Io(_) => "io",
        CoreError::InvalidData(_) => "invalid_data",
        CoreError::Unsupported(_) => "unsupported",
    }
}

/// Builds the typed Python exception for one Core failure. Attribute failures
/// (which cannot happen for these plain values) surface as their own error
/// instead of being dropped.
fn snapshot_error(py: Python<'_>, error: CoreSnapshotError) -> PyErr {
    build_snapshot_error(py, error).unwrap_or_else(|failure| failure)
}

fn build_snapshot_error(py: Python<'_>, error: CoreSnapshotError) -> PyResult<PyErr> {
    let message = error.to_string();
    match error {
        CoreSnapshotError::DigestMismatch { expected, actual } => {
            let error = PyErr::new::<UnityFsDigestMismatchError, _>(message);
            let value = error.value(py);
            value.setattr("expected_sha256", PyBytes::new(py, &expected))?;
            value.setattr("actual_sha256", PyBytes::new(py, &actual))?;
            Ok(error)
        }
        CoreSnapshotError::UnsupportedInput(reason) => {
            let (kind, entry_ordinal) = unsupported_kind(&reason);
            let error = PyErr::new::<UnityFsUnsupportedInputError, _>(message);
            let value = error.value(py);
            value.setattr("kind", kind)?;
            value.setattr("entry_ordinal", entry_ordinal)?;
            Ok(error)
        }
        CoreSnapshotError::BudgetExceeded { category, .. } => {
            let error = PyErr::new::<UnityFsBudgetExceededError, _>(message);
            error
                .value(py)
                .setattr("category", category_name(category))?;
            Ok(error)
        }
        CoreSnapshotError::Load(error) => {
            let kind = load_kind(&error);
            let error = PyErr::new::<UnityFsLoadError, _>(message);
            error.value(py).setattr("kind", kind)?;
            Ok(error)
        }
    }
}

/// Where the real loader appended one root `UnityFS` entry.
///
/// A position, not an identity: it carries no path or name, and an entry
/// ordinal is not a `file_index`.
#[pyclass(name = "UnityFsLoadedEntry", frozen, get_all)]
struct PyUnityFsLoadedEntry {
    entry_ordinal: usize,
    entry_size: u64,
    kind: &'static str,
    file_index: Option<usize>,
    resource_index: Option<usize>,
}

#[pymethods]
impl PyUnityFsLoadedEntry {
    fn __repr__(&self) -> String {
        let optional =
            |value: Option<usize>| value.map_or_else(|| "None".to_owned(), |v| v.to_string());
        format!(
            "UnityFsLoadedEntry(entry_ordinal={}, entry_size={}, kind='{}', file_index={}, resource_index={})",
            self.entry_ordinal,
            self.entry_size,
            self.kind,
            optional(self.file_index),
            optional(self.resource_index),
        )
    }
}

impl PyUnityFsLoadedEntry {
    const fn new(entry: &UnityFsLoadedEntry) -> Self {
        let (kind, file_index, resource_index) = match entry.disposition {
            UnityFsEntryDisposition::SerializedFile { file_index } => {
                ("serialized_file", Some(file_index), None)
            }
            UnityFsEntryDisposition::Resource { resource_index } => {
                ("resource", None, Some(resource_index))
            }
        };
        Self {
            entry_ordinal: entry.entry_ordinal,
            entry_size: entry.entry_size,
            kind,
            file_index,
            resource_index,
        }
    }
}

/// Everything a finished load hands to Python, built without the GIL.
struct SnapshotParts {
    studio: Studio,
    entries: Vec<UnityFsLoadedEntry>,
    file_by_entry: Vec<Option<usize>>,
    ordinal_by_file: Vec<Option<usize>>,
    sha256: [u8; 32],
    size: u64,
    usage: UnityFsRuntimeUsage,
}

/// The whole load, with no Python token in scope: it neither needs nor can
/// take the GIL, and the caller runs it detached.
fn load_snapshot_parts(
    label: String,
    owned: Vec<u8>,
    expected: [u8; 32],
    options: UnityFsRuntimeOptions,
) -> Result<SnapshotParts, CoreSnapshotError> {
    let load = AssetCollection::load_unityfs_v8_snapshot(label, owned, expected, options)?;
    let studio = Studio::from_collection(load.collection().clone());
    let entries = load.entries().to_vec();
    let file_by_entry = (0..entries.len())
        .map(|ordinal| load.file_index_for_entry(ordinal))
        .collect();
    let ordinal_by_file = (0..studio.file_count())
        .map(|file_index| load.entry_ordinal_for_file(file_index))
        .collect();
    Ok(SnapshotParts {
        studio,
        entries,
        file_by_entry,
        ordinal_by_file,
        sha256: *load.snapshot_sha256(),
        size: load.snapshot_bytes(),
        usage: load.usage(),
    })
}

/// One immutable, digest-verified, bounded `UnityFS` v8 load.
///
/// `studio` is the collection exactly as the loader produced it, and
/// `entries` says, per root entry, where the loader appended it. The pairing
/// is only meaningful for this exact collection, which no Python-reachable
/// method can change. The mapping says nothing beyond position: it does not
/// resolve resources to the serialized files that reference them and asserts
/// no completeness of the bundle, any object or any `AnimationClip` set.
#[pyclass(name = "UnityFsSnapshot", frozen)]
struct PyUnityFsSnapshot {
    studio: Py<PyUnityRs>,
    entries: Py<PyTuple>,
    file_by_entry: Vec<Option<usize>>,
    ordinal_by_file: Vec<Option<usize>>,
    sha256: [u8; 32],
    size: u64,
    usage: UnityFsRuntimeUsage,
    budget: UnityFsRuntimeBudget,
}

#[pymethods]
impl PyUnityFsSnapshot {
    /// Loads `data` under a fail-closed budget after checking its SHA-256.
    ///
    /// The bytes are copied into owned storage, hashed, compared with
    /// `expected_sha256`, and only then parsed, so the verified bytes are the
    /// parsed bytes. A `budget` entry can only lower the default of its field;
    /// a larger value raises `ValueError` instead of being clamped. Any failure
    /// discards the whole partial load.
    #[staticmethod]
    #[pyo3(signature = (
        data,
        expected_sha256,
        *,
        label,
        unity_version=None,
        budget=None,
        strict_unity_versions=false
    ))]
    fn load(
        py: Python<'_>,
        data: &Bound<'_, PyBytes>,
        expected_sha256: &Bound<'_, PyBytes>,
        label: &str,
        unity_version: Option<String>,
        budget: Option<&Bound<'_, PyMapping>>,
        strict_unity_versions: bool,
    ) -> PyResult<Self> {
        let expected: [u8; 32] = expected_sha256.as_bytes().try_into().map_err(|_| {
            PyValueError::new_err(format!(
                "expected_sha256 must be 32 bytes, not {}",
                expected_sha256.as_bytes().len()
            ))
        })?;
        let budget = resolve_budget(budget)?;
        let label = copy_python_input_name(
            label,
            DEFAULT_MAXIMUM_LOAD_PATH_BYTES,
            DEFAULT_MAXIMUM_TOTAL_LOAD_PATH_BYTES,
            "snapshot label",
        )?;
        let unity_version_override = parse_unity_version_override(unity_version)?;
        // Refused before the copy, with the error the loader itself gives an
        // oversized snapshot, so no allocation is sized by an over-budget input.
        let length = u64::try_from(data.as_bytes().len())
            .map_err(|_| PyOverflowError::new_err("snapshot length does not fit 64 bits"))?;
        if length > budget.maximum_snapshot_bytes {
            return Err(snapshot_error(
                py,
                CoreSnapshotError::BudgetExceeded {
                    category: UnityFsBudgetCategory::SnapshotBytes,
                    detail: format!(
                        "owned snapshot has {length} bytes; ceiling is {}",
                        budget.maximum_snapshot_bytes
                    ),
                },
            ));
        }
        let owned = copy_python_input(data.as_bytes(), budget.maximum_snapshot_bytes)?;
        let options = UnityFsRuntimeOptions {
            budget,
            unity_version_override,
            strict_unity_versions,
        };
        let parts = py.detach(move || load_snapshot_parts(label, owned, expected, options));
        let parts = parts.map_err(|error| snapshot_error(py, error))?;
        let rows = parts
            .entries
            .iter()
            .map(|entry| Py::new(py, PyUnityFsLoadedEntry::new(entry)))
            .collect::<PyResult<Vec<_>>>()?;
        Ok(Self {
            studio: Py::new(
                py,
                PyUnityRs {
                    studio: parts.studio,
                },
            )?,
            entries: PyTuple::new(py, rows)?.unbind(),
            file_by_entry: parts.file_by_entry,
            ordinal_by_file: parts.ordinal_by_file,
            sha256: parts.sha256,
            size: parts.size,
            usage: parts.usage,
            budget,
        })
    }

    /// The default budget, which is also the ceiling of every limit.
    #[staticmethod]
    fn default_budget(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
        budget_dict(py, &UnityFsRuntimeBudget::default())
    }

    /// The loaded collection, exactly as the loader produced it.
    #[getter]
    fn studio(&self, py: Python<'_>) -> Py<PyUnityRs> {
        self.studio.clone_ref(py)
    }

    /// SHA-256 of the exact owned bytes that were parsed; equals the expected
    /// digest, since the load fails otherwise.
    #[getter]
    fn sha256<'py>(&self, py: Python<'py>) -> Bound<'py, PyBytes> {
        PyBytes::new(py, &self.sha256)
    }

    /// Size of the owned snapshot in bytes.
    #[getter]
    const fn size(&self) -> u64 {
        self.size
    }

    /// One row per root `UnityFS` entry, in entry-table order.
    #[getter]
    fn entries(&self, py: Python<'_>) -> Py<PyTuple> {
        self.entries.clone_ref(py)
    }

    /// The serialized-file index the loader gave root entry `entry_ordinal`,
    /// or `None` for an out-of-range ordinal or an entry loaded as a resource.
    /// A negative or oversized integer raises `OverflowError`.
    fn file_index_for_entry(&self, entry_ordinal: usize) -> Option<usize> {
        self.file_by_entry.get(entry_ordinal).copied().flatten()
    }

    /// The root entry ordinal that produced serialized file `file_index`, or
    /// `None` when there is no such file. A negative or oversized integer
    /// raises `OverflowError`.
    fn entry_ordinal_for_file(&self, file_index: usize) -> Option<usize> {
        self.ordinal_by_file.get(file_index).copied().flatten()
    }

    /// Budget consumed by this load, as a fresh dictionary per access.
    #[getter]
    fn usage<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        usage_dict(py, self.usage)
    }

    /// The limits that applied, as a fresh dictionary per access. Every value
    /// is at most its default, so this is exactly what the loader enforced.
    #[getter]
    fn budget<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        budget_dict(py, &self.budget)
    }
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add_class::<PyUnityFsSnapshot>()?;
    module.add_class::<PyUnityFsLoadedEntry>()?;
    module.add(
        "UnityFsSnapshotError",
        py.get_type::<UnityFsSnapshotError>(),
    )?;
    module.add(
        "UnityFsDigestMismatchError",
        py.get_type::<UnityFsDigestMismatchError>(),
    )?;
    module.add(
        "UnityFsBudgetExceededError",
        py.get_type::<UnityFsBudgetExceededError>(),
    )?;
    module.add(
        "UnityFsUnsupportedInputError",
        py.get_type::<UnityFsUnsupportedInputError>(),
    )?;
    module.add("UnityFsLoadError", py.get_type::<UnityFsLoadError>())?;
    Ok(())
}
