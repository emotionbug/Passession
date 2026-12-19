"""Collection versions, F-Droid metadata and release notes."""

import json
import os
import re
import subprocess
import sys
from itertools import groupby
from pathlib import Path
from tempfile import TemporaryDirectory

from common import ROOT, U64_MAX, Version, semver, write_file

REPOSITORY = "emotionbug/Passession"
RELEASES = f"repos/{REPOSITORY}/releases"
PROPERTIES = "packaging/android/version.properties"
MAX_BUILD = 2_100_000_000
FOOTER = f"Full notes: https://github.com/{REPOSITORY}/releases"
TAG_PREFIXES = (
    "desktop-windows-v",
    "desktop-linux-v",
    "desktop-macos-v",
    "desktop-v",
    "android-v",
    "app-v",
    "v",
)
HEADING = re.compile(r"(?m)^##\s+\[?([^\]\s]+)\]?\s*-\s*(\d{4}-\d{2}-\d{2})\s*$")
MENTION = re.compile(r"\[@([A-Za-z0-9-]+)\]\(https://github\.com/([A-Za-z0-9-]+)/?\)")


def version(raw: str, *, release: bool = True) -> Version:
    v = semver(raw)
    if v is None:
        raise ValueError(f"Invalid collection version: {raw}")
    # The recorded collection may be any SemVer; publication accepts only stable and beta.N.
    if release:
        if v.build:
            raise ValueError("Build metadata is not a release version")
        if v.pre and not re.fullmatch(r"beta\.[0-9]+", v.pre):
            raise ValueError("Only beta.N prereleases are supported")
    return v


def tag_version(tag: str) -> Version:
    tag = tag.removeprefix("refs/tags/")
    for prefix in TAG_PREFIXES:
        if tag.startswith(prefix):
            return version(tag[len(prefix) :])
    raise ValueError(f"Unsupported source tag {tag}")


def next_version(current: Version, mode: str) -> Version:
    if mode in ("beta-next", "promote"):
        if not current.pre:
            raise ValueError(f"{mode} requires a beta version")
        if mode == "promote":
            return current._replace(pre="")
        number = int(current.pre.removeprefix("beta."))
        if number >= U64_MAX:
            raise ValueError("Beta overflow")
        return current._replace(pre=f"beta.{number + 1}")
    if current.pre:
        raise ValueError(
            "Promote or advance the current beta before starting a new release line"
        )
    base = mode.removeprefix("beta-")
    if base not in ("major", "minor", "patch"):
        raise ValueError(f"Unknown version mode {mode}")
    pre = "beta.1" if mode.startswith("beta-") else ""
    if getattr(current, base) == U64_MAX:
        raise ValueError(f"{base.capitalize()} overflow")
    if base == "major":
        return Version(current.major + 1, 0, 0, pre)
    if base == "minor":
        return Version(current.major, current.minor + 1, 0, pre)
    return Version(current.major, current.minor, current.patch + 1, pre)


def recorded_build_number() -> int:
    path = ROOT / PROPERTIES
    lines = (line.strip() for line in path.read_text(encoding="utf-8").split("\n"))
    values = [
        line.removeprefix("versionCode=")
        for line in lines
        if line.startswith("versionCode=")
    ]
    if len(values) != 1 or not re.fullmatch("[0-9]+", values[0]):
        raise ValueError(f"{path} must contain exactly one numeric versionCode")
    return int(values[0])


def build_number(recorded: int | None = None) -> int:
    configured = os.getenv("PSESS_BUILD_NUMBER") or os.getenv("ANDROID_VERSION_CODE")
    if configured:
        if not re.fullmatch("[0-9]+", configured):
            raise ValueError("PSESS_BUILD_NUMBER must be numeric")
        number = int(configured)
    else:
        number = recorded if recorded is not None else recorded_build_number()
    if not 13000 < number <= MAX_BUILD:
        raise ValueError(
            "Android build number must exceed legacy floor 13000 and fit Android versionCode"
        )
    return number


def changelog(requested: Version | None, missing: str) -> tuple[Version, str, str]:
    # Slice only the selected entry, preserving line endings inside its Markdown body.
    text = (ROOT / "CHANGELOG.md").read_bytes().decode()
    headings = HEADING.finditer(text)
    heading = next(headings, None)
    if heading is None:
        raise ValueError("No release headings in CHANGELOG.md")
    if requested is None:
        requested = version(heading[1])
    else:
        target = str(requested)
        while heading[1] != target:
            heading = next(headings, None)
            if heading is None:
                raise ValueError(missing)
    following = next(headings, None)
    end = following.start() if following else len(text)
    return requested, heading[2], text[heading.end() : end].strip()


