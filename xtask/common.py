"""Checkout files shared by the maintenance and release commands."""

import os
import re
import stat
from pathlib import Path
from tempfile import NamedTemporaryFile
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
U64_MAX = (1 << 64) - 1
_NUMBER = r"(0|[1-9][0-9]{0,19})"
_IDENTIFIERS = r"[a-zA-Z0-9-]+(?:\.[a-zA-Z0-9-]+)*"
_SEMVER = re.compile(
    rf"{_NUMBER}\.{_NUMBER}\.{_NUMBER}(?:-({_IDENTIFIERS}))?(?:\+({_IDENTIFIERS}))?"
)


class Version(NamedTuple):
    major: int
    minor: int
    patch: int
    pre: str = ""
    build: str = ""

    def __str__(self) -> str:
        pre = f"-{self.pre}" if self.pre else ""
        build = f"+{self.build}" if self.build else ""
        return f"{self.major}.{self.minor}.{self.patch}{pre}{build}"


def semver(raw: str) -> Version | None:
    match = _SEMVER.fullmatch(raw)
    if not match:
        return None
    major, minor, patch, pre, build = match.groups("")
    v = Version(int(major), int(minor), int(patch), pre, build)
    if max(v.major, v.minor, v.patch) > U64_MAX or any(
        len(part) > 1 and part.startswith("0") and part.isdigit()
        for part in pre.split(".")
    ):
        return None
    return v


def write_file(path: Path, contents: str) -> None:
    """Publish a complete UTF-8 file, retaining the mode of an existing file."""
    path.parent.mkdir(parents=True, exist_ok=True)
    try:
        mode = stat.S_IMODE(path.stat().st_mode)
    except FileNotFoundError:
        mode = 0o644
    data = contents.encode()
    name = None
    try:
        with NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
            name = Path(temporary.name)
            temporary.write(data)
        name.chmod(mode)
        os.replace(name, path)
    except OSError:
        if name is not None:
            name.unlink(missing_ok=True)
        raise
