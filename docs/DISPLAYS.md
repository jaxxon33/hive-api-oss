# Displays

Hive can put one picture, Google Drive video or web page on a TV. Any app the
owner uses can send to any display, see what each one is showing, and stop it.

## Add a display

Anything with a web browser works: a smart TV, a tablet on a wall, a streaming
stick, a small computer behind a monitor.

1. On the display, open `<your Hive address>/tv`. It shows a code.
2. In Hive, open **TVs**, choose **Add a display**, and type the code and a name.

The display must be able to reach that address. A TV cannot join a private
network such as Tailscale, so a Hive that is only on one needs an address the TV
can use, for example a proxy on the home network that forwards only these paths
to hive-api:

- `/tv`
- `/api/displays/receiver/`
- `/api/displays/content/`
- `/api/displays/media/`

Set `HIVE_DISPLAY_URL` to the address people should type (default: the first
`HIVE_PUBLIC_ORIGINS` entry followed by `/tv`).

Pending codes expire after ten minutes. A third pending code from one address
or a 65th overall returns HTTP 429. Existing codes stay valid.

By default the server uses the direct peer IP. TVs behind a proxy share its
limit. For a single trusted reverse proxy, set `HIVE_DISPLAY_TRUSTED_PROXY` to
its IP only if it replaces `X-Forwarded-For` or appends the real source IP at
the right. Missing or malformed final addresses share the proxy's limit.
Devices behind the same NAT can still share a limit.

## What a display can and cannot do

- Its token (`Authorization: Display …`) can only ask "what should I show?". It
  cannot read threads, media or anything else. Only its hash is stored, in
  `displays.json`. Removing the display ends it at once.
- A private item is reached through a random ticket for that one item. The
  ticket ends when something else is sent, when the item is stopped, after
  12 hours, or when hive-api restarts.
- Pictures and Drive videos must be in the thread they are sent from. Web pages
  are opened by the display itself; hive-api never fetches them.
- Pages from outside Hive run in a sandboxed frame.

## States

| State | Meaning |
| --- | --- |
| `offline` | Off, or not connected. |
| `in_use` | Bridge TVs only: on, but showing something else. |
| `ready` | Connected, nothing on it. |
| `sending` | Told, not confirmed yet (up to a minute). |
| `displayed` | The page on the display reports the picture has loaded, or the video is really playing. |
| `unconfirmed` | It switched to the item, but nothing can prove what is on the glass. Web pages always end here, because many sites refuse to be embedded and cannot report back. |
| `turning_off` | Bridge TVs only. |

A display that loaded Hive over HTTPS cannot open `http://` pages (browsers
block that), so sending one is refused.

## API

Reading and using displays needs the owner (session, or NIP-98) or a
triage-scope paired device the owner granted `displays`
(`POST /api/auth/devices {"action":"set-displays","id":…,"displays":true}`).
Adding, renaming and removing need the owner. Writes from a session or device
carry the usual `x-buzz-triage` header.

| Method and path | Body and answer |
| --- | --- |
| `GET /api/displays` | `{displays:[{id,name,canPower,canEdit,state,detail,showing}], addUrl}`. `detail` is the state in plain words. |
| `POST /api/displays` | `{code,name}` adds the display showing that code. Owner. |
| `POST /api/displays/{id}/show` | `{url, root?}`. `root` is the thread, needed for pictures and Drive videos. Answers once the display has been told; poll the list for the result. |
| `POST /api/displays/{id}/stop` | Clears a paired display. |
| `POST /api/displays/{id}/off` | Turns a bridge TV off, in the background. |
| `POST /api/displays/{id}/rename`, `…/remove` | `{name}` / `{}`. Owner. |

## Bridge: turning TVs on and off (optional)

A browser cannot wake a TV that is off. A **bridge** is a small service on the
same network as the TVs that can. Set `HIVE_DISPLAY_BRIDGE_URL` to its origin
and its TVs join the list, with **Turn off**. Hive needs these calls, all JSON:

| Call | Answer |
| --- | --- |
| `GET /api/screens` | `{"<id>": {"name": "Lounge TV", "content_base": "http://<address the TV uses>"}}`. `id` is letters, digits and dashes. |
| `GET /api/status/<id>` | `{cmd, tv_alive, receiver_on_cmd, confirmed, power}`. `power` is `on`, `standby` or null. |
| `POST /api/s/<id>` `{"url": …}` | `{cmd}`: a new id for this item. |
| `POST /api/wake/<id>` | Turns the TV on and opens its receiver. Answers when done. |
| `POST /api/off/<id>` | Turns it off and answers once it has stayed off. Must refuse (409, `{"message": …}`) when something else is on the screen. |

The bridge forwards the four paths above to hive-api at `content_base`, and its
receiver opens each item in a frame as `url#cmd=<cmd>`. Hive's page then posts
`{cmd, n}` to the frame's parent, with `n` rising, for as long as the item is
really showing; that is what `confirmed` means. A bridge must not reveal an
item's `url` to anyone but the TV and hive-api: it opens the item.
