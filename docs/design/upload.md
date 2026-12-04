# Design: `upload/`

Status: implemented.
This document replaces the earlier draft, which was written before the decisions below.

## Context

dicomfs v1 shows a DICOM server as a read-only tree.
Phase 2 adds `upload/`: a DICOM Part 10 file that is written into it is stored on the server through the backend of the mount.

## Decisions

These decisions come from the user (2026-12-02):

1. `--upload` enables `upload/`.
   Without the flag, the mount stays read-only in the kernel (`MountOption::RO`), and `upload/` does not exist.
2. The server handles duplicates.
   dicomfs stores every file unconditionally and does not first ask whether the instance exists.
3. `upload/` is a namespace in memory only, and an unmount removes it.
   It holds nested directories and, for each file, its path and the identity of the stored instance (Study, Series and SOP Instance UID).
   The bytes stay on the server: a read of a stored entry fetches the instance from the server.
4. After a successful store, the entry stays in `upload/`.
   After a failed store, the operation returns the error and the entry is removed, also when it held an earlier instance.
5. `mkdir`, `rmdir`, `rm` and `mv` in `upload/` change only the namespace.
   dicomfs never deletes or renames anything on the server.
6. A new write to a stored path stores again.
   Success maps the path to the new instance, and failure removes the entry.
7. Open files keep their content in a spool in RAM (`$XDG_RUNTIME_DIR/dicomfs`), with a limit of 4 GiB less 1 byte for each file, the limit of the 32-bit DICOM length fields.
8. A file without an identity, such as an empty file or a file that is not DICOM, is not a valid upload.
   dicomfs never sends it, its close fails, and it does not stay in `upload/`.
9. Full local verification of the file is optional, with `--verify-dcm-upload`.
   Without the flag, dicomfs reads only the identity of the file, and the server decides about the rest.

## Design

### Namespace

`dicomfs::vfs::upload::Uploads` holds the entries in an arena with stable ids.
An entry has a parent, a name, and a kind: a directory with its children, or a file.
A file holds a generation number, its stored instance with the time of the store, and flags for "changed" and "being stored".
The generation increments at each write, truncate and store start.
The result of a store applies only when the entry is still present and its generation did not change, so a newer write or an unlink wins over an older store.

- The inode key of an entry is its id, so a rename does not change the inode number of anything.
- A rename replaces a file target, and a directory target must be empty (`ENOTEMPTY`).
  `RENAME_NOREPLACE` gives `EEXIST` when the target exists; `RENAME_EXCHANGE` and a move of a directory into itself give `EINVAL`.
- A name must not be empty, `.` or `..`, must not contain `/` or NUL, and must be at most 255 bytes.
  Other names give `EINVAL`.
- `upload/` and its entries use an entry and attribute TTL of 0 in the kernel, so changes show at once.
- `upload/` and its directories have mode 0700 and its files mode 0600.
  Every other node keeps mode 0500 or 0400.

### Write and store

`crates/dicomfs/src/writes.rs` owns the content of open files and their stores.

- Each open entry has an unnamed spool file (`O_TMPFILE`) in the spool directory.
  dicomfs creates the directory with mode 0700 and refuses a directory that others can access.
  The spool ends at the last release, so a stored entry without open handles holds no bytes.
- `create`, and an open with `O_TRUNC`, start an empty spool.
  dicomfs asks the kernel for `FUSE_ATOMIC_O_TRUNC`; without it the kernel truncates through `setattr`, which also works.
- An open of a stored entry without `O_TRUNC` fills the spool from the server only when a read, a write or a size change needs the old content.
  So `cp` onto a stored path never fetches.
- `write` and `setattr(size)` mark the entry changed and enforce `--upload-max-bytes` (`EFBIG`).
  `O_APPEND` writes go to the end of the spool.
  `setattr` of times, mode and owner is accepted and has no effect, because `cp -p`, `rsync -t`, `mv` across filesystems and Python's `shutil.copy` need it.
  `link`, `symlink` and `mknod` in `upload/` give `EPERM`.
