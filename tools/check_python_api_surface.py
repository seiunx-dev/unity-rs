#!/usr/bin/env python3
"""Require every public ``UnityRs`` member in the stub to be type-consumed.

The installed-wheel gate proves that the PyO3 runtime and ``.pyi`` agree.  This
source-level gate closes the other direction: every method and property that we
publish must also appear in the strict Python 3.9 mypy consumer.  Otherwise an
API can be present on both runtime and stub while its annotation is never used
by an ordinary caller.
"""

from __future__ import annotations

import ast
import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
STUB = ROOT / "crates/unity-rs-python/python/unity_rs/__init__.pyi"
CONSUMER = ROOT / "crates/unity-rs-python/tests/typecheck_api.py"
CORE_STUDIO = ROOT / "crates/unity-rs-core/src/studio.rs"
CORE_AUDIT_SOURCE = ROOT / "crates/unity-rs-core/src/unityfs_audit.rs"
CORE_BUNDLE_SOURCE = ROOT / "crates/unity-rs-core/src/bundle.rs"
CORE_SNAPSHOT_SOURCE = ROOT / "crates/unity-rs-core/src/loader/unityfs_snapshot.rs"
CORE_LIB_SOURCE = ROOT / "crates/unity-rs-core/src/lib.rs"
CORE_LOADER_SOURCE = ROOT / "crates/unity-rs-core/src/loader.rs"
PYTHON_BINDING = ROOT / "crates/unity-rs-python/src/lib.rs"
PYTHON_SNAPSHOT_BINDING = ROOT / "crates/unity-rs-python/src/unityfs_snapshot.rs"

PY_READ_RESOURCE = "UnityRs.read_resource"
PY_READ_RAW = "UnityRs.read_raw"
PY_READ_FBX = "UnityRs.read_fbx"
PY_READ_FBX_BINARY = "UnityRs.read_fbx_binary"
PY_READ_GAME_OBJECT_FBX = "UnityRs.read_game_object_fbx"
PY_READ_LIVE2D_PACKAGES = "UnityRs.read_live2d_packages"
PY_DETACH = "py.detach"
PY_BINARY_MATERIALIZATION = "materialize_binary_asset(asset, maximum_bytes)"

