use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::image_export::{
    DEFAULT_JPEG_QUALITY, ImageEncodeOptions, ImageFormat, ImageRowOrder, PngCompression,
    PngFilter, write_rgba_image_with_options,
};
use crate::json::write_type_value_json;
use crate::loader::AssetCollection;
use crate::mesh::{MESH_CLASS_ID, Mesh, MeshReadLimits, read_mesh_with_collection, write_mesh_obj};
use crate::mono_schema::{
    MonoBehaviourSchemaProvider, MonoBehaviourSchemaSource, read_mono_behaviour_json_with_provider,
};
use crate::monobehaviour::{
    MONO_BEHAVIOUR_CLASS_ID, MonoBehaviourReadLimits, read_mono_behaviour, read_mono_behaviour_json,
};
use crate::serialized::SerializedFile;
use crate::shader::{SHADER_CLASS_ID, ShaderReadLimits, ShaderTextAsset, read_shader};
use crate::simple_assets::{
    AUDIO_CLIP_CLASS_ID, AudioClipAsset, DirectWavKind, FONT_CLASS_ID, MOVIE_TEXTURE_CLASS_ID,
    SimpleAssetReadLimits, SimpleBinaryAsset, VIDEO_CLIP_CLASS_ID,
    read_audio_clip_asset_by_file_index, read_font, read_movie_texture, read_video_clip,
    write_direct_wav,
};
use crate::source::Region;
use crate::sprite::{
    SPRITE_CLASS_ID, SpriteReadLimits, decode_sprite_rgba8_by_file_index, read_sprite,
};
use crate::texture::{RgbaImage, TEXTURE_2D_CLASS_ID, TextureReadLimits, read_texture2d};
use crate::texture_array::{
    TEXTURE_2D_ARRAY_CLASS_ID, Texture2DArray, TextureArrayReadLimits, read_texture2d_array,
    write_texture2d_array_rgba_bundle,
};
use crate::type_tree::TypeValue;
use crate::type_tree_dump::write_type_tree_dump;
use crate::{Error, Result};

const TEXT_ASSET_CLASS_ID: i32 = 49;
const MAX_PORTABLE_EXPORT_COMPONENT_BYTES: usize = 240;
const MAXIMUM_TEMPORARY_FILE_ATTEMPTS: u64 = 1024;
static TEMPORARY_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportMode {
    Auto,
    Raw,
    TypeTreeJson,
    DumpText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilenameFormat {
    AssetName,
    AssetNamePathId,
    PathId,
}

/// Audio behavior for automatic `AudioClip` export.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum AudioExportFormat {
    /// Emit verified direct WAV data and otherwise preserve the source container.
    #[default]
    Auto,
    /// Always preserve the original payload and suggested container extension.
    Raw,
    /// Require a decoder-free WAV path; unsupported FSB/codecs fail explicitly.
    Wav,
}

// Each flag is an independent switch a caller sets by name; none of them
// combine into states.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportOptions {
    pub mode: ExportMode,
    pub filename_format: FilenameFormat,
    pub image_format: ImageFormat,
    pub jpeg_quality: u8,
    /// PNG zlib effort for image payloads; `Fast` selects the fdeflate
    /// throughput path exactly as the per-object encode API does.
    pub png_compression: PngCompression,
    /// PNG scanline filter strategy; the `Auto` default filters adaptively
    /// at every compressing effort and leaves only the stored level 0
    /// unfiltered.
    pub png_filter: PngFilter,
    pub audio_format: AudioExportFormat,
    pub overwrite_existing: bool,
    pub restore_text_asset_extension: bool,
    pub pretty_json: bool,
    pub maximum_objects: usize,
    pub maximum_total_output_bytes: u64,
    /// Cumulative encoded bytes retained by the returned report and the
    /// collision indexes used while constructing it.
    pub maximum_metadata_bytes: u64,
    pub maximum_raw_object_bytes: u64,
    pub maximum_type_tree_json_bytes: u64,
    pub maximum_type_tree_dump_bytes: u64,
    pub maximum_text_asset_bytes: usize,
    pub maximum_simple_asset_bytes: u64,
    pub maximum_audio_output_bytes: u64,
    pub maximum_texture_output_bytes: u64,
    pub maximum_texture_array_output_bytes: u64,
    pub maximum_texture_array_bundle_bytes: u64,
    pub maximum_sprite_output_bytes: u64,
    pub maximum_shader_output_bytes: u64,
    /// Per-array element budget of each exported `Shader`, as
    /// [`ShaderReadLimits::maximum_array_elements`].
    pub maximum_shader_array_elements: usize,
    /// Cumulative array element budget of each exported `Shader`, including
    /// its decompressed sub-programs, as
    /// [`ShaderReadLimits::maximum_total_array_elements`].
    pub maximum_shader_total_array_elements: usize,
    pub maximum_monobehaviour_json_bytes: usize,
    pub maximum_mesh_object_bytes: u64,
    pub maximum_mesh_output_bytes: u64,
    /// Whether each exported file's contents are flushed to stable storage
    /// (`File::sync_all`) before it is published.
    ///
    /// Off by default. Publication is atomic either way: a file appears under
    /// its final name only once it is complete, and never over an existing
    /// one unless `overwrite_existing` asks for that. The flush narrows what
    /// a power loss can take, at one device flush per file; it does not sync
    /// the directory, so it is not a promise that the name survives one.
    /// Exporting 67,042 small objects took 40 s with it and 6 s without on
    /// Linux, and on macOS the flush was four fifths of the time an export
    /// spent.
    pub sync_files: bool,
    /// How many worker threads decode and encode objects.
    ///
    /// `1`, the default, does everything on the calling thread. `0` uses the
    /// parallelism the machine reports. Any other value asks for that many
    /// workers. File names, collision suffixes, budgets, the report and every
    /// output byte are the same at any setting, because objects are still
    /// named, charged and published one at a time in object order; only the
    /// work that needs no shared state moves to the workers. Each worker
    /// holds one object's decoded and encoded payload while it works, and up
    /// to 256 MiB of finished payloads wait for their turn, so peak memory
    /// grows with this.
    pub jobs: usize,
}

impl Default for ExportOptions {
    fn default() -> Self {
        let shader_defaults = ShaderReadLimits::default();
        Self {
            mode: ExportMode::Auto,
            filename_format: FilenameFormat::AssetName,
            image_format: ImageFormat::Png,
            jpeg_quality: DEFAULT_JPEG_QUALITY,
            png_compression: PngCompression::Default,
            png_filter: PngFilter::Auto,
            audio_format: AudioExportFormat::Auto,
            overwrite_existing: false,
            restore_text_asset_extension: true,
            pretty_json: true,
            maximum_objects: 1_000_000,
            maximum_total_output_bytes: 16 * 1024 * 1024 * 1024,
            maximum_metadata_bytes: 256 * 1024 * 1024,
            maximum_raw_object_bytes: 512 * 1024 * 1024,
            maximum_type_tree_json_bytes: 256 * 1024 * 1024,
            maximum_type_tree_dump_bytes: 256 * 1024 * 1024,
            maximum_text_asset_bytes: 512 * 1024 * 1024,
            maximum_simple_asset_bytes: 512 * 1024 * 1024,
            maximum_audio_output_bytes: 512 * 1024 * 1024,
            maximum_texture_output_bytes: 512 * 1024 * 1024,
            maximum_texture_array_output_bytes: 1024 * 1024 * 1024,
            maximum_texture_array_bundle_bytes: 1024 * 1024 * 1024,
            maximum_sprite_output_bytes: 512 * 1024 * 1024,
            maximum_shader_output_bytes: 512 * 1024 * 1024,
            maximum_shader_array_elements: shader_defaults.maximum_array_elements,
            maximum_shader_total_array_elements: shader_defaults.maximum_total_array_elements,
            maximum_monobehaviour_json_bytes: 256 * 1024 * 1024,
            maximum_mesh_object_bytes: 512 * 1024 * 1024,
            maximum_mesh_output_bytes: 512 * 1024 * 1024,
            sync_files: false,
            jobs: 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRecord {
    pub source: String,
    pub path_id: i64,
    pub class_id: i32,
    pub output_path: PathBuf,
    pub payload_kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportFailure {
    pub source: String,
    pub path_id: i64,
    pub class_id: i32,
    pub error: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ExportReport {
    pub exported: Vec<ExportRecord>,
    pub failures: Vec<ExportFailure>,
    /// Objects this implementation declines by design, kept apart from the
    /// ones that went wrong.
    ///
    /// A real game makes the distinction matter rather than academic: a Unity
    /// 2022 build carries hundreds of shaders whose serialized layout no
    /// implementation here reads, so folding them in with genuine failures
    /// means every export of a modern game reports failure and exits non-zero,
    /// and a caller cannot tell that from an export that actually broke.
    pub unsupported: Vec<ExportFailure>,
}

struct ObjectExportContext<'a> {
    collection: &'a AssetCollection,
    file: &'a SerializedFile,
    file_index: usize,
    schemas: Option<&'a dyn MonoBehaviourSchemaProvider>,
    source: &'a str,
    output_directory: &'a Path,
    options: ExportOptions,
}

#[derive(Debug)]
struct ExportMetadataBudget {
    used: u64,
    maximum: u64,
    exhausted: bool,
}

impl ExportMetadataBudget {
    const fn new(maximum: u64) -> Self {
        Self {
            used: 0,
            maximum,
            exhausted: false,
        }
    }

    fn preview(&mut self, additional: usize) -> Result<u64> {
        let additional = u64::try_from(additional).map_err(|_| {
            self.exhausted = true;
            export_metadata_budget_error(self.maximum)
        })?;
        let next = self.used.checked_add(additional).ok_or_else(|| {
            self.exhausted = true;
            export_metadata_budget_error(self.maximum)
        })?;
        if next > self.maximum {
            self.exhausted = true;
            return Err(export_metadata_budget_error(self.maximum));
        }
        Ok(next)
    }

    const fn commit(&mut self, next: u64) {
        self.used = next;
    }
}

fn export_metadata_budget_error(maximum: u64) -> Error {
    Error::invalid_data(format!(
        "export metadata exceeds the {maximum} byte cumulative limit"
    ))
}

pub fn export_collection(
    collection: &AssetCollection,
    output_root: &Path,
    options: ExportOptions,
) -> Result<ExportReport> {
    export_collection_with_plan(collection, output_root, options, ExportPlan::default())
}

/// What to export and what extra knowledge to export it with.
///
/// Separate from [`ExportOptions`] because these borrow, and options are
/// copied through the whole selection chain.
#[derive(Clone, Copy, Default)]
pub struct ExportPlan<'a> {
    /// Schemas for `MonoBehaviour` objects whose own type tree was stripped
    /// from the build.
    ///
    /// Without them a stripped behaviour is declined, and in a modern game
    /// that is most of the file: exporting one Unity 2022.3 title reports
    /// 172,192 objects unsupported for this reason alone. The provider
    /// supplies the layout as data; nothing here opens or executes the managed
    /// assembly it came from.
    pub mono_schemas: Option<&'a dyn MonoBehaviourSchemaProvider>,
    /// The class IDs to export. `None` exports every class.
    ///
    /// Worth having because the cost of an export is dominated by whatever is
    /// largest: dumping one game's `Live2D` bundles as type-tree JSON writes
    /// gigabytes of mesh, and a caller after its script data pays all of it.
    pub classes: Option<&'a [i32]>,
}

impl ExportPlan<'_> {
    fn selects(&self, class_id: i32) -> bool {
        self.classes
            .is_none_or(|classes| classes.contains(&class_id))
    }
}

impl std::fmt::Debug for ExportPlan<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExportPlan")
            // A provider is caller code with no useful rendering, so it is
            // reported as present or absent rather than described.
            .field("mono_schemas", &self.mono_schemas.is_some())
            .field("classes", &self.classes)
            .finish()
    }
}

/// The same export, narrowed and informed by a plan.
pub fn export_collection_with_plan(
    collection: &AssetCollection,
    output_root: &Path,
    options: ExportOptions,
    plan: ExportPlan<'_>,
) -> Result<ExportReport> {
    export_with_worker_limits(
        collection,
        output_root,
        options,
        plan,
        WorkerLimits::default(),
    )
}

/// How much a worker and the queue behind it may hold. Fixed outside tests,
/// which shrink both to reach the paths a real export needs hundreds of
/// megabytes to reach.
#[derive(Clone, Copy)]
struct WorkerLimits {
    /// The most encoded bytes a worker holds for one object. A larger
    /// payload is encoded straight into its file when its turn comes, as it
    /// would be without workers.
    encode_buffer_bytes: usize,
    /// The most payload bytes that may wait for their turn. Workers stop
    /// starting objects once it is passed, and a payload that would pass it
    /// is dropped and produced again by the publishing thread. The object
    /// the publishing thread is waiting for is exempt, so a single payload
    /// larger than this still exports.
    pending_bytes: usize,
}

impl Default for WorkerLimits {
    fn default() -> Self {
        Self {
            encode_buffer_bytes: 64 * 1024 * 1024,
            pending_bytes: 256 * 1024 * 1024,
        }
    }
}

