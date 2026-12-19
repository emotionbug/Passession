#!/usr/bin/env python3
"""Compare full, sparse and worker-completed glyph uploads on the same X11 EGL renderer."""

import argparse
import array
import ctypes as c
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time
from typing import NamedTuple

TITLE = "Makepad glyph upload probe"
TRACE = re.compile(r"\btexture_uploads=(\d+) texture_upload_bytes=(\d+)\b")


def capture():
    window = subprocess.check_output(["xwininfo", "-name", TITLE], text=True)
    drawable = int(re.search(r"Window id: (0x[0-9a-f]+)", window)[1], 16)
    width = int(re.search(r"Width: (\d+)", window)[1])
    height = int(re.search(r"Height: (\d+)", window)[1])
    lib = c.CDLL("libX11.so.6")
    lib.XOpenDisplay.argtypes, lib.XOpenDisplay.restype = (c.c_char_p,), c.c_void_p
    lib.XGetImage.argtypes = (
        c.c_void_p,
        c.c_ulong,
        c.c_int,
        c.c_int,
        c.c_uint,
        c.c_uint,
        c.c_ulong,
        c.c_int,
    )
    lib.XGetImage.restype = c.c_void_p
    lib.XGetPixel.argtypes = (c.c_void_p, c.c_int, c.c_int)
    lib.XGetPixel.restype = c.c_ulong
    lib.XDestroyImage.argtypes = (c.c_void_p,)
    lib.XCloseDisplay.argtypes = (c.c_void_p,)
    display = lib.XOpenDisplay(None)
    assert display, "no X11 display"
    try:
        image = lib.XGetImage(display, drawable, 0, 0, width, height, -1, 2)  # ZPixmap
        assert image, "could not read the probe window"
        try:
            # Do not compare alpha/padding in the X11 drawable.
            pixels = array.array(
                "I",
                (
                    lib.XGetPixel(image, x, y) & 0xFFFFFF
                    for y in range(height)
                    for x in range(width)
                ),
            )
            return width, height, pixels
        finally:
            lib.XDestroyImage(image)
    finally:
        lib.XCloseDisplay(display)


class Frame(NamedTuple):
    image: tuple[int, int, array.array]
    uploads: int
    size: int


