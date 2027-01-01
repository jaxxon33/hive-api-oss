# hive-api

**Most people want [hive-server](https://github.com/jaxxon33/hive-server-oss)**:
it runs hive-api together with the relay, database and agents, with one setup
script. This README is for running hive-api on its own or working on it.

HTTP backend for the Hive apps: the [Linux](https://github.com/jaxxon33/hive-linux-oss)
client and the Hive app for [iPhone, iPad and Mac](https://github.com/jaxxon33/hive-apple-source). The clients read
Hive data and pair devices here. They sign and publish messages directly to the stock
[Block Buzz relay](https://github.com/block/buzz).
Use [hive-server](https://github.com/jaxxon33/hive-server-oss) for the supported
self-hosted stack or configure this API with [the example environment](.env.example)
and a read-only account on the compatible relay database.

hive-api reads relay tables using a read-only account. The clients post
signed kind 9/9007/9000/9001/7/5/41010 events straight to the relay's `POST /events`.

- One standalone crate (`cargo build --release` → `target/release/hive-api`),
  no workspace.
- Dependencies are pinned to the relay's versions where they overlap (axum 0.8,
  tokio 1, sqlx 0.9, nostr 0.44, serde 1, tower 0.5, sha2 0.11, reqwest 0.13).

Names you will meet below: **buzz-ui** is the older web console that hive-api
replaced (sections about it only matter when migrating from it); the
**beekeeper** is an optional agent that posts triage suggestions; `gx10` in
`/api/gx10/system` is a historical name for the host-activity probe.

## Endpoints

| Method and path | Notes |
| --- | --- |
| `GET /api/triage` | Full payload. `?summary=1` → `{revision, generatedAt, needsYou}`; `?view=compact` drops settled threads and shortens text. Gzip when the client accepts it. |
| `POST /api/triage` | `settle`, `unsettle`, `snooze`, `wake`, `priority`, `follow_up`, `clear_follow_up`, `seed`, `seed_resurface`, `seed_done`, `dismiss`, `accept` (exactly what buzz-ui's `parseTriageAction` accepts). Same gate as `authorizeOwnerWrite`. `accept` returns `refused: [rootId]` for suggestions that are stale. |
| `GET /api/triage/thread?root=` | Thread events (newest 200, oldest first) in a channel the owner can read, `ownerPubkey`, `total`, `truncated`. A root in a private channel or DM the owner is not in returns no events. Replies include `replyTo` when the relay resolved their parent. `focus=<event>` includes that event when it is older than the newest page and sets `anchored`. |
| `GET /api/titles?root=` | Stored titles from `titles.json`. Repeat `root` (at most 100; more is 400). NIP-98 from any signer, not a shared token. `{"titles":{"<root>":{"title","channelId","status","settledAt"}}}`; `status` is the thread's triage status, with no seven-day cutoff for settled threads. A root the caller cannot read is omitted, the same as a missing root. See [Thread titles](docs/THREAD_TITLES.md). |
| `GET /api/search?q=` | Kind-9 full-text search in channels the owner can read. Optional `root=` limits one thread. Each item has `eventId`, `rootId`, `channelId`, `channelName`, `label`, `createdAt`, `snippet`. Fewer than two characters returns no items. |
| `POST /api/triage/proposals` | The beekeeper's suggestions. Bearer token only. |
| `GET`, `POST /api/auth/device` | TV pairing: `start`, `poll`, and token status. |
| `GET`, `POST /api/auth/devices` | Owner lists devices (`?pair=<code>` describes a pending pairing), approves and revokes. |
| `GET`, `POST`, `PUT`, `DELETE /api/auth/session` | Status, owner NIP-98 sign-in (sets the HttpOnly cookie), "require sign-in" switch, sign-out. |
| `GET /api/usage` | Optional quota feed (`?fresh=1` skips the 5-minute cache). |
| `GET /api/history`, `/api/history/summary`, `/api/history/recommend` | Saved quota readings, the usual burn, and agents ranked by quota to spare. See [Picking an agent by quota](docs/AGENT-PICKING.md). |
| `GET /api/gx10/system` | Host CPU/GPU probe. |
| `GET /api/version` | `{version, commit}`. |
| `GET /api/chat/config` | `{ownerPubkey, nip98EventsUrl, relayUrl, mediaHost, ownerAliases, coreAgents}` from configuration. `coreAgents` (`HIVE_CORE_AGENTS`, comma-separated pubkeys) is the "Core team" New Project offers as one pick. |
| `GET /api/working-agents` | `{generatedAt, entries:[{channelId,rootId,pubkey,expiresAt}]}`. Active bot 💬 reactions in readable channels, grouped by thread/agent; expires one hour after reaction creation. `no-store`. |
| `GET /api/agents` | `{agents}` (`AgentStatus`). `unit` is the unit that really runs the agent: `buzz-isolated-<name>` when that sealed unit is loaded and enabled or running, else `buzz-acp@<name>`. `restartable`: not archived, and that unit is loaded and enabled. |
| `POST /api/agents/{name}/restart` | Body exactly `{}` → `{restarted:true, name, unit}`. Always the owner (session + CSRF header, or NIP-98), even with "require sign-in" off; devices and bearer tokens are refused. Then: name must match the env-file rule (`400`), be in the roster (`404`), not archived and restartable (`409`). One restart at a time (`409`), and the same agent at most once a minute (`429`). Runs `systemctl --user restart <unit>` (fixed argv, 120 s limit) and nothing else. |
| `GET /api/channels/{id}/members` | `{members}` (`ChannelMember`: `pubkey, role, label, joinedAt`) for a channel the owner can read. A missing, deleted, or unreadable channel returns an empty list. GET only. |
| `GET /api/channels/{id}/canvas` | `{content, updatedAt}` from the latest undeleted kind-40100 event (both null when none). Any paired device, owner session or NIP-98. `404` when the channel is missing, deleted, or the owner cannot read it. `no-store`. |
| `GET /api/reactions?root=` | `{items:[{eventId,pubkey,emoji,reactionEventId}], truncated}`: active reactions on that thread's kind-9 messages, in channels the owner can read, oldest first, at most 1000. `reactionEventId` (nullable) is the kind-7 event a kind-5 deletion must name to un-react. Same auth as the canvas. |
| `GET /api/people` | `{members:[{pubkey,role,label,isAgent}]}`: relay members (NIP-43 list) except the owner and archived local agents. `isAgent` marks local agents, so new memberships keep the `bot` role. Owner session or NIP-98 only; paired devices get `403` (their grant covers triage, not the member directory). |
| `GET /api/dms?participants=<hex>,…` | `{channelId, hidden}`: the DM a kind-41010 for the owner plus those 1–8 pubkeys would open, found the way the relay finds it (`participant_hash` = SHA-256 of the sorted raw keys; undeleted, type `dm`). `channelId` is null when none; `hidden` is true when the owner hid it, and only publishing the 41010 un-hides it, so always publish before opening. `400` for none, more than 8, duplicates, bad hex, or the owner. A replayed open answers `duplicate:` without the id, so look the id up here. Same auth as `/api/people`. |
| `GET /api/desktop` | Agent desktop state: `{enabled, state, holder, epoch, gen, frame_age_ms, status_age_ms, display, persist_ok, uncontained, …}`; `{enabled:false}` when the feature is not configured. Owner session / NIP-98, or a device with the `desktop_view` grant. |
| `GET /tv`, `/api/displays*` | Show a picture, Drive video or web page on a TV: adding displays by code, sending, state, stop and off. See [Displays](docs/DISPLAYS.md). |
| `control_origin` on desktop state | Optional `HIVE_DESKTOP_CONTROL_ORIGIN`: HTTPS origin of the trusted worker's private owner-control page. Metadata only; clients sign a launch request directly to the worker. hive-api never proxies private keystrokes/cookies or gains owner daemon authority. |
| `GET /api/desktop/frame` | `image/jpeg`, or `204` when there is no frame. `Cache-Control: no-store`; identity in `X-Desktop-Epoch`, `-Gen`, `-Display`, `-Captured-At`, `-State`, `-Frame-Age-Ms`. Same read auth. See [Desktop live view](#desktop-live-view). |
| `POST /api/desktop/stop` | Stop the desktop. Always authenticated: owner session (+ CSRF header) / NIP-98, or a triage device with the `desktop_stop` grant. |
| `POST /api/desktop/resume` | **Off in production** (`503 resume_unavailable`, nothing is sent; `GET /api/desktop` says `resume_available:false`): the key on buzz is the daemon's `watch` role, which cannot reset. When on: `{epoch, gen}` as the owner last saw them (`epoch` is an opaque string, `gen` a number). Owner only; `409` when stale. |
| `GET /hive/` | The web app, when `HIVE_WEB_DIR` is set. The files are public; its data needs the owner session. |
| `POST /api/relay/events`, `POST /api/relay/query`, `PUT /api/relay/upload` | For the web app only: passes a request the owner already signed (`x-relay-authorization`) to the configured relay, unchanged. Owner session + CSRF header. hive-api holds no key and signs nothing. |

Out of scope, and answered `405`: creating, editing or archiving agents,
publishing anything (channel-member changes, reactions, DM opens), and the rest
of buzz-ui. Restart is the one agent action.

### Differences from buzz-ui

- **Empty projects in `/api/triage`.** `channels` also lists every accessible,
  unarchived project with no threads: `status: "settled"`, zero counts, `lastAt`
  = the channel's creation time. See [Relay coupling](#relay-coupling) for what
  "project" and "accessible" mean. Projects with threads are derived as before.
- **Native owner auth** (below) is new.
- `/api/version` reports the crate version and a build-stamped commit.
- Error text for malformed JSON bodies is `request body must be JSON` (buzz-ui
  surfaced the JS parser's message). Status codes are unchanged.
- **Thread titles.** `/api/triage` threads carry `title` (3-6 words) once the
  local model has written one; until then the field is absent and clients show
  `rootSnippet`. A title is written once and kept as the thread grows.
  Titles are saved in `titles.json` beside `triage.json`.
  `HIVE_TITLES=off` disables them; `HIVE_TITLE_MODEL` picks the model.
  `GET /api/titles` serves that file to a NIP-98 caller who can read the
  channel. Stock Buzz Desktop does not call it, so it still shows the snippet.
- `/api/gx10/system` fetches the activity service with an HTTP client instead of
  `curl`, so its `error` text for connection failures differs.
- Pubkeys of agents without `BUZZ_ACP_PUBKEY` are derived in-process from
  `BUZZ_PRIVATE_KEY` instead of by running `nak`.
- `ChannelMember.joinedAt` is the Postgres text form (`2026-09-04 00:00:00+00`)
  as with buzz-ui's `psql`; sessions are pinned to UTC so it stays that way.

## Configuration

Environment only. `HIVE_*` names win; buzz-ui's names are accepted as fallbacks
so an existing env file keeps working. `.env.example` has placeholders.

| Variable | Fallback | Default | Meaning |
| --- | --- | --- | --- |
| `DATABASE_URL` | | required | Relay Postgres, used read-only. |
| `HIVE_COMMUNITY_ID` | `BUZZ_COMMUNITY_ID` | required | Relay community UUID. |
| `HIVE_OWNER_PUBKEY` | `BUZZ_OWNER_PUBKEY` | required | Owner pubkey, 64 hex. |
| `HIVE_OWNER_LABEL` | | `Owner` | Owner's label in threads. |
| `HIVE_PUBLIC_ORIGINS` | `BUZZ_UI_PUBLIC_ORIGINS` | empty | Comma-separated public origins. Sign-in and NIP-98 events must be signed for `<origin><path>`. Empty means nobody can sign in. |
| `HIVE_RELAY_URL` | `BUZZ_RELAY_URL` | empty | `relayUrl` in `/api/chat/config`. |
| `HIVE_RELAY_HOST` | `BUZZ_RELAY_HOST` | empty | `mediaHost` in `/api/chat/config`. |
| `HIVE_NIP98_EVENTS_URL` | `BUZZ_NIP98_EVENTS_URL` | `https://<relay host>/events` | `nip98EventsUrl`. |
| `HIVE_BIND_HOST` | `BUZZ_BIND_HOST` | `127.0.0.1` | Listen address. |
| `HIVE_PORT` | `PORT` | `3100` | Listen port. |
| `HIVE_STATE_DIR` | | | State base directory (wins over `BUZZ_UI_STATE_DIR`). |
| `BUZZ_UI_STATE_DIR` | | `$HOME/.local/state/buzz-ui` | buzz-ui's variable and default. |
| `HIVE_AGENTS_DIR` | `BUZZ_AGENTS_DIR` | `$HOME/.config/buzz-agents` | Agent env files. |
| `HIVE_UI_BASE_URL` | `UI_BASE_URL` | empty | Host-activity service for `/api/gx10/system`. |
| `HIVE_OPENAI_COMPAT_BASE_URL` | `OPENAI_COMPAT_BASE_URL` | empty | Base URL shown for local agents without their own. |
| `HIVE_DISPLAY_URL` | | first public origin + `/tv` | The address to open on a new display, when TVs reach Hive somewhere else. See [Displays](docs/DISPLAYS.md). |
| `HIVE_DISPLAY_BRIDGE_URL` | | empty | Origin of the optional service that turns TVs on and off. |
| `HIVE_DESKTOP_SSH_HOST` | | empty | Desktop live view: the VM running the browser-broker desktop daemon. The feature is **off unless host, key and known-hosts are all set** (a partial set logs a warning). |
| `HIVE_DESKTOP_SSH_USER` | | `hive-desktop` | Remote account whose forced command for this key is `cu-exec --watch`. |
| `HIVE_DESKTOP_SSH_KEY` | | empty | Absolute path of the dedicated **watch** private key (see the deploy note below). Never an owner key. |
| `HIVE_DESKTOP_KNOWN_HOSTS` | | empty | Absolute path of a `known_hosts` file pinning the VM's host key (`StrictHostKeyChecking=yes`). |
| `HIVE_REQUIRE_AUTH` | | off | `1`: every route needs the owner or a paired device, reads included. `report`: nobody is refused, but each program `1` would refuse is logged once. Any other word stops the server. Leaving it off means anyone who can reach the port can read every thread. |
| `HIVE_WEB_DIR` | | empty | Folder with the built web app (hive-linux-oss, `npm run build:web`), served at `/hive/`. |
| `HIVE_OWNER_ALIASES` | | empty | Comma-separated extra pubkeys (64 hex) that also count as the owner. |
| `HIVE_CORE_AGENTS` | | empty | Comma-separated agent pubkeys offered as the "Core team" in New Project. |
| `HIVE_JOBS_FILE` | | empty | Scheduled agent jobs. See [docs/JOBS.md](docs/JOBS.md). |
| `HIVE_MEDIA_S3_ENDPOINT`, `_BUCKET`, `_REGION`, `_ACCESS_KEY`, `_SECRET_KEY` | | empty | The relay's media bucket, for [thread media](#thread-media-new-in-hive-api). |
| `HIVE_DRIVE_SERVICE_ACCOUNT_FILE` | | empty | Google service-account JSON, for [Drive videos](#google-drive-video-new-in-hive-api). |
| `HIVE_APNS_KEY_FILE`, `HIVE_APNS_KEY_ID`, `HIVE_APNS_TEAM_ID` | | empty | Apple push notifications: the `.p8` key file, its key ID and your team ID. Off unless all three are set. |
| `HIVE_APNS_TOPIC` | | `au.net.x.hive2pad` | Bundle ID the Apple pushes are for. Change it if you build the app under your own ID. |
| `HIVE_FCM_SERVICE_ACCOUNT_FILE` | | empty | Firebase service-account JSON, for Android push notifications. |
| `HIVE_AGENTD_URL`, `HIVE_AGENTD_TOKEN_FILE` | | empty | hive-server's agent service and its token file. hive-server sets these; hosted agents are off unless both are set. |
| `HOME` | | | Used for the defaults above and for provider credential files. |
| `RUST_LOG` | | `info` | Log filter. |
| `HIVE_API_COMMIT` | | build time only | Stamp the commit into the binary: `HIVE_API_COMMIT=$(git rev-parse HEAD) cargo build --release`. Else `/api/version` reads a `.deployed_commit` file next to the binary. |

### Deploy note: the desktop watch key

hive-api's key is the daemon's **watch** role: `status`, `view_frame` and
`stop` only. It can never reset, so Resume is off here (`503
resume_unavailable`, `resume_available:false`) and the owner resumes on the
desktop host. **Never provision a `cu-exec --owner` key on buzz**: the agents'
UID there is root-equivalent (docker group), so no file, account or credential
store on buzz keeps a key from them, and an owner key would let an agent
resume after the owner selects Stop. Use a **dedicated** key (never the agents' `runner`
key). On the VM, `authorized_keys` pins it to
`command="…/cu-exec --watch",restrict,no-pty`. Limit: any agent on buzz can
read this key, so any of them can see the whole desktop and press Stop. Pin the VM's host key in the
`HIVE_DESKTOP_KNOWN_HOSTS` file; hive-api runs `/usr/bin/ssh` with a fixed
argv and never builds a shell command.

## Desktop live view

`/api/desktop/*` fronts the browser-broker desktop daemon. hive-api runs
`/usr/bin/ssh` (fixed argv, the dedicated watch key, a pinned host key, forced
command `cu-exec --watch`), writes one length-prefixed JSON frame (4-byte big-endian length) and reads one back. Nothing from
an HTTP request reaches the argv. Status and frame calls go through one
transport and Stop (and Resume, which is off with the watch key)/reconciliation through another, so a hung capture can
never queue a Stop.

- **On demand.** A capture happens only inside a viewer's request: at most one
  per second, one shared by all viewers, no viewer → no capture.
- **Fenced cache.** Frames carry `(epoch, gen)`, display identity and capture
  time. Stop/Resume empties the cache and discards any status/frame call that
  began before it; answers from a retired epoch, an older `gen`, an older capture,
  or another epoch from a read older than the current epoch's adoption are dropped.
  Frame age is the daemon's monotonic `age_ms` plus the round trip.
  A frame older than 3 s is never served (`204`/`502` instead).
- **Stop.** One call, 3 s. A timeout is an *unknown outcome*: hive-api reads
  `status` and answers `200 {reconciled:true}` only if it shows `stopped`,
  otherwise `504 {outcome:"unknown", observed_state}`. The `200` body carries
  `persisted`, `draining`, `uncontained`: an acknowledgement is not proof that
  every producer is reaped.
- **Resume.** Off with the watch key (the only key allowed on buzz): `503
  resume_unavailable` after auth, nothing sent, and `GET /api/desktop` says
  `resume_available:false`. When an owner path exists: owner only, with the `epoch`/`gen` the owner saw. Stale → `409`
  (`stale_owner_request`); never retried with a fresher token. Timeout → `504`
  unknown, never success.
- Transport failure is `502`, never a made-up state.

## Optional quota feed

Set `HIVE_USAGE_SOURCE_URL` to the URL of a JSON feed you operate. If the feed
requires a bearer token, set `HIVE_USAGE_SOURCE_TOKEN` on the server.
`/api/chat/config` exposes the `usageConfigured` flag so clients can skip quota
polling when there is no feed. The URL and token stay on the server.

To show each agent's quota on its tile, set `HIVE_AGENT_POOLS_FILE` to a JSON
file that maps agents to pools. `GET /api/agent-tiles` then returns, per agent,
the percent left, whether the pool is blocked (a short window at 95% or more,
or a long window at 100%), and when it resets. A pool without a `provider` is a
free local model. The same response counts the owner's messages from the last
30 days per tagged pubkey, so every app can list the most-used agents first.

```json
{
  "pools": {
    "example": { "title": "Example", "provider": "example", "label_prefix": "Monthly" },
    "local": { "title": "Local model" }
  },
  "agents": [{ "pubkey": "<64 hex>", "pool": "example" }]
}
```

```json
{
  "providers": [
    {
      "id": "example",
      "label": "Example provider",
      "status": "ok",
      "scope": "My account",
      "metrics": [
        { "label": "Monthly requests", "unit": "percent", "value": 42 }
      ]
    }
  ]
}
```

Use a stable ID for each provider. Supported statuses are `ok`, `error` and
`not-configured`. Metric units are `percent` (0 to 100), `count`, `credits`
and `usd`. Metrics may include `startsAt` and `resetsAt` as ISO 8601 timestamps
and `windowSeconds` as a number. A provider may include a short `note`.

Hive serves the readings to its paired clients, with a five-minute cache.
A failed refresh can show the last successful reading with an explanatory note.
An unconfigured server returns an empty provider list to older clients.

With a feed set, hive-api also saves the readings every ten minutes to
`usage-history.jsonl` in the state directory and keeps 90 days (about 30 MB with
eight providers). `/api/history*` serves them; see
[Picking an agent by quota](docs/AGENT-PICKING.md).

## State

`<state base>/<community id>/<owner pubkey>/` holds, in the same formats and with
the same names as buzz-ui:

- `triage.json`: settle / snooze / priority / follow-up / seed / suggestion marks
  (and a revision counter). Legacy `pinned` marks migrate to follow-ups on read.
- `triage-auth.json`: sessions (sha256 of the token), paired devices, pairings in
  progress, `requireSession`, `usedLogins`. hive-api adds `usedNip98` (see below);
  buzz-ui ignores it.
- `proposal-token.sha256`: sha256 of the beekeeper's bearer token (written by the
  deploy tooling, only read here).
- `usage-history.jsonl`: quota readings, one JSON line per ten minutes (hive-api
  only). Lines are appended, and the file is rewritten to drop old ones.

Writes are atomic (temp file + rename, mode 0600 in a 0700 directory) and
serialized per file in-process. Run only one process against a state directory.
buzz-ui has no separate "read cursors" file, so there is none here.

## Auth

- **Owner session**: `POST /api/auth/session` with `{event}`, a kind-27235 event
  signed by the owner for exactly `<origin>/api/auth/session` (method `POST`,
  ±60 s, single use). Sets `buzz_triage=<token>; HttpOnly; Secure; SameSite=Strict`.
  Cookie writes need `x-buzz-triage: 1` and a same-origin `Origin`.
- **Paired devices**: `Authorization: Device <token>` (view or triage scope; a
  triage device may only `settle`, `snooze`, `wake`). Writes still need
  `x-buzz-triage: 1`.
- **Beekeeper**: `Authorization: Bearer <token>`, accepted only by
  `POST /api/triage/proposals`; refused everywhere else.
- Owner-only operations: `accept`, `PUT /api/auth/session`, device approve/revoke
  and listing. Everything else needs the owner only once "require sign-in" is on.

### Desktop grants

Paired devices have two extra owner-controlled flags, both **off** unless set:
`desktopView` (see the whole screen) and `desktopStop` (press Stop; triage-scope
devices only). Set them at approval (`{action:"approve", …, desktopView, desktopStop}`)
or later with `{action:"set-desktop", id, desktopView, desktopStop}` on
`POST /api/auth/devices` (owner only). Existing devices load with both off, so
no pairing is widened silently. `GET /api/auth/devices` lists both flags.

A third flag, `displays` (use TVs; triage-scope only), works the same way with
`{action:"set-displays", id, displays}`. `GET /api/auth/device` tells a device its
own `id` and whether it has it.

### Native owner auth

Native apps can authenticate each owner operation with a signed event instead of
a cookie:

```
Authorization: Nostr <base64(JSON of a signed kind-27235 event)>
```

accepted as the owner on `GET /api/auth/devices` (list, `?pair=<code>`),
`POST /api/auth/devices` (`approve`, `revoke`, same bodies and responses),
`PUT /api/auth/session`, and every `POST /api/triage` action (including `accept`).
The cookie path keeps working. Rules, all checked server-side:

1. The event is valid (id and signature), `kind` 27235, `pubkey` is the owner.
2. `created_at` is within ±60 seconds of the server clock.
3. Exactly one `u` tag, equal to the full request URL: a configured
   `HIVE_PUBLIC_ORIGINS` entry plus the path **and query**, exact match.
4. Exactly one `method` tag equal to the HTTP method.
5. For requests with a body there must be exactly one `payload` tag equal to the
   hex sha256 of the raw body bytes.
6. Each event id is single use. Ids are kept in `triage-auth.json` under
   `usedNip98`, like `usedLogins`, and expire after 2× the window (120 s).

The proxy in front must pass the request path and query through unchanged: the
`u` tag is matched against what hive-api receives.

A valid header counts as the owner for that one request, so `x-buzz-triage` is
not required: unlike a cookie, a browser never attaches it on its own. A device
or bearer credential in the same request (a second `Authorization` header) is
refused with 403 and consumes nothing, so owner actions cannot be smuggled in
through a device token. A bad NIP-98 header is a 401 even when a valid cookie is
also present.

To build the header: sign a kind-27235 event with tags `["u", "<origin><path and query>"]`,
`["method", "<METHOD>"]` and, when there is a body, `["payload", "<sha256 hex of the body bytes>"]`
(content may be empty), JSON-encode the signed event, base64 it (standard alphabet), and
send `Authorization: Nostr <base64>`. Sign each request fresh; an event works once.

## Relay coupling

hive-api reads the relay's Postgres through sqlx (read-only sessions, UTC,
`statement_timeout` 30 s) using `DATABASE_URL`. Everything it reads is below;
`tests/schema.rs` runs every statement against a database migrated with the
relay's own `migrations/`.

| Table | Columns | Used for |
| --- | --- | --- |
| `events` | `community_id, id, channel_id, created_at, pubkey, kind, tags, content, deleted_at` | Kind 9 thread facts, thread reads, versions; kind 0 profile labels. |
| `thread_metadata` | `community_id, event_id, event_created_at, channel_id, root_event_id` | Maps replies to their thread root; the root stub has `root_event_id` NULL and appears after the first reply. Unanswered roots use `events.id` and `events.channel_id`. |
| `channels` | `community_id, id, name, channel_type, visibility, created_at, archived_at, deleted_at` | Channel names/types; the empty-project list. |
| `channel_members` | `community_id, channel_id, pubkey, role, joined_at, removed_at` | `/api/channels/{id}/members`, DM peers, project accessibility. |

Also relied on: the enums `channel_type` (`stream`, `forum`, `dm`, `workflow`),
`channel_visibility` (`open`), `member_role` (`owner`, `admin`, `bot`, `member`);
`reactions` supplies ephemeral working indicators (active rows only, joined to exact event/thread and current bot membership). The `tags` GIN index (migration 0004) and the `thread_metadata` indexes; jsonb
`@>`, `DISTINCT ON`, `FILTER` and `~*` (tested on PostgreSQL 16).

**Planner setting.** The triage query runs with `SET LOCAL enable_nestloop = off`
inside a read-only transaction. Without it the planner estimates one row for the
`events` join and picks nested loops over every CTE: minutes on production
instead of ~0.2 s. It also sets `SET LOCAL work_mem = '32MB'`: under the 4 MB
default its sorts spilled ~26 MB of temp files per run. Tracked in `src/db/sql.rs`.

**Empty projects** (`/api/triage` `channels`): `channel_type` is `stream` or
`forum` (DMs and workflow channels are not projects), not archived, not deleted,
and either `visibility = 'open'` or the owner is an active member. Channels that
have kind-9 threads are not added again.

**Why SQL, not the relay's HTTP surface.** The relay's authenticated reads need a
signed request from a relay member, and hive-api deliberately holds no key
material; its unauthenticated surface (NIP-11) has nothing relevant. The
thread-per-root aggregates and member roles with join times are also not exposed
there. Profile and member labels come from SQL either way. The reference tree
only contains the relay's migrations and `Cargo.toml`, so this was judged from
design, not from the relay's route table; see the PR's open questions.

## Local agents

Only for agents run as `buzz-acp` systemd user units on the hive-api host.
hive-server's hosted agents (`/api/hosted/*`) do not use this. Scheduled jobs,
including the launchd pause bridge (`deploy/launchd-job.py`), are described in
[docs/JOBS.md](docs/JOBS.md).

`/api/agents` reads `buzz-acp-<name>.env` files (never writes them) and asks
`systemctl --user show buzz-acp@<name> -p ActiveState -p SubState -p MainPID`,
the only command it can run (`src/exec.rs`: fixed binary, fixed argv, no shell).
API keys and private keys are never returned.

## Running

You need Rust 1.88 or newer (CI uses 1.98.0) and a Postgres database that already
has the relay's tables. hive-api never creates them.

```sh
cargo build --release
cp .env.example hive-api.env      # edit; keep it private
set -a; . ./hive-api.env; set +a
./target/release/hive-api
```

An example systemd user unit with placeholder paths is in
`deploy/hive-api.service`. It listens on `127.0.0.1:3100` by default; put a
TLS-terminating proxy in front and list its public origin in
`HIVE_PUBLIC_ORIGINS`.

### Taking over buzz-ui's state

1. Build and install hive-api; create its env file with buzz-ui's values
   (`BUZZ_UI_STATE_DIR`, `BUZZ_COMMUNITY_ID`, `BUZZ_OWNER_PUBKEY`, relay and
   origin settings; the fallback names above work as is) plus `DATABASE_URL` and
   `HIVE_OWNER_LABEL`.
2. Start hive-api on a spare port and compare it with the running buzz-ui:
   `scripts/compare-with-buzz-ui.sh <buzz-ui url> <hive-api url>`.
3. Stop buzz-ui (only one process may write the state directory), start hive-api
   with the same state directory, and move the proxy's `/api/*` to it. Paired
   devices keep working (their tokens are in `triage-auth.json`); owner cookies
   keep working if the public origin is unchanged.
4. Rollback: stop hive-api, start buzz-ui. The files stay compatible; buzz-ui
   ignores and drops the extra `usedNip98` key.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --manifest-path hive-titles/Cargo.toml   # the helper agents use to read titles
cargo build --release
```

These need no database. `cargo test` runs the unit, router and golden tests. `tests/schema.rs` is gated
on `DATABASE_URL` and passes trivially without it. To run it against a relay
release (the script also needs the Postgres client tools `psql`, `createdb` and
`dropdb`, and a role that can create databases; the migrations are in
[block/buzz](https://github.com/block/buzz) under `migrations/`):

```sh
PGHOST=127.0.0.1 PGUSER=postgres PGPASSWORD=... \
  scripts/test-schema.sh /path/to/relay/migrations
```

or point `DATABASE_URL` at a database that already carries the relay schema (it
seeds rows under a random community id and removes them again).

### API types for the apps

[`docs/openapi.json`](docs/openapi.json) describes the replies of
`GET /api/triage`, `/api/triage/thread`, `/api/agent-tiles` and `/api/titles`.
It is generated from the Rust types, for apps to generate their own types from.
`cargo test` fails when a type changes and the file does not. To update it:

```sh
cargo run --example print-openapi > docs/openapi.json
```

Adding a field is safe for the apps. Before removing, renaming or retyping a
field, or adding a value to an `enum` list, check that released apps can still
read the reply. Jobs, push, sign-in, `?summary=1` and `POST /api/triage` are not
in the file: their replies are built by hand.

## Thread media (new in hive-api)

`GET /api/triage/media?root=<thread root>&url=<relay media URL>[&thumb=1]`
returns a screenshot's bytes to devices that cannot sign Blossom requests
(Apple TV).

- **Auth:** a paired device token (view or triage), the owner session, or a
  per-request NIP-98 owner signature. Bearer tokens are refused. The device
  token is never forwarded anywhere.
- **Scope:** `url` must be `https://<relay host>/media/<sha256>.<ext>`, and
  that sha256 must appear in a live kind-9 event of thread `root` (content or
  tags). Otherwise the answer is 400 or 404.
- **Source:** the object is read straight from the relay's S3 bucket
  (`<sha256>.<ext>`, or `<sha256>.thumb.jpg` with `thumb=1`) with a
  short-lived presigned GET. No relay change and no signing key.
- **Response:** only `image/*` (an empty or octet-stream type falls back to
  the extension), `Cache-Control: private, max-age=86400`, at most 32 MB.
  Storage errors are 502. When the bucket isn't configured, the answer is 503.

`GET /api/triage/thread` events also carry `images` (image URLs from `imeta`
tags), omitted when empty so image-free threads still match buzz-ui.

Relay coupling: this adds a read of `events.content`/`events.tags` for the
hash check, and the media bucket layout (`<sha256>.<ext>`, `<sha256>.thumb.jpg`).

### Live change notifications

`GET /api/changes?cursor=<opaque 64-hex cursor>` holds for up to 25 seconds.
Omit the cursor for an immediate baseline. The no-store response contains
`cursor`, `dataCursor`, and `working` (the same snapshot as `/api/working-agents`).
A changed `dataCursor` tells clients to reload triage; an activity-only change
updates rings and agent buttons without reloading message history. A heartbeat
renews snapshot freshness. Clients reconnect and retain the 60-second full-read
fallback; failures clear activity rather than claiming an agent is still working.

One shared cache samples at most every two seconds while clients are connected.
Its read-only queries collect project/message versions and active bot reactions;
it does not run triage classification per heartbeat or change the relay schema.
Private channels require the owner's current membership. No sampler runs while
there are no connected notification requests. Quiet clients renew their held
request approximately every 25 seconds; provider telemetry keeps its own cadence.

## Google Drive video (new in hive-api)

Videos linked in a thread from Google Drive play inside the apps while staying
private in Drive. Off unless `HIVE_DRIVE_SERVICE_ACCOUNT_FILE` names a Google
service-account JSON whose project has the Drive API enabled. Share each video
folder with that account's address as **Viewer**.

- `GET /api/triage/drive?root=<thread root>&url=<Drive link>` returns
  `{name, mimeType, size, stream}`. Same auth as thread media, and the file
  must be linked from a live event of that thread.
- `GET /api/triage/drive/poster` (same query) returns a preview picture.
- `GET /api/triage/drive/stream/<ticket>` is the `stream` path above. It needs
  no other credential, plays that one file for two to four hours and supports ranges.
  Tickets live in memory, so a restart ends them. Video bytes are passed
  through and never stored.
