#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.12"
# dependencies = ["click>=8.1", "loguru>=0.7", "packaging>=24"]
# ///
"""Build a Python wheel that installs the static dicomfs binary of a release."""

import base64
import hashlib
import json
import re
import subprocess
import zipfile
from pathlib import Path
from typing import Any

import click
from loguru import logger
from packaging.version import VERSION_PATTERN, Version

ROOT = Path(__file__).resolve().parent.parent
MACHINES = {0x3E: "x86_64", 0xB7: "aarch64"}
PLATFORMS = ("manylinux_2_17", "manylinux2014", "musllinux_1_1")
LICENSES = ("LICENSE", "THIRD-PARTY-NOTICES.txt", "rust-std-COPYRIGHT-library.html")
CLASSIFIERS = (
    "Environment :: Console",
    "Intended Audience :: Healthcare Industry",
    "Intended Audience :: Science/Research",
    "Operating System :: POSIX :: Linux",
    "Programming Language :: Rust",
    "Topic :: Scientific/Engineering :: Medical Science Apps.",
    "Topic :: System :: Filesystems",
)
EPOCH = (1980, 1, 1, 0, 0, 0)


def package() -> dict[str, Any]:
    """Return the Cargo metadata of dicomfs, with the workspace fields resolved."""
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=ROOT,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return next(p for p in json.loads(out)["packages"] if p["name"] == "dicomfs")


def machine(binary: Path) -> str:
    """Return the CPU architecture of a 64-bit little-endian ELF file."""
    head = binary.read_bytes()[:20]
    if head[:4] != b"\x7fELF" or head[4:6] != b"\x02\x01":
        raise click.ClickException(f"{binary} is not a 64-bit little-endian ELF file")
    code = int.from_bytes(head[18:20], "little")
    if code not in MACHINES:
        raise click.ClickException(f"{binary} is for the unknown ELF machine {code:#x}")
    return MACHINES[code]


def metadata(pkg: dict[str, Any], version: Version, readme: str) -> str:
    """Return the core metadata (version 2.4) of the wheel."""
    lines = [
        "Metadata-Version: 2.4",
        f"Name: {pkg['name']}",
        f"Version: {version}",
        f"Summary: {pkg['description']}",
        f"Keywords: {','.join(pkg['keywords'])}",
        f"License-Expression: {pkg['license']}",
        *(f"License-File: {name}" for name in LICENSES),
        f"Project-URL: Repository, {pkg['repository']}",
        *(f"Classifier: {c}" for c in CLASSIFIERS),
        "Description-Content-Type: text/markdown",
    ]
    return "\n".join(lines) + "\n\n" + readme


def digest(data: bytes) -> str:
    """Return a RECORD hash: the URL-safe base64 SHA-256 without padding."""
    raw = hashlib.sha256(data).digest()
    return "sha256=" + base64.urlsafe_b64encode(raw).rstrip(b"=").decode()


@click.command()
@click.argument(
    "release", type=click.Path(exists=True, file_okay=False, path_type=Path)
)
@click.option(
    "-o",
    "--output",
    required=True,
    type=click.Path(file_okay=False, path_type=Path),
    help="Directory for the wheel; made if missing.",
)
def main(release: Path, output: Path) -> None:
    """Write the wheel of the release directory RELEASE and print its path.

    RELEASE holds the static binary dicomfs, README.md and the license files, as the
    release workflow packs them. The wheel has no Python code: installers put the binary
    into the bin directory of the environment. The binary is static, so one wheel serves
    glibc and musl systems. The files get a fixed time, so the same input gives the same
    bytes.
    """
    pkg = package()
    if not re.fullmatch(VERSION_PATTERN, pkg["version"], re.VERBOSE | re.IGNORECASE):
        raise click.ClickException(
            f"the Cargo version {pkg['version']} is not a valid Python version"
        )
    version = Version(pkg["version"])
    binary = release / "dicomfs"
    arch = machine(binary)
    dist = re.sub(r"[-_.]+", "_", pkg["name"]).lower()
    info = f"{dist}-{version}.dist-info"
    tags = [f"py3-none-{p}_{arch}" for p in PLATFORMS]
    wheel = "\n".join(
        [
            "Wheel-Version: 1.0",
            "Generator: dicomfs scripts/build-wheel.py",
            "Root-Is-Purelib: false",
            *(f"Tag: {t}" for t in tags),
        ]
    )
    files = [
        (f"{dist}-{version}.data/scripts/dicomfs", binary.read_bytes(), 0o755),
        *(
            (f"{info}/licenses/{name}", (release / name).read_bytes(), 0o644)
            for name in LICENSES
        ),
        (
            f"{info}/METADATA",
            metadata(pkg, version, (release / "README.md").read_text()).encode(),
            0o644,
        ),
        (f"{info}/WHEEL", (wheel + "\n").encode(), 0o644),
    ]
    record = [f"{path},{digest(data)},{len(data)}" for path, data, _ in files]
    record.append(f"{info}/RECORD,,")
    files.append((f"{info}/RECORD", ("\n".join(record) + "\n").encode(), 0o644))

    platform = ".".join(f"{p}_{arch}" for p in PLATFORMS)
    output.mkdir(parents=True, exist_ok=True)
    path = output / f"{dist}-{version}-py3-none-{platform}.whl"
    with zipfile.ZipFile(path, "w", zipfile.ZIP_DEFLATED) as z:
        for name, data, mode in files:
            entry = zipfile.ZipInfo(name, EPOCH)
            entry.external_attr = (0o100000 | mode) << 16
            entry.compress_type = zipfile.ZIP_DEFLATED
            z.writestr(entry, data)
    logger.info("wrote {}", path)
    click.echo(path)


if __name__ == "__main__":
    main()
