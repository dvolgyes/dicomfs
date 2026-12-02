# Design: authentication with the server

Status: accepted, implemented.

## Context

Before this change, dicomfs had one credential: a static bearer token for DICOMweb, from `--token-file` or `DICOMFS_TOKEN`.
DIMSE had no authentication and no encryption; the only identity was the AE title.
Many servers need more:

- Orthanc and many hospital archives use HTTP Basic authentication.
- Cloud services (Google Cloud Healthcare, Azure DICOM service) and Keycloak setups give OAuth2 tokens that expire, often after one hour.
- Hospital gateways can require a client certificate (mutual TLS).
- DIMSE peers can require TLS (PS3.15 Annex B, often port 2762) and User Identity Negotiation (PS3.7 D.3.3.7).

The user chose all four additions on 2026-12-02.

## Decisions

### Flags

| Flag | DICOMweb | DIMSE |
| -- | -- | -- |
| `--username USER` | HTTP Basic user | User identity: user name |
| `--password-file FILE`, or `DICOMFS_PASSWORD` | HTTP Basic password | User identity: passcode |
| `--token-file FILE`, or `DICOMFS_TOKEN` | Bearer token | User identity: JSON Web Token |
| `--token-command CMD` | Bearer token from a program, run again when it is old or refused | refused |
| `--client-cert FILE`, `--client-key FILE` | client certificate | client certificate, with `--dimse-tls` |
| `--ca-file FILE` | extra trusted roots | extra trusted roots, with `--dimse-tls` |
| `--dimse-tls` | none | TLS with certificate check |
| `--allow-insecure-dimse` | none | allows a passcode or token over DIMSE without TLS to a remote host |

- A user name, a token file and a token command exclude each other.
- `--password-file` needs `--username`.
- `--ca-file` and `--client-cert` need a TLS connection: `--dicomweb-url` or `--dimse-tls`.
- A flag has priority over an environment variable.
  `DICOMFS_TOKEN` applies only without `--username`, `--token-file` and `--token-command`.
  `DICOMFS_PASSWORD` applies only with `--username` and without `--password-file`.
- DICOMweb needs a password with a user name.
  DIMSE sends the user name alone when no password is given.

### Secrets

- Secrets come only from files and environment variables, never from a flag value, because other users can see command lines in `/proc`.
- A password, token or private key file must be a regular file of the user that only the user can read (mode 0600 or stricter).
  A certificate or CA file must be a file of the user or of root that no other user can write.
- Debug output, logs and error texts never contain a secret.
  HTTP header values of credentials are marked sensitive.
- dicomfs keeps secrets in memory for the life of the mount, and does not clear the memory.

### Transport rules

- DICOMweb keeps its rules: https, or http to loopback only unless `--allow-insecure-http`; no redirects; credentials go only to the configured origin.
- DIMSE refuses a passcode or token without `--dimse-tls` to a host other than loopback, unless `--allow-insecure-dimse`.
  A user name alone is not a secret and needs no TLS.
  `DICOMFS_TOKEN` and `DICOMFS_PASSWORD` count as given: a DIMSE mount to a remote host without TLS fails when one of them applies.
- TLS uses rustls with the aws-lc-rs provider and its safe default versions (TLS 1.2 and 1.3).
  The server certificate is checked against the system roots and the `--ca-file` roots, for the name of `--dimse-host` or the host of the URL.
  dicomfs makes no own choice of cipher suite, version, or key type, and generates no key.

### Token command

- The value of `--token-command` is a program and its arguments, separated by whitespace.
  dicomfs runs it without a shell; quotes and variables have no meaning.
  A program that needs other arguments goes into a small script.
- The program gets no input, its error output goes to the error output of dicomfs, and it must end within 60 seconds with status 0.
  Its output, at most 64 KiB, without the whitespace around it, is the token.
- `DICOMFS_TOKEN` and `DICOMFS_PASSWORD` are removed from its environment.
- dicomfs runs it at the start, before the mount, and again when the token is older than 5 minutes or when the server answers 401.
  A search or retrieve that gets 401 is sent once more with the new token.
  A store is not sent again, because its content is read once; it fails with `EACCES`, and the next store uses the new token.
