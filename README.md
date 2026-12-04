# dicomfs

<p>
  <a href="https://github.com/dvolgyes/dicomfs/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/dvolgyes/dicomfs/actions/workflows/ci.yml/badge.svg" /></a>
  &nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://github.com/dvolgyes/dicomfs/releases"><img alt="Version: 0.1.3" src="https://img.shields.io/badge/version-0.1.3-orange.svg" /></a>
  <a href="https://github.com/dvolgyes/dicomfs/releases"><img alt="Status: Alpha" src="https://img.shields.io/badge/status-alpha-yellow.svg" /></a>
  &nbsp;&nbsp;&nbsp;&nbsp;
  <a href="https://github.com/dvolgyes/dicomfs/blob/main/LICENSE"><img alt="License: BSD-3-Clause" src="https://img.shields.io/badge/license-BSD--3--Clause-green.svg" /></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust: >=1.95" src="https://img.shields.io/badge/rust-%3E=1.95-blue.svg" /></a>
  <a href="https://github.com/libfuse/libfuse"><img alt="Platform: Linux" src="https://img.shields.io/badge/platform-linux-lightgrey.svg" /></a>
</p>

dicomfs mounts a DICOM server as a directory tree on Linux.
Patients, studies, series and instances become directories and `.dcm` files, so `ls`, `cp`, `find`, `tar` and DICOM viewers work on them directly.
It speaks DICOMweb or DIMSE, and it can also store files that you copy into the mount.

## Install

Install dicomfs from PyPI or crates.io:

```sh
uv tool install dicomfs    # or: pipx install dicomfs
cargo install dicomfs      # builds it with Rust 1.95 or newer
```

