# Design: `upload/` (phase 2)

Status: design only.
Nothing in this document is implemented.
Each spike below must have a recorded result before the increments that depend on it start.

## Context

dicomfs v1 shows a DICOM server as a read-only tree.
Phase 2 adds `upload/`: a DICOM Part 10 file that a user copies into it is stored on the server, through the backend of the mount.

Facts from the v1 code:

- The mount uses `MountOption::RO` (`crates/dicomfs/src/mount.rs`).
  The kernel therefore refuses every write before dicomfs sees it.
- `Backend` (`crates/dicomfs-core/src/backend.rs`) has read operations only.
- The cache tracks activity per scope (patient, study, series) in `crates/dicomfs-cache/src/activity.rs`.
  A change in a scope also marks its parents active.
- The read path holds a fetched instance in memory; v1 has no spool file.

Facts from the protocols (to confirm in spike S6):

- STOW-RS stores instances with `POST {root}/studies` and a `multipart/related; type="application/dicom"` body.
  The response is a DICOM JSON object with `ReferencedSOPSequence` (0008,1199) and `FailedSOPSequence` (0008,1198) with `FailureReason` (0008,1197).
  HTTP 200 means all stored, 202 means stored with warnings or partly failed, 409 means none stored.
- C-STORE sends one instance on an association that has an accepted presentation context for its SOP class and transfer syntax.
  Status 0000 is success, B000, B006 and B007 are warnings, A7xx is out of resources, and A9xx and Cxxx are failures.

## Goals and non-goals

Goals:

1. `cp file.dcm <mnt>/upload/` stores the instance on the server, and `cp` reports a failure as a failed close.
2. The stored instance shows in the tree at once, without waiting for a listing to expire.
3. A file outside `upload/`, or a file that is not DICOM, is never sent to the server.
4. The bytes of the data set reach the server unchanged.
5. A mount without the upload flag stays read-only in the kernel, as in v1.

Non-goals: changing or deleting instances on the server, transcoding, anonymization, folders inside `upload/`, and upload of DICOMDIR media sets.

## Decisions

### D1: Upload is opt-in, and only then is the mount writable

`--upload` enables `upload/`.
Without it, the mount keeps `MountOption::RO`, and `upload/` does not exist.

With `--upload`, the mount drops `MountOption::RO`.
Each write callback then refuses every node outside `upload/` with `EROFS`: `create`, `mknod`, `mkdir`, `write`, `setattr`, `unlink`, `rmdir`, `rename`, `link`, `symlink`, and `open` with write access.
One function, `writable(node) -> bool`, decides this for every callback.
An E2E test checks each callback on a node of each view.

Alternative considered: a second mount point only for uploads, so that the browse tree keeps the kernel's read-only check.
It is safer against a missed callback, but it needs a second mount and does not match the layout of the plan.
The opt-in flag keeps the kernel check for every mount that does not upload, so the risk applies only where the user asks for uploads.

### D2: A file is stored when it is complete

Each file in `upload/` is in one of these states:

| State | Meaning | Visible as |
| -- | -- | -- |
| `Writing` | at least one open handle can write | `upload/<name>` |
| `Storing` | the store request runs | `upload/<name>` |
| `Stored` | the server confirmed it | `upload/<name>` until it lingers out |
| `Failed` | validation or the store failed | `upload/<name>` and `upload/.failed/<name>.error` |

A store starts at `flush` (each `close(2)` of a descriptor), when all these conditions hold:

- The file has data that was not stored yet.
- The file is a complete Part 10 file (D3).
- No other handle of the file is open for writing.

`flush` then waits for the store, so its error reaches `close(2)`, and `cp` reports it.
At `release` (the last close), a file that is not stored is validated and stored the same way; its error goes to `upload/.failed/<name>.error`, because the kernel discards `release` errors.

Reasons:

- A shell redirect (`cmd > upload/x.dcm`) opens the file, and the shell closes its copy before the command writes.
  That `flush` sees an empty file, and nothing is stored.
- Descriptors that `dup` or `fork` share one handle.
  The condition on other handles prevents a store while another handle still writes.
- A writer that the kernel kills still gets a `flush`.
  A file cut inside an element fails validation.
  A file cut exactly at an element boundary is a valid but incomplete data set; spike S5 checks whether dicomfs can detect the exiting writer from `/proc/<pid>`.
  If it cannot, this case is a residual risk (see Security), and the README states it.

