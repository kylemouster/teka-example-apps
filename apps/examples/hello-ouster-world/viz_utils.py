"""PointViz helpers: key inject, VizProxy, TekaDisplayBridge.

Browser JPEG capture lives in the Rust backend (zwlr_screencopy). SimpleViz
does not read back the GL swapchain.
"""

from __future__ import annotations

import ctypes
import ctypes.util
import json
import os
import queue
import selectors
import socket
import threading
from contextlib import nullcontext
from pathlib import Path
from typing import Any, Callable, Optional

import ouster.sdk.viz.core as viz_core
from ouster.sdk.viz import PointViz, WindowCtx, model as viz_model
from ouster.sdk.viz.view_mode import ReflMode
import numpy as np

from source_config import FrameSetSourceType, watch_file_events

# Shared with Rust via HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR (systemd).
RUNTIME_DIR = Path(
    os.environ.get("HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR", "/run/hello-ouster-world")
)
# str(): Python 3.10 AF_UNIX bind/connect reject pathlib.Path.
VIZKEYS_SOCK = str(RUNTIME_DIR / "vizkeys.sock")


def glfw_library():
    lib_name = ctypes.util.find_library("glfw") or "libglfw.so.3"
    glfw = ctypes.CDLL(lib_name)
    glfw.glfwPostEmptyEvent.argtypes = []
    glfw.glfwPostEmptyEvent.restype = None
    return glfw


def stop_viz_when_running(viz, wakeup, stop_viz):
    # PointViz.run() sets running=True, so an early stop would be lost.
    wakeup.settimeout(0.1)
    while not viz.running():
        try:
            wakeup.recv(1)
        except TimeoutError:
            continue
        return
    stop_viz()


# SimpleViz calls add_default_controls(self._viz); pybind requires a real PointViz.
_ORIG_ADD_DEFAULT_CONTROLS = viz_core.add_default_controls


def _add_default_controls(viz: Any, *args: Any, **kwargs: Any) -> Any:
    real = getattr(viz, "_real", None)
    if type(viz).__name__ == "VizProxy" and real is not None:
        viz = real
    return _ORIG_ADD_DEFAULT_CONTROLS(viz, *args, **kwargs)


viz_core.add_default_controls = _add_default_controls  # type: ignore[assignment]

# GLFW key codes (PointViz handlers use these; letters equal uppercase ASCII).
_GLFW_DOM = {
    "Escape": 256,
    "Enter": 257,
    "Tab": 258,
    "Backspace": 259,
    "Insert": 260,
    "Delete": 261,
    "ArrowRight": 262,
    "ArrowLeft": 263,
    "ArrowDown": 264,
    "ArrowUp": 265,
    "PageUp": 266,
    "PageDown": 267,
    "Home": 268,
    "End": 269,
    "CapsLock": 280,
    "Space": 32,
    "Minus": 45,
    "Equal": 61,
    "Comma": 44,
    "Period": 46,
    "Slash": 47,
    "Quote": 39,
    "ShiftLeft": 340,
    "ShiftRight": 344,
    "ControlLeft": 341,
    "ControlRight": 345,
    "AltLeft": 342,
    "AltRight": 346,
    "MetaLeft": 343,
    "MetaRight": 347,
}
for _i, _ch in enumerate("0123456789"):
    _GLFW_DOM[f"Digit{_ch}"] = ord(_ch)
for _i, _ch in enumerate("ABCDEFGHIJKLMNOPQRSTUVWXYZ"):
    _GLFW_DOM[f"Key{_ch}"] = ord(_ch)
for _i in range(1, 13):
    _GLFW_DOM[f"F{_i}"] = 289 + _i


def dom_to_glfw_key(code: str, key: str) -> Optional[int]:
    if code in _GLFW_DOM:
        return _GLFW_DOM[code]
    if key and len(key) == 1:
        return ord(key.upper())
    named = {
        "Escape": 256,
        "Enter": 257,
        "Tab": 258,
        "Backspace": 259,
        "Delete": 261,
        "ArrowRight": 262,
        "ArrowLeft": 263,
        "ArrowDown": 264,
        "ArrowUp": 265,
        " ": 32,
    }
    return named.get(key)


