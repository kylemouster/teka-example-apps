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
import socket
import threading
import time
from pathlib import Path
from typing import Any, Callable, Optional

import ouster.sdk.viz.core as viz_core
from ouster.sdk.viz import PointViz, WindowCtx, model as viz_model
from ouster.sdk.viz.view_mode import ReflMode
import numpy as np

from source_config import FrameSetSourceType

# Shared with Rust via HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR (systemd).
RUNTIME_DIR = Path(
    os.environ.get("HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR", "/run/hello-ouster-world")
)
# str(): Python 3.10 AF_UNIX bind/connect reject pathlib.Path.
VIZKEYS_SOCK = str(RUNTIME_DIR / "vizkeys.sock")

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
    and max framerate; capture and pause logic poll that file.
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
    """Pauses SimpleViz when nobody is watching (HDMI idle and browser closed).

    Polls StreamTarget and toggles pause so playback does not burn GPU for
    an unused stream.
    """

    def __init__(self, stream_target: StreamTarget | None = None) -> None:
        self._stream_target = stream_target or StreamTarget()
        self._simple: Any = None
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
        self._idle = False
        self._lock = threading.Lock()

    def attach(self, simple: Any) -> None:
        with self._lock:
            self._simple = simple

    def start(self) -> None:
        self._stop.clear()
        self._thread = threading.Thread(
            name="viz-demand", target=self._loop, daemon=True
        )
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None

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

    def _loop(self) -> None:
        last_need: Optional[bool] = None
        while not self._stop.is_set():
            target = self._stream_target.read()
            # Default True so we keep playing until Rust publishes demand.
            need = bool(target.get("need_render", True)) or bool(
                target.get("hdmi_enabled")
            )
            with self._lock:
                simple = self._simple
            if simple is not None and need != last_need:
                try:
                    if need:
                        self._set_paused(simple, False)
                        if self._idle:
                            print(
                                "hello-ouster-world: resume SimpleViz (need_render)",
                                flush=True,
                            )
                        self._idle = False
                    else:
                        self._set_paused(simple, True)
                        if not self._idle:
                            print(
                                "hello-ouster-world: pause SimpleViz (no display consumers)",
                                flush=True,
                            )
                        self._idle = True
                    last_need = need
                except Exception as exc:  # noqa: BLE001
                    print(f"hello-ouster-world: demand control error: {exc!r}", flush=True)
            self._stop.wait(0.25)


