//! `surfcult run`: the TV on the Pi. Builds everything [`Tv`] needs from
//! the environment and runs its loop until a quit key or a signal.
//!
//! Startup order:
//!
//! 1. load `channels.toml` and open the store read-write (migrating it),
//!    with its small writes [deferred](Store::defer_busy_writes) while the
//!    upkeep thread holds the lock;
//! 2. list the clip pools, taking durations from the store's probe cache
//!    and probing new or changed files on two background threads, and give
//!    the Jellyfin pools the clips the last sync stored;
//! 3. read the Jellyfin settings from the environment and start the sync
//!    worker, which fetches the library and the Jellyfin pools' folders at
//!    once and then every `SURFCULT_SYNC_MINUTES` (15);
//! 4. start the schedule upkeep thread (`UpkeepThread`) with a second
//!    connection to the database; it writes each fetched library and keeps
//!    the schedules;
//! 5. start MPV with its runtime directory in `$XDG_RUNTIME_DIR/surfcult`
//!    (or `/run/user/<uid>/surfcult`), mode 700;
//! 6. show the stand-by card, ask the upkeep thread for an upkeep and tune
//!    the lowest channel without waiting for it;
//! 7. loop: [`Tv::step`], at least every 20 ms and at once for a key press
//!    or a web admin request.
//!
//! SIGINT, SIGTERM and SIGHUP set a flag the loop checks, so a Ctrl-C, a
//! closed SSH session or `systemctl stop` stops the transcodes and MPV
//! before surfcult exits. MPV is in the same process group and cgroup, so
//! it receives the same signal and may exit first; that is harmless.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::upkeep::UpkeepThread;
use super::{DEFAULT_STREAMLINK, JellyfinCovers, Settings, Tv, clock_trusted, jellyfin_streams};
use crate::clips::{ClipLibrary, FfprobeProber, jellyfin_folders};
use crate::config::{Config, Offline, Plan};
use crate::input::{self, EvdevInput, Input, KeyMap, QueueInput, Wake};
use crate::jellyfin::{ApiKey, JellyfinClient, JellyfinConfig, SyncWorker};
use crate::live::{STATUS_EVERY, StatusWorker, StreamlinkFeeds, VodWorker};
use crate::paint::Crt;
use crate::player::mpv::{MpvConfig, MpvPlayer};
use crate::server::{self, Control, ServerSettings, TvStatus};
use crate::store::Store;

/// The Jellyfin server's address.
pub const URL_ENV: &str = "SURFCULT_JELLYFIN_URL";
/// Minutes between two library syncs.
pub const SYNC_ENV: &str = "SURFCULT_SYNC_MINUTES";
/// Seconds the banner stays up.
pub const BANNER_ENV: &str = "SURFCULT_BANNER_SECONDS";
/// The CRT pass on the interface: `heavy` (the default), `light` or `off`.
pub const CRT_ENV: &str = "SURFCULT_CRT";
/// The environment variable that names MPV's audio device, such as
/// `alsa/plughw:CARD=vc4hdmi1,DEV=0`. The default is the first HDMI port.
pub const AUDIO_DEVICE_ENV: &str = "SURFCULT_AUDIO_DEVICE";
/// The streamlink live channels run, when not `streamlink` on `PATH`.
pub const STREAMLINK_ENV: &str = "SURFCULT_STREAMLINK";

const DEFAULT_SYNC_MINUTES: u64 = 15;

/// How many ffprobe processes run at once. Two leave the Pi's other cores
/// to MPV.
const PROBE_WORKERS: usize = 2;

/// The longest from the start of one step to the next. A key press or a web
/// admin request starts the next one sooner. The stand-by card's glitch
/// needs a poll at least every 50 ms.
const TICK: Duration = Duration::from_millis(20);

/// Runs the TV with the config at `config_path` and the database at
/// `db_path` until a quit key, SIGINT or SIGTERM.
pub fn run(config_path: &Path, db_path: &Path) -> Result<(), String> {
    let mut mpv = MpvConfig::new(runtime_dir()?);
    if let Some(device) = std::env::var(AUDIO_DEVICE_ENV)
        .ok()
        .filter(|device| !device.trim().is_empty())
    {
        // A later flag wins over the default in `PI_OUTPUT_ARGS`.
        mpv.output_args
            .push(format!("--audio-device={}", device.trim()));
    }
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register(signal, stop.clone())
            .map_err(|e| format!("cannot handle signal {signal}: {e}"))?;
    }
    let remote = |keys: KeyMap, wake: Wake| {
        let mut remote = EvdevInput::new(keys);
        remote.set_wake(wake);
        remote
    };
    run_tv(config_path, db_path, mpv, remote, clock_trusted, &stop)
}

