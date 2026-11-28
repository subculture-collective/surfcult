//! Pins the schedules themselves. Each scenario runs a month of resumed
//! `extend`s, a `regenerate` after the pools and the config change and a
//! `reschedule` after items leave, and fingerprints every result and every
//! stored event. Stored schedules resume from history, so a change that
//! alters a draw changes what airs: these numbers change only when the
//! schedule rules are meant to change.

use super::*;
use crate::config::{Between, SignOff};

const HOUR: i64 = 60 * MINUTE;

/// FNV-1a, written out here so the fingerprints depend on nothing that may
/// change between Rust versions.
struct Fingerprint(u64);

impl Fingerprint {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, text: &str) {
        for byte in text.bytes().chain([0]) {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }

    fn event(&mut self, event: &Event) {
        self.add(&format!(
            "{} {} {} {} {} {:?}",
            event.start_ms,
            event.end_ms,
            event.media_id,
            event.media_offset_ms,
            event.media_duration_ms,
            event.kind
        ));
    }
}

/// `n` items named `prefix0`, `prefix1`, ... with runtimes from `base_s` in
/// uneven steps up to `spread_s` more. With `chapters` every third item has
/// chapter marks, about every eight minutes.
fn varied(prefix: &str, n: usize, base_s: u64, spread_s: u64, chapters: bool) -> Vec<MediaItem> {
    (0..n)
        .map(|i| {
            let runtime_s = base_s + (i as u64 * 7_919) % spread_s.max(1);
            let mut item = MediaItem::new(
                format!("{prefix}{i}"),
                format!("{prefix}{i}"),
                MediaKind::Episode,
                runtime_s * 1000,
            );
            if chapters && i % 3 == 0 {
                item.chapters = (0..runtime_s / 470)
                    .map(|c| Chapter {
                        start_ms: c * 470_000 + (i as u64 % 90) * 1000,
                        name: None,
                    })
                    .collect();
            }
            item
        })
        .collect()
}

/// Many clips of uneven lengths, so the draws have choices to make.
fn many(prefix: &str, n: usize, base_s: u64) -> Vec<Clip> {
    (0..n)
        .map(|i| clip(&format!("{prefix}{i}"), base_s + (i as u64 * 13) % 41))
        .collect()
}

fn interstitials() -> Vec<ClipPool> {
    let pool = |name: &str, clips| ClipPool::new(name, "/clips", clips, Vec::new());
    let mut trailers = many("trailer", 5, 50);
    // One clip that is also a commercial, so an airing counts in both pools.
    trailers.push(clip("ad3", 54));
    vec![
        pool("ads", many("ad", 14, 15)),
        pool("trailers", trailers),
        pool("open", many("open", 3, 5)),
        pool("close", many("close", 3, 6)),
        pool("bumps", many("bump", 7, 4)),
        pool("idents", many("ident", 4, 8)),
        pool(
            "filler",
            vec![clip("slate", 90), clip("loop", 155), clip("bars", 47)],
        ),
        pool("anthem", vec![clip("anthem", 121)]),
    ]
}

fn used(name: &str, kind: ClipKind, rotation: Rotation, repeat_minutes: Option<u64>) -> PoolUse {
    PoolUse {
        name: name.into(),
        kind,
        rotation,
        repeat_after: repeat_minutes.map(|m| Duration::from_secs(m * 60)),
    }
}

fn rich_breaks(rotation: Rotation, repeat_minutes: Option<u64>, pad: bool) -> Breaks {
    Breaks {
        every: Duration::from_secs(9 * 60),
        length: Duration::from_secs(150),
        fill: Interlude {
            pools: vec![
                WeightedPool {
                    pool: used("ads", ClipKind::Commercial, rotation, repeat_minutes),
                    weight: 3,
                },
                WeightedPool {
                    pool: used("trailers", ClipKind::Trailer, Rotation::Order, None),
                    weight: 1,
                },
            ],
            open: Some(used("open", ClipKind::Bump, rotation, None)),
            close: Some(used("close", ClipKind::Bump, Rotation::Order, None)),
        },
        pad: pad.then(|| "idents".into()),
    }
}

