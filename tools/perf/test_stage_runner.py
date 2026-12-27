import json
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest

from linux.stage_observer import WaylandReceipts, complete_log_lines
from stage_runner import (HEADER, HIDDEN_CHECKPOINTS, expected_sample_labels, hidden_checkpoints,
                          missing_sample_counters, renderer_pair, runtime_rows, validate_runtime, verify_observation)
from stage_stats import paired_summary


def event(name, us=0, detail="recorded evidence"):
    return {"elapsed_us": us, "pid": 65, "event": name, "detail": detail}


def receipt(value, status="pass"):
    return {"status": status, "samples": {"ready": {"memory_kib": value}},
            "events": [event("start"), event("ready", 10), event("finish", 20)]}


class StageProbeTests(unittest.TestCase):
    def test_zero_exit_without_finish_is_a_failure(self):
        self.assertEqual(validate_runtime("A", [event("start", detail="stage=A"), event("ready")], 0),
                         "missing_or_duplicate_runtime_receipt")

    def test_missing_internal_resource_receipt_fails_destroy(self):
        names = ["start", "window_created", "hide_requested", "window_remove_requested",
                 "resource_release_requested", "cache_entries_drained", "ready", "finish"]
        self.assertEqual(validate_runtime("H-destroy", [event("start", detail="stage=H-destroy")] +
                                          [event(name) for name in names[1:]], 0),
                         "missing_runtime_events:window_entity_removed")

    def test_rebuild_requires_post_destroy_second_generation_for_visual_receipts(self):
        first = [event("window_mapped", 1, "generation=1"), event("first_frame_valid", 2, "generation=1"),
                 event("input_ready", 3, "generation=1"), event("window_destroyed", 10, "generation=1"),
                 event("resource_released", 11, "generation=1")]
        self.assertEqual(verify_observation("H-rebuild", first, "")[0], "blocked")
        early = first + [event("window_mapped", 9, "generation=2"),
                         event("first_frame_valid", 12, "generation=2"),
                         event("input_ready", 13, "generation=2")]
        self.assertEqual(verify_observation("H-rebuild", early, "")[0], "blocked")
        late = first + [event("window_mapped", 12, "generation=2"),
                        event("first_frame_valid", 13, "generation=2;rows_verified=true"),
                        event("input_ready", 14, "generation=2")]
        self.assertEqual(verify_observation("H-rebuild", late, "")[0], "pass")

    def test_probe_marker_does_not_verify_actual_history_rows(self):
        rows = [event("window_mapped", 1), event("first_frame_valid", 2, "marker=magenta"),
                event("input_ready", 3)]
        self.assertEqual(verify_observation("F", rows, "")[0], "blocked")
        rows[1] = event("first_frame_valid", 2, "marker=magenta;rows_verified=true")
        self.assertEqual(verify_observation("F", rows, "")[0], "pass")

    def test_wrong_stage_in_start_receipt_fails(self):
        rows = [event("start", detail="stage=B-51"), event("ready"), event("finish")]
        self.assertEqual(validate_runtime("A", rows, 0), "runtime_stage_mismatch")

    def test_stale_or_malformed_events_are_rejected(self):
        for body in ("1\t66\tstart\t", "1\t65\tstart\t\n0\t65\tfinish\t", "0\t65\tstart"):
            with self.subTest(body=body), self.assertRaises(ValueError):
                runtime_rows(HEADER + "\n" + body, 65)

    def test_first_error_cannot_be_replaced_by_valid_later_frame(self):
        rows = [event("window_mapped", 1), event("wrong_first_frame", 2),
                event("first_frame_valid", 3), event("input_ready", 4)]
        self.assertEqual(verify_observation("F", rows, ""), ("fail", "wrong_first_frame"))

    def test_lost_toggle_and_timeout_remain_failures(self):
        for failure in ("lost_toggle", "timeout"):
            with self.subTest(failure=failure):
                self.assertEqual(verify_observation("H-rebuild", [event(failure, 9)], ""),
                                 ("fail", failure))

    def test_internal_render_callback_is_not_native_frame_or_input(self):
        state, reason = verify_observation("F", [event("frame_callback", 1)], "")
        self.assertEqual(state, "blocked")
        self.assertIn("first_frame_valid", reason)
        self.assertIn("input_ready", reason)

    def test_renderer_label_must_be_confirmed(self):
        self.assertEqual(verify_observation("A", [], "software")[0], "blocked")
        self.assertEqual(verify_observation("A", [event("renderer_verified", detail="backend=gpu")],
                                            "software")[0], "blocked")
        self.assertEqual(verify_observation("A", [event("renderer_verified", detail="backend=software")],
                                            "software")[0], "pass")
        conflict = [event("renderer_verified", detail=f"backend={backend}") for backend in ("software", "gpu")]
        self.assertEqual(verify_observation("A", conflict, "software")[0], "blocked")

    def test_renderer_profile_cannot_change_window_scale_or_disguise_same_configuration(self):
        profiles = [{"name": "software", "env": {"GPUI_LINUX_RENDERER": "shm"}, "expected": "software"},
                    {"name": "gpu", "env": {"GPUI_LINUX_RENDERER": "wgpu"}, "expected": "gpu"}]
        with TemporaryDirectory() as directory:
            config = Path(directory) / "renderer.json"
            config.write_text(json.dumps(profiles), encoding="utf-8")
            self.assertEqual(renderer_pair(config)[0].name, "renderer")
            profiles[1]["env"]["GPUI_X11_SCALE_FACTOR"] = "2"
            config.write_text(json.dumps(profiles), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "only set renderer"):
                renderer_pair(config)
            profiles[1]["env"] = profiles[0]["env"]
            config.write_text(json.dumps(profiles), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "distinct renderer settings"):
                renderer_pair(config)

    def test_300s_checkpoint_requires_margin_strictly_inside_hidden_dwell(self):
        self.assertNotIn(300, hidden_checkpoints(300050))
        self.assertEqual(hidden_checkpoints(300051), HIDDEN_CHECKPOINTS)
        self.assertEqual(expected_sample_labels("E", 300500), {"ready"})

    def test_counter_at_ready_cannot_fill_missing_hidden_counter(self):
        record = {"samples": {"ready": {"gpu_bytes": 100}, "hidden_1s": {"gpu_bytes": None}}}
        missing = missing_sample_counters(record, expected_sample_labels("H-destroy", 1250), {"gpu_bytes"})
        self.assertEqual(missing, {"ready": set(), "hidden_1s": {"gpu_bytes"}})

    def test_wayland_partial_log_line_is_neither_consumed_nor_replayed(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "log"
            path.write_bytes(b"first\npar")
            lines, offset = complete_log_lines(path, 0)
            self.assertEqual((lines, offset), (["first"], 6))
            with path.open("ab") as log:
                log.write(b"tial\nnext")
            lines, offset = complete_log_lines(path, offset)
            self.assertEqual((lines, offset), (["partial"], 14))
            self.assertEqual(complete_log_lines(path, offset), ([], offset))

    def test_wayland_old_surface_ack_uses_frozen_identity_during_rebuild(self):
        observed = {}
        receipts = WaylandReceipts(observed.setdefault)
        for line in ("xdg_wm_base@8.get_xdg_surface(new id xdg_surface@16, wl_surface@15)",
                     "wl_shm_pool@21.create_buffer(new id wl_buffer@22, 0, 680, 420, 2720, 0)",
                     "wl_surface@15.attach(wl_buffer@22, 0, 0)",
                     "wl_display@1.delete_id(22)",
                     "wl_surface@15.destroy()",
                     "xdg_wm_base@8.get_xdg_surface(new id xdg_surface@18, wl_surface@17)",
                     "wl_surface@17.attach(wl_buffer@24, 0, 0)",
                     "wl_display@1.delete_id(15)"):
            receipts.consume(line)
        self.assertIn("wl_surface=15", observed["window_destroyed"])
        self.assertNotIn("resource_released", observed)
        receipts.consume("wl_buffer@22.destroy()")
        receipts.consume("wl_display@1.delete_id(22)")
        self.assertEqual(observed["resource_released"], "wl_shm_buffer_ids=22;generation=1;delete_id=true")

    def test_wayland_reused_surface_and_buffer_ids_remain_second_generation(self):
        observed = {}
        receipts = WaylandReceipts(observed.setdefault)
        for line in ("xdg_wm_base@8.get_xdg_surface(new id xdg_surface@16, wl_surface@15)",
                     "wl_surface@15.attach(wl_buffer@22, 0, 0)",
                     "wl_buffer@22.destroy()",
                     "wl_display@1.delete_id(22)",
                     "wl_surface@15.destroy()",
                     "wl_display@1.delete_id(15)",
                     "xdg_wm_base@8.get_xdg_surface(new id xdg_surface@16, wl_surface@15)",
                     "wl_surface@15.attach(wl_buffer@22, 0, 0)"):
            receipts.consume(line)
        self.assertIn("wayland_buffer_attach_2", observed)
        self.assertIn("resource_released", observed)

    def test_same_direction_requires_complete_five_pair_evidence(self):
        pairs = [(receipt(100), receipt(110)) for _ in range(4)]
        pairs.append((receipt(100), receipt(10_000, "fail")))
        metric = paired_summary(pairs, 5)["metrics"]["ready.memory_kib"]
        self.assertEqual(metric["delta"]["values"], [10] * 4)
        self.assertEqual(metric["conclusion"], "inconclusive")
        self.assertEqual(paired_summary(pairs[:-1], 4)["metrics"]["ready.memory_kib"]["conclusion"],
                         "inconclusive")
        pairs[-1] = (receipt(100), receipt(110))
        self.assertEqual(paired_summary(pairs, 5)["metrics"]["ready.memory_kib"]["conclusion"],
                         "direction_observed")

    def test_runtime_only_diagnostic_never_qualifies_as_accepted(self):
        left = receipt(100, "blocked") | {"runtime_valid": True}
        right = receipt(120, "blocked") | {"runtime_valid": True}
        self.assertEqual(paired_summary([(left, right)] * 5, 5)["included_pairs"], 0)
        diagnostic = paired_summary([(left, right)] * 5, 5, diagnostics=True)
        self.assertEqual(diagnostic["included_pairs"], 5)
        self.assertEqual(diagnostic["metrics"]["ready.memory_kib"]["delta"]["median"], 20)
        self.assertEqual(diagnostic["metrics"]["ready.memory_kib"]["conclusion"], "inconclusive")

    def test_noise_or_mixed_signs_mark_result_inconclusive(self):
        pairs = [(receipt(100), receipt(100 + delta)) for delta in [4, 8, -5, 13, 10]]
        self.assertEqual(paired_summary(pairs, 5)["metrics"]["ready.memory_kib"]["conclusion"],
                         "inconclusive")


if __name__ == "__main__":
    unittest.main()