# Every public high-level Rust method must either name the Python symbol that
# represents it or be listed in INTENTIONAL_RUST_ONLY with a concrete ownership
# reason.  Several Rust streaming ``write_*`` methods intentionally map to one
# bounded Python byte-returning method; this table audits capabilities, not a
# spelling convention.
CORE_TO_PYTHON = {
    "Studio.open": "UnityRs.__new__",
    "Studio.open_with_options": "UnityRs.__new__",
    "Studio.open_region": "UnityRs.from_bytes",
    "Studio.open_region_with_options": "UnityRs.from_bytes",
    "Studio.open_regions": "UnityRs.from_memory_files",
    "Studio.open_regions_with_options": "UnityRs.from_memory_files",
    "Studio.file_count": "UnityRs.file_count",
    "Studio.object_count": "UnityRs.object_count",
    "Studio.resource_count": "UnityRs.resource_count",
    "Studio.load_diagnostics": "UnityRs.load_diagnostic_page",
    "Studio.sprite_page_cache_stats": "UnityRs.sprite_page_cache_stats",
    "Studio.files": "UnityRs.files",
    "Studio.file": "UnityRs.file_page",
    "Studio.resources": "UnityRs.resources",
    "Studio.resource": PY_READ_RESOURCE,
    "Studio.resource_by_path": "UnityRs.read_resource_by_path",
    "Studio.objects": "UnityRs.objects",
    "Studio.object": PY_READ_RAW,
    "Studio.scene_hierarchy": "UnityRs.scene",
    "Studio.export": "UnityRs.export",
    "Studio.extract": "extract",
    "Studio.write_static_fbx": "UnityRs.read_static_fbx",
    "Studio.read_static_fbx": "UnityRs.read_static_fbx",
    "Studio.write_fbx": PY_READ_FBX,
    "Studio.write_fbx_with_acl_decoder": PY_READ_FBX,
    "Studio.write_static_fbx_binary": "UnityRs.read_static_fbx_binary",
    "Studio.read_static_fbx_binary": "UnityRs.read_static_fbx_binary",
    "Studio.write_fbx_binary": PY_READ_FBX_BINARY,
    "Studio.write_fbx_binary_with_acl_decoder": PY_READ_FBX_BINARY,
    "Studio.read_fbx_binary": PY_READ_FBX_BINARY,
    "Studio.read_fbx_binary_with_acl_decoder": PY_READ_FBX_BINARY,
    "Studio.write_fbx_with_textures": "UnityRs.read_fbx_with_textures",
    "Studio.read_model_obj": "UnityRs.read_model_obj",
    "Studio.read_fbx": PY_READ_FBX,
    "Studio.read_fbx_with_acl_decoder": PY_READ_FBX,
    "Studio.split_object_fbx_candidates": "UnityRs.split_object_fbx_candidates",
    "Studio.animator_fbx_candidates": "UnityRs.animator_fbx_candidates",
    "Studio.write_game_object_fbx": PY_READ_GAME_OBJECT_FBX,
    "Studio.write_game_object_fbx_with_acl_decoder": PY_READ_GAME_OBJECT_FBX,
    "Studio.read_game_object_fbx": PY_READ_GAME_OBJECT_FBX,
    "Studio.read_game_object_fbx_with_acl_decoder": PY_READ_GAME_OBJECT_FBX,
    "Studio.live2d_packages": PY_READ_LIVE2D_PACKAGES,
    "Studio.live2d_packages_with_schema_provider": PY_READ_LIVE2D_PACKAGES,
    "Studio.live2d_packages_with_adapters": PY_READ_LIVE2D_PACKAGES,
    "Studio.read_live2d_packages": PY_READ_LIVE2D_PACKAGES,
    "Studio.read_live2d_packages_with_schema_provider": PY_READ_LIVE2D_PACKAGES,
    "Studio.read_live2d_packages_with_adapters": PY_READ_LIVE2D_PACKAGES,
    "StudioFile.index": "FileInfo.index",
    "StudioFile.path": "FileInfo.path",
    "StudioFile.unity_version": "FileInfo.unity_version",
    "StudioFile.object_count": "FileInfo.object_count",
    "StudioFile.externals": "UnityRs.file_external_page",
    "StudioResource.index": "ResourceInfo.index",
    "StudioResource.path": "ResourceInfo.path",
    "StudioResource.byte_size": "ResourceInfo.byte_size",
    "StudioResource.write": PY_READ_RESOURCE,
    "StudioResource.write_range": "UnityRs.read_resource_range",
    "StudioResource.read": PY_READ_RESOURCE,
    "StudioResource.read_range": "UnityRs.read_resource_range",
    "StudioObject.file_index": "ObjectInfo.file_index",
    "StudioObject.object_index": "ObjectInfo.object_index",
    "StudioObject.source_path": "ObjectInfo.source_path",
    "StudioObject.path_id": "ObjectInfo.path_id",
    "StudioObject.class_id": "ObjectInfo.class_id",
    "StudioObject.byte_size": "ObjectInfo.byte_size",
    "StudioObject.name": "ObjectInfo.name",
    "StudioObject.container": "ObjectInfo.container",
    "StudioObject.write_raw": PY_READ_RAW,
    "StudioObject.read_raw": PY_READ_RAW,
    "StudioObject.read_text_bytes": "UnityRs.read_text",
    "StudioObject.read_shader_text": "UnityRs.read_shader",
    "StudioObject.read_shader_text_with_limits": "UnityRs.read_shader",
    "StudioObject.write_mesh_obj": "UnityRs.read_mesh_obj",
    "StudioObject.read_mesh_obj": "UnityRs.read_mesh_obj",
    "StudioObject.read_mesh": "UnityRs.read_mesh",
    "StudioObject.read_animation_clip": "UnityRs.read_animation_clip",
    "StudioObject.read_legacy_animation": "UnityRs.read_legacy_animation",
    "StudioObject.read_animator_override_controller": (
        "UnityRs.read_animator_override_controller"
    ),
    "StudioObject.read_asset_bundle": "UnityRs.read_asset_bundle",
    "StudioObject.read_resource_manager": "UnityRs.read_resource_manager",
    "StudioObject.read_preload_data": "UnityRs.read_preload_data",
    "StudioObject.read_animator_controller": "UnityRs.read_animator_controller",
    "StudioObject.read_avatar": "UnityRs.read_avatar",
    "StudioObject.read_audio_clip": "UnityRs.read_audio_clip",
    "StudioObject.read_font": "UnityRs.read_font",
    "StudioObject.read_movie_texture": "UnityRs.read_movie_texture",
    "StudioObject.read_video_clip": "UnityRs.read_video_clip",
    "StudioObject.read_material": "UnityRs.read_material",
    "StudioObject.read_mono_script": "UnityRs.read_mono_script",
    "StudioObject.read_type_tree_json": "UnityRs.read_type_tree_json",
    "StudioObject.write_type_tree_dump": "UnityRs.read_type_tree_dump",
    "StudioObject.read_type_tree_dump": "UnityRs.read_type_tree_dump",
    "StudioObject.read_mono_behaviour_json": "UnityRs.read_mono_behaviour_json",
    "StudioObject.decode_texture_mip": "UnityRs.read_texture",
    "StudioObject.decode_texture_array_mip0": "UnityRs.read_texture_array",
    "StudioObject.read_sprite_atlas": "UnityRs.read_sprite_atlas",
    "StudioObject.read_sprite": "UnityRs.read_sprite_metadata",
    "StudioObject.decode_sprite": "UnityRs.read_sprite",
    "StudioObject.read_build_settings": "UnityRs.read_build_settings",
    "StudioObject.read_player_settings": "UnityRs.read_player_settings",
    "StudioObject.read_cubism_expression": "UnityRs.read_cubism_expression",
    "StudioObject.read_cubism_pose_part": "UnityRs.read_cubism_pose_part",
    "StudioObject.read_cubism_display_info": "UnityRs.read_cubism_display_info",
    "StudioObject.read_cubism_physics": "UnityRs.read_cubism_physics",
    "StudioObject.read_cubism_fade_motion": "UnityRs.read_cubism_fade_motion",
    "StudioObject.read_cubism_clip_motion": "UnityRs.read_cubism_clip_motion",
    "StudioObject.read_cubism_clip_motion_with_acl_decoder": (
        "UnityRs.read_cubism_acl_clip_motion"
    ),
}

INTENTIONAL_RUST_ONLY = {
    "Studio.from_collection": "accepts the low-level Rust AssetCollection type",
    "Studio.collection": "borrows the low-level Rust AssetCollection type",
    "Studio.into_collection": "moves the low-level Rust AssetCollection type",
    "Studio.object_by_index": (
        "returns a borrowed Rust StudioObject; Python exposes object_index as "
        "metadata but reads use the managed-compatible file/path key"
    ),
}

