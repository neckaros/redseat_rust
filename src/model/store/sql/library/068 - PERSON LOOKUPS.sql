-- What lookup plugins found of people (their posts), kept for a while: a page of
-- results of one plugin (see `model::person_lookups`).
CREATE TABLE IF NOT EXISTS person_lookups (
    -- The plugin, its credential's id and the query (its page included), hashed.
    id TEXT PRIMARY KEY,
    person TEXT NOT NULL,
    plugin TEXT NOT NULL,
    -- When the plugin was read (ms).
    checked INTEGER NOT NULL,
    -- `LookupSourceResults` as JSON, `null` when nothing was found.
    results TEXT NOT NULL,
    -- The ids of the pictures the results show, a JSON array.
    pictures TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_person_lookups_person ON person_lookups(person, plugin);
