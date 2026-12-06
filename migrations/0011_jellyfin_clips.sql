-- The videos of each Jellyfin folder that a clip pool names (its `jellyfin`
-- key), as the last library sync found them. They are replaced with the
-- library, in the same transaction, so `surfcult run` starts with them while
-- Jellyfin is down. `folder` is the pool's `jellyfin` value. A folder that
-- was not found keeps the reason in `problem` and has no clips.

CREATE TABLE jellyfin_clip_folders (
    folder  TEXT PRIMARY KEY,
    problem TEXT
);

-- One video of a folder, in Jellyfin's name order. `duration_ns` is NULL
-- while Jellyfin has not read the file's length; such a video is reported
-- and not played. `name` is its path in Jellyfin, for reports.
CREATE TABLE jellyfin_clips (
    folder      TEXT    NOT NULL REFERENCES jellyfin_clip_folders (folder) ON DELETE CASCADE,
    position    INTEGER NOT NULL,
    id          TEXT    NOT NULL,
    name        TEXT    NOT NULL,
    duration_ns INTEGER,
    PRIMARY KEY (folder, position)
);

CREATE INDEX jellyfin_clips_id ON jellyfin_clips (id);