# The opt-in evidence report is a Rust-only Core diagnostic. Binding it before
# an application schema and explicit non-completeness handling are reviewed
# would create cross-language copies and encourage callers to treat its rows as
# asset or clip coverage.
CORE_AUDIT_RUST_ONLY_DISPOSITION = {
    "unityfs_audit::audit_unityfs_v8_snapshot": (
        "owned-snapshot forensic observation only; intentionally not wired to Python"
    ),
    "unityfs_audit::UnityFsAuditLimits": "Rust-only bounded observer configuration",
    "unityfs_audit::AuditByteDomain": "Rust-only observation coordinate metadata",
    "unityfs_audit::AuditReasonCode": "Rust-only explicit unknown and error classifications",
    "unityfs_audit::AuditFinding": "Rust-only bounded evidence report rows",
    "unityfs_audit::AuditObjectIdentity": "Rust-only serialized object-table observations",
    "unityfs_audit::SerializedV22Observation": "Rust-only v22 candidate observations",
    "unityfs_audit::UnityFsAuditReport": "Rust-only report with no completeness assertion",
}
CORE_AUDIT_BUNDLE_RUST_ONLY_DISPOSITION = {
    "bundle::BlocksInfoObservation": "Rust-only exact known-field consumption observation",
}

# The bounded owned-snapshot loader is bound to Python as ``UnityFsSnapshot``.
# The binding forwards the caller's expected digest and budget to the Core
# loader, returns the loader's own entry mapping and usage, and builds
# ``UnityFsSnapshot.studio`` from a clone of the very collection that mapping
# describes. The mapping describes one immutable collection by position and
# explicitly does not prove resource, external or AnimationClip coverage, so
# the stub says so and the class has no mutator. Associated items are keyed by
# their owning type, so a same-name item on another type needs its own row.
# Every row names the Python symbol that carries the Core capability; the
# stub must declare it. The Node binding classifies the same Core items as
# Rust-only in its own table.
CORE_SNAPSHOT_TO_PYTHON = {
    "unityfs_snapshot::UnityFsRuntimeBudget": "UnityFsSnapshot.budget",
    "unityfs_snapshot::UnityFsRuntimeOptions": "UnityFsSnapshot.load",
    "unityfs_snapshot::UnityFsBudgetCategory": "UnityFsSnapshot.load",
    "unityfs_snapshot::UnityFsUnsupportedInput": "UnityFsSnapshot.load",
    "unityfs_snapshot::UnityFsSnapshotError": "UnityFsSnapshot.load",
    "unityfs_snapshot::UnityFsEntryDisposition": "UnityFsSnapshot.entries",
    "unityfs_snapshot::UnityFsLoadedEntry": "UnityFsLoadedEntry",
    "unityfs_snapshot::UnityFsRuntimeUsage": "UnityFsSnapshot.usage",
    "unityfs_snapshot::UnityFsSnapshotLoad": "UnityFsSnapshot",
    "unityfs_snapshot::AssetCollection::load_unityfs_v8_snapshot": "UnityFsSnapshot.load",
    "unityfs_snapshot::UnityFsSnapshotLoad::collection": "UnityFsSnapshot.studio",
    "unityfs_snapshot::UnityFsSnapshotLoad::entries": "UnityFsSnapshot.entries",
    "unityfs_snapshot::UnityFsSnapshotLoad::file_index_for_entry": (
        "UnityFsSnapshot.file_index_for_entry"
    ),
    "unityfs_snapshot::UnityFsSnapshotLoad::entry_ordinal_for_file": (
        "UnityFsSnapshot.entry_ordinal_for_file"
    ),
    "unityfs_snapshot::UnityFsSnapshotLoad::snapshot_sha256": "UnityFsSnapshot.sha256",
    "unityfs_snapshot::UnityFsSnapshotLoad::snapshot_bytes": "UnityFsSnapshot.size",
    "unityfs_snapshot::UnityFsSnapshotLoad::usage": "UnityFsSnapshot.usage",
}
CORE_SNAPSHOT_DISPOSITION = {
    key: f"Python: {symbol}" for key, symbol in CORE_SNAPSHOT_TO_PYTHON.items()
}

# The only receivers in the Python crate that take ``&mut self``: three lazy
# iterators advance their own cursor, and the bounded output sink appends to
# its own buffer. Every other class is frozen, so no Python-reachable method
# mutates a loaded collection or the snapshot mapping describing it.
# The classes allowed to be non-frozen: exactly the three iterators.
UNFROZEN_PYCLASSES = {"FileIterator", "ObjectIterator", "ResourceIterator"}

# Interior mutability the snapshot module must not use: a frozen class that
# hides a ``Mutex`` or ``Cell`` is still mutable from Python.
SNAPSHOT_INTERIOR_MUTABILITY = re.compile(
    r"\b(?:Mutex|RwLock|RefCell|Cell|OnceCell|OnceLock|Atomic\w+|UnsafeCell)\b"
)

MUTABLE_RECEIVERS = {
    "PyFileIterator::__next__",
    "PyObjectIterator::__next__",
    "PyResourceIterator::__next__",
    "BoundedPythonOutput::write",
    "BoundedPythonOutput::flush",
}

CORE_IMPL_RANGES = (
    ("Studio", "impl Studio {", "/// Borrowed metadata for one discovered serialized file."),
    ("StudioFile", "impl StudioFile<'_> {", "/// Borrowed, source-bound access"),
    ("StudioResource", "impl StudioResource<'_> {", "/// Borrowed handle to one real"),
    ("StudioObject", "impl StudioObject<'_> {", "#[cfg(test)]"),
)


