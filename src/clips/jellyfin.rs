use std::time::Duration;

use crate::config::{InterstitialPool, PoolSource};
use crate::library::MediaId;

/// One Jellyfin folder's clips as the last sync found them, for the pools
/// whose `jellyfin` key names it. The sync writes it to the store with the
/// library, and [`ClipLibrary::set_jellyfin`](super::ClipLibrary::set_jellyfin)
/// turns it into those pools' clips.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JellyfinFolder {
    /// The pool's `jellyfin` value, such as `Interstitials/commercials-90s`.
    pub folder: String,
    /// Why the folder gave no clips: its library or one of its folders was
    /// not found.
    pub problem: Option<String>,
    /// The videos in the folder and below it, in Jellyfin's name order.
    pub items: Vec<JellyfinItem>,
}

/// One video of a [`JellyfinFolder`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct JellyfinItem {
    pub id: MediaId,
    /// Its path in Jellyfin, or its name, for reports.
    pub name: String,
    /// Jellyfin's length for it; `None` until Jellyfin has read the file.
    pub duration: Option<Duration>,
}

/// The Jellyfin folders `pools` name, each once, in configuration order.
pub fn jellyfin_folders(pools: &[InterstitialPool]) -> Vec<String> {
    let mut folders: Vec<String> = Vec::new();
    for pool in pools {
        if let PoolSource::Jellyfin(folder) = &pool.source
            && !folders.contains(folder)
        {
            folders.push(folder.clone());
        }
    }
    folders
}