After `Stored`, the entry stays for `--upload-linger` (default 30 s) after its last close.
`rename`, `setattr` (times and mode) and `unlink` of the entry succeed in this time and change nothing on the server.
rsync writes a temporary name, closes it, sets its times, and renames it; without the linger, the rename fails with `ENOENT`.
A `write` to a `Stored` entry fails with `EBADF`, because the server already holds the instance.

### D3: Validation before any request

dicomfs reads the file meta group and the data set up to Pixel Data, with a size bound, and checks:

- The preamble and `DICM` are present, and the meta group parses.
- `MediaStorageSOPClassUID` and `MediaStorageSOPInstanceUID` equal `SOPClassUID` and `SOPInstanceUID` in the data set.
- `StudyInstanceUID`, `SeriesInstanceUID` and `SOPInstanceUID` pass `Uid::parse`.
- The file is not larger than `--upload-max-bytes` (default 4 GiB); a larger write fails with `EFBIG`.
- The data set parses to the end of the file, with no bytes after it.

Validation reads the file; it never changes it.
The result is the key (study, series, instance), the patient key, the SOP class and the transfer syntax.
These values come from untrusted input; they are used only as UIDs and cache keys, never as paths.

### D4: A separate `Upload` interface

```rust
#[async_trait]
pub trait Upload: Send + Sync + fmt::Debug {
    /// Stores one Part 10 file. `file` reads from the start of the file.
    async fn store(&self, file: &mut Source<'_>, item: &Item) -> Result<Receipt, UploadError>;
}
```

- `Source` is `dyn AsyncRead + Send + Unpin`, the read counterpart of the read path's `Sink`.
- `Item` holds the validated values of D3.
- `Receipt` holds the warnings of the server, as text without data-set values.
- `UploadError` has `Exists`, `Refused(reason)`, `Unauthorized`, `Timeout`, `Unavailable`, `TooLarge` and `Protocol`.
  It maps to errno: `EEXIST`, `EIO`, `EACCES`, `ETIMEDOUT`, `EIO`, `EFBIG`, `EIO`.
- `Backend` stays read-only.
  `DicomWeb` and `Dimse` implement both traits; `FakeBackend` implements both for tests.
  A read-only consumer cannot store by mistake, because it holds only `Arc<dyn Backend>`.

DICOMweb: one STOW-RS request per file, streamed from the spool file, with the same client, token and TLS settings as the reads.
The response is parsed with a size limit; a 202 with the instance in `FailedSOPSequence` is a failure.

DIMSE: one association per file that proposes the SOP class of the file with its own transfer syntax only.
The data set bytes after the meta group go out as they are.
If the peer does not accept that transfer syntax, the store fails with `Refused`; dicomfs does not transcode.

### D5: An existing instance is refused

Before a store, dicomfs lists the instances of the series.
If the SOP Instance UID is present, the store fails with `EEXIST` and does not send the file.
`--upload-replace` skips this check; the server's own policy then decides.

The check and the store are two requests, so another client can store the same instance in between.
The server policy decides that case.

### D6: The tree shows a stored instance at once

`CachedBackend` gets `stored(&Item)`:

- It marks the series, the study and the patient active, through the existing propagation.
- It drops the cached instance listing of the series, the series listing of the study, the study listing of the patient, and all global listings.

The FUSE layer then calls `inval_entry` for the affected directories that have an inode, so the kernel forgets the old listing.

### D7: Spool

Each file in `upload/` is an unnamed `O_TMPFILE` in a directory of mode 0700, so the kernel removes it on close or crash.
The directory is `--upload-spool` (default `$XDG_RUNTIME_DIR/dicomfs`).
`$XDG_RUNTIME_DIR` is often memory (tmpfs); `--upload-max-bytes` and `--upload-max-files` (default 16) bound it.
A `create` beyond `--upload-max-files` fails with `ENOSPC`.
At most `--upload-concurrency` stores (default 2) run at the same time; `flush` waits for a free slot.

## Security

Assets: patient data in the uploaded files; the integrity of the archive on the server; the local account.
Trust boundaries: local writers → dicomfs (untrusted file content); dicomfs → server (a new write path); server responses → dicomfs.

