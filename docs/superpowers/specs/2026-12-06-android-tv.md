# Android TV app

Status: proposal, 2026-12-06. Nothing is built. This lifts the "Pi only" scope of the [surfcult design](2026-11-22-surfcult-design.md) for one more target: an app installed on an Android TV device that does what `surfcult run` does on the Pi.

## Goal

Install surfcult from an APK on an Android TV box, open it from the launcher and get the same TV: channels on their schedules, static between channels, the banner, the guide, the menu, the CRT look, live channels and the web admin. The remote's D-pad, OK, Back and channel keys work as they do on the Pi.

Out of scope for the first version: the Play Store, phones and tablets, and running two TVs from one schedule store.

## What we know

Checked on Kvant on 2026-12-06 with NDK r27c and `cargo ndk -P 26 build --release --locked`: the crate builds unchanged for `aarch64-linux-android` and `armv7-linux-androideabi`. rusqlite (bundled SQLite), ureq with rustls, axum, tokio, rustix and tiny-skia all compile. Both ABIs matter, because many Android TV boxes run a 32-bit userspace on 64-bit chips.

Everything that ties surfcult to the Pi already sits behind a trait or one child process:

| Pi dependency | Where | Android replacement |
| --- | --- | --- |
| MPV as a child process, driven over its JSON IPC socket | `player/mpv` | libmpv inside the app (the library mpv-android builds), with `input-ipc-server` set, so `MpvPlayer` connects to the same socket instead of starting a process |
| `/dev/input` read with `poll(2)` | `input/evdev.rs` | Key events from the Activity, passed to Rust over JNI into a new `Input` implementation; the run loop's `Wake` is signalled the same way |
| ffprobe for clip durations | `clips/probe.rs` | Ask libmpv for `duration`, or `MediaMetadataRetriever` over JNI. The probe cache in the store is unchanged |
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

1. **Player spike.** Kotlin Activity with libmpv on a `SurfaceView`, `input-ipc-server` set, `vo=gpu`, `hwdec=mediacodec-copy`. Play a Jellyfin episode with the CRT shader and one overlay, sent over the socket by hand. This answers the largest risk: whether the target box decodes and shades 1080p fast enough.
2. **Rust in the app.** Add a `cdylib` target and the JNI start function. `MpvPlayer::connect` joins an existing MPV instead of starting one; restarting MPV after a crash becomes a request to the Kotlin side. Probe with libmpv. Run the TV with remote input.
3. **Live channels.** Choose between Twitch resolved in Rust and a remote streamlink. The ad-break card ([#136](https://github.com/subculture-collective/surfcult/pull/136)) reads streamlink's log today, so the Rust resolver would need its own ad detection from the playlist's ad markers.
4. **Setup and packaging.** First-run screen, foreground service, launcher banner, signed release APK built in CI next to the aarch64 Pi binary.

## Open questions

- Which device is the target? The hardware decoder and GPU decide whether `mediacodec-copy` plus shaders keeps up.
- Does the Android TV app replace the Pi, or run next to it? Two TVs would want one schedule store and one web admin, which is a bigger change than this port.
- Is sideloading enough, or does it need a store listing? A store listing brings review rules about background work and the LAN server.
