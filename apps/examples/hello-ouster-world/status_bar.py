"""Show live source status on the kiosk while PointViz is waiting."""

import json
import os
import select
import socket
import threading
from contextlib import ExitStack
from pathlib import Path

import numpy as np
from ouster.sdk.viz import Image, Label, PointViz
from PIL import Image as PillowImage

from source_config import wait_for_source_config_change, watch_file_events
from viz_utils import glfw_library, stop_viz_when_running

STATUS_PATH = Path(
    os.environ.get("HELLO_OUSTER_WORLD_XDG_RUNTIME_DIR", "/run/hello-ouster-world")
) / "source-runtime.json"


def status_text() -> str:
    try:
        status = json.loads(STATUS_PATH.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        status = {}
    return " ".join(str(status.get("message") or "Starting sensor discovery").split())


def wait_for_source(config_watch) -> None:
    try:
        # Match the headless Cage output before Wayland configures the window.
        viz = PointViz(
            "Ouster Viz", window_width=1920, window_height=1080, borderless=True
        )
    except RuntimeError:
        wait_for_source_config_change(config_watch)
        return

    label = Label("", 0.05, 0.90)
    viz.add(label)
    logo_path = os.environ.get("HELLO_OUSTER_WORLD_WAITING_LOGO")
    if logo_path:
        with PillowImage.open(logo_path) as image:
            logo = Image()
            logo.set_image(np.asarray(image.convert("RGBA")))
        logo.set_position(-0.72, 0.72, -0.18, 0.18)
        viz.add(logo)

    viz.cursor_visible(False)
    viz.running(False)
    try:
        post_empty_event = glfw_library().glfwPostEmptyEvent
    except (OSError, AttributeError):
        post_empty_event = None

    def wake_viz():
        if post_empty_event is not None:
            post_empty_event()

    def stop_viz():
        viz.running(False)
        wake_viz()

    watch_failed = False
    with ExitStack() as stack:
        try:
            status_events = stack.enter_context(watch_file_events(STATUS_PATH))
        except OSError as exc:
            print(f"hello-ouster-world: status watch failed: {exc!r}", flush=True)
            wait_for_source_config_change(config_watch)
            return
        config_events = stack.enter_context(config_watch.events())
        read_wakeup, write_wakeup = socket.socketpair()
        stack.enter_context(read_wakeup)
        stack.enter_context(write_wakeup)

        def watch():
            nonlocal watch_failed
            try:
                poll = select.poll()
                wake_fd, config_fd, status_fd = (
                    source.fileno() for source in (read_wakeup, config_events, status_events)
                )
                for fd in (wake_fd, config_fd, status_fd):
                    poll.register(fd, select.POLLIN)
                message = None
                changed = True
                while not config_watch.reload_requested():
                    if changed:
                        current = status_text()
                        if current != message:
                            label.set_text(current)
                            viz.update()
                            message = current
                            wake_viz()
                    ready = dict(poll.poll())
                    if wake_fd in ready:
                        return
                    if config_fd in ready:
                        config_events.read_events()
                    changed = status_fd in ready and status_events.read_events()
            except Exception as exc:  # noqa: BLE001
                print(f"hello-ouster-world: status watch failed: {exc!r}", flush=True)
                watch_failed = True
            stop_viz_when_running(viz, read_wakeup, stop_viz)

        worker = threading.Thread(name="viz-status", target=watch, daemon=True)
        worker.start()
        try:
            viz.run()
        finally:
            write_wakeup.close()
            worker.join()
            viz.visible(False)
            viz.running(False)
    if watch_failed:
        wait_for_source_config_change(config_watch)
