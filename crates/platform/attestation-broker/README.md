# attestation-broker

Reusable attestation broker library. The `bin` feature enables the HTTP server.

## Play attestation

Flow: the client calls `POST /v1/attest/play/nonce` (single use, 5-minute
TTL), runs Play Age Signals, and requests a Standard Integrity token with
`requestHash = base64url(SHA-256(domain + "\n" + nonce + "\n" + claim))`
(unpadded). It then posts `{token, claim, nonce}` to `POST /v1/attest/play`. The
broker spends the nonce, has Google decode the token, and checks the package,
hash, verdict age (120 s), `PLAY_RECOGNIZED`, `MEETS_DEVICE_INTEGRITY` and
`LICENSED` before mapping the claim to a protection class. Responses carry
`protection` next to `token`, `exp` and `scopes`.

Configuration:

- `--play-package` / `ATTESTATION_PLAY_PACKAGE`: required Android package ID
  (for example, `com.example.game`).
- `--play-age-hash-domain` / `ATTESTATION_PLAY_AGE_HASH_DOMAIN`: required hash
  domain. Configure the client's existing value byte-for-byte; there is no default.
- `PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE`: path to the Google service-account
  key JSON, read once at startup. If it is unset, unreadable or invalid, both
  Play routes answer 503 and every other route keeps serving. Never commit the
  file; deploy it as a secret.
- `--play-adult-age-sources` (default `TIER_C,TIER_D`): Age Signals sources
  that may prove an adult. Self-declared (`TIER_A`) and parent-managed
  (`TIER_B`) adults stay Unknown unless the operator widens this.
- `STEAM_WEB_API_KEY(_FILE)`: if absent, `/v1/attest/steam` answers 503
  instead of the broker refusing to start.

Play Console and Google Cloud prerequisites (outside this repository):

1. Request Age Signals API access for the app in Play Console (beta; only
   apps distributed by Google Play).
2. Link a Google Cloud project to the app in Play Console (App integrity).
3. Enable the Play Integrity API in that Cloud project.
4. Create a service account in that project and download its JSON key for
   `PLAY_INTEGRITY_SERVICE_ACCOUNT_FILE` (the broker requests the
   `https://www.googleapis.com/auth/playintegrity` scope).
5. Configure the Android client with the Cloud project number, package ID,
   and matching age-hash domain.

## Diagnostics and deletion

Both endpoints accept JSON. `install_pub` is the 32-byte Ed25519 public key
encoded as standard padded base64.

| Endpoint | Request | Success |
|---|---|---|
| `POST /v1/diagnostics/forward` | `{token, install_pub, payload_b64, kind?, content_type?}` | `200 {"ok":true}` |
| `POST /v1/deletion` | `{token, install_pub, requested_at, signature}` | `200 {"deadline":<Unix seconds>}` |

Forwarding requires a live `diagnostics` grant from verified-adult attestation.
`kind` is `logs` (default; a JSON object with an `events` array), `otlp_logs`
(raw `ExportLogsServiceRequest` protobuf), or `crash` (multipart bytes with a
`multipart/form-data` `content_type`, one `metadata` part first, one `dump` and
optional `attach:*` parts). `payload_b64` accepts standard padded base64 or
unpadded base64url. The broker sets Detritus's source project and derives the
install ID from the caller-supplied `install_pub`, matching the existing wire
protocol. Upload grants don't prove ownership of that key; deletion verifies
ownership with an Ed25519 signature. Key-bound upload grants would require a
coordinated protocol change. Uploads for a retained deletion record return `410`.

Deletion needs a live `delete` grant and a standard padded base64 Ed25519
signature (64 bytes) over `<namespace>/diagnostics-delete/v1`,
the raw public key, and `requested_at` as little-endian `u64` Unix seconds.
The broker verifies the original timestamp before clamping it to within
90 days before receipt through receipt. There is no separate freshness check:
anyone with a live delete grant can replay the signed request after its 90-day
tombstone is pruned. `200` acknowledges durable queueing, not purge completion.
The executor retries until Detritus returns `200`. A retry for a retained
install returns the original deadline without restarting purge work or using
quota. Completed tombstones expire 90 days after broker receipt; unfinished
work does not expire. While the broker is running, it accepts up to 16 new
deletion handles per UTC day per Steam account or per Play caller prefix
(IPv4 `/32`, IPv6 `/64`). Requests over the limit return `429`; a full queue
returns `503` for new handles.

The broker stores installation-bound deletions in `install-deletions.json`
under `--data-dir`. When `install-deletions.json` is absent on startup, it
imports an existing UUID-keyed installation map from `deletions.json` into
`install-deletions.json` while leaving `deletions.json` and any legacy
subject-bound array untouched.

- `--diagnostics-namespace NAME`: match the client's namespace byte-for-byte.
  The source ID is a UUIDv8 derived from the first 16 bytes of
  SHA-256(`<namespace>/detritus-source/v1` followed by the raw public key).
  Keep the namespace and project stable for the lifetime of the deletion queue.
- `--detritus-project NAME`: project stamped on uploads and targeted by purges.
- `--detritus-purge-url URL`: defaults to `<detritus-url>/v1/admin/purge-source`.
  The Detritus bearer must be permitted to purge the configured project.
- `--repurge-on-start`: re-arm all retained deletions after restoring a
  Detritus backup. This runs on every startup while set; remove it after recovery.
- `--client-ip-header NAME`: use only behind a trusted proxy when direct access
  to the broker is blocked. The proxy must overwrite the header or append the
  actual client IP as the last entry on the last header line. Unset, the socket
  peer is used. The address keys nonce and deletion rate limits (30 per minute
  each, nonce additionally limited to 16 unspent; IPv6 per /64; `429` on limit).
  Forwarding allows one active request per address or IPv6 /64 and four total
  (`503` when busy).