class AuditError(ValueError):
    """The stub is not completely exercised by the strict consumer."""


def rust_braced_block(source: str, marker: str) -> str:
    """Return one Rust block starting at the first brace after ``marker``."""
    marker_offset = source.find(marker)
    if marker_offset < 0:
        raise AuditError(f"Python binding does not contain {marker!r}")
    opening = source.find("{", marker_offset + len(marker))
    if opening < 0:
        raise AuditError(f"Python binding has no body after {marker!r}")
    depth = 0
    for offset in range(opening, len(source)):
        character = source[offset]
        if character == "{":
            depth += 1
        elif character == "}":
            depth -= 1
            if depth == 0:
                return source[opening + 1 : offset]
    raise AuditError(f"Python binding has an unterminated body after {marker!r}")


def rust_parenthesized_call(source: str, marker: str) -> str:
    """Return one Rust call body, ignoring parentheses inside strings."""
    marker_offset = source.find(marker)
    if marker_offset < 0:
        raise AuditError(f"Python binding does not contain {marker!r}")
    opening = source.find("(", marker_offset + len(marker))
    if opening < 0:
        raise AuditError(f"Python binding has no call after {marker!r}")
    depth = 0
    in_string = False
    escaped = False
    for offset in range(opening, len(source)):
        character = source[offset]
        in_string, escaped, handled = rust_string_state(
            character, in_string, escaped
        )
        if handled:
            continue
        if character == "(":
            depth += 1
        elif character == ")":
            depth -= 1
            if depth == 0:
                return source[opening + 1 : offset]
    raise AuditError(f"Python binding has an unterminated call after {marker!r}")


def rust_string_state(
    character: str, in_string: bool, escaped: bool
) -> tuple[bool, bool, bool]:
    """Advance the minimal Rust string state used by source audits."""
    if not in_string:
        starts_string = character == '"'
        return starts_string, False, starts_string
    if escaped:
        return True, False, True
    if character == "\\":
        return True, True, True
    if character == '"':
        return False, False, True
    return True, False, True


def validate_texture_gil_boundary(source: str) -> None:
    """Keep texture row conversion inside the GIL-detached Rust closure."""
    expectations = (
        ("fn read_texture(", "DisplayRowPyImage::from_decoded(image)"),
        ("fn read_texture_array(", "DisplayRowPyImages::from_decoded(images)"),
    )
    for method_marker, conversion in expectations:
        method = rust_braced_block(source, method_marker)
        detach_offset = method.find(PY_DETACH)
        if detach_offset < 0:
            raise AuditError(f"{method_marker[:-1]} does not release the GIL")
        detached = rust_braced_block(method[detach_offset:], PY_DETACH)
        if conversion not in detached:
            raise AuditError(
                f"{method_marker[:-1]} performs display-row conversion outside py.detach"
            )
        if "flip_rgba_rows" in method:
            raise AuditError(
                f"{method_marker[:-1]} directly flips rows while the GIL may be held"
            )


def validate_sprite_atlas_gil_boundary(source: str) -> None:
    """Keep input-amplifiable SpriteAtlas table projection outside the GIL."""
    method_marker = "fn read_sprite_atlas("
    method = rust_braced_block(source, method_marker)
    detach_offset = method.find(PY_DETACH)
    if detach_offset < 0:
        raise AuditError("read_sprite_atlas does not release the GIL")
    detached = rust_braced_block(method[detach_offset:], PY_DETACH)
    preparation = "prepare_sprite_atlas(atlas)"
    if preparation not in detached:
        raise AuditError(
            "read_sprite_atlas performs metadata projection outside py.detach"
        )
    wrapping = "python_sprite_atlas(py, atlas)"
    if wrapping not in method or wrapping in detached:
        raise AuditError(
            "read_sprite_atlas does not keep Python object wrapping after py.detach"
        )


PAYLOAD_GIL_EXPECTATIONS = (
    ("fn read_audio_clip(", "materialize_audio_clip(audio, format, maximum_bytes)"),
    ("fn read_font(", PY_BINARY_MATERIALIZATION),
    ("fn read_movie_texture(", PY_BINARY_MATERIALIZATION),
    ("fn read_video_clip(", PY_BINARY_MATERIALIZATION),
)


def validate_image_encode_gil_boundary(source: str) -> None:
    """Keep pixel-proportional image encoding inside the detached closure."""
    method = rust_braced_block(source, "fn encode<")
    detach_offset = method.find(PY_DETACH)
    if detach_offset < 0:
        raise AuditError("RgbaImage.encode does not release the GIL")
    detached = rust_braced_block(method[detach_offset:], PY_DETACH)
    if "encode_rgba_image(" not in detached:
        raise AuditError("RgbaImage.encode encodes pixels outside py.detach")


def validate_payload_gil_boundary(source: str) -> None:
    """Keep source-bound byte materialization inside the detached closure."""
    for method_marker, materialization in PAYLOAD_GIL_EXPECTATIONS:
        method = rust_braced_block(source, method_marker)
        detach_offset = method.find(PY_DETACH)
        if detach_offset < 0:
            raise AuditError(f"{method_marker[:-1]} does not release the GIL")
        detached = rust_braced_block(method[detach_offset:], PY_DETACH)
        if materialization not in detached:
            raise AuditError(
                f"{method_marker[:-1]} materializes its payload outside py.detach"
            )


