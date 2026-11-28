//! Schedule upkeep: keeping every channel's schedule filled, away from the
//! run loop.
//!
//! An upkeep resolves each channel's sources into program pools and extends,
//! regenerates or reschedules its stored week ([`schedule::extend`],
//! [`schedule::regenerate`], [`schedule::reschedule`]). For a collection or a
//! music channel's genres that reads thousands of songs, and each channel's
//! week is a write; with the library write of a sync, this froze the remote
//! for hundreds of milliseconds to seconds. So it runs behind the [`Upkeep`]
//! seam, which the loop talks to only in messages:
//!
//! - [`Job`]s go to it: list the clip pool directories, store clip probe
//!   results, follow a written library or a web admin change, and keep the
//!   schedules at a time with a snapshot of the clip pools.
//! - [`Reply`]s come back, taken without waiting: the listing, the channels
//!   whose schedules changed (the loop then has the driver read the store
//!   again), and in production each sync the worker wrote.
//!
//! [`Inline`] does each job on the loop's thread during
//! [`send`](Upkeep::send), with the loop's store, so tests with a virtual
//! clock see an upkeep finish within the call that asked for it.
//! [`UpkeepThread`] does them in order on its own thread, the
//! `surfcult-upkeep` thread, with its own writable connection to the
//! database; it also owns the [`SyncWorker`] and writes each library it
//! fetched, so the loop never writes the library either.
//!
//! Choices worth knowing:
//!
//! - The loop decides when an upkeep is due, from the `now_ms` it is given,
//!   and an upkeep works at the time in its job. A job that waited behind a
//!   long library write uses a time a few seconds old, which only moves the
//!   freeze or the horizon by as much.
//! - An upkeep is two round trips: [`Job::List`] reads the clip directories
//!   on the upkeep's side, the loop takes the listing into its
//!   [`ClipLibrary`](crate::clips::ClipLibrary) (cheap: no file is read) and
//!   sends [`Job::Keep`] with the pools as they now are. A clip added before
//!   an upkeep is in the schedules it writes, as before.
//! - The upkeep asks whether the clock is trusted itself, before each keep,
//!   so `timedatectl` runs on its thread. An untrusted clock writes nothing;
//!   [`Reply::Kept`] says so and the loop asks again a minute later.
//! - A sync's changes are taken into the upkeep's state when its library is
//!   written, in the same place, so a keep can never pair the new library with
//!   pools or changes from before it.
//! - Dropping an [`UpkeepThread`] is the shutdown message: the thread ends
//!   after the job in progress. If the process exits first, SQLite rolls the
//!   unfinished transaction back.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use chrono_tz::Tz;

use super::app::now_ms;
use crate::clips::{Listing, Pool, PoolDirs, ProbeChanges};
use crate::config::{Channel, Config, Source};
use crate::jellyfin::{JellyfinError, SyncReport, SyncWorker};
use crate::library::{LibraryChanges, MediaItem, resolve_pool};
use crate::schedule::{self, Extended};
use crate::store::Store;

/// A channel's program pools, one per source, as `schedule::extend` takes
/// them.
type Pools = Vec<(Source, Vec<MediaItem>)>;

/// How often the upkeep thread looks for a fetched library when no job
/// comes.
const SYNC_POLL: Duration = Duration::from_secs(1);

/// Work for the upkeep, done in the order sent.
#[derive(Debug)]
pub enum Job {
    /// Read the clip pool directories; answered with [`Reply::Listed`].
    List(PoolDirs),
    /// Store these clip probe results.
    SaveProbes(ProbeChanges),
    /// A sync wrote the library to the store with these changes: resolve the
    /// pools again and follow the changes at the next keep.
    Library(LibraryChanges),
    /// The web admin changed the channels to `channels`; regenerate the
    /// `changed` ones at the next keep.
    Reconfigure {
        channels: Vec<Channel>,
        changed: Vec<u32>,
    },
    /// Fill every schedule at `now_ms`, with `clips` as the clip pools;
    /// answered with [`Reply::Kept`].
    Keep { now_ms: i64, clips: Vec<Pool> },
}

/// What the upkeep did, for the loop.
#[derive(Debug)]
pub enum Reply {
    /// The listing [`Job::List`] asked for.
    Listed(Listing),
    /// A [`Job::Keep`] is done. `changed` lists the channels whose stored
    /// schedule it changed.
    Kept {
        clock_trusted: bool,
        changed: Vec<u32>,
    },
    /// [`UpkeepThread`] applied a sync to the store: written, found
    /// unchanged, or failed. A written library's changes are already in the
    /// upkeep's state.
    Synced(Result<SyncReport, JellyfinError>),
}