/// Runs the TV in the Android app until `stop` is set or a quit key. The
/// config is `channels.toml` and the database `surfcult.db` in `files_dir`,
/// the app's private files directory. The app runs libmpv with its IPC
/// socket at `files_dir/run/mpv.sock`, which the player joins. Keys arrive
/// on `codes` as Linux key codes. Android sets the clock from the network
/// before apps start, so it is trusted.
pub fn run_android(
    files_dir: &Path,
    codes: std::sync::mpsc::Receiver<u16>,
    stop: &AtomicBool,
) -> Result<(), String> {
    let mpv = MpvConfig {
        join_running: true,
        ..MpvConfig::new(files_dir.join("run"))
    };
    let remote = |keys: KeyMap, _wake: Wake| QueueInput::new(keys, codes);
    run_tv(
        &files_dir.join("channels.toml"),
        &files_dir.join("surfcult.db"),
        mpv,
        remote,
        || true,
        stop,
    )
}

/// Runs the TV until `stop` is set or a quit key, with MPV as `mpv` says
/// and the keys of the input `remote` makes from the config's key map. The
/// [`Wake`] it is given ends its wait for a web admin request.
fn run_tv<I: Input + 'static>(
    config_path: &Path,
    db_path: &Path,
    mpv: MpvConfig,
    remote: impl FnOnce(KeyMap, Wake) -> I,
    clock: fn() -> bool,
    stop: &AtomicBool,
) -> Result<(), String> {
    let config = Config::load(config_path)
        .map_err(|e| format!("{}: invalid\n{e}", config_path.display()))?;
    let open = || Store::open(db_path).map_err(|e| format!("{}: {e}", db_path.display()));
    let mut store = open()?;
    store
        .defer_busy_writes()
        .map_err(|e| format!("{}: {e}", db_path.display()))?;
    let jellyfin = jellyfin_config()?;
    let settings = settings()?;
    let sync_every = sync_every()?;

    let known = store.clip_probes().unwrap_or_else(|e| {
        eprintln!("surfcult: {e}; probing every clip again");
        Vec::new()
    });
    let mut clips = ClipLibrary::start(&config.pools, FfprobeProber::new(), known, PROBE_WORKERS);
    let folders = jellyfin_folders(&config.pools);
    if !folders.is_empty() {
        match store.jellyfin_clips() {
            Ok(synced) => clips.set_jellyfin(synced),
            Err(e) => eprintln!("surfcult: {e}; the Jellyfin pools wait for the next sync"),
        }
    }

    let client = JellyfinClient::new(jellyfin.clone()).with_clip_folders(folders);
    let worker = SyncWorker::spawn(client, sync_every)
        .map_err(|e| format!("cannot start the sync thread: {e}"))?;
    let upkeep = UpkeepThread::spawn(open()?, &config, Some(worker), Box::new(clock))
        .map_err(|e| format!("cannot start the schedule upkeep thread: {e}"))?;
    let covers = JellyfinCovers::spawn(JellyfinClient::new(jellyfin.clone()))
        .map_err(|e| format!("cannot start the cover thread: {e}"))?;
    let streams = jellyfin_streams(&jellyfin)
        .map_err(|e| format!("cannot start the stream lookup threads: {e}"))?;
    let player = MpvPlayer::start(mpv.with_display(&config.display))
        .map_err(|e| e.to_string())?
        .with_jellyfin(&jellyfin.base_url, jellyfin.key.authorization_header());

    let (commands, admin_commands) = std::sync::mpsc::channel();
    let status = Arc::new(Mutex::new(TvStatus {
        channel: None,
        crt: settings.crt,
    }));
    start_admin(
        &config,
        db_path,
        Control::new(commands, status.clone(), config_path.to_path_buf()),
    );

    // A request ends the loop's wait, as a key press does.
    let (admin_commands, wake) = input::relay(admin_commands)
        .map_err(|e| format!("cannot start the web admin's wake thread: {e}"))?;
    let remote = remote(config.keys.clone(), wake);
    let live_channels: Vec<(u32, String)> = config
        .channels
        .iter()
        .filter_map(|c| match &c.plan {
            Plan::Live { url, .. } => Some((c.number, url.clone())),
            _ => None,
        })
        .collect();
    let plays_vods = config.channels.iter().any(|c| {
        matches!(
            c.plan,
            Plan::Live {
                offline: Offline::Vods,
                ..
            }
        )
    });
    let mut tv = Tv::new(
        config,
        player,
        remote,
        clips,
        Box::new(streams),
        Box::new(clock),
        settings,
    );
    tv.set_covers(Box::new(covers));
    tv.set_upkeep(Box::new(upkeep));
    let streamlink = std::env::var(STREAMLINK_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_STREAMLINK.to_string());
    tv.set_feeds(Box::new(StreamlinkFeeds::new(streamlink.clone())));
    if plays_vods {
        tv.set_vods(Box::new(VodWorker::start(streamlink.clone())));
    }
    if !live_channels.is_empty() {
        tv.set_statuses(Box::new(StatusWorker::start(
            streamlink,
            live_channels,
            STATUS_EVERY,
        )));
    }
    tv.start(now_ms(), &mut store);
    while !stop.load(Ordering::Relaxed) && !tv.quit_requested() {
        let next_tick = Instant::now() + TICK;
        let now = now_ms();
        for command in admin_commands.try_iter() {
            tv.admin(command, now, &mut store);
        }
        tv.step(now, &mut store);
        *status.lock().unwrap_or_else(PoisonError::into_inner) = TvStatus {
            channel: tv.channel(),
            crt: tv.crt(),
        };
        // Wait to the next tick, not a whole tick after the step, so the
        // steps stay a tick apart. A key press ends the wait. After a step
        // longer than a tick the loop starts again at once.
        tv.input_mut()
            .wait(next_tick.saturating_duration_since(Instant::now()));
    }
    eprintln!("surfcult: stopping");
    tv.shut_down();
    Ok(())
}