fn bumps(length_s: Option<u64>, rotation: Rotation) -> Between {
    Between {
        length: length_s.map(Duration::from_secs),
        fill: Interlude {
            pools: vec![WeightedPool {
                pool: used("bumps", ClipKind::Bump, rotation, Some(7)),
                weight: 1,
            }],
            open: None,
            close: None,
        },
    }
}

fn sign_off_at(at_minute: u16, until_minute: u16) -> SignOff {
    SignOff {
        at_minute,
        until_minute,
        pool: "anthem".into(),
        clip: None,
    }
}

/// One channel and what its sources hold.
struct Scenario {
    name: &'static str,
    channel: Channel,
    pools: Vec<(Source, Vec<MediaItem>)>,
    /// What the channel becomes at the config change.
    changed: Channel,
}

fn fixed(
    name: &'static str,
    mode: Mode,
    items: Vec<MediaItem>,
    set: impl Fn(&mut Channel),
) -> Scenario {
    let mut channel = channel(3, mode);
    set(&mut channel);
    Scenario {
        name,
        changed: channel.clone(),
        pools: vec![(Source::JellyfinLibrary("All".into()), items)],
        channel,
    }
}

fn weighted_sources() -> Vec<WeightedSource> {
    vec![
        weighted(tag("sitcoms"), 6),
        weighted(tag("films"), 1),
        // Rarely picked, so its cooling items lie far back in the history.
        weighted(tag("specials"), 1),
    ]
}

fn tag_pools() -> Vec<(Source, Vec<MediaItem>)> {
    let sitcoms = varied("sitcom", 40, 1_250, 200, true);
    let mut specials = varied("special", 30, 2_500, 900, false);
    // Items two sources share cool down in both.
    specials.extend_from_slice(&sitcoms[..3]);
    vec![
        (tag("sitcoms"), sitcoms),
        (tag("films"), varied("film", 25, 5_000, 2_400, true)),
        (tag("specials"), specials),
        (tag("drama"), varied("drama", 30, 2_600, 300, true)),
        (tag("cartoons"), varied("toon", 22, 600, 800, false)),
        (tag("late"), varied("late", 12, 1_700, 1_000, false)),
    ]
}

fn blocks_scenario(name: &'static str, signs_off: bool) -> Scenario {
    let mut channel = channel(3, Mode::Sequential);
    channel.filler = Some("filler".into());
    channel.breaks = Some(rich_breaks(Rotation::Order, Some(25), true));
    channel.between = Some(bumps(None, Rotation::Order));
    let cartoons = block(
        &[Day::Sat, Day::Sun],
        (6, 0),
        (12, 0),
        "cartoons",
        Mode::Shuffle,
    );
    let drama = block(
        &[Day::Mon, Day::Wed, Day::Fri],
        (18, 30),
        (23, 0),
        "drama",
        Mode::Sequential,
    );
    let mut evening = block(
        &[Day::Tue, Day::Thu, Day::Sat],
        (17, 0),
        (22, 0),
        "sitcoms",
        Mode::Weighted,
    );
    evening.sources = weighted_sources();
    let default = Lineup {
        sources: vec![WeightedSource::new(tag("films"))],
        mode: Mode::Shuffle,
    };
    channel.plan = Plan::Blocks {
        blocks: vec![cartoons.clone(), drama.clone(), evening.clone()],
        default: Some(default.clone()),
    };
    if signs_off {
        channel.sign_off = Some(sign_off_at(22 * 60 + 40, 5 * 60 + 30));
    }
    // A new block whose pool has never played makes `extend` read the whole
    // history.
    let late = block(&[Day::Sun], (13, 0), (15, 0), "late", Mode::Sequential);
    let mut changed = channel.clone();
    changed.plan = Plan::Blocks {
        blocks: vec![cartoons, drama, evening, late],
        default: Some(default),
    };
    Scenario {
        name,
        channel,
        changed,
        pools: tag_pools(),
    }
}

