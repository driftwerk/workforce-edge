#!/usr/bin/env python3
"""Scan container images and source trees for known vulnerabilities (Trivy) and end-of-life software.

End of life is read from endoflife.date for the image's OS and the runtimes it ships (see EOL_PACKAGES), using
the OS and package versions Trivy reports. An image whose OS isn't recognised, or whose end-of-life data can't
be fetched, counts as a failed scan; its vulnerabilities are still reported.

Writes a Markdown report and exits 1 when anything needs action: a CRITICAL vulnerability with a fix
available, or software already past its end-of-life date. HIGH findings and software reaching end of life
within three months are reported without failing.
"""

import argparse
import datetime
import http.client
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

TRIVY = "aquasec/trivy:0.69.3"
EOL_API = "https://endoflife.date/api/v1/products"
EOL_TRIES = 3
EOL_RETRY_SECONDS = 2
# "Reaching end of life soon": about three months.
EOL_SOON = datetime.timedelta(days=91)
# endoflife.date product for each OS family Trivy detects; the release is the version's leading parts. The
# date compared is the release's eolFrom: for debian and ubuntu that is the end of all free security support
# (Debian LTS, Ubuntu standard support), not the earlier end of regular support.
EOL_OS = {"debian": ("debian", 1), "ubuntu": ("ubuntu", 2), "alpine": ("alpine", 2)}
# Runtimes installed as OS packages: package name -> (endoflife.date product, version parts in a release).
EOL_PACKAGES = {"nodejs": ("nodejs", 1), "python3": ("python", 2)}
TRIVY_CACHE = os.path.expanduser("~/.cache/trivy")
DOCKER_SOCKET = ["-v", "/var/run/docker.sock:/var/run/docker.sock"]


def run_json(cmd):
    result = subprocess.run(cmd, capture_output=True, text=True)
    if result.returncode != 0 or not result.stdout.strip():
        raise RuntimeError(f"{' '.join(cmd[:6])}... failed: {result.stderr.strip()[-800:]}")
    return json.loads(result.stdout)


def trivy(target_args, list_packages=False):
    os.makedirs(TRIVY_CACHE, exist_ok=True)
    return run_json([
        "docker", "run", "--rm", *DOCKER_SOCKET, "-v", f"{TRIVY_CACHE}:/root/.cache/trivy", *target_args[0],
        TRIVY, *target_args[1], "--quiet", "--scanners", "vuln", "--severity", "CRITICAL,HIGH",
        *(["--list-all-pkgs"] if list_packages else []), "--format", "json", *target_args[2],
    ])


def vulnerabilities(report):
    findings = []
    for result in report.get("Results") or []:
        for vuln in result.get("Vulnerabilities") or []:
            findings.append({
                "id": vuln["VulnerabilityID"],
                "severity": vuln["Severity"],
                "package": vuln["PkgName"],
                "installed": vuln.get("InstalledVersion", ""),
                "fixed": vuln.get("FixedVersion") or "",
                "where": result.get("Target", ""),
            })
    unique = {(f["id"], f["package"], f["installed"]): f for f in findings}
    return sorted(unique.values(), key=lambda f: (f["severity"] != "CRITICAL", f["package"], f["id"]))


def release_of(version, parts):
    """The endoflife.date release a version belongs to: "24.11.1-1nodesource1" with 1 part is "24"."""
    numbers = re.match(r"(?:\d+:)?(\d+(?:\.\d+)*)", version or "")
    if not numbers:
        raise RuntimeError(f"can't read a version from {version!r}")
    return ".".join(numbers.group(1).split(".")[:parts])


def eol_release(product, release, tries=EOL_TRIES, wait=EOL_RETRY_SECONDS):
    """endoflife.date's record of one release, retried on network and server errors."""
    url = f"{EOL_API}/{product}/releases/{release}"
    for attempt in range(1, tries + 1):
        try:
            request = urllib.request.Request(url, headers={"Accept": "application/json"})
            with urllib.request.urlopen(request, timeout=30) as r:
                result = json.load(r).get("result")
            if not isinstance(result, dict):
                raise RuntimeError(f"end-of-life lookup {url} returned no release record")
            return result
        except urllib.error.HTTPError as e:
            if e.code < 500 or attempt == tries:
                raise RuntimeError(f"end-of-life lookup {url} failed: {e}") from e
        except (urllib.error.URLError, http.client.HTTPException, OSError) as e:
            if attempt == tries:
                raise RuntimeError(f"end-of-life lookup {url} failed: {e}") from e
        except (ValueError, AttributeError, TypeError) as e:
            raise RuntimeError(f"end-of-life lookup {url} returned something unreadable: {e}") from e
        time.sleep(wait)


def os_of(report):
    return (report.get("Metadata") or {}).get("OS") or {}


def eol_candidates(report):
    """(product, version, release) for the image's OS and for each runtime package in it."""
    found = []
    os_info = os_of(report)
    if os_info.get("Family") in EOL_OS:
        product, parts = EOL_OS[os_info["Family"]]
        name = os_info.get("Name", "")
        found.append((product, name, release_of(name, parts)))
    for result in report.get("Results") or []:
        if result.get("Class") != "os-pkgs":
            continue  # a node_modules or pip package named like a runtime isn't the runtime
        for pkg in result.get("Packages") or []:
            if pkg.get("Name") in EOL_PACKAGES:
                product, parts = EOL_PACKAGES[pkg["Name"]]
                version = pkg.get("Version", "")
                found.append((product, version, release_of(version, parts)))
    return sorted(set(found))


