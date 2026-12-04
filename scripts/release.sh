#!/bin/bash
# Usage: scripts/release.sh [VERSION]
# Prepares the release VERSION, by default the next patch version. It runs the pre-commit
# hooks and the integration tests, sets VERSION in Cargo.toml, Cargo.lock and README.md,
# runs the hooks again, commits the three files and makes the tag vVERSION. It does not
# push. Pre-releases are -alpha.N, -beta.N or -rc.N, which PyPI orders the same way.
# It stops at the first error. Needs a clean working tree on the branch main, docker,
# cargo-nextest and uvx.
set -euo pipefail
if [ $# -gt 1 ]; then
	echo "usage: $0 [VERSION]" >&2
	exit 2
fi
die() {
	echo "release.sh: $*" >&2
	exit 1
}
step() {
	echo "==> $*" >&2
}
root=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"
semver='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-(alpha|beta|rc)\.(0|[1-9][0-9]*))?$'
hooks=(uvx pre-commit@4.7.0 run --all-files)

branch=$(git symbolic-ref --short HEAD)
[ "$branch" = main ] || die "the branch is $branch, not main"
[ -z "$(git status --porcelain)" ] || die "the working tree has changes"
current=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ $current =~ $semver ]] || die "Cargo.toml has no valid version: '$current'"
read -r major minor patch <<<"${BASH_REMATCH[1]} ${BASH_REMATCH[2]} ${BASH_REMATCH[3]}"
pre=${BASH_REMATCH[4]}
if [ $# -eq 1 ]; then
	new=${1#v}
elif [ -n "$pre" ]; then
	new=$major.$minor.$patch
else
	new=$major.$minor.$((patch + 1))
fi
[[ $new =~ $semver ]] || die "'$new' is not a version MAJOR.MINOR.PATCH[-alpha.N|-beta.N|-rc.N]"
old=("$major" "$minor" "$patch")
next=("${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}")
order=0
for i in 0 1 2; do
	if [ "${next[i]}" -ne "${old[i]}" ]; then
		order=$((next[i] > old[i] ? 1 : -1))
		break
	fi
done
if [ "$order" -lt 0 ] || { [ "$order" -eq 0 ] && { [ -z "$pre" ] || [ "$new" = "$current" ]; }; }; then
	die "$new does not follow the current version $current"
fi
tag=v$new
if git rev-parse -q --verify "refs/tags/$tag" >/dev/null; then
	die "the tag $tag exists"
fi
docker info >/dev/null 2>&1 || die "docker does not answer; the integration tests need it"
step "release $current -> $new"

step "pre-commit hooks, with clippy and the tests"
"${hooks[@]}"
step "integration tests"
cargo nextest run --workspace --all-features --locked --profile it -E 'test(/^it_/)'

step "set the version $new"
replace() {
	local file=$1 from=$2 to=$3
	sed -i "s/${from//./\\.}/${to}/" "$file"
	git diff --quiet -- "$file" && die "$file: '$from' not found"
	return 0
}
replace Cargo.toml "^version = \"$current\"\$" "version = \"$new\""
cargo update --workspace --offline
git diff --quiet -- Cargo.lock && die "cargo update did not change Cargo.lock"
replace README.md "Version: $current\"" "Version: $new\""
badge=${current//-/--}
sed -i "s/badge\/version-${badge//./\\.}-/badge\/version-${new//-/--}-/" README.md
changed=$(git diff --name-only | sort | tr '\n' ' ')
[ "$changed" = "Cargo.lock Cargo.toml README.md " ] || die "unexpected changed files: $changed"
[ "$(git diff -U0 README.md | grep -c "^+.*version-${new//-/--}-")" -eq 1 ] || die "README.md: the badge did not change"

step "pre-commit hooks again, with the new version"
"${hooks[@]}"
shown=$(cargo run -q --locked -p dicomfs -- --version)
[ "$shown" = "dicomfs $new" ] || die "the binary says '$shown', not 'dicomfs $new'"

step "commit and tag"
git add Cargo.toml Cargo.lock README.md
git commit -q -m "Release $new"
git tag -a "$tag" -m "dicomfs $new"
step "done; to start the release workflow, push the commit and then the tag:"
echo "git push origin main && git push origin $tag" >&2
echo "$tag"