/// Starts the web admin on its own thread, on the address and with the
/// token of `surfcult serve` (`SURFCULT_API_ADDR`, `SURFCULT_API_TOKEN`), with
/// its own read-only connection to the database and `control` to the TV. A
/// problem is logged and the TV goes on without the admin; a token file that
/// cannot be read keeps the admin off rather than open.
fn start_admin(config: &Config, db_path: &Path, control: Control) {
    let settings = match ServerSettings::from_env() {
        Ok(settings) => settings,
        Err(e) => {
            eprintln!("surfcult: the web admin is off: {e}");
            return;
        }
    };
    let store = match Store::open_read_only(db_path) {
        Ok(store) => store,
        Err(e) => {
            eprintln!("surfcult: the web admin is off: {}: {e}", db_path.display());
            return;
        }
    };
    let config = config.clone();
    let spawned = std::thread::Builder::new()
        .name("surfcult-admin".into())
        .spawn(move || {
            // Axum's accept loop sleeps after an accept error, so the timer
            // must be on as well as IO.
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => return eprintln!("surfcult: the web admin is off: {e}"),
            };
            runtime.block_on(async {
                let listener = match tokio::net::TcpListener::bind(settings.addr).await {
                    Ok(listener) => listener,
                    Err(e) => {
                        return eprintln!("surfcult: the web admin is off: {}: {e}", settings.addr);
                    }
                };
                if let Ok(addr) = listener.local_addr() {
                    eprintln!("surfcult: the web admin is on http://{addr}");
                }
                if let Err(e) =
                    server::serve_with_control(listener, settings.token, config, store, control)
                        .await
                {
                    eprintln!("surfcult: the web admin stopped: {e}");
                }
            });
        });
    if let Err(e) = spawned {
        eprintln!("surfcult: the web admin is off: cannot start its thread: {e}");
    }
}

/// The system clock in Unix epoch milliseconds.
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn jellyfin_config() -> Result<JellyfinConfig, String> {
    let base_url = std::env::var(URL_ENV)
        .ok()
        .map(|url| url.trim().to_string())
        .filter(|url| !url.is_empty())
        .ok_or_else(|| {
            format!(
                "{URL_ENV} is not set; it is the Jellyfin address, such as http://10.0.0.200:8096"
            )
        })?;
    let key = ApiKey::from_env().map_err(|e| e.to_string())?;
    Ok(JellyfinConfig {
        base_url,
        key,
        user_id: JellyfinConfig::user_id_from_env(),
    })
}

fn settings() -> Result<Settings, String> {
    let mut settings = Settings::default();
    if let Some(seconds) = positive_env(BANNER_ENV)? {
        settings.banner_ms = i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX);
    }
    if let Ok(text) = std::env::var(CRT_ENV) {
        settings.crt = Crt::parse(&text)
            .ok_or_else(|| format!("{CRT_ENV} must be heavy, light or off, not {text:?}"))?;
    }
    Ok(settings)
}

fn sync_every() -> Result<Duration, String> {
    let minutes = positive_env(SYNC_ENV)?.unwrap_or(DEFAULT_SYNC_MINUTES);
    Ok(Duration::from_secs(minutes.saturating_mul(60)))
}

/// A whole number above 0 from `name`, if it is set.
fn positive_env(name: &str) -> Result<Option<u64>, String> {
    match std::env::var(name) {
        Err(_) => Ok(None),
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(n) if n > 0 => Ok(Some(n)),
            _ => Err(format!(
                "{name} must be a whole number above 0, not {text:?}"
            )),
        },
    }
}

/// `$XDG_RUNTIME_DIR/surfcult`, or `/run/user/<uid>/surfcult` without it.
/// The player creates it with mode 700.
fn runtime_dir() -> Result<PathBuf, String> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir).join("surfcult"));
    }
    // `/proc/self` belongs to the process's user.
    let uid = std::fs::metadata("/proc/self")
        .map_err(|e| format!("cannot find the user id for the runtime directory: {e}"))?
        .uid();
    Ok(PathBuf::from(format!("/run/user/{uid}/surfcult")))
}