- Every operation on one entry holds the lock of that entry, so no byte changes between validation and the end of the store.
- `flush` (each `close(2)` of a handle with write access) and `fsync` store a changed entry and return the error of a failed store.
  An entry without an identity fails with `EINVAL` (see Validation); so does an entry that was never written and never stored, so that `touch` and `cp` of an empty file fail.
  An emptied stored file fails the same way.
  The last `release` stores an entry that is still changed, and removes an entry that has no successful store.
  A failed entry stays until the last release, because the other handles of a forked or duplicated writer can still complete it.
- At most `--upload-concurrency` stores run at a time.
- After a successful store, the cache marks the instance as stored (see below), and the kernel forgets the attributes of the entry.
- An entry that was unlinked while it is open behaves like an unlinked file: writes succeed and nothing is stored.
- A rename between `upload/` and another view gives `EXDEV`, so `mv` copies, and the copy stores.
- Every change outside `upload/` gives `EROFS`.

### Validation

dicomfs reads the spool before any request, within `--upload-max-bytes`, in one of two depths.

By default, `dicomfs::domain::identify` reads only the identity of the file.
It needs these properties:

- the preamble and `DICM`, and a file meta group that parses, with a transfer syntax that dicomfs can read;
- a data set that parses up to and including the Series Instance UID;
- valid SOP Class, SOP Instance, Study and Series UIDs.

It does not read the data set after the Series Instance UID.
So a file that is cut or damaged after its UIDs goes to the server, and the server decides.

With `--verify-dcm-upload`, `dicomfs::domain::validate` also needs these properties:

- a data set that parses to the end, with no bytes after it, nested sequences and encapsulated pixel data included;
- meta `MediaStorageSOPClassUID` and `MediaStorageSOPInstanceUID` equal to the values in the data set.

A file without the properties of its depth gives `EINVAL`, and nothing goes to the server.
The values are untrusted: dicomfs uses them only as UIDs and cache keys.

### The `Upload` trait

The `dicomfs::domain` module defines `Upload::store(file, item) -> Result<Receipt, UploadError>`.
`Backend` stays read-only; `DicomWeb`, `Dimse` and `FakeBackend` implement both traits.

| `UploadError` | errno |
| -- | -- |
| `Exists` | `EEXIST` |
| `Unauthorized` | `EACCES` |
| `Timeout` | `ETIMEDOUT` |
| `TooLarge` | `EFBIG` |
| `Refused`, `Unavailable`, `Protocol`, `Io` | `EIO` |

Messages and logs carry status codes and failure reasons, never values of the data set, and never the names of entries in `upload/`.

**DICOMweb (STOW-RS).**
dicomfs sends `POST {root}/studies` with a `multipart/related; type="application/dicom"` body of one part, streamed from the spool with its exact length.
The store uses a client without a read timeout, because a read timeout ends an upload that takes longer than one timeout.
Instead, a store fails when the server takes no data for one timeout, or gives no answer within one timeout after the last byte.

- 200 is success, unless the response lists the instance as failed, or lists other stored instances but not this one.
- 202 is success only when the instance is in `ReferencedSOPSequence`; warnings go to the log.
- Failure reason 0111 (duplicate) is `Exists`.
- 401 and 403 are `Unauthorized`, 413 is `TooLarge`, 408 and 504 are `Timeout`, 429 and 5xx are `Unavailable`, and other 4xx are `Refused`.
- The response body has the same size limit as a search response.
  dicomfs never follows a URL in the response.

**DIMSE (C-STORE).**
The association proposes only the SOP class of the file in the transfer syntax of the file.
An association that completed a store waits 10 ms for the next store with the same pair, so the files of one copy share it.
The store is never sent twice, because the spool is read once: if the server ends a waiting association just as the store starts, the store fails.
The data set after the meta group goes as it is, in fragments that fit the PDU size of the server; dicomfs does not transcode.
A server that does not accept this pair refuses the store.
Each PDU write and the wait for the response have the timeout, so a long store that progresses does not time out.

- Status 0000 is success, and Bxxx is success with a warning.
- 0111 is `Exists`, A7xx is `Unavailable`, and any other status is `Refused`.

### Cache

`CachedBackend::stored(item)` runs after each successful store.
It drops every listing that can hold the instance (the instances of its series, the series of its study, the studies of its patient, and all global listings).
It makes the series, the study and the patient active, and drops the cached content of the instance, because a new store of the same UID can change it.
A listing whose request was in flight during the store is returned but not kept.
The kernel can still show an old listing outside `upload/` for up to `--kernel-ttl`.

