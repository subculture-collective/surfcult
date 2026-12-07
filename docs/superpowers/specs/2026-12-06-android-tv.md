# Android TV app

Status: in progress, 2026-12-06. Steps 1 and 2 of the plan run on the Fire TV. This lifts the "Pi only" scope of the [surfcult design](2026-11-22-surfcult-design.md) for one more target: an app installed on an Android TV device that does what `surfcult run` does on the Pi.

## Goal

Install surfcult from an APK on an Android TV box, open it from the launcher and get the same TV: channels on their schedules, static between channels, the banner, the guide, the menu, the CRT look, live channels and the web admin. The remote's D-pad, OK, Back and channel keys work as they do on the Pi.

Out of scope for the first version: the Play Store, phones and tablets, and running two TVs from one schedule store.

## What we know

Checked on Kvant on 2026-12-06 with NDK r27c and `cargo ndk -P 26 build --release --locked`: the crate builds unchanged for `aarch64-linux-android` and `armv7-linux-androideabi`. rusqlite (bundled SQLite), ureq with rustls, axum, tokio, rustix and tiny-skia all compile. Both ABIs matter, because many Android TV boxes run a 32-bit userspace on 64-bit chips.

### Target device

The target is a Fire TV television (`AFTMD001`, board `hazel`) at `10.0.0.71`, running Fire OS 7.7.1.8, which is Android 9 (API 28). It has an Amlogic chip with four Cortex-A55 cores, a Mali-G31 GPU with OpenGL ES 3.2, 2 GB of RAM and a 4K panel whose UI renders at 1920x1080. Its userspace is 32-bit only (`armeabi-v7a`), so the app ships 32-bit ARM code. ADB over the network is on.

### Player spike, 2026-12-06

`android/spike/` is a one-screen app built without Gradle (`build.sh`): a `SurfaceView`, libmpv and FFmpeg taken from the mpv-android `2026-09-17` armeabi-v7a release, and a Java copy of mpv-android's `MPVLib` class so its JNI library loads. It reads a URL and mpv options from `spike.txt` in its external files directory, and logs playback stats and key codes to logcat. `android/spike/ipc-probe/` is a small Rust client for mpv's IPC socket.

Steady-state results after 12 seconds of warm-up, measured over 10 seconds with `vo=gpu`, `gpu-context=android` and synthetic test video. `vo=gpu` later turned out to show black on this TV (see below), so these numbers only measure decoding and rendering; the `gpu-next` results further down are the ones that count:

| Video | Options | Dropped frames | CPU (one core = 100%) |
| --- | --- | --- | --- |
| 1080p30 H.264, 8 Mb/s | `hwdec=mediacodec-copy` | 0 | 30% |
| 1080p30 H.264 | `hwdec=mediacodec` (falls back to software with `vo=gpu`) | 0 | 121% |
| 1080p30 H.264 | `mediacodec-copy`, `crt.glsl` | 0 | 50% |
| 1080p30 H.264 | `profile=fast`, `mediacodec-copy`, `crt.glsl` | 0 | 40% |
| 1080p24 HEVC, 6 Mb/s | `profile=fast`, `mediacodec-copy`, `crt.glsl` | 0 | 50% |
| 480p30 H.264 | `profile=fast`, `mediacodec-copy`, `crt.glsl` | 0 | 34% |

The first few seconds after start drop frames (up to 39 with the shader) while the shader compiles and the decoder starts.