CUBISM_JSON_GIL_EXPECTATIONS = (
    ("fn read_cubism_expression(", "prepare_cubism_expression("),
    ("fn read_cubism_physics(", "python_cubism_physics("),
    ("fn read_cubism_fade_motion(", "python_cubism_fade_motion("),
    ("fn read_cubism_clip_motion(", "python_cubism_clip_motion("),
    ("fn read_cubism_acl_clip_motion(", "python_cubism_clip_motion("),
)


def validate_cubism_json_gil_boundary(source: str) -> None:
    """Keep bounded Cubism JSON production inside the detached closure."""
    for method_marker, preparation in CUBISM_JSON_GIL_EXPECTATIONS:
        method = rust_braced_block(source, method_marker)
        detach_offset = method.find(PY_DETACH)
        if detach_offset < 0:
            raise AuditError(f"{method_marker[:-1]} does not release the GIL")
        detached = rust_braced_block(method[detach_offset:], PY_DETACH)
        if preparation not in detached:
            raise AuditError(
                f"{method_marker[:-1]} materializes Cubism JSON outside py.detach"
            )


METADATA_PROJECTION_GIL_EXPECTATIONS = (
    ("fn read_legacy_animation(", "prepare_legacy_animation("),
    (
        "fn read_animator_override_controller(",
        "prepare_animator_override_controller(",
    ),
    ("fn read_asset_bundle(", "prepare_asset_bundle("),
    ("fn read_resource_manager(", "prepare_resource_manager("),
    ("fn read_preload_data(", "prepare_preload_data("),
    ("fn read_animator_controller(", "prepare_animator_controller("),
    ("fn read_avatar(", "prepare_avatar("),
    ("fn read_mesh(", "prepare_mesh("),
)


def validate_metadata_projection_gil_boundary(source: str) -> None:
    """Keep million-entry pure-Rust metadata projection outside the GIL."""
    for method_marker, preparation in METADATA_PROJECTION_GIL_EXPECTATIONS:
        method = rust_braced_block(source, method_marker)
        detach_offset = method.find(PY_DETACH)
        if detach_offset < 0:
            raise AuditError(f"{method_marker[:-1]} does not release the GIL")
        detached = rust_braced_block(method[detach_offset:], PY_DETACH)
        if preparation not in detached:
            raise AuditError(
                f"{method_marker[:-1]} projects metadata outside py.detach"
            )


TABLE_PROJECTION_GIL_EXPECTATIONS = (
    ("fn load_diagnostic_page(", "prepare_load_diagnostic_page("),
    ("fn files(", "prepare_files("),
    ("fn objects(", "prepare_objects("),
    ("fn resources(", "prepare_resources("),
    ("fn file_page(", "prepare_file_page("),
    ("fn object_page(", "prepare_object_page("),
    ("fn file_external_page(", "prepare_external_page("),
    ("fn resource_page(", "prepare_resource_page("),
    ("fn scene(", "prepare_scene_nodes("),
    ("fn split_object_fbx_candidates(", "python_fbx_candidates("),
    ("fn animator_fbx_candidates(", "python_fbx_candidates("),
    ("fn read_model_obj(", "skipped_textures("),
    ("fn read_fbx_with_textures(", "skipped_textures("),
    ("fn read_material(", "convert_material("),
    ("fn export(", "prepare_export_report("),
    ("fn extract(", "convert_extraction_report("),
)


def validate_table_projection_gil_boundary(source: str) -> None:
    """Keep collection/report table projection outside the GIL."""
    for method_marker, preparation in TABLE_PROJECTION_GIL_EXPECTATIONS:
        method = rust_braced_block(source, method_marker)
        detach_offset = method.find(PY_DETACH)
        if detach_offset < 0:
            raise AuditError(f"{method_marker[:-1]} does not release the GIL")
        detached = rust_parenthesized_call(method[detach_offset:], PY_DETACH)
        if preparation not in detached:
            raise AuditError(
                f"{method_marker[:-1]} projects its result table outside py.detach"
            )


def has_decorator(function: ast.FunctionDef, name: str) -> bool:
    return any(
        isinstance(decorator, ast.Name) and decorator.id == name
        for decorator in function.decorator_list
    )


def public_stub_members(source: str) -> tuple[set[str], set[str]]:
    tree = ast.parse(source, feature_version=(3, 9))
    studio = next(
        (
            node
            for node in tree.body
            if isinstance(node, ast.ClassDef) and node.name == "UnityRs"
        ),
        None,
    )
    if studio is None:
        raise AuditError("stub does not define UnityRs")
    methods: set[str] = set()
    properties: set[str] = set()
    for member in studio.body:
        if not isinstance(member, ast.FunctionDef) or member.name.startswith("_"):
            continue
        if has_decorator(member, "property"):
            properties.add(member.name)
        else:
            methods.add(member.name)
    return methods, properties


def public_stub_symbols(source: str) -> set[str]:
    """Return class names, qualified class members and module functions from the stub."""
    tree = ast.parse(source, feature_version=(3, 9))
    symbols: set[str] = set()
    for node in tree.body:
        if isinstance(node, ast.FunctionDef) and not node.name.startswith("_"):
            symbols.add(node.name)
        elif isinstance(node, ast.ClassDef):
            symbols.add(node.name)
            for member in node.body:
                if isinstance(member, ast.FunctionDef):
                    symbols.add(f"{node.name}.{member.name}")
    return symbols