fn scenarios() -> Vec<Scenario> {
    let mut weighted_lineup = fixed("weighted", Mode::Weighted, Vec::new(), |channel| {
        channel.plan = Plan::Fixed {
            sources: weighted_sources(),
            mode: Mode::Weighted,
        };
        channel.breaks = Some(rich_breaks(Rotation::Shuffle, None, false));
        channel.filler = Some("filler".into());
    });
    weighted_lineup.pools = tag_pools();

    let mut songs = varied("song", 900, 150, 170, false);
    for song in &mut songs {
        song.kind = MediaKind::Song;
    }
    // A song with no runtime and one listed twice.
    songs[17].runtime_ms = 0;
    songs.push(songs[3].clone());

    vec![
        fixed(
            "sequential",
            Mode::Sequential,
            varied("seq", 35, 1_300, 1_500, true),
            |channel| {
                channel.breaks = Some(rich_breaks(Rotation::Order, Some(18), true));
                channel.between = Some(bumps(Some(45), Rotation::Shuffle));
                channel.filler = Some("filler".into());
            },
        ),
        fixed(
            "shuffle on a grid",
            Mode::Shuffle,
            varied("shuf", 60, 900, 2_700, true),
            |channel| {
                channel.grid = Some(Duration::from_secs(30 * 60));
                channel.breaks = Some(rich_breaks(Rotation::Shuffle, Some(40), true));
                channel.filler = Some("filler".into());
            },
        ),
        weighted_lineup,
        blocks_scenario("blocks", false),
        fixed(
            "shuffle with a sign-off",
            Mode::Shuffle,
            varied("night", 50, 1_200, 6_000, true),
            |channel| {
                channel.breaks = Some(rich_breaks(Rotation::Shuffle, Some(30), true));
                channel.between = Some(bumps(Some(40), Rotation::Order));
                channel.filler = Some("filler".into());
                channel.sign_off = Some(sign_off_at(23 * 60, 6 * 60));
            },
        ),
        fixed(
            "sequential on a grid with a sign-off",
            Mode::Sequential,
            varied("grid", 23, 1_100, 5_400, true),
            |channel| {
                channel.grid = Some(Duration::from_secs(30 * 60));
                channel.breaks = Some(rich_breaks(Rotation::Order, Some(55), false));
                channel.between = Some(bumps(None, Rotation::Order));
                channel.filler = Some("filler".into());
                channel.sign_off = Some(sign_off_at(60 + 10, 7 * 60));
            },
        ),
        fixed(
            "sign-off without filler",
            Mode::Shuffle,
            varied("bare", 18, 2_000, 5_000, false),
            |channel| {
                channel.grid = Some(Duration::from_secs(15 * 60));
                channel.breaks = Some(rich_breaks(Rotation::Order, None, false));
                channel.sign_off = Some(sign_off_at(23 * 60 + 45, 4 * 60));
            },
        ),
        blocks_scenario("blocks with a sign-off", true),
        fixed("music", Mode::Shuffle, songs.clone(), |_| {}),
        fixed("music with a sign-off", Mode::Shuffle, songs, |channel| {
            channel.sign_off = Some(sign_off_at(2 * 60, 6 * 60));
        }),
    ]
}

/// `pools` after a library change: every ninth item gone, every seventh
/// longer and a few new ones.
fn changed_pools(pools: &[(Source, Vec<MediaItem>)]) -> Vec<(Source, Vec<MediaItem>)> {
    pools
        .iter()
        .enumerate()
        .map(|(p, (source, items))| {
            let mut changed: Vec<MediaItem> = items
                .iter()
                .enumerate()
                .filter(|(i, _)| i % 9 != 4)
                .map(|(i, item)| {
                    let mut item = item.clone();
                    if i % 7 == 2 && item.runtime_ms > 0 {
                        item.runtime_ms += 95_000;
                    }
                    item
                })
                .collect();
            let like = items[0].clone();
            changed.extend((0..4).map(|n| MediaItem {
                id: MediaId::new(format!("new{p}-{n}")),
                chapters: Vec::new(),
                ..like.clone()
            }));
            (source.clone(), changed)
        })
        .collect()
}

