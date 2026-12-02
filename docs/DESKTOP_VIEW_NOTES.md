# Hive desktop live view: hive-api notes

Optional desktop viewing and fixed Stop controls in hive-api.

## What was built

| Piece | Where |
| --- | --- |
| `desktop_view` / `desktop_stop` device grants (default false, absent in old records) | `src/auth/store.rs`, `pairing.rs`, `routes/auth_routes.rs` |
| Strict read gate and always-authenticated Stop gate | `src/auth/gate.rs`, `routes/guard.rs` |
| Validated SSH settings and config | `src/desktop/settings.rs`, `src/config.rs` |
| `DesktopTransport` trait, `SshTransport` | `src/desktop/transport.rs` |
| Daemon reply parsing | `src/desktop/wire.rs` |
| Service: shared fetches, fenced cache, Stop/Resume | `src/desktop/service.rs` |
| Routes | `src/routes/desktop_routes.rs` |
| Tests | `tests/desktop.rs` (19), unit tests in `auth/tests.rs`, `config.rs`, `desktop/*` |

### Grants
- Owner sets them at approval (`desktopView`, `desktopStop` on `approve`) or later
  with a new `set-desktop` action on `POST /api/auth/devices` (owner only).
  `GET /api/auth/devices` always lists both.
- Only a literal `true` counts; `false` is not written, so stored records stay
  byte-identical to buzz-ui's (an existing round-trip test pins this).
- **Stop needs a triage-scope device *and* the grant.** Approving or setting
  `desktopStop` on a view-scope device is a 400, and the gate refuses it even if
  a record is hand-edited.

### Auth
- `GET /api/desktop`, `GET /api/desktop/frame`: owner cookie session, NIP-98
  owner, or a device with `desktop_view`. Never anonymous (`require_session` is
  irrelevant). Bearer, unknown/revoked devices, a Device header with any other
  `Authorization` header, and NIP-98 mixed with device/bearer are refused. The
  check happens before SSH or the cache.
- `POST /api/desktop/stop`: owner cookie + `x-buzz-triage`, NIP-98 owner, or a
  triage device with `desktop_stop` + `x-buzz-triage`. Anonymous is 401 even with
  `require_session=false` (it does not go through `WriteNeed::Action`).
- `POST /api/desktop/resume`: `authorize_write(.., WriteNeed::Owner)`, so devices
  get 403. Body `{epoch, gen}` required (400 otherwise).
- When the feature is off, auth still runs first; then `GET /api/desktop` →
  `{enabled:false}`, the rest → 503.

### Transport
- `/usr/bin/ssh -i <key> -o BatchMode=yes -o IdentitiesOnly=yes -o
  StrictHostKeyChecking=yes -o UserKnownHostsFile=<file> -T <user>@<host>`, with
  `env_clear`, stderr discarded, no shell, nothing from HTTP in argv. Host and
  user are restricted to `[A-Za-z0-9._-]` (no leading `-`/`.`), paths must be
  absolute without spaces/control characters.
- One process per call: write one length-prefixed JSON frame, read one (≤ 8 MiB), check the
  `id` echo. The deadline covers the whole exchange; the child is killed and
  reaped on every path.
- `TransportError::NotSent` (could not spawn) is the only variant that proves the
  daemon never saw the request. Timeout/Failed/Protocol after sending are
  "unknown outcome".
- Timeouts: status/stop 3 s, frame 4 s, **reset 5 s** (not in the spec). The
  service adds a 250 ms backstop in case a transport ignores its deadline.

### Service, cache and fencing
- Two transports are built in `main.rs`: *observe* (status, frames) and *control*
  (Stop, Resume, and the status read used to reconcile). Stop takes a slot from
  its own 8-slot semaphore (`try_acquire`, 429 when exhausted) and never touches
  the status/frame in-flight machinery or its locks. Locks are `std::sync::Mutex`
  and are never held across an await.
- Status and frame calls are *single-flight*: viewers join one spawned task, so
  twelve concurrent viewers cost one capture and a disconnecting viewer cannot
  cancel it for the others. Status is reused for 750 ms; a frame younger than 1 s
  is reused; at most one capture starts per second; the daemon's
  `retry_after_ms` is honoured. A cached frame older than 3 s is never served.
- Fences: a local sequence bumped by every Stop/Resume (cache emptied; any
  status/frame call that began earlier is discarded, as is anything that
  completes while a Stop/Resume is in flight); then daemon order — an answer with
  a retired epoch, a lower `gen` in the current epoch, or an older `captured_at`
  within the same generation, is dropped. Every read takes a ticket when it
  starts; an epoch is adopted by the first answer carrying it, and an answer from
  another epoch whose read started before that adoption is dropped, so a late
  reply from an old daemon (even one never seen) cannot displace the new one. A
  newer `gen` or an adopted epoch replaces the cache. Only the held frame ever
  carries an image (the rate-limit fallback keeps no-image results only), and
  every fence advance or observed state change clears it. A frame with no display
  clears the held image. Display identity changes replace the frame, and a late
  capture from the old display is older so it is dropped.
- While a Stop/Resume runs, `GET /api/desktop` is 503 `control_in_progress` and
  frames are 204 `control_in_progress`: no pre-Stop state is shown as current.
- Stop/Resume run in `tokio::spawn`, so a client hang-up does not cancel an
  in-flight request to the daemon.