Over the IPC socket (`input-ipc-server` set to the app's files directory), `get_property glsl-shaders` returned the CRT shader, `current-vo` returned `gpu`, and `overlay-add` of a raw BGRA file succeeded. So `MpvPlayer` can drive an in-app mpv over the same protocol it uses on the Pi.

#### The `lavfi` input

mpv-android builds FFmpeg with `--disable-devices`, so its release has no `lavfi` input and `av://lavfi:` sources fail with `Unknown lavf format lavfi`. surfcult's static and stand-by card are such sources. Every other filter surfcult uses (`geq`, `drawbox`, `showcqt` and the rest) is in the release.

The fix is FFmpeg rebuilt with `--enable-indev=lavfi`, replacing the release's FFmpeg libraries next to its `libmpv.so`. It must be the same FFmpeg commit the release used (`094a2f8a2a`, shown as `N-126627-g094a2f8a2a` in its libraries, not the `n9.0` tag); with a different one, `mpv_initialize` fails and mpv-android's JNI layer exits the app with status 1. `build.sh` takes the rebuilt libraries from `FFMPEG_LIBS`. The build ran with mpv-android's build scripts in a `debian:trixie` container on Kvant (`./buildall.sh -n --clean ffmpeg`, after a full build of its dependencies). The full libmpv build failed at fontconfig, which needs Meson 1.11 and Debian 13 ships 1.7; it is not needed while we reuse the release's libmpv.

With the rebuilt FFmpeg, both sources play with the CRT shader and no dropped frames after start: the static (`STATIC_SOURCE`, 320x180 at 25 fps) at 43% CPU and the stand-by card's bars (`assets/standby/bars.lavfi`, 640x360 at 30 fps) at 62%.

#### Remote keys

`KeyEvent.getScanCode()` gives the Linux key code, so the Rust side can keep the `[keys]` table and its `KEY_*` names. The Fire TV remote sends Up 103 (`KEY_UP`), Down 108 (`KEY_DOWN`), Left 105 (`KEY_LEFT`), Right 106 (`KEY_RIGHT`) and OK 96, which is `KEY_KPENTER`. Menu sends 139 (`KEY_MENU`) and Play/Pause 164 (`KEY_PLAYPAUSE`); both are surfcult defaults, for the menu and the guide. `KEY_KPENTER` is not among the `info` defaults, so OK would do nothing until it is added there. Back is not yet logged; Android's Back is `KEY_BACK`, a default.

#### Black screen with `vo=gpu`

- **Fixed:** with `vo=gpu`, the TV showed black. It showed briefly at first, then black, while decoding and audio went on and mpv's own screenshot showed a correct frame. `screencap` was black the same way, and it composites like the screen does, so it can be used as the check. With `vo=gpu-next`, `screencap` shows the picture, and it stayed up past the one-minute loop point where `vo=gpu` went black. `egl-output-format=rgba8` keeps the surface 8-bit (mpv otherwise picks `RGBA_1010102`). The test app now defaults to both. Android output flags for `MpvPlayer` must use `gpu-next`, not the Pi's `gpu`.

#### Results with `gpu-next`

Measured the same way as above, with the shader cache warm. The first run after install drops frames for about 15 seconds while `gpu-next` compiles its shaders; it caches them in the app's cache directory.

| Video | Options | Dropped frames | CPU |
| --- | --- | --- | --- |
| 1080p30 H.264 | `mediacodec-copy`, `profile=fast` | 0 in 10 s | 49% |
| 1080p30 H.264 | `mediacodec-copy`, `profile=fast`, `crt.glsl` | 0 in 60 s, across a loop | 59% |
| 480p30 H.264 | `mediacodec-copy`, `profile=fast`, `crt.glsl` | 0 in 10 s | 37% |
| Stand-by bars | `profile=fast`, `crt.glsl` | 0 after 100 s | 67% |

`overlay-add` draws over the video under `gpu-next` too.

### What ties surfcult to the Pi

Everything that ties surfcult to the Pi already sits behind a trait or one child process:

| Pi dependency | Where | Android replacement |
| --- | --- | --- |
| MPV as a child process, driven over its JSON IPC socket | `player/mpv` | libmpv inside the app (the library mpv-android builds), with `input-ipc-server` set, so `MpvPlayer` connects to the same socket instead of starting a process |
| `/dev/input` read with `poll(2)` | `input/evdev.rs` | Key events from the Activity, passed to Rust over JNI into a new `Input` implementation; the run loop's `Wake` is signalled the same way |
| ffprobe for clip durations | `clips/probe.rs` | Commercials and trailers come from Jellyfin, which supplies their lengths ([clip pools from Jellyfin](2026-12-06-jellyfin-clip-pools.md)). The small local pools keep their lengths in the copied probe cache; a new or changed local clip needs libmpv's `duration` or `MediaMetadataRetriever` over JNI |
| streamlink for live channels | `live/` | No Python on Android. Either resolve Twitch's HLS playlist in Rust (an access token from Twitch's GQL API, then the usher URL) or run streamlink on a server and point the channel at its HTTP output |
| `timedatectl` and the timesyncd file | `run/clock.rs` | Trust the clock: Android sets it from the network before apps start. Same as `SURFCULT_CLOCK_TRUSTED=1` |
| ALSA HDMI audio device | `SURFCULT_AUDIO_DEVICE` | MPV's `audiotrack` output, the Android default |
| `XDG_RUNTIME_DIR`, config and database paths | `run/` | The app's private files directory |

The tuner, the schedule, the store, the Jellyfin sync, the painted overlays and the web admin need no changes.

## Proposed shape

One APK with two parts:

1. **A Kotlin shell**, as small as possible: a fullscreen Activity with a `SurfaceView` for MPV, a Leanback launcher entry and banner, key handling, and a foreground service so the TV keeps its state when the screen saver starts. It loads libmpv and `libsurfcult.so`.
2. **The Rust crate built as a `cdylib`** with a few JNI functions: start (paths, settings), key pressed, stop. Start runs the existing run loop on its own thread with the Android implementations above. The binary target stays for the Pi.

Why libmpv instead of ExoPlayer (Media3): the look of surfcult depends on MPV features. The static and stand-by card are `lavfi` sources, the CRT and glitch effects are GLSL shaders, and the banner, guide and menu are `overlay-add` bitmaps. ExoPlayer has none of these, so the `Player` adapter would become a rewrite of the screen. With libmpv, `MpvPlayer` keeps its IPC code and loses only the process start. One cost: shaders and `lavfi` filters need decoded frames in GPU memory, so hardware decoding must use `mediacodec-copy`, not `mediacodec`. That is slower and must be measured on the target box.

