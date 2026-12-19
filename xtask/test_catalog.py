import json
import unittest
from contextlib import redirect_stdout
from io import BytesIO, StringIO
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

import catalog


class CatalogTests(unittest.TestCase):
    def test_literal_ranges_and_escapes(self):
        source = r"""[/* outer /* inner */ */ {
            "id": "é", "command": ["npx", "@vendor/acp@1.2.3"], "version": "1.2.3",
            'metadata': {"enabled": true, 'note': r'//\n', // ignore ]
                         'escaped': '\x61\u0062\u{1f600}\$\/\'\"\\\t\v',},
        },]"""
        entries, spans = catalog.catalog(source)
        self.assertEqual(entries[0]["id"], "é")
        self.assertEqual(
            entries[0]["metadata"],
            {
                "enabled": True,
                "note": r"//\n",
                "escaped": "ab\U0001f600$/'\"\\\t\v",
            },
        )
        start, end = spans[0, "command", 1]
        self.assertEqual(source[start:end], '"@vendor/acp@1.2.3"')

    def test_invalid_literals_and_commands(self):
        for source in (
            '[{"metadata": {"enabled": unsafe()}}]',
            '{"id": "not a list"}',
            "[null]",
            '[{"command": null}]',
            '[{"command": ["npx", 1]}]',
            r'[{"id":1,"\x69d":2}]',
            r'[{"id":"\q"}]',
            r'[{"id":"\u{110000}"}]',
            r'[{"id":"\ud800"}]',
            '[{"id":"a\nb"}]',
            "[/* unfinished ]",
        ):
            with self.subTest(source=source), self.assertRaises(ValueError):
                catalog.catalog(source)

    def test_registry_specs_and_exact_versions(self):
        self.assertEqual(
            catalog.split_package("@vendor/acp@1.2.3"), ("@vendor/acp", "1.2.3")
        )
        self.assertEqual(catalog.split_package("@vendor/acp"), ("@vendor/acp", None))
        self.assertEqual(catalog.split_package("acp==1.2.3"), ("acp", "==1.2.3"))
        self.assertEqual(
            catalog.package(["uvx", "--from", "acp==1.2.3", "acp"]), ("pypi", 2, True)
        )
        self.assertEqual(
            catalog.package(["npm", "exec", "--yes", "acp@1.2.3"]), ("npm", 3, False)
        )
        self.assertEqual(catalog.package(["uvx", "acp@1.2.3"]), ("pypi", 1, False))
        self.assertIsNone(catalog.package(["uvx", "--from"]))
        self.assertIsNone(catalog.package(["npm", "run", "acp"]))
        for selector in ("==1.2.3", "0.0.0", "1.2.3-rc.1+build.001", "1.2.3-01a"):
            with self.subTest(selector=selector):
                self.assertTrue(catalog.exact(selector))
        for selector in (
            ">=1.2.3",
            "latest",
            "1.2",
            "01.2.3",
            "1.2.3-01",
            "1.2.3-x..y",
            "18446744073709551616.0.0",
        ):
            with self.subTest(selector=selector):
                self.assertFalse(catalog.exact(selector))


class CatalogCommandTests(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(TemporaryDirectory())
        self.path = Path(directory) / "catalog.json"
        self.enterContext(patch.object(catalog, "CATALOG", self.path))
        self.output = self.enterContext(redirect_stdout(StringIO()))

    def test_offline_fails_after_reporting_only_selector_drift(self):
        self.path.write_bytes(b"""[
            {"command":["npx", "pkg@1.2.3"], "version":"0.1.0"},
            {"command":["uvx", "--from", "pkg>=1.0.0", "cli"]},
            {"command":["npm", "exec", "--yes", "@vendor/pkg"]},
            {"id":"local", "command":["local-cli"]}
        ]""")
        with patch.object(
            catalog, "urlopen", side_effect=AssertionError("unexpected registry lookup")
        ):
            with self.assertRaisesRegex(ValueError, "2 entries with drift"):
                catalog.run(["--no-network", "--json", "--fail-on-drift"])
            with self.assertRaisesRegex(ValueError, "requires registry access"):
                catalog.run(["--update", "--no-network"])
        ok, ranged, missing, skipped = json.loads(self.output.getvalue())
        self.assertEqual(ok["status"], "ok")
        self.assertIsNone(ok["latestVersion"])
        self.assertIsNone(ok["updatedCommand"])
        self.assertIsNone(ok["registryError"])
        self.assertEqual(
            ranged["reasons"], ["command selector is not an exact version pin"]
        )
        self.assertEqual(missing["reasons"], ["missing package version selector"])
        self.assertEqual(
            skipped,
            {
                "id": "local",
                "title": None,
                "command": ["local-cli"],
                "checked": False,
                "status": "skipped",
                "reasons": ["not a supported package-runner command"],
            },
        )

    def test_update_preserves_source_and_reports_original_commands(self):
        source = """[
            {"title":"é", "version": "1.2.3", // 1.2.3
             "command": ["npx", "@vendor/pkg@1.2.3", "@vendor/pkg@1.2.3"]},
            {"command": ['uvx', '--from', 'tool>=1.0.0', 'tool'], 'version': '1.0.0'},
            {"command": ["uvx", "other@1.0.0"], "version": "1.0.0"}
        ]""".replace("\n", "\r\n")
        self.path.write_bytes(source.encode())
        responses = {
            "https://registry.npmjs.org/@vendor%2Fpkg/latest": b'{"version":"2.0.0"}',
            "https://pypi.org/pypi/tool/json": b'{"info":{"version":"1.0.1"}}',
            "https://pypi.org/pypi/other/json": b'{"info":{}}',
        }
        with patch.object(
            catalog, "urlopen", lambda url, timeout: BytesIO(responses[url])
        ):
            catalog.run(["--json", "--update"])
        expected = source.replace('"1.2.3"', '"2.0.0"').replace(
            "@vendor/pkg@1.2.3", "@vendor/pkg@2.0.0", 1
        )
        expected = expected.replace("'tool>=1.0.0'", '"tool==1.0.1"').replace(
            "'1.0.0'", '"1.0.1"'
        )
        self.assertEqual(self.path.read_bytes(), expected.encode())
        npm, pypi, failed = json.loads(self.output.getvalue())
        self.assertEqual(npm["currentCommand"][1], "@vendor/pkg@1.2.3")
        self.assertEqual(npm["updatedCommand"][1], "@vendor/pkg@2.0.0")
        self.assertEqual(
            npm["reasons"],
            [
                "command selector is not latest registry version",
                "catalog version is not latest registry version",
            ],
        )
        self.assertEqual(
            pypi["updatedCommand"], ["uvx", "--from", "tool==1.0.1", "tool"]
        )
        self.assertEqual(failed["reasons"], ["registry version lookup failed"])
        self.assertEqual(
            failed["registryError"], "Registry response did not include version"
        )
        self.assertIsNone(failed["updatedCommand"])

    def test_transport_failure_in_summary(self):
        self.path.write_bytes(
            b'[{"id":"pkg", "command":["npx", "pkg@1.0.0"]}, {"id":"local"}]'
        )
        with patch.object(catalog, "urlopen", side_effect=TimeoutError("timed out")):
            catalog.run([])
        self.assertIn("checked: 1\ndrift: 1\nskipped: 1", self.output.getvalue())
        self.assertIn('"registryError":"timed out"', self.output.getvalue())
