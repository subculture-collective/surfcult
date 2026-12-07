# Running the TV

`surfcult run` is the TV on the Pi: it reads the remote and keyboards, changes channels with the tuner, keeps the screen on each channel's schedule and shows the channel banner. `surfcult now` prints what each channel is showing, to check the TV against, and `surfcult schedule --day` prints each channel's next 24 hours. The code is in `src/run/`, `src/input/` and `src/overlay/`; `src/main.rs` only parses the command line.

## Commands

```bash
surfcult run <channels.toml> <db>
surfcult now <channels.toml> <db>
surfcult schedule --day <channels.toml> <db>
```

`run` opens the database read-write and creates it if needed. `now` opens it read-only, needs no Jellyfin, and prints one line per channel in config order:

```
   3  SATURDAY CARTOONS  The Simpsons: Bart the Genius  19:00-19:30  at 0:12:30
   4  MOVIE NIGHT  off the air until 06:00
   5  ALL DAY CARTOONS  break ad-07.mp4  19:11-19:12  at 0:00:21
   6  NEWS  nothing scheduled
```

A program line has the title (`Series: Episode` for an episode, `Artist – Title` for a music video), the local start and end of the whole program, breaks included, and the live position in the media. A break, filler or ident line has the clip's file name, the event's times and the position in the clip. `off the air until` gives the start of the next stored event; `nothing scheduled` means the store has no event for the next seven days. A live channel has no schedule, so both commands print `live` and its URL in place of its programs. `run` and `now` read the same clock, so `now` run at the moment the TV changes channel shows what the TV should be showing.

`schedule --day` is read-only like `now`: it prints the stored schedule, never a new draw, and needs no Jellyfin. Each channel in the config gets its number and name, then one indented line per program that overlaps the next 24 hours, with the program's local start and end (breaks included, as in the guide) and its title, or `nothing scheduled`:

```
   3  SATURDAY CARTOONS
      19:00-19:30  The Simpsons: Bart the Genius
      19:30-20:00  The Simpsons: Homer's Odyssey
   6  NEWS
      nothing scheduled
```

Every channel in the config is listed; the config has no way to disable one.

## Environment