| Threat | Control | Verification (must fail without the control) |
| -- | -- | -- |
| A tool writes into the browse tree and changes the server | D1: kernel `RO` without `--upload`; `writable(node)` in every write callback | E2E: each write callback on each view gives `EROFS`, with and without `--upload` |
| Editor swap files, partial files or other files reach the server | D2 completeness conditions; D3 validation before any request | E2E: shell redirect, killed writer cut inside an element, text file; the fake backend counts 0 stores |
| An upload replaces an instance on the server | D5 existence check; replacement only with `--upload-replace` | Fake and Orthanc tests: second upload gives `EEXIST`, server content unchanged |
| A hostile file exhausts memory or disk | D3 size bound; D7 file and byte limits; bounded parse up to Pixel Data | fuzz test of the validator; E2E `EFBIG` and `ENOSPC` |
| A hostile file name or UID becomes a path | names in `upload/` pass `naming::component`; UIDs only as keys | proptest of names; a file with UID `../../x` is refused |
| Other local users read uploads | no `allow_other`; `upload/` mode 0700, files 0600; spool `O_TMPFILE` in a 0700 directory | `stat` mode checks; spool directory permission refusal test |
| Patient data in logs or error files | errors name the file and the status, never data-set values | log-capture test; `.error` content test |
| The server answers with a huge or hostile STOW response | response size limit; parse failure is `Protocol` | wiremock: huge, malformed and wrong-type responses |

Residual risks (owner: the user):

- A file cut exactly at an element boundary by a killed writer passes validation, unless spike S5 finds a reliable check.
- The existence check of D5 is not atomic with the store.
- DIMSE stores have no encryption and no authentication beyond AE titles, as for reads.
- The spool in `$XDG_RUNTIME_DIR` can use memory up to `--upload-max-bytes` × `--upload-max-files`.

Cryptography: none new.
STOW-RS uses the existing rustls client.

## Spikes

| ID | Unknown | Probe | Falsifier → fallback |
| -- | -- | -- | -- |
| S5 | `flush` and `release` order, counts and process for `cp`, `cp -r`, `rsync` (temp name, `utimensat`, rename), shell redirect, Python `shutil.copy`, `mv` from another filesystem, `dd`, and a writer killed with SIGKILL; which tools report a `close(2)` error; whether `/proc/<pid>` shows an exiting writer during its `flush` | throwaway FUSE filesystem that logs each callback and fails `flush` on request | A tool ignores close errors → document it; `.failed/` remains the only report. No exit signal → the residual risk stays. |
| S6 | Orthanc STOW-RS response bodies for success, duplicate and unknown SOP class; C-STORE status for a duplicate; Orthanc `OverwriteInstances` default | requests against the pinned Orthanc image | Responses differ from the standard → adapt the parser and record the difference. |

## Increments

Each increment ends with `pre-commit run --all` green and one atomic commit.

| # | Increment | Observable outcome / check | Depends on |
| -- | -- | -- | -- |
| U0 | Spikes S5 and S6 | each spike has a recorded observation against its falsifier | v1 |
| U1 | `Upload`, `Source`, `Item`, `Receipt`, `UploadError` in `dicomfs-core`; validator (D3) with fuzz target; `FakeBackend` store | validator unit tests and fuzz; fake store round trip | U0 |
| U2 | STOW-RS in `dicomfs-dicomweb` | wiremock: 200, 202 with failure, 409, 401, 413, timeout, huge and malformed bodies | U1 |
| U3 | C-STORE in `dicomfs-dimse` | scripted SCP: success, warning, failure statuses, refused transfer syntax, abort | U1 |
| U4 | `CachedBackend::stored` (D6) | FakeClock tests: listings drop, scopes become active, parents follow | U1 |
| U5 | FUSE: `--upload`, `writable(node)`, spool, states of D2, linger, `.failed/`, kernel invalidation, limits | E2E with the fake backend: tool matrix of S5, refusals, limits, modes, immediate visibility | U0, U1, U4 |
| U6 | Orthanc tests and README | upload through the mount with each backend, then fetch with the other backend and compare data sets; duplicate refusal | U2, U3, U5 |

U2, U3 and U4 are independent of each other.

## Decisions for the user

These choices change behavior that other people see; the design uses the first option of each until the user decides.

1. Existing instances: refuse with `EEXIST` (recommended), or leave the decision to the server.
2. After success: the file lingers 30 s and then goes away (recommended), or it stays until the user removes it.
3. Upload is a per-mount opt-in flag (recommended), or `upload/` is always present.
