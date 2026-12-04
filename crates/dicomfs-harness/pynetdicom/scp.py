"""A DICOM server for the integration tests of dicomfs that checks the user identity.

It serves the Part 10 files in /data for Study Root C-FIND and C-GET, and keeps the
instances of C-STORE requests in memory. An association must carry the identity that the
environment names: SCP_ID_TYPE (1 user, 2 user and passcode, 5 JSON Web Token),
SCP_ID_PRIMARY and SCP_ID_SECONDARY. A wrong identity rejects the association; a request
on an association without an identity gets the status Refused: Not Authorized. With
/tls/server.pem, the server uses TLS and accepts only clients with a certificate that
/tls/ca.pem signed. Each identity and each request is logged to stderr.
"""

import fnmatch
import logging
import os
import ssl
import threading
from collections.abc import Iterator
from pathlib import Path

from pydicom import dcmread
from pydicom.dataset import Dataset
from pydicom.multival import MultiValue
from pynetdicom import AE, ALL_TRANSFER_SYNTAXES, AllStoragePresentationContexts, evt
from pynetdicom.events import Event
from pynetdicom.sop_class import (
    StudyRootQueryRetrieveInformationModelFind,
    StudyRootQueryRetrieveInformationModelGet,
    Verification,
)

PORT = 11112
NOT_AUTHORIZED = 0x0124
UNABLE_TO_PROCESS = 0xC000
PENDING = 0xFF00
LEVELS = {
    "STUDY": "StudyInstanceUID",
    "SERIES": "SeriesInstanceUID",
    "IMAGE": "SOPInstanceUID",
}
CONTROL = {"QueryRetrieveLevel", "SpecificCharacterSet"}

log = logging.getLogger("scp")


class Archive:
    """Data sets in memory, shared by all associations."""

    _lock: threading.Lock
    _items: list[Dataset]

    def __init__(self, items: list[Dataset]) -> None:
        self._lock = threading.Lock()
        self._items = items

    def add(self, ds: Dataset) -> None:
        with self._lock:
            self._items = [
                x for x in self._items if x.SOPInstanceUID != ds.SOPInstanceUID
            ]
            self._items.append(ds)

    def items(self) -> list[Dataset]:
        with self._lock:
            return list(self._items)


def expected() -> tuple[int, bytes, bytes]:
    """The identity that the environment names."""
    return (
        int(os.environ["SCP_ID_TYPE"]),
        os.environ["SCP_ID_PRIMARY"].encode(),
        os.environ.get("SCP_ID_SECONDARY", "").encode(),
    )


def identity(event: Event, want: tuple[int, bytes, bytes]) -> tuple[bool, None]:
    got = (event.user_id_type, event.primary_field, event.secondary_field or b"")
    verified = got == want
    user = got[1].decode(errors="replace") if got[0] in (1, 2) else "-"
    log.info(
        "identity type=%d user=%s bytes=%d verified=%s",
        got[0],
        user,
        len(got[1]),
        verified,
    )
    return verified, None


def authorized(event: Event, service: str) -> bool:
    known = event.assoc.requestor.user_identity is not None
    log.info("request service=%s identity=%s", service, known)
    return known


def values(value: object) -> list[str]:
    items = value if isinstance(value, MultiValue) else [value]
    return [str(v) for v in items]


def matches(query: Dataset, ds: Dataset) -> bool:
    """Whether `ds` matches every non-empty key of `query`: UID lists, date ranges, and
    wildcards for other values."""
    for elem in query:
        if elem.keyword in CONTROL or elem.VR == "SQ" or elem.value in (None, "", []):
            continue
        have = str(ds.get(elem.keyword, ""))
        if elem.VR == "UI":
            if have not in values(elem.value):
                return False
        elif elem.VR == "DA" and "-" in str(elem.value):
            first, last = str(elem.value).split("-", 1)
            if not have or (first and have < first) or (last and have > last):
                return False
        elif not fnmatch.fnmatchcase(have, str(elem.value)):
            return False
    return True