| Variable | Meaning |
| --- | --- |
| `SURFCULT_JELLYFIN_URL` | Required. The Jellyfin address, such as `http://10.0.0.200:8096`. |
| `SURFCULT_JELLYFIN_API_KEY_FILE` | The file that holds the API key (preferred; mode 600). |
| `SURFCULT_JELLYFIN_API_KEY` | The key itself, when there is no file. |
| `SURFCULT_JELLYFIN_USER_ID` | The Jellyfin user playback is asked for as. Without it, the first enabled user. See [Jellyfin source](jellyfin.md#playback-urls). |
| `SURFCULT_SYNC_MINUTES` | Minutes between two library syncs. Default 15. |
| `SURFCULT_BANNER_SECONDS` | Seconds the banner stays up. Default 5. |
| `SURFCULT_API_ADDR`, `SURFCULT_API_TOKEN`, `SURFCULT_API_TOKEN_FILE` | The web admin's address and token, as for `surfcult serve`; see [api.md](api.md#settings) and the web admin below. |
| `SURFCULT_CRT` | The default CRT pass on the interface (the banner, the watermark, the guide and the menu): `heavy` (the default), `light` or `off`. A level the viewer chose in the Picture menu wins over it. See [paint.md](paint.md#the-crt-pass). |
| `SURFCULT_STREAMLINK` | The streamlink that [live channels](#live-channels) run. Default `streamlink`, found on `PATH`. |
| `SURFCULT_AUDIO_DEVICE` | MPV's audio device. Default `alsa/plughw:CARD=vc4hdmi0,DEV=0`, the first HDMI port. List the devices with `mpv --audio-device=help`; the second port is `alsa/plughw:CARD=vc4hdmi1,DEV=0`. |
| `SURFCULT_CLOCK_TRUSTED` | `1` trusts the clock and `0` distrusts it, overriding systemd. For testing. |
| `XDG_RUNTIME_DIR` | MPV's runtime directory is `$XDG_RUNTIME_DIR/surfcult`, or `/run/user/<uid>/surfcult` without it. |

The key goes only into the `Authorization: MediaBrowser Token="..."` header, for Jellyfin's API and for MPV's `http-header-fields` property, which programs and Jellyfin clips use. It is never in a URL, a command line or a log line.

## Startup

1. Load `channels.toml` and open the store, migrating it. The loop's connection [defers its small writes](#two-writers).
2. List the clip pools. Durations come from the store's probe cache; new and changed files are probed on two background threads and join their pools as they finish, so startup does not wait for ffprobe ([the probe cache](clips.md#the-probe-cache)). With files to probe, `probing N new clips` is logged. Skipped files are logged once each, including ones a background probe finds bad later.
3. Start the sync worker. It fetches the library, with the folders of the [Jellyfin clip pools](clips.md#clips-from-jellyfin), at once and then every `SURFCULT_SYNC_MINUTES`, on its own thread. The Jellyfin pools start with the clips the last sync stored, and take the new ones after each sync that writes the library.
4. Start the schedule upkeep thread, `surfcult-upkeep`, with a second connection to the database. It writes each library the sync worker fetched and keeps the schedules (see [schedule upkeep](#schedule-upkeep)).
5. Start MPV with the Pi output flags and the `[display]` filters. The runtime directory is created with mode 700.
6. If the clock is not trusted, show the clock slate and wait for it (see [the clock](#schedules-and-the-clock)). Otherwise show the stand-by card, ask the upkeep thread for an upkeep and tune the lowest channel number at once. A channel whose schedule is not written yet, as on a first start with an empty database, shows the stand-by card until the upkeep thread reports it; then it plays what is on.
7. Loop: carry out the web admin's requests, then run one step. A step starts at least every 20 ms, and at once for a key press or a web admin request.

A bad config, a missing Jellyfin address or key, or an MPV that does not start ends `run` with an error. Everything after startup is logged and the loop goes on.

## The loop

One thread runs the TV. Each step:

1. writes the history rows and settings that waited for the upkeep thread's lock, and reads the keys pressed since the last step;
2. reads the player's events, hands them to the tuner and the driver, and ticks the tuner;
3. when the tuner's sequence has settled, on the program or on the stand-by card, hands the screen to the playback driver and shows the banner;
4. lets the driver move the screen to the next event;
5. clears the banner when its time is up, draws what of the guide or the menu is due, [warms the screens](#warming-the-screens), and shows, fades or hides the SCTV watermark;
6. every 5 seconds, takes the finished background clip probes: their clips join their pools, the upkeep thread stores the results, new skipped files are logged and the tuner gets the tune-in pool's clips again;
7. takes what the upkeep thread finished, without waiting, and asks for an upkeep when one is due.

Between two steps the loop waits in `EvdevInput::wait`, a `poll(2)` on the input devices, until 20 ms after the last step started. A key press ends the wait, so the next step reads it with no delay; a release or an auto-repeat does not. A web admin request ends it too: `input::relay` passes the requests through a thread named `surfcult-wake`, which writes to a socket the wait also watches.

The player is polled every step, at most 20 ms apart, as the stand-by card's glitch needs. A watchdog restart of MPV blocks a step for up to 10 s; the next step catches up.

### Warming the screens

The guide's body and the menu's background cover the whole screen and never change. Each is drawn, with the CRT pass, once for each level, and kept. So that the first open does not wait for that, a channel that has been on for a second (`run::WARM_AFTER_MS`) gets both drawn at the level in use on a thread of their own, `surfcult-warm`, one after the other. A new CRT level is warmed the same way. The loop never waits for the thread, except when a screen is asked for while the thread is drawing it; startup and a channel change start no thread.

## Schedule upkeep

An upkeep resolves the channels' sources and extends their schedules, and a sync writes the whole library cache. Both take hundreds of milliseconds to seconds on the Pi, so neither runs on the loop's thread. The `surfcult-upkeep` thread (`run::upkeep::UpkeepThread`) does them in order, with its own writable connection, and talks to the loop in messages:

- The loop decides when an upkeep is due and sends the jobs: list the clip pool directories, keep the schedules with the clip pools as they now are, store clip probe results, and the channels the web admin changed.
- The thread sends back the clip listing, the channels whose schedules changed, and each sync it applied. When a channel's schedule changed, the playback driver reads the store again, so a new or regenerated schedule reaches the screen at the next step.
- The thread checks the clock itself before each upkeep, so `timedatectl` does not run on the loop's thread.
- It looks for a fetched library once a second, writes it (`SyncWorker::apply`) and takes the sync's changes into its own state before it starts the next job, so an upkeep never pairs a new library with pools resolved from the old one.

An upkeep is two round trips. The thread lists the clip directories; the loop takes the listing into its clip library (`ClipLibrary::relist`, which reads no file) and sends the keep with the pools as they now are. A clip copied in before an upkeep is in the schedules that upkeep writes.

An upkeep works at the time in its job. A job that waited behind a long library write uses a time a few seconds old, which moves the 30-minute freeze or the seven-day horizon by as much. On a stop the thread ends after the job in progress, or the process exits first and SQLite rolls the unfinished transaction back.

Tests use `run::upkeep::Inline`, which does each job during the call that sent it, with the loop's store, so a test with a virtual clock sees an upkeep finish at once. Before the thread, every upkeep ran on the loop's thread and the TV extended all schedules before its first tune.

### Two writers

WAL lets both connections read at any time, but only one writes at once, and a library write holds the lock for seconds. The loop's connection therefore never waits more than 10 ms for it (`Store::defer_busy_writes`): a playback history row, a substitution or a viewer setting that does not get the lock is queued in memory and written, in order, by the first step that finds the lock free (`Store::flush_deferred`). Until then the loop's own reads do not see it. The loop's connection also does not checkpoint the WAL file after its commits, so it never copies the thread's library write into the database file in its time; the thread's commits checkpoint. `Store::replace_library` begins its transaction `IMMEDIATE`, because it reads the cache before it writes and a commit of the loop's between the two would otherwise fail it.

## Schedules and the clock

Each channel's sources are resolved into program pools from the library cache (`library::resolve_pool`, with `channel.plays()`: songs for a channel with a `picture`, videos otherwise) and `schedule::extend` fills the channel to seven days ahead. This happens at startup, after every sync that wrote a changed library, after a web admin change and every hour, on the [upkeep thread](#schedule-upkeep). A channel's resolved pools are kept and reused until a sync writes a changed library or the web admin changes the channel, because a music channel's genres can hold thousands of songs each and resolving them at every upkeep would take seconds on the Pi. A sync that found the library unchanged logs `library synced: N items, N collections, N skipped, unchanged` and reuses the pools ([Jellyfin source](jellyfin.md#sync-cost)). Each upkeep first rescans the clip pools, so clips copied into a pool directory while `run` is running are found within the hour. The upkeep thread lists the directories (`PoolDirs::list`) and the loop takes the listing (`ClipLibrary::relist`); new or changed files are queued for the background probes, logged as `probing N new clips`, and join their pools as each probe finishes. A batch of 100 new files keeps the two probe threads busy for about 20 seconds on the Pi and does not hold up the loop. A schedule extended before a pool's probes finish is stored without the clips still waiting; on a first start with an empty probe cache that can be up to seven days of breaks drawn from fewer clips.

After a sync that changed the library, each channel goes through `schedule::reschedule` instead. A channel whose schedule plays an item that got a new runtime or left the library is regenerated: the next 30 minutes stay and the rest is rebuilt, and each program replaced for an item that left is recorded as a substitution. The log line `library changed: N renamed, N with a new runtime, N gone` reports what the sync found. While the clock is not trusted the changes wait for the first schedule upkeep that runs.

A channel with a source that cannot be resolved is skipped and logged once with the channel and the reason, for example `channel 5: jellyfin_series "Name" matches nothing in the library`. Before the first sync every source fails this way. A skipped channel plays the events it already has and then shows the stand-by card; the other channels are not affected.

Schedules are written only while the clock is trusted, so a Pi that has not synchronized its clock never stores a wrong week. The check, in order:

1. `SURFCULT_CLOCK_TRUSTED` (`1` or `0`);
2. `timedatectl show -p NTPSynchronized --value` printing `yes` (the kernel's synchronized flag, which systemd-timesyncd and chrony both set);
3. if `timedatectl` cannot run, the file `/run/systemd/timesync/synchronized`.

While the clock is not trusted the check repeats every minute.

Until the clock is trusted for the first time the TV shows the clock slate, the stand-by card with `SETTING THE CLOCK` in place of `PLEASE STANDBY`. It tunes nothing, plays no stored event (they would be read at the wrong time) and writes no schedule. Only the quit key works; a restarted MPV gets the slate again. Once a check finds the clock trusted, the TV starts as it would have at startup: an upkeep is asked for and the lowest channel is tuned. A clock that loses its synchronization later does not bring the slate back; schedule upkeep just waits for it.

## Keys

The remote is the Linux input device whose name contains `vc4-hdmi` (the Pi's CEC adapter). It is found by name because its event number changes between boots. Every device with the `kbd` handler is read as a keyboard. Devices are read from `/dev/input/eventN`, which needs the `input` group, and the device list is read again every 3 seconds, so a device plugged in later works. A key press wakes the loop at once ([the loop](#the-loop)). The devices are not grabbed.

Which key does what is the optional `[keys]` table of `channels.toml`. Each key is an action and each value a list of Linux key names (`KEY_UP`, as in `linux/input-event-codes.h`). An action the table names replaces that action's default keys, and a key it gives to an action is taken from any default action that has it. An empty list turns an action off. Names cover letters, digits, the keypad (`KEY_KP0`), `KEY_NUMERIC_0` to `KEY_NUMERIC_9`, the arrows, `KEY_F1` to `KEY_F12` and the media and remote keys below. An unknown action, an unknown key name, or one key under two actions in the table is a validation problem naming its field (`keys.guide[1]`); a value that is not a list of strings is a parse error.

```toml
[keys]
channel_up = ["KEY_UP", "KEY_CHANNELUP", "KEY_PAGEUP"]
digit_5 = ["KEY_5", "KEY_KP5", "KEY_NUMERIC_5"]
```

| Action | Default keys | Does |
| --- | --- | --- |
| `channel_up` | `KEY_UP`, `KEY_CHANNELUP`, `KEY_PAGEUP` | Next channel up, wrapping from the highest number to the lowest |
| `channel_down` | `KEY_DOWN`, `KEY_CHANNELDOWN`, `KEY_PAGEDOWN` | Next channel down, wrapping |
| `digit_0` to `digit_9` | `KEY_0` to `KEY_9`, `KEY_KP0` to `KEY_KP9`, `KEY_NUMERIC_0` to `KEY_NUMERIC_9` | Enters a channel number, see below |
| `info` | `KEY_OK`, `KEY_ENTER`, `KEY_KPENTER`, `KEY_INFO`, `KEY_I` | Shows the banner again |
| `quit` | `KEY_Q` (keyboard only) | Quits |
| `back` | `KEY_EXIT`, `KEY_BACK`, `KEY_ESC`, `KEY_BACKSPACE` | Closes the guide; otherwise nothing yet |
| `menu` | `KEY_MENU`, `KEY_M` | Opens and closes the Picture menu, see below |
| `guide` | `KEY_EPG`, `KEY_PROGRAM`, `KEY_G`, `KEY_PLAYCD`, `KEY_PAUSECD`, `KEY_PLAYPAUSE` | Opens and closes the guide, see below |
| `left` | `KEY_LEFT` | In the guide, half an hour earlier; otherwise nothing |
| `right` | `KEY_RIGHT` | In the guide, half an hour later; otherwise nothing |
| `mute` | `KEY_MUTE` | Nothing yet |
| `volume_up` | `KEY_VOLUMEUP` | Nothing yet |
| `volume_down` | `KEY_VOLUMEDOWN` | Nothing yet |

`mute`, `volume_up` and `volume_down` are read and passed to the loop as `Key` values, which ignores them for now; the volume comes in a later issue. The defaults suit the TCL Fire TV remote over HDMI-CEC: its Menu key is `KEY_MENU`, Back is `KEY_EXIT`, OK is `KEY_OK`, and Play/Pause alternates `KEY_PLAYCD` and `KEY_PAUSECD`, so both open the guide. Its Home, volume and mute keys do not reach the Pi, and it has no number keys. A keyboard's number row and keypad enter channel numbers.

Number entry: a digit starts a channel number, and each digit adds to it. The channel is tuned at once when the number is as wide as the highest channel number (at least two digits), and otherwise 2 seconds after the last digit. A number that is not a channel is ignored. Channel up and down end the entry and change the channel as usual. Other keys leave it alone.

Only a press counts; a held key changes the channel once. Left and right do nothing yet.

SIGINT, SIGTERM and SIGHUP quit too. Quitting stops the transcodes and MPV, then exits without waiting for a library fetch in progress; the next start fetches again.

## Changing channel

A channel change stops the transcodes of the program on screen and runs the tuner's sequence: static while the program's stream is looked up, a clip from the tune-in pool, then the program at its live position ([tuner](tuner.md)). Static has no minimum length: with the stream fetched ahead it shows for one step. The tune-in pool is the top-level `tune_in_pool` key of `channels.toml`, `tune-in` when the key is not set. A pool the key names must exist. When the pool has no clips, a change shows static and then the program, without a clip.

## The playback driver

When the tuner's sequence is over the driver follows the channel's stored events. At each event boundary it shows what the schedule has then:

- **Program**: its media at the live position. A program cut by breaks continues at the next segment's offset. A segment that continues the media on screen with no break between needs no command.
- **Break, filler or ident**: the clip whose media id is the event's: a local clip's canonical path or a Jellyfin clip's item id. A clip shorter than its event, such as a break's pad that repeats one ident, loops until the event ends. A clip that is not in the scanned pools, or that the player cannot play, shows the stand-by card for the rest of the event.
- **No event** (a gap, dead air, or off the air after a sign-off): the stand-by card until the next event. A program after the card starts its expected start-up time early (1 s for direct play, 7 s for a transcode), so it is on screen when its event starts; a clip after the card starts on time.

The position always comes from the schedule at the current time. Switching away and back never restarts a program, and never resumes where the viewer left.

How each move is made:

- **After a clip: queued.** A clip's length is known exactly, so when a clip ends at its event's end, the next item is queued behind it as soon as the clip starts. MPV opens it while the clip plays and starts it when the clip ends. A break of several clips and the program after it play without a gap. A queued clip shorter than its event is queued to loop. A looping clip has nothing queued behind it; what follows replaces it at the boundary.
- **After a program: replaced at the boundary.** A segment cut by a break never ends where its file does, and a program's real length is not known until the player opens it. Replacing a program with a clip or the card is immediate. Replacing it with another program, on a channel without breaks, shows nothing for the new program's start-up time.
- If the loop was late (a watchdog restart) and the queued item is no longer what is on, what is on now replaces it.

Late starts follow the tuner's rule: a program the driver started that reports its start more than 500 ms behind its live position gets one seek to it. A program that starts early is not corrected.

A program's file may be shorter or longer than its event. When the player reports the file's real length, the driver fits it (`schedule::fit`): a shorter file is padded from the channel's filler pool up to the event's end, and a longer one is cut there. Each mismatch is written to the playback history as `padded`, `short` (no filler clip) or `cut` (`schedule::record_fit`).

After a tune that ended without a program, on the stand-by card, the driver takes over at once: whatever is on now plays without a tune-in clip, or the card stays until the next event. A long filler stretch the tuner did not play this way plays from its next clip.

## Transcodes

`run::JellyfinStreams` asks Jellyfin how to play each program (`JellyfinClient::playback`) on two background threads, so the loop never waits on the network. A direct-play URL begins at the start of the media and MPV seeks to the position; a transcode begins at the position.

Streams are asked for ahead of when they play:

- the tuner asks for the program as soon as a key is pressed, ahead of every prefetch, and keeps static up until it is ready;
- once a tune settles, and every 5 minutes after, the programs on now on the channels above and below are asked for, if they direct-play;
- the playback driver asks for each program event that starts within the next minute, so a boundary or a program queued behind a break's last clip finds it ready.

What comes back is kept: a direct-play stream serves any start position for 30 minutes; a transcode serves its start and up to 10 s after it, once, for 2 minutes; a failure is kept for 10 s. A program that was not asked for ahead is looked up when it is needed, and only then does the loop wait. While the technical-difficulties slate is up the retry also runs in the background.

Each transcode session handed to the player is stopped (`JellyfinClient::stop_transcode`) when the program leaves the screen: a channel change, a boundary that replaces it, a player restart, and quitting. The stop runs on its own thread, so it never delays the next program; quitting waits for the stops already asked for. Stopping is best effort; an error is logged.

## The banner

The banner shows when a channel change has settled, on the program or on the stand-by card, when the player restarted and the tuner tuned again, and on OK. It stays up for `SURFCULT_BANNER_SECONDS` (5 s). It says, across the bottom of the screen:

1. the channel number and name;
2. the program on now (`Series: Episode` for an episode, `Artist – Title` for a music video). A break inside the program still names the program. A break, filler or ident between programs shows `NEXT:` and the next program. A gap shows `OFF THE AIR`, and a channel with nothing stored for seven days `NO SCHEDULE`;
3. the program's local start and end (`19:00–19:30`, breaks included), or `BACK AT 06:00` when off the air.
4. while a program is on, the one after it: `NEXT 19:30` and its title, when it starts within the next three hours.

The run loop draws it in the Cable Grid design ([paint.md](paint.md#the-banner)): a channel cell with the number and name, an ochre strip with the times over the title and the NEXT line, and a clock cell with the local time it was shown. It gets the CRT pass at `SURFCULT_CRT` and is shown in overlay layer 63, which the player keeps for it. MPV draws overlays after its shaders, so the CRT shader does not touch it. Any command that replaces the screen or stops it removes the banner, so a boundary inside the 5 seconds takes it away early. A restarted MPV has no banner until the tuner's new sequence settles.

## The guide

The guide key opens the program guide on the channel being watched ([paint.md](paint.md#the-guide)). The video moves into the top-right quarter (`Player::set_video_area`), the banner goes, and the watermark hides until the guide closes. While it is open:

- `channel_up` and `channel_down` move the focus up and down the channel rows, stopping at the first and last channel. They do not change channel. Four rows are on screen and they follow the focus.
- `left` and `right` move the grid half an hour earlier or later, from the current half hour up to 24 hours ahead (`run::guide::MAX_LATER`). The focused cell is then the program on at the grid's first slot, and the header and rows are drawn again.
- A music channel's row shows hour blocks titled by their main artists ([guide.md](guide.md#music-channels)). On the block on now, the info panel names the song playing (`Artist – Title`, or the next song during a bump); on a later block it names the block's artists and adds its times to the day, as `Saturday 14:01–15:04`. The banner still names the song on now.
- `info` (OK) tunes the focused channel and closes the guide; on the channel being watched it only closes it.
- `guide` and `back` close it without tuning.
- A digit closes it and starts a channel number as usual.

The grid covers the current half hour and the two after it. It is six overlays, so that a key redraws only what it changes ([paint.md](paint.md#the-guide)), each with the CRT pass at the current level:

| Layer | What | Drawn |
| --- | --- | --- |
| 1, `run::GUIDE_LAYER` | what never changes behind everything else | sent when the guide opens; drawn once for each CRT level and kept, [ahead of time](#warming-the-screens) |
| 2, `GUIDE_HEADER_LAYER` | the slot times and the date | when the guide opens, when the grid moves to another half hour, and when the date changes |
| 3, `GUIDE_CLOCK_LAYER` | the clock cell | each second |
| 4, `GUIDE_ROWS_LAYER` | every channel's row in one tall bitmap, with the first four again after the last, none of them in focus | when the guide opens and when the grid moves to another half hour, the four on screen first and [the rest later](#the-guides-rows) |
| 5, `GUIDE_FOCUS_LAYER` | the focused cell and its glow, over the rows | when the focus or the grid moves |
| 6, `GUIDE_INFO_LAYER` | the info panel's lines | when the focus or the grid moves |

So `channel_up` and `channel_down` draw only layers 5 and 6, and scroll the rows when the focus leaves the screen ([drawing a row first](#the-guides-rows) if it is not drawn yet). The guide reads the listings when the grid moves to another half hour and keeps them until it moves again, and it reads each library item once while it is open. When the upkeep reports a changed schedule, a sync writes a new library or the web admin changes a channel, the guide reads everything again at the next move of the focus or the grid, and draws the rows again. A new CRT level draws every layer again at once.

### The guide's rows

Drawing every channel's row takes several times as long as drawing the four on screen, so a new set of rows reaches the player in two goes:

1. At once, the rows on screen are drawn and sent as a bitmap of their own, four rows tall (`Player::show_overlay_rows`).
2. Once the keys have been quiet for 300 ms (`run::guide::FILL_AFTER_MS`), each step with no other guide drawing to do draws up to four more rows, those below the screen first. The step that draws the last sends the whole tall bitmap, showing from the row the screen is at, so nothing visibly changes.

From then on the rows scroll without being drawn or sent again. A scroll that comes before that, from `channel_up`, `channel_down` or on its own, draws whatever rows it brings on screen and sends that screenful, so no row is ever blank. With four channels or fewer the first screenful is the whole bitmap.

### Scrolling

After 5 seconds without a key (`run::guide::IDLE_MS`), the rows scroll upward on their own: every 100 ms the player shows the bitmap from 4 pixel rows further down (`Player::scroll_overlay`), without drawing or sending it again, and after the last channel the first comes round again. The focus layer goes with its row: it is sent again at each step while the cell or its glow is on screen, and cleared when it leaves. The cell is drawn once more if it comes round in the repeated rows. Rows are 92 pixels apart and steps are 4, so the scanlines stay on the screen's rows. The next key only stops the scroll and puts the rows back where the focus is; the wait starts again from that key. Four channels or fewer fit on screen and never scroll.

Closing the guide, changing channel or a player restart removes all its layers and gives the video the whole screen again.

## The web admin

`surfcult run` starts the web admin and API ([api.md](api.md)) on its own thread, on `SURFCULT_API_ADDR` (default `127.0.0.1:8090`) with `SURFCULT_API_TOKEN` or `SURFCULT_API_TOKEN_FILE`, and its own read-only connection to the database. The admin can tune the TV and set its CRT filter: each request goes down a channel the loop reads before each step (`Tv::admin`), and starts that step at once, and after each step the loop writes the channel and the CRT filter where `GET /tv` reads them. A tune for a channel the config does not have is ignored.

When the admin rewrites a channel in `channels.toml`, the loop takes the new config's channels (`AdminCommand::Reconfigure`) and sends them to the upkeep thread. Each channel whose settings differ from the running ones is regenerated as after a library change: events that start in the next 30 minutes stay, and the schedule from there on follows the new settings. The new name shows in the banner and the guide at once. Without a trusted clock the regeneration waits for one. A channel whose source cannot be resolved keeps its old schedule, and the regeneration is retried at each upkeep. The rest of the config never changes this way; the server refuses an edit when it would.

The TV does not depend on the admin. If the settings are wrong, the database cannot be opened read only, or the address cannot be bound, `run` logs `the web admin is off` and the TV plays on. A token file that cannot be read keeps the admin off rather than open.

## The Picture menu

The menu key opens the Picture menu over the whole screen, with the CRT pass at the current level ([paint.md](paint.md#the-menu)): its background in overlay layer 9 (`run::MENU_LAYER`), drawn once for each level and kept, [ahead of time](#warming-the-screens), and its list in layer 10 (`MENU_LIST_LAYER`), drawn whenever the menu changes. The guide closes, the banner goes, and the watermark hides while it is open. Its one setting is the CRT filter:

- `info` (OK) steps it to the next level, Heavy, Light, Off and round again. The new level applies at once to the menu, the watermark, the guide and the banner, all drawn by the run loop, and is stored in the store's viewer settings (`viewer_settings`, name `crt`), so it outlives a restart. At start a stored level wins over `SURFCULT_CRT`; a stored value that does not parse is logged and ignored.
- `channel_up` and `channel_down` do nothing, as there is one setting.
- `menu` and `back` close it. The guide key and a digit close it and then do what they usually do.

A channel change or a player restart closes it.

## The watermark

The SCTV watermark is the station bug in the top-right corner, drawn in overlay layer 8 (`run::WATERMARK_LAYER`) at 60% opacity, with the CRT pass at `SURFCULT_CRT`. Its look and place are in [paint.md](paint.md#the-watermark).

- When a channel change settles, the moment the banner shows, the beside form (the mark with SCTV beside it) appears, holds for 3 seconds and fades out over 1 second.
- While a break or filler event is on screen, the under form (SCTV under the mark) shows instead, for the whole event. When the break ends it fades out over 1 second. A break cancels the landing's hold and fade.
- Fades move in eighths of the opacity, so a fade is at most eight redraws of the watermark's small bitmap. The loop sends a command only when the form or opacity changes.
- A channel change hides it at once, and a player restart forgets it; it comes back with the next landing.

Each form is drawn and given the CRT pass once, on first use, and then only scaled for each step of a fade.

## Live channels

A channel with `live` plays a livestream, such as a Twitch channel, and has no schedule ([the plan](../superpowers/specs/2026-12-03-live-channels.md)). Neither the tuner's sequence nor the playback driver applies to it; the loop keeps the screen itself (`src/run/live.rs`) and the feed comes from `live::LiveFeeds`:

- Tuning one shows static and starts its feed: streamlink, which finds the stream and serves it on a free local port (`live::StreamlinkFeeds`, see `src/live/mod.rs` for its arguments). Only the tuned live channel has a feed, and leaving the channel stops it.
- When the feed is live, the tune-in clip plays with the stream queued behind it. The clip is picked for a start-up of 4 seconds (`Timing::live_start_ms`; measured 3.0 s on the Pi for a 1080p30 Twitch stream). There is no live position, so no seek. The banner shows when the stream starts.
- When the channel is offline, streamlink says so at once and checks again every 60 seconds. The stand-by card shows OFF AIR (`Slate::OffAir`) and the banner shows; the stream plays as soon as the feed finds it live.
- When the stream ends or fails (`PlayerEvent::ProgramEnded` or `Failed`), the card shows OFF AIR and a new feed starts, which finds the channel offline or live again.
- A feed that fails (streamlink missing, an error, an exit) shows OFF AIR, is logged once and is started again a minute later.
- A player restart shows static and starts a new feed, since the stream's server lost its client.
- An ad break: streamlink drops Twitch's ad segments and logs `Detected advertisement break of N seconds` (`LiveFeeds::take_break`). Rather than a frozen picture, the stand-by card shows WE'LL BE RIGHT BACK (`Slate::AdBreak`) for N seconds; then the tune-in clip plays and the stream is opened again from the same local URL, which streamlink keeps serving. A break reported within 30 seconds of coming back (`live::BREAK_GRACE_MS`) is ignored, since the new connection may report the same break again. The card cuts in a few seconds early, as the player is behind the playlist by the live edge.

What each live channel shows comes from `live::StatusWorker`, a thread named `surfcult-live-status` that runs `streamlink --json <url>` for every live channel at startup and every 5 minutes (`live::STATUS_EVERY`), and for a channel at once when the viewer tunes to it. A live answer gives the stream's title, author and category; `No playable streams` means offline; any other answer keeps what was known. Without live channels the thread does not start.

- The banner of a live channel (`overlay::live_banner`) shows the stream's title (`LIVE` before the first answer or for a stream with no title), `LIVE` where a program's times go, and the category and author on the second line, as `Music · LofiGirl`. On the OFF AIR card it says `OFF AIR`, whatever the last answer said.
- In the guide a live channel's row is one cell across the window (`overlay::live_title`): the title while it is live, `OFF AIR` while it is not, `LIVE` before the first answer. A new answer redraws an open guide.
- The web admin and XMLTV do not ask streamlink; they list a live channel with no programs.

A live channel with `offline = "vods"` plays its recent past broadcasts while offline (`live::VodWorker`, a thread named `surfcult-live-vods`). On the OFF AIR card the loop asks for the newest; the worker lists the Twitch channel's 10 most recent finished archives (`live::VODS_KEPT`) with one query to `gql.twitch.tv`, keeps the list for 30 minutes, and resolves the one asked for with `streamlink --stream-url https://www.twitch.tv/videos/<id> <quality>`. The player opens that HLS URL behind the tune-in clip, from the start. When it ends or fails, the card shows and the next older one is asked for, wrapping to the newest after the last. When none can be had, the card stays and the loop asks again a minute later. The live feed keeps running, so the stream replaces a past broadcast as soon as it is live. The banner shows the broadcast's title with `RERUN` where the times go (`overlay::rerun_banner`); the guide still says OFF AIR. `vods` needs a `twitch.tv/<name>` URL; `check-config` says so otherwise.

A live channel with `offline = "hide"` is left out of Up, Down and the guide while its last answer said offline (`Tv::listed`); before the first answer it is listed. Its number still tunes it, to the OFF AIR card. The list is worked out again after each new answer, but not while the guide is open, so the guide's rows do not move under the viewer.

## Music channels

A channel with `picture` plays songs ([jellyfin.md](jellyfin.md#channel-sources)). When the viewer tunes to a channel whose `picture` differs from the last one tuned, the loop tells the player (`Player::set_picture`), so its songs play without their embedded cover art or through the visualizer ([player.md](player.md#songs)). Tuning between video channels sends nothing.

The picture is drawn in overlay layer 0 (`run::PICTURE_LAYER`), under every other layer, with the CRT pass at the viewer's level. It shows while the playback driver has a song event on screen and the guide and the menu are closed. It goes for the tune-in sequence, static, a break, filler or `between` clip, the stand-by card, the guide and the menu, and comes back after them. Breaks and `between` play their clips with their own pictures and the watermark as on any channel.

- `picture = "cover"`: the cover card (`paint::now_playing::card`) fills the screen with the song's title, artists and album, drawn again for each song. Its cover is the primary image of the song's album (`MediaItem::album_id`), or of the song when it has no album. `run::JellyfinCovers` fetches it on its own thread, named `jellyfin-covers`, as a PNG at most 440 px square (`JellyfinClient::primary_image`), so the loop never waits for Jellyfin. When a song comes on the card, the loop asks for its cover and then for those of the channel's next 3 songs (`PREFETCH_SONGS`), taken from the events the playback driver has read, so a cover is usually there when its song starts. A card whose cover has not arrived is drawn with the mark at once and again when it arrives. The loop keeps up to 16 covers (`KEPT_COVERS`); past that it drops all but the one on the card and those of the next songs, and fetches the others again as needed. A cover that cannot be fetched or decoded is logged (`no cover for <id>: ...`) and the card keeps the mark. The loop keeps that result like a cover, so it is not asked for again while it is kept.
- `picture = "visualizer"`: MPV draws the spectrum, and the loop draws the now-playing line (`paint::now_playing::line`) across the top.

## Playback history

Each program and clip the driver starts gets a `playback_history` row with the outcome `played`, or `failed` when the player or Jellyfin refused it or the player reported it failed. The tuner's program is recorded as `played` when it starts. Tune-in clips are not recorded.

## Failures

No error stops the loop after startup:

- **An unplayable program.** Jellyfin refuses the item (an error status other than 502 to 504, or no way to play it), or MPV reports that the file or stream would not open or broke off (`end-file` with reason `error`). A program MPV reports failed is first tried once more at its live position, in case the stream only broke off. Then the driver gives up on that event: it logs `cannot play ID: ...; filler takes its place`, records it as `failed`, and fills the rest of the event from the channel's filler pool, the clips in pool order as `schedule::fit` pads a short file. The next event starts on time. A substitution row records the event's item and start, with the first filler clip as the replacement. A channel with no filler pool shows the stand-by card instead, and the substitution has no replacement. The stored schedule is not changed. The driver remembers the event for the rest of the run, so reading the schedule again does not retry it; the same item at another time is tried as usual.
- **Jellyfin unreachable.** When Jellyfin does not answer a program's `PlaybackInfo` request (a connection that fails or times out, or a 502, 503 or 504), the program's time shows the technical-difficulties slate, the stand-by card with `TECHNICAL DIFFICULTIES`. Break, filler and ident clips are local files and still play at their boundaries. The program is tried again every minute while its event lasts and at each later program boundary, and plays at its live position once Jellyfin answers. A retry that fails again changes nothing on screen and is not recorded again. Each attempt waits for the request's timeout (5 s to connect), and the loop does nothing else meanwhile.
- A tune whose program the player refuses leaves the card up, and the driver tries the program once more without a tune-in clip. A tune-in clip or program that MPV reports failed ends the tune the same way.
- A failed library sync is logged and the cache keeps the last good library.
- A schedule that cannot be read is logged and read again a minute later.
- MPV that dies or hangs is restarted by the player's watchdog, and the tuner tunes the channel again.

A program that never starts and never fails, such as a transcode that hangs, keeps the screen as it is until the next boundary.

## Tests

`src/run/tests.rs` drives the loop with a virtual clock, a `FakePlayer` wrapped so single programs can fail as a Jellyfin error would, or all of them as a Jellyfin outage would, a `FakeInput`, an in-memory store whose library cache is the media source, and clip pools scanned from a temporary directory with a fake prober. They cover wrapping channel changes, the commands of a tune, returning to a channel at its live position, a program cut by breaks, a stale queue, gaps and off-air time, the banner and its timeout, an unplayable program with and without a filler pool, a program that fails twice on screen, a Jellyfin outage with a break in it and its recovery, a refused tune, a player restart, an unresolvable source at startup, the clock slate until the clock is trusted, the watermark's hold, fade, break form and channel change, and the guide: opening it, the clock's own layer, the layers a move of the focus and a move in time draw, the rows on screen sent first and the whole bitmap once the keys are quiet, a scroll by key or on its own before then, the rows scrolling under a moving focus, the focus going with them as they scroll on their own, a new CRT level and a new library reaching an open guide, moving the focus, tuning with OK, closing with Back, the banner going, the watermark hiding, `left` and `right` moving the grid through time and doing nothing outside it, and the rows of three channels, which are whole at once and never scroll; the screens warmed once a channel has settled and at a new CRT level, not during a channel change, and not drawn again when asked for while warming; the web admin tuning a channel, ignoring an unknown one, setting the CRT filter, and changing a channel, which regenerates it after the freeze and waits for a trusted clock; and the Picture menu: opening it, OK stepping and storing the CRT filter, a stored level at start, the guide key leaving it, and the watermark hiding. The scroll itself, its loop and a key stopping it are tested in `src/run/guide.rs`, with the info panel and the listings being read once a window until the guide is told to read them again. The existing tests run with the watermark off (`Settings::watermark`) so their command lists stay exact; `Rig::watermarked` turns it on. `src/input/evdev.rs` tests parsing `input_event` bytes and `/proc/bus/input/devices`, and the wait: a key press and a relayed message end it, and a release, a repeat or a device that goes away do not (sockets stand in for the devices); and `src/input/keymap.rs` tests the key names, the defaults and the `[keys]` overrides. The loop tests also cover number entry: one digit after the wait, two digits at once, an unknown number and a channel key during entry. Music channels are covered by tests that a cover channel tells the player its picture, shows the card for a song with the mark and asks for the album's cover, draws it again when the cover arrives, clears it for a break clip and the guide, and asks for a song's own image when it has no album; that a song asks for the next three songs' covers, none of them twice, a missing one included; that a full cover cache keeps the covers on screen and coming up; that a visualizer channel shows the line; and that tuning from a music channel to a video channel sets the picture back once. `Rig::probing_in_background` builds the clip pools as `run` does, with every clip still to probe: its test checks that the probed clips reach the store and that a later channel change plays the tune-in clip. One test runs the real upkeep thread on a database file and holds its clock check: the TV tunes first, shows the stand-by card, and plays the program once the thread has written the schedule. `src/store/tests.rs` checks that a deferring store queues its small writes while another connection holds the lock and writes them in order once it is free. The stream resolver is tested against recorded Jellyfin responses. A real MPV test (skipped without `mpv`) checks that MPV accepts `play_program`, `queue_clip` and the banner's overlay.

Not tested here: the remote, the TV, Jellyfin, the look of the banner and the slates on the Pi, and what MPV reports for a missing file or a Jellyfin that goes away mid-program. That is the owner's check: change channels across three channels and compare each with `surfcult now`.
