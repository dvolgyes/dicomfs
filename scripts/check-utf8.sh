#!/bin/bash
# Usage: scripts/check-utf8.sh FILE... — fail if a file is not valid UTF-8
set -euo pipefail
rc=0
for f in "$@"; do
	if ! iconv -f UTF-8 -t UTF-8 "$f" >/dev/null 2>&1; then
		echo "$f: not valid UTF-8" >&2
		rc=1
	fi
done
exit "$rc"
