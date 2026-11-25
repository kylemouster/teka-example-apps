"""Sensor startup recovery without sensor hardware or the visualization SDK."""

from pathlib import Path
import json
import queue
import select
import subprocess
import sys
from tempfile import TemporaryDirectory
import threading
from types import ModuleType, SimpleNamespace
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
sdk = ModuleType("ouster.sdk")
sdk.open_source = mock.Mock()
sdk.osf = mock.Mock()
viz = ModuleType("ouster.sdk.viz")
for name in ("Image", "Label", "PointViz", "SimpleViz", "WindowCtx"):
    setattr(viz, name, mock.Mock())
viz.core = ModuleType("ouster.sdk.viz.core")
viz.core.add_default_controls = mock.Mock()
viz.core.LidarFrameViz = type("LidarFrameViz", (), {})
viz.core.LiveConsumer = type("LiveConsumer", (), {})
viz.model = ModuleType("ouster.sdk.viz.model")
viz.view_mode = ModuleType("ouster.sdk.viz.view_mode")
viz.view_mode.ReflMode = type("ReflMode", (), {})
pillow = ModuleType("PIL")
pillow.Image = mock.Mock()
with mock.patch.dict(sys.modules, {
    "ouster": ModuleType("ouster"),
    "ouster.sdk": sdk,
    "ouster.sdk.viz": viz,
    "ouster.sdk.viz.core": viz.core,
    "ouster.sdk.viz.model": viz.model,
    "ouster.sdk.viz.view_mode": viz.view_mode,
    "numpy": ModuleType("numpy"),
    "PIL": pillow,
}):
    import status_bar
    import viz_utils
    import viewer as world


def connection_error(reason="Could not connect to server"):
    return RuntimeError("CurlClient::execute_request failed for the url: "
                        "[http://sensor/api/v1/sensor/metadata/sensor_info] "
                        "with the error message: " + reason)


class StartupTests(unittest.TestCase):
    def setUp(self):
        self.now = 0
        self.watch = mock.Mock(reload_requested=mock.Mock(return_value=False))
        for name, replacement in (
            ("time", mock.Mock(monotonic=lambda: self.now, sleep=self.sleep)),
            ("set_runtime_status", mock.Mock()),
            ("_configure_sensor_process", mock.Mock()),
        ):
            patch = mock.patch.object(world, name, replacement)
            patch.start()
            self.addCleanup(patch.stop)
        patch = mock.patch("builtins.print")
        patch.start()
        self.addCleanup(patch.stop)

    def sleep(self, seconds):
        self.now += seconds

    def test_loads_source_config_from_service_state_directory(self):
        with TemporaryDirectory() as state, mock.patch.dict("os.environ", STATE_DIRECTORY=state):
            config = Path(state) / "source-config.json"
            config.write_text('{"sensor_hostname": "renamed-sensor"}', encoding="utf-8")
            watch = world.SourceConfigWatch()
            source = world.load_source_config(defaults=watch.defaults)
            self.assertEqual(source["sensor_hostname"], "renamed-sensor")

    def test_recovers_from_connection_and_timeout_failures(self):
        world._configure_sensor_process.side_effect = [
            connection_error(), connection_error("Couldn't connect to server"),
            connection_error("Timeout was reached"), None,
        ]
        world._configure_sensor_with_retry("sensor", self.watch)
        self.assertEqual(world._configure_sensor_process.call_count, 4)
        self.assertAlmostEqual(self.now, 6)
        world.set_runtime_status.assert_called_with("configuring", "Waiting for sensor connection to sensor")

    def test_other_errors_require_apply(self):
        for error in (RuntimeError("sensor did not accept defaults: udp_port_lidar=0"),
                      RuntimeError("CurlClient::execute_request failed for url: [sensor] with the code: [400]"),
                      connection_error("Could not resolve host")):
            with self.subTest(error=error):
                world._configure_sensor_process.side_effect = error
                with mock.patch.object(world, "wait_for_source") as wait:
                    with self.assertRaises(world.SourceConfigChanged):
                        world.main({"source": "sensor", "sensor_hostname": "sensor"}, self.watch)
                wait.assert_called_once_with(self.watch)
                world.set_runtime_status.assert_called_with("configuration_error", str(error))
                self.assertEqual(self.now, 0)

    def test_retry_budget_exhaustion_preserves_error(self):
        error = connection_error()
        world._configure_sensor_process.side_effect = error
        with self.assertRaises(RuntimeError) as raised:
            world._configure_sensor_with_retry("sensor", self.watch)
        self.assertIs(raised.exception, error)
        self.assertEqual(self.now, 60)
        self.assertEqual(world._configure_sensor_process.call_count, 30)

    def test_apply_interrupts_wait_without_waiting_for_another_apply(self):
        world._configure_sensor_process.side_effect = connection_error()
        self.watch.reload_requested.side_effect = lambda: self.now > 0
        with mock.patch.object(world, "wait_for_source") as wait:
            with self.assertRaises(world.SourceConfigChanged):
                world.main({"source": "sensor", "sensor_hostname": "sensor"}, self.watch)
        wait.assert_not_called()
        self.assertEqual(world._configure_sensor_process.call_count, 1)
        self.assertLessEqual(self.now, 0.2)

    def test_sigterm_interrupts_retry_wait(self):
        with subprocess.Popen([sys.executable, __file__, "--shutdown-child"],
                              stdout=subprocess.PIPE, text=True) as child:
            try:
                self.assertTrue(select.select([child.stdout], [], [], 5)[0])
                self.assertEqual(child.stdout.readline().strip(), "waiting")
                child.terminate()
                self.assertEqual(child.wait(timeout=5), -15)
            finally:
                if child.poll() is None:
                    child.kill()