### Configuration on the TV

The config file and secrets cannot be edited over SSH on a stock Android TV. First run shows a setup screen with the Jellyfin address and an address for the web admin. The admin (already in `server/`) binds to the LAN so `channels.toml` and settings are edited from a phone or laptop. The API key is kept in the app's private storage.

Local clip pools (ads, idents, filler) move to the app's external files directory, filled over `adb push` or uploaded through the web admin. Jellyfin programs need nothing new.

## Plan

Each step ends in something that runs on a device.

1. **Player spike.** Done for synthetic video, the static and the stand-by card (above). Left: a real Jellyfin episode.
2. **Rust in the app.** Done; see [The app](#the-app-2026-12-06). Left: probing new local clips without ffprobe.
3. **Live channels.** Choose between Twitch resolved in Rust and a remote streamlink. The ad-break card ([#136](https://github.com/subculture-collective/surfcult/pull/136)) reads streamlink's log today, so the Rust resolver would need its own ad detection from the playlist's ad markers.
4. **Setup and packaging.** First-run screen, foreground service, launcher banner, signed release APK built in CI next to the aarch64 Pi binary.

## Open questions

- Does the Android TV app replace the Pi, or run next to it? Two TVs would want one schedule store and one web admin, which is a bigger change than this port.
- Is sideloading enough, or does it need a store listing? A store listing brings review rules about background work and the LAN server.

## Data copied to the TV, 2026-12-06

The Pi's `channels.toml` and a snapshot of its database (taken with SQLite's backup call while surfcult ran, `integrity_check` ok) are in the app's private files directory. The small clip pools (16 MB) are in `/sdcard/Android/data/tv.subcult.surfcult/files/clips`. Every stored clip path was rewritten from `/home/patrick/surfcult/clips/` to that folder: in the config, `events.media_id` (221,282 rows), `clip_probes.path` (1,955), `playback_history.media_id` (5,079) and `substitutions.replacement_id` (77). The 90s commercials and the trailers were not copied; they will come from Jellyfin's Interstitials library. Uninstalling the app deletes all of it.

## The app, 2026-12-06

`android/app/` is the app and `android/jni/` its native library, `libsurfcult_android.so`, a crate of its own so the Pi build and CI do not build it. `android/app/build.sh` builds both on Kvant (cargo-ndk, `armeabi-v7a`, API 26) and packs them with the release's libmpv and the `lavfi` FFmpeg. It is Java rather than Kotlin, built without Gradle, like the spike.

- **Start.** The activity sets MPV's options (those of the spike, plus `profile=fast` and `prefetch-playlist=yes`), starts libmpv with its IPC socket at `files/run/mpv.sock` (mode 700), and once the surface exists calls `Native.run()` on a thread. That runs `run::app::run_android`: the same loop as `surfcult run`, with `MpvConfig::join_running`, so `MpvPlayer` connects to the app's MPV instead of starting one, and after a lost connection connects again. A crash of libmpv ends the whole app, so there is nothing to restart.
- **Settings.** The config and database are `files/channels.toml` and `files/surfcult.db`. The activity sets `SURFCULT_FILES_DIR` and the `KEY=VALUE` lines of `files/surfcult.env` as environment variables before the run starts; on the Fire TV that file names the Jellyfin address and `SURFCULT_JELLYFIN_API_KEY_FILE=files/jellyfin.key`. The clock is trusted.
- **Keys.** The activity sends each press (not releases or repeats) to `Native.key` as its scan code, or for a key without one the Linux code of its Android key code; `QueueInput` maps it with the config's `KeyMap`. Volume, mute and Home stay with Android. `KEY_KPENTER` is now an `info` default.
- **Logs.** The library points stderr at logcat, tag `surfcult`.
- **Leaving.** Leaving the app stops the run loop and ends the process, so a hidden TV makes no sound. Opening the app starts again.

Checked on the Fire TV with the Pi's config and a copy of its database: Jellyfin episodes and movies play with the CRT shader, channel up and down, the guide and Back work from injected keys, the library sync stores 41,101 items, and the small local clip pools play from the copied probe cache.

Not done yet:

- **New local clips.** Android has no ffprobe, so a local clip that is not in the probe cache is skipped. The copied files had new modification times and all missed the cache until their times were set back to the Pi's (`touch -m -d` with the Pi's nanosecond times).
- **Live channels.** No streamlink (step 3).
- **The web admin.** Off unless `SURFCULT_API_ADDR` and a token are set in `surfcult.env`; not tried.
- **Copying files in.** `adb exec-in` cut a 21 KB file at 20,479 bytes. Push to `/data/local/tmp` and copy with `run-as` instead.
