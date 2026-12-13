#!/usr/bin/env python3
"""Regression tests for the strict Python API surface audit."""

from __future__ import annotations

import unittest

import check_python_api_surface


MINIMAL_STUB = """
class UnityRs:
    @classmethod
    def open(cls, path: str) -> UnityRs: ...

    @property
    def object_count(self) -> int: ...

    def read_text(self, index: int) -> bytes: ...
"""

COMPLETE_CONSUMER = """
def consume_public_api(studio: UnityRs) -> None:
    alias: UnityRs = studio
    UnityRs.open("fixture.assets")
    studio.read_text(0)
    count = alias.object_count
"""


class PythonApiSurfaceAuditTests(unittest.TestCase):
    def test_current_stub_and_consumer_are_complete(self) -> None:
        methods, properties = check_python_api_surface.validate_surface(
            check_python_api_surface.STUB.read_text(encoding="utf-8"),
            check_python_api_surface.CONSUMER.read_text(encoding="utf-8"),
        )
        self.assertEqual((methods, properties), (69, 4))
        core_methods, rust_only = check_python_api_surface.validate_core_mapping(
            check_python_api_surface.CORE_STUDIO.read_text(encoding="utf-8"),
            check_python_api_surface.STUB.read_text(encoding="utf-8"),
        )
        self.assertEqual((core_methods, rust_only), (111, 4))
        check_python_api_surface.validate_texture_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_sprite_atlas_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_payload_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_image_encode_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_cubism_json_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_metadata_projection_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )
        check_python_api_surface.validate_table_projection_gil_boundary(
            check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        )

    def test_texture_row_conversion_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        altered = binding.replace(
            "            DisplayRowPyImage::from_decoded(image)\n        })?;",
            "            Ok(image)\n        })?;\n"
            "        let image = DisplayRowPyImage::from_decoded(image)?;",
            1,
        )
        self.assertNotEqual(altered, binding)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"read_texture.*outside py\.detach",
        ):
            check_python_api_surface.validate_texture_gil_boundary(altered)

        altered = binding.replace(
            "            DisplayRowPyImages::from_decoded(images)\n        })?;",
            "            Ok(images)\n        })?;\n"
            "        let images = DisplayRowPyImages::from_decoded(images)?;",
            1,
        )
        self.assertNotEqual(altered, binding)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"read_texture_array.*outside py\.detach",
        ):
            check_python_api_surface.validate_texture_gil_boundary(altered)

    def test_image_encoding_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        marker = "fn encode<"
        method_offset = binding.find(marker)
        self.assertGreaterEqual(method_offset, 0)
        call_offset = binding.find("encode_rgba_image(", method_offset)
        self.assertGreaterEqual(call_offset, 0)
        altered = (
            binding[:call_offset]
            + "encode_rgba_image_elsewhere("
            + binding[call_offset + len("encode_rgba_image(") :]
        )
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"encode.*outside py\.detach",
        ):
            check_python_api_surface.validate_image_encode_gil_boundary(altered)

    def test_binary_payload_materialization_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        for method_marker, materialization in (
            *check_python_api_surface.PAYLOAD_GIL_EXPECTATIONS,
        ):
            variable = "audio" if method_marker == "fn read_audio_clip(" else "asset"
            needle = f"            {materialization}\n        }})?;"
            method_offset = binding.find(method_marker)
            self.assertGreaterEqual(method_offset, 0)
            call_offset = binding.find(needle, method_offset)
            self.assertGreaterEqual(call_offset, 0)
            replacement = (
                f"            Ok({variable})\n        }})?;\n"
                f"        let {variable} = {materialization}?;"
            )
            altered = (
                binding[:call_offset]
                + replacement
                + binding[call_offset + len(needle) :]
            )
            method_name = method_marker.removeprefix("fn ").removesuffix("(")
            with self.assertRaisesRegex(
                check_python_api_surface.AuditError,
                rf"{method_name}.*outside py\.detach",
            ):
                check_python_api_surface.validate_payload_gil_boundary(altered)

    def test_sprite_atlas_projection_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        altered = binding.replace(
            "            prepare_sprite_atlas(atlas)\n",
            "            moved_outside(atlas)\n",
            1,
        )
        self.assertNotEqual(altered, binding)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"read_sprite_atlas.*outside py\.detach",
        ):
            check_python_api_surface.validate_sprite_atlas_gil_boundary(altered)

    def test_cubism_json_materialization_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        for method_marker, preparation in (
            *check_python_api_surface.CUBISM_JSON_GIL_EXPECTATIONS,
        ):
            method_offset = binding.find(method_marker)
            self.assertGreaterEqual(method_offset, 0)
            call_offset = binding.find(preparation, method_offset)
            self.assertGreaterEqual(call_offset, 0)
            altered = (
                binding[:call_offset]
                + "moved_outside("
                + binding[call_offset + len(preparation) :]
            )
            method_name = method_marker.removeprefix("fn ").removesuffix("(")
            with self.assertRaisesRegex(
                check_python_api_surface.AuditError,
                rf"{method_name}.*outside py\.detach",
            ):
                check_python_api_surface.validate_cubism_json_gil_boundary(altered)

    def test_metadata_projection_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        for method_marker, preparation in (
            *check_python_api_surface.METADATA_PROJECTION_GIL_EXPECTATIONS,
        ):
            method_offset = binding.find(method_marker)
            self.assertGreaterEqual(method_offset, 0)
            call_offset = binding.find(preparation, method_offset)
            self.assertGreaterEqual(call_offset, 0)
            altered = (
                binding[:call_offset]
                + "moved_outside("
                + binding[call_offset + len(preparation) :]
            )
            method_name = method_marker.removeprefix("fn ").removesuffix("(")
            with self.assertRaisesRegex(
                check_python_api_surface.AuditError,
                rf"{method_name}.*outside py\.detach",
            ):
                check_python_api_surface.validate_metadata_projection_gil_boundary(
                    altered
                )

    def test_table_projection_must_stay_detached(self) -> None:
        binding = check_python_api_surface.PYTHON_BINDING.read_text(encoding="utf-8")
        for method_marker, preparation in (
            *check_python_api_surface.TABLE_PROJECTION_GIL_EXPECTATIONS,
        ):
            method_offset = binding.find(method_marker)
            self.assertGreaterEqual(method_offset, 0)
            call_offset = binding.find(preparation, method_offset)
            self.assertGreaterEqual(call_offset, 0)
            altered = (
                binding[:call_offset]
                + "moved_outside("
                + binding[call_offset + len(preparation) :]
            )
            method_name = method_marker.removeprefix("fn ").removesuffix("(")
            with self.assertRaisesRegex(
                check_python_api_surface.AuditError,
                rf"{method_name}.*outside py\.detach",
            ):
                check_python_api_surface.validate_table_projection_gil_boundary(altered)

    def test_instance_method_omission_is_rejected(self) -> None:
        consumer = COMPLETE_CONSUMER.replace("    studio.read_text(0)\n", "")
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"methods: read_text",
        ):
            check_python_api_surface.validate_surface(MINIMAL_STUB, consumer)

    def test_property_omission_is_rejected(self) -> None:
        consumer = COMPLETE_CONSUMER.replace("    count = alias.object_count\n", "")
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"properties: object_count",
        ):
            check_python_api_surface.validate_surface(MINIMAL_STUB, consumer)

    def test_missing_named_classes_are_diagnostic(self) -> None:
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"stub does not define UnityRs",
        ):
            check_python_api_surface.validate_surface("class Other: pass", COMPLETE_CONSUMER)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"strict consumer does not define consume_public_api",
        ):
            check_python_api_surface.validate_surface(MINIMAL_STUB, "def other(): pass")

    def test_new_core_method_must_be_classified(self) -> None:
        core = check_python_api_surface.CORE_STUDIO.read_text(encoding="utf-8")
        altered = core.replace(
            "impl Studio {",
            "impl Studio {\n    pub fn newly_public(&self) {}",
            1,
        )
        stub = check_python_api_surface.STUB.read_text(encoding="utf-8")
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"unclassified Core methods: Studio.newly_public",
        ):
            check_python_api_surface.validate_core_mapping(altered, stub)

    def test_missing_python_mapping_target_is_rejected(self) -> None:
        stub = check_python_api_surface.STUB.read_text(encoding="utf-8")
        altered = stub.replace("    def read_shader(\n", "    def removed_shader(\n", 1)
        self.assertNotEqual(altered, stub)
        core = check_python_api_surface.CORE_STUDIO.read_text(encoding="utf-8")
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"StudioObject.read_shader_text -> UnityRs.read_shader",
        ):
            check_python_api_surface.validate_core_mapping(core, altered)

    def test_snapshot_loader_api_must_be_classified(self) -> None:
        source = check_python_api_surface.CORE_SNAPSHOT_SOURCE.read_text(encoding="utf-8")
        loader = check_python_api_surface.CORE_LOADER_SOURCE.read_text(encoding="utf-8")
        lib = check_python_api_surface.CORE_LIB_SOURCE.read_text(encoding="utf-8")
        table = check_python_api_surface.CORE_SNAPSHOT_DISPOSITION
        self.assertEqual(
            check_python_api_surface.validate_snapshot_api_disposition(
                source, loader, lib, table
            ),
            len(table),
        )
        altered = source.replace(
            "pub struct UnityFsRuntimeUsage {",
            "pub struct UnityFsRuntimeUsage {}\n\npub struct NewlyPublicSnapshotType {",
            1,
        )
        self.assertNotEqual(altered, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"unclassified: \['NewlyPublicSnapshotType'\]",
        ):
            check_python_api_surface.validate_snapshot_api_disposition(
                altered, loader, lib, table
            )
        stale = {**table, "unityfs_snapshot::RemovedType": "Python: stale row"}
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, r"stale: \['RemovedType'\]"
        ):
            check_python_api_surface.validate_snapshot_api_disposition(
                source, loader, lib, stale
            )


    def test_snapshot_methods_are_classified_per_owning_type(self) -> None:
        source = check_python_api_surface.CORE_SNAPSHOT_SOURCE.read_text(encoding="utf-8")
        loader = check_python_api_surface.CORE_LOADER_SOURCE.read_text(encoding="utf-8")
        lib = check_python_api_surface.CORE_LIB_SOURCE.read_text(encoding="utf-8")
        table = check_python_api_surface.CORE_SNAPSHOT_DISPOSITION
        altered = source.replace(
            "impl UnityFsSnapshotLoad {",
            "impl UnityFsRuntimeUsage {\n"
            "    pub const fn usage(&self) -> Self {\n"
            "        *self\n"
            "    }\n"
            "}\n\n"
            "impl UnityFsSnapshotLoad {",
            1,
        )
        self.assertNotEqual(altered, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"unclassified: \['UnityFsRuntimeUsage::usage'\]",
        ):
            check_python_api_surface.validate_snapshot_api_disposition(
                altered, loader, lib, table
            )

    def test_snapshot_python_targets_must_exist_in_the_stub(self) -> None:
        stub = check_python_api_surface.STUB.read_text(encoding="utf-8")
        mapping = check_python_api_surface.CORE_SNAPSHOT_TO_PYTHON
        self.assertEqual(
            check_python_api_surface.validate_snapshot_python_targets(mapping, stub),
            len(mapping),
        )
        altered = stub.replace(
            "    def file_index_for_entry(", "    def renamed_file_index_for_entry(", 1
        )
        self.assertNotEqual(altered, stub)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError,
            r"UnityFsSnapshotLoad::file_index_for_entry -> "
            r"UnityFsSnapshot.file_index_for_entry",
        ):
            check_python_api_surface.validate_snapshot_python_targets(mapping, altered)
        without_class = stub.replace("class UnityFsLoadedEntry:", "class RenamedEntry:", 1)
        self.assertNotEqual(without_class, stub)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, r"UnityFsLoadedEntry -> UnityFsLoadedEntry"
        ):
            check_python_api_surface.validate_snapshot_python_targets(mapping, without_class)

    def test_snapshot_load_must_stay_detached(self) -> None:
        source = check_python_api_surface.PYTHON_SNAPSHOT_BINDING.read_text(encoding="utf-8")
        check_python_api_surface.validate_snapshot_gil_boundary(source)
        attached = source.replace(
            "py.detach(move || load_snapshot_parts(label, owned, expected, options))",
            "Ok::<_, CoreSnapshotError>(load_snapshot_parts(label, owned, expected, options)?)",
            1,
        )
        self.assertNotEqual(attached, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, "does not release the GIL"
        ):
            check_python_api_surface.validate_snapshot_gil_boundary(attached)
        outside = source.replace(
            "py.detach(move || load_snapshot_parts(label, owned, expected, options))",
            "py.detach(move || ()).pipe(|()| load_snapshot_parts(label, owned, expected, options))",
            1,
        )
        self.assertNotEqual(outside, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, "outside py.detach"
        ):
            check_python_api_surface.validate_snapshot_gil_boundary(outside)
        with_token = source.replace(
            "fn load_snapshot_parts(\n    label: String,",
            "fn load_snapshot_parts(\n    py: Python<'_>,\n    label: String,",
            1,
        )
        self.assertNotEqual(with_token, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, "must not take a Python token"
        ):
            check_python_api_surface.validate_snapshot_gil_boundary(with_token)
        reattached = source.replace(
            "    let load = AssetCollection::load_unityfs_v8_snapshot(label, owned, expected, options)?;\n",
            "    let load = AssetCollection::load_unityfs_v8_snapshot(label, owned, expected, options)?;\n"
            "    Python::attach(|_| ());\n",
            1,
        )
        self.assertNotEqual(reattached, source)
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, r"must not reach for the GIL \(Python::attach\)"
        ):
            check_python_api_surface.validate_snapshot_gil_boundary(reattached)

    def test_only_audited_receivers_may_mutate(self) -> None:
        sources = {
            path.name: path.read_text(encoding="utf-8")
            for path in sorted(check_python_api_surface.PYTHON_BINDING.parent.rglob("*.rs"))
        }
        self.assertIn("unityfs_snapshot.rs", sources)
        self.assertEqual(
            check_python_api_surface.validate_python_mutable_receivers(sources),
            len(check_python_api_surface.MUTABLE_RECEIVERS),
        )
        altered = dict(sources)
        altered["unityfs_snapshot.rs"] = sources["unityfs_snapshot.rs"].replace(
            "    const fn size(&self) -> u64 {",
            "    fn size(&mut self) -> u64 {",
            1,
        )
        self.assertNotEqual(altered["unityfs_snapshot.rs"], sources["unityfs_snapshot.rs"])
        with self.assertRaisesRegex(
            check_python_api_surface.AuditError, r"outside the audited set: PyUnityFsSnapshot::size"
        ):
            check_python_api_surface.validate_python_mutable_receivers(altered)

        for description, original, replacement, message in (
            (
                "a snapshot class that is not frozen",
                '#[pyclass(name = "UnityFsSnapshot", frozen)]',
                '#[pyclass(name = "UnityFsSnapshot")]',
                "UnityFsSnapshot is not frozen",
            ),
            (
                "a PyRefMut receiver",
                "    const fn size(&self) -> u64 {",
                "    fn size(slf: PyRefMut<'_, Self>) -> u64 {",
                "mutable Python receiver",
            ),
            (
                "interior mutability",
                "struct PyUnityFsSnapshot {",
                "struct PyUnityFsSnapshot {\n    cache: std::cell::RefCell<u8>,",
                "interior mutability",
            ),
        ):
            with self.subTest(description):
                altered = dict(sources)
                altered["unityfs_snapshot.rs"] = sources["unityfs_snapshot.rs"].replace(
                    original, replacement, 1
                )
                self.assertNotEqual(altered["unityfs_snapshot.rs"], sources["unityfs_snapshot.rs"])
                with self.assertRaisesRegex(check_python_api_surface.AuditError, message):
                    check_python_api_surface.validate_python_mutable_receivers(altered)

        altered = dict(sources)
        altered["extra.rs"] = '#[pyclass(name = "Cache")]\nstruct Cache;\n'
        with self.assertRaisesRegex(check_python_api_surface.AuditError, "Cache is not frozen"):
            check_python_api_surface.validate_python_mutable_receivers(altered)

    def test_audit_declaration_scan_includes_const_functions_and_unit_structs(self) -> None:
        audit = check_python_api_surface.CORE_AUDIT_SOURCE.read_text(encoding="utf-8")
        bundle = check_python_api_surface.CORE_BUNDLE_SOURCE.read_text(encoding="utf-8")
        lib = check_python_api_surface.CORE_LIB_SOURCE.read_text(encoding="utf-8")
        for declaration in (
            "pub fn newly_public() -> bool {\n    true\n}\n",
            "pub const fn newly_public() -> bool {\n    true\n}\n",
            "pub struct newly_public;\n",
            "pub struct newly_public {}\n",
        ):
            with self.subTest(declaration=declaration):
                with self.assertRaisesRegex(
                    check_python_api_surface.AuditError,
                    r"unclassified: \['newly_public'\]",
                ):
                    check_python_api_surface.validate_audit_api_disposition(
                        audit + "\n" + declaration,
                        bundle,
                        lib,
                        check_python_api_surface.CORE_AUDIT_RUST_ONLY_DISPOSITION,
                        check_python_api_surface.CORE_AUDIT_BUNDLE_RUST_ONLY_DISPOSITION,
                    )

    def test_audit_declaration_scan_keeps_unicode_identifiers(self) -> None:
        audit = check_python_api_surface.CORE_AUDIT_SOURCE.read_text(encoding="utf-8")
        bundle = check_python_api_surface.CORE_BUNDLE_SOURCE.read_text(encoding="utf-8")
        lib = check_python_api_surface.CORE_LIB_SOURCE.read_text(encoding="utf-8")
        for declaration, name in (
            ("pub struct \u00c9vidence {}\n", "\u00c9vidence"),
            ("pub struct \u00c9vidence;\n", "\u00c9vidence"),
            ("pub fn _private_looking() {}\n", "_private_looking"),
        ):
            with self.subTest(declaration=declaration):
                with self.assertRaisesRegex(
                    check_python_api_surface.AuditError, rf"unclassified: \['{name}'\]"
                ):
                    check_python_api_surface.validate_audit_api_disposition(
                        audit + "\n" + declaration,
                        bundle,
                        lib,
                        check_python_api_surface.CORE_AUDIT_RUST_ONLY_DISPOSITION,
                        check_python_api_surface.CORE_AUDIT_BUNDLE_RUST_ONLY_DISPOSITION,
                    )

if __name__ == "__main__":
    unittest.main()