class StreamTarget:
    """Reads whether Mission Control still wants frames from the viz.

    Rust writes ``stream_target.json`` with active/need_render, stream size,
    and max framerate.
    """

    _DEFAULT = {"active": False, "need_render": True}

    def __init__(self, path: Path | None = None) -> None:
        self.path = path if path is not None else RUNTIME_DIR / "stream_target.json"

    def read(self) -> dict:
        try:
            data = json.loads(self.path.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                return data
        except (OSError, json.JSONDecodeError):
            pass
        return dict(self._DEFAULT)


class VizPid:
    """Publishes this process pid so Rust can detect stale SimpleViz processes."""

    def __init__(self, path: Path | None = None) -> None:
        self.path = path if path is not None else RUNTIME_DIR / "viz.pid"

    def write(self) -> None:
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            self.path.write_text(str(os.getpid()), encoding="utf-8")
        except OSError as exc:
            print(f"hello-ouster-world: pid file write failed: {exc!r}", flush=True)

    def clear(self) -> None:
        try:
            if self.path.is_file() and self.path.read_text(encoding="utf-8").strip() == str(
                os.getpid()
            ):
                self.path.unlink()
        except OSError:
            pass

class DemandController:
    """Pauses SimpleViz when nobody is watching (HDMI idle and browser closed)."""

    def __init__(self, stream_target: StreamTarget | None = None) -> None:
        self._stream_target = stream_target or StreamTarget()
        self._simple: Any = None
        self._last_need: Optional[bool] = None

    def attach(self, simple: Any) -> None:
        self._simple = simple

    def events(self):
        return watch_file_events(self._stream_target.path)

    def _set_paused(self, simple: Any, paused: bool) -> None:
        """Match SimpleViz.toggle_pause without flipping incorrectly."""
        cv = getattr(simple, "_cv", None)
        if cv is None:
            if bool(getattr(simple, "_paused", False)) != paused:
                simple.toggle_pause()
            return
        with cv:
            if bool(getattr(simple, "_paused", False)) == paused:
                return
            simple._paused = paused
            try:
                simple._update_right_osd()
            except Exception:
                pass
            if not paused:
                cv.notify()

    def refresh(self) -> None:
        target = self._stream_target.read()
        # Keep playing until Rust publishes demand.
        need = bool(target.get("need_render", True)) or bool(target.get("hdmi_enabled"))
        if self._simple is None or need == self._last_need:
            return
        try:
            self._set_paused(self._simple, not need)
        except Exception as exc:  # noqa: BLE001
            print(f"hello-ouster-world: demand control error: {exc!r}", flush=True)
            return
        if not need:
            print("hello-ouster-world: pause SimpleViz (no display consumers)", flush=True)
        elif self._last_need is False:
            print("hello-ouster-world: resume SimpleViz (need_render)", flush=True)
        self._last_need = need


class KeyBridge:
    """Forwards keyboard input from the browser Display panel into PointViz.

    The event worker applies browser keys while the SDK renders on the main thread.
    """

    def __init__(self) -> None:
        self._handlers: list = []
        self._sock_path = VIZKEYS_SOCK
        self._orthographic = False
        self._fov_levels = (30, 45, 60, 75, 90, 105, 120, 135, 150)
        self._fov_index = 4
        self._simple: Any = None
        self._replay = False
        self._controls: dict = {}

    def attach(self, simple: Any, *, replay: bool) -> None:
        self._simple = simple
        self._replay = replay
        metas = simple._metadata
        self._source_controls = {
            "sensor_count": len(metas),
            "replay": replay,
            "zones": any(meta.format.zone_monitoring_enabled and meta.zone_set is not None
                         and bool(meta.zone_set.zones) for meta in metas),
        }
        self._controls = {}

    def update_controls(self) -> None:
        if self._simple is None or self._controls.get("objects"):
            return
        frames = self._simple._frame_viz._frame_set
        objects = bool(frames.objects) or any(
            bool(frame.objects) for frame in frames if frame is not None
        )
        if self._controls and not objects:
            return
        controls = {**self._source_controls, "objects": objects}
        path = RUNTIME_DIR / "viz-controls.json"
        tmp = path.with_suffix(".tmp")
        try:
            tmp.write_text(json.dumps(controls), encoding="utf-8")
            os.replace(tmp, path)
            self._controls = controls
        except OSError as exc:
            print(f"hello-ouster-world: viz controls write failed: {exc!r}", flush=True)

    def _key_allowed(self, key: int, mods: int) -> bool:
        if key == 256 or (key, mods) in {
            (ord("/"), 1), (ord("X"), 1), (ord("X"), 2), (ord("Z"), 1),
            (ord("V"), 0), (ord("V"), 1), (ord("6"), 0), (ord("7"), 0),
            (ord("J"), 0), (ord("J"), 1), (ord("K"), 0), (ord("K"), 1),
            (ord("G"), 0), (ord("G"), 1),
        }:
            return False
        if not self._replay and key in (ord(","), ord("."), ord("H")):
            return False
        if not self._controls.get("objects") and (key, mods) in {
            (ord("C"), 2), (ord("C"), 3), (ord("5"), 0),
        }:
            return False
        if not self._controls.get("zones") and (key, mods) in {(ord("Y"), 0), (ord("Y"), 2)}:
            return False
        if mods == 2 and ord("1") <= key <= ord("9"):
            return key - ord("1") < self._controls.get("sensor_count", 0)
        return True

    def push_handler(self, handler: Callable) -> None:
        self._handlers.append(handler)

    @staticmethod
    def _cameras(viz: Any) -> list:
        # Publish the pending camera through update(); rendering owns current_camera.
        return [viz.camera]

    def _move_camera(self, viz: Any, key: int, amount: float) -> bool:
        cams = self._cameras(viz)
        if not cams:
            return False
        if key == ord("A"):
            for cam in cams:
                cam.yaw(amount)
            return True
        if key == ord("D"):
            for cam in cams:
                cam.yaw(-amount)
            return True
        if key == ord("W"):
            for cam in cams:
                cam.pitch(amount)
            return True
        if key == ord("S"):
            for cam in cams:
                cam.pitch(-amount)
            return True
        if key == ord("="):
            for cam in cams:
                cam.dolly(amount)
            return True
        if key == ord("-"):
            for cam in cams:
                cam.dolly(-amount)
            return True
        if key == ord("Q"):
            for cam in cams:
                cam.roll(amount)
            return True
        if key == ord("E"):
            for cam in cams:
                cam.roll(-amount)
            return True
        return False

    def _apply_default_controls(self, viz: Any, key: int, mods: int) -> None:
        """Mirror PointViz.add_default_controls for remote inject."""
        if mods == 0:
            if self._move_camera(viz, key, 5.0):
                return
            if key == ord("0"):
                self._orthographic = not self._orthographic
                for cam in self._cameras(viz):
                    cam.set_orthographic(self._orthographic)
                return
            if key == 256:  # Escape — ignore remotely (would stop the viz)
                return
        elif mods == 1:  # SHIFT
            if self._move_camera(viz, key, 0.3):
                return
            if key == ord("R"):
                for cam in self._cameras(viz):
                    cam.reset()
                return
        elif mods == 2:  # CONTROL
            if key in (ord("-"), ord("=")):
                if not self._orthographic:
                    if key == ord("="):
                        self._fov_index = (self._fov_index + len(self._fov_levels) - 1) % len(
                            self._fov_levels
                        )
                    else:
                        self._fov_index = (self._fov_index + 1) % len(self._fov_levels)
                    fov = float(self._fov_levels[self._fov_index])
                    for cam in self._cameras(viz):
                        cam.set_fov(fov)
                return
            if key == ord("R"):
                for cam in self._cameras(viz):
                    cam.birds_eye_view()

    def _handle_line(self, viz: Any, line: bytes) -> None:
        try:
            msg = json.loads(line.decode("utf-8"))
            if not isinstance(msg, dict):
                return
            key = dom_to_glfw_key(str(msg.get("code") or ""), str(msg.get("key") or ""))
            mods = int(msg.get("mods") or 0)
        except (ValueError, TypeError, OverflowError):
            return
        if key is None or not self._key_allowed(key, mods):
            return
        try:
            self._apply_default_controls(viz, key, mods)
        except Exception as exc:  # noqa: BLE001
            print(f"hello-ouster-world: camera key inject error: {exc!r}", flush=True)
        ctx = WindowCtx()
        for handler in reversed(self._handlers.copy()):
            try:
                keep = handler(ctx, key, mods)
            except Exception as exc:  # noqa: BLE001
                print(f"hello-ouster-world: key handler error: {exc!r}", flush=True)
                break
            if keep is False:
                break
        viz.update()

    def serve(self, viz, config_watch, wakeup, stop_viz, *, demand=None) -> None:
        path = Path(self._sock_path)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.unlink(missing_ok=True)
        watch = config_watch.events() if config_watch is not None else nullcontext()
        watch_demand = demand.events() if demand is not None else nullcontext()
        with (
            socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server,
            selectors.DefaultSelector() as selector,
            watch as inotify,
            watch_demand as demand_events,
        ):
            server.bind(self._sock_path)
            try:
                server.listen(4)
                server.setblocking(False)
                selector.register(server, selectors.EVENT_READ)
                selector.register(wakeup, selectors.EVENT_READ)
                if inotify is not None:
                    selector.register(inotify, selectors.EVENT_READ)
                if demand_events is not None:
                    selector.register(demand_events, selectors.EVENT_READ)
                    demand.refresh()
                print(f"hello-ouster-world: vizkeys listening on {self._sock_path}", flush=True)

                reload = config_watch is not None and config_watch.reload_requested()
                while not reload:
                    ready = [key for key, _ in selector.select()]
                    if any(key.fileobj is wakeup for key in ready):
                        return
                    if (
                        inotify is not None
                        and any(key.fileobj is inotify for key in ready)
                        and inotify.read_events()
                    ):
                        reload = config_watch.reload_requested()
                        if reload:
                            break
                    for key in ready:
                        if key.fileobj is server:
                            try:
                                conn, _ = server.accept()
                            except BlockingIOError:
                                continue
                            conn.setblocking(False)
                            selector.register(conn, selectors.EVENT_READ, bytearray())
                        elif key.fileobj is demand_events:
                            if demand_events.read_events():
                                demand.refresh()
                        elif key.data is not None:
                            self._read_keys(viz, selector, key)

                print("hello-ouster-world: source-config changed; stopping viz", flush=True)
                stop_viz_when_running(viz, wakeup, stop_viz)
            finally:
                for key in selector.get_map().values():
                    if key.data is not None:
                        key.fileobj.close()
                path.unlink(missing_ok=True)

    def _read_keys(self, viz, selector, key) -> None:
        conn = key.fileobj
        try:
            chunk = conn.recv(4096)
        except BlockingIOError:
            return
        except OSError:
            chunk = b""
        if not chunk:
            selector.unregister(conn)
            conn.close()
            return
        *lines, tail = (key.data + chunk).split(b"\n")
        key.data[:] = tail
        for line in lines:
            self._handle_line(viz, line)


class VizProxy:
    """Thin wrapper around PointViz for remote keys and config reload.

    PointViz's pybind methods cannot be overridden in place, so SimpleViz
    gets this proxy instead: run starts the render loop and config-reload
    watcher, and key handlers also register with KeyBridge.
    ``add_default_controls`` is unwrapped to the real PointViz at module load.
    """

    def __init__(
        self,
        real: PointViz,
        on_run: Callable[[Any], None],
        keys: KeyBridge,
    ):
        object.__setattr__(self, "_real", real)
        object.__setattr__(self, "_on_run", on_run)
        object.__setattr__(self, "_keys", keys)

    @property
    def __class__(self) -> type:
        # The SDK registers frame controls only for isinstance(viz, PointViz).
        return type(self._real)

    def __setattr__(self, name: str, value: Any) -> None:
        setattr(self._real, name, value)

    def push_key_handler(self, handler: Callable) -> None:
        self._keys.push_handler(handler)
        self._real.push_key_handler(handler)

    def run(self) -> None:
        self._on_run(self._real)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._real, name)


