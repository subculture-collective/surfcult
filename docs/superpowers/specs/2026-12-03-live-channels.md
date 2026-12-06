# Live channels

Status: built, 2026-12-03 (#132, #133 and the status step). This lifts one non-goal of the [surfcult design](2026-11-22-surfcult-design.md): "live IPTV sources". It covers one kind only: a whole channel that plays a livestream URL streamlink can open, such as a Twitch channel.

## What the viewer sees

A live channel has a number and a name like any other. Tuning to it shows static, a tune-in clip, then the stream as it is now. While the streamer is offline the channel shows the stand-by card with OFF AIR, and switches to the stream by itself when it goes live. When the stream ends, the card comes back.

The guide shows one block across the whole window: the stream's title while it is live, OFF AIR while it is not. The banner shows the channel name, the title and the category.

## Configuration

```toml
[[channel]]
number = 40
name = "LOFI"
live = "https://twitch.tv/lofigirl"
quality = "1080p,720p,best"   # optional; streamlink's stream list, default "best"
offline = "hide"              # optional; "card" (default), "hide" or "vods"
```

`offline = "hide"` leaves the channel out of Up, Down and the guide while the status worker last found it offline. Its number still tunes it, to the OFF AIR card.

`live` replaces `source`, `sources`, `mode`, `blocks` and `default`. A live channel cannot have `grid`, `breaks`, `between`, `filler`, `sign_off` or `picture`; `check-config` names each one it finds. Any URL streamlink has a plugin for works; Twitch is the one tested.

In code this is a third plan, `config::Plan::Live { url, quality }`. Only `schedule::extend` and the web admin's mode name match on `Plan`, so the new variant touches little.

## How it plays

streamlink runs as a child process for the tuned live channel only:

```
streamlink --player-external-http --player-external-http-interface 127.0.0.1
           --player-external-http-port 0 --twitch-disable-ads --hls-live-edge 2
           --retry-streams 60 <url> <quality>
```

It resolves the stream, then serves it on a local port and prints `http://127.0.0.1:<port>/`. MPV plays that URL as a program from position 0. streamlink keeps the Twitch session: it refreshes the playlist token and drops ad segments. `--retry-streams 60` keeps an offline channel's process alive and rechecks every 60 seconds, so going live needs no new process.

A new module, `src/live/`, holds a `LiveFeeds` trait shaped like `player::Streams`, so the loop never waits on streamlink:

- `watch(channel, url, quality)` starts the process unless it runs already;
- `poll(channel)` returns `Starting`, `Live(Stream)`, `Offline` or `Failed`;
- `stop()` ends the process and its children.

`StreamlinkFeeds` is the real adapter: it reads the process's output on a thread. `FakeFeeds` runs on the tests' `VirtualClock`. The streamlink binary comes from `SURFCULT_STREAMLINK`, default `streamlink` on `PATH`.

### The screen

The tuner's sequence and the playback driver both follow a schedule, so a live channel uses neither. The loop keeps its screen with `run::live::Live` (built in step 2):

- **Tune:** static, then `watch`. When the feed is `Live`, the tune-in clip plays and the stream is queued behind it. There is no live position and no late-start seek.
- **Offline:** the stand-by card with an OFF AIR slate (`Slate::OffAir`). The loop keeps polling the feed and plays the stream when it turns `Live`.
- **Stream ends or fails:** MPV reports `ProgramEnded` (new) or `Failed`. The loop shows the OFF AIR card and starts a new feed.
- **Feed fails:** OFF AIR, logged once, and a new feed a minute later.
- **Leave the channel:** `stop`. Live channels are never prefetched, because each feed holds a Twitch session.
- **MPV restart:** static and a new feed.

The tune-in clip covers MPV's start-up only, since static covers streamlink's: the planner gets a live start-up cost of 4 seconds (MPV measured 3.0 s, below).

### Guide, banner and other views

Live channels have no events in the store. A `LiveStatus` worker thread runs `streamlink --json <url>` for each live channel every 5 minutes, and once at each tune. That call returns the error `No playable streams found` for an offline channel, and otherwise the title, author and category. The results feed:

- **Guide:** one block across the window, the title or OFF AIR;
- **Banner:** name, title and category;
- **`surfcult now` and `schedule --day`:** these read no network, so they print `live <url>`;
- **XMLTV:** the channel is listed with no programmes;
- **Web admin:** mode `live` and the URL. Editing a live channel waits for #105.

## Measured on the Pi (2026-12-03)

streamlink 7.3.0 from Debian 13's apt, installed on the Pi for this spike. MPV 0.40.0 with `--vo=null --ao=null --hwdec=drm,v4l2m2m` played `twitch.tv/lofigirl` at `best` (1080p, H.264, 30 fps) for 30 seconds:

| Step | Time |
| --- | --- |
| streamlink resolves and starts its server | 3.2 s |
| MPV opens the URL and starts playback | 3.0 s |
| Tune to first frame, cold | 6.2 s |

MPV used the hardware decoder (`v4l2m2m`) at 37% of one core; streamlink used about 10%. `streamlink --json` told the offline channels from the live one in one call each.

Not measured: a 60 fps stream, the real display output (`--vo=gpu`), and what the screen does during a Twitch ad (with ad segments dropped, the picture is expected to freeze). streamlink's server does take a second connection after the first closes, which the ad break card relies on.

## Steps

Each step is one pull request.

1. **Config and the empty schedule** (#132). `Plan::Live`, its checks and the example config; `extend` makes no events for it; `now`, `schedule --day`, XMLTV and the web admin show live channels. Tuning one shows the stand-by card.
2. **Playback** (#133). `src/live/` with `StreamlinkFeeds` and `FakeFeeds`; the loop's own live screen (`run::live`); the OFF AIR slate; streamlink in the Pi runbook and `deploy/pi`.
3. **Status.** The `LiveStatus` worker, the guide block and the banner line. The web admin and XMLTV keep listing live channels without programs.

## Later

- ~~Hide a live channel while it is offline~~: built as `offline = "hide"`.
- ~~Play the channel's recent VODs while it is offline~~: built as `offline = "vods"`. The list comes from Twitch's GraphQL endpoint with the web player's public client ID, as streamlink does; Debian 13's `yt-dlp` (2025.04.30) returned no entries, so it was not used.
- ~~A Twitch OAuth token for subscribers and Turbo (no ads)~~: set up on the Pi on 2026-12-06 in streamlink's config file, with no code change ([runbook](../../runbooks/raspberry-pi.md#what-is-installed)).
- ~~A slate during Twitch ads in place of a frozen picture~~: built as the WE'LL BE RIGHT BACK card. Not yet seen during a real ad: none came up in 4 minutes on two live channels on 2026-12-03, so it follows streamlink 7.3.0's twitch plugin source.
