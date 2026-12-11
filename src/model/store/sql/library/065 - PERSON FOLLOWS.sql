-- People followed on a lookup plugin: checked once a day, what is new is added
-- tagged with them (see `model::person_follows`).
CREATE TABLE IF NOT EXISTS person_follows (
    id TEXT PRIMARY KEY,
    person TEXT NOT NULL,
    plugin TEXT NOT NULL,
    created INTEGER NOT NULL,
    last_checked INTEGER,
    -- When the next check is due (ms).
    next_check INTEGER NOT NULL,
    -- 1 once a check has recorded what the plugin found when it was followed.
    started INTEGER NOT NULL DEFAULT 0,
    added INTEGER NOT NULL DEFAULT 0,
    failures INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    UNIQUE (person, plugin)
);
CREATE INDEX IF NOT EXISTS idx_person_follows_next_check ON person_follows(next_check);

-- What each follow has seen: the links of the items the plugin found.
CREATE TABLE IF NOT EXISTS person_follow_seen (
    follow TEXT NOT NULL,
    key TEXT NOT NULL,
    PRIMARY KEY (follow, key)
);
