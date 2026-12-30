# Thread titles

A title writer names a thread once and hive-api stores the string in `titles.json`,
next to `triage.json`. That file is not a relay event. Stock Buzz Desktop
reads the relay, so it still shows the root snippet and will not show these
titles. A caller that can sign a request reads them from hive-api.

Nothing is published to the relay, and the lookup does not call the model.

## `GET /api/titles`

```
GET /api/titles?root=<64-hex>&root=<64-hex>
Authorization: Nostr <base64 of a signed kind-27235 event>
```

Repeat `root` once per thread. More than 100 `root` parameters is
`400` `at most 100 thread roots` (duplicates count toward the cap). A value
that is not 64 hex characters is `400` `root must be 64 hex characters`.
No `root` parameter is `200` with an empty map.

```json
{"titles": {"<root>": {"title": "Van solar wiring", "channelId": "<uuid>", "status": "settled", "settledAt": "2026-10-02T00:11:00.000Z"}}}
```

`title` is the string in `titles.json`. `channelId` is the thread's channel.

`status` is `settled`, `needs_you`, `in_flight` or `snoozed`, derived the same
way as in `GET /api/triage`. A settled thread the owner later posts in, or is
mentioned in, is no longer `settled`. Unlike `/api/triage`, a thread settled
more than seven days ago is still reported. `status` is `null` when triage does
not track the thread: its channel is archived, or the owner cannot read it.

`settledAt` is when the owner last settled the thread, or `null`. It stays set
after the thread is reopened, so use `status` to tell whether it is settled now.

The response is `no-store`. A root is present only when both are true:

1. `titles.json` has a non-empty title for that root.
2. The signer can read the channel (below).

Otherwise the root is left out of `titles`. That is the same status (`200`)
and the same shape as a root that has no thread, no stored title, or a
deleted channel. The endpoint is not a way to test whether a thread exists.

Authentication is NIP-98 through `src/auth/nip98.rs` (`verify_caller_request`
plus the usual replay cache). Any key may sign. There is no shared token, and
a device or bearer credential is refused. The event is kind 27235, `created_at`
within ±60 seconds, one `u` tag equal to a configured `HIVE_PUBLIC_ORIGINS`
entry plus the path and query exactly as hive-api receives them, and one
`method` tag `GET`. Each event id works once.

`/api/titles` is not covered by `HIVE_REQUIRE_AUTH`'s owner check. That gate
only accepts the owner's signature, which would reject an agent's own key
before the channel check. The route always requires NIP-98 itself.

## Who can read a channel

The relay query is the same membership tables the rest of hive-api already
reads (`channel_members`, `relay_members`, `channels`). A removed member
(`removed_at` set) does not count. A deleted channel is not a row. The root
is matched only as `events.id`. A reply in another channel, including a newer
open-channel reply that names a private or DM root in `thread_metadata`, does
not change which channel the title is judged against.

| Channel | Returned when |
| --- | --- |
| DM | The signer is an active participant (`channel_members`). |
| Open (`visibility = open`) | The signer is a relay member (`relay_members`). |
| Anything else (private stream, forum, …) | The signer is an active channel member. |

An open-channel member who is not a relay member does not receive the title.
A relay member who is not in a private channel does not receive that title.

## Agent helper

Agent containers often have no cargo and no curl. The tool is a static binary,
`hive-titles`, built from `hive-titles/` (not committed). CI uploads
`hive-titles-x86_64-unknown-linux-musl`. Put it somewhere every agent
container can read, for example a shared read-only mount.

```sh
hive-titles <root-id> [root-id...]
```

It prints the JSON body. `BUZZ_PRIVATE_KEY` is the agent's own hex secret.
The request goes to `HIVE_TITLES_URL` (default `http://172.17.0.1:3192`, the
Docker bridge). The NIP-98 `u` tag is `HIVE_TITLES_ORIGIN` plus
`/api/titles?<the same query>`, and that origin must be listed in
hive-api's `HIVE_PUBLIC_ORIGINS`. `HIVE_TITLES_ORIGIN` is required unless the
binary was built with `HIVE_TITLES_DEFAULT_ORIGIN` set, which bakes in a
default for one install. Only x86_64 is built.

Build it yourself with `scripts/build-hive-titles.sh` (`musl-tools`, then
`cargo build --manifest-path hive-titles/Cargo.toml --release --target x86_64-unknown-linux-musl`).
The script refuses a dynamically linked binary.

## Deploy

No relay change.

1. Fetch the `hive-titles-x86_64-unknown-linux-musl` CI artifact, or run
   `scripts/build-hive-titles.sh`.
2. Copy it where agent containers can run it and `chmod 755` it. Do not
   commit the binary.
3. Build and restart hive-api. Title generation is unchanged.
   `HIVE_PUBLIC_ORIGINS` must include the origin the helper signs.
4. Set `HIVE_TITLES_ORIGIN` (and `HIVE_TITLES_URL` if the bridge address
   differs) in the agent environment, unless the binary has a baked-in
   default.
5. From inside a container, smoke-test a known root:
   `hive-titles <64-hex-root>`. A `200` body with `"titles": {}` means no
   stored title or the agent cannot read that channel. The body does not say
   which. An open-channel title is visible when the agent is a relay member.
   A private channel or a DM also needs an active membership.
