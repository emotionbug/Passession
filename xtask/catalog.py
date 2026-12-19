"""Check or update the package pins in the ACP provider catalog."""

import json
import math
import re
from http.client import HTTPException
from urllib.parse import quote
from urllib.request import urlopen

from common import ROOT, semver, write_file

CATALOG = ROOT / "packages/gui/src/features/settings/model/acp_catalog.json"

_TRIVIA = re.compile(r"[ \t\r\n\f]+|//[^\n]*|/\*")
_COMMENT = re.compile(r"/\*|\*/")
_STRING = re.compile(
    r'''r'[^'\r\n]*'|r"[^"\r\n]*"|'(?:[^'\\\r\n]|\\.)*'|"(?:[^"\\\r\n]|\\.)*"'''
)
_ESCAPE = re.compile(
    r"\\(x[0-9a-f]{2}|u[0-9a-f]{4}|u\{[0-9a-f]{1,6}\}|.)", re.IGNORECASE | re.ASCII
)
_ESCAPES = {"b": "\b", "f": "\f", "n": "\n", "r": "\r", "t": "\t", "v": "\v"}
_SCALAR = json.JSONDecoder()


def _unescape(match: re.Match) -> str:
    escape = match[1]
    if escape in _ESCAPES:
        return _ESCAPES[escape]
    if escape in "\\'\"$/":
        return escape
    if len(escape) == 1 or escape[0] not in "xu":
        raise ValueError("Unsupported catalog string escape")
    point = int(escape[1:].strip("{}"), 16)
    if 0xD800 <= point <= 0xDFFF or point > 0x10FFFF:
        raise ValueError("Invalid Unicode scalar")
    return chr(point)


class _Parser:
    """Keep source offsets for editable literals, including in commented catalogs."""

    def __init__(self, source: str):
        self.source = source
        self.at = 0
        self.spans: dict[tuple, tuple[int, int]] = {}

    def skip(self) -> None:
        while match := _TRIVIA.match(self.source, self.at):
            self.at = match.end()
            if match[0] == "/*":
                depth = 1
                for marker in _COMMENT.finditer(self.source, self.at):
                    depth += 1 if marker[0] == "/*" else -1
                    if not depth:
                        self.at = marker.end()
                        break
                else:
                    raise ValueError("Unterminated catalog comment")

    def take(self, char: str) -> bool:
        self.skip()
        if not self.source.startswith(char, self.at):
            return False
        self.at += 1
        return True

    def string(self) -> str:
        match = _STRING.match(self.source, self.at)
        if not match:
            raise ValueError(f"Expected catalog string at offset {self.at}")
        self.at = match.end()
        text = match[0]
        if text.startswith("r"):
            return text[2:-1]
        return _ESCAPE.sub(_unescape, text[1:-1])

    def literal(self, path: tuple = ()):
        self.skip()
        start = self.at
        first = self.source[start : start + 1]
        if first in ("[", "{"):
            self.at += 1
            array = first == "["
            close = "]" if array else "}"
            value = [] if array else {}
            while not self.take(close):
                if array:
                    value.append(self.literal((*path, len(value))))
                else:
                    key = self.string()
                    if key in value:
                        raise ValueError("Duplicate catalog map key")
                    if not self.take(":"):
                        raise ValueError("Expected ':' in catalog")
                    value[key] = self.literal((*path, key))
                if not self.take(","):
                    if not self.take(close):
                        raise ValueError("Expected ',' in catalog")
                    break
        elif first in ("'", '"', "r"):
            value = self.string()
        else:
            value, self.at = _SCALAR.raw_decode(self.source, start)
            if isinstance(value, float) and not math.isfinite(value):
                raise ValueError("Invalid catalog number")
        match path:
            case (_, "version") | (_, "command", _):
                self.spans[path] = start, self.at
        return value


def catalog(source: str) -> tuple[list[dict], dict]:
    parser = _Parser(source)
    entries = parser.literal()
    parser.skip()
    if parser.at != len(source) or not isinstance(entries, list):
        raise ValueError("The ACP catalog must be a JSON array")
    for index, entry in enumerate(entries):
        match entry:
            case {"command": command}:
                if not isinstance(command, list) or not all(
                    isinstance(arg, str) for arg in command
                ):
                    raise ValueError(
                        f"Entry {index}: expected a string array for command"
                    )
            case dict():
                continue
            case _:
                raise ValueError(f"Entry {index}: expected a catalog map")
    return entries, parser.spans


def package(command: list[str]) -> tuple[str, int, bool] | None:
    if not command:
        return None
    runner = command[0]
    if runner == "uvx" and "--from" in command:
        index = command.index("--from") + 1
        return ("pypi", index, True) if index < len(command) else None
    if runner in ("uvx", "npx"):
        start = 1
    elif runner == "npm" and len(command) > 1 and command[1] == "exec":
        start = 2
    else:
        return None
    for index in range(start, len(command)):
        if not command[index].startswith("-"):
            return ("pypi" if runner == "uvx" else "npm", index, False)
    return None