- Stop outcomes: daemon `ok` → 200 `{ok, state, persisted, draining,
  uncontained, reconciled:false}`; timeout/link failure → one `status` read:
  `stopped` → 200 with `reconciled:true`, anything else or no answer → 504
  `{outcome:"unknown", observed_state}`. A Stop is never retried automatically
  (each press is one attempt). Resume: stale → 409 `stale_owner_request`;
  timeout → 504 unknown with the observed state, never success, never retried,
  never re-issued with a fresher token.
- Frame responses: `200 image/jpeg` with `Cache-Control: no-store`,
  `X-Desktop-Epoch/-Gen/-Display/-Captured-At/-State/-Frame-Age-Ms/-Width/-Height`;
  `204` (also no-store) with `X-Desktop-State` and `X-Desktop-Reason`
  (`no_display`, `draining`, `capture_cancelled`, `superseded`,
  `control_in_progress`, `rate_limited`). Daemon `rate_limited` → 429, `busy` →
  503, other refusals/transport failures → 502.
- `lease_id` from the daemon status is not forwarded; the whitelist is
  `persist_ok, uncontained, egress_ok, viewer_input, viewer_view, frame_capture`.

## Deviations and judgement calls

1. **On-demand only, no background poller.** "Fetch at most one frame per second
   and only while a client polled in the last 5 s" is implemented as: a capture
   starts only inside a viewer's request, at most one per second. That is
   stricter than a 5 s window (no viewer → no capture, no prefetch).
2. **Stop requires triage scope as well as `desktop_stop`** (above). Sol's text
   says view-only devices cannot Stop; I read that as scope, not only the grant.
3. **`GET /api/auth/device` is unchanged** (it still returns
   `{paired, scope, label}`; a golden test pins it). Apps learn whether they hold
   a grant from 403s on `/api/desktop`, or from the owner's device list. Adding
   `desktopView`/`desktopStop` there is a one-line change if the apps want it.
4. **Reset timeout 5 s** rather than 3 s.
5. **`frame_age_ms` = the daemon's `age_ms` + everything since hive-api sent
   the request.** `age_ms` (browser-broker 092d3e5+) is the capture's age at
   reply time on the daemon's monotonic clock, so a shared or re-served capture
   that predates the request keeps its age, and no wall clocks are compared.
   It is an upper bound (the round trip is counted whole). A frame reply without
   `age_ms` is a protocol error. `captured_at` is only used for ordering and is
   passed through in the header.
6. **`captured_at` format is assumed**: a number (seconds or milliseconds since
   the epoch) or an RFC 3339 string. Anything else on a frame reply is an
   error. Check against the real daemon.
7. A partial desktop config (some but not all of host, key, known-hosts) leaves
   the feature off and logs a warning, as the brief says. Invalid values for a
   full config are a startup error, since they would reach the ssh argv.
   A missing key/known-hosts file logs an error and leaves the feature off.
8. `-F`/`GlobalKnownHostsFile` are not in the argv (the brief fixed it), but
   `env_clear` is applied. Worth adding `-o GlobalKnownHostsFile=/dev/null -F
   /dev/null` if the service account has a system ssh config you do not control.
9. Config is not hot-reloaded; the service is built once at startup.

## Wire protocol notes

The desktop daemon uses the following wire formats:
`cu-exec` frames are a 4-byte big-endian length plus JSON (not newline JSON),
and the daemon epoch is an opaque id string, new on every daemon start (not a
number). The epoch has no order, so the fence retires an epoch when a new one
appears and drops any answer that carries a retired one; within an epoch,
`gen` and capture time still only move forward. Resume takes `{epoch: <string>,
gen: <number>}`.

## Watch key, not owner key (2026-10-16)

An installation that enables desktop viewing uses a **watch** key. The browser broker's
`cu-exec --watch` role allows exactly `status`, `view_frame` and `stop`.
Resume is off (`Tuning::resume_available = false`, no env switch): the route
answers `503 resume_unavailable` after auth and before parsing, with no call to
the daemon, and `GET /api/desktop` reports `resume_available:false`. The owner
resumes on the desktop host.

Treat access to a watch key as permission to see the desktop and stop a
session. Keep that key under the API service account's control.

## Deploy steps

1. Create a dedicated watch key for hive-api. Authorize its public key on the
   desktop host with the browser broker's restricted `cu-exec --watch` command.
   Keep the watch key separate from runner and owner keys.
2. Verify the broker accepts that role for status, frames and Stop.
3. Pin the VM host key: `ssh-keyscan -t ed25519 <vm> > known_hosts`, verify the
   fingerprint out of band, install it where hive-api can read it.
4. Set `HIVE_DESKTOP_SSH_HOST`, `HIVE_DESKTOP_SSH_KEY` (absolute path),
   `HIVE_DESKTOP_KNOWN_HOSTS` (absolute path) and, if not `hive-desktop`,
   `HIVE_DESKTOP_SSH_USER`. Restart. The log says `desktop view enabled`, or
   `desktop view disabled` with the reason.
5. Grants: nothing changes for existing pairings. For a TV, approve it with
   `desktopView`/`desktopStop` true, or `set-desktop` an existing device (owner
   NIP-98 or session). Verify `/usr/bin/ssh` exists on the host.
