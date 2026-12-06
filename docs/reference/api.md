# Read API

`surfcult run` serves the web admin and the API described here, with control of the TV; `surfcult serve <channels.toml> <db>` serves the same reads on their own, with no TV to control. The API gives channels, the schedule, the guide and health as JSON over HTTP, the guide as XMLTV, and the web admin page that reads them. The code is in `src/server/`. Every route but `POST /tune`, `POST /crt` and `GET` and `PUT /channels/{number}` is a fixed `GET`, and nothing runs a command or writes to the database. The two `POST`s hand a request to the TV's run loop, which carries it out; the channel routes read and rewrite `channels.toml` ([Editing a channel](#editing-a-channel)). Channels come from the parsed `channels.toml` and everything else from the SQLite store. Any other path gets `404` and any other method `405`.

## Settings

| Variable | Meaning |
| --- | --- |
| `SURFCULT_API_ADDR` | `ip:port` to listen on. Default `127.0.0.1:8090`, so only the Pi itself can connect. Set `0.0.0.0:8090` to allow the LAN, and set a token as well. |
| `SURFCULT_API_TOKEN` | A bearer token. When set, every request needs `Authorization: Bearer <token>` or gets `401` with `WWW-Authenticate: Bearer`. |
| `SURFCULT_API_TOKEN_FILE` | The path of a file holding the token, read when `SURFCULT_API_TOKEN` is unset. A file that cannot be read stops the server from starting rather than leaving it open. |

Without either token variable the server accepts every request. With one, the web admin's page and its files (below) are still served without it, as they hold no data; every read, and any unknown path, needs it.

The API is plain HTTP, with no TLS, so the bearer token and every answer cross the network unencrypted. Bind to an address other than localhost only on a trusted network, or put a TLS proxy in front of the server. The token is trimmed, must not contain whitespace or control characters, is compared in constant time and never appears in logs, errors or `Debug` output.

## Database access

The server opens its own read-only connection to the database file (`Store::open_read_only`). It does not create the file or migrate it: a `<db>` path that does not exist stops the server from starting, and the server never writes to the database. The program that writes the schedule creates and migrates the file. The file is in WAL mode, so these reads do not block the program that writes the schedule, and they see each committed write. Each request reads the store on a blocking thread.

## Endpoints

Times are Unix epoch milliseconds. Errors come back as `{"error": "..."}`.

### `GET /channels`

```json
{"channels": [{"number": 3, "name": "SATURDAY CARTOONS", "mode": "shuffle", "grid_ms": 1800000}]}
```

`mode` is `sequential`, `shuffle`, `weighted`, `blocks` or `live`. `grid_ms` is `null` for a channel without a grid.

### `GET /schedule?channel=&from=&to=`

Every parameter is optional. `channel` limits the answer to one channel; without it every configured channel is listed. `from` defaults to now and `to` to one day after `from`. The window `[from, to)` must be non-empty and at most seven days long; otherwise the answer is `400`. An unknown channel gets `404`.

An event that started before `from` but is still on at `from` is included, so the first event is what is on now.

```json
{"from_ms": 1000000, "to_ms": 87400000, "channels": [{"number": 3, "events": [
  {"start_ms": 940000, "end_ms": 1001000, "media_id": "a", "media_offset_ms": 0,
   "media_duration_ms": 60000, "kind": "program"}
]}]}
```

`kind` is `program`, `break`, `filler` or `ident`. Events carry media ids, not titles.

### `GET /guide?from=&to=`