def core_studio_methods(source: str) -> set[str]:
    """Extract public methods from the four high-level impl blocks."""
    methods: set[str] = set()
    for type_name, start_marker, end_marker in CORE_IMPL_RANGES:
        block = source_between_markers(source, start_marker, end_marker)
        for line in block.splitlines():
            name = public_rust_method_name(line)
            if name is None:
                continue
            qualified = f"{type_name}.{name}"
            if qualified in methods:
                raise AuditError(f"Core method is declared twice: {qualified}")
            methods.add(qualified)
    return methods


def source_between_markers(source: str, start_marker: str, end_marker: str) -> str:
    """Return source bounded by two required ordered markers."""
    start = source.find(start_marker)
    if start < 0:
        raise AuditError(f"Core source does not contain {start_marker!r}")
    end = source.find(end_marker, start + len(start_marker))
    if end < 0:
        raise AuditError(
            f"Core source does not contain {end_marker!r} after {start_marker!r}"
        )
    return source[start + len(start_marker) : end]


def public_rust_method_name(line: str) -> str | None:
    """Extract a public ordinary or const Rust method declaration."""
    stripped = line.strip()
    prefixes = ("pub fn ", "pub const fn ")
    prefix = next((candidate for candidate in prefixes if stripped.startswith(candidate)), None)
    if prefix is None:
        return None
    name = stripped[len(prefix) :].split("(", 1)[0]
    if not name.isidentifier():
        raise AuditError(f"could not parse Core method declaration: {line!r}")
    return name


def validate_core_mapping(core_source: str, stub_source: str) -> tuple[int, int]:
    """Require every Rust high-level method to have a Python disposition."""
    core = core_studio_methods(core_source)
    classified = set(CORE_TO_PYTHON) | set(INTENTIONAL_RUST_ONLY)
    missing = sorted(core - classified)
    stale = sorted(classified - core)
    overlap = sorted(set(CORE_TO_PYTHON) & set(INTENTIONAL_RUST_ONLY))
    stub_symbols = public_stub_symbols(stub_source)
    missing_targets = sorted(
        f"{method} -> {target}"
        for method, target in CORE_TO_PYTHON.items()
        if target not in stub_symbols
    )
    details = []
    if missing:
        details.append("unclassified Core methods: " + ", ".join(missing))
    if stale:
        details.append("stale Core classifications: " + ", ".join(stale))
    if overlap:
        details.append("methods mapped and Rust-only: " + ", ".join(overlap))
    if missing_targets:
        details.append("missing Python targets: " + ", ".join(missing_targets))
    if details:
        raise AuditError("Core-to-Python mapping is incomplete (" + "; ".join(details) + ")")
    return len(core), len(INTENTIONAL_RUST_ONLY)


# Rust identifiers may be Unicode (XID); `[^\W\d]` is a Unicode letter or `_`.
_RUST_IDENTIFIER = re.compile(r"[^\W\d]\w*")


def _public_declaration_names(source: str) -> set[str]:
    names: set[str] = set()
    for line in source.splitlines():
        parts = line.strip().split()
        if parts[:1] != ["pub"]:
            continue
        # `pub const fn` is as public as `pub fn`.
        if parts[1:2] == ["const"]:
            parts = parts[:1] + parts[2:]
        if len(parts) < 3 or parts[1] not in {"fn", "struct", "enum"}:
            continue
        # The identifier ends at the first punctuation: `(`, `<`, `;`, `{`.
        if (identifier := _RUST_IDENTIFIER.match(parts[2])) is not None:
            names.add(identifier.group(0))
    return names


def validate_audit_api_disposition(
    audit_source: str,
    bundle_source: str,
    lib_source: str,
    audit_disposition: dict[str, str],
    bundle_disposition: dict[str, str],
) -> int:
    """Keep the evidence-only Core API explicitly Rust-only on both bindings."""
    if "pub mod unityfs_audit;" not in lib_source:
        raise AuditError("Core does not export the opt-in UnityFS audit module")
    audit_expected = {
        key.split("::", 1)[1]
        for key in audit_disposition
        if key.startswith("unityfs_audit::")
    }
    audit_declared = _public_declaration_names(audit_source)
    if audit_expected != audit_declared:
        missing = sorted(audit_declared - audit_expected)
        stale = sorted(audit_expected - audit_declared)
        raise AuditError(
            "UnityFS audit API disposition differs from public Core declarations "
            f"(unclassified: {missing}; stale: {stale})"
        )
    bundle_expected = {
        key.split("::", 1)[1]
        for key in bundle_disposition
        if key.startswith("bundle::")
    }
    bundle_declared = _public_declaration_names(bundle_source)
    missing_bundle = sorted(bundle_expected - bundle_declared)
    if missing_bundle:
        raise AuditError(
            "UnityFS bundle audit API disposition is stale: " + ", ".join(missing_bundle)
        )
    all_dispositions = {**audit_disposition, **bundle_disposition}
    if any(not reason.strip() for reason in all_dispositions.values()):
        raise AuditError("Core audit API dispositions require concrete Rust-only reasons")
    return len(all_dispositions)


_SNAPSHOT_DECLARATION = re.compile(
    r"^\s*pub\s+(?:const\s+)?(?:fn|struct|enum)\s+([^\W\d]\w*)"
)
# A top-level inherent or trait impl; the owner is the implementing type.
_IMPL_HEADER = re.compile(
    r"^impl(?:<[^>]*>)?\s+(?:[^\W\d][\w:]*(?:<[^>]*>)?\s+for\s+)?([^\W\d]\w*)"
)