def run(binary, emoji, profile, *, direct, reference=False):
    with tempfile.TemporaryDirectory(prefix="glyph-probe-", dir="target") as temporary:
        state = Path(temporary).resolve()
        env = os.environ.copy()
        for variable in (
            "PSESS_HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_STATE_HOME",
        ):
            directory = state / variable.lower()
            directory.mkdir()
            env[variable] = str(directory)
        desktop_data = Path(env["XDG_DATA_HOME"]) / "sh.paseo.sessions.desktop"
        desktop_data.mkdir()
        (desktop_data / "desktop-settings.json").write_text(
            '{"daemon":{"startDaemonIfNotRunning":false}}'
        )
        env.pop("SESSION_MANAGER", None)
        env["PSESS_FRAME_TRACE"] = "1"
        env["GLYPH_PROBE_EMOJI"] = str(emoji)
        env.pop("GLYPH_PROBE_FULL", None)
        env.pop("GLYPH_PROBE_DIRECT", None)
        if direct:
            env["GLYPH_PROBE_DIRECT"] = "1"
        if reference:
            env["GLYPH_PROBE_FULL"] = "1"
        if profile:
            env["MESA_GLES_VERSION_OVERRIDE"] = profile

        log = state / "probe.log"
        with log.open("w") as stderr, log.open() as stream:
            process = subprocess.Popen(
                ["dbus-run-session", "--", str(binary)],
                env=env,
                stdout=stderr,
                stderr=stderr,
            )
            try:
                frames = {}
                stages = set(range(4 if direct else 3))
                stage = None
                deadline = time.monotonic() + 12
                while time.monotonic() < deadline:
                    line = stream.readline()
                    if not line:
                        if process.poll() is not None:
                            break
                        time.sleep(0.02)
                        continue
                    if line.startswith("GLYPH_PROBE_STAGE="):
                        stage = int(line.split("=", 1)[1])
                    if match := TRACE.search(line):
                        uploads, count = map(int, match.groups())
                        if uploads:
                            assert stage in stages, (
                                f"unexpected upload at stage {stage}"
                            )
                            # A completion can cross the one-second reporting
                            # boundary. Keep its pixels and charge both transfers.
                            if previous := frames.get(stage):
                                uploads += previous.uploads
                                count += previous.size
                            frames[stage] = Frame(capture(), uploads, count)
                assert frames.keys() == stages, (
                    f"missing probe stages: {stages - frames.keys()}"
                )
                assert process.wait(timeout=4) == 0, "probe did not exit normally"
                return frames, log.read_text()
            except Exception:
                print(log.read_text(), end="")
                raise
            finally:
                if process.poll() is None:
                    # dbus-run-session cleans up its private daemon on child exit.
                    # Allow the fixture's short timeout to quit it first.
                    try:
                        process.wait(timeout=6)
                    except subprocess.TimeoutExpired:
                        process.terminate()
                        process.wait(timeout=3)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument(
        "--emoji-font",
        type=Path,
        default=Path("/usr/share/fonts/truetype/noto/NotoColorEmoji.ttf"),
    )
    parser.add_argument("--mesa-gles", choices=("2.0", "3.2"))
    args = parser.parse_args()
    config = args.binary.resolve(), args.emoji_font.resolve(), args.mesa_gles
    reference, _ = run(*config, direct=True, reference=True)
    actual, log = run(*config, direct=True)
    deferred, _ = run(*config, direct=False)

    # The two draws use different samplers. Their unused slots share one
    # transparent texture, not a second reference to a large atlas page.
    assert reference[0][1:] == actual[0][1:], "initial uploads differ"
    assert actual[0].uploads == 3, "expected both pages and one shared placeholder"
    assert [reference[i].uploads for i in (1, 2, 3)] == [1, 1, 1]
    assert [actual[i].uploads for i in (1, 2, 3)] == [1, 1, 2]
    full_gray, full_color = reference[1].size, reference[2].size
    assert actual[1].size < full_gray < 16 * 1024 * 1024, (
        "expected a smaller initial grayscale page"
    )
    assert actual[2].size < full_color < 16 * 1024 * 1024, (
        "expected a smaller initial color page"
    )
    placeholder = actual[0].size - full_gray - full_color
    assert 0 < placeholder <= 1024, (
        "first upload must populate both pages and a small placeholder"
    )
    assert 0 < actual[1].size < 16 * 1024, (
        "new grayscale glyph did not use a small region"
    )
    assert 0 < actual[2].size < 256 * 1024, "new color glyph did not use a small region"

    # The fixture measures the two source glyphs before upload planning.
    # Their opposite-edge row wrap must not transfer the space between them.
    wrap = re.search(r"^GLYPH_PROBE_WRAP_BYTES=(\d+)$", log, re.MULTILINE)
    assert wrap, "missing wrapped glyph bounds"
    assert reference[3].size == full_gray
    assert 0 < actual[3].size == int(wrap[1]) < full_gray, (
        "wrapped dirty area amplified"
    )

    # Initial writes that finish before the first sample are part of the full
    # allocation. Later writes must each cost exactly one glyph-sized patch.
    initial = re.search(r"^GLYPH_PROBE_INITIAL_BYTES=(\d+),(\d+)$", log, re.MULTILINE)
    assert initial, "missing initial glyph bounds"
    gray, color = map(int, initial.groups())
    assert 0 < gray < full_gray and 0 < color < full_color
    extra = deferred[0].uploads - actual[0].uploads, deferred[0].size - actual[0].size
    assert extra in {(0, 0), (1, gray), (1, color), (2, gray + color)}, (
        f"unexpected initial patches: {extra}"
    )
    for stage in (1, 2):
        assert deferred[stage][1:] == actual[stage][1:], (
            f"deferred upload amplified at stage {stage}"
        )
    for stage, frame in deferred.items():
        assert frame.image == reference[stage].image, (
            f"deferred pixel mismatch in stage {stage}"
        )
    for stage, frame in actual.items():
        assert frame.image == reference[stage].image, (
            f"direct pixel mismatch in stage {stage}"
        )
    assert len(set(actual[0].image[2])) > 10, "initial text and emoji must be visible"
    for stage, label in [
        (1, "grayscale Q"),
        (2, "color 🤓"),
        (3, "wrapped grayscale pair"),
    ]:
        before, after = actual[stage - 1].image[2], actual[stage].image[2]
        changed = sum(a != b for a, b in zip(before, after, strict=True))
        assert changed > 30, f"new glyph not visible: {label}"
        print(
            f"{label}: {changed} changed pixels, full {reference[stage].size:,} B, "
            f"partial {actual[stage].size:,} B; exact pixel match"
        )
    print(
        f"Deferred glyphs: exact pixel match; {extra[0]} initial patches, {extra[1]:,} B"
    )
    for line in log.splitlines():
        if (
            "GPU renderer:" in line
            or "texture_uploads=1 " in line
            or "texture_uploads=2 " in line
        ):
            print(line)


if __name__ == "__main__":
    main()