def eosl(report, found):
    """Trivy's own end-of-service-life mark on the OS, counted as past end of life unless already found."""
    os_info = os_of(report)
    if not os_info.get("EOSL"):
        return []
    product = EOL_OS.get(os_info.get("Family"), (os_info.get("Family") or "OS",))[0]
    if any(e["past"] and e["product"] == product for e in found):
        return []
    return [{"product": product, "version": os_info.get("Name", ""), "eol": "an unknown date", "past": True}]


def end_of_life(report, lookup=None, today=None):
    """(what was checked, as "debian 13"; end-of-life findings), raising when the OS isn't recognised."""
    lookup = lookup or eol_release
    today = today or datetime.date.today()
    candidates = eol_candidates(report)
    os_info = os_of(report)
    if os_info.get("Family") not in EOL_OS and not os_info.get("EOSL"):
        family = os_info.get("Family") or "no OS"
        raise RuntimeError(f"end of life can't be checked: Trivy found {family}, which isn't one of {sorted(EOL_OS)}")
    checked, found = [], []
    for product, version, release in candidates:
        info = lookup(product, release)
        checked.append(f"{product} {release}")
        eol = info.get("eolFrom")
        if eol is None and info.get("isEol") is None:
            raise RuntimeError(f"endoflife.date's record of {product} {release} doesn't say whether it is supported")
        if eol is None and not info.get("isEol"):
            continue
        try:
            eol_day = datetime.date.fromisoformat(eol) if eol else today
        except (TypeError, ValueError) as e:
            raise RuntimeError(f"end-of-life date {eol!r} for {product} {release} can't be read") from e
        if eol_day <= today + EOL_SOON:
            found.append({"product": product, "version": version, "eol": eol_day.isoformat(), "past": eol_day <= today})
    return checked, found + eosl(report, found)


def scan_image(image, run=trivy):
    """The image's scan. If its end-of-life check fails, the scan carries the "error" and keeps its vulns."""
    report = run(([], ["image", "--platform", "linux/amd64"], [image]), list_packages=True)
    scan = {"target": image, "vulns": vulnerabilities(report), "eol": [], "checked": []}
    try:
        scan["checked"], scan["eol"] = end_of_life(report)
    except RuntimeError as e:
        scan["eol"] = eosl(report, [])
        scan["error"] = str(e)
    return scan


def scan_tree(path, run=trivy):
    mount = os.path.abspath(path)
    report = run((["-v", f"{mount}:/src:ro"], ["fs", "--skip-dirs", "**/node_modules,**/target"], ["/src"]))
    return {"target": f"source: {path}", "vulns": vulnerabilities(report), "eol": [], "checked": []}


def needs_action(scan):
    critical = [v for v in scan["vulns"] if v["severity"] == "CRITICAL" and v["fixed"]]
    past_eol = [e for e in scan["eol"] if e["past"]]
    return critical, past_eol


def render(title, scans, errors):
    lines = [f"# {title}", "", f"Scanned {datetime.date.today().isoformat()}: {len(scans)} targets.", ""]
    for scan in scans:
        if scan["checked"]:
            lines.append(f"- `{scan['target']}`: end of life checked for {', '.join(scan['checked'])}")
    if any(scan["checked"] for scan in scans):
        lines.append("")
    flagged = 0
    for scan in scans:
        critical, past_eol = needs_action(scan)
        high = sum(1 for v in scan["vulns"] if v["severity"] == "HIGH")
        unfixed = sum(1 for v in scan["vulns"] if v["severity"] == "CRITICAL" and not v["fixed"])
        soon = [e for e in scan["eol"] if not e["past"]]
        if not (critical or past_eol or high or unfixed or soon):
            continue
        flagged += 1
        status = "ACTION NEEDED" if critical or past_eol else "review"
        lines += [f"## `{scan['target']}` ({status})", ""]
        for e in past_eol:
            lines.append(f"- **End of life**: {e['product']} {e['version']} reached end of life on {e['eol']}")
        for e in soon:
            lines.append(f"- End of life soon: {e['product']} {e['version']} on {e['eol']}")
        for v in critical:
            where = f" in `{v['where']}`" if scan["target"].startswith("source:") else ""
            lines.append(f"- **CRITICAL** {v['id']}: {v['package']} {v['installed']} (fixed in {v['fixed']}){where}")
        if unfixed:
            lines.append(f"- {unfixed} CRITICAL with no fix released yet")
        if high:
            lines.append(f"- {high} HIGH")
        lines.append("")
    for target, error in errors:
        lines += [f"## `{target}` (scan failed)", "", f"```\n{error}\n```", ""]
    if not flagged and not errors:
        lines.append("Nothing found.")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--title", default="Security scan")
    parser.add_argument("--image", action="append", default=[])
    parser.add_argument("--images-file")
    parser.add_argument("--tree", action="append", default=[])
    parser.add_argument("--report", required=True)
    args = parser.parse_args()

    images = list(args.image)
    if args.images_file:
        with open(args.images_file) as f:
            images += [line.strip() for line in f if line.strip()]

    scans, errors = [], []
    for target, scan in [(i, scan_image) for i in images] + [(t, scan_tree) for t in args.tree]:
        print(f"scanning {target}", file=sys.stderr)
        try:
            result = scan(target)
        except (RuntimeError, ValueError, KeyError) as e:
            errors.append((target, str(e)))
            continue
        scans.append(result)
        if "error" in result:
            errors.append((target, result["error"]))

    with open(args.report, "w") as f:
        f.write(render(args.title, scans, errors))
    action = any(any(needs_action(s)) for s in scans)
    sys.exit(1 if action or errors else 0)


if __name__ == "__main__":
    main()