fn export_with_worker_limits(
    collection: &AssetCollection,
    output_root: &Path,
    options: ExportOptions,
    plan: ExportPlan<'_>,
    limits: WorkerLimits,
) -> Result<ExportReport> {
    let object_count = collection
        .serialized_files
        .iter()
        .try_fold(0_usize, |total, loaded| {
            total
                .checked_add(loaded.file.objects.len())
                .ok_or_else(|| Error::invalid_data("export object count overflowed"))
        })?;
    if object_count > options.maximum_objects {
        return Err(Error::invalid_data(format!(
            "export has {object_count} objects, exceeding limit {}",
            options.maximum_objects
        )));
    }
    let output_root = prepare_output_root(output_root)?;
    let jobs = match options.jobs {
        0 => std::thread::available_parallelism().map_or(1, std::num::NonZero::get),
        jobs => jobs,
    }
    .min(object_count)
    .min(MAXIMUM_EXPORT_JOBS);
    if jobs <= 1 {
        return export_objects(collection, &output_root, options, plan, None);
    }

    let pipeline = ExportPipeline::new(collection, options, plan, jobs, limits);
    std::thread::scope(|scope| {
        let mut workers = Vec::new();
        // No room for the handles, or a thread the system will not give, is
        // a slower export, not a failed one.
        let wanted = if workers.try_reserve_exact(jobs).is_ok() {
            jobs
        } else {
            0
        };
        for _ in 0..wanted {
            if let Ok(worker) = std::thread::Builder::new()
                .name("unity-rs-export".to_owned())
                .spawn_scoped(scope, || pipeline.work())
            {
                workers.push(worker);
            }
        }
        let result = {
            // Dropped on every way out of this block, an unwinding one
            // included, so a worker waiting for room is never waited for.
            let _stop = StopWorkers(&pipeline);
            export_objects(
                collection,
                &output_root,
                options,
                plan,
                (!workers.is_empty()).then_some(&pipeline),
            )
        };
        for worker in workers {
            // A worker runs the same decoders and the same caller-supplied
            // schema provider the serial path runs on this thread, so what
            // unwound there unwinds here, as it would have without workers.
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
        result
    })
}

/// Stops a pipeline's workers when dropped.
struct StopWorkers<'pipeline, 'a>(&'pipeline ExportPipeline<'a>);

impl Drop for StopWorkers<'_, '_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Names, charges and publishes every selected object in object order.
///
/// With a `pipeline` the payload of each object arrives already selected, and
/// where possible already encoded, by a worker; without one it is produced
/// here. Everything that depends on what came before stays on this thread.
fn export_objects(
    collection: &AssetCollection,
    output_root: &Path,
    options: ExportOptions,
    plan: ExportPlan<'_>,
    pipeline: Option<&ExportPipeline<'_>>,
) -> Result<ExportReport> {
    let schemas = plan.mono_schemas;
    let mut report = ExportReport::default();
    let mut total_output_bytes = 0_u64;
    let mut metadata_budget = ExportMetadataBudget::new(options.maximum_metadata_bytes);

    for (file_index, loaded) in collection.serialized_files.iter().enumerate() {
        let group_prefix = format!("{file_index:04}_");
        let source_name_limit = MAX_PORTABLE_EXPORT_COMPONENT_BYTES
            .checked_sub(group_prefix.len())
            .ok_or_else(|| Error::invalid_data("export group prefix is too long"))?;
        let source_name = sanitize_file_name(portable_file_name(&loaded.path), source_name_limit)?;
        let group_name = joined_component(
            &[&group_prefix, &source_name],
            MAX_PORTABLE_EXPORT_COMPONENT_BYTES,
            "export group name",
        )?;
        let group_path =
            join_export_path_fallibly(output_root, Path::new(&group_name), "export group path")?;
        ensure_secure_export_directory(&group_path)?;
        let mut claimed_paths = HashSet::new();

        for (object_index, object) in loaded.file.objects.iter().enumerate() {
            if !plan.selects(object.class_id) {
                continue;
            }
            let remaining_output_bytes = options
                .maximum_total_output_bytes
                .checked_sub(total_output_bytes)
                .ok_or_else(|| Error::invalid_data("export output accounting underflowed"))?;
            let context = ObjectExportContext {
                collection,
                file: &loaded.file,
                file_index,
                schemas,
                source: &loaded.path,
                output_directory: &group_path,
                options,
            };
            report.exported.try_reserve(1).map_err(|error| {
                Error::invalid_data(format!("cannot grow export records: {error}"))
            })?;
            let prepared = match pipeline {
                Some(pipeline) => pipeline.take(file_index, object_index)?,
                None => None,
            };
            let outcome = export_object(
                &context,
                object_index,
                prepared,
                remaining_output_bytes,
                &mut claimed_paths,
                &mut metadata_budget,
            );
            match outcome {
                Ok((record, written)) => {
                    total_output_bytes =
                        total_output_bytes.checked_add(written).ok_or_else(|| {
                            Error::invalid_data("export output byte total overflowed")
                        })?;
                    report.exported.push(record);
                }
                Err(error) => {
                    if metadata_budget.exhausted {
                        return Err(error);
                    }
                    append_export_failure(
                        &mut report,
                        &loaded.path,
                        object.path_id,
                        object.class_id,
                        &error,
                        &mut metadata_budget,
                    )?;
                }
            }
        }
    }

    Ok(report)
}

/// How many objects per worker may be finished ahead of the one being
/// published.
const PARALLEL_WINDOW_PER_WORKER: usize = 2;

/// The most worker threads one export starts, whatever was asked for.
const MAXIMUM_EXPORT_JOBS: usize = 256;

/// One object's payload as a worker hands it over.
struct PreparedObject {
    file_index: usize,
    object_index: usize,
    /// `None` when the worker kept nothing: the payload was too large to
    /// hold while it waits, and the publishing thread produces it again when
    /// the object's turn comes, exactly as it would without workers.
    selection: Option<Result<PreparedSelection>>,
}

impl PreparedObject {
    /// The payload bytes this object keeps in memory while it waits.
    fn held_bytes(&self) -> usize {
        match &self.selection {
            Some(Ok((_, _, _, PreparedPayload::Encoded { bytes, .. }))) => bytes.len(),
            Some(Ok((_, _, _, PreparedPayload::Streamed(payload)))) => match payload.as_ref() {
                ExportPayload::Bytes(bytes) => bytes.len(),
                _ => 0,
            },
            _ => 0,
        }
    }
}

type PreparedSelection = (String, String, &'static str, PreparedPayload);

enum PreparedPayload {
    /// Written straight into the output file when the object is published.
    Streamed(Box<ExportPayload>),
    /// Already encoded. `bytes` is everything the encoder wrote and `result`
    /// is how it ended, so publishing replays exactly what streaming would
    /// have done, a failure part-way through included.
    Encoded { bytes: Vec<u8>, result: Result<()> },
}

/// Selects one object's payload and, where encoding is the expensive part and
/// `encode` gives a buffer size for it, encodes it into memory.
///
/// `None` only with `encode`: the encoded payload outgrew that size, and
/// nothing is kept of it, the decoded form included, since that is larger
/// still.
fn prepare_object(
    collection: &AssetCollection,
    file: &SerializedFile,
    file_index: usize,
    object_index: usize,
    options: ExportOptions,
    schemas: Option<&dyn MonoBehaviourSchemaProvider>,
    encode: Option<usize>,
) -> Option<Result<PreparedSelection>> {
    let Some(object) = file.objects.get(object_index) else {
        return Some(Err(Error::invalid_data(format!(
            "serialized object index {object_index} is out of range"
        ))));
    };
    let (base_name, extension, payload_kind, payload) = match select_export_payload(
        collection,
        file,
        file_index,
        object_index,
        object.class_id,
        options,
        schemas,
    ) {
        Ok(selection) => selection,
        Err(error) => return Some(Err(error)),
    };
    let payload = if let Some(limit) = encode.filter(|_| payload.encodes()) {
        let mut buffer = EncodeBuffer::new(limit);
        let result = write_export_payload(&payload, file, &options, object_index, 0, &mut buffer);
        if buffer.abandoned {
            return None;
        }
        PreparedPayload::Encoded {
            bytes: buffer.bytes,
            result,
        }
    } else {
        PreparedPayload::Streamed(Box::new(payload))
    };
    Some(Ok((base_name, extension, payload_kind, payload)))
}

/// A worker's in-memory output, holding at most `limit` bytes.
struct EncodeBuffer {
    bytes: Vec<u8>,
    limit: usize,
    /// Set when the payload outgrew the buffer or memory for it ran out. The
    /// object is then encoded again, into its file, by the publishing thread.
    abandoned: bool,
}

impl EncodeBuffer {
    const fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::new(),
            limit,
            abandoned: false,
        }
    }
}