## Evidence

Spike S5 recorded the FUSE callbacks of common tools (kernel 7.3.6, fuser 0.19):

- `cp` creates with `O_TRUNC`, writes, flushes and releases.
  `cp` onto an existing file opens with `O_TRUNC` when `FUSE_ATOMIC_O_TRUNC` is on.
- A shell redirect flushes the still empty file before the first write.
  bash ignores the close error of a redirect.
- `rsync` writes a temporary file, sets its times and mode, and renames it onto the target.
- `dd` creates without `O_TRUNC` and sets the size with `setattr`.
- A forked or duplicated writer flushes partial content from each process, and releases once.
- A writer killed during a write flushes the partial content and releases.
- `cp` and `rsync` report close errors.

Spike S6 recorded the answers of the pinned Orthanc image with its default configuration:

- STOW-RS of a new instance: 200.
- STOW-RS of an instance that exists: 200, with the same answer; Orthanc keeps its first copy.
- STOW-RS of a truncated file: 200, and Orthanc stores it.
  So only `--verify-dcm-upload` keeps such a file from Orthanc.
- STOW-RS of a text file: 400.
- C-STORE of an instance that exists: success.

## Security

| Threat | Control | Verification |
| -- | -- | -- |
| Writes reach the server through the browse tree | `RO` mount without `--upload`; one predicate for every changing callback; modes 0500 and 0400 outside `upload/` | unit tests of each changing operation for each view; mount tests for each errno |
| A file that is not DICOM, or a partial file, reaches the server | identity read before any request; full validation with `--verify-dcm-upload`; never-written and empty entries fail; the entry lock covers validation and store | mount tests with text, empty, never-written and truncated files, with and without the flag, and with shell redirects; Orthanc test with a truncated file and the flag |
| A hostile file uses too much memory or disk | bounded parse; `--upload-max-bytes`; unnamed spool files; `--upload-concurrency` | fuzz tests of `validate` and `identify`; `EFBIG` mount test |
| Hostile names or UIDs become paths | name checks in `Uploads`; UIDs only as keys | property tests of names |
| Other users read uploads | no `allow_other`; modes 0700 and 0600; private spool directory | mode tests; refusal of a spool that others can access |
| Patient data in logs or errors | errors carry status codes and reasons; logs carry inode numbers, not names | review of messages |
| A hostile STOW-RS response | size limit; a parse failure is `Protocol`; no URL is followed | wiremock tests with large, malformed and unexpected responses |

No new cryptography.
The multipart boundary comes from the random keys of the standard library hasher; only the framing depends on it.

## Residual risks

The user owns these risks.

- A server that keeps its first copy of a SOP Instance UID, such as Orthanc by default, reports success for a changed copy.
  The path then reads the first copy.
- Without `--verify-dcm-upload`, a file cut or damaged after its UIDs goes to the server; Orthanc stores a truncated file over STOW-RS (S6).
- With the flag, a writer killed exactly at a top-level element boundary after the UIDs can leave a valid but incomplete data set, which dicomfs stores.
- DIMSE has no TLS.
- The spool can hold up to `--upload-concurrency` × `--upload-max-bytes` while stores run, and more when many writers have files open.
- A STOW-RS store measures the wait for the answer from the moment the last byte leaves dicomfs, not from the moment the server has it.
  Data in the socket buffers (up to tens of MiB on Linux) must reach the server within that timeout.
- A slow store does not react to `FUSE_INTERRUPT`; Ctrl-C waits for the store or its timeout.
- The kernel can show an old listing outside `upload/` for up to `--kernel-ttl` after a store.

## Verification

- Default test profile: the namespace (unit and property tests), the store lifecycle through a kernel mount with the fake backend (the tool matrix of S5, failures, overwrite, concurrency, limits), STOW-RS against wiremock and a slow TCP server, and C-STORE against a scripted SCP.
- Profile `it`: with each backend, a copy into `upload/` of a mount over Orthanc stays listed, reads back, shows in `studies/`, reads the same through the other backend, and pydicom reads it.
  A changed copy with the same UIDs succeeds and reads the first copy, a truncated file fails before any request with `--verify-dcm-upload`, and a remount has an empty `upload/` and keeps the study.
  The `it` tests run with the flag, so the identity-only path is tested only with the fake backend.
