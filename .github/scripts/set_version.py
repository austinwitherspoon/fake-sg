"""Stamp a release version into Cargo.toml and Cargo.lock before building.

The checked-in version stays at 0.0.0. The release workflow runs this with the
version from a `v#.#.#` tag (an optional SemVer prerelease suffix such as
`-rc.1` is allowed), so the CLI binary, the Rust crate, and the Python wheels
are all built with the tagged version. The Python package reads its version
from Cargo.toml, and maturin converts prereleases to PEP 440 (`1.0.0rc1`).

Usage: python .github/scripts/set_version.py 1.2.3
"""

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SEMVER = re.compile(r"\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?")


def stamp(path: Path, pattern: str, version: str) -> None:
    """Replace the single version matched by `pattern` in one file.

    `pattern` must capture the text before the version in group 1 and the
    closing quote in group 2. Exit with an error unless exactly one match is
    found, so a layout change can't silently ship the placeholder version.
    """
    # Read and write bytes so Windows checkouts keep their CRLF line endings.
    text = path.read_bytes().decode("utf-8")
    updated, count = re.subn(pattern, rf"\g<1>{version}\g<2>", text, flags=re.MULTILINE)
    if count != 1:
        raise SystemExit(f"Expected one package version in {path.name}, found {count}")
    path.write_bytes(updated.encode("utf-8"))


def main() -> None:
    """Validate the requested version and write it into the crate manifests."""
    if len(sys.argv) != 2 or not SEMVER.fullmatch(sys.argv[1]):
        raise SystemExit("Usage: set_version.py MAJOR.MINOR.PATCH[-PRERELEASE]")
    version = sys.argv[1]
    # The first `version` key in Cargo.toml belongs to [package].
    stamp(ROOT / "Cargo.toml", r'\A(\[package\][^\[]*?^version = ")[^"]*(")', version)
    stamp(ROOT / "Cargo.lock", r'(^name = "fake-sg"\r?\nversion = ")[^"]*(")', version)
    print(f"Set fake-sg version to {version}")


if __name__ == "__main__":
    main()
