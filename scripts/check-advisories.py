#!/usr/bin/env python3
"""Names the crates in Cargo.lock that have a published security advisory.

Asks OSV (https://osv.dev), which carries RustSec's and GitHub's advisories,
about every crate that comes from a registry. Only crate names and versions are
sent. An advisory this project has weighed and cannot fix yet is listed in
ACCEPTED with the reason; one there that no longer applies is a finding too, so
the list cannot outlive what it excuses. A crate that is only unmaintained is
printed and is no finding.

Exits 0 with no findings, 1 with some, and 2 when OSV could not be asked.
"""

import json
import pathlib
import sys
import tomllib
import urllib.error
import urllib.request

LOCK = pathlib.Path(__file__).resolve().parent.parent / "Cargo.lock"
OSV = "https://api.osv.dev/v1"
BATCH = 500

# (crate, advisory) -> why it stands. The first three are what
# docs/OPEN-ITEMS.md's "Dependencies no compatible version fixes" covers.
ACCEPTED = {
    ("libsqlite3-sys", "RUSTSEC-2026-0459"): "fixed by rusqlite 0.41, which "
    "zcash_client_sqlite and Arti have to take with core",
    ("crypto-bigint", "RUSTSEC-2026-0387"): "0.5 is what the Monero crates take",
    ("rsa", "RUSTSEC-2023-0071"): "0.9 is what Arti takes",
    ("curve25519-dalek", "RUSTSEC-2026-0620"): "4.1 has the AVX-512 backend on a "
    "nightly compiler alone, and Spectra is built with the stable one",
}


def ask(path, body=None):
    request = urllib.request.Request(
        f"{OSV}/{path}",
        data=None if body is None else json.dumps(body).encode(),
        headers={"content-type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=60) as answer:
        return json.load(answer)


def advisories_of(crates):
    """Each crate's advisory ids, in the order of `crates`."""
    found = []
    for start in range(0, len(crates), BATCH):
        queries = [
            {"package": {"name": name, "ecosystem": "crates.io"}, "version": version}
            for name, version in crates[start : start + BATCH]
        ]
        results = ask("querybatch", {"queries": queries})["results"]
        if len(results) != len(queries):
            raise ValueError("OSV answered another number of crates than it was asked about")
        for query, result in zip(queries, results):
            if result.get("next_page_token"):
                raise ValueError(f"{query['package']['name']} has more advisories than one answer holds")
            found.append([vuln["id"] for vuln in result.get("vulns", [])])
    return found


def fixes(advisory, crate):
    """The versions of `crate` that fix `advisory`."""
    return sorted(
        {
            event["fixed"]
            for affected in advisory["affected"]
            if affected["package"]["name"] == crate
            for span in affected.get("ranges", [])
            for event in span.get("events", [])
            if "fixed" in event
        }
    )


def is_unmaintained(advisory, crate):
    kinds = {
        affected.get("database_specific", {}).get("informational")
        for affected in advisory["affected"]
        if affected["package"]["name"] == crate
    }
    return kinds == {"unmaintained"}


def main():
    packages = tomllib.loads(LOCK.read_text())["package"]
    crates = sorted({(p["name"], p["version"]) for p in packages if "source" in p})
    findings, unmaintained, excused = [], [], set()
    try:
        for (name, version), ids in zip(crates, advisories_of(crates)):
            named = set()
            for advisory in (ask(f"vulns/{known}") for known in ids):
                names = {advisory["id"], *advisory.get("aliases", [])}
                # GitHub and RustSec each publish the same advisory.
                if advisory.get("withdrawn") or names & named:
                    continue
                named |= names
                if is_unmaintained(advisory, name):
                    unmaintained.append(f"{name} {version}")
                    continue
                accepted = {(name, known) for known in names} & ACCEPTED.keys()
                if accepted:
                    excused |= accepted
                    continue
                fixed = ", ".join(fixes(advisory, name)) or "no version"
                findings.append(
                    f"{name} {version}: {advisory['id']} {advisory.get('summary', '').strip()}"
                    f" (fixed in {fixed})"
                )
    except (urllib.error.URLError, TimeoutError, ValueError, KeyError) as error:
        print(f"OSV could not be asked: {error}", file=sys.stderr)
        return 2
    for name, known in sorted(ACCEPTED.keys() - excused):
        findings.append(f"{name}: {known} no longer applies; take it out of ACCEPTED")
    for finding in findings:
        print(finding)
    if unmaintained:
        print(f"unmaintained, with no known fault: {', '.join(unmaintained)}")
    print(f"{len(crates)} crates, {len(findings)} findings, {len(excused)} accepted")
    return 1 if findings else 0


if __name__ == "__main__":
    sys.exit(main())
