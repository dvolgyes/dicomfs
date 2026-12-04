#!/bin/bash
# Usage: scripts/third-party-notices.sh [--check]
# Writes THIRD-PARTY-NOTICES.txt, the licenses of the third-party code in the dicomfs
# binary, which `dicomfs --license` prints. With --check, fails if the file is not
# current. Needs cargo-about, jq and the Rust toolchain of rust-toolchain.toml.
set -euo pipefail
musl=1.2.6
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
out=$root/THIRD-PARTY-NOTICES.txt
cd "$root"
rust=$(sed -n 's/^channel = "\(.*\)"$/\1/p' rust-toolchain.toml)
docs=$(rustc --print sysroot)/share/doc/rust
awslc=$(cargo metadata --format-version 1 --frozen |
	jq -r '.packages[] | select(.name == "aws-lc-sys") | "\(.version) \(.manifest_path)"')
tmp=$(mktemp)
trap 'rm -f "$tmp" "$tmp.crates"' EXIT
cargo about generate --frozen -m crates/dicomfs/Cargo.toml --format json |
	jq -r '.licenses[]
		| .used_by |= map(select(.crate.source != null))
		| select(.used_by != [])
		| "================================================================================",
			"\(.name) (\(.id)), used by:",
			(.used_by[] | "- \(.crate.name) \(.crate.version)"),
			"", .text, ""' >"$tmp.crates"

rule() {
	printf '\n================================================================================\n'
}

{
	echo "Third-party software in dicomfs"
	echo
	echo "The dicomfs binary includes the third-party software below."
	echo "Each part keeps its own license, which follows in full."
	echo "1. The Rust crates of Cargo.lock that the binary uses, grouped by license."
	echo "2. aws-lc, the cryptography library in the crate aws-lc-sys."
	echo "3. The Rust standard library."
	echo "4. musl, the C library of the static Linux builds."
	rule
	echo "1. Rust crates"
	cat "$tmp.crates"
	rule
	echo "2. aws-lc, in aws-lc-sys ${awslc%% *}: its LICENSE file"
	echo
	cat "$(dirname "${awslc#* }")/LICENSE"
	rule
	echo "3. The Rust standard library, Rust $rust"
	echo
	echo "The Rust standard library is dual-licensed under the Apache License 2.0 and the MIT license."
	echo "dicomfs uses it under the MIT license below."
	echo "Some of its parts have other permissive licenses."
	echo "Their notices are in share/doc/rust/COPYRIGHT-library.html of the Rust $rust toolchain."
	echo "The release archive and the Python wheel of dicomfs include that file as rust-std-COPYRIGHT-library.html."
	echo
	sed 's|^Copyright (c) <year> <copyright holders>$|Copyright (c) The Rust Project Developers (see https://thanks.rust-lang.org)|' \
		"$docs/licenses/MIT.txt"
	rule
	echo "4. musl $musl, in the static Linux builds: its COPYRIGHT file"
	echo
	cat licenses/musl/COPYRIGHT
} | sed 's/\r$//; s/[[:space:]]*$//' | awk '!(blank && $0 == "") { print } { blank = $0 == "" }' >"$tmp"

if [ "${1-}" = --check ]; then
	if ! cmp -s "$tmp" "$out"; then
		echo "THIRD-PARTY-NOTICES.txt is not current; run scripts/third-party-notices.sh" >&2
		diff -u "$out" "$tmp" >&2 || true
		exit 1
	fi
else
	cp "$tmp" "$out"
fi
