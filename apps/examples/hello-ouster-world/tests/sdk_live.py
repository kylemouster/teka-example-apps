"""Headless checks for live SDK handoff and viewer events."""

import os
import socket
import threading
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from source_config import SourceConfigWatch, SourceDefaults, wait_for_source_config_change
from viz_utils import DemandController, KeyBridge, LatestLiveConsumer as LiveConsumer, StreamTarget


class LiveConsumerTests(unittest.TestCase):
    def check_latest_frame(self, count_dropped):
        consumed = []
        ready = threading.Event()
        release = threading.Event()

        def source():
            for frame in range(100):
                consumed.append(frame)
                yield frame
            ready.set()
            release.wait(timeout=5)

        reader = LiveConsumer(source(), lambda: count_dropped)
        reader.start()
        try:
            self.assertTrue(ready.wait(timeout=2), "Viewer blocked ingestion")
            self.assertEqual(next(reader), 99)
            self.assertEqual(consumed, list(range(100)))
            self.assertEqual(reader.dropped_frames, 99 if count_dropped else 0)
        finally:
            release.set()
            reader.shutdown()

    def test_stalled_viewer_receives_latest_frame(self):
        self.check_latest_frame(True)

    def test_paused_viewer_receives_latest_without_counting_drops(self):
        self.check_latest_frame(False)


class ViewerEventTests(unittest.TestCase):
    def test_demand_changes_wake_the_idle_worker(self):
        read_wakeup, write_wakeup = socket.socketpair()
        with TemporaryDirectory() as tmp, read_wakeup, write_wakeup:
            bridge = KeyBridge()
            bridge._sock_path = str(Path(tmp) / "vizkeys.sock")
            watch = SourceConfigWatch(SourceDefaults(config_path=Path(tmp) / "config.json"))
            target = Path(tmp) / "stream_target.json"
            target.write_text('{"need_render":false}', encoding="utf-8")
            demand = DemandController(StreamTarget(target))
            simple = mock.Mock(_cv=None, _paused=False)
            resumed = threading.Event()

            def toggle_pause():
                simple._paused = not simple._paused
                if not simple._paused:
                    resumed.set()

            simple.toggle_pause.side_effect = toggle_pause
            demand.attach(simple)
            ready = threading.Event()
            stop_viz = mock.Mock()
            watch.reload_requested = mock.Mock(
                side_effect=lambda: ready.set() or False
            )
            worker = threading.Thread(
                target=bridge.serve,
                args=(mock.Mock(), watch, read_wakeup, stop_viz),
                kwargs={"demand": demand},
                daemon=True,
            )
            worker.start()
            try:
                self.assertTrue(ready.wait(2))
                self.assertTrue(simple._paused, "Initial demand did not pause playback")
                replacement = target.with_suffix(".tmp")
                replacement.write_text('{"need_render":false,"hdmi_enabled":true}', encoding="utf-8")
                os.replace(replacement, target)
                self.assertTrue(resumed.wait(2), "HDMI demand did not resume playback")
            finally:
                write_wakeup.shutdown(socket.SHUT_WR)
                worker.join(timeout=2)
            self.assertFalse(worker.is_alive())
            stop_viz.assert_not_called()

    def test_keys_reload_and_shutdown_wake_the_worker(self):
        read_wakeup, write_wakeup = socket.socketpair()
        with TemporaryDirectory() as tmp, read_wakeup, write_wakeup:
            path = Path(tmp) / "source-config.json"
            watch = SourceConfigWatch(SourceDefaults(config_path=path))
            bridge = KeyBridge()
            bridge._sock_path = str(Path(tmp) / "vizkeys.sock")
            listening = threading.Event()
            handled = threading.Event()
            reload_seen = threading.Event()
            running = threading.Event()
            reload = threading.Event()
            viz = mock.Mock()
            viz.running.side_effect = running.is_set
            viz.update.side_effect = handled.set
            reload_requested = watch.reload_requested

            def check_config():
                listening.set()
                changed = reload_requested()
                if changed:
                    reload_seen.set()
                return changed

            watch.reload_requested = mock.Mock(side_effect=check_config)
            worker = threading.Thread(
                target=bridge.serve, args=(viz, watch, read_wakeup, reload.set), daemon=True
            )
            worker.start()
            try:
                self.assertTrue(listening.wait(2), "Key socket never began listening")
                with (
                    socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as partial,
                    socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as key,
                ):
                    partial.connect(bridge._sock_path)
                    partial.sendall(b'{"code":')
                    (Path(tmp) / "unrelated").touch()
                    key.connect(bridge._sock_path)
                    key.sendall(b'{"code":"KeyA","mods":0}\n')
                    self.assertTrue(handled.wait(2), "An incomplete client blocked input")
                    viz.camera.yaw.assert_called_once_with(5.0)
                    watch.reload_requested.assert_called_once_with()

                    replacement = path.with_suffix(".tmp")
                    replacement.write_text("{}", encoding="utf-8")
                    os.replace(replacement, path)
                    self.assertTrue(reload_seen.wait(2), "The config watch missed the replacement")
                    self.assertFalse(reload.is_set(), "Native run() would reset an early stop")
                    running.set()
                    self.assertTrue(reload.wait(2), "Atomic replacement did not stop the viewer")
            finally:
                write_wakeup.shutdown(socket.SHUT_WR)
                worker.join(timeout=2)
            self.assertFalse(worker.is_alive(), "The shutdown wakeup did not stop the worker")
            self.assertFalse(Path(bridge._sock_path).exists())

    def test_wait_for_apply_observes_a_direct_write(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "source-config.json"
            path.write_text("{}", encoding="utf-8")
            watch = SourceConfigWatch(SourceDefaults(config_path=path))
            waiting = threading.Event()
            reload_requested = watch.reload_requested

            def check_config():
                waiting.set()
                return reload_requested()

            watch.reload_requested = check_config
            worker = threading.Thread(target=wait_for_source_config_change, args=(watch,), daemon=True)
            worker.start()
            self.assertTrue(waiting.wait(2), "The config watch did not start")
            path.write_text('{"source_enabled":false}', encoding="utf-8")
            worker.join(timeout=2)
            self.assertFalse(worker.is_alive(), "Closing the config file did not wake the watcher")


if __name__ == "__main__":
    unittest.main()
