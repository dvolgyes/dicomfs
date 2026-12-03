# dicomfs

<p>
  <a href="https://github.com/dvolgyes/dicomfs/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/dvolgyes/dicomfs/actions/workflows/ci.yml/badge.svg" /></a>
  &nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://github.com/dvolgyes/dicomfs/releases"><img alt="Version: 0.1.0" src="https://img.shields.io/badge/version-0.1.0-orange.svg" /></a>
  <a href="https://github.com/dvolgyes/dicomfs/releases"><img alt="Status: Alpha" src="https://img.shields.io/badge/status-alpha-yellow.svg" /></a>
  &nbsp;&nbsp;&nbsp;&nbsp;
  <a href="LICENSE"><img alt="License: BSD-3-Clause" src="https://img.shields.io/badge/license-BSD--3--Clause-green.svg" /></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust: >=1.95" src="https://img.shields.io/badge/rust-%3E=1.95-blue.svg" /></a>
  <a href="https://github.com/libfuse/libfuse"><img alt="Platform: Linux" src="https://img.shields.io/badge/platform-linux-lightgrey.svg" /></a>
</p>

dicomfs is a FUSE filesystem for Linux.
It shows the patients, studies, series and instances of a DICOM server as a directory tree.
It connects to the server through DICOMweb or DIMSE.
The tree is read-only.
With `--upload`, files that you write into the directory `upload/` are stored on the server.
Normal tools such as `ls`, `cp`, `find`, `tar` and DICOM viewers can read the instances as `.dcm` files.

## Patient data warning

The mounted tree and the optional disk cache contain protected health information (PHI).

- Only the user who mounts the tree can access it.
  dicomfs does not set `allow_other`, directories have mode 0500, and files have mode 0400.
  In `upload/`, directories have mode 0700 and files mode 0600.
- The upload spool holds the content of open files in `upload/`, unencrypted.
  It must be a directory that only you can access; the default, `$XDG_RUNTIME_DIR/dicomfs`, is in RAM on most systems.
- The disk cache is not encrypted.
  Put it on an encrypted volume, or do not use it.
- Plain `http` is refused for hosts other than the loopback interface, because patient data and the credentials would cross the network unencrypted.
  `--allow-insecure-http` removes this protection.
- Without `--dimse-tls`, DIMSE has no encryption.
  Use plain DIMSE on trusted networks only; dicomfs logs a warning for a host other than loopback.
  A DIMSE password or token without `--dimse-tls` is refused for hosts other than loopback.
  `--allow-insecure-dimse` removes this protection.
- dicomfs does not log patient names or IDs.
  Error messages leave out the request URL, because its query can hold patient data.
  The startup log shows the service root URL.

## Build and mount

dicomfs needs Linux with `/dev/fuse` and `fusermount3`, and Rust 1.95 or newer.

```sh
cargo build --release
mkdir -p ~/pacs
DICOMFS_TOKEN=... target/release/dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web
```

The mount stays until dicomfs receives SIGINT (Ctrl-C) or SIGTERM.
It then unmounts.

### Credentials

dicomfs sends one of these to a DICOMweb service:

- A bearer token, from `--token-file` or from the environment variable `DICOMFS_TOKEN`.
- A user name and password (HTTP Basic), from `--username` and from `--password-file` or the environment variable `DICOMFS_PASSWORD`.
- A bearer token that a program prints, from `--token-command`, for tokens that expire, such as OAuth2 tokens.

```sh
DICOMFS_PASSWORD=... target/release/dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web --username alice
```

A flag has priority over an environment variable.
`--username`, `--token-file` and `--token-command` exclude each other; with one of them, `DICOMFS_TOKEN` is ignored.
A token or password file must be a regular file of yours that only you can read (`chmod 600`).
One line end at the end of a password file is not part of the password.
Secrets are never given as flag values, because other users can see command lines.

```sh
target/release/dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web \
    --token-command "gcloud auth print-access-token"
```

The token command is a program and its arguments, separated by whitespace.
No shell runs it, so quotes and variables have no meaning; put other commands in a script.
It gets no input and no `DICOMFS_TOKEN` or `DICOMFS_PASSWORD`, and its error output goes to the error output of dicomfs.
It must end within 60 seconds with status 0, and print at most 64 KiB; the output without the whitespace around it is the token.
It runs before the mount, again when its token is 5 minutes old, and again when the server answers 401.
A search or retrieve that gets 401 is sent once more with the new token; a store is not sent again, and fails with `EACCES`.

