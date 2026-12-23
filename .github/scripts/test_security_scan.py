"""Tests for security_scan.py: python3 -m unittest discover -s .github/scripts -p 'test_*.py'"""

import datetime
import http.client
import io
import json
import os
import sys
import tempfile
import unittest
import urllib.error
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import security_scan as scan  # noqa: E402

TODAY = datetime.date(2026, 11, 30)


def report(family="debian", name="13.1", eosl=False, packages=(), vulns=()):
    os_info = {"Family": family, "Name": name, "EOSL": eosl} if family else None
    return {
        "Metadata": {"OS": os_info} if os_info else {},
        "Results": [{
            "Target": "image (debian 13.1)",
            "Class": "os-pkgs",
            "Packages": [{"Name": n, "Version": v} for n, v in packages],
            "Vulnerabilities": list(vulns),
        }],
    }


def vuln(id, severity, fixed=""):
    return {"VulnerabilityID": id, "Severity": severity, "PkgName": "libfoo", "InstalledVersion": "1.0", "FixedVersion": fixed}


def lookup(table):
    return lambda product, release: table[(product, release)]


NOT_EOL = {"eolFrom": "2030-06-30", "isEol": False}


class ReleaseOf(unittest.TestCase):
    def test_versions(self):
        self.assertEqual(scan.release_of("24.11.1-1nodesource1", 1), "24")
        self.assertEqual(scan.release_of("2:3.11.2-1", 2), "3.11")
        self.assertEqual(scan.release_of("3.12.7-r0", 2), "3.12")
        self.assertEqual(scan.release_of("13.1", 1), "13")

    def test_no_version_raises(self):
        with self.assertRaises(RuntimeError):
            scan.release_of("trixie/sid", 1)


class EndOfLife(unittest.TestCase):
    def check(self, info, eosl=False):
        return scan.end_of_life(report(eosl=eosl), lookup({("debian", "13"): info}), TODAY)

    def test_no_date_announced_is_not_flagged(self):
        self.assertEqual(self.check({"eolFrom": None, "isEol": False}), (["debian 13"], []))

    def test_eol_without_a_date_is_past(self):
        _, found = self.check({"eolFrom": None, "isEol": True})
        self.assertEqual(found, [{"product": "debian", "version": "13.1", "eol": TODAY.isoformat(), "past": True}])

    def test_past_date(self):
        _, found = self.check({"eolFrom": "2026-11-01", "isEol": True})
        self.assertEqual([(e["eol"], e["past"]) for e in found], [("2026-11-01", True)])

    def test_within_91_days_is_soon(self):
        _, found = self.check({"eolFrom": (TODAY + datetime.timedelta(days=91)).isoformat(), "isEol": False})
        self.assertEqual([e["past"] for e in found], [False])

    def test_beyond_91_days_is_not_reported(self):
        self.assertEqual(self.check({"eolFrom": (TODAY + datetime.timedelta(days=92)).isoformat()})[1], [])

    def test_a_record_that_does_not_say_raises(self):
        for record in ({}, {"eolFrom": None, "isEol": None}):
            with self.assertRaises(RuntimeError):
                self.check(record)

    def test_unreadable_date_raises(self):
        with self.assertRaises(RuntimeError):
            self.check({"eolFrom": "soon", "isEol": False})

    def test_eosl_is_past_when_endoflife_date_disagrees(self):
        _, found = self.check(NOT_EOL, eosl=True)
        self.assertEqual(found, [{"product": "debian", "version": "13.1", "eol": "an unknown date", "past": True}])

    def test_eosl_adds_no_duplicate(self):
        _, found = self.check({"eolFrom": "2026-11-01", "isEol": True}, eosl=True)
        self.assertEqual(len(found), 1)
        self.assertEqual(found[0]["eol"], "2026-11-01")

    def test_runtimes_are_checked_from_os_packages_only(self):
        r = report(packages=[("nodejs", "24.11.1-1nodesource1"), ("python3", "3.13.5-1")])
        r["Results"].append({"Class": "lang-pkgs", "Packages": [{"Name": "nodejs", "Version": "0.0.1"}]})
        table = {("debian", "13"): NOT_EOL, ("nodejs", "24"): NOT_EOL, ("python", "3.13"): NOT_EOL}
        checked, found = scan.end_of_life(r, lookup(table), TODAY)
        self.assertEqual(checked, ["debian 13", "nodejs 24", "python 3.13"])
        self.assertEqual(found, [])

    def test_unknown_os_raises(self):
        for r in (report(family="wolfi", name="20230201"), report(family=None)):
            with self.assertRaises(RuntimeError):
                scan.end_of_life(r, lookup({}), TODAY)

    def test_unknown_os_marked_eosl_is_flagged_not_raised(self):
        checked, found = scan.end_of_life(report(family="centos", name="8.5", eosl=True), lookup({}), TODAY)
        self.assertEqual(checked, [])
        self.assertEqual([(e["product"], e["past"]) for e in found], [("centos", True)])