def _snapshot_declarations(source: str) -> set[str]:
    """Public declarations before the test module, with each associated item
    qualified by the type whose top-level impl block declares it."""
    declared: set[str] = set()
    owner: str | None = None
    for line in source.split("#[cfg(test)]", 1)[0].splitlines():
        if (impl := _IMPL_HEADER.match(line)) is not None:
            owner = impl.group(1)
            continue
        if line.startswith("}"):
            owner = None
            continue
        if (match := _SNAPSHOT_DECLARATION.match(line)) is None:
            continue
        name = match.group(1)
        declared.add(name if owner is None or not line[:1].isspace() else f"{owner}::{name}")
    return declared


def validate_snapshot_api_disposition(
    snapshot_source: str,
    loader_source: str,
    lib_source: str,
    disposition: dict[str, str],
) -> int:
    """Keep the bounded snapshot loader explicitly Rust-only on both bindings."""
    if "pub mod loader;" not in lib_source:
        raise AuditError("Core does not export the loader module")
    if "pub mod unityfs_snapshot;" not in loader_source:
        raise AuditError("Core loader does not export the bounded UnityFS snapshot module")
    declared = _snapshot_declarations(snapshot_source)
    expected = {
        key.split("::", 1)[1]
        for key in disposition
        if key.startswith("unityfs_snapshot::")
    }
    if expected != declared or len(expected) != len(disposition):
        raise AuditError(
            "UnityFS snapshot API disposition differs from public Core declarations "
            f"(unclassified: {sorted(declared - expected)}; stale: {sorted(expected - declared)})"
        )
    if any(not reason.strip() for reason in disposition.values()):
        raise AuditError("Core snapshot API dispositions require concrete reasons")
    return len(disposition)


def validate_snapshot_python_targets(mapping: dict[str, str], stub_source: str) -> int:
    """Require every Core snapshot item mapped to Python to exist in the stub."""
    symbols = public_stub_symbols(stub_source)
    missing = sorted(
        f"{core} -> {target}" for core, target in mapping.items() if target not in symbols
    )
    if missing:
        raise AuditError("missing Python snapshot targets: " + ", ".join(missing))
    return len(mapping)


def validate_snapshot_gil_boundary(source: str) -> None:
    """Keep the whole snapshot load inside one detached closure.

    The detached function takes no Python token, so it cannot need the GIL.
    """
    method = rust_braced_block(source, "fn load(")
    detach_offset = method.find(PY_DETACH)
    if detach_offset < 0:
        raise AuditError("UnityFsSnapshot.load does not release the GIL")
    detached = rust_parenthesized_call(method[detach_offset:], PY_DETACH)
    if "load_snapshot_parts(" not in detached:
        raise AuditError("UnityFsSnapshot.load runs the loader outside py.detach")
    helper_header = source[source.index("fn load_snapshot_parts(") :].split("{", 1)[0]
    if "Python<" in helper_header or "Bound<" in helper_header or "Py<" in helper_header:
        raise AuditError("the detached snapshot loader must not take a Python token")
    helper = rust_braced_block(source, "fn load_snapshot_parts(")
    if "load_unityfs_v8_snapshot(" not in helper:
        raise AuditError("the detached snapshot helper does not run the Core loader")
    if (token := re.search(r"Python::attach|with_gil|Python<|Bound<|Py<|\bpy\.", helper)) is not None:
        raise AuditError(
            f"the detached snapshot helper must not reach for the GIL ({token.group(0)})"
        )


def validate_python_mutable_receivers(sources: dict[str, str]) -> int:
    """Allow mutation only on the audited iterators and output sink.

    Every ``#[pyclass]`` must be frozen except the three iterators, no source
    may take a ``PyRefMut`` or ``slf: &mut`` receiver, and the snapshot module
    may not hide interior mutability inside a frozen class.
    """
    found: set[str] = set()
    for name, source in sources.items():
        for declaration in re.finditer(r"#\[pyclass\(([^\]]*)\)\]", source):
            arguments = declaration.group(1)
            pyclass = re.search(r'name\s*=\s*"(\w+)"', arguments)
            label = pyclass.group(1) if pyclass else arguments
            if "frozen" not in arguments and label not in UNFROZEN_PYCLASSES:
                raise AuditError(f"{name}: #[pyclass] {label} is not frozen")
        if re.search(r"PyRefMut|self:\s*&mut|slf:\s*&mut", source):
            raise AuditError(f"{name}: takes a mutable Python receiver")
        if name.startswith("unityfs_snapshot") and SNAPSHOT_INTERIOR_MUTABILITY.search(source):
            raise AuditError(f"{name}: the snapshot classes must not use interior mutability")
    for source in sources.values():
        owner: str | None = None
        for line in source.splitlines():
            if (impl := _IMPL_HEADER.match(line)) is not None:
                owner = impl.group(1)
            elif line.startswith("}"):
                owner = None
            if "&mut self" not in line:
                continue
            function = re.search(r"fn\s+([^\W\d]\w*)", line)
            found.add(f"{owner}::{function.group(1) if function else '?'}")
    unexpected = sorted(found - MUTABLE_RECEIVERS)
    if unexpected:
        raise AuditError(
            "Python binding has mutable receivers outside the audited set: "
            + ", ".join(unexpected)
        )
    return len(found)