A server can also ask for a client certificate.
`--client-cert` names a PEM file with the certificate of dicomfs and the certificates that sign it; `--client-key` names a PEM file with its private key (PKCS#8, PKCS#1 or SEC1).
The key file must be a regular file of yours that only you can read (`chmod 600`); no other user may write to the certificate file.
dicomfs checks at the start that the key matches the certificate.
A client certificate can go together with a token or a password.
With `--dimse-tls`, `--ca-file`, `--client-cert` and `--client-key` apply to the DIMSE peer in the same way.

### Static binary

```sh
scripts/build-static.sh
```

- The script builds dicomfs for the architecture of the machine with the musl C library, in a pinned Rust Alpine image in docker, and prints the path of the binary.
- All Rust and C dependencies, including the TLS library (aws-lc) and the C library, are in the binary.
  The script fails if the binary needs a shared library.
- The static binary uses the memory allocator of musl, so that it has no further dependency.
  This allocator gives large buffers back to the kernel at once, so the static binary is slower than a glibc build: uploads by about 25 % to 35 %, downloads by up to about 15 %.
- The binary runs on Linux of the same architecture, without Rust or other libraries.
  It still needs the program `fusermount3` (package `fuse3` on most distributions), because a user without root privileges mounts a FUSE filesystem through it.

### Releases

```sh
scripts/release.sh          # the next patch version, for example 0.1.0 -> 0.1.1
scripts/release.sh 0.4.0    # or a given version
git push origin main && git push origin v0.4.0
```

`scripts/release.sh` stops at the first error.
It needs a clean working tree on the branch `main`, and docker for the integration tests.
It does these steps:

1. It runs the pre-commit hooks, which include clippy and the tests, and the integration tests.
2. It sets the version in `Cargo.toml`, `Cargo.lock` and the badge of `README.md`.
   The new version must follow the current one.
3. It runs the pre-commit hooks again, and checks that `dicomfs --version` shows the new version.
4. It commits the three files as "Release VERSION" and makes the annotated tag `vVERSION`.

It does not push.
The tag `v<version>` starts the release workflow (`.github/workflows/release.yml`) when it is pushed.
The tag must be the version in `Cargo.toml`, else the workflow stops.
The workflow runs the CI workflow on the tagged commit, and publishes the release only when CI and all builds succeed.
The GitHub release has these files, each with a SHA-256 sum:

- `dicomfs-v<version>-x86_64-linux-musl.tar.gz` and `dicomfs-v<version>-aarch64-linux-musl.tar.gz`: the static binary, `README.md` and the license files.
- `dicomfs-v<version>-src.tar.gz`: the files of the tagged commit.
- `dicomfs-v<version>-vendored-src.tar.gz`: the same, with the source of all crates of `Cargo.lock` in `vendor/` and a `.cargo/config.toml` that uses them.
  `cargo build --offline --locked` then needs no network.
  The workflow builds the static binary from this archive without network before it publishes the release.

A tag with a hyphen, such as `v0.2.0-rc.1`, makes a pre-release.
`scripts/source-release.sh VERSION OUTDIR` makes the two source archives locally, from the commit `HEAD`.
The same commit and the same versions of git, cargo, tar and gzip give the same bytes.

### DIMSE

A DIMSE peer (a PACS that speaks the classic DICOM network protocol) is an alternative to DICOMweb:

```sh
target/release/dicomfs mount ~/pacs --dimse-host pacs.example --dimse-port 104 --called-ae PACS
```

- The peer must offer Study Root C-FIND and C-GET.
  It must know the AE title of dicomfs (`--calling-ae`, default `DICOMFS`) and allow C-GET to it.
  dicomfs does not listen on a port; it receives instances through C-GET on its own association.
- The peer must answer C-FIND in a character set that can show the names, such as `ISO_IR 192` (UTF-8).
  For Orthanc, set `DefaultEncoding` to `Utf8`.
  Otherwise the peer can drop characters that its character set does not have.
- A file from a DIMSE peer has the data set and the transfer syntax that the peer sends, with a file meta group from dicomfs.
  So its bytes can differ from the bytes of the stored file.
- With both `--dicomweb-url` and `--dimse-host`, dicomfs uses DICOMweb and logs that the DIMSE settings are unused.
- For `--upload`, the peer must accept C-STORE from the AE title of dicomfs.
- A peer that uses User Identity Negotiation gets the identity from the same flags and variables as DICOMweb.
  `--username` gives a user name, with the password from `--password-file` or `DICOMFS_PASSWORD` when one is given.
  Without `--username`, `--token-file` or `DICOMFS_TOKEN` gives a JSON Web Token.
  `--token-command` is for DICOMweb only.
  dicomfs does not ask the peer to confirm the identity; a peer that ignores it accepts any identity.
  A peer that refuses the identity rejects the association, and does not say why.
  A peer can refuse an association request that is larger than its largest PDU, often 16 KiB, so a long token can fail.
- `--dimse-tls` connects with TLS (DICOM TLS, PS3.15 Annex B), often on port 2762.
  The certificate of the peer must hold the name of `--dimse-host` and come from a system root or from `--ca-file`.
  For a peer that asks for a client certificate, give `--client-cert` and `--client-key`.

```sh
target/release/dicomfs mount ~/pacs --dimse-host pacs.example --dimse-port 2762 --called-ae PACS \
    --dimse-tls --ca-file ~/pacs-ca.pem --username alice --password-file ~/.pacs-password
```

## Layout

```text
<mountpoint>/
  patients/<PatientName>_<PatientID>_<tag>/
      <StudyDate>_<StudyDescription>_<tag>/
          <Modality>_<SeriesNumber>_<SeriesDescription>_<tag>/
              <InstanceNumber>_<SOPInstanceUID>.dcm
  studies/<StudyInstanceUID>/<SeriesInstanceUID>/<SOPInstanceUID>.dcm
  dates/<YYYY>/<MM>/<DD>/<study directory>/...
  query/<Key=Value,...>/<study directory>/...
  upload/<your directories and files>          (only with --upload)
```

- `<tag>` is the first 8 hexadecimal digits of the SHA-256 of the UID, or of the patient ID and its issuer.
  It keeps names unique and stable.
- Names from the server are made safe: `/`, `\`, NUL and control characters become `_`, and no name is empty, `.`, `..` or longer than 255 bytes.
- The modification time of a directory or file is the DICOM study, series or acquisition time, not the time of storage on the server.
- `patients/` and `dates/` show studies through study searches.
  A listing shows at most `--listing-limit` records.
  A listing that stops at this limit shows the file `_TRUNCATED_use_dates_or_query`.
  Use `dates/` or `query/` to get a smaller selection.
- A file of unknown size shows size 0 until it is first opened.
  The open reads the full instance, and the real size shows after it.
  `cp`, `cat`, `tar` and `rsync` read the full content.
- The memory cache and the kernel share instance content without a copy.
  While the memory cache holds an instance, a new open keeps the pages that the kernel already holds for it.

### `query/`

`query/` lists nothing.
A name below it is a search: `Key=Value` conditions separated by commas.

| Key | Selects studies with |
| -- | -- |
| `PatientName` | a matching patient name |
| `PatientID` | a matching patient ID |
| `AccessionNumber` | a matching accession number |
| `StudyDescription` | a matching study description |
| `Modality` | a series of a matching modality |
| `StudyDate` | a study date `YYYYMMDD`, or in a range `YYYYMMDD-YYYYMMDD` |

- In values other than `StudyDate`, `*` matches any text and `?` matches one character.
  The server applies the patterns, so its rules apply, for example for upper and lower case in names.
- A name with an unknown or repeated key, an empty value, a value longer than 64 bytes, a `\`, a control character, or an incomplete date selects nothing.
  Such a name does not exist, and dicomfs sends no request for it.
- A value cannot contain a comma.

Quote names in the shell, because `*`, `?`, `^` and spaces have special meanings there:

```sh
cd 'query/PatientName=DOE*'
ls 'query/Modality=CT,StudyDate=20240101-20240331'
```

### YAML view

With `--yaml`, each study directory contains `study.yaml`, each series directory contains `series.yaml`, and each instance has a `.yaml` file next to its `.dcm` file.
The YAML text is lossy and is for people and tools that read text.
`--yaml-bulk` sets how binary values such as pixel data show: as base64 text, as length and SHA-256, or not at all.

## Upload

With `--upload`, the mount has the directory `upload/`, and a DICOM Part 10 file written into it is stored on the server.
Without `--upload`, the kernel refuses every write.

```sh
target/release/dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web --upload
mkdir -p ~/pacs/upload/batch1
cp scan/*.dcm ~/pacs/upload/batch1/
```

- dicomfs stores a file when a writer closes it (or calls `fsync`), and `close` returns the error of a failed store.
  `cp` and `rsync` report this error; a shell redirect (`>`) and the uutils `touch` do not.
- Before it sends anything, dicomfs reads the identity of the file: its file meta group, and its Study, Series and SOP Instance UIDs.
  A file without a valid identity fails with `EINVAL` and is never sent: a file that is not DICOM, and an empty file, also one that was never written.
  By default, dicomfs does not check the rest of the file, and the server decides about it.
  dicomfs cannot read a data set in Deflated Explicit VR Little Endian, so such a file also fails with `EINVAL`.
- The server receives the data set byte for byte in its own transfer syntax.
  Over DICOMweb it also receives the file meta group; DIMSE does not carry the file meta group, so the server writes its own.
- With `--verify-dcm-upload`, dicomfs also checks that the whole file is complete Part 10 DICOM, and refuses other files with `EINVAL` before it sends anything.
- After a successful store, the file stays in `upload/`.
  dicomfs keeps only its path and the UIDs of the instance; a read of the file fetches the instance from the server.
  The instance shows in `studies/`, `patients/` and the other views at their next listing.
  A listing that the kernel already holds can stay old for up to `--kernel-ttl`.
- After a failed store, the file disappears from `upload/`, also when its path held an earlier instance.
- A new write to a stored path stores again, and the path then shows the new instance.
- `upload/` is held in memory only, and is empty after each mount.
  The instances stay on the server.
- `mkdir`, `rmdir`, `rm` and `mv` in `upload/` change only `upload/`.
  dicomfs never deletes or renames anything on the server.
- dicomfs does not check whether the server already has an instance.
  The server decides; Orthanc, by default, answers success and keeps the copy that it stored first, so the path then reads that copy.
- DICOMweb stores with STOW-RS.
  DIMSE stores with C-STORE, in the transfer syntax of the file only; dicomfs does not transcode, and a peer that does not accept the syntax refuses the store.

| Error of `close` or `fsync` | Cause |
| -- | -- |
| `EINVAL` | The file has no valid identity (it is empty or not DICOM), or, with `--verify-dcm-upload`, it is not complete Part 10 DICOM |
| `EFBIG` | The file is larger than `--upload-max-bytes` (a `write` fails with it too), or the server refused its size |
| `EEXIST` | The server reported a duplicate SOP Instance UID |
| `EACCES` | The server refused the credentials |
| `ETIMEDOUT` | The server took no data, or gave no answer, within `--request-timeout` |
| `EIO` | The server refused the instance or was not available |

Other operations in `upload/` can fail with `EXDEV` (a rename to or from another view, so `mv` copies), `EPERM` (links and special files), `ENOTEMPTY` and `EINVAL` (invalid names).
Changes outside `upload/` fail with `EROFS`.

The content of open files is in the spool directory, `$XDG_RUNTIME_DIR/dicomfs` by default, which is a RAM disk on most systems.
Each open file can use up to `--upload-max-bytes` of it, by default almost 4 GiB of RAM.
When the spool is full, a `write` fails with `ENOSPC`; give a smaller `--upload-max-bytes`, or a spool on a disk, if RAM is short.
The store reads the spool in small pieces, so dicomfs itself uses no more memory for large files.
The design and its residual risks are in [docs/design/upload.md](docs/design/upload.md).

## Cache and staleness

dicomfs keeps answers in memory, within `--memory-max` bytes.
The content and properties of an instance do not expire, because a stored instance does not change.
Listings expire:

| Listing | Valid for | Flag |
| -- | -- | -- |
| Not scoped to one patient, study or series (`patients/`, `dates/`, `query/`) | 2 minutes | `--global-ttl` |
| Scoped (the studies of a patient, the series of a study, the instances of a series), while active | 1 minute | `--active-ttl` |
| Scoped, while quiet | 1 hour | `--quiet-ttl` |

- A scope is active from its first listing, and after each change that dicomfs sees in it or below it.
  A scope is quiet after `--quiet-window` (1 hour) without such a change.
- A changed number of series or instances in a parent listing makes the child listing stale at once.
- The kernel also keeps names and attributes for up to `--kernel-ttl` (1 minute).

So a new study, series or instance shows within these bounds:
2 minutes in global listings, 1 minute in active scopes, and 1 hour in quiet scopes, plus up to `--kernel-ttl` for a name that the kernel already knows.

### Read-ahead

A reader that opens the files of a directory one after another, as `cp -r` does, waits for one server round trip per file.
When two opens in a directory are near each other in listing order, dicomfs fetches the next `--read-ahead` files (4) of the listing into the memory cache, so that these waits overlap.
A single open fetches nothing ahead.
A file larger than `--memory-max-item` stops read-ahead in its directory, and its transfer stops at that limit.
With 500 files of 100 KiB to 2 MiB against a local Orthanc, read-ahead 4 makes a cold `cp -r` of a series about 2.5 times faster with DICOMweb and about 3 times faster with DIMSE.
`--read-ahead 0` turns it off.

### Disk cache

`--disk-cache DIR` keeps instance content and quiet listings across mounts.
It is off by default.

- dicomfs creates `DIR` with mode 0700 if it does not exist.
  An existing `DIR` must belong to you, and others must have no access to it, or dicomfs does not mount.
- The files hold patient data unencrypted.
- File names in the cache are SHA-256 values; they contain no server text.
- `dicomfs cache clear --disk-cache DIR` removes every file of the cache.

## Flags

| Flag | Default | Meaning |
| -- | -- | -- |
| `--dicomweb-url URL` | none | Root of the DICOMweb service |
| `--token-file FILE` | `DICOMFS_TOKEN` | File that holds the bearer token, for DIMSE a JSON Web Token (mode 0600) |
| `--username USER` | none | User name for HTTP Basic authentication or the DIMSE user identity; excludes `--token-file` |
| `--password-file FILE` | `DICOMFS_PASSWORD` | File that holds the password of `--username` (mode 0600) |
| `--token-command "PROGRAM ARGS"` | none | Program that prints a bearer token; DICOMweb only |
| `--ca-file FILE` | none | PEM certificate authorities to trust in addition to the system roots, for DICOMweb or `--dimse-tls`; only you or root may write to the file |
| `--client-cert FILE` | none | PEM client certificate and the certificates that sign it, for servers that ask for one; needs `--client-key`; for DICOMweb or `--dimse-tls` |
| `--client-key FILE` | none | PEM private key of `--client-cert` (mode 0600) |
| `--request-timeout TIME` | 30s | Limit of one search (DIMSE: of each wait for a message), of each wait for data during a retrieve, and of each wait during a store |
| `--max-listing-bytes SIZE` | 64MiB | Most bytes of one search response (DIMSE: of all matches of one C-FIND) |
| `--allow-insecure-http` | off | Allows plain http to hosts other than loopback |
| `--dimse-host HOST` | none | Host of the DIMSE peer; needs `--called-ae` |
| `--dimse-port PORT` | 104 | Port of the DIMSE peer |
| `--dimse-tls` | off | TLS to the DIMSE peer, with a check of its certificate |
| `--allow-insecure-dimse` | off | Allows a DIMSE password or token without `--dimse-tls` to hosts other than loopback |
| `--called-ae TITLE` | none | AE title of the DIMSE peer |
| `--calling-ae TITLE` | DICOMFS | AE title of dicomfs |
| `--listing-limit N` | 5000 | Most records one listing shows |
| `--date-range FIRST..=LAST` | 1990..=current year | Years in `dates/` |
| `--timezone ZONE` | system zone | IANA zone of DICOM times without an offset |
| `--kernel-ttl TIME` | 60s | How long the kernel keeps names and attributes |
| `--max-idle-inodes N` | 100000 | Most inode numbers kept for nodes the kernel holds no reference to |
| `--read-ahead N` | 4 | Most files of a directory fetched ahead of a reader that opens them in order; 0 turns it off |
| `--max-instance-mb N` | 4096 | Largest DICOM file read from the server, in MiB, from 1 to 4096; a larger file fails with `EFBIG` |
| `--global-ttl TIME` | 2m | Validity of global listings |
| `--active-ttl TIME` | 1m | Validity of scoped listings while active |
| `--quiet-window TIME` | 1h | Time without a change after which a scope is quiet |
| `--quiet-ttl TIME` | 1h | Validity of scoped listings while quiet |
| `--memory-max SIZE` | 512MiB | Most bytes kept in memory |
| `--memory-max-item SIZE` | 64MiB | Largest single answer kept in memory |
| `--disk-cache DIR` | off | Directory of the disk cache |
| `--disk-max SIZE` | 20GiB | Most bytes kept on disk |
| `--disk-blob-ttl TIME` | 30d | Validity of instance content on disk |
| `--yaml` | off | Shows the YAML view |
| `--yaml-bulk MODE` | base64 | `base64`, `summary` or `omit` |
| `--yaml-max-inline SIZE` | 64MiB | Largest binary value written as base64 |
| `--upload` | off | Shows `upload/`; without it the mount is read-only |
| `--upload-spool DIR` | `$XDG_RUNTIME_DIR/dicomfs` | Directory of the content of open files in `upload/` (mode 0700) |
| `--upload-max-bytes SIZE` | 4294967295 | Largest file accepted in `upload/`, at most 4 GiB less 1 byte (the limit of the 32-bit DICOM length fields) |
| `--upload-concurrency N` | 4 | Most files stored at a time |
| `--verify-dcm-upload` | off | Checks that each file is complete Part 10 DICOM before it is sent |

Times use units, such as `90s`, `5m`, `1h 30m` or `30d`.
Sizes are bytes, or use `KiB`, `MiB`, `GiB` or `TiB`.
`RUST_LOG` sets the log level, such as `RUST_LOG=debug`; logs go to stderr.

## Known limits

- An instance is held in memory while it is read.
  `--max-instance-mb` limits one instance from the server; the default, 4096 MiB, is the 4 GiB limit of the 32-bit DICOM length fields.
  A larger instance fails with `EFBIG` after at most the limit has arrived.
  Several open instances near the limit can still use much memory, so set a lower limit, such as 64, when the archive has no large files.
  The limit does not apply to content that the disk cache kept from an earlier mount with a higher limit.
- The YAML view parses instances with dicom-rs.
  A damaged length field in an instance can make dicom-rs reserve up to 4 GiB before it fails.
  dicomfs logs the error text of dicom-rs for such an instance as it is.
- DIMSE: dicomfs uses the Study Root model only, and retrieves with C-GET only (no C-MOVE).
  When a listing stops at its limit, dicomfs aborts the association instead of sending C-CANCEL.
  An association that completes its operation waits 10 ms for the next operation with the same presentation contexts, so the files of one copy share an association.
  A listing or retrieve that fails on a waiting association runs once more on a new one, unless it timed out or already gave data.
  A store never runs twice: if the server ends a waiting association just as the store starts, the store fails.
  A retrieve needs the SOP class of the instance.
  dicomfs remembers the class from its own listings and stores; for any other instance it first asks the peer, on a second association.
  If a retrieve with a remembered class gets no data, dicomfs asks the peer for the class and retries once.
- Upload: a server that keeps its first copy of a SOP Instance UID reports success for a changed copy, and the path then reads the first copy.
  Without `--verify-dcm-upload`, a file that is cut after its UIDs, for example by a killed writer, is sent, and a server that does not check it can store it; Orthanc stores such a file over STOW-RS.
  With the flag, only a cut exactly between two top-level DICOM elements passes, and copy tools, which write in large blocks, practically never make one.
  A slow store does not stop at Ctrl-C; it ends at its success, failure or timeout.
  The spool can hold up to `--upload-concurrency` × `--upload-max-bytes` while stores run.

## Tests

```sh
cargo nextest run --workspace --all-features
```

- Profile `it` runs the tests against Orthanc, nginx and pynetdicom in docker:
  `cargo nextest run --workspace --all-features --profile it -E 'test(/^it_/)'`.
  They include Orthanc with HTTP Basic authentication, and with DICOM TLS that requires a client certificate, through the backends and through the `dicomfs mount` command.
  nginx, with OpenSSL, is a proxy in front of Orthanc that needs a bearer token and a client certificate for DICOMweb; the tests change the token that it takes, and the token command follows.
  Orthanc ignores the DIMSE user identity, so a small pynetdicom server (`crates/dicomfs-testkit/pynetdicom/scp.py`) checks it: user name, passcode and JSON Web Token, also over DICOM TLS with a client certificate.
  Its image is built from a pinned Python image and pinned, hash-checked wheels, which the first run downloads.
- Profile `fuzz` runs the slow property tests with damaged input:
  `PROPTEST_CASES=4000 cargo nextest run --workspace --all-features --profile fuzz`.
- Profile `speed` measures uploads and downloads against Orthanc in docker, with each backend, through the mount and through the backend alone:
  `cargo nextest run -p dicomfs --all-features --release --profile speed`.
  It prints the median speed and the speed of each trial, and fails only when a transfer is incomplete or wrong.
  `DICOMFS_SPEED_FILES` (500 files, with sizes spread on a log scale from 100 KiB to 2 MiB) and `DICOMFS_SPEED_TRIALS` (5) change the load.
  `DICOMFS_SPEED_READ_AHEAD` (4) sets the read-ahead window of the mount.
  One set of files must fit in the memory cache (512 MiB, about 800 files), else the second `cp -r` also downloads files from the server.
  Orthanc keeps all uploaded files in RAM, about 6.2 GiB with the defaults, so that its disk writes do not disturb the measurement.
- The mount tests need `/dev/fuse`.
- CI (`.github/workflows/ci.yml`) runs all pre-commit hooks (below), which include clippy and the tests with all features, the profile `it`, and the static build for x86_64 and aarch64.
  The test jobs fail if `/dev/fuse` is missing, so that the mount tests cannot skip.

### Pre-commit hooks

`pcm` (Pre-Commit Manager) generates `.pre-commit-config.yaml` from the numbered files in `.pre-commit-config.d/`.
Do not edit `.pre-commit-config.yaml`; change a file in `.pre-commit-config.d/` and run `pcm render --root . --all`.
Hooks for one machine only go in `.pre-commit-local-config.d/`, which git ignores.

```sh
cargo install --locked cargo-nextest cargo-deny cargo-shear
cargo install --locked cargo-about --features cli
uvx pre-commit install
uvx pre-commit run --all-files
```

- All files: file size (500 KB), UTF-8 encoding, byte order marks, invisible and bidirectional Unicode characters, line endings, trailing whitespace, merge markers, private keys and other secrets (gitleaks), spelling (typos).
- Rust: `cargo fmt`, clippy with all features and with the default features (`-D warnings`), `cargo doc` with `-D warnings`, cargo-deny, cargo-shear (unused dependencies) and the tests with all features.
- Licenses: `THIRD-PARTY-NOTICES.txt` is current (`scripts/third-party-notices.sh --check`, which needs cargo-about and jq).
- TOML, YAML, Markdown and shell: tombi, yamlfmt and yamllint, mdformat, shfmt and shellcheck.
- GitHub workflows: schema check, actionlint and zizmor.

## License

dicomfs is licensed under the BSD 3-Clause License; see [LICENSE](LICENSE).
The copyright holder is David Völgyes.

The binary also contains third-party code, each part under its own license.
[THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt) holds these notices in full:

- the Rust crates of `Cargo.lock` that the binary uses, grouped by license (generated by cargo-about from `about.toml` and `about.hbs`);
- aws-lc, the cryptography library in the crate `aws-lc-sys`;
- the Rust standard library (MIT; the notices of its other parts are in `COPYRIGHT-library.html` of the Rust toolchain);
- musl, the C library of the static builds (`licenses/musl/COPYRIGHT`).

`dicomfs --license` prints `LICENSE` and `THIRD-PARTY-NOTICES.txt`; `dicomfs --help` names the license in one line.
The release archives contain `LICENSE`, `THIRD-PARTY-NOTICES.txt` and `rust-std-COPYRIGHT-library.html`.
After a change of the dependencies, run `scripts/third-party-notices.sh`; a pre-commit hook fails while the file is not current.