/// The stored events and the fingerprint of everything `scenario` produced.
fn run(scenario: &Scenario) -> (usize, u64) {
    let Scenario {
        channel,
        pools,
        changed,
        ..
    } = scenario;
    let clips = interstitials();
    let start = at(2026, 10, 20, 12, 0);
    let mut store = setup();
    let mut print = Fingerprint::new();

    // A month of upkeep at uneven steps, through the clock change on
    // November 1, with one gap longer than the horizon.
    for offset in [
        0,
        13 * MINUTE,
        HOUR + 7 * MINUTE,
        2 * DAY + 7 * MINUTE,
        5 * DAY,
        5 * DAY + 5 * HOUR,
        9 * DAY + 17 * MINUTE,
        12 * DAY + 3 * HOUR,
        22 * DAY + 11 * MINUTE,
        24 * DAY,
        31 * DAY + 41 * MINUTE,
    ] {
        let result = extend(
            &mut store,
            channel,
            pools,
            &clips,
            CHICAGO,
            start + offset,
            true,
        )
        .unwrap();
        print.add(&format!("{result:?}"));
    }

    let later = changed_pools(pools);
    let now = start + 32 * DAY + 3 * HOUR;
    let result = regenerate(&mut store, changed, &later, &clips, CHICAGO, now, true).unwrap();
    print.add(&format!("{result:?}"));
    for offset in [DAY, 3 * DAY + 29 * MINUTE] {
        let result = extend(
            &mut store,
            changed,
            &later,
            &clips,
            CHICAGO,
            now + offset,
            true,
        )
        .unwrap();
        print.add(&format!("{result:?}"));
    }

    // Some of the items the coming week plays leave the library, and others
    // change length.
    let now = now + 4 * DAY;
    let coming = store.events_between(3, now + HOUR, now + 5 * DAY).unwrap();
    let mut scheduled: Vec<MediaId> = coming
        .iter()
        .filter(|event| event.kind == EventKind::Program)
        .map(|event| event.media_id.clone())
        .collect();
    scheduled.sort();
    scheduled.dedup();
    let changes = LibraryChanges {
        renamed: Vec::new(),
        resized: scheduled.iter().skip(1).step_by(5).cloned().collect(),
        vanished: scheduled.iter().step_by(4).cloned().collect(),
    };
    let remaining: Vec<(Source, Vec<MediaItem>)> = later
        .iter()
        .map(|(source, items)| {
            let items = items
                .iter()
                .filter(|item| !changes.vanished.contains(&item.id))
                .map(|item| {
                    let mut item = item.clone();
                    if changes.resized.contains(&item.id) && item.runtime_ms > 0 {
                        item.runtime_ms += 33_000;
                    }
                    item
                })
                .collect();
            (source.clone(), items)
        })
        .collect();
    let result = reschedule(
        &mut store, changed, &remaining, &clips, CHICAGO, now, &changes,
    )
    .unwrap();
    print.add(&format!("{result:?}"));
    let substitutions = store.substitutions(3).unwrap();
    print.add(&format!("{substitutions:?}"));

    let events = all_events(&store);
    for event in &events {
        print.event(event);
    }
    (events.len(), print.0)
}

#[test]
fn every_modes_schedule_is_unchanged() {
    let actual: Vec<(&str, usize, u64)> = scenarios()
        .iter()
        .map(|scenario| {
            let (events, fingerprint) = run(scenario);
            (scenario.name, events, fingerprint)
        })
        .collect();

    let expected: &[(&str, usize, u64)] = &[
        ("sequential", 34880, 0xff1e_a294_4109_4863),
        ("shuffle on a grid", 37732, 0x4ff7_60fe_f92b_527a),
        ("weighted", 31849, 0x2a75_08ee_4f8e_6852),
        ("blocks", 33192, 0x64ad_bae9_df7b_17f0),
        ("shuffle with a sign-off", 24604, 0xafde_f582_bb38_f561),
        (
            "sequential on a grid with a sign-off",
            25990,
            0xaee8_e691_3f94_b177,
        ),
        ("sign-off without filler", 24631, 0xe503_b994_4aaf_12f8),
        ("blocks with a sign-off", 23796, 0x4593_f578_7585_5e9a),
        ("music", 14541, 0x6166_c9ed_3e44_d6f8),
        ("music with a sign-off", 12142, 0x6c1f_7468_cb03_298a),
    ];
    assert_eq!(actual, expected, "{actual:#x?}");
}
