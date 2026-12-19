import json
import os
import shutil
import subprocess
import sys
import unittest
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import metadata


class ReleaseVersions(unittest.TestCase):
    def test_transitions(self):
        for mode, expected in {
            "patch": "1.2.4",
            "minor": "1.3.0",
            "major": "2.0.0",
            "beta-patch": "1.2.4-beta.1",
            "beta-minor": "1.3.0-beta.1",
            "beta-major": "2.0.0-beta.1",
        }.items():
            self.assertEqual(
                str(metadata.next_version(metadata.version("1.2.3"), mode)), expected
            )
        beta = metadata.next_version(metadata.version("1.2.3-beta.1"), "beta-next")
        self.assertEqual(str(beta), "1.2.3-beta.2")
        self.assertEqual(str(metadata.next_version(beta, "promote")), "1.2.3")
        for raw, mode in [
            ("1.2.3-beta.1", "patch"),
            ("1.2.3", "promote"),
            ("1.2.3", "beta-next"),
            ("1.2.3", "beta"),
            ("1.2.18446744073709551615", "patch"),
            ("1.2.3-beta.18446744073709551615", "beta-next"),
        ]:
            with self.subTest(raw=raw, mode=mode), self.assertRaises(ValueError):
                metadata.next_version(metadata.version(raw), mode)

    def test_release_and_source_tag_policy(self):
        for prefix in (
            "desktop-windows-v",
            "desktop-macos-v",
            "desktop-linux-v",
            "desktop-v",
            "android-v",
            "app-v",
            "v",
        ):
            tag = f"refs/tags/{prefix}0.2.0-beta.0"
            self.assertEqual(str(metadata.tag_version(tag)), "0.2.0-beta.0")
        for tag in (
            "1.2.3",
            "ios-v1.2.3",
            "refs/heads/v1.2.3",
            "v1.2",
            "v01.2.3",
            "v1.2.3\n",
            "v1.2.3+build",
            "v1.2.3-rc.1",
            "v1.2.3-beta.01",
            "v1.2.3-beta.1.2",
            "v1.2.3-beta.１",
            "v18446744073709551616.0.0",
        ):
            with self.subTest(tag=tag), self.assertRaises(ValueError):
                metadata.tag_version(tag)


class StoreNotes(unittest.TestCase):
    def test_warnings_before_bullets_and_no_dangling_heading(self):
        text = metadata.fdroid_text(
            "### Fixes\n- "
            + "修正" * 600
            + "\n\n> **Important**\n>\n> Reinstall\n> manually.\n"
        )
        self.assertEqual(
            text,
            "Important\nReinstall manually.\n\nFull notes: https://github.com/emotionbug/Passession/releases\n",
        )

    def test_long_first_bullet_and_warning_clip_by_unicode_scalar(self):
        for prefix, start in [("### Fixes\n- ", "- "), ("> ", "")]:
            text = metadata.fdroid_text(prefix + "\U00020000" * 800)
            self.assertTrue(text.startswith(start + "\U00020000"))
            self.assertTrue(text.endswith(f"...\n\n{metadata.FOOTER}\n"))
            self.assertEqual(len(text), 500)

    def test_store_markup_and_empty_sections(self):
        text = metadata.fdroid_text(
            "### Empty\n### _Fixes_\n* **Fixed** [thing](https://example.com) (`#12` by @user)\n"
            "### Added\n- `Other`  work\n### Unused\n"
        )
        self.assertEqual(
            text, f"Fixes\n- Fixed thing\n\nAdded\n- Other work\n\n{metadata.FOOTER}\n"
        )


