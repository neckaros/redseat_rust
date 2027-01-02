
-- The libraries that come from a backup and aren't whole yet.
CREATE TABLE Libraries_Restores (
    library TEXT PRIMARY KEY,
    -- When what the server knows of the library was saved (ms): a package of its backup sent
    -- later knows it better.
    saved INTEGER NOT NULL,
    -- Whether the restore was started, and goes on when the server starts.
    started INTEGER NOT NULL DEFAULT 0
);