Every configured channel's programs overlapping `[from, to)`, with titles: the guide's cells, as the TV's guide shows them, so a program cut by breaks is one cell, breaks, filler and idents are left out, and a music channel's songs are hour blocks ([guide.md](guide.md#music-channels)). `from` defaults to now and `to` to three hours after `from`; the window must be non-empty and at most a day, or the answer is `400`. `timezone` is the TV's, from `channels.toml`, so a client can show the times the TV shows.

```json
{"from_ms": 1000000, "to_ms": 11800000, "now_ms": 1000000, "timezone": "America/Chicago",
 "channels": [{"number": 3, "name": "SATURDAY CARTOONS", "cells": [
   {"start_ms": 940000, "end_ms": 3600000, "title": "The Simpsons: Bart the Genius", "movie": false, "genres": ["Animation"]}
 ]}]}
```

`title` is `Series: Episode` for an episode, `Artist – Title` for a music video or song with artists, the block's main artists for a music channel's block (`Santana · The Who · Cream`), the title for anything else, or `UNKNOWN PROGRAM` when the item has left the library. A cell's start and end are the program's own, not clipped to the window.

### `GET /xmltv.xml`

The guide as XMLTV (`application/xml`), for external guide clients. It lists every channel in `channels.toml` and the programs from now to the seven-day horizon (`from` is the request time). Programs are the guide's cells, not raw segments: a program cut by breaks is one `<programme>`, breaks, filler and idents are left out, and a music channel's hour block is one `<programme>` titled by its main artists, with a `<desc>` listing its songs, one a line. Times are `YYYYMMDDHHMMSS +0000`. Channel ids are `<number>.surfcult`.

```xml
<channel id="3.surfcult"><display-name>SATURDAY CARTOONS</display-name></channel>
<programme start="19700101001540 +0000" stop="19700101001641 +0000" channel="3.surfcult">
  <title>Tom &amp; Jerry</title>
  <category>Animation</category>
</programme>
```

`<title>` is the item's title, or its media id when the item has left the library. `<category>` repeats once per genre. There is no `<icon>` because the channel config has no logo field, and no `<desc>` because the media model has no description yet.

### `GET /health`

```json
{"status": "ok", "now_ms": 1000000, "schema_version": 3, "library_synced_at_ms": 42,
 "timezone": "America/Chicago",
 "channels": [{"number": 3, "scheduled_until_ms": 605800000}]}
```

`library_synced_at_ms` is when the last sync finished, including one that found the library unchanged and did not rewrite the cache; it is `null` before the first sync. `timezone` is the TV's, as in `/guide`. `scheduled_until_ms` is when the channel's last stored event ends, `null` if it has none; a value close to `now_ms` means the schedule is running out. If the database cannot be read, or its schema version is not the one this build expects (for example before the writer has run a new build's migrations), the answer is `503`.

## Controlling the TV

Inside `surfcult run`, the admin can change what the TV does. Each request wakes the run loop, which reads it at once and does what the remote or the Picture menu would. Under `surfcult serve` there is no TV: `/tv` says so and the two `POST`s answer `503`. Both need the token like every read. They take JSON only (`Content-Type: application/json`), so a plain form on another site cannot send one; a body that is not JSON gets `415`, and JSON of the wrong shape `422`.

### `GET /tv`

```json
{"controllable": true, "channel": 4, "crt": "heavy"}
```

`channel` is the channel tuned last (`null` before the first), and `crt` the CRT filter in use. Without a TV: `{"controllable": false, "channel": null, "crt": null}`.

### `POST /tune`

`{"channel": 5}` changes channel, as the remote would. A channel `channels.toml` does not have gets `404`. The answer is `202`: the change starts at the TV's next step.

### `POST /crt`

`{"level": "light"}` sets the CRT filter, as the Picture menu would, and stores it. `level` is `heavy`, `light` or `off`, in any case; anything else gets `400`. The answer is `202`.

## Editing a channel

Inside `surfcult run`, the admin can change a channel's settings in `channels.toml`. Under `surfcult serve` both routes answer `503`. Both need the token, and `PUT` takes JSON only, as the control routes do. The code is in `src/server/edit.rs`, and the change to the file's text in `src/config/edit.rs`.

### `GET /channels/{number}`

```json
{
  "number": 3,
  "settings": {
    "name": "SATURDAY CARTOONS",
    "source": {"kind": "jellyfin_collection", "name": "Cartoons"},
    "mode": "shuffle",
    "grid": "30m",
    "breaks": {"every": "11m", "length": "2m", "pool": "ads-90s", "pad": null},
    "filler": "filler"
  },
  "pools": [
    {"name": "tune-in", "kind": "filler", "source": "/var/lib/surfcult/clips/tune-in"},
    {"name": "ads-90s", "kind": "commercial", "source": "Jellyfin Interstitials/commercials-90s"}
  ],
  "source_kinds": ["jellyfin_library", "jellyfin_collection", "jellyfin_tag", "jellyfin_genre", "jellyfin_series"]
}
```

`settings` holds the channel's keys as the file writes them. `source` and `mode` are `null` for a `blocks` or `weighted` channel: the admin does not edit those sources. `grid`, `breaks`, `filler` and `breaks.pad` are `null` when the file leaves them out. `pools` lists the interstitial pools, for `breaks` and `filler`: each one's name, kind, and source, its directory or `Jellyfin` and its folder. The admin shows the kind and source next to each pool's name. A channel the file does not have gets `404`.

### `PUT /channels/{number}`

The body is `settings` as above. The server reads `channels.toml`, changes that channel's keys and nothing else, and checks the result as `surfcult check-config` would. If the check passes, it writes the file to a temporary file beside it and renames that over it, so a crash leaves the old file or the new one. A symlinked `channels.toml` stays a symlink, and the file keeps its permissions. Comments, blank lines, key order and the other tables stay as they were. The answer is `200` with the settings as written, and the TV regenerates the changed channel from 30 minutes on ([run.md](run.md#the-web-admin)).

- An empty string, like `null`, removes an optional key.
- The channel number cannot change: it is the channel's identity in the schedule.
- Settings the file would not accept, such as an unknown pool, a grid like `half an hour`, an empty name, or a `source` for a `blocks` channel, get `422` with the reason. The file is left alone.
- If the file no longer matches the running config in anything but channel settings, such as a pool, the time zone or a channel added by hand, the answer is `409` and the file is left alone. Restart surfcult to load it. A hand edit to another channel's settings is accepted, and that channel is regenerated too.
- A file that cannot be written gets `500` with the reason. The service user needs write access to the file and its directory.

## The web admin

`GET /` is the web admin: one page in the Cable Grid design ([cable-grid.md](../design/cable-grid.md#web-admin)), with its script, stylesheet, fonts and mark compiled into the binary (`assets/web/`, `assets/fonts/`, `assets/brand/`) and served at `/admin.js`, `/admin.css`, `/fonts/archivo-narrow-bold.ttf`, `/fonts/vcr-osd-mono.ttf`, `/mark.svg` and `/favicon.svg` with `Cache-Control: no-cache` and a strong `ETag`, a hash of the file's bytes. The browser asks about each file again, so it picks up a new build, and a request whose `If-None-Match` names the tag gets `304` with no body. Nothing is compressed: the files are small and, after the first load, mostly answered with `304`. It draws everything in the browser from the reads above:

- **Guide** (`#guide`): every channel's next three hours from the current half hour, from `/guide`, with the program on now outlined in yellow and a line at the current time. At phone width (720 px or less) it becomes an "On now" list: each channel's program on now, a progress bar and what is next.
- **Channels** (`#channels`): each channel's number, name and mode from `/channels`, its program on now with progress, and the next one.
- **System** (`#system`): `/health` as the status, how long ago the library synced, the schema version and the time zone, and each channel's schedule end, flagged when it runs out within a day or is empty.

Times are in the TV's time zone. The page reads again every 30 seconds while it is visible, and at once when it comes back into view; a hidden page does not poll. It redraws only when a read would look different: the server's time counts to the minute, plus the moment a program starts or ends. A redraw keeps the keyboard focus on the same button or link. When a read answers `401`, the page asks for the token and keeps it in the browser's local storage, sending it as `Authorization: Bearer` with every read.

When `/tv` says the TV can be controlled, the page adds a Tune button to each channel on the Channels view and in the On now list, marks the channel on the TV, and shows the CRT filter's three levels on the System view. On a press the page shows the new channel or filter at once and says what it asked for, then reads `/tv` until the TV says the same, up to six times over about three seconds. If the TV refuses the request or never says so, the page goes back to what `/tv` says and says that it did not change. The Channels view also gets an Edit button per channel, which opens a form at `#edit-<number>` for the settings above. The form leaves out the source and order of a `blocks` or `weighted` channel. Saving sends `PUT /channels/{number}` and returns to the Channels view; a refusal shows its reason over the Save button. The page does not refresh while the form is open.
