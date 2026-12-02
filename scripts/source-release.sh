#!/bin/bash
# Usage: scripts/source-release.sh VERSION OUTDIR
# Writes two source archives of the commit HEAD to OUTDIR, each with a .sha256 file:
# dicomfs-VERSION-src.tar.gz, the files of the commit, and
# dicomfs-VERSION-vendored-src.tar.gz, the same with all crates of Cargo.lock in vendor/
# and a .cargo/config.toml that uses them, so that `cargo build --offline --locked` needs
# no network. The same commit and the same tool versions give the same bytes. Needs git,
# cargo, GNU tar and gzip.
set -euo pipefail
if [ $# -ne 2 ]; then
	echo "usage: $0 VERSION OUTDIR" >&2
	exit 2
fi
name=dicomfs-$1
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
mkdir -p "$2"
out=$(CDPATH='' cd -- "$2" && pwd)
cd "$root"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

plain=$name-src.tar.gz
git archive --format=tar.gz --prefix="$name/" -o "$out/$plain" HEAD

vendored=$name-vendored-src.tar.gz
tar -xzf "$out/$plain" -C "$tmp"
if [ -e "$tmp/$name/.cargo/config.toml" ]; then
	echo "source-release.sh: .cargo/config.toml exists; the vendored archive would replace it" >&2
	exit 1
fi
mkdir "$tmp/$name/.cargo"
(cd "$tmp/$name" && cargo vendor --locked --versioned-dirs vendor >.cargo/config.toml)
mtime=$(git log -1 --format=%ct HEAD)
tar -C "$tmp" --sort=name --mtime="@$mtime" --owner=0 --group=0 --numeric-owner \
	--mode=a+rX,go-w --format=pax --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime \
	-cf - "$name" | gzip -9 -n >"$out/$vendored"

for f in "$plain" "$vendored"; do
	(cd "$out" && sha256sum "$f" >"$f.sha256")
	echo "$out/$f"
done