class LatestLiveConsumer(viz_core.LiveConsumer):
    def _LiveConsumer__consume(self):
        for frames in self._iterable:
            if self._stopped.is_set():
                break
            try:
                self._queue.put_nowait(frames)
            except queue.Full:
                try:
                    self._queue.get_nowait()
                except queue.Empty:
                    pass
                else:
                    if self._should_count_dropped_frame_method():
                        self._dropped_frames += 1
                # Only this thread enqueues; the viewer can only free space.
                self._queue.put_nowait(frames)
        self._stopped.set()


class ReflectivityMode(ReflMode):
    def _prepare_data(self, frame, return_num=0):
        if self._normalized_refl and self.enabled(frame, return_num):
            field = frame.field(self._fields[return_num])
            if field.dtype == np.uint8:
                return field
        return super()._prepare_data(frame, return_num)


# SimpleViz has no consumer factory; confine these SDK overrides to the app process.
viz_core.LiveConsumer = LatestLiveConsumer
viz_model.ReflMode = ReflectivityMode


class PointCloudViz(viz_core.LidarFrameViz):
    def __init__(self, metadata, point_viz, on_first_frame=None):
        self._on_first_frame = on_first_frame
        self.on_frame: Optional[Callable[[], None]] = None
        # Default SimpleViz accumulators grow trajectory buffers even with accumulation off.
        super().__init__(
            metadata, point_viz,
            imu_viz_config=viz_core.ImuVisualizationConfig("none"),
            _buflen=0,
            _add_default_controls=False,
        )

        discover_modes = self._model._amend_view_modes_all
        known_fields = [set() for _ in metadata]

        def amend_view_modes(frames):
            fields = [
                set(frame.fields) if frame is not None else set() for frame in frames
            ]
            # Non-pixel fields never get view modes, so the SDK retries them every scan.
            if any(current - known for current, known in zip(fields, known_fields)):
                discover_modes(frames)
                for known, current in zip(known_fields, fields):
                    known.update(current)

        self._model._amend_view_modes_all = amend_view_modes

    def update(self, *args, **kwargs):
        super().update(*args, **kwargs)
        if self.on_frame is not None:
            self.on_frame()
        if self._on_first_frame is not None:
            self._on_first_frame()
            self._on_first_frame = None

    def _update_fine_frame_trajectory(self):
        # The SDK allocates clouds and axes even when their display is disabled.
        if self._track_view_mode == self.TrackViewMode.TRACK_PLUS_PER_FRAME_TRAJECTORY:
            super()._update_fine_frame_trajectory()