class ScanImage(unittest.TestCase):
    def test_failed_lookup_keeps_vulns_and_eosl(self):
        r = report(eosl=True, vulns=[vuln("CVE-1", "CRITICAL", "1.1"), vuln("CVE-2", "HIGH")])
        with mock.patch.object(scan, "eol_release", side_effect=RuntimeError("endoflife.date is down")):
            result = scan.scan_image("img", run=lambda *a, **k: r)
        self.assertEqual(result["error"], "endoflife.date is down")
        self.assertEqual([v["id"] for v in result["vulns"]], ["CVE-1", "CVE-2"])
        self.assertEqual([e["past"] for e in result["eol"]], [True])
        self.assertTrue(all(scan.needs_action(result)))

    def test_unknown_os_is_an_error(self):
        result = scan.scan_image("img", run=lambda *a, **k: report(family="wolfi", name="1"))
        self.assertIn("wolfi", result["error"])


class Main(unittest.TestCase):
    def test_a_failed_lookup_fails_the_scan_and_reports_the_vulns(self):
        result = {"target": "img", "vulns": [finding("H", "HIGH")], "eol": [], "checked": [], "error": "no answer"}
        with tempfile.TemporaryDirectory() as d:
            out = os.path.join(d, "report.md")
            with mock.patch.object(scan, "scan_image", return_value=result), \
                    mock.patch.object(sys, "argv", ["security_scan.py", "--image", "img", "--report", out]), \
                    mock.patch("sys.stderr", io.StringIO()), self.assertRaises(SystemExit) as exit:
                scan.main()
            with open(out, encoding="utf-8") as f:
                text = f.read()
        self.assertEqual(exit.exception.code, 1)
        self.assertIn("- 1 HIGH", text)
        self.assertIn("no answer", text)


class Trivy(unittest.TestCase):
    def test_an_image_scan_lists_its_packages_for_the_end_of_life_check(self):
        with mock.patch.object(scan, "run_json", return_value=report()) as run, mock.patch.object(scan.os, "makedirs"), \
                mock.patch.object(scan, "eol_release", return_value=NOT_EOL):
            scan.scan_image("img")
        self.assertIn("--list-all-pkgs", run.call_args[0][0])


def finding(id, severity, fixed=""):
    return scan.vulnerabilities({"Results": [{"Vulnerabilities": [vuln(id, severity, fixed)]}]})[0]


class NeedsAction(unittest.TestCase):
    def test_rules(self):
        base = {"target": "t", "checked": []}
        vuln = finding
        self.assertEqual(scan.needs_action({**base, "vulns": [vuln("C", "CRITICAL")], "eol": []}), ([], []))
        self.assertEqual(len(scan.needs_action({**base, "vulns": [vuln("C", "CRITICAL", "2")], "eol": []})[0]), 1)
        self.assertEqual(scan.needs_action({**base, "vulns": [vuln("H", "HIGH", "2")], "eol": []}), ([], []))
        soon = {"product": "debian", "version": "13", "eol": "2027-01-01", "past": False}
        self.assertEqual(scan.needs_action({**base, "vulns": [], "eol": [soon]}), ([], []))
        self.assertEqual(len(scan.needs_action({**base, "vulns": [], "eol": [{**soon, "past": True}]})[1]), 1)


class Render(unittest.TestCase):
    def test_clean_scan_says_nothing_found_and_what_was_checked(self):
        out = scan.render("T", [{"target": "img", "vulns": [], "eol": [], "checked": ["debian 13", "nodejs 24"]}], [])
        self.assertIn("- `img`: end of life checked for debian 13, nodejs 24", out)
        self.assertIn("\nNothing found.\n", out)


class EolRelease(unittest.TestCase):
    def response(self, body):
        r = io.BytesIO(json.dumps(body).encode())
        r.__enter__ = lambda s=r: s
        r.__exit__ = lambda *a: False
        return r

    def call(self, *effects):
        with mock.patch.object(scan.urllib.request, "urlopen", side_effect=list(effects)) as urlopen:
            try:
                return scan.eol_release("debian", "13", wait=0), urlopen.call_count
            except RuntimeError as e:
                return e, urlopen.call_count

    def http_error(self, code):
        return urllib.error.HTTPError("u", code, "x", {}, None)

    def test_retries_network_and_server_errors(self):
        ok = self.response({"result": NOT_EOL})
        self.assertEqual(self.call(urllib.error.URLError("down"), http.client.RemoteDisconnected("x"), ok), (NOT_EOL, 3))
        self.assertEqual(self.call(self.http_error(503), self.response({"result": NOT_EOL})), (NOT_EOL, 2))

    def test_gives_up_after_three_tries(self):
        error, calls = self.call(*[urllib.error.URLError("down")] * 3)
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(calls, 3)

    def test_client_error_is_not_retried(self):
        error, calls = self.call(self.http_error(404))
        self.assertIsInstance(error, RuntimeError)
        self.assertEqual(calls, 1)

    def test_unreadable_answers_are_errors(self):
        for body in ({"result": None}, {"result": "x"}, ["not", "a", "dict"]):
            error, calls = self.call(self.response(body))
            self.assertIsInstance(error, RuntimeError, body)
            self.assertEqual(calls, 1)


if __name__ == "__main__":
    unittest.main()