- Only one run happens at a time; requests that wait for it use its result.
- When a run because of age fails, dicomfs logs a warning and keeps the old token.
  When a run because of a 401 fails, the request fails with `EACCES`.

## Threats and controls

| Threat | Control | Check that fails without the control |
| -- | -- | -- |
| Another local user reads a secret | secrets from owner-only files or the environment; never in flags | permission test for each secret file |
| A secret reaches a log or error text | `Debug` of secret types hides the value; sensitive header values; errors name the file, not the content | test of the `Debug` output and of error texts |
| A secret crosses the network in clear | https rule; DIMSE secret rule; TLS with certificate check | config test: secret over plain DIMSE to a remote host fails; TLS test: unknown CA fails |
| A credential goes to another server | no redirects; no URL from the server is followed | existing redirect test |
| Server impersonation | certificate check against the system and `--ca-file` roots, for the configured name | test with a server whose CA is not trusted, and with a wrong name |
| A token command runs other code | no shell; program and arguments are passed as they are | test with shell characters in an argument |
| A hanging or noisy token command | 60 s limit, process killed; output limit 64 KiB | tests with a slow and a large output |
| Many 401 answers start many runs | one run at a time; waiting requests use its result | concurrency test counts runs |
| A client key that others can read | key file must be owner-only | permission test |

Residual risks, owner: the user.

- A secret stays in process memory and can reach a core dump or swap.
- The token program is trusted: it runs with the rights of the user.
  When it is too slow, dicomfs kills the program, but not the processes that the program started.
  A separate process group would allow that, but would also stop a program that asks for input on the terminal.
- A DIMSE peer that ignores User Identity Negotiation accepts any identity; dicomfs cannot tell.
  dicomfs does not ask the peer for a positive response, because dicom-ul 0.10 always sends the request without it.
- A DIMSE peer can refuse an association request larger than its largest PDU, often 16 KiB; a long JSON Web Token then fails.
  Orthanc accepts it: a test sends an identity of 65 000 bytes.
  dicomfs refuses identities of more than 65 000 bytes, the limit of the request format.
- With `--allow-insecure-dimse` or `--allow-insecure-http`, credentials cross the network in clear.
- A rejected association does not say why; a wrong passcode shows as "the server rejected the association".
- Orthanc ignores User Identity Negotiation.
  The tests check the identity that dicomfs sends with the scripted DIMSE server and with a pynetdicom server, but not with an archive of a vendor.

## Alternatives considered

- Built-in OAuth2 flows (client credentials, device code): much code and many provider differences; a token command covers them with the tools of each provider.
- Secrets as flag values: visible to other users.
- A shell for the token command: allows quoting, but also injection through the configuration; a script gives the same power.
- Kerberos, SAML and AWS SigV4: rare for this use, and much complexity.

## Steps

1. HTTP Basic authentication for DICOMweb.
2. Token command for DICOMweb.
3. Client certificate for DICOMweb.
4. TLS and client certificate for DIMSE.
5. User Identity Negotiation for DIMSE.
6. Tests against Orthanc with authentication and DICOM TLS.
   Orthanc runs with HTTP Basic authentication, and with DICOM TLS that requires a client certificate from the test CA.
   The tests use the backends and the `dicomfs mount` command, with the password from a file and from `DICOMFS_PASSWORD`.
7. Tests against a pynetdicom server that checks the user identity, with and without DICOM TLS.
   The test certificates have the extensions that the strict X.509 checks of OpenSSL require, because Python 3.13 enables these checks.
8. Tests through nginx, with OpenSSL, in front of Orthanc, for DICOMweb.
   nginx needs a bearer token and a client certificate from the test CA.
   The tests use the backend and the `dicomfs mount` command, with the token from a file, from `DICOMFS_TOKEN` and from a token command.
   nginx then takes a new token, and the tests count the runs of the token command: one more run for a listing, and one for a store, which fails once.