class ReleaseCommands(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.enterContext(patch.object(metadata, "ROOT", self.root))
        self.enterContext(
            patch.dict(
                os.environ,
                PSESS_BUILD_NUMBER="",
                ANDROID_VERSION_CODE="",
                GITHUB_REPOSITORY=metadata.REPOSITORY,
            )
        )
        self.stdout = self.enterContext(redirect_stdout(StringIO()))
        self.stderr = self.enterContext(redirect_stderr(StringIO()))
        self.manifest = self.root / "packaging/release.json"
        self.properties = self.root / "packaging/android/version.properties"
        self.properties.parent.mkdir(parents=True)
        self.manifest.write_bytes(b'{"version":"1.2.3"}\n')
        self.properties.write_bytes(b"versionCode=13001\n")
        self.changes = self.root / "CHANGELOG.md"
        self.changes.write_bytes(
            b"# Changes\n## Unreleased\n\n## [1.2.4] - 2026-01-01\n\n### Fixes\n- fixed\n\n"
            b"## 1.2.3 - 2025-12-31\nThanks [@DEV](https://github.com/Dev/) and [@a](https://github.com/b).\n"
        )
        self.android = self.root / "fastlane/metadata/android"

    def test_notes_cli_keeps_boundaries_mentions_and_caller_output_path(self):
        xtask = self.root / "xtask"
        xtask.mkdir()
        for name in ("__main__.py", "metadata.py", "common.py"):
            shutil.copyfile(Path(__file__).with_name(name), xtask / name)
        cwd = self.root / "outside"
        cwd.mkdir()
        result = subprocess.run(
            [
                sys.executable,
                "-B",
                str(xtask),
                "release",
                "notes",
                "--tag",
                "refs/tags/android-v1.2.3",
                "--output",
                "body.md",
            ],
            cwd=cwd,
            capture_output=True,
            check=True,
        )
        expected = (
            b"## 1.2.3 - 2025-12-31\n\nThanks @Dev and [@a](https://github.com/b).\n"
        )
        self.assertEqual(result.stdout.replace(b"\r\n", b"\n"), expected)
        self.assertEqual((cwd / "body.md").read_bytes(), expected)
        metadata.run(["notes"])
        self.assertEqual(
            self.stdout.getvalue(), "## 1.2.4 - 2026-01-01\n\n### Fixes\n- fixed\n"
        )

    def test_version_preview_and_stable_metadata(self):
        metadata.run(["version", "--print"])
        metadata.run(["version", "--mode", "patch", "--print"])
        self.assertEqual(self.stdout.getvalue(), "1.2.3\n1.2.4\n")
        self.assertFalse(self.android.exists())
        metadata.run(["version", "--mode", "patch"])
        self.assertEqual(json.loads(self.manifest.read_bytes()), {"version": "1.2.4"})
        self.assertEqual(self.properties.read_bytes(), b"versionCode=13002\n")
        path = self.android / "en-US/changelogs/13002.txt"
        self.assertEqual(
            path.read_bytes(), f"Fixes\n- fixed\n\n{metadata.FOOTER}\n".encode()
        )
        metadata.run(["fdroid", "--check"])
        path.write_bytes(b"stale\n")
        with self.assertRaisesRegex(ValueError, "Missing or stale"):
            metadata.run(["fdroid", "--check"])
        self.assertEqual(path.read_bytes(), b"stale\n")

    def test_collection_semver_can_be_inspected_but_not_released(self):
        self.manifest.write_bytes(b'{"version":"1.3.0-rc.1+local"}\n')
        metadata.run(["version"])
        self.assertEqual(self.stdout.getvalue(), "1.3.0-rc.1+local\n")
        with self.assertRaises(ValueError):
            metadata.run(["version", "--mode", "promote"])
        with self.assertRaises(ValueError):
            metadata.run(["fdroid"])
        metadata.run(["version", "--set", "1.2.4"])
        self.assertEqual(json.loads(self.manifest.read_bytes())["version"], "1.2.4")

    def test_build_overrides_and_beta_skip(self):
        os.environ.update(PSESS_BUILD_NUMBER="14000", ANDROID_VERSION_CODE="15000")
        metadata.run(["version", "--set", "1.3.0-beta.1"])
        self.assertEqual(self.properties.read_bytes(), b"versionCode=14000\n")
        metadata.run(["fdroid", "--check"])
        self.assertFalse(self.android.exists())
        metadata.run(["version", "--mode", "beta-next"])
        self.assertEqual(self.properties.read_bytes(), b"versionCode=14001\n")
        os.environ["PSESS_BUILD_NUMBER"] = ""
        metadata.run(["fdroid", "--version", "1.2.4", "--locale", "ko-KR"])
        self.assertTrue((self.android / "ko-KR/changelogs/15000.txt").is_file())
        with self.assertRaisesRegex(ValueError, "Invalid locale"):
            metadata.run(["fdroid", "--version", "1.2.4", "--locale", "../en-US"])

    def test_invalid_input_never_partially_bumps(self):
        for args in (
            ["--set", "1.2.5"],
            ["--set", "1.2.4+local"],
            ["--mode", "--print"],
            ["--mode", "patch", "--set", "1.2.4"],
            ["--set", "1.2.4", "--set", "1.2.4"],
            ["--print", "--print"],
            ["--unknown"],
        ):
            with self.subTest(args=args), self.assertRaises(ValueError):
                metadata.run(["version", *args])
        for invalid in ("13000", "2100000001", " 13001", "+13001", "１３９９９"):
            with (
                patch.dict(os.environ, PSESS_BUILD_NUMBER=invalid),
                self.assertRaises(ValueError),
            ):
                metadata.run(["version", "--mode", "patch"])
        self.assertEqual(self.properties.read_bytes(), b"versionCode=13001\n")
        for invalid in (
            b"versionCode=2100000000\n",
            b"versionCode=13001\nversionCode=13002\n",
        ):
            self.properties.write_bytes(invalid)
            with self.assertRaises(ValueError):
                metadata.run(["version", "--mode", "patch"])
            self.assertEqual(self.properties.read_bytes(), invalid)
        self.assertEqual(self.manifest.read_bytes(), b'{"version":"1.2.3"}\n')
        self.assertFalse(self.android.exists())

    def test_repository_guards_precede_github(self):
        with patch.object(metadata, "gh") as gh:
            with self.assertRaises(ValueError):
                metadata.run(["notes", "--repo", "other/project", "--publish"])
            with (
                patch.dict(os.environ, GITHUB_REPOSITORY="other/project"),
                self.assertRaises(ValueError),
            ):
                metadata.run(["notes", "--repo", metadata.REPOSITORY, "--publish"])
            gh.assert_not_called()

    def test_lookup_failure_or_ambiguous_identity_never_creates(self):
        failure = subprocess.CalledProcessError(1, ["gh", "api"], stderr=b"HTTP 403")
        for response, exception in (
            (failure, subprocess.CalledProcessError),
            (b"", ValueError),
            (
                b'[{"tag_name":"v1.2.4","id":1}]\n[{"tag_name":"v1.2.4","id":2}]\n',
                ValueError,
            ),
            (b'[{"tag_name":"v1.2.4","id":true}]\n', ValueError),
        ):
            if isinstance(response, bytes):
                response = subprocess.CompletedProcess(["gh"], 0, response)
            with (
                patch.object(metadata, "gh", side_effect=[response]),
                self.assertRaises(exception),
            ):
                metadata.run(["notes", "--publish", "--create-if-missing"])

    def test_existing_release_patch_failure_propagates(self):
        existing = subprocess.CompletedProcess(
            ["gh"], 0, b'[{"tag_name":"v1.2.4","id":9}]\n'
        )
        failure = subprocess.CalledProcessError(1, ["gh", "api", "--method", "PATCH"])
        with (
            patch.object(metadata, "gh", side_effect=[existing, failure]) as gh,
            self.assertRaises(subprocess.CalledProcessError),
        ):
            metadata.run(["notes", "--publish", "--create-if-missing"])
        self.assertEqual(
            gh.call_args.args[1:4],
            ("--method", "PATCH", "repos/emotionbug/Passession/releases/9"),
        )

    def test_missing_release_skip_and_create_failure(self):
        missing = subprocess.CompletedProcess(["gh"], 0, b"[]\n")
        with patch.object(metadata, "gh", side_effect=[missing]):
            metadata.run(["notes", "--publish"])
        self.assertIn("Release v1.2.4 does not exist", self.stderr.getvalue())
        self.assertEqual(self.stdout.getvalue(), "")
        for status, error in [(1, subprocess.CalledProcessError), (0, RuntimeError)]:
            created = subprocess.CompletedProcess(["gh", "release", "create"], status)
            with (
                patch.object(metadata, "gh", side_effect=[missing, created, missing]),
                self.assertRaises(error),
            ):
                metadata.run(["notes", "--publish", "--create-if-missing"])

    def test_concurrent_beta_creation_patches_only_the_resolved_release(self):
        self.changes.write_bytes(b"## 1.3.0-beta.1 - 2026-01-02\nBeta notes\n")
        tag = "v1.3.0-beta.1"
        expected = b"## 1.3.0-beta.1 - 2026-01-02\n\nBeta notes\n"
        pages = iter(
            [
                b"[]\n",
                b'[{"tag_name":"v1.3.0","id":4}]\n[{"tag_name":"v1.3.0-beta.1","id":5}]\n',
            ]
        )
        updated = {}

        def github(command, *, check, **kwargs):
            if command[1:3] == ["release", "create"]:
                self.assertEqual(command[3], tag)
                self.assertEqual(
                    command[command.index("--repo") + 1], "emotionbug/Passession"
                )
                self.assertTrue(
                    {"--verify-tag", "--draft", "--prerelease"}.issubset(command)
                )
                self.assertFalse(check)
                return subprocess.CompletedProcess(command, 1)
            self.assertTrue(check)
            if command[1:4] == ["api", "--method", "PATCH"]:
                updated[command[4]] = Path(
                    command[-1].removeprefix("body=@")
                ).read_bytes()
                return subprocess.CompletedProcess(command, 0)
            return subprocess.CompletedProcess(command, 0, next(pages))

        with patch.object(subprocess, "run", side_effect=github):
            metadata.run(
                ["notes", "--tag", f"app-{tag}", "--publish", "--create-if-missing"]
            )
        self.assertEqual(updated, {"repos/emotionbug/Passession/releases/5": expected})
