-- What a follow's checks do with what they find: 'import' adds it at once, 'queue'
-- puts it in the import queue (see `model::person_follows`).
ALTER TABLE person_follows ADD COLUMN mode TEXT NOT NULL DEFAULT 'import';

-- The people import queue: what follows found, until the user imports or dismisses it.
CREATE TABLE IF NOT EXISTS person_queue (
    id TEXT PRIMARY KEY,
    person TEXT NOT NULL,
    follow TEXT NOT NULL,
    plugin TEXT NOT NULL,
    key TEXT NOT NULL,
    found INTEGER NOT NULL,
    name TEXT,
    thumbnail TEXT,
    date INTEGER,
    -- `PersonQueuedContent` as JSON.
    content TEXT NOT NULL,
    last_error TEXT,
    UNIQUE (person, plugin, key)
);
CREATE INDEX IF NOT EXISTS idx_person_queue_person ON person_queue(person);