/// What an upkeep on the loop's thread works with. An upkeep with its own
/// thread ignores it.
pub struct Here<'a> {
    pub store: &'a mut Store,
    pub clock_trusted: &'a mut dyn FnMut() -> bool,
}

/// Where schedule upkeep runs. See the module documentation.
pub trait Upkeep {
    /// Hands `job` over, without waiting for it unless it runs here.
    fn send(&mut self, job: Job, here: Here<'_>);
    /// The oldest reply not taken yet. Never waits.
    fn poll(&mut self) -> Option<Reply>;
}

/// Upkeep on the caller's thread: each job is done during
/// [`send`](Upkeep::send). For tests.
pub struct Inline {
    schedules: Schedules,
    replies: VecDeque<Reply>,
}

impl Inline {
    pub fn new(config: &Config) -> Self {
        Self {
            schedules: Schedules::new(config),
            replies: VecDeque::new(),
        }
    }
}

impl Upkeep for Inline {
    fn send(&mut self, job: Job, here: Here<'_>) {
        if let Some(reply) = self.schedules.handle(job, here.store, here.clock_trusted) {
            self.replies.push_back(reply);
        }
    }

    fn poll(&mut self) -> Option<Reply> {
        self.replies.pop_front()
    }
}

/// Upkeep on the `surfcult-upkeep` thread. See the module documentation.
pub struct UpkeepThread {
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
    /// Set once the thread is found gone, so that is logged once.
    gone: bool,
}

impl UpkeepThread {
    /// Starts the thread with its own `store`, the channels of `config`,
    /// the sync worker whose libraries it writes, if any, and the clock check
    /// it makes before each keep. Fails only if the operating system cannot
    /// start a thread.
    pub fn spawn(
        mut store: Store,
        config: &Config,
        sync: Option<SyncWorker>,
        mut clock_trusted: Box<dyn FnMut() -> bool + Send>,
    ) -> std::io::Result<Self> {
        let (jobs, job_rx) = mpsc::channel::<Job>();
        let (reply_tx, replies) = mpsc::channel();
        let mut schedules = Schedules::new(config);
        thread::Builder::new()
            .name("surfcult-upkeep".into())
            .spawn(move || {
                loop {
                    match job_rx.recv_timeout(SYNC_POLL) {
                        Ok(job) => {
                            if let Some(reply) =
                                schedules.handle(job, &mut store, &mut *clock_trusted)
                                && reply_tx.send(reply).is_err()
                            {
                                return;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                    let Some(result) = sync.as_ref().and_then(|s| s.apply(&mut store, now_ms()))
                    else {
                        continue;
                    };
                    if let Ok(report) = &result
                        && report.written
                    {
                        schedules.library_written(report.changes.clone());
                    }
                    if reply_tx.send(Reply::Synced(result)).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            jobs,
            replies,
            gone: false,
        })
    }

    fn lost(&mut self) {
        if !self.gone {
            self.gone = true;
            eprintln!("surfcult: the schedule upkeep thread stopped; schedules are no longer kept");
        }
    }
}

impl Upkeep for UpkeepThread {
    fn send(&mut self, job: Job, _here: Here<'_>) {
        if self.jobs.send(job).is_err() {
            self.lost();
        }
    }

    fn poll(&mut self) -> Option<Reply> {
        match self.replies.try_recv() {
            Ok(reply) => Some(reply),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.lost();
                None
            }
        }
    }
}

/// What upkeep remembers between jobs, and the work itself.
struct Schedules {
    channels: Vec<Channel>,
    timezone: Tz,
    /// Library changes from syncs that no schedule has followed yet.
    changes: LibraryChanges,
    /// Channels whose settings the web admin changed and whose schedule has
    /// not been regenerated for it yet.
    reconfigured: BTreeSet<u32>,
    /// The last problem logged for each channel, so it is logged once.
    problems: HashMap<u32, String>,
    clock_logged: bool,
    /// Each channel's program pools, resolved once and kept until a sync
    /// writes a new library or the channel's settings change. A music
    /// channel's genres can hold thousands of songs each.
    pools: HashMap<u32, Pools>,
}

impl Schedules {
    fn new(config: &Config) -> Self {
        Self {
            channels: config.channels.clone(),
            timezone: config.timezone,
            changes: LibraryChanges::default(),
            reconfigured: BTreeSet::new(),
            problems: HashMap::new(),
            clock_logged: false,
            pools: HashMap::new(),
        }
    }

    fn handle(
        &mut self,
        job: Job,
        store: &mut Store,
        clock_trusted: &mut dyn FnMut() -> bool,
    ) -> Option<Reply> {
        match job {
            Job::List(dirs) => return Some(Reply::Listed(dirs.list())),
            Job::SaveProbes(changes) => {
                if let Err(e) = store.save_clip_probes(&changes) {
                    eprintln!("surfcult: cannot store clip durations: {e}");
                }
            }
            Job::Library(changes) => self.library_written(changes),
            Job::Reconfigure { channels, changed } => {
                for n in changed {
                    self.reconfigured.insert(n);
                    self.pools.remove(&n);
                }
                self.channels = channels;
            }
            Job::Keep { now_ms, clips } => {
                let trusted = clock_trusted();
                let changed = self.keep(now_ms, &clips, store, trusted);
                return Some(Reply::Kept {
                    clock_trusted: trusted,
                    changed,
                });
            }
        }
        None
    }

    /// A sync wrote a new library: every pool is resolved again, and
    /// `changes` wait for the next keep.
    fn library_written(&mut self, changes: LibraryChanges) {
        self.pools.clear();
        self.changes.renamed.extend(changes.renamed);
        self.changes.resized.extend(changes.resized);
        self.changes.vanished.extend(changes.vanished);
    }

    /// Extends every channel's schedule. After a sync changed the library, a
    /// channel whose schedule plays an item that changed runtime or left is
    /// regenerated instead ([`schedule::reschedule`]), and a channel the web
    /// admin changed is regenerated ([`schedule::regenerate`]). Does nothing
    /// while the clock is not trusted; the changes wait too. Returns the
    /// channels whose stored schedule changed.
    fn keep(&mut self, now_ms: i64, clips: &[Pool], store: &mut Store, trusted: bool) -> Vec<u32> {
        if !trusted {
            if !self.clock_logged {
                eprintln!(
                    "surfcult: the clock is not synchronized; schedules are not written until it is"
                );
                self.clock_logged = true;
            }
            return Vec::new();
        }
        self.clock_logged = false;
        let changes = std::mem::take(&mut self.changes);
        let mut changed = Vec::new();
        for channel in &self.channels {
            let n = channel.number;
            let pools = match self.pools.entry(n) {
                Entry::Occupied(cached) => &*cached.into_mut(),
                Entry::Vacant(slot) => match resolve_pools(channel, store) {
                    Ok(pools) => &*slot.insert(pools),
                    Err(why) => {
                        if self.problems.get(&n) != Some(&why) {
                            eprintln!("surfcult: {why}; its schedule is not extended");
                            self.problems.insert(n, why);
                        }
                        continue;
                    }
                },
            };
            let tz = self.timezone;
            let result = if self.reconfigured.contains(&n) {
                schedule::regenerate(store, channel, pools, clips, tz, now_ms, true)
            } else if changes.is_empty() {
                schedule::extend(store, channel, pools, clips, tz, now_ms, true)
            } else {
                schedule::reschedule(store, channel, pools, clips, tz, now_ms, &changes)
            };
            match result {
                Ok(Extended::ClockNotTrusted) => {}
                Ok(extended) => {
                    if matches!(extended, Extended::Generated { .. }) {
                        changed.push(n);
                    }
                    self.problems.remove(&n);
                    self.reconfigured.remove(&n);
                }
                Err(e) => {
                    let why = format!("channel {n}: cannot extend the schedule: {e}");
                    if self.problems.get(&n) != Some(&why) {
                        eprintln!("surfcult: {why}");
                        self.problems.insert(n, why);
                    }
                }
            }
        }
        changed
    }
}

/// The program pool of each of `channel`'s sources, or every reason one
/// cannot be resolved, joined.
fn resolve_pools(channel: &Channel, store: &Store) -> Result<Pools, String> {
    let mut pools = Vec::new();
    let mut problems = Vec::new();
    for source in channel.plan.sources() {
        match resolve_pool(channel.number, channel.plays(), source, store) {
            Ok(items) => pools.push((source.clone(), items)),
            Err(e) => problems.push(e.to_string()),
        }
    }
    if problems.is_empty() {
        Ok(pools)
    } else {
        Err(problems.join("; "))
    }
}
