# Clip pools from Jellyfin

Status: design, 2026-12-06. It changes one rule of [Clips](../../reference/clips.md): "clips live on the Pi's own storage, not in Jellyfin."

## Why

The Pi holds 43 GB of break clips: 40 GB of movie trailers and 3.4 GB of 1990s commercials, copied from the masters on Almaz (`/mnt/arkhiv/Interstitials`). A second TV, the Fire TV app ([Android TV app](2026-12-06-android-tv.md)), has 6.5 GB free and cannot hold them. Programs already stream from Jellyfin; the big clip pools should too, so a TV needs no local copy and new clips reach every TV through one library.

Small pools (tune-in, idents, bumps, stingers, sign-off, filler, ads; 16 MB in all) can stay local, so a TV still has something to show when Jellyfin is down.

## What exists in Jellyfin

Since 2026-12-06 Jellyfin on Almaz has a Home Videos library, **Interstitials** (item id `34d51c613f84973883a64ab22860da9e`), reading `/mnt/arkhiv/Interstitials` read-only. It has two folders that hold clips:

- `commercials-90s`: 400 videos.
- `movie-trailers`: 1,519 videos. They are relative symlinks to `../trailers/<Title (Year)> - trailer.mp4`, because Jellyfin hides a folder named `trailers` and files ending in `- trailer` as extras.

Each item is a `Video` with a `RunTimeTicks` once Jellyfin has read the file, and a `Path` such as `/interstitials/commercials-90s/<file>.mp4`. Jellyfin was told not to fetch metadata, so the title is the file name without its extension.

## Configuration

A pool names either a local directory (`path`, as now) or a Jellyfin folder (`jellyfin`), never both:

```toml
[[interstitial_pool]]
name = "commercials-90s"
jellyfin = "Interstitials/commercials-90s"
kind = "commercial"
rotation = "shuffle"
repeat_after = "3h"
```

`jellyfin` is a library name, then `/`, then the path of a folder inside that library, matched by folder name at each level. `"Interstitials"` alone means the whole library. `check-config` reports a pool with both keys or neither. Every other pool key (`kind`, `rotation`, `repeat_after`) and every place a pool is used (`breaks`, `between`, `pad`, `filler`, `sign_off`, `tune_in_pool`) work the same for both sources.

## Sync

The Jellyfin sync worker already fetches the library on a timer. For each Jellyfin pool it also:

1. Finds the library among the user's views by name, then each folder by name, with `GET /Items?ParentId=<id>`.
2. Lists the pool's clips with `GET /Items?ParentId=<folder>&Recursive=true&IncludeItemTypes=Video&Fields=Path&SortBy=SortName`, page by page as the library sync does (#138).
3. Keeps each item that has a positive `RunTimeTicks`, as a clip with the Jellyfin id and that duration. An item without one is left out and reported like a clip ffprobe could not read; Jellyfin reads lengths in the background, so it usually appears on a later sync.

A library or folder that does not exist is reported once per sync and gives an empty pool, as a missing directory does now. The result is stored with the library, in the same transaction, so `surfcult run` and `surfcult now` start with the pools from the last sync and work while Jellyfin is down. Nothing is probed: Jellyfin's length is the clip's length.

## Identity in the schedule

A local clip's event `media_id` is its resolved path, as now. A Jellyfin clip's `media_id` is its Jellyfin item id, like a program's. A path starts with `/` and a Jellyfin id never does, so one string says which it is. `playback_history`, `substitutions`, `repeat_after` and the web admin's schedule view need no new columns.

## Playback

A clip becomes a source, either a local path or a Jellyfin id, everywhere the code now passes a clip path: `Player::play_clip`, `loop_clip`, `queue_clip` and `queue_looping_clip`, and the tuner's clip lookup.

`MpvPlayer` plays a Jellyfin clip from `<jellyfin url>/Videos/<id>/stream?static=true`, the file as stored, with the API key only in the `Authorization` header, as for programs (the key never goes in a URL or a log line). No `PlaybackInfo` request is made: clips are short, play from the start and need no transcode decision, so the tuner can queue the next clip without a network round trip.

A Jellyfin clip that does not open is reported as `PlayerEvent::Failed`, as a broken local clip is now; the tuner's existing handling applies.

## Out of scope

- Transcoding clips. If a clip's format does not play on a TV, fix the file.
- Moving the small local pools into Jellyfin.
- Changing the Pi's live `channels.toml`. After this ships, switching `commercials-90s` and `trailers` to `jellyfin` is a config change on each TV, and the Pi can then delete its 43 GB of copies.

## Tests

- Config: `jellyfin` parses; `path` plus `jellyfin`, or neither, is a problem; `check-config` names the field.
- Sync: library and folder lookup by name, paging, items without a runtime left out and reported, a missing folder reported, the stored pools read back at start.
- Schedule: a Jellyfin pool fills breaks with whole clips by its durations, as a local pool does (the generator only sees `Clip` durations).
- Tuner and player: a Jellyfin clip plays and queues through the fake player; `MpvPlayer` sends `loadfile` with the static stream URL and the header, never the key in the URL.