def plain(text: str) -> str:
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    text = re.sub(r"\s*\([^()]*(?:#\d+|by @)[^()]*\)\s*$", "", text)
    text = text.replace("`", "").replace("*", "")
    return " ".join(re.sub(r"_([^_]+)_", r"\1", text).split())


def fit(text: str, budget: int) -> str:
    if len(text) <= budget:
        return text
    if budget <= 3:
        return ""
    return text[: budget - 3].rstrip() + "..."


def fdroid_text(body: str) -> str:
    notes = []
    quote = []
    sections = []
    heading = ""
    first_bullet = ""

    def flush_quote() -> None:
        if quote:
            paragraphs = (
                plain(" ".join(lines))
                for filled, lines in groupby(quote, bool)
                if filled
            )
            note = "\n".join(paragraphs)
            if note:
                notes.append(note)
            quote.clear()

    for line in body.split("\n"):
        line = line.strip()
        if line.startswith(">"):
            quote.append(line[1:].lstrip())
            continue
        flush_quote()
        if line.startswith("### "):
            heading = plain(line[4:])
        elif line.startswith(("- ", "* ")):
            bullet = plain(line[2:])
            if not bullet:
                continue
            if heading is not None:
                if sections:
                    sections.append("")
                if heading:
                    sections.append(heading)
                heading = None
            sections.append(f"- {bullet}")
            if not first_bullet:
                first_bullet = sections[-1]
        elif line and (text := plain(line)):
            notes.append(text)
    flush_quote()

    # Warnings and prose come first, then complete bullets without dangling headings.
    budget = 500 - len(FOOTER) - 3
    content = ""
    for note in notes:
        separator = "\n\n" if content else ""
        part = fit(note, budget - len(content) - len(separator))
        if not part:
            break
        content += separator + part
    remaining = budget - len(content) - (2 if content else 0)
    kept = []
    for line in sections:
        cost = len(line) + bool(kept)
        if cost > remaining:
            break
        kept.append(line)
        remaining -= cost
    while kept and not kept[-1].startswith("- "):
        kept.pop()
    if kept:
        content += ("\n\n" if content else "") + "\n".join(kept)
    elif not content:
        content = fit(first_bullet, budget)
    return (content + "\n\n" if content else "") + FOOTER + "\n"


def fdroid_output(v: Version, locale: str, build: int) -> tuple[Path, str] | None:
    if v.pre:
        return None
    if not re.fullmatch("[A-Za-z0-9-]+", locale):
        raise ValueError("Invalid locale")
    _, _, body = changelog(
        v, "Add the release changelog before updating F-Droid metadata"
    )
    path = ROOT / "fastlane/metadata/android" / locale / "changelogs" / f"{build}.txt"
    return path, fdroid_text(body)


def collection_version(contents: bytes, *, release: bool) -> Version:
    match json.loads(contents.decode()):
        case {"version": str(raw)}:
            return version(raw, release=release)
        case _:
            raise ValueError("Missing packaging/release.json version")


def set_version(opts: dict[str, str]) -> None:
    path = ROOT / "packaging/release.json"
    original = path.read_bytes()
    current = collection_version(original, release="--mode" in opts)
    if "--mode" not in opts and "--set" not in opts:
        print(current)
        return
    if "--mode" in opts and "--set" in opts:
        raise ValueError("version requires exactly one of --mode or --set")
    new = (
        version(opts["--set"])
        if "--set" in opts
        else next_version(current, opts["--mode"])
    )
    if "--print" in opts:
        print(new)
        return

    recorded = recorded_build_number()
    build = max(build_number(recorded), recorded + 1)
    if build > MAX_BUILD:
        raise ValueError("Android build number overflow")
    output = fdroid_output(new, "en-US", build)
    if path.read_bytes() != original:
        raise RuntimeError("Collection version changed while planning")
    write_file(path, json.dumps({"version": str(new)}, indent=2) + "\n")
    write_file(ROOT / PROPERTIES, f"versionCode={build}\n")
    if output:
        write_file(*output)
    print(f"{current} -> {new}; metadata updated without committing or tagging")


