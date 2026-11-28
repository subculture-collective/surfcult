//! Times the schedule's heavy paths on large libraries. It checks nothing;
//! run it by hand, in a release build:
//!
//! ```sh
//! cargo test --release --locked --lib schedule_timings -- --ignored --nocapture
//! ```

use std::time::Instant;

use super::*;
use crate::config::{SignOff, WeightedSource};
use crate::library::{AudioStream, Collection};

/// Runs `work` `times` times and prints the median.
fn time<T>(label: &str, times: usize, mut work: impl FnMut(usize) -> T) {
    let mut taken: Vec<f64> = (0..times)
        .map(|run| {
            let started = Instant::now();
            std::hint::black_box(work(run));
            started.elapsed().as_secs_f64() * 1000.0
        })
        .collect();
    taken.sort_by(f64::total_cmp);
    println!("{label:<58} {:>10.1} ms", taken[times / 2]);
}

fn audio() -> AudioStream {
    AudioStream {
        codec: "flac".into(),
        channels: 2,
        language: None,
    }
}

/// `n` songs with Jellyfin-sized ids, three to five minutes long.
fn songs(n: usize) -> Vec<MediaItem> {
    (0..n)
        .map(|i| MediaItem {
            libraries: vec!["All".into()],
            genres: vec!["Rock".into()],
            artists: vec![format!("Artist {}", i % 900)],
            audio: vec![audio()],
            ..MediaItem::new(
                format!("{i:032x}"),
                format!("Song {i}"),
                MediaKind::Song,
                180_000 + (i as u64 * 7_919) % 120_000,
            )
        })
        .collect()
}

fn episodes(n: usize) -> Vec<MediaItem> {
    (0..n)
        .map(|i| {
            MediaItem::new(
                format!("e{i:031x}"),
                format!("Episode {i}"),
                MediaKind::Episode,
                1_200_000 + (i as u64 * 7_919) % 1_500_000,
            )
        })
        .collect()
}

fn sources(items: &[MediaItem]) -> Vec<(Source, Vec<MediaItem>)> {
    vec![(Source::JellyfinLibrary("All".into()), items.to_vec())]
}

fn timing_clips() -> Vec<ClipPool> {
    let many = |name: &str, n: usize| {
        let clips = (0..n)
            .map(|i| clip(&format!("{name}{i}"), 15 + (i as u64 * 13) % 41))
            .collect();
        ClipPool::new(name, "/clips", clips, Vec::new())
    };
    vec![many("ads", 200), many("filler", 20), many("anthem", 1)]
}

/// Extends `channel` once a week for `weeks` weeks, and returns when the last
/// extend was.
fn history(
    store: &mut Store,
    channel: &Channel,
    pools: &[(Source, Vec<MediaItem>)],
    clips: &[ClipPool],
    start: i64,
    weeks: i64,
) -> i64 {
    for week in 0..weeks {
        let now = start + week * 7 * DAY;
        extend(store, channel, pools, clips, Tz::UTC, now, true).unwrap();
    }
    start + (weeks - 1) * 7 * DAY
}

fn channel_timings(name: &str, channel: &Channel, pools: &[(Source, Vec<MediaItem>)], weeks: i64) {
    let clips = timing_clips();
    let start = at(2026, 6, 1, 12, 0);

    time(&format!("{name}: 7-day extend, empty store"), 3, |_| {
        let mut store = setup();
        extend(&mut store, channel, pools, &clips, Tz::UTC, start, true).unwrap()
    });

    let mut store = setup();
    let now = history(&mut store, channel, pools, &clips, start, weeks);
    time(
        &format!("{name}: upkeep extend by 3 hours, {weeks} weeks stored"),
        7,
        |run| {
            let now = now + (run as i64 + 1) * 180 * MINUTE;
            extend(&mut store, channel, pools, &clips, Tz::UTC, now, true).unwrap()
        },
    );
    let now = now + 7 * 180 * MINUTE;
    time(
        &format!("{name}: regenerate, {weeks} weeks stored"),
        3,
        |_| regenerate(&mut store, channel, pools, &clips, Tz::UTC, now, true).unwrap(),
    );

    // A sync that resized one item in ten and dropped another one in ten.
    let items = &pools[0].1;
    let every_tenth = |from: usize| -> Vec<MediaId> {
        items
            .iter()
            .skip(from)
            .step_by(10)
            .map(|item| item.id.clone())
            .collect()
    };
    let changes = LibraryChanges {
        renamed: Vec::new(),
        resized: every_tenth(3),
        vanished: every_tenth(7),
    };
    time(
        &format!("{name}: reschedule, 10% resized and 10% gone"),
        1,
        |_| reschedule(&mut store, channel, pools, &clips, Tz::UTC, now, &changes).unwrap(),
    );
}