impl Write for EncodeBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let fits = self
            .bytes
            .len()
            .checked_add(bytes.len())
            .is_some_and(|end| end <= self.limit);
        if self.abandoned || !fits || self.bytes.try_reserve(bytes.len()).is_err() {
            self.abandoned = true;
            self.bytes = Vec::new();
            return Err(io::Error::other(
                "export payload is too large to encode ahead of its turn",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Hands objects to worker threads in object order and gives their payloads
/// back in the same order.
struct ExportPipeline<'a> {
    collection: &'a AssetCollection,
    options: ExportOptions,
    plan: ExportPlan<'a>,
    limits: WorkerLimits,
    window: usize,
    state: Mutex<PipelineState>,
    /// A payload the publishing thread may be waiting for has arrived.
    arrived: Condvar,
    /// The publishing thread moved on, so a worker may start another object.
    advanced: Condvar,
}

#[derive(Default)]
struct PipelineState {
    /// Where the next object to hand out is looked for.
    next_file: usize,
    next_object: usize,
    /// Objects handed out and objects published, in object order.
    started: usize,
    taken: usize,
    finished: BTreeMap<usize, PreparedObject>,
    /// Bytes held by `finished`.
    pending_bytes: usize,
    stopped: bool,
    /// A worker went away without delivering the object it had started.
    lost: bool,
}

impl<'a> ExportPipeline<'a> {
    fn new(
        collection: &'a AssetCollection,
        options: ExportOptions,
        plan: ExportPlan<'a>,
        jobs: usize,
        limits: WorkerLimits,
    ) -> Self {
        Self {
            collection,
            options,
            plan,
            limits,
            window: jobs.saturating_mul(PARALLEL_WINDOW_PER_WORKER),
            state: Mutex::new(PipelineState::default()),
            arrived: Condvar::new(),
            advanced: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PipelineState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a worker may start another object now.
    ///
    /// The object the publishing thread waits for is always either already
    /// handed out or the next one to be, so holding workers back cannot
    /// leave it unstarted: with nothing handed out beyond `taken`, nothing
    /// is pending either.
    fn has_room(&self, state: &PipelineState) -> bool {
        let ahead = state.started > state.taken;
        let window_full = state.started >= state.taken.saturating_add(self.window);
        let memory_full = ahead && state.pending_bytes > self.limits.pending_bytes;
        !window_full && !memory_full
    }

    /// Claims the next selected object, waiting while the workers are a full
    /// window ahead of the publishing thread. `None` ends the worker.
    fn claim(&self) -> Option<(usize, usize, usize)> {
        let mut state = self.lock();
        loop {
            if state.stopped {
                return None;
            }
            if self.has_room(&state) {
                break;
            }
            state = self
                .advanced
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        while let Some(loaded) = self.collection.serialized_files.get(state.next_file) {
            let Some(object) = loaded.file.objects.get(state.next_object) else {
                state.next_file += 1;
                state.next_object = 0;
                continue;
            };
            let object_index = state.next_object;
            state.next_object += 1;
            if self.plan.selects(object.class_id) {
                let sequence = state.started;
                state.started += 1;
                // The publishing thread wakes one worker per object it
                // takes. Where that made room for more than one, pass it on.
                if self.has_room(&state) {
                    self.advanced.notify_one();
                }
                return Some((sequence, state.next_file, object_index));
            }
        }
        // Nothing is left: let every waiting worker find that out.
        state.stopped = true;
        self.advanced.notify_all();
        None
    }

    /// Runs one worker until the objects run out or the export stops.
    fn work(&self) {
        while let Some((sequence, file_index, object_index)) = self.claim() {
            // Reports the object as lost if preparing it unwinds, so that the
            // publishing thread is not left waiting for it.
            let mut delivery = Delivery {
                pipeline: self,
                delivered: false,
            };
            let file = &self.collection.serialized_files[file_index].file;
            let selection = prepare_object(
                self.collection,
                file,
                file_index,
                object_index,
                self.options,
                self.plan.mono_schemas,
                Some(self.limits.encode_buffer_bytes),
            );
            let mut prepared = PreparedObject {
                file_index,
                object_index,
                selection,
            };
            let mut state = self.lock();
            // Only the publishing thread waits here, and only ever for the
            // object it has reached.
            let awaited = sequence == state.taken;
            // Workers that had already started when the waiting payloads
            // reached their limit still finish. What they made is dropped
            // rather than added to the pile, unless it is the very object
            // the publishing thread is waiting for.
            let held = prepared.held_bytes();
            if !awaited && state.pending_bytes.saturating_add(held) > self.limits.pending_bytes {
                prepared.selection = None;
            }
            state.pending_bytes = state.pending_bytes.saturating_add(prepared.held_bytes());
            state.finished.insert(sequence, prepared);
            delivery.delivered = true;
            drop(state);
            if awaited {
                self.arrived.notify_one();
            }
        }
    }

    /// Waits for the payload of the next object in order, which must be the
    /// one the publishing thread has reached.
    ///
    /// The outer error is the pipeline failing and ends the export. The inner
    /// one is that object's own, recorded like any other. `None` leaves the
    /// object for the caller to produce.
    fn take(
        &self,
        file_index: usize,
        object_index: usize,
    ) -> Result<Option<Result<PreparedSelection>>> {
        let mut state = self.lock();
        let sequence = state.taken;
        let prepared = loop {
            if let Some(prepared) = state.finished.remove(&sequence) {
                break prepared;
            }
            if state.lost {
                return Err(Error::invalid_data(
                    "an export worker stopped before delivering its object",
                ));
            }
            state = self
                .arrived
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        };
        state.taken += 1;
        state.pending_bytes = state.pending_bytes.saturating_sub(prepared.held_bytes());
        drop(state);
        self.advanced.notify_one();
        if prepared.file_index != file_index || prepared.object_index != object_index {
            return Err(Error::invalid_data(
                "export workers and the publishing thread disagree on object order",
            ));
        }
        Ok(prepared.selection)
    }

    /// Tells the workers to finish the object they hold and stop.
    fn stop(&self) {
        self.lock().stopped = true;
        self.advanced.notify_all();
    }
}

struct Delivery<'pipeline, 'a> {
    pipeline: &'pipeline ExportPipeline<'a>,
    delivered: bool,
}

impl Drop for Delivery<'_, '_> {
    fn drop(&mut self) {
        if !self.delivered {
            self.pipeline.lock().lost = true;
            self.pipeline.arrived.notify_all();
        }
    }
}

fn append_export_failure(
    report: &mut ExportReport,
    source: &str,
    path_id: i64,
    class_id: i32,
    error: &Error,
    metadata_budget: &mut ExportMetadataBudget,
) -> Result<()> {
    let bucket = if matches!(error, Error::Unsupported(_)) {
        &mut report.unsupported
    } else {
        &mut report.failures
    };
    bucket.try_reserve(1).map_err(|reserve_error| {
        Error::invalid_data(format!(
            "cannot grow export records while recording {error}: {reserve_error}"
        ))
    })?;
    let (source, error) = bounded_export_failure_metadata(source, error, metadata_budget)?;
    bucket.push(ExportFailure {
        source,
        path_id,
        class_id,
        error,
    });
    Ok(())
}

fn export_object(
    context: &ObjectExportContext<'_>,
    object_index: usize,
    prepared: Option<Result<PreparedSelection>>,
    remaining_output_bytes: u64,
    claimed_paths: &mut HashSet<String>,
    metadata_budget: &mut ExportMetadataBudget,
) -> Result<(ExportRecord, u64)> {
    let object = context.file.objects.get(object_index).ok_or_else(|| {
        Error::invalid_data(format!(
            "serialized object index {object_index} is out of range"
        ))
    })?;
    // A source copy is retained whether this object succeeds or is recorded
    // as a failure. Refuse an impossible budget before decoding its payload.
    metadata_budget.preview(context.source.len())?;

    let (base_name, extension, payload_kind, payload) = match prepared {
        Some(prepared) => prepared,
        None => prepare_object(
            context.collection,
            context.file,
            context.file_index,
            object_index,
            context.options,
            context.schemas,
            None,
        )
        .unwrap_or_else(|| {
            Err(Error::invalid_data(
                "export payload was not produced for streaming",
            ))
        }),
    }?;
    if matches!(&payload, PreparedPayload::Streamed(payload) if matches!(**payload, ExportPayload::Raw))
        && object.byte_size > context.options.maximum_raw_object_bytes
    {
        return Err(Error::invalid_data(format!(
            "raw object is {} bytes, exceeding limit {}",
            object.byte_size, context.options.maximum_raw_object_bytes
        )));
    }

    let collision_suffix = format!(" @{}", object.path_id);
    let format_suffix_bytes = if context.options.filename_format == FilenameFormat::AssetNamePathId
    {
        collision_suffix.len()
    } else {
        0
    };
    let reserved_bytes = extension
        .len()
        .checked_add(collision_suffix.len())
        .and_then(|length| length.checked_add(format_suffix_bytes))
        .ok_or_else(|| Error::invalid_data("export file name length overflowed"))?;
    let base_name_limit = MAX_PORTABLE_EXPORT_COMPONENT_BYTES
        .checked_sub(reserved_bytes)
        .ok_or_else(|| {
            Error::invalid_data(format!(
                "export extension and collision suffix need {reserved_bytes} bytes, exceeding the {MAX_PORTABLE_EXPORT_COMPONENT_BYTES} byte portable component limit"
            ))
        })?;
    let formatted_name = if context.options.filename_format == FilenameFormat::PathId {
        format_file_name("", object.path_id, context.options.filename_format)?
    } else {
        let sanitized_name = sanitize_file_name(&base_name, base_name_limit)?;
        format_file_name(
            &sanitized_name,
            object.path_id,
            context.options.filename_format,
        )?
    };
    let output_path = unique_output_path(
        context.output_directory,
        &formatted_name,
        &extension,
        object.path_id,
        claimed_paths,
        metadata_budget,
    )?;
    let record_metadata_bytes = context
        .source
        .len()
        .checked_add(output_path.as_os_str().as_encoded_bytes().len())
        .ok_or_else(|| Error::invalid_data("export record metadata length overflowed"))?;
    let next_metadata_bytes = metadata_budget.preview(record_metadata_bytes)?;
    let record = ExportRecord {
        source: copy_export_string(context.source, "export record source")?,
        path_id: object.path_id,
        class_id: object.class_id,
        output_path,
        payload_kind,
    };
    let written = publish_export_payload(
        &record,
        payload,
        context,
        object_index,
        object.byte_size,
        remaining_output_bytes,
    )?;
    metadata_budget.commit(next_metadata_bytes);

    Ok((record, written))
}

fn publish_export_payload(
    record: &ExportRecord,
    payload: PreparedPayload,
    context: &ObjectExportContext<'_>,
    object_index: usize,
    object_size: u64,
    remaining_output_bytes: u64,
) -> Result<u64> {
    ensure_secure_export_directory(context.output_directory)?;
    let mut output = AtomicExportFile::create(&record.output_path)?;
    let written;
    {
        let mut writer =
            OutputLimitWriter::new(BufWriter::new(output.file_mut()), remaining_output_bytes);
        let write_result = (|| -> Result<()> {
            match payload {
                PreparedPayload::Streamed(payload) => write_export_payload(
                    &payload,
                    context.file,
                    &context.options,
                    object_index,
                    object_size,
                    &mut writer,
                )?,
                PreparedPayload::Encoded { bytes, result } => {
                    writer.write_all(&bytes)?;
                    result?;
                }
            }
            writer.flush()?;
            Ok(())
        })();
        if writer.limit_exceeded {
            return Err(Error::invalid_data(format!(
                "export exceeds the remaining collection output budget of {remaining_output_bytes} bytes"
            )));
        }
        write_result?;
        written = writer.written;
    }
    output.persist(
        &record.output_path,
        context.options.overwrite_existing,
        context.options.sync_files,
    )?;
    Ok(written)
}

fn write_export_payload(
    payload: &ExportPayload,
    file: &SerializedFile,
    options: &ExportOptions,
    object_index: usize,
    object_size: u64,
    writer: &mut impl Write,
) -> Result<()> {
    match payload {
        ExportPayload::Raw => {
            file.object_region(object_index)?
                .copy_range(0, object_size, writer)?;
        }
        ExportPayload::Bytes(bytes) => writer.write_all(bytes)?,
        ExportPayload::Region(region) => {
            region.copy_range(0, region.len(), writer)?;
        }
        ExportPayload::DirectWav {
            payload,
            kind,
            maximum_output_bytes,
        } => {
            write_direct_wav(payload, *kind, *maximum_output_bytes, writer)?;
        }
        ExportPayload::Image {
            image,
            format,
            row_order,
            maximum_output_bytes,
        } => {
            write_rgba_image_with_options(
                image,
                *format,
                *row_order,
                &ImageEncodeOptions {
                    jpeg_quality: options.jpeg_quality,
                    png_compression: options.png_compression,
                    png_filter: options.png_filter,
                    maximum_output_bytes: *maximum_output_bytes,
                    ..ImageEncodeOptions::default()
                },
                writer,
            )?;
        }
        ExportPayload::TextureArrayBundle { texture, limits } => {
            write_texture2d_array_rgba_bundle(texture, *limits, writer)?;
        }
        ExportPayload::ShaderText(shader) => {
            shader.write_to(writer)?;
        }
        ExportPayload::TypeTreeJson(value) => {
            write_bounded_type_tree_json(
                value,
                options.pretty_json,
                options.maximum_type_tree_json_bytes,
                writer,
            )?;
        }
        ExportPayload::TypeTreeDump(value) => {
            let tree = file.object_type_tree(object_index)?;
            write_type_tree_dump(tree, value, writer, options.maximum_type_tree_dump_bytes)?;
        }
        ExportPayload::MeshObj {
            mesh,
            maximum_output_bytes,
        } => {
            write_mesh_obj(mesh, writer, *maximum_output_bytes)?;
        }
    }
    Ok(())
}

type ExportSelection = (String, String, &'static str, ExportPayload);

fn select_export_payload(
    collection: &AssetCollection,
    file: &SerializedFile,
    file_index: usize,
    object_index: usize,
    class_id: i32,
    options: ExportOptions,
    schemas: Option<&dyn MonoBehaviourSchemaProvider>,
) -> Result<ExportSelection> {
    if options.mode == ExportMode::Auto {
        return select_auto_export_payload(
            collection,
            file,
            file_index,
            object_index,
            class_id,
            options,
            schemas,
        );
    }
    Ok(match options.mode {
        ExportMode::Raw => (
            fallback_object_name(file, object_index)?,
            ".dat".to_owned(),
            "raw",
            ExportPayload::Raw,
        ),
        ExportMode::TypeTreeJson if class_id == MONO_BEHAVIOUR_CLASS_ID => {
            return select_mono_behaviour_json(
                collection,
                file,
                file_index,
                object_index,
                options,
                schemas,
            );
        }
        ExportMode::TypeTreeJson => {
            let value = file.read_type_tree_value(object_index)?;
            let name = match type_value_name(&value) {
                Some(name) => copy_export_string(name, "TypeTree object name")?,
                None => fallback_object_name(file, object_index)?,
            };
            (
                name,
                ".json".to_owned(),
                "typetree_json",
                ExportPayload::TypeTreeJson(value),
            )
        }
        ExportMode::DumpText => {
            let value = file.read_type_tree_value(object_index)?;
            let name = match type_value_name(&value) {
                Some(name) => copy_export_string(name, "TypeTree object name")?,
                None => fallback_object_name(file, object_index)?,
            };
            (
                name,
                ".txt".to_owned(),
                "typetree_dump",
                ExportPayload::TypeTreeDump(value),
            )
        }
        ExportMode::Auto => unreachable!("auto mode returned above"),
    })
}

#[allow(clippy::too_many_lines)]
fn select_auto_export_payload(
    collection: &AssetCollection,
    file: &SerializedFile,
    file_index: usize,
    object_index: usize,
    class_id: i32,
    options: ExportOptions,
    schemas: Option<&dyn MonoBehaviourSchemaProvider>,
) -> Result<ExportSelection> {
    Ok(match class_id {
        TEXT_ASSET_CLASS_ID => {
            let text = file.read_text_asset(object_index, options.maximum_text_asset_bytes)?;
            let extension = if options.restore_text_asset_extension && has_extension(&text.name) {
                String::new()
            } else {
                ".txt".to_owned()
            };
            (
                text.name,
                extension,
                "text_bytes",
                ExportPayload::Bytes(text.script),
            )
        }
        TEXTURE_2D_CLASS_ID => {
            let limits = TextureReadLimits {
                maximum_payload_bytes: options.maximum_simple_asset_bytes,
                maximum_output_bytes: options.maximum_texture_output_bytes,
                ..TextureReadLimits::default()
            };
            let texture = read_texture2d(collection, file, object_index, limits)?;
            let image = texture.decode_mip_rgba8(0, limits)?;
            (
                texture.name,
                options.image_format.extension().to_owned(),
                options.image_format.payload_kind(),
                ExportPayload::Image {
                    image,
                    format: options.image_format,
                    row_order: ImageRowOrder::UnityDecoded,
                    maximum_output_bytes: options.maximum_texture_output_bytes,
                },
            )
        }
        TEXTURE_2D_ARRAY_CLASS_ID => {
            let limits = TextureArrayReadLimits {
                maximum_payload_bytes: options.maximum_simple_asset_bytes,
                maximum_output_bytes: options.maximum_texture_array_output_bytes,
                maximum_bundle_bytes: options.maximum_texture_array_bundle_bytes,
                ..TextureArrayReadLimits::default()
            };
            let texture = read_texture2d_array(collection, file, object_index, limits)?;
            let name = copy_export_string(&texture.name, "Texture2DArray export name")?;
            (
                name,
                String::new(),
                "image_array_bundle_raw_rgba",
                ExportPayload::TextureArrayBundle { texture, limits },
            )
        }
        SPRITE_CLASS_ID => {
            let sprite_limits = SpriteReadLimits {
                maximum_output_bytes: options.maximum_sprite_output_bytes,
                ..SpriteReadLimits::default()
            };
            let texture_limits = TextureReadLimits {
                maximum_payload_bytes: options.maximum_simple_asset_bytes,
                maximum_output_bytes: options.maximum_texture_output_bytes,
                ..TextureReadLimits::default()
            };
            let sprite = read_sprite(file, object_index, sprite_limits)?;
            let image = decode_sprite_rgba8_by_file_index(
                collection,
                file_index,
                &sprite,
                sprite_limits,
                texture_limits,
            )?;
            (
                sprite.name,
                options.image_format.extension().to_owned(),
                options.image_format.payload_kind(),
                ExportPayload::Image {
                    image,
                    format: options.image_format,
                    row_order: ImageRowOrder::Display,
                    maximum_output_bytes: options.maximum_sprite_output_bytes,
                },
            )
        }
        SHADER_CLASS_ID => {
            let limits = ShaderReadLimits {
                maximum_script_bytes: options.maximum_simple_asset_bytes,
                maximum_output_bytes: options.maximum_shader_output_bytes,
                maximum_array_elements: options.maximum_shader_array_elements,
                maximum_total_array_elements: options.maximum_shader_total_array_elements,
                ..ShaderReadLimits::default()
            };
            let shader = read_shader(file, object_index, limits)?;
            let payload_kind = shader.payload_kind();
            let extension = shader.suggested_extension().to_owned();
            let name = copy_export_string(&shader.name, "Shader export name")?;
            (
                name,
                extension,
                payload_kind,
                ExportPayload::ShaderText(shader),
            )
        }
        MONO_BEHAVIOUR_CLASS_ID => {
            return select_mono_behaviour_json(
                collection,
                file,
                file_index,
                object_index,
                options,
                schemas,
            );
        }
        MESH_CLASS_ID => {
            let limits = MeshReadLimits {
                maximum_object_bytes: options.maximum_mesh_object_bytes,
                maximum_output_bytes: options.maximum_mesh_output_bytes,
                ..MeshReadLimits::default()
            };
            let mesh = read_mesh_with_collection(collection, file, object_index, limits)?;
            let name = copy_export_string(&mesh.name, "Mesh export name")?;
            (
                name,
                ".obj".to_owned(),
                "mesh_obj",
                ExportPayload::MeshObj {
                    mesh,
                    maximum_output_bytes: limits.maximum_output_bytes,
                },
            )
        }
        AUDIO_CLIP_CLASS_ID => {
            return select_audio_clip(collection, file_index, object_index, options);
        }
        FONT_CLASS_ID | MOVIE_TEXTURE_CLASS_ID | VIDEO_CLIP_CLASS_ID => {
            let asset = read_simple_asset(
                collection,
                file,
                object_index,
                class_id,
                options.maximum_simple_asset_bytes,
            )?;
            let SimpleBinaryAsset {
                name,
                payload,
                payload_kind,
                suggested_extension,
                ..
            } = asset;
            (
                name,
                suggested_extension,
                payload_kind,
                ExportPayload::Region(payload),
            )
        }
        _ => match file.read_type_tree_value(object_index) {
            Ok(value) => {
                let name = match type_value_name(&value) {
                    Some(name) => copy_export_string(name, "TypeTree object name")?,
                    None => fallback_object_name(file, object_index)?,
                };
                (
                    name,
                    ".json".to_owned(),
                    "typetree_json",
                    ExportPayload::TypeTreeJson(value),
                )
            }
            Err(_) => (
                fallback_object_name(file, object_index)?,
                ".dat".to_owned(),
                "raw",
                ExportPayload::Raw,
            ),
        },
    })
}

fn select_mono_behaviour_json(
    collection: &AssetCollection,
    file: &SerializedFile,
    file_index: usize,
    object_index: usize,
    options: ExportOptions,
    schemas: Option<&dyn MonoBehaviourSchemaProvider>,
) -> Result<ExportSelection> {
    let limits = MonoBehaviourReadLimits {
        maximum_json_bytes: options.maximum_monobehaviour_json_bytes,
        ..MonoBehaviourReadLimits::default()
    };
    let behaviour = read_mono_behaviour(file, object_index, limits)?;
    let (json, kind) = match schemas {
        Some(schemas) => {
            let resolved = read_mono_behaviour_json_with_provider(
                collection,
                file_index,
                object_index,
                schemas,
                options.pretty_json,
                limits,
            )?;
            // Named apart because it is a weaker claim: the layout came from a
            // schema the caller supplied, not from anything Unity wrote.
            let kind = match resolved.source {
                MonoBehaviourSchemaSource::Embedded => "typetree_json",
                MonoBehaviourSchemaSource::External => "typetree_json_schema",
            };
            (resolved.json, kind)
        }
        None => (
            read_mono_behaviour_json(file, object_index, options.pretty_json, limits)?,
            "typetree_json",
        ),
    };
    let name = if behaviour.name.is_empty() {
        fallback_object_name(file, object_index)?
    } else {
        behaviour.name
    };
    Ok((
        name,
        ".json".to_owned(),
        kind,
        ExportPayload::Bytes(json.into_bytes()),
    ))
}

fn select_audio_clip(
    collection: &AssetCollection,
    file_index: usize,
    object_index: usize,
    options: ExportOptions,
) -> Result<ExportSelection> {
    let limits = SimpleAssetReadLimits {
        maximum_payload_bytes: options.maximum_simple_asset_bytes,
        ..SimpleAssetReadLimits::default()
    };
    let AudioClipAsset {
        name,
        payload,
        raw_extension,
        direct_wav,
        ..
    } = read_audio_clip_asset_by_file_index(collection, file_index, object_index, limits)?;
    let wav_kind = match options.audio_format {
        AudioExportFormat::Auto => direct_wav,
        AudioExportFormat::Raw => None,
        AudioExportFormat::Wav => Some(direct_wav.ok_or_else(|| {
            Error::unsupported(
                "AudioClip uses a compressed or unsupported audio codec and cannot be exported directly as WAV",
            )
        })?),
    };
    Ok(if let Some(kind) = wav_kind {
        (
            name,
            ".wav".to_owned(),
            "audio_wav",
            ExportPayload::DirectWav {
                payload,
                kind,
                maximum_output_bytes: options.maximum_audio_output_bytes,
            },
        )
    } else {
        (
            name,
            raw_extension,
            "audio_raw",
            ExportPayload::Region(payload),
        )
    })
}

fn read_simple_asset(
    collection: &AssetCollection,
    file: &SerializedFile,
    object_index: usize,
    class_id: i32,
    maximum_payload_bytes: u64,
) -> Result<SimpleBinaryAsset> {
    let limits = SimpleAssetReadLimits {
        maximum_payload_bytes,
        ..SimpleAssetReadLimits::default()
    };
    match class_id {
        FONT_CLASS_ID => read_font(file, object_index, limits),
        MOVIE_TEXTURE_CLASS_ID => read_movie_texture(file, object_index, limits),
        VIDEO_CLIP_CLASS_ID => read_video_clip(collection, file, object_index, limits),
        _ => Err(Error::unsupported(format!(
            "class ID {class_id} has no simple binary exporter"
        ))),
    }
}

impl ExportPayload {
    /// Whether writing this payload is computation worth moving to a worker,
    /// rather than a copy of bytes that already exist.
    const fn encodes(&self) -> bool {
        matches!(
            self,
            Self::Image { .. }
                | Self::TextureArrayBundle { .. }
                | Self::ShaderText(_)
                | Self::TypeTreeJson(_)
                | Self::TypeTreeDump(_)
                | Self::MeshObj { .. }
        )
    }
}

enum ExportPayload {
    Raw,
    Bytes(Vec<u8>),
    Region(Region),
    DirectWav {
        payload: Region,
        kind: DirectWavKind,
        maximum_output_bytes: u64,
    },
    Image {
        image: RgbaImage,
        format: ImageFormat,
        row_order: ImageRowOrder,
        maximum_output_bytes: u64,
    },
    TextureArrayBundle {
        texture: Texture2DArray,
        limits: TextureArrayReadLimits,
    },
    ShaderText(ShaderTextAsset),
    TypeTreeJson(crate::type_tree::TypeValue),
    TypeTreeDump(crate::type_tree::TypeValue),
    MeshObj {
        mesh: Mesh,
        maximum_output_bytes: u64,
    },
}

fn write_bounded_type_tree_json(
    value: &TypeValue,
    pretty: bool,
    maximum_output_bytes: u64,
    output: &mut impl Write,
) -> Result<()> {
    let mut bounded = OutputLimitWriter::new(output, maximum_output_bytes);
    let result = write_type_value_json(value, &mut bounded, pretty);
    if bounded.limit_exceeded {
        return Err(Error::invalid_data(format!(
            "TypeTree JSON exceeds the {maximum_output_bytes} byte output limit"
        )));
    }
    result
}

struct OutputLimitWriter<W> {
    inner: W,
    maximum: u64,
    written: u64,
    limit_exceeded: bool,
}

impl<W> OutputLimitWriter<W> {
    const fn new(inner: W, maximum: u64) -> Self {
        Self {
            inner,
            maximum,
            written: 0,
            limit_exceeded: false,
        }
    }
}

impl<W: Write> Write for OutputLimitWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let length = u64::try_from(bytes.len())
            .map_err(|_| io::Error::other("export write length does not fit in u64"))?;
        let end = self
            .written
            .checked_add(length)
            .ok_or_else(|| io::Error::other("export output length overflowed"))?;
        if end > self.maximum {
            self.limit_exceeded = true;
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "export output byte limit exceeded",
            ));
        }
        let written = self.inner.write(bytes)?;
        let written_u64 = u64::try_from(written)
            .map_err(|_| io::Error::other("export write count does not fit in u64"))?;
        self.written = self
            .written
            .checked_add(written_u64)
            .ok_or_else(|| io::Error::other("export output length overflowed"))?;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn type_value_name(value: &TypeValue) -> Option<&str> {
    let TypeValue::Object(fields) = value else {
        return None;
    };
    fields.iter().find_map(|field| {
        if field.name == "m_Name"
            && let TypeValue::String(name) = &field.value
            && !name.is_empty()
        {
            return Some(name.as_str());
        }
        None
    })
}

fn fallback_object_name(file: &SerializedFile, object_index: usize) -> Result<String> {
    let object = &file.objects[object_index];
    let name = file
        .types
        .get(object.serialized_type_index.unwrap_or(usize::MAX))
        .and_then(|kind| kind.type_tree.as_ref())
        .and_then(|tree| tree.nodes.first())
        .map(|node| node.type_name.as_str())
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => copy_export_string(name, "fallback object name"),
        None => Ok(format!("class_{}", object.class_id)),
    }
}

fn format_file_name(base_name: &str, path_id: i64, format: FilenameFormat) -> Result<String> {
    match format {
        FilenameFormat::AssetName => copy_export_string(base_name, "formatted asset name"),
        FilenameFormat::AssetNamePathId => {
            let suffix = format!(" @{path_id}");
            joined_component(
                &[base_name, &suffix],
                MAX_PORTABLE_EXPORT_COMPONENT_BYTES,
                "formatted asset name",
            )
        }
        FilenameFormat::PathId => Ok(path_id.to_string()),
    }
}

fn unique_output_path(
    directory: &Path,
    name: &str,
    extension: &str,
    path_id: i64,
    claimed_paths: &mut HashSet<String>,
    metadata_budget: &mut ExportMetadataBudget,
) -> Result<PathBuf> {
    let collision_suffix = format!(" @{path_id}");
    for suffix in ["", collision_suffix.as_str()] {
        let component = joined_component(
            &[name, suffix, extension],
            MAX_PORTABLE_EXPORT_COMPONENT_BYTES,
            "export output file name",
        )?;
        let identity = portable_export_key(&component)?;
        let candidate =
            join_export_path_fallibly(directory, Path::new(&component), "export output path")?;
        if claimed_paths.contains(identity.as_str()) {
            continue;
        }
        let next_metadata_bytes = metadata_budget.preview(identity.len())?;
        claimed_paths.try_reserve(1).map_err(|error| {
            Error::invalid_data(format!("cannot grow export path set: {error}"))
        })?;
        if claimed_paths.insert(identity) {
            metadata_budget.commit(next_metadata_bytes);
            return Ok(candidate);
        }
    }
    Err(Error::invalid_data(format!(
        "cannot create a unique export path for object {path_id}"
    )))
}

fn portable_export_key(component: &str) -> Result<String> {
    let length = component.chars().try_fold(0_usize, |length, character| {
        character
            .to_lowercase()
            .try_fold(length, |length, lowercase| {
                length
                    .checked_add(lowercase.len_utf8())
                    .ok_or_else(|| Error::invalid_data("portable export key length overflowed"))
            })
    })?;
    let mut key = String::new();
    key.try_reserve_exact(length).map_err(|error| {
        Error::invalid_data(format!("cannot allocate portable export key: {error}"))
    })?;
    for character in component.chars() {
        key.extend(character.to_lowercase());
    }
    debug_assert_eq!(key.len(), length);
    Ok(key)
}

fn join_export_path_fallibly(parent: &Path, child: &Path, label: &str) -> Result<PathBuf> {
    if child.is_absolute() {
        return Err(Error::invalid_data(format!("{label} child is absolute")));
    }
    if child.as_os_str().is_empty() {
        return copy_export_path_fallibly(parent, label);
    }
    let separator = usize::from(!parent.as_os_str().is_empty());
    let length = parent
        .as_os_str()
        .as_encoded_bytes()
        .len()
        .checked_add(separator)
        .and_then(|length| length.checked_add(child.as_os_str().as_encoded_bytes().len()))
        .ok_or_else(|| Error::invalid_data(format!("{label} length overflowed")))?;
    let mut path = PathBuf::new();
    path.try_reserve_exact(length)
        .map_err(|error| Error::invalid_data(format!("cannot allocate {label}: {error}")))?;
    path.push(parent);
    path.push(child);
    if path.as_os_str().as_encoded_bytes().len() > length {
        return Err(Error::invalid_data(format!(
            "{label} exceeded its checked allocation"
        )));
    }
    Ok(path)
}

fn copy_export_path_fallibly(path: &Path, label: &str) -> Result<PathBuf> {
    let mut copy = PathBuf::new();
    copy.try_reserve_exact(path.as_os_str().as_encoded_bytes().len())
        .map_err(|error| Error::invalid_data(format!("cannot allocate {label}: {error}")))?;
    copy.push(path);
    Ok(copy)
}

#[derive(Default)]
struct FallibleExportFormatString {
    value: String,
}

impl fmt::Write for FallibleExportFormatString {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        self.value
            .try_reserve(value.len())
            .map_err(|_| fmt::Error)?;
        self.value.push_str(value);
        Ok(())
    }
}

struct BoundedExportFormatString {
    value: String,
    maximum: usize,
    limit_exceeded: bool,
}

impl BoundedExportFormatString {
    const fn new(maximum: usize) -> Self {
        Self {
            value: String::new(),
            maximum,
            limit_exceeded: false,
        }
    }
}

impl fmt::Write for BoundedExportFormatString {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let next = self.value.len().checked_add(value.len()).ok_or_else(|| {
            self.limit_exceeded = true;
            fmt::Error
        })?;
        if next > self.maximum {
            self.limit_exceeded = true;
            return Err(fmt::Error);
        }
        self.value
            .try_reserve(value.len())
            .map_err(|_| fmt::Error)?;
        self.value.push_str(value);
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportErrorFormatFailure {
    Limit,
    Allocation,
}

fn format_export_error(
    error: &Error,
    maximum_bytes: usize,
) -> std::result::Result<String, ExportErrorFormatFailure> {
    let mut output = BoundedExportFormatString::new(maximum_bytes);
    if fmt::write(&mut output, format_args!("{error}")).is_err() {
        return if output.limit_exceeded {
            Err(ExportErrorFormatFailure::Limit)
        } else {
            Err(ExportErrorFormatFailure::Allocation)
        };
    }
    Ok(output.value)
}

fn bounded_export_failure_metadata(
    source: &str,
    error: &Error,
    budget: &mut ExportMetadataBudget,
) -> Result<(String, String)> {
    let source_total = budget.preview(source.len())?;
    let remaining = budget
        .maximum
        .checked_sub(source_total)
        .ok_or_else(|| export_metadata_budget_error(budget.maximum))?;
    let maximum_error_bytes = usize::try_from(remaining).unwrap_or(usize::MAX);
    let error = match format_export_error(error, maximum_error_bytes) {
        Ok(error) => error,
        Err(ExportErrorFormatFailure::Limit) => {
            budget.exhausted = true;
            return Err(export_metadata_budget_error(budget.maximum));
        }
        Err(ExportErrorFormatFailure::Allocation) => {
            return Err(Error::invalid_data(
                "cannot allocate export failure message",
            ));
        }
    };
    let next = budget.preview(
        source
            .len()
            .checked_add(error.len())
            .ok_or_else(|| Error::invalid_data("export failure metadata length overflowed"))?,
    )?;
    let source = copy_export_string(source, "export failure source")?;
    budget.commit(next);
    Ok((source, error))
}

fn prepare_output_root(path: &Path) -> Result<PathBuf> {
    let absolute = lexical_absolute(path)?;
    let temporary_root = lexical_absolute(&std::env::temp_dir())?;
    let secure = if let Ok(relative) = absolute.strip_prefix(&temporary_root) {
        join_export_path_fallibly(
            &fs::canonicalize(&temporary_root)?,
            relative,
            "canonical export output root",
        )?
    } else {
        absolute
    };
    ensure_secure_export_directory(&secure)?;
    Ok(secure)
}

fn lexical_absolute(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        copy_export_path_fallibly(path, "absolute export path")?
    } else {
        join_export_path_fallibly(&std::env::current_dir()?, path, "absolute export path")?
    };
    let mut normalized = PathBuf::new();
    normalized
        .try_reserve_exact(joined.as_os_str().as_encoded_bytes().len())
        .map_err(|error| {
            Error::invalid_data(format!("cannot allocate normalized export path: {error}"))
        })?;
    for component in joined.components() {
        match component {
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(Error::invalid_data(format!(
                        "export path escapes the filesystem root: {}",
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(normalized)
}

fn ensure_secure_export_directory(path: &Path) -> Result<()> {
    let mut current = PathBuf::new();
    current
        .try_reserve_exact(path.as_os_str().as_encoded_bytes().len())
        .map_err(|error| {
            Error::invalid_data(format!(
                "cannot allocate secure export directory path: {error}"
            ))
        })?;
    for component in path.components() {
        current.push(component.as_os_str());
        if matches!(component, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::invalid_data(format!(
                    "refusing symbolic-link export directory: {}",
                    current.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(Error::invalid_data(format!(
                    "export path component is not a directory: {}",
                    current.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
                let metadata = fs::symlink_metadata(&current)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(Error::invalid_data(format!(
                        "export directory became unsafe while creating it: {}",
                        current.display()
                    )));
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

struct AtomicExportFile {
    path: PathBuf,
    file: Option<File>,
    persisted: bool,
}

impl AtomicExportFile {
    fn create(destination: &Path) -> Result<Self> {
        let parent = destination.parent().ok_or_else(|| {
            Error::invalid_data(format!(
                "export output has no parent directory: {}",
                destination.display()
            ))
        })?;
        for _ in 0..MAXIMUM_TEMPORARY_FILE_ATTEMPTS {
            let sequence = TEMPORARY_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut name = FallibleExportFormatString::default();
            fmt::write(
                &mut name,
                format_args!(".unity-rs-export-{}-{sequence}.tmp", std::process::id()),
            )
            .map_err(|_| Error::invalid_data("cannot allocate export temporary file name"))?;
            let path =
                join_export_path_fallibly(parent, Path::new(&name.value), "export temporary path")?;
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                        persisted: false,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(Error::invalid_data(format!(
            "cannot allocate an export temporary file after {MAXIMUM_TEMPORARY_FILE_ATTEMPTS} attempts"
        )))
    }

    fn file_mut(&mut self) -> &mut File {
        self.file.as_mut().expect("export temporary file is open")
    }

    fn persist(&mut self, destination: &Path, overwrite: bool, sync: bool) -> Result<()> {
        self.file_mut().flush()?;
        if sync {
            self.file_mut().sync_all()?;
        }
        self.file
            .take()
            .ok_or_else(|| Error::invalid_data("export temporary file was already closed"))?;
        match export_file_state(destination)? {
            ExportFileState::Missing => {}
            ExportFileState::Regular if overwrite => {}
            ExportFileState::Regular => {
                return Err(Error::invalid_data(format!(
                    "refusing to overwrite existing export output: {}",
                    destination.display()
                )));
            }
            ExportFileState::Directory => {
                return Err(Error::invalid_data(format!(
                    "export output is a directory: {}",
                    destination.display()
                )));
            }
            ExportFileState::Other => {
                return Err(Error::invalid_data(format!(
                    "export output is not a regular file: {}",
                    destination.display()
                )));
            }
        }
        if !overwrite {
            return match fs::hard_link(&self.path, destination) {
                Ok(()) => {
                    // The destination is now the committed result. Failure to
                    // remove its temporary hard-link must not turn that
                    // successful publication into a reported export failure;
                    // keep `persisted` false so Drop retries the cleanup.
                    self.persisted = fs::remove_file(&self.path).is_ok();
                    Ok(())
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    Err(Error::invalid_data(format!(
                        "refusing to overwrite existing export output: {}",
                        destination.display()
                    )))
                }
                Err(error) => Err(error.into()),
            };
        }
        match fs::rename(&self.path, destination) {
            Ok(()) => {
                self.persisted = true;
                Ok(())
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied
                ) =>
            {
                self.persist_with_backup(destination, error)
            }
            Err(error) => Err(error.into()),
        }
    }

    fn persist_with_backup(&mut self, destination: &Path, original: io::Error) -> Result<()> {
        let backup = replace_backup_path(&self.path)?;
        if export_file_state(&backup)? != ExportFileState::Missing {
            return Err(original.into());
        }
        fs::rename(destination, &backup).map_err(|_| original)?;
        match fs::rename(&self.path, destination) {
            Ok(()) => {
                // Publication succeeded. Repoint Drop at the old destination
                // backup so a failed cleanup is retried without reclassifying
                // the committed export as a failure.
                self.path = backup;
                self.persisted = fs::remove_file(&self.path).is_ok();
                Ok(())
            }
            Err(error) => {
                let _ = fs::rename(&backup, destination);
                Err(error.into())
            }
        }
    }
}

fn replace_backup_path(path: &Path) -> Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| Error::invalid_data("export temporary file name is not valid UTF-8"))?;
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(OsStr::to_str)
        .ok_or_else(|| Error::invalid_data("export temporary file stem is not valid UTF-8"))?;
    let backup_name = joined_component(
        &[stem, ".replace-backup"],
        usize::MAX,
        "export replacement backup name",
    )?;
    join_export_path_fallibly(
        path.parent().unwrap_or_else(|| Path::new("")),
        Path::new(&backup_name),
        "export replacement backup path",
    )
}

impl Drop for AtomicExportFile {
    fn drop(&mut self) {
        if !self.persisted {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExportFileState {
    Missing,
    Regular,
    Directory,
    Other,
}

fn export_file_state(path: &Path) -> Result<ExportFileState> {
    Ok(match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::invalid_data(format!(
                "refusing symbolic-link export output: {}",
                path.display()
            )));
        }
        Ok(metadata) if metadata.is_file() => ExportFileState::Regular,
        Ok(metadata) if metadata.is_dir() => ExportFileState::Directory,
        Ok(_) => ExportFileState::Other,
        Err(error) if error.kind() == io::ErrorKind::NotFound => ExportFileState::Missing,
        Err(error) => return Err(error.into()),
    })
}

fn sanitize_file_name(value: &str, maximum_bytes: usize) -> Result<String> {
    // Trimming cannot reveal or change a character that would be sanitized,
    // because spaces and dots are preserved by the replacement pass. Borrow
    // the trimmed slice first so an arbitrarily long run of either character
    // never needs an output allocation.
    let value = value.trim_matches([' ', '.']);
    if value.is_empty() {
        return joined_component(&["unnamed"], maximum_bytes, "sanitized export name");
    }
    let mut output = String::new();
    for character in value.chars() {
        let sanitized_character = if character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'
            ) {
            '_'
        } else {
            character
        };
        let next_length = output
            .len()
            .checked_add(sanitized_character.len_utf8())
            .ok_or_else(|| Error::invalid_data("export file name length overflowed"))?;
        if next_length > maximum_bytes {
            return Err(Error::invalid_data(format!(
                "sanitized export name is at least {next_length} bytes, exceeding its {maximum_bytes} byte budget"
            )));
        }
        output
            .try_reserve_exact(sanitized_character.len_utf8())
            .map_err(|error| {
                Error::invalid_data(format!("cannot allocate sanitized export name: {error}"))
            })?;
        output.push(sanitized_character);
    }
    Ok(output)
}

fn copy_export_string(value: &str, field: &str) -> Result<String> {
    joined_component(&[value], usize::MAX, field)
}

fn joined_component(parts: &[&str], maximum_bytes: usize, field: &str) -> Result<String> {
    let length = parts.iter().try_fold(0_usize, |length, part| {
        length
            .checked_add(part.len())
            .ok_or_else(|| Error::invalid_data(format!("{field} length overflowed")))
    })?;
    if length > maximum_bytes {
        return Err(Error::invalid_data(format!(
            "{field} is {length} bytes, exceeding limit {maximum_bytes}"
        )));
    }
    let mut output = String::new();
    output
        .try_reserve_exact(length)
        .map_err(|error| Error::invalid_data(format!("cannot allocate {field}: {error}")))?;
    for part in parts {
        output.push_str(part);
    }
    Ok(output)
}

fn portable_file_name(path: &str) -> &str {
    path.rsplit(['/', '\\', ':'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
}

fn has_extension(name: &str) -> bool {
    Path::new(name)
        .file_name()
        .and_then(|file_name| Path::new(file_name).extension())
        .is_some_and(|extension| !extension.is_empty())
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::io::{Cursor, Read, Write};
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use flate2::read::ZlibDecoder;
    use image_webp::WebPDecoder;
    use zune_jpeg::JpegDecoder;

    use crate::Error;
    use crate::image_export::{ImageFormat, PngCompression, PngFilter};
    use crate::loader::{AssetCollection, LoadedSerializedFile};
    use crate::serialized::SerializedFile;
    use crate::source::Region;

    use super::{
        EncodeBuffer, ExportMetadataBudget, ExportMode, ExportOptions, ExportPlan, ExportReport,
        FilenameFormat, MAX_PORTABLE_EXPORT_COMPONENT_BYTES, WorkerLimits, export_collection,
        export_with_worker_limits, format_export_error, format_file_name, has_extension,
        join_export_path_fallibly, lexical_absolute, portable_export_key, prepare_output_root,
        replace_backup_path, sanitize_file_name, type_value_name, unique_output_path,
    };
    use crate::type_tree::{TypeField, TypeValue};

    #[test]
    fn sanitizes_names_and_formats_path_ids() {
        assert_eq!(
            sanitize_file_name("../bad:name?.txt", MAX_PORTABLE_EXPORT_COMPONENT_BYTES).unwrap(),
            "_bad_name_.txt"
        );
        assert_eq!(
            sanitize_file_name("...", MAX_PORTABLE_EXPORT_COMPONENT_BYTES).unwrap(),
            "unnamed"
        );
        assert_eq!(
            sanitize_file_name(&".".repeat(4096), MAX_PORTABLE_EXPORT_COMPONENT_BYTES).unwrap(),
            "unnamed"
        );
        assert_eq!(
            format_file_name("asset", -7, FilenameFormat::AssetNamePathId).unwrap(),
            "asset @-7"
        );
        assert_eq!(
            format_file_name("asset", 9, FilenameFormat::PathId).unwrap(),
            "9"
        );
    }

    #[test]
    fn export_names_include_extensions_and_collision_suffixes_in_the_portable_budget() {
        let unicode_boundary = "界".repeat(MAX_PORTABLE_EXPORT_COMPONENT_BYTES / "界".len());
        assert_eq!(unicode_boundary.len(), MAX_PORTABLE_EXPORT_COMPONENT_BYTES);
        assert_eq!(
            sanitize_file_name(&unicode_boundary, MAX_PORTABLE_EXPORT_COMPONENT_BYTES).unwrap(),
            unicode_boundary
        );
        let oversized = "a".repeat(MAX_PORTABLE_EXPORT_COMPONENT_BYTES + 1);
        assert!(sanitize_file_name(&oversized, MAX_PORTABLE_EXPORT_COMPONENT_BYTES).is_err());

        let directory = PathBuf::from("group");
        let path_id = 7;
        let name = "a".repeat(MAX_PORTABLE_EXPORT_COMPONENT_BYTES - " @7.txt".len());
        let first = format!("{name}.txt");
        let mut claimed = HashSet::from([portable_export_key(&first).unwrap()]);
        let mut metadata = ExportMetadataBudget::new(u64::MAX);
        let collision = unique_output_path(
            &directory,
            &name,
            ".txt",
            path_id,
            &mut claimed,
            &mut metadata,
        )
        .unwrap();
        let component = collision.file_name().unwrap().to_string_lossy();
        assert_eq!(component.len(), MAX_PORTABLE_EXPORT_COMPONENT_BYTES);
        assert!(component.ends_with(" @7.txt"));

        let overlong_name = format!("{name}a");
        let mut claimed =
            HashSet::from([portable_export_key(&format!("{overlong_name}.txt")).unwrap()]);
        assert!(
            unique_output_path(
                &directory,
                &overlong_name,
                ".txt",
                path_id,
                &mut claimed,
                &mut metadata,
            )
            .is_err()
        );

        assert_eq!(portable_export_key("İ.BIN").unwrap(), "i\u{307}.bin");
        assert!(claimed.iter().all(|path| !path.contains("group")));
    }

    #[test]
    fn lowercase_export_claims_obey_exact_metadata_boundaries() {
        let directory = PathBuf::from("group");
        let mut claimed = HashSet::new();
        let mut rejected = ExportMetadataBudget::new(2);
        assert!(unique_output_path(&directory, "İ", "", 7, &mut claimed, &mut rejected,).is_err());
        assert!(claimed.is_empty());
        assert_eq!(rejected.used, 0);

        let mut accepted = ExportMetadataBudget::new(3);
        let path = unique_output_path(&directory, "İ", "", 7, &mut claimed, &mut accepted).unwrap();
        assert_eq!(path, directory.join("İ"));
        assert_eq!(claimed, HashSet::from(["i\u{307}".to_owned()]));
        assert_eq!(accepted.used, 3);
    }

    #[test]
    fn export_failure_messages_preserve_error_families_through_fallible_formatting() {
        assert_eq!(
            format_export_error(&Error::invalid_data("invalid payload"), usize::MAX).unwrap(),
            "invalid payload"
        );
        assert_eq!(
            format_export_error(&Error::unsupported("future layout"), usize::MAX).unwrap(),
            "unsupported: future layout"
        );
        assert!(format_export_error(&Error::invalid_data("invalid payload"), 14).is_err());
    }

    #[test]
    fn export_path_builders_are_fallible_and_preserve_filesystem_semantics() {
        let parent = PathBuf::from("output-root");
        assert_eq!(
            join_export_path_fallibly(&parent, PathBuf::new().as_path(), "test path").unwrap(),
            parent
        );
        assert_eq!(
            join_export_path_fallibly(
                PathBuf::from("output-root").as_path(),
                PathBuf::from("group/file.bin").as_path(),
                "test path",
            )
            .unwrap(),
            PathBuf::from("output-root/group/file.bin")
        );
        assert_eq!(
            replace_backup_path(PathBuf::from("group/.unity-rs-export-1-2.tmp").as_path()).unwrap(),
            PathBuf::from("group/.unity-rs-export-1-2.replace-backup")
        );

        let root = unique_temp_directory("unity-rs-export-path-builders");
        fs::create_dir_all(&root).unwrap();
        let lexical = root
            .join("discarded")
            .join("..")
            .join("kept")
            .join(".")
            .join("leaf");
        assert_eq!(lexical_absolute(&lexical).unwrap(), root.join("kept/leaf"));

        let prepared = prepare_output_root(&root.join("one/two/three")).unwrap();
        assert!(prepared.is_dir());
        assert!(prepared.ends_with("one/two/three"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_text_asset_extensions_without_accepting_directories() {
        assert!(has_extension("script.lua"));
        assert!(!has_extension("script"));
        assert!(!has_extension("folder.with.dot/script"));
    }

    #[test]
    fn uses_the_top_level_type_tree_name() {
        let value = TypeValue::Object(vec![TypeField {
            name: "m_Name".to_owned(),
            value: TypeValue::String("named asset".to_owned()),
        }]);
        assert_eq!(type_value_name(&value), Some("named asset"));
    }

    #[test]
    fn output_defaults_to_atomic_no_overwrite() {
        let collection = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-export-existing");
        let group = output.join("0000_fixture.assets");
        fs::create_dir_all(&group).unwrap();
        let destination = group.join("demo.lua");
        fs::write(&destination, b"existing").unwrap();

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.exported.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert_eq!(fs::read(destination).unwrap(), b"existing");
        assert!(!fs::read_dir(group).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".unity-rs-export-")
        }));
        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn successful_export_metadata_has_an_exact_cumulative_limit() {
        let collection = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-export-metadata-success");
        let baseline = export_collection(&collection, &output, ExportOptions::default()).unwrap();
        let record = baseline.exported.first().unwrap();
        let file_name = record.output_path.file_name().unwrap().to_str().unwrap();
        let required = record
            .source
            .len()
            .checked_add(record.output_path.as_os_str().as_encoded_bytes().len())
            .and_then(|length| length.checked_add(portable_export_key(file_name).unwrap().len()))
            .and_then(|length| u64::try_from(length).ok())
            .unwrap();
        fs::remove_dir_all(&output).unwrap();

        let error = export_collection(
            &collection,
            &output,
            ExportOptions {
                maximum_metadata_bytes: required - 1,
                ..ExportOptions::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("export metadata exceeds"));
        assert!(!output.join("0000_fixture.assets/demo.lua").exists());
        fs::remove_dir_all(&output).unwrap();

        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                maximum_metadata_bytes: required,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.exported.len(), 1);
        assert!(report.failures.is_empty());
        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn failure_report_metadata_has_an_exact_cumulative_limit() {
        let collection = AssetCollection::load(
            "stripped.assets",
            Region::from_bytes(synthetic_v22_mono_behaviour(false)),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-export-metadata-failure");
        let baseline = export_collection(&collection, &output, ExportOptions::default()).unwrap();
        let failure = baseline.unsupported.first().unwrap();
        let required = u64::try_from(failure.source.len() + failure.error.len()).unwrap();
        fs::remove_dir_all(&output).unwrap();

        let error = export_collection(
            &collection,
            &output,
            ExportOptions {
                maximum_metadata_bytes: required - 1,
                ..ExportOptions::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("export metadata exceeds"));
        assert_eq!(
            fs::read_dir(output.join("0000_stripped.assets"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(&output).unwrap();

        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                maximum_metadata_bytes: required,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert_eq!(report.unsupported.len(), 1);
        assert!(report.failures.is_empty());
        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn overwrite_failure_preserves_the_previous_regular_file() {
        let collection =
            AssetCollection::load("mesh.assets", Region::from_bytes(synthetic_v22_mesh())).unwrap();
        let output = unique_temp_directory("unity-rs-export-atomic-failure");
        let group = output.join("0000_mesh.assets");
        fs::create_dir_all(&group).unwrap();
        let destination = group.join("tri_mesh.obj");
        fs::write(&destination, b"previous").unwrap();

        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                overwrite_existing: true,
                maximum_mesh_output_bytes: 8,
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert!(report.exported.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert_eq!(fs::read(destination).unwrap(), b"previous");
        assert_eq!(fs::read_dir(group).unwrap().count(), 1);
        fs::remove_dir_all(output).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn overwrite_rejects_symbolic_link_outputs_without_touching_the_target() {
        use std::os::unix::fs::symlink;

        let collection = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-export-symlink");
        let group = output.join("0000_fixture.assets");
        fs::create_dir_all(&group).unwrap();
        let victim = output.join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        symlink(&victim, group.join("demo.lua")).unwrap();

        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                overwrite_existing: true,
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert!(report.exported.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].error.contains("symbolic-link"));
        assert_eq!(fs::read(victim).unwrap(), b"untouched");
        fs::remove_dir_all(output).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn export_root_rejects_symbolic_link_ancestors() {
        use std::os::unix::fs::symlink;

        let collection = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let root = unique_temp_directory("unity-rs-export-ancestor");
        let actual = root.join("actual");
        fs::create_dir_all(&actual).unwrap();
        let linked = root.join("linked");
        symlink(&actual, &linked).unwrap();

        let error = export_collection(
            &collection,
            &linked.join("nested"),
            ExportOptions::default(),
        )
        .unwrap_err();

        assert!(error.to_string().contains("symbolic-link"));
        assert_eq!(fs::read_dir(actual).unwrap().count(), 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exports_a_text_asset_end_to_end() {
        let collection = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let output = std::env::temp_dir().join(format!("unity-rs-export-tree-{unique}"));

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.failures.is_empty());
        assert_eq!(report.exported.len(), 1);
        assert_eq!(report.exported[0].payload_kind, "text_bytes");
        assert_eq!(
            fs::read(&report.exported[0].output_path).unwrap(),
            b"payload"
        );
        assert_eq!(
            report.exported[0]
                .output_path
                .file_name()
                .unwrap()
                .to_string_lossy(),
            "demo.lua"
        );

        fs::remove_dir_all(output).unwrap();
    }

    /// One of every kind of object the exporter writes, several times over,
    /// so that workers finish out of order and names collide across objects.
    fn mixed_collection() -> AssetCollection {
        let mut files = Vec::new();
        for round in 0..6 {
            for (name, bytes) in [
                ("text", synthetic_v22_text_asset()),
                ("texture", synthetic_v22_texture2d()),
                ("mesh", synthetic_v22_mesh()),
                ("generic", synthetic_v22_embedded_tree(1)),
                ("array", synthetic_v22_texture_array()),
                // No schema is supplied, so this one is declined.
                ("behaviour", synthetic_v22_mono_behaviour(false)),
            ] {
                files.push(LoadedSerializedFile {
                    path: format!("{name}-{round}.assets"),
                    file: SerializedFile::open(Region::from_bytes(bytes)).unwrap(),
                });
            }
        }
        AssetCollection::from_loaded_parts(files, Vec::new())
    }

    /// Everything an export leaves behind, with paths relative to its root:
    /// the report, and every file with its bytes.
    type ExportOutcome = (Result<ExportReport, String>, Vec<(PathBuf, Vec<u8>)>);

    fn export_outcome(
        collection: &AssetCollection,
        label: &str,
        options: ExportOptions,
    ) -> ExportOutcome {
        export_outcome_with_limits(collection, label, options, WorkerLimits::default())
    }

    fn export_outcome_with_limits(
        collection: &AssetCollection,
        label: &str,
        options: ExportOptions,
        limits: WorkerLimits,
    ) -> ExportOutcome {
        let root = unique_temp_directory(label);
        let relative = |path: &Path| {
            path.strip_prefix(fs::canonicalize(&root).unwrap())
                .or_else(|_| path.strip_prefix(&root))
                .unwrap()
                .to_path_buf()
        };
        let plan = ExportPlan {
            mono_schemas: None,
            classes: None,
        };
        let report = export_with_worker_limits(collection, &root, options, plan, limits)
            .map(|mut report| {
                for record in &mut report.exported {
                    record.output_path = relative(&record.output_path);
                }
                report
            })
            .map_err(|error| {
                error
                    .to_string()
                    .replace(&*root.to_string_lossy(), "<root>")
            });
        let mut files = Vec::new();
        let mut pending = vec![root.clone()];
        while let Some(directory) = pending.pop() {
            let Ok(entries) = fs::read_dir(&directory) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push((
                        path.strip_prefix(&root).unwrap().to_path_buf(),
                        fs::read(&path).unwrap(),
                    ));
                }
            }
        }
        files.sort();
        let _ = fs::remove_dir_all(root);
        (report, files)
    }

    #[test]
    fn worker_threads_change_nothing_an_export_writes_or_reports() {
        let collection = mixed_collection();
        for (name, options) in [
            ("defaults", ExportOptions::default()),
            (
                "typetree-json",
                ExportOptions {
                    mode: ExportMode::TypeTreeJson,
                    filename_format: FilenameFormat::AssetNamePathId,
                    ..ExportOptions::default()
                },
            ),
            (
                "dump-text",
                ExportOptions {
                    mode: ExportMode::DumpText,
                    ..ExportOptions::default()
                },
            ),
            // Runs out part-way: which objects still fit depends on every
            // object before them having been charged first.
            (
                "output-budget",
                ExportOptions {
                    maximum_total_output_bytes: 600,
                    ..ExportOptions::default()
                },
            ),
            // Per-object limits fail inside the encoder.
            (
                "encoder-limits",
                ExportOptions {
                    maximum_texture_output_bytes: 16,
                    maximum_mesh_output_bytes: 16,
                    maximum_type_tree_json_bytes: 8,
                    ..ExportOptions::default()
                },
            ),
            // Aborts the whole export part-way.
            (
                "metadata-budget",
                ExportOptions {
                    maximum_metadata_bytes: 700,
                    ..ExportOptions::default()
                },
            ),
        ] {
            // The metadata budget charges every record its whole output
            // path, so the two roots must be the same length for the two
            // exports to be charged alike.
            let serial = export_outcome(&collection, "unity-rs-export-jobs-one", options);
            if name == "defaults" {
                let report = serial.0.as_ref().unwrap();
                assert!(report.exported.len() >= 24, "{report:?}");
                assert!(!report.unsupported.is_empty() || !report.failures.is_empty());
            }
            if name == "metadata-budget" {
                assert!(
                    serial.0.is_err(),
                    "the budget did not abort: {:?}",
                    serial.0
                );
            }
            if matches!(name, "output-budget" | "encoder-limits") {
                let report = serial.0.as_ref().unwrap();
                assert!(!report.failures.is_empty() && !report.exported.is_empty());
            }
            for jobs in [0, 2, 5, 64] {
                let parallel = export_outcome(
                    &collection,
                    "unity-rs-export-jobs-any",
                    ExportOptions {
                        jobs,
                        sync_files: jobs == 2,
                        ..options
                    },
                );
                assert_eq!(parallel.0, serial.0, "{name} report with {jobs} jobs");
                assert_eq!(parallel.1, serial.1, "{name} files with {jobs} jobs");
            }
        }
    }

    #[test]
    fn a_budget_stops_an_export_at_the_same_object_with_or_without_workers() {
        // Wherever a budget runs out, the objects before that point are
        // published and the ones after are not, and workers running ahead of
        // the publishing thread must not move the point.
        let collection = mixed_collection();
        let mut aborted = 0;
        let mut completed = 0;
        for maximum_metadata_bytes in (150..4000).step_by(173) {
            let options = ExportOptions {
                maximum_metadata_bytes,
                ..ExportOptions::default()
            };
            let serial = export_outcome(&collection, "unity-rs-export-meta-one", options);
            let parallel = export_outcome(
                &collection,
                "unity-rs-export-meta-any",
                ExportOptions { jobs: 4, ..options },
            );
            assert_eq!(parallel, serial, "metadata budget {maximum_metadata_bytes}");
            if serial.0.is_err() {
                aborted += 1;
            } else {
                completed += 1;
            }
        }
        assert!(aborted > 3, "only {aborted} budgets aborted the export");

        for maximum_total_output_bytes in (0..4000).step_by(211) {
            let options = ExportOptions {
                maximum_total_output_bytes,
                ..ExportOptions::default()
            };
            let serial = export_outcome(&collection, "unity-rs-export-size-one", options);
            let parallel = export_outcome(
                &collection,
                "unity-rs-export-size-any",
                ExportOptions { jobs: 4, ..options },
            );
            assert_eq!(
                parallel, serial,
                "output budget {maximum_total_output_bytes}"
            );
            completed += 1;
        }
        assert!(completed > 3);
    }

    #[test]
    fn payloads_a_worker_may_not_hold_are_produced_at_their_turn_instead() {
        // Shrunk far enough that the paths a real export needs hundreds of
        // megabytes to reach are the only ones taken.
        let collection = mixed_collection();
        for (name, limits) in [
            // Nothing a worker encodes fits, so every encoded kind is
            // produced again by the publishing thread.
            (
                "no encode buffer",
                WorkerLimits {
                    encode_buffer_bytes: 0,
                    ..WorkerLimits::default()
                },
            ),
            // Small payloads fit and larger ones do not.
            (
                "small encode buffer",
                WorkerLimits {
                    encode_buffer_bytes: 96,
                    ..WorkerLimits::default()
                },
            ),
            // Nothing may wait, so whatever is finished ahead of its turn
            // is dropped.
            (
                "no waiting payloads",
                WorkerLimits {
                    pending_bytes: 0,
                    ..WorkerLimits::default()
                },
            ),
            (
                "few waiting payloads",
                WorkerLimits {
                    pending_bytes: 200,
                    ..WorkerLimits::default()
                },
            ),
        ] {
            for options in [
                ExportOptions::default(),
                ExportOptions {
                    mode: ExportMode::TypeTreeJson,
                    ..ExportOptions::default()
                },
                ExportOptions {
                    maximum_total_output_bytes: 600,
                    maximum_texture_output_bytes: 16,
                    ..ExportOptions::default()
                },
            ] {
                let serial = export_outcome(&collection, "unity-rs-export-held-one", options);
                assert!(!serial.1.is_empty());
                for jobs in [2, 7] {
                    let parallel = export_outcome_with_limits(
                        &collection,
                        "unity-rs-export-held-any",
                        ExportOptions { jobs, ..options },
                        limits,
                    );
                    assert_eq!(parallel, serial, "{name} with {jobs} jobs");
                }
            }
        }
    }

    #[test]
    fn what_unwinds_in_a_worker_unwinds_from_the_export() {
        struct Unwinding;
        impl crate::mono_schema::MonoBehaviourSchemaProvider for Unwinding {
            fn schema(
                &self,
                _: crate::mono_schema::MonoBehaviourSchemaIdentity<'_>,
            ) -> crate::Result<Option<&crate::serialized::TypeTree>> {
                panic!("the schema provider gave up");
            }

            fn overrides_embedded_tree(&self) -> bool {
                panic!("the schema provider gave up");
            }
        }

        // A MonoBehaviour that carries its type tree: the provider is asked
        // whether it outranks that tree.
        let files = (0..8)
            .map(|index| LoadedSerializedFile {
                path: format!("behaviour-{index}.assets"),
                file: SerializedFile::open(Region::from_bytes(synthetic_v22_mono_behaviour(true)))
                    .unwrap(),
            })
            .collect();
        let collection = AssetCollection::from_loaded_parts(files, Vec::new());
        for jobs in [1, 3] {
            let root = unique_temp_directory("unity-rs-export-unwinding");
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                export_with_worker_limits(
                    &collection,
                    &root,
                    ExportOptions {
                        jobs,
                        ..ExportOptions::default()
                    },
                    ExportPlan {
                        mono_schemas: Some(&Unwinding),
                        classes: None,
                    },
                    WorkerLimits::default(),
                )
            }))
            .expect_err("the provider's panic was swallowed");
            // The provider's own panic, not a report that some thread died.
            assert_eq!(
                unwound.downcast_ref::<&str>().copied(),
                Some("the schema provider gave up"),
                "{jobs} jobs"
            );
            let _ = fs::remove_dir_all(root);
        }
    }

    #[test]
    fn a_payload_too_large_to_encode_ahead_is_given_back_for_streaming() {
        let mut buffer = EncodeBuffer::new(8);
        buffer.write_all(b"12345").unwrap();
        buffer.write_all(b"678").unwrap();
        assert!(!buffer.abandoned);
        assert_eq!(buffer.bytes, b"12345678");
        // One byte over: the bytes are dropped rather than kept half-written,
        // and nothing written afterwards is accepted either.
        assert!(buffer.write_all(b"9").is_err());
        assert!(buffer.abandoned);
        assert!(buffer.bytes.is_empty());
        assert!(buffer.write_all(b"1").is_err());
        assert!(buffer.bytes.is_empty());
    }

    #[test]
    fn collision_claims_are_scoped_to_each_export_group() {
        let files = ["first.assets", "second.assets"]
            .into_iter()
            .map(|path| LoadedSerializedFile {
                path: path.to_owned(),
                file: SerializedFile::open(Region::from_bytes(synthetic_v22_text_asset())).unwrap(),
            })
            .collect();
        let collection = AssetCollection::from_loaded_parts(files, Vec::new());
        let output = unique_temp_directory("unity-rs-export-group-claims");

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.failures.is_empty());
        assert_eq!(report.exported.len(), 2);
        assert!(
            report
                .exported
                .iter()
                .all(|record| { record.output_path.file_name().unwrap() == "demo.lua" })
        );
        assert_ne!(
            report.exported[0].output_path.parent(),
            report.exported[1].output_path.parent()
        );
        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn enforces_object_raw_json_and_collection_output_budgets_atomically() {
        let single = AssetCollection::load(
            "fixture.assets",
            Region::from_bytes(synthetic_v22_text_asset()),
        )
        .unwrap();
        let rejected_root = unique_temp_directory("unity-rs-export-object-budget");
        let error = export_collection(
            &single,
            &rejected_root,
            ExportOptions {
                maximum_objects: 0,
                ..ExportOptions::default()
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("1 objects"));
        assert!(!rejected_root.exists());

        let raw_root = unique_temp_directory("unity-rs-export-raw-budget");
        let raw = export_collection(
            &single,
            &raw_root,
            ExportOptions {
                mode: ExportMode::Raw,
                maximum_raw_object_bytes: 4,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert!(raw.exported.is_empty());
        assert_eq!(raw.failures.len(), 1);
        assert!(raw.failures[0].error.contains("raw object"));
        assert_eq!(
            fs::read_dir(raw_root.join("0000_fixture.assets"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(raw_root).unwrap();

        let generic = AssetCollection::load(
            "generic.assets",
            Region::from_bytes(synthetic_v22_embedded_tree(1)),
        )
        .unwrap();
        let json_root = unique_temp_directory("unity-rs-export-json-budget");
        let json = export_collection(
            &generic,
            &json_root,
            ExportOptions {
                mode: ExportMode::TypeTreeJson,
                maximum_type_tree_json_bytes: 8,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert!(json.exported.is_empty());
        assert_eq!(json.failures.len(), 1);
        assert!(json.failures[0].error.contains("TypeTree JSON exceeds"));
        assert_eq!(
            fs::read_dir(json_root.join("0000_generic.assets"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(json_root).unwrap();

        let files = ["first.assets", "second.assets"]
            .into_iter()
            .map(|path| LoadedSerializedFile {
                path: path.to_owned(),
                file: SerializedFile::open(Region::from_bytes(synthetic_v22_text_asset())).unwrap(),
            })
            .collect();
        let pair = AssetCollection::from_loaded_parts(files, Vec::new());
        let total_root = unique_temp_directory("unity-rs-export-total-budget");
        let total = export_collection(
            &pair,
            &total_root,
            ExportOptions {
                maximum_total_output_bytes: 7,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert_eq!(total.exported.len(), 1);
        assert_eq!(total.failures.len(), 1);
        assert!(total.failures[0].error.contains("collection output budget"));
        assert_eq!(
            fs::read(&total.exported[0].output_path).unwrap(),
            b"payload"
        );
        assert_eq!(
            fs::read_dir(total_root.join("0001_second.assets"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(total_root).unwrap();
    }

    #[test]
    fn exports_a_texture_array_bundle_with_the_managed_contract() {
        let collection = AssetCollection::load(
            "array.assets",
            Region::from_bytes(synthetic_v22_texture_array()),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-texture-array");

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.failures.is_empty());
        assert_eq!(report.exported.len(), 1);
        let record = &report.exported[0];
        assert_eq!(record.class_id, 187);
        assert_eq!(record.payload_kind, "image_array_bundle_raw_rgba");
        assert_eq!(
            record.output_path.file_name().unwrap().to_string_lossy(),
            "layers"
        );
        let bundle = fs::read(&record.output_path).unwrap();
        assert_eq!(&bundle[..30], b"HARUKI_ASSET_PAYLOAD_BUNDLE_V1");
        assert_eq!(read_i32_le(&bundle, 30), 2);
        let mut cursor = 34_usize;
        let mut payload_lengths = Vec::new();
        for expected_name in ["layer_0000.rgba", "layer_0001.rgba"] {
            let name_length = usize::try_from(read_i32_le(&bundle, cursor)).unwrap();
            cursor += 4;
            payload_lengths.push(read_i64_le(&bundle, cursor));
            cursor += 8;
            assert_eq!(
                std::str::from_utf8(&bundle[cursor..cursor + name_length]).unwrap(),
                expected_name
            );
            cursor += name_length;
        }
        assert_eq!(payload_lengths, [44, 44]);
        for (index, expected_pixel) in [[5, 6, 7, 8], [15, 16, 17, 18]].into_iter().enumerate() {
            let payload_start = cursor + index * 44;
            assert_eq!(
                &bundle[payload_start..payload_start + 16],
                b"HARUKI_RGBAIR_V1"
            );
            assert_eq!(
                &bundle[payload_start + 36..payload_start + 40],
                &expected_pixel
            );
        }

        fs::remove_dir_all(output).unwrap();
    }

    /// The batch exporter must reach the same PNG effort/filter knobs as the
    /// per-object encode API: `Fast` selects the fdeflate path, the default
    /// `Auto` filter already writes adaptively filtered scanlines (so an
    /// explicit `Adaptive` changes nothing), and the historical unfiltered
    /// stream needs an explicit `None`.
    #[test]
    fn export_reaches_the_png_compression_and_filter_knobs() {
        let collection = AssetCollection::load(
            "texture.assets",
            Region::from_bytes(synthetic_v22_texture2d()),
        )
        .unwrap();

        let mut streams = Vec::new();
        for (name, options) in [
            ("default", ExportOptions::default()),
            (
                "fast",
                ExportOptions {
                    png_compression: PngCompression::Fast,
                    ..ExportOptions::default()
                },
            ),
            (
                "default-adaptive",
                ExportOptions {
                    png_filter: PngFilter::Adaptive,
                    ..ExportOptions::default()
                },
            ),
            (
                "default-unfiltered",
                ExportOptions {
                    png_filter: PngFilter::None,
                    ..ExportOptions::default()
                },
            ),
        ] {
            let output = unique_temp_directory(&format!("unity-rs-png-knobs-{name}"));
            let report = export_collection(&collection, &output, options).unwrap();
            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert_eq!(report.exported.len(), 1);
            let bytes = fs::read(&report.exported[0].output_path).unwrap();
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
            // Every knob combination must decode to the same top-left pixel.
            assert_eq!(png_first_pixel(&bytes), [0, 0, 255, 3]);
            streams.push(bytes);
            fs::remove_dir_all(&output).ok();
        }
        assert_ne!(streams[0], streams[1], "Fast must change the stream");
        assert_eq!(
            streams[0], streams[2],
            "the default Auto filter must already write the adaptive stream"
        );
        assert_ne!(
            streams[0], streams[3],
            "an explicit unfiltered choice must change the stream"
        );
    }

    #[test]
    fn exports_texture2d_auto_in_every_selected_image_format() {
        let collection = AssetCollection::load(
            "texture.assets",
            Region::from_bytes(synthetic_v22_texture2d()),
        )
        .unwrap();

        for (format, extension, payload_kind) in [
            (ImageFormat::Png, "png", "image_png"),
            (ImageFormat::Bmp, "bmp", "image_bmp"),
            (ImageFormat::Tga, "tga", "image_tga"),
            (ImageFormat::Webp, "webp", "image_webp"),
            (ImageFormat::Qoi, "qoi", "image_qoi"),
            (ImageFormat::RawRgba, "rgba", "image_raw_rgba"),
        ] {
            let output = unique_temp_directory(&format!("unity-rs-texture-{extension}"));
            let report = export_collection(
                &collection,
                &output,
                ExportOptions {
                    image_format: format,
                    ..ExportOptions::default()
                },
            )
            .unwrap();

            assert!(report.failures.is_empty(), "{:?}", report.failures);
            assert_eq!(report.exported.len(), 1);
            let record = &report.exported[0];
            assert_eq!(record.payload_kind, payload_kind);
            assert_eq!(
                record.output_path.file_name().unwrap().to_string_lossy(),
                format!("image.{extension}")
            );
            let bytes = fs::read(&record.output_path).unwrap();
            let displayed_top_left = match format {
                ImageFormat::Jpeg => unreachable!("JPEG has a separate lossy export test"),
                ImageFormat::Png => png_first_pixel(&bytes),
                ImageFormat::Bmp => bytes[122..126].try_into().map(bgra_to_rgba).unwrap(),
                ImageFormat::Tga => bytes[18..22].try_into().map(bgra_to_rgba).unwrap(),
                ImageFormat::Webp => webp_first_pixel(&bytes),
                ImageFormat::Qoi => {
                    // The fixture's first pixel changes alpha from the QOI
                    // start state, so the first chunk must be an RGBA op.
                    assert_eq!(&bytes[..4], b"qoif");
                    assert_eq!(bytes[14], 0xff);
                    bytes[15..19].try_into().unwrap()
                }
                ImageFormat::RawRgba => bytes[36..40].try_into().unwrap(),
            };
            assert_eq!(displayed_top_left, [0, 0, 255, 3]);

            fs::remove_dir_all(output).unwrap();
        }
    }

    #[test]
    fn exports_texture2d_auto_as_bounded_jpeg() {
        let collection = AssetCollection::load(
            "texture.assets",
            Region::from_bytes(synthetic_v22_texture2d()),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-texture-jpeg");
        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                image_format: ImageFormat::Jpeg,
                jpeg_quality: 100,
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.exported.len(), 1);
        let record = &report.exported[0];
        assert_eq!(record.payload_kind, "image_jpeg");
        assert_eq!(record.output_path.file_name().unwrap(), "image.jpg");
        let bytes = fs::read(&record.output_path).unwrap();
        assert_eq!(&bytes[..2], &[0xff, 0xd8]);
        assert_eq!(&bytes[bytes.len() - 2..], &[0xff, 0xd9]);
        let mut decoder = JpegDecoder::new(Cursor::new(bytes));
        let pixels = decoder.decode().unwrap();
        let info = decoder.info().unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(pixels.len(), 2 * 2 * 3);

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn enforces_texture_array_export_output_and_bundle_limits() {
        let collection = AssetCollection::load(
            "array.assets",
            Region::from_bytes(synthetic_v22_texture_array()),
        )
        .unwrap();
        for (label, options, expected) in [
            (
                "output",
                ExportOptions {
                    maximum_texture_array_output_bytes: 7,
                    ..ExportOptions::default()
                },
                "RGBA output",
            ),
            (
                "bundle",
                ExportOptions {
                    maximum_texture_array_bundle_bytes: 1,
                    ..ExportOptions::default()
                },
                "bundle is",
            ),
        ] {
            let output = unique_temp_directory(&format!("unity-rs-texture-array-{label}"));
            let report = export_collection(&collection, &output, options).unwrap();

            assert!(report.exported.is_empty());
            assert_eq!(report.failures.len(), 1);
            assert_eq!(report.failures[0].class_id, 187);
            assert!(
                report.failures[0].error.contains(expected),
                "expected {expected:?} in {}",
                report.failures[0].error
            );

            fs::remove_dir_all(output).unwrap();
        }
    }

    #[test]
    fn exports_a_mesh_obj_end_to_end_with_legacy_text_contract() {
        let collection =
            AssetCollection::load("mesh.assets", Region::from_bytes(synthetic_v22_mesh())).unwrap();
        let output = unique_temp_directory("unity-rs-mesh");

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.failures.is_empty());
        assert_eq!(report.exported.len(), 1);
        let record = &report.exported[0];
        assert_eq!(record.class_id, 43);
        assert_eq!(record.payload_kind, "mesh_obj");
        assert_eq!(
            record.output_path.file_name().unwrap().to_string_lossy(),
            "tri_mesh.obj"
        );
        assert_eq!(
            fs::read(&record.output_path).unwrap(),
            concat!(
                "g tri:mesh\r\n",
                "v -1 0 0\r\n",
                "v -0 1 0\r\n",
                "v -0 0 1\r\n",
                "g tri:mesh_0\r\n",
                "f 3/3/3 2/2/2 1/1/1\r\n",
            )
            .as_bytes()
        );

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn enforces_mesh_export_object_and_output_limits() {
        let collection =
            AssetCollection::load("mesh.assets", Region::from_bytes(synthetic_v22_mesh())).unwrap();
        for (label, options, expected) in [
            (
                "object",
                ExportOptions {
                    maximum_mesh_object_bytes: 8,
                    ..ExportOptions::default()
                },
                "Mesh object",
            ),
            (
                "output",
                ExportOptions {
                    maximum_mesh_output_bytes: 8,
                    ..ExportOptions::default()
                },
                "Mesh OBJ exceeds",
            ),
        ] {
            let output = unique_temp_directory(&format!("unity-rs-mesh-{label}"));
            let report = export_collection(&collection, &output, options).unwrap();

            assert!(report.exported.is_empty());
            assert_eq!(report.failures.len(), 1);
            assert_eq!(report.failures[0].class_id, 43);
            assert!(
                report.failures[0].error.contains(expected),
                "expected {expected:?} in {}",
                report.failures[0].error
            );

            fs::remove_dir_all(output).unwrap();
        }
    }

    #[test]
    fn exports_mono_behaviour_json_in_auto_and_explicit_modes() {
        let collection = AssetCollection::load(
            "behaviour.assets",
            Region::from_bytes(synthetic_v22_mono_behaviour(true)),
        )
        .unwrap();

        for (label, options) in [
            ("auto", ExportOptions::default()),
            (
                "explicit",
                ExportOptions {
                    mode: ExportMode::TypeTreeJson,
                    pretty_json: false,
                    ..ExportOptions::default()
                },
            ),
        ] {
            let output = unique_temp_directory(&format!("unity-rs-mono-{label}"));
            let report = export_collection(&collection, &output, options).unwrap();

            assert!(report.failures.is_empty());
            assert_eq!(report.exported.len(), 1);
            let record = &report.exported[0];
            assert_eq!(record.class_id, 114);
            assert_eq!(record.payload_kind, "typetree_json");
            assert_eq!(
                record.output_path.file_name().unwrap().to_string_lossy(),
                "Hero.json"
            );
            let json: serde_json::Value =
                serde_json::from_slice(&fs::read(&record.output_path).unwrap()).unwrap();
            assert_eq!(json["m_Name"], "Hero");
            assert_eq!(json["score"], 123);
            assert_eq!(json["m_GameObject"]["m_PathID"], 41);

            fs::remove_dir_all(output).unwrap();
        }
    }

    #[test]
    fn exports_managed_compatible_type_tree_dump_text_with_limits() {
        let collection = AssetCollection::load(
            "dump.assets",
            Region::from_bytes(synthetic_v22_embedded_tree(1)),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-dump-text");
        let report = export_collection(
            &collection,
            &output,
            ExportOptions {
                mode: ExportMode::DumpText,
                ..ExportOptions::default()
            },
        )
        .unwrap();

        assert!(report.failures.is_empty());
        assert_eq!(report.exported.len(), 1);
        assert_eq!(report.exported[0].payload_kind, "typetree_dump");
        assert_eq!(
            report.exported[0].output_path.file_name().unwrap(),
            "Hero.txt"
        );
        let bytes = fs::read(&report.exported[0].output_path).unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "MonoBehaviour Base\r\n\
\tPPtr<GameObject> m_GameObject\r\n\
\t\tint m_FileID = 0\r\n\
\t\tSInt64 m_PathID = 41\r\n\
\tUInt8 m_Enabled = 1\r\n\
\tPPtr<MonoScript> m_Script\r\n\
\t\tint m_FileID = 2\r\n\
\t\tSInt64 m_PathID = 99\r\n\
\tstring m_Name = \"Hero\"\r\n\
\tint score = 123\r\n"
        );
        fs::remove_dir_all(output).unwrap();

        let limited_output = unique_temp_directory("unity-rs-dump-text-limit");
        let report = export_collection(
            &collection,
            &limited_output,
            ExportOptions {
                mode: ExportMode::DumpText,
                maximum_type_tree_dump_bytes: 8,
                ..ExportOptions::default()
            },
        )
        .unwrap();
        assert!(report.exported.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].error.contains("TypeTree dump exceeds"));
        assert_eq!(
            fs::read_dir(limited_output.join("0000_dump.assets"))
                .unwrap()
                .count(),
            0
        );
        fs::remove_dir_all(limited_output).unwrap();
    }

    #[test]
    fn reports_missing_mono_behaviour_schema_without_raw_fallback() {
        let collection = AssetCollection::load(
            "stripped.assets",
            Region::from_bytes(synthetic_v22_mono_behaviour(false)),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-mono-stripped");

        let report = export_collection(&collection, &output, ExportOptions::default()).unwrap();

        assert!(report.exported.is_empty());
        // Declined, not broken: the schema lives in a managed assembly this
        // implementation does not load, which is a statement about the reader
        // rather than about the file.
        assert!(report.failures.is_empty(), "{:?}", report.failures);
        assert_eq!(report.unsupported.len(), 1);
        assert_eq!(report.unsupported[0].class_id, 114);
        assert!(report.unsupported[0].error.contains("managed assembly"));
        assert!(report.unsupported[0].error.contains("dummy-DLL schema"));
        let group = output.join("0000_stripped.assets");
        assert_eq!(fs::read_dir(group).unwrap().count(), 0);

        fs::remove_dir_all(output).unwrap();
    }

    #[test]
    fn enforces_mono_behaviour_export_json_limit() {
        let collection = AssetCollection::load(
            "behaviour.assets",
            Region::from_bytes(synthetic_v22_mono_behaviour(true)),
        )
        .unwrap();
        let output = unique_temp_directory("unity-rs-mono-limit");
        let options = ExportOptions {
            maximum_monobehaviour_json_bytes: 8,
            ..ExportOptions::default()
        };

        let report = export_collection(&collection, &output, options).unwrap();

        assert!(report.exported.is_empty());
        assert_eq!(report.failures.len(), 1);
        assert!(report.failures[0].error.contains("JSON exceeds"));
        fs::remove_dir_all(output).unwrap();
    }

    fn unique_temp_directory(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("{label}-{unique}"))
    }

    fn png_first_pixel(png: &[u8]) -> [u8; 4] {
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let mut cursor = 8;
        let mut idat = Vec::new();
        while cursor < png.len() {
            let length = usize::try_from(u32::from_be_bytes(
                png[cursor..cursor + 4].try_into().unwrap(),
            ))
            .unwrap();
            let kind = &png[cursor + 4..cursor + 8];
            let data_start = cursor + 8;
            let data_end = data_start + length;
            if kind == b"IDAT" {
                idat.extend_from_slice(&png[data_start..data_end]);
            }
            cursor = data_end + 4;
        }
        let mut scanlines = Vec::new();
        ZlibDecoder::new(idat.as_slice())
            .read_to_end(&mut scanlines)
            .unwrap();
        // The first pixel of the first scanline equals its raw bytes under
        // every standard filter (all neighbors are zero there), so accepting
        // any valid filter type keeps this helper usable for filtered
        // streams too.
        assert!(scanlines[0] <= 4, "invalid PNG filter {}", scanlines[0]);
        scanlines[1..5].try_into().unwrap()
    }

    fn webp_first_pixel(webp: &[u8]) -> [u8; 4] {
        let mut decoder = WebPDecoder::new(Cursor::new(webp)).unwrap();
        let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
        decoder.read_image(&mut pixels).unwrap();
        pixels[..4].try_into().unwrap()
    }

    const fn bgra_to_rgba(pixel: [u8; 4]) -> [u8; 4] {
        [pixel[2], pixel[1], pixel[0], pixel[3]]
    }

    #[derive(Clone, Copy)]
    struct TestNode {
        type_name: &'static str,
        field_name: &'static str,
        level: u8,
        align: bool,
    }

    fn synthetic_v22_mono_behaviour(include_tree: bool) -> Vec<u8> {
        synthetic_v22_embedded_tree_with_option(114, include_tree)
    }

    fn synthetic_v22_embedded_tree(class_id: i32) -> Vec<u8> {
        synthetic_v22_embedded_tree_with_option(class_id, true)
    }

    fn synthetic_v22_embedded_tree_with_option(class_id: i32, include_tree: bool) -> Vec<u8> {
        let mut object = Vec::new();
        push_i32_le(&mut object, 0);
        object.extend_from_slice(&41_i64.to_le_bytes());
        object.push(1);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 2);
        object.extend_from_slice(&99_i64.to_le_bytes());
        push_i32_le(&mut object, 4);
        object.extend_from_slice(b"Hero");
        push_i32_le(&mut object, 123);

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, 13);
        metadata.push(u8::from(include_tree));
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, class_id);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0x11; 16]);
        if class_id == 114 {
            metadata.extend_from_slice(&[0x22; 16]);
        }
        if include_tree {
            push_blob_tree(&mut metadata, &mono_behaviour_tree());
            push_i32_le(&mut metadata, 0);
        }
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        metadata.extend_from_slice(&7_i64.to_le_bytes());
        metadata.extend_from_slice(&0_i64.to_le_bytes());
        metadata.extend_from_slice(&u32::try_from(object.len()).unwrap().to_le_bytes());
        push_i32_le(&mut metadata, 0);
        for _ in 0..3 {
            push_i32_le(&mut metadata, 0);
        }
        metadata.push(0);

        finish_v22_asset(&metadata, &object)
    }

    fn mono_behaviour_tree() -> Vec<TestNode> {
        vec![
            test_node("MonoBehaviour", "Base", 0, false),
            test_node("PPtr<GameObject>", "m_GameObject", 1, false),
            test_node("int", "m_FileID", 2, false),
            test_node("SInt64", "m_PathID", 2, false),
            test_node("UInt8", "m_Enabled", 1, true),
            test_node("PPtr<MonoScript>", "m_Script", 1, false),
            test_node("int", "m_FileID", 2, false),
            test_node("SInt64", "m_PathID", 2, false),
            test_node("string", "m_Name", 1, false),
            test_node("Array", "Array", 2, true),
            test_node("int", "size", 3, false),
            test_node("char", "data", 3, false),
            test_node("int", "score", 1, false),
        ]
    }

    const fn test_node(
        type_name: &'static str,
        field_name: &'static str,
        level: u8,
        align: bool,
    ) -> TestNode {
        TestNode {
            type_name,
            field_name,
            level,
            align,
        }
    }

    fn push_blob_tree(output: &mut Vec<u8>, nodes: &[TestNode]) {
        let mut strings = Vec::new();
        let mut offsets = Vec::new();
        for node in nodes {
            let type_offset = u32::try_from(strings.len()).unwrap();
            strings.extend_from_slice(node.type_name.as_bytes());
            strings.push(0);
            let name_offset = u32::try_from(strings.len()).unwrap();
            strings.extend_from_slice(node.field_name.as_bytes());
            strings.push(0);
            offsets.push((type_offset, name_offset));
        }

        push_i32_le(output, i32::try_from(nodes.len()).unwrap());
        push_i32_le(output, i32::try_from(strings.len()).unwrap());
        for (index, (node, (type_offset, name_offset))) in nodes.iter().zip(offsets).enumerate() {
            output.extend_from_slice(&1_u16.to_le_bytes());
            output.push(node.level);
            output.push(0);
            output.extend_from_slice(&type_offset.to_le_bytes());
            output.extend_from_slice(&name_offset.to_le_bytes());
            output.extend_from_slice(&(-1_i32).to_le_bytes());
            output.extend_from_slice(&i32::try_from(index).unwrap().to_le_bytes());
            output.extend_from_slice(&(if node.align { 0x4000_i32 } else { 0 }).to_le_bytes());
            output.extend_from_slice(&0_u64.to_le_bytes());
        }
        output.extend_from_slice(&strings);
    }

    #[allow(clippy::too_many_lines)]
    fn synthetic_v22_mesh() -> Vec<u8> {
        let mut object = Vec::new();
        push_aligned_string(&mut object, "tri:mesh");
        push_i32_le(&mut object, 1);
        push_u32_le(&mut object, 0);
        push_u32_le(&mut object, 3);
        push_i32_le(&mut object, 0);
        push_u32_le(&mut object, 0);
        push_u32_le(&mut object, 0);
        push_u32_le(&mut object, 3);
        object.extend_from_slice(&[0_u8; 24]);

        for _ in 0..4 {
            push_i32_le(&mut object, 0);
        }
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_u32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);

        object.extend_from_slice(&[0, 1, 0, 0]);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 6);
        object.extend_from_slice(&0_u16.to_le_bytes());
        object.extend_from_slice(&1_u16.to_le_bytes());
        object.extend_from_slice(&2_u16.to_le_bytes());
        align_vec(&mut object, 4);

        push_u32_le(&mut object, 3);
        push_i32_le(&mut object, 1);
        object.extend_from_slice(&[0, 0, 0, 3]);
        let mut vertex_data = Vec::new();
        for vertex in [[1_f32, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]] {
            for component in vertex {
                vertex_data.extend_from_slice(&component.to_le_bytes());
            }
        }
        vertex_data.resize(48, 0);
        push_i32_le(&mut object, i32::try_from(vertex_data.len()).unwrap());
        object.extend_from_slice(&vertex_data);
        align_vec(&mut object, 4);

        for _ in 0..4 {
            push_empty_packed_float(&mut object);
        }
        for _ in 0..3 {
            push_empty_packed_int(&mut object);
        }
        push_empty_packed_float(&mut object);
        for _ in 0..2 {
            push_empty_packed_int(&mut object);
        }
        push_u32_le(&mut object, 0);

        object.extend_from_slice(&[0_u8; 24]);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        object.extend_from_slice(&[0_u8; 8]);
        align_vec(&mut object, 4);
        object.extend_from_slice(&0_i64.to_le_bytes());
        push_u32_le(&mut object, 0);
        push_i32_le(&mut object, 0);

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, 13);
        metadata.push(0);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 43);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0_u8; 16]);
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        metadata.extend_from_slice(&7_i64.to_le_bytes());
        metadata.extend_from_slice(&0_i64.to_le_bytes());
        metadata.extend_from_slice(&u32::try_from(object.len()).unwrap().to_le_bytes());
        push_i32_le(&mut metadata, 0);
        for _ in 0..3 {
            push_i32_le(&mut metadata, 0);
        }
        metadata.push(0);

        finish_v22_asset(&metadata, &object)
    }

    fn push_aligned_string(output: &mut Vec<u8>, value: &str) {
        push_i32_le(output, i32::try_from(value.len()).unwrap());
        output.extend_from_slice(value.as_bytes());
        if !value.is_empty() {
            align_vec(output, 4);
        }
    }

    fn push_empty_packed_float(output: &mut Vec<u8>) {
        push_u32_le(output, 0);
        output.extend_from_slice(&0_f32.to_le_bytes());
        output.extend_from_slice(&0_f32.to_le_bytes());
        push_i32_le(output, 0);
        align_vec(output, 4);
        output.push(0);
        align_vec(output, 4);
    }

    fn push_empty_packed_int(output: &mut Vec<u8>) {
        push_u32_le(output, 0);
        push_i32_le(output, 0);
        align_vec(output, 4);
        output.push(0);
        align_vec(output, 4);
    }

    fn synthetic_v22_text_asset() -> Vec<u8> {
        let mut object = Vec::new();
        push_i32_le(&mut object, 8);
        object.extend_from_slice(b"demo.lua");
        push_i32_le(&mut object, 7);
        object.extend_from_slice(b"payload");

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, 13);
        metadata.push(0);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 49);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0_u8; 16]);
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        metadata.extend_from_slice(&7_i64.to_le_bytes());
        metadata.extend_from_slice(&0_i64.to_le_bytes());
        metadata.extend_from_slice(&u32::try_from(object.len()).unwrap().to_le_bytes());
        push_i32_le(&mut metadata, 0);
        for _ in 0..3 {
            push_i32_le(&mut metadata, 0);
        }
        metadata.push(0);

        finish_v22_asset(&metadata, &object)
    }

    fn synthetic_v22_texture_array() -> Vec<u8> {
        let mut object = Vec::new();
        push_aligned_string(&mut object, "layers");
        push_i32_le(&mut object, 0);
        object.extend_from_slice(&[0, 0]);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 4);
        push_i32_le(&mut object, 1);
        push_i32_le(&mut object, 2);
        push_i32_le(&mut object, 2);
        push_i32_le(&mut object, 1);
        push_u32_le(&mut object, 16);
        object.extend_from_slice(&[0_u8; 24]);
        push_i32_le(&mut object, 7);
        object.push(1);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 16);
        object.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 11, 12, 13, 14, 15, 16, 17, 18]);

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, 13);
        metadata.push(0);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 187);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0_u8; 16]);
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        metadata.extend_from_slice(&7_i64.to_le_bytes());
        metadata.extend_from_slice(&0_i64.to_le_bytes());
        metadata.extend_from_slice(&u32::try_from(object.len()).unwrap().to_le_bytes());
        push_i32_le(&mut metadata, 0);
        for _ in 0..3 {
            push_i32_le(&mut metadata, 0);
        }
        metadata.push(0);

        finish_v22_asset(&metadata, &object)
    }

    fn synthetic_v22_texture2d() -> Vec<u8> {
        let mut object = Vec::new();
        push_aligned_string(&mut object, "image");
        push_i32_le(&mut object, 0);
        object.extend_from_slice(&[0, 0]);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 2);
        push_i32_le(&mut object, 2);
        push_u32_le(&mut object, 16);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 4);
        push_i32_le(&mut object, 1);
        object.extend_from_slice(&[0, 0, 0]);
        align_vec(&mut object, 4);
        push_aligned_string(&mut object, "");
        object.push(0);
        align_vec(&mut object, 4);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 1);
        push_i32_le(&mut object, 2);
        object.extend_from_slice(&[0_u8; 24]);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 0);
        push_i32_le(&mut object, 16);
        object.extend_from_slice(&[
            255, 0, 0, 1, 0, 255, 0, 2, // decoded bottom row
            0, 0, 255, 3, 255, 255, 255, 4, // decoded top row
        ]);

        let mut metadata = Vec::new();
        metadata.extend_from_slice(b"2022.3.62f1\0");
        push_i32_le(&mut metadata, 13);
        metadata.push(0);
        push_i32_le(&mut metadata, 1);
        push_i32_le(&mut metadata, 28);
        metadata.push(0);
        metadata.extend_from_slice(&(-1_i16).to_le_bytes());
        metadata.extend_from_slice(&[0_u8; 16]);
        push_i32_le(&mut metadata, 1);
        align_vec_with_base(&mut metadata, 48, 4);
        metadata.extend_from_slice(&7_i64.to_le_bytes());
        metadata.extend_from_slice(&0_i64.to_le_bytes());
        metadata.extend_from_slice(&u32::try_from(object.len()).unwrap().to_le_bytes());
        push_i32_le(&mut metadata, 0);
        for _ in 0..3 {
            push_i32_le(&mut metadata, 0);
        }
        metadata.push(0);

        finish_v22_asset(&metadata, &object)
    }

    fn finish_v22_asset(metadata: &[u8], object: &[u8]) -> Vec<u8> {
        let metadata_size = u32::try_from(metadata.len()).unwrap();
        let metadata_end = 48_u64 + u64::from(metadata_size);
        let data_offset = metadata_end.div_ceil(16) * 16;
        let file_size = data_offset + u64::try_from(object.len()).unwrap();
        let mut bytes = vec![0_u8; 48];
        bytes[8..12].copy_from_slice(&22_u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&metadata_size.to_be_bytes());
        bytes[24..32].copy_from_slice(&i64::try_from(file_size).unwrap().to_be_bytes());
        bytes[32..40].copy_from_slice(&i64::try_from(data_offset).unwrap().to_be_bytes());
        bytes.extend_from_slice(metadata);
        bytes.resize(usize::try_from(data_offset).unwrap(), 0);
        bytes.extend_from_slice(object);
        bytes
    }

    fn push_i32_le(output: &mut Vec<u8>, value: i32) {
        output.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32_le(output: &mut Vec<u8>, value: u32) {
        output.extend_from_slice(&value.to_le_bytes());
    }

    fn read_i32_le(input: &[u8], offset: usize) -> i32 {
        i32::from_le_bytes(input[offset..offset + 4].try_into().unwrap())
    }

    fn read_i64_le(input: &[u8], offset: usize) -> i64 {
        i64::from_le_bytes(input[offset..offset + 8].try_into().unwrap())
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
