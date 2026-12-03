# Contributing

## Tests

```sh
cargo nextest run --workspace --all-features
```

| Profile | Runs | Needs |
| -- | -- | -- |
| default | unit tests, and mount tests against a fake server | `/dev/fuse` |
| `it` | tests against Orthanc, nginx and pynetdicom: `-E 'test(/^it_/)'` | docker |
| `fuzz` | slow property tests with damaged input, with `PROPTEST_CASES=4000` |  |
| `speed` | upload and download speed against Orthanc, with `-p dicomfs --release` | docker, about 7 GiB RAM |

CI runs the pre-commit hooks, the profile `it` and the static build.
CI fails if `/dev/fuse` is missing, so the mount tests can never be skipped there.

## Pre-commit hooks

```sh
cargo install --locked cargo-nextest cargo-deny cargo-shear
cargo install --locked cargo-about --features cli
uvx pre-commit install
uvx pre-commit run --all-files
```

`.pre-commit-config.yaml` is generated: change a file in `.pre-commit-config.d/` and run `pcm render --root . --all`.
After a change of the dependencies, run `scripts/third-party-notices.sh` to update `THIRD-PARTY-NOTICES.txt`.

## Static binary

`scripts/build-static.sh` builds a static musl binary in a pinned Rust Alpine container and prints its path.
The musl memory allocator makes it slower than a glibc build: up to about 35 % for uploads and 15 % for downloads.

## Release

```sh
scripts/release.sh          # the next patch version, or: scripts/release.sh 0.4.0
git push origin main && git push origin vVERSION
```

`scripts/release.sh` runs all tests, sets the version in `Cargo.toml`, `Cargo.lock` and the README badge, and commits and tags the change.
It does not push.
The pushed tag starts `.github/workflows/release.yml`.
That workflow runs CI on the tag, then publishes the binaries for x86_64 and aarch64 and two source archives: a plain one and one with all dependencies vendored for offline builds.
A version with a hyphen, such as `0.2.0-rc.1`, is published as a pre-release.