def split_package(spec: str) -> tuple[str, str | None]:
    for delimiter in ("==", ">="):
        index = spec.find(delimiter)
        if index >= 0:
            return spec[:index], spec[index:]
    index = spec.rfind("@")
    return (spec[:index], spec[index + 1 :]) if index > 0 else (spec, None)


def exact(selector: str) -> bool:
    return semver(selector.removeprefix("==")) is not None


def latest(registry: str, name: str) -> str:
    segment = quote(name, safe="@")
    if registry == "npm":
        url = f"https://registry.npmjs.org/{segment}/latest"
    else:
        url = f"https://pypi.org/pypi/{segment}/json"
    with urlopen(url, timeout=30) as response:
        payload = json.load(response)
    match registry, payload:
        case ("npm", {"version": str(version)}) | (
            "pypi",
            {"info": {"version": str(version)}},
        ):
            return version
    raise ValueError("Registry response did not include version")


def _check(entry: dict, position: int, offline: bool, updates: dict | None) -> dict:
    identity = {"id": entry.get("id"), "title": entry.get("title")}
    command = entry.get("command")
    spec = package(command) if command else None
    if not spec:
        return {
            **identity,
            "command": command,
            "checked": False,
            "status": "skipped",
            "reasons": ["not a supported package-runner command"],
        }

    registry, index, uses_from = spec
    name, selector = split_package(command[index])
    version = error = updated = None
    reasons = []
    if not offline:
        try:
            version = latest(registry, name)
        except (OSError, HTTPException, ValueError) as exc:
            error = str(exc)
            reasons.append("registry version lookup failed")
    if selector is None:
        reasons.append("missing package version selector")
    elif not exact(selector):
        reasons.append("command selector is not an exact version pin")
    elif version is not None and selector.removeprefix("==") != version:
        reasons.append("command selector is not latest registry version")
    if version is not None:
        if entry.get("version") != version:
            reasons.append("catalog version is not latest registry version")
        pin = name + ("==" if uses_from else "@") + version
        updated = command
        if pin != command[index]:
            updated = command.copy()
            updated[index] = pin
        if updates is not None:
            if "version" not in entry:
                raise ValueError("Cannot update entry without version")
            if entry["version"] != version:
                updates[position, "version"] = version
            if pin != command[index]:
                updates[position, "command", index] = pin
    return {
        **identity,
        "registry": registry,
        "packageName": name,
        "selector": selector,
        "catalogVersion": entry.get("version"),
        "latestVersion": version,
        "currentCommand": command,
        "updatedCommand": updated,
        "checked": True,
        "status": "drift" if reasons else "ok",
        "reasons": reasons,
        "registryError": error,
    }


def run(args: list[str]) -> None:
    for arg in args:
        if arg not in (
            "--json",
            "--fail-on-drift",
            "--no-network",
            "--update",
            "--help",
            "-h",
        ):
            raise ValueError(f"Unknown catalog argument {arg}")
    if "--help" in args or "-h" in args:
        print(
            "python3 xtask maintenance acp-catalog [--json] [--fail-on-drift] [--no-network] [--update]"
        )
        return
    offline = "--no-network" in args
    updates = {} if "--update" in args else None
    if updates is not None and offline:
        raise ValueError("--update requires registry access")

    # Reading bytes avoids translating CRLF before applying literal offsets.
    source = CATALOG.read_bytes().decode()
    entries, spans = catalog(source)
    results = [_check(entry, i, offline, updates) for i, entry in enumerate(entries)]
    if updates:
        parts = []
        cursor = 0
        for (start, end), text in sorted(
            (spans[key], text) for key, text in updates.items()
        ):
            parts.append(source[cursor:start])
            parts.append(json.dumps(text, ensure_ascii=False))
            cursor = end
        parts.append(source[cursor:])
        write_file(CATALOG, "".join(parts))

    drift = sum(row["status"] == "drift" for row in results)
    if "--json" in args:
        print(json.dumps(results, ensure_ascii=False, sort_keys=True, indent=2))
    else:
        checked = sum(row["checked"] for row in results)
        print(
            f"ACP catalog version drift\nchecked: {checked}\ndrift: {drift}\nskipped: {len(results) - checked}"
        )
        for row in results:
            if row["status"] != "ok":
                detail = json.dumps(
                    row, ensure_ascii=False, sort_keys=True, separators=(",", ":")
                )
                print(f"{json.dumps(row['id'], ensure_ascii=False)}: {detail}")
    if "--fail-on-drift" in args and drift:
        raise ValueError(f"ACP catalog has {drift} entries with drift")