def consumed_members(source: str) -> tuple[set[str], set[str]]:
    tree = ast.parse(source, feature_version=(3, 9))
    consumer = next(
        (
            node
            for node in tree.body
            if isinstance(node, ast.FunctionDef) and node.name == "consume_public_api"
        ),
        None,
    )
    if consumer is None:
        raise AuditError("strict consumer does not define consume_public_api")
    receivers = {"studio"}
    for node in ast.walk(consumer):
        receiver = unity_rs_receiver(node)
        if receiver is not None:
            receivers.add(receiver)

    calls: set[str] = set()
    attributes: set[str] = set()
    for node in ast.walk(consumer):
        attribute = receiver_attribute(node, receivers)
        if attribute is not None:
            attributes.add(attribute)
        call = receiver_call(node, receivers)
        if call is not None:
            calls.add(call)
    return calls, attributes


def unity_rs_receiver(node: ast.AST) -> str | None:
    """Return a variable explicitly annotated as the public UnityRs type."""
    if not isinstance(node, ast.AnnAssign):
        return None
    if not isinstance(node.target, ast.Name) or not isinstance(node.annotation, ast.Name):
        return None
    return node.target.id if node.annotation.id == "UnityRs" else None


def receiver_attribute(node: ast.AST, receivers: set[str]) -> str | None:
    """Return an attribute read from a tracked instance or the UnityRs class."""
    if not isinstance(node, ast.Attribute) or not isinstance(node.value, ast.Name):
        return None
    return node.attr if node.value.id in receivers | {"UnityRs"} else None


def receiver_call(node: ast.AST, receivers: set[str]) -> str | None:
    """Return a method called directly on a tracked public receiver."""
    if not isinstance(node, ast.Call) or not isinstance(node.func, ast.Attribute):
        return None
    if not isinstance(node.func.value, ast.Name):
        return None
    return node.func.attr if node.func.value.id in receivers | {"UnityRs"} else None


def validate_surface(stub_source: str, consumer_source: str) -> tuple[int, int]:
    methods, properties = public_stub_members(stub_source)
    calls, attributes = consumed_members(consumer_source)
    missing_methods = sorted(methods - calls)
    missing_properties = sorted(properties - attributes)
    if missing_methods or missing_properties:
        details = []
        if missing_methods:
            details.append("methods: " + ", ".join(missing_methods))
        if missing_properties:
            details.append("properties: " + ", ".join(missing_properties))
        raise AuditError(
            "strict Python consumer does not cover every public UnityRs member ("
            + "; ".join(details)
            + ")"
        )
    return len(methods), len(properties)


def main() -> None:
    try:
        methods, properties = validate_surface(
            STUB.read_text(encoding="utf-8"),
            CONSUMER.read_text(encoding="utf-8"),
        )
        core_methods, rust_only = validate_core_mapping(
            CORE_STUDIO.read_text(encoding="utf-8"),
            STUB.read_text(encoding="utf-8"),
        )
        audit_apis = validate_audit_api_disposition(
            CORE_AUDIT_SOURCE.read_text(encoding="utf-8"),
            CORE_BUNDLE_SOURCE.read_text(encoding="utf-8"),
            CORE_LIB_SOURCE.read_text(encoding="utf-8"),
            CORE_AUDIT_RUST_ONLY_DISPOSITION,
            CORE_AUDIT_BUNDLE_RUST_ONLY_DISPOSITION,
        )
        snapshot_apis = validate_snapshot_api_disposition(
            CORE_SNAPSHOT_SOURCE.read_text(encoding="utf-8"),
            CORE_LOADER_SOURCE.read_text(encoding="utf-8"),
            CORE_LIB_SOURCE.read_text(encoding="utf-8"),
            CORE_SNAPSHOT_DISPOSITION,
        )
        validate_snapshot_python_targets(
            CORE_SNAPSHOT_TO_PYTHON, STUB.read_text(encoding="utf-8")
        )
        snapshot_binding = PYTHON_SNAPSHOT_BINDING.read_text(encoding="utf-8")
        validate_snapshot_gil_boundary(snapshot_binding)
        mutable_receivers = validate_python_mutable_receivers(
            {
                path.name: path.read_text(encoding="utf-8")
                for path in sorted(PYTHON_BINDING.parent.rglob("*.rs"))
            }
        )
        validate_texture_gil_boundary(PYTHON_BINDING.read_text(encoding="utf-8"))
        validate_sprite_atlas_gil_boundary(
            PYTHON_BINDING.read_text(encoding="utf-8")
        )
        validate_payload_gil_boundary(PYTHON_BINDING.read_text(encoding="utf-8"))
        validate_image_encode_gil_boundary(PYTHON_BINDING.read_text(encoding="utf-8"))
        validate_cubism_json_gil_boundary(PYTHON_BINDING.read_text(encoding="utf-8"))
        validate_metadata_projection_gil_boundary(
            PYTHON_BINDING.read_text(encoding="utf-8")
        )
        validate_table_projection_gil_boundary(
            PYTHON_BINDING.read_text(encoding="utf-8")
        )
    except AuditError as error:
        raise SystemExit(str(error)) from error
    print(
        "Python API surface audit passed "
        f"({methods} methods, {properties} properties; "
        f"{core_methods} Core methods classified, {rust_only} Rust-only; "
        f"{audit_apis} evidence-only Core audit APIs intentionally Rust-only; "
        f"{snapshot_apis} bounded snapshot-loader APIs bound to Python; "
        f"{mutable_receivers} audited mutable receivers; "
        "texture rows, SpriteAtlas tables, binary payloads, Cubism JSON and "
        "result tables detached)"
    )


if __name__ == "__main__":
    main()
