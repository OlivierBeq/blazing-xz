#!/usr/bin/env python3
# -*- coding: utf-8 -*-

"""Copy the version of ``python/blazing_xz/__init__.py`` into ``Cargo.toml`` and ``Cargo.lock``.

The version is written once, as ``__version__`` in ``python/blazing_xz/__init__.py``. Cargo
cannot read it from there, so this script writes it into ``[workspace.package] version`` of
``Cargo.toml`` (used by both crates, and by maturin as the version of the Python package)
and runs ``cargo update --workspace`` so that ``Cargo.lock`` follows.

    scripts/sync_version.py            # write the version into Cargo.toml and Cargo.lock
    scripts/sync_version.py --check    # change nothing; fail if they differ, else print it
"""

import argparse
import ast
import re
import subprocess  # noqa: S404 - runs cargo
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
INIT = ROOT / "python" / "blazing_xz" / "__init__.py"
CARGO_TOML = ROOT / "Cargo.toml"
CARGO_LOCK = ROOT / "Cargo.lock"
# The workspace members, whose entries in Cargo.lock carry the version.
CRATES = ("blazing-xz", "blazing-xz-python")
# `version = "..."` in the [workspace.package] table: everything up to the next table header.
WORKSPACE_VERSION = re.compile(r'(^\[workspace\.package\]\n(?:(?!\[).*\n)*?version = ")([^"]*)(")', re.MULTILINE)


def python_version() -> str:
    """Return the string assigned to ``__version__`` in ``__init__.py``."""
    for node in ast.parse(INIT.read_text(encoding="utf-8")).body:
        if (
            isinstance(node, ast.Assign)
            and [getattr(t, "id", None) for t in node.targets] == ["__version__"]
            and isinstance(node.value, ast.Constant)
            and isinstance(node.value.value, str)
        ):
            return node.value.value
    sys.exit(f'{INIT.relative_to(ROOT)}: no `__version__ = "..."` found')


def cargo_versions() -> dict[str, str]:
    """Return the versions found in Cargo.toml and Cargo.lock, by where they were found."""
    found = {"Cargo.toml": tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))["workspace"]["package"]["version"]}
    for package in tomllib.loads(CARGO_LOCK.read_text(encoding="utf-8"))["package"]:
        if package["name"] in CRATES and "source" not in package:
            found[f"Cargo.lock ({package['name']})"] = package["version"]
    return found


def main() -> None:
    """Write or check the version."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--check", action="store_true", help="change nothing; fail if the versions differ")
    args = parser.parse_args()

    version = python_version()
    if args.check:
        wrong = [f"{where} has {found}" for where, found in cargo_versions().items() if found != version]
        if wrong:
            sys.exit(f"__version__ is {version}, but " + ", ".join(wrong) + ": run scripts/sync_version.py")
        print(version)  # noqa: T201 - read by the release workflow
        return

    text = CARGO_TOML.read_text(encoding="utf-8")
    text, count = WORKSPACE_VERSION.subn(rf"\g<1>{version}\g<3>", text)
    if count != 1:
        sys.exit("Cargo.toml: no `version` in [workspace.package]")
    CARGO_TOML.write_bytes(text.encode("utf-8"))
    subprocess.run(["cargo", "update", "--workspace"], cwd=ROOT, check=True)  # noqa: S603, S607
    print(f"version {version} written to Cargo.toml and Cargo.lock")  # noqa: T201


if __name__ == "__main__":
    main()