def fdroid(opts: dict[str, str]) -> None:
    manifest = (ROOT / "packaging/release.json").read_bytes()
    current = collection_version(manifest, release="--version" not in opts)
    v = version(opts["--version"]) if "--version" in opts else current
    output = fdroid_output(v, opts.get("--locale", "en-US"), build_number())
    if output is None:
        return
    path, contents = output
    if "--check" not in opts:
        write_file(path, contents)
    elif not path.is_file() or path.read_bytes() != contents.encode():
        raise ValueError(f"Missing or stale F-Droid metadata: {path}")


def gh(*args: str, check: bool = True) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["gh", *args], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, check=check
    )


def lookup(tag: str) -> int | None:
    # The tag endpoint can miss drafts. Only a successful scan can establish absence.
    pages = gh(
        "api",
        f"{RELEASES}?per_page=100",
        "--paginate",
        "--jq",
        "map({tag_name, id}) | @json",
    )
    if not pages.stdout:
        raise ValueError("Invalid releases response")
    release_id = None
    for line in pages.stdout.splitlines():
        page = json.loads(line)
        if type(page) is not list:
            raise ValueError("Invalid release page")
        for item in page:
            match item:
                case {"tag_name": str(name), "id": number} if (
                    type(number) is int and 0 < number <= U64_MAX
                ):
                    if name != tag:
                        continue
                    if release_id is not None:
                        raise ValueError(f"Ambiguous release tag {tag}")
                    release_id = number
                case _:
                    raise ValueError("Invalid releases response")
    return release_id


def publish(v: Version, notes: str, create: bool) -> None:
    if os.getenv("GITHUB_REPOSITORY", REPOSITORY) != REPOSITORY:
        raise ValueError(
            f"Release operations are restricted to {REPOSITORY}; never use gh's upstream default"
        )
    tag = f"v{v}"
    release_id = lookup(tag)
    if release_id is None and not create:
        print(
            f"Release {tag} does not exist; skipping notes synchronization.",
            file=sys.stderr,
        )
        return
    with TemporaryDirectory() as directory:
        path = Path(directory) / "notes.txt"
        path.write_bytes(notes.encode())
        if release_id is None:
            args = [
                "release",
                "create",
                tag,
                "--repo",
                REPOSITORY,
                "--title",
                tag,
                "--notes-file",
                str(path),
                "--verify-tag",
                "--draft",
            ]
            if v.pre:
                args.append("--prerelease")
            created = gh(*args, check=False)
            # A concurrent publisher may have created the release first.
            release_id = lookup(tag)
            if release_id is None:
                created.check_returncode()
                raise RuntimeError("Created release cannot be resolved")
        gh(
            "api",
            "--method",
            "PATCH",
            f"{RELEASES}/{release_id}",
            "-F",
            f"body=@{path}",
        )


def notes(opts: dict[str, str]) -> None:
    if opts.get("--repo", REPOSITORY) != REPOSITORY:
        raise ValueError(f"Only {REPOSITORY} is supported")
    requested = tag_version(opts["--tag"]) if "--tag" in opts else None
    v, date, body = changelog(requested, "No matching changelog section")
    body = MENTION.sub(
        lambda m: f"@{m[2]}" if m[1].lower() == m[2].lower() else m[0], body
    )
    text = f"## {v} - {date}\n\n{body}\n"
    if "--output" in opts:
        Path(opts["--output"]).write_bytes(text.encode())
    if "--publish" in opts:
        publish(v, text, "--create-if-missing" in opts)
    else:
        print(text, end="")


def options(
    args: list[str], values: tuple[str, ...], flags: tuple[str, ...]
) -> dict[str, str]:
    opts = {}
    remaining = iter(args)
    for arg in remaining:
        if arg in values:
            value = next(remaining, None)
            if value is None or value.startswith("--"):
                raise ValueError(f"{arg} requires a value")
        elif arg in flags:
            value = "true"
        else:
            raise ValueError(f"Unknown option {arg}")
        if arg in opts:
            raise ValueError(f"Duplicate option {arg}")
        opts[arg] = value
    return opts


def run(args: list[str]) -> None:
    command, *args = args
    match command:
        case "version":
            set_version(options(args, ("--mode", "--set"), ("--print",)))
        case "fdroid":
            fdroid(options(args, ("--version", "--locale"), ("--check",)))
        case "notes":
            notes(
                options(
                    args,
                    ("--tag", "--repo", "--output"),
                    ("--publish", "--create-if-missing"),
                )
            )
        case _:
            raise ValueError(f"Unknown release command {command}")
