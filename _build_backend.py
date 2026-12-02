"""Generate Python editor metadata before delegating extension builds to Maturin.

This keeps typing stubs out of source control while ensuring wheels and editable
installs always contain documentation and types from the current Rust source.
"""

import os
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


def _generate_stubs() -> None:
    """Generate the stub with the build interpreter so Python types match this build."""
    subprocess.run(
        ["cargo", "run", "--locked", "--bin", "generate-stubs", "--features", "stub-gen"],
        cwd=Path(__file__).resolve().parent,
        env={**os.environ, "PYO3_PYTHON": sys.executable},
        check=True,
    )


def build_wheel(
    wheel_directory: str,
    config_settings: Mapping[str, str | list[str]] | None = None,
    metadata_directory: str | None = None,
) -> str:
    """Generate current editor metadata, then build a distributable Python wheel."""
    _generate_stubs()
    return maturin.build_wheel(wheel_directory, config_settings, metadata_directory)


def build_editable(
    wheel_directory: str,
    config_settings: Mapping[str, str | list[str]] | None = None,
    metadata_directory: str | None = None,
) -> str:
    """Generate current editor metadata, then install the local Rust extension editably."""
    _generate_stubs()
    return maturin.build_editable(wheel_directory, config_settings, metadata_directory)