class KeyBridge:
    """Forwards keyboard input from the browser Display panel into PointViz.

    Rust writes key events to a Unix socket; this class queues them and
    applies them on the viz thread (including default camera controls).
    """

    def __init__(self) -> None:
        self._handlers: list = []
        self._q: queue.Queue = queue.Queue(maxsize=64)
        self._stop = threading.Event()
        self._thread: Optional[threading.Thread] = None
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

    def _update_controls(self) -> None:
        if self._simple is None:
            return
        metas = self._simple._metadata
        frames = self._simple._frame_viz._frame_set
        controls = {
            "sensor_count": len(metas),
            "replay": self._replay,
            "objects": self._controls.get("objects", False) or bool(frames.objects)
            or any(bool(frame.objects) for frame in frames if frame is not None),
            "zones": any(meta.format.zone_monitoring_enabled and meta.zone_set is not None
                         and bool(meta.zone_set.zones) for meta in metas),
        }
        if controls == self._controls:
            return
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

    def start(self) -> None:
        self._stop.clear()
        self._thread = threading.Thread(
            name="vizkeys-listen", target=self._listen_loop, daemon=True
        )
        self._thread.start()

    def close(self) -> None:
        self._stop.set()
        try:
            if os.path.exists(self._sock_path):
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                try:
                    s.connect(self._sock_path)
                except OSError:
                    pass
                finally:
                    s.close()
        except OSError:
            pass
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None
        try:
            os.unlink(self._sock_path)
        except OSError:
            pass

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

    def flush(self, viz: Any) -> None:
        """Apply queued keys independently of frame processing."""
        self._update_controls()
        while True:
            try:
                key, mods = self._q.get_nowait()
            except queue.Empty:
                break
            if not self._key_allowed(key, mods):
                continue
            try:
                self._apply_default_controls(viz, int(key), int(mods))
            except Exception as exc:  # noqa: BLE001
                print(f"hello-ouster-world: camera key inject error: {exc!r}", flush=True)
            ctx = WindowCtx()
            for handler in reversed(self._handlers.copy()):
                try:
                    keep = handler(ctx, int(key), int(mods))
                except Exception as exc:  # noqa: BLE001
                    print(f"hello-ouster-world: key handler error: {exc!r}", flush=True)
                    break
                if keep is False:
                    break
            viz.update()

    def _listen_loop(self) -> None:
        try:
            os.makedirs(os.path.dirname(self._sock_path) or ".", exist_ok=True)
        except OSError:
            pass
        try:
            os.unlink(self._sock_path)
        except OSError:
            pass
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            srv.bind(self._sock_path)
            srv.listen(4)
            srv.settimeout(1.0)
            print(f"hello-ouster-world: vizkeys listening on {self._sock_path}", flush=True)
            while not self._stop.is_set():
                try:
                    conn, _ = srv.accept()
                except socket.timeout:
                    continue
                except OSError:
                    if self._stop.is_set():
                        break
                    continue
                with conn:
                    buf = b""
                    conn.settimeout(1.0)
                    while not self._stop.is_set():
                        try:
                            chunk = conn.recv(4096)
                        except socket.timeout:
                            continue
                        except OSError:
                            break
                        if not chunk:
                            break
                        buf += chunk
                        while b"\n" in buf:
                            line, buf = buf.split(b"\n", 1)
                            self._handle_line(line)
        finally:
            try:
                srv.close()
            except OSError:
                pass
            try:
                os.unlink(self._sock_path)
            except OSError:
                pass

    def _handle_line(self, line: bytes) -> None:
        try:
            msg = json.loads(line.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            return
        if not isinstance(msg, dict):
            return
        code = str(msg.get("code") or "")
        key = str(msg.get("key") or "")
        mods = int(msg.get("mods") or 0)
        glfw_key = dom_to_glfw_key(code, key)
        if glfw_key is None:
            return
        try:
            self._q.put_nowait((glfw_key, mods))
        except queue.Full:
            try:
                _ = self._q.get_nowait()
            except queue.Empty:
                pass
            try:
                self._q.put_nowait((glfw_key, mods))
            except queue.Full:
                pass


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
    def __init__(self, metadata, point_viz):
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
        self._start_bridges()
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
        self._close_bridges()
        self._destroy_pointviz()
        return None

    def prepare(self, simple: Any, source: Any, *, config_watch: Any = None) -> None:
        """After SimpleViz is constructed: bind source, keys, and status."""
        self._config_watch = config_watch
        self._source = source

        assert self.pointviz is not None and self._demand is not None
        assert self._keys is not None
        self._keys.attach(simple, replay=self.source_type is FrameSetSourceType.LOCAL_FILE)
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

    def _start_bridges(self) -> None:
        stream_target = StreamTarget()
        self._keys = KeyBridge()
        self._demand = DemandController(stream_target)
        for bridge in (self._keys, self._demand):
            bridge.start()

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
        """Run PointViz while watching source configuration."""
        print("hello-ouster-world: PointViz.run", flush=True)
        stop = threading.Event()

        def watch_loop() -> None:
            while not stop.is_set():
                try:
                    if not viz.running():
                        break
                    assert self._keys is not None
                    self._keys.flush(viz)
                    watch = self._config_watch
                    if watch is not None and watch.reload_requested():
                        print(
                            "hello-ouster-world: source-config changed; stopping viz",
                            flush=True,
                        )
                        try:
                            viz.running(False)
                        except Exception as exc:  # noqa: BLE001
                            print(
                                f"hello-ouster-world: reload stop failed: {exc!r}",
                                flush=True,
                            )
                        break
                    stop.wait(0.02)
                except Exception as exc:  # noqa: BLE001
                    print(
                        f"hello-ouster-world: viz watch loop error: {exc!r}",
                        flush=True,
                    )
                    stop.wait(0.02)

        try:
            viz.cursor_visible(False)
            viz.running(True)
            viz.visible(True)
        except Exception as exc:  # noqa: BLE001
            print(f"hello-ouster-world: visible/running failed: {exc!r}", flush=True)

        watch_thread = threading.Thread(
            name="viz-config-watch", target=watch_loop, daemon=True
        )
        watch_thread.start()
        try:
            try:
                viz.run_once()
                lib_name = ctypes.util.find_library("glfw") or "libglfw.so.3"
                glfw = ctypes.CDLL(lib_name)
                glfw.glfwSwapInterval.argtypes = [ctypes.c_int]
                glfw.glfwSwapInterval.restype = None
                glfw.glfwSwapInterval(1)
            except Exception as exc:  # noqa: BLE001
                print(
                    f"hello-ouster-world: glfwSwapInterval failed: {exc!r}",
                    flush=True,
                )
            # The native loop releases the GIL while rendering.
            type(viz).run(viz)
        finally:
            stop.set()
            try:
                viz.running(False)
            except Exception:
                pass
            try:
                viz.visible(False)
            except Exception:
                pass
            watch_thread.join(timeout=2.0)
            self._close_bridges()

    def _close_bridges(self) -> None:
        for obj in (self._keys, self._demand):
            if obj is None:
                continue
            try:
                obj.close()
            except Exception:
                pass
        self._keys = None
        self._demand = None