fn library_timings() {
    let entry = |item: MediaItem| LibraryEntry {
        path: Some(format!("/media/{}", item.id)),
        item,
    };
    let mut videos = episodes(3_000);
    for (i, video) in videos.iter_mut().enumerate() {
        video.audio = vec![audio()];
        video.genres = vec!["Comedy".into()];
        video.series = Some(crate::library::SeriesEpisode {
            series_id: MediaId::new(format!("series{}", i / 60)),
            series_name: format!("Series {}", i / 60),
            season: Some(1),
            number: Some(i as u32 % 60),
        });
    }
    let entries: Vec<LibraryEntry> = videos.into_iter().chain(songs(20_000)).map(entry).collect();
    let collections = [Collection {
        name: "Picks".into(),
        members: (0..5)
            .map(|n| MediaId::new(format!("series{}", n * 7)))
            .collect(),
    }];
    let mut store = setup();
    store.replace_library(&entries, &collections, 0).unwrap();
    let source = Source::JellyfinCollection("Picks".into());
    time(
        "collection of 300 episodes in a 23,000-item cache",
        5,
        |_| resolve_pool(3, Plays::Videos, &source, &store).unwrap(),
    );

    // 100,000 stored events, then a sync that renames 500 items.
    let events: Vec<Event> = (0..100_000)
        .map(|i| {
            let item = &entries[(i * 37) % entries.len()].item;
            stored(
                i as i64 * 1000,
                (i as i64 + 1) * 1000,
                item.id.as_str(),
                EventKind::Program,
            )
        })
        .collect();
    store.write_events(9, &events).unwrap();
    let mut renamed = entries.clone();
    for entry in renamed.iter_mut().skip(1).step_by(46) {
        entry.item.id = MediaId::new(format!("renamed-{}", entry.item.id));
    }
    // The cache rewrite alone, to read the next figure against.
    time("replace_library, nothing renamed", 1, |_| {
        store.replace_library(&entries, &collections, 1).unwrap()
    });
    time(
        "replace_library, 500 renames over 100,000 events",
        1,
        |_| {
            let changes = store.replace_library(&renamed, &collections, 1).unwrap();
            assert_eq!(changes.renamed.len(), 500);
        },
    );
}

#[test]
#[ignore = "prints timings; run it by hand in a release build"]
fn schedule_timings() {
    let music = channel(3, Mode::Shuffle);
    channel_timings("music, 20,000 songs", &music, &sources(&songs(20_000)), 16);

    let mut night_music = channel(3, Mode::Shuffle);
    let sign_off = SignOff {
        at_minute: 2 * 60,
        until_minute: 6 * 60,
        pool: "anthem".into(),
        clip: None,
    };
    night_music.sign_off = Some(sign_off.clone());
    channel_timings(
        "sign-off music, 20,000 songs",
        &night_music,
        &sources(&songs(20_000)),
        16,
    );

    let mut night = channel_with_breaks(Mode::Shuffle);
    night.sign_off = Some(sign_off);
    night.plan = Plan::Fixed {
        sources: vec![WeightedSource::new(Source::JellyfinLibrary("All".into()))],
        mode: Mode::Shuffle,
    };
    channel_timings(
        "sign-off with breaks, 3,000 episodes",
        &night,
        &sources(&episodes(3_000)),
        8,
    );

    library_timings();
}
