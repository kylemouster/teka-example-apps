"""Show live source status on the kiosk while PointViz is waiting."""

import json
import os
import time
from pathlib import Path

import numpy as np
from ouster.sdk.viz import Image, Label, PointViz
from PIL import Image as PillowImage

from source_config import wait_for_source_config_change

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
    viz.running(True)
    viz.visible(True)
    message = None
    try:
        while viz.running() and not config_watch.reload_requested():
            current = status_text()
            if current != message:
                label.set_text(current)
                viz.update()
                message = current
            viz.run_once()
            time.sleep(0.05)
    finally:
        viz.visible(False)
        viz.running(False)