def counts(ds: Dataset, items: list[Dataset]) -> dict[str, object]:
    study = [x for x in items if x.StudyInstanceUID == ds.StudyInstanceUID]
    series = [x for x in study if x.SeriesInstanceUID == ds.SeriesInstanceUID]
    return {
        "NumberOfStudyRelatedInstances": len(study),
        "NumberOfStudyRelatedSeries": len({x.SeriesInstanceUID for x in study}),
        "NumberOfSeriesRelatedInstances": len(series),
        "ModalitiesInStudy": sorted({x.Modality for x in study if "Modality" in x}),
    }


def answer(query: Dataset, ds: Dataset, items: list[Dataset]) -> Dataset:
    r = Dataset()
    r.SpecificCharacterSet = "ISO_IR 192"
    r.QueryRetrieveLevel = query.QueryRetrieveLevel
    computed = counts(ds, items)
    for elem in query:
        if elem.keyword in CONTROL:
            continue
        if elem.keyword in computed:
            setattr(r, elem.keyword, computed[elem.keyword])
        elif elem.tag in ds:
            r[elem.tag] = ds[elem.tag]
        else:
            r[elem.tag] = elem
    return r


def search(query: Dataset, items: list[Dataset]) -> list[Dataset] | None:
    """One data set for each entity of the query level that matches, or None for an
    unknown level."""
    key = LEVELS.get(str(query.get("QueryRetrieveLevel", "")))
    if key is None:
        return None
    found: dict[str, Dataset] = {}
    for ds in items:
        if matches(query, ds):
            found.setdefault(str(ds.get(key, "")), ds)
    return list(found.values())


def find(event: Event, archive: Archive) -> Iterator[tuple[int, Dataset | None]]:
    if not authorized(event, "find"):
        yield NOT_AUTHORIZED, None
        return
    items = archive.items()
    found = search(event.identifier, items)
    if found is None:
        yield UNABLE_TO_PROCESS, None
        return
    for ds in found:
        if event.is_cancelled:
            yield 0xFE00, None
            return
        yield PENDING, answer(event.identifier, ds, items)


def get(event: Event, archive: Archive) -> Iterator[int | tuple[int, Dataset | None]]:
    if not authorized(event, "get"):
        yield 1
        yield NOT_AUTHORIZED, None
        return
    query = event.identifier
    found = [
        ds for ds in archive.items() if query.QueryRetrieveLevel == "IMAGE" and matches(query, ds)
    ]
    yield len(found)
    for ds in found:
        yield PENDING, ds


def store(event: Event, archive: Archive) -> int:
    if not authorized(event, "store"):
        return NOT_AUTHORIZED
    ds = event.dataset
    ds.file_meta = event.file_meta
    archive.add(ds)
    return 0x0000


def tls() -> ssl.SSLContext | None:
    if not Path("/tls/server.pem").exists():
        return None
    ctx = ssl.create_default_context(ssl.Purpose.CLIENT_AUTH, cafile="/tls/ca.pem")
    ctx.verify_mode = ssl.CERT_REQUIRED
    ctx.load_cert_chain("/tls/server.pem", "/tls/server.key")
    return ctx


def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(name)s %(message)s")
    logging.getLogger("pynetdicom").setLevel(logging.WARNING)
    archive = Archive([dcmread(p) for p in sorted(Path("/data").glob("*.dcm"))])
    ae = AE(ae_title="PYNETDICOM")
    ae.add_supported_context(Verification)
    ae.add_supported_context(StudyRootQueryRetrieveInformationModelFind)
    ae.add_supported_context(StudyRootQueryRetrieveInformationModelGet)
    for cx in AllStoragePresentationContexts:
        ae.add_supported_context(
            cx.abstract_syntax, ALL_TRANSFER_SYNTAXES, scp_role=True, scu_role=False
        )
    handlers = [
        (evt.EVT_USER_ID, identity, [expected()]),
        (evt.EVT_C_FIND, find, [archive]),
        (evt.EVT_C_GET, get, [archive]),
        (evt.EVT_C_STORE, store, [archive]),
    ]
    ae.start_server(("0.0.0.0", PORT), block=False, evt_handlers=handlers, ssl_context=tls())
    log.info("ready instances=%d", len(archive.items()))
    threading.Event().wait()


if __name__ == "__main__":
    main()