The PyPI package holds only a static binary for Linux on x86_64 or aarch64, with no Python code.
The [releases](https://github.com/dvolgyes/dicomfs/releases) have the same binaries as archives.
dicomfs needs `/dev/fuse` and `fusermount3` (the package `fuse3` on most distributions).

## Use

```sh
mkdir -p ~/pacs
DICOMFS_TOKEN=... dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web
DICOMFS_PASSWORD=... dicomfs mount ~/pacs --dimse-host pacs.example --called-ae PACS --username alice
```

The mount stays until Ctrl-C or SIGTERM.
`dicomfs mount --help` explains every option: credentials (token, token command, password, client certificate), TLS, cache sizes and timeouts.
Secrets come from files or environment variables, never from flag values.

## Layout

```text
~/pacs/
  patients/<PatientName>_<PatientID>_<tag>/<StudyDate>_<StudyDescription>_<tag>/
          <Modality>_<SeriesNumber>_<SeriesDescription>_<tag>/<InstanceNumber>_<SOPInstanceUID>.dcm
  studies/<StudyInstanceUID>/<SeriesInstanceUID>/<SOPInstanceUID>.dcm
  dates/<YYYY>/<MM>/<DD>/<study>/...
  query/<Key=Value,...>/<study>/...
  upload/                                        (only with --upload)
```

- `<tag>` is a short hash of the UID that keeps names unique and stable.
  Characters that are not safe in file names become `_`.
- File times are the DICOM study, series and acquisition times.
- A listing shows at most `--listing-limit` entries; a cut listing contains the file `_TRUNCATED_use_dates_or_query`.
- A file shows size 0 until it is first opened, because the size is known only after the download.

`query/` lists nothing, but every name below it is a search.
The keys are `PatientName`, `PatientID`, `AccessionNumber`, `StudyDescription`, `Modality` and `StudyDate` (`YYYYMMDD` or `YYYYMMDD-YYYYMMDD`).
`*` and `?` are wildcards, and the server applies them.
Quote the names in the shell:

```sh
ls 'query/PatientName=DOE*'
ls 'query/Modality=CT,StudyDate=20240101-20240331'
```

With `--yaml`, each study and series directory also has a `study.yaml` or `series.yaml`, and each instance has a `.yaml` file next to its `.dcm` file.

## Upload

```sh
dicomfs mount ~/pacs --dicomweb-url https://pacs.example/dicom-web --upload
mkdir -p ~/pacs/upload/batch1
cp scan/*.dcm ~/pacs/upload/batch1/
```

- A file is stored on the server when the writer closes it, and `close` returns the error if the store fails.
  `cp` and `rsync` report this error; a shell redirect (`>`) does not.
- dicomfs reads the UIDs before it sends anything, and refuses a file that is empty or not DICOM.
  With `--verify-dcm-upload`, it also refuses a file that is not complete.
- A stored file stays in `upload/`, and soon also shows in the other views.
  A file whose store failed disappears from `upload/`.
- `upload/` exists only in memory and is empty at each mount.
  `rm`, `mv` and `mkdir` there change only that view: dicomfs never deletes or renames anything on the server.
- The server decides about duplicates.
  Orthanc, by default, reports success and keeps its first copy.

| `close` error | Cause |
| -- | -- |
| `EINVAL` | Not DICOM, empty, or (with `--verify-dcm-upload`) incomplete |
| `EFBIG` | Larger than `--upload-max-bytes`, or refused by the server for its size |
| `EEXIST` | The server reported a duplicate |
| `EACCES` | The server refused the credentials |
| `ETIMEDOUT` | The server did not answer within `--request-timeout` |
| `EIO` | The server refused the file, or was not available |

Outside `upload/`, every change fails with `EROFS`.
The design is in [docs/design/upload.md](https://github.com/dvolgyes/dicomfs/blob/main/docs/design/upload.md).

## Freshness

Instances never change on a server, so dicomfs caches them without expiry, in memory (`--memory-max`, 512 MiB) and optionally on disk (`--disk-cache DIR`).
Listings expire, so a new study, series or instance shows within these times:

- 2 minutes in `patients/`, `dates/` and `query/`;
- 1 minute in a directory that changed, or was first listed, in the last hour;
- 1 hour in other directories;
- plus up to 1 minute for a name that the kernel already holds.

When a program opens the files of a directory one after another, as `cp -r` does, dicomfs fetches the next few files in advance.

## Patient data

The mount, the cache and the upload spool contain protected health information.

- Only the user who mounts the tree can read it.
- The disk cache and the upload spool are not encrypted.
  Keep the disk cache on an encrypted volume.
  The spool defaults to `$XDG_RUNTIME_DIR/dicomfs`, which is in RAM on most systems.
- dicomfs refuses plain `http`, and DIMSE credentials without TLS, to hosts other than localhost, unless a flag allows them.
  Plain DIMSE is unencrypted; use `--dimse-tls` outside trusted networks.
- Logs contain no patient names or IDs.

## DIMSE servers

- The server must offer Study Root C-FIND and C-GET, and accept the AE title of dicomfs (`--calling-ae`, default `DICOMFS`).
  dicomfs does not listen on a port, and does not use C-MOVE.
- For names in other alphabets, the server must answer in UTF-8 (`ISO_IR 192`); for Orthanc, set `DefaultEncoding` to `Utf8`.
- A file from DIMSE has the server's data set with a new file header, so its bytes can differ from the stored file.
- Upload uses C-STORE in the transfer syntax of the file, without conversion.

## Known limits

- An instance is held in memory while it is read; `--max-instance-mb` limits its size.
- Without `--verify-dcm-upload`, a file cut after its UIDs, for example by a killed writer, is sent, and some servers store it.
- Ctrl-C does not stop a store that is running; it ends at success, failure or timeout.

## License

dicomfs is under the [BSD 3-Clause License](https://github.com/dvolgyes/dicomfs/blob/main/LICENSE).
The binary includes third-party code under the licenses in [THIRD-PARTY-NOTICES.txt](https://github.com/dvolgyes/dicomfs/blob/main/THIRD-PARTY-NOTICES.txt); `dicomfs --license` prints both.