class ViewerTests(unittest.TestCase):
    def test_waiting_screen_updates_on_status_and_stops_on_apply(self):
        with TemporaryDirectory() as directory:
            directory = Path(directory)
            status = directory / "source-runtime.json"
            config = directory / "source-config.json"
            status.write_text('{"message": "Waiting"}', encoding="utf-8")
            watch = world.SourceConfigWatch(SimpleNamespace(config_path=config))
            messages = queue.Queue()
            active = threading.Event()
            active.set()
            exited = threading.Event()
            pointviz = mock.Mock()
            label = mock.Mock()
            label.set_text.side_effect = messages.put

            def running(value=None):
                if value is False:
                    active.clear()
                    exited.set()
                return active.is_set()

            def render():
                self.assertFalse(active.is_set())
                exited.clear()
                active.set()
                self.assertEqual(messages.get(timeout=3), "Waiting")
                replacement = status.with_suffix(".tmp")
                replacement.write_text('{"message": "Looking for a sensor"}', encoding="utf-8")
                replacement.replace(status)
                self.assertEqual(messages.get(timeout=3), "Looking for a sensor")
                config.write_text("{}", encoding="utf-8")
                self.assertTrue(exited.wait(3))

            pointviz.running.side_effect = running
            pointviz.run.side_effect = render
            with (
                mock.patch.object(status_bar, "PointViz", return_value=pointviz),
                mock.patch.object(status_bar, "Label", return_value=label),
                mock.patch.object(status_bar, "STATUS_PATH", status),
                mock.patch.object(status_bar, "glfw_library") as glfw,
                mock.patch.object(status_bar, "status_text", wraps=status_bar.status_text) as read,
                mock.patch.dict("os.environ", HELLO_OUSTER_WORLD_WAITING_LOGO=""),
            ):
                status_bar.wait_for_source(watch)
            self.assertEqual(read.call_count, 2)
            self.assertEqual(glfw.return_value.glfwPostEmptyEvent.call_count, 3)

    def test_controls_keep_source_metadata_and_discover_late_objects(self):
        class Frames(list):
            objects = ()

        metadata = SimpleNamespace(
            format=SimpleNamespace(zone_monitoring_enabled=True),
            zone_set=SimpleNamespace(zones=[object()]),
        )
        frames = Frames([SimpleNamespace(objects=())])
        simple = SimpleNamespace(_metadata=[metadata], _frame_viz=SimpleNamespace(_frame_set=frames))
        bridge = viz_utils.KeyBridge()
        with TemporaryDirectory() as directory, mock.patch.object(viz_utils, "RUNTIME_DIR", Path(directory)):
            controls = Path(directory) / "viz-controls.json"
            bridge.attach(simple, replay=True)
            bridge.update_controls()
            initial = json.loads(controls.read_text(encoding="utf-8"))
            self.assertEqual(initial, {"sensor_count": 1, "replay": True, "zones": True, "objects": False})
            simple._metadata = None
            frames[0].objects = [object()]
            bridge.update_controls()
            frames[0].objects = ()
            bridge.update_controls()
            self.assertEqual(json.loads(controls.read_text(encoding="utf-8")), {**initial, "objects": True})


if __name__ == "__main__":
    if sys.argv[1:] == ["--shutdown-child"]:
        world._configure_sensor_process = mock.Mock(side_effect=connection_error())
        world.set_runtime_status = lambda *_: print("waiting", flush=True)
        world._configure_sensor_with_retry("sensor", mock.Mock(reload_requested=lambda: False))
    else:
        unittest.main()
