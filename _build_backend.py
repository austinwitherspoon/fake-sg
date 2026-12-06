"""Generate Python editor metadata and the CLI binary before Maturin builds.

This keeps typing stubs out of source control while ensuring wheels and editable
installs always contain documentation and types from the current Rust source.
It also compiles the standalone Rust `fake-sg` executable and stages it in
`fake_sg.data/scripts`, which Maturin packs into the wheel so pip installs the
command on PATH. The executable is native Rust and never needs Python to run.
"""

import os
import shutil
import subprocess
import sys
from collections.abc import Mapping
from pathlib import Path

import maturin
from maturin import (
    build_sdist as build_sdist,
    get_requires_for_build_editable as get_requires_for_build_editable,
    get_requires_for_build_sdist as get_requires_for_build_sdist,
    get_requires_for_build_wheel as get_requires_for_build_wheel,
    prepare_metadata_for_build_editable as prepare_metadata_for_build_editable,
    prepare_metadata_for_build_wheel as prepare_metadata_for_build_wheel,
)

_ROOT = Path(__file__).resolve().parent


def _generate_stubs() -> None:
    """Generate the stub with the build interpreter so Python types match this build."""
    subprocess.run(
        ["cargo", "run", "--locked", "--bin", "generate-stubs", "--features", "stub-gen"],
        cwd=_ROOT,
        env={**os.environ, "PYO3_PYTHON": sys.executable},
        check=True,
    )


def _stage_cli(release: bool) -> None:
    """Build the standalone `fake-sg` binary and stage it as a wheel script.

    Maturin includes `fake_sg.data/scripts` in the wheel, and pip copies those
    files into the environment's `bin` or `Scripts` directory. The directory is
    recreated each time so a stale binary from an earlier build is never packed.
    `release` selects the optimized profile for distributable wheels; editable
    development installs use the faster debug build.
    """
    profile = ["--release"] if release else []
    subprocess.run(
        ["cargo", "build", "--locked", "--bin", "fake-sg", *profile],
        cwd=_ROOT,
        check=True,
    )
    name = "fake-sg.exe" if sys.platform == "win32" else "fake-sg"
    built = _ROOT / "target" / ("release" if release else "debug") / name
    scripts = _ROOT / "fake_sg.data" / "scripts"
    shutil.rmtree(scripts.parent, ignore_errors=True)
    scripts.mkdir(parents=True)
    shutil.copy2(built, scripts / name)


def build_wheel(
    wheel_directory: str,
    config_settings: Mapping[str, str | list[str]] | None = None,
    metadata_directory: str | None = None,
) -> str:
    """Generate current editor metadata and the CLI, then build a distributable wheel."""
    _generate_stubs()
    _stage_cli(release=True)
    return maturin.build_wheel(wheel_directory, config_settings, metadata_directory)


def build_editable(
    wheel_directory: str,
    config_settings: Mapping[str, str | list[str]] | None = None,
    metadata_directory: str | None = None,
) -> str:
    """Generate current editor metadata and the CLI, then install the extension editably."""
    _generate_stubs()
    _stage_cli(release=False)
    return maturin.build_editable(wheel_directory, config_settings, metadata_directory)