class TekaDisplayBridge:
    """Share one PointViz window between the browser and HDMI output."""

    def __init__(self, source_type: FrameSetSourceType) -> None:
        self.source_type = FrameSetSourceType(source_type)
        self.rate: Optional[float] = (
            1.0 if self.source_type is FrameSetSourceType.LOCAL_FILE else None
        )
        self.pointviz: Any = None
        self._source: Any = None
        self._keys: Optional[KeyBridge] = None
        self._demand: Optional[DemandController] = None
        self._config_watch: Any = None

    def __enter__(self) -> "TekaDisplayBridge":
        self._keys = KeyBridge()
        self._demand = DemandController()
        self.pointviz = self._build_pointviz()
        return self

    def __exit__(self, *exc: Any) -> None:
        if self._source is not None:
            close = getattr(self._source, "close", None)
            if callable(close):
                try:
                    close()
                except Exception:
                    pass
            self._source = None
        self._keys = None
        self._demand = None
        self._destroy_pointviz()
        return None

    def prepare(self, simple: Any, source: Any, *, config_watch: Any = None) -> None:
        """After SimpleViz is constructed: bind source, keys, and status."""
        self._config_watch = config_watch
        self._source = source

        assert self.pointviz is not None and self._demand is not None
        assert self._keys is not None
        self._keys.attach(simple, replay=self.source_type is FrameSetSourceType.LOCAL_FILE)
        self._keys.update_controls()
        simple._frame_viz.on_frame = self._keys.update_controls
        self._demand.attach(simple)

    def _destroy_pointviz(self) -> None:
        viz = self.pointviz
        self.pointviz = None
        if viz is None:
            return
        for name, arg in (("running", False), ("visible", False)):
            try:
                getattr(viz, name)(arg)
            except Exception:
                pass

    def _build_pointviz(self) -> VizProxy:
        print("hello-ouster-world: constructing PointViz proxy", flush=True)
        real = PointViz(
            "Ouster Viz", window_width=1920, window_height=1080, borderless=True
        )
        # OS pointer is a second cursor on top of SimpleViz crosshairs and
        # JPEG-smears in the browser stream. Keep the crosshairs only.
        try:
            real.cursor_visible(False)
        except Exception as exc:  # noqa: BLE001
            print(f"hello-ouster-world: cursor_visible failed: {exc!r}", flush=True)
        assert self._keys is not None
        return VizProxy(real, self._run_with_capture, self._keys)

    def _run_with_capture(self, viz: Any) -> None:
        """Run the native renderer alongside the app's event worker."""
        print("hello-ouster-world: PointViz.run", flush=True)
        assert self._keys is not None
        keys = self._keys
        post_empty_event = None
        viz.running(True)
        viz.visible(True)
        try:
            viz.cursor_visible(False)
            viz.run_once()
            glfw = glfw_library()
            glfw.glfwSwapInterval.argtypes = [ctypes.c_int]
            glfw.glfwSwapInterval.restype = None
            glfw.glfwSwapInterval(1)
            post_empty_event = glfw.glfwPostEmptyEvent
        except Exception as exc:  # noqa: BLE001
            print(f"hello-ouster-world: viz setup failed: {exc!r}", flush=True)

        viz.running(False)

        def stop_viz():
            viz.running(False)
            if post_empty_event is not None:
                post_empty_event()

        read_wakeup, write_wakeup = socket.socketpair()
        with read_wakeup, write_wakeup:
            def watch_loop():
                try:
                    keys.serve(
                        viz, self._config_watch, read_wakeup, stop_viz, demand=self._demand
                    )
                except Exception as exc:  # noqa: BLE001
                    print(f"hello-ouster-world: viz event loop error: {exc!r}", flush=True)

            watch_thread = threading.Thread(
                name="viz-events", target=watch_loop, daemon=True
            )
            watch_thread.start()
            try:
                # The native loop releases the GIL while rendering.
                type(viz).run(viz)
            finally:
                write_wakeup.shutdown(socket.SHUT_WR)
                viz.running(False)
                viz.visible(False)
                watch_thread.join()
