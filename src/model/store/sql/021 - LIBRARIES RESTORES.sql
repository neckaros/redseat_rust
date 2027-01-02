
-- The libraries that come from a backup and aren't whole yet.
CREATE TABLE Libraries_Restores (
    library TEXT PRIMARY KEY,
    -- When what the server knows of the library was saved (ms): a package of its backup sent
    -- later knows it better.
    saved INTEGER NOT NULL,
    -- The `password` of the library the server had saved, when the one of the package took its
    -- place: some files of the backup may still be read with it.
    former TEXT,
    -- Whether the restore was started, and goes on when the server starts.
    started INTEGER NOT NULL DEFAULT 0
);

-- A backup restored may have two keys for the same password: the one of its files, and the one
-- made when it was given this password again on the restored server.
ALTER TABLE Backups_Keys RENAME TO Backups_Keys_20;
CREATE TABLE Backups_Keys (
    backup TEXT NOT NULL,
    password TEXT NOT NULL,
    id TEXT NOT NULL,
    key BLOB NOT NULL,
    slot BLOB NOT NULL,
    PRIMARY KEY (backup, id)
);
INSERT INTO Backups_Keys (backup, password, id, key, slot)
    SELECT backup, password, id, key, slot FROM Backups_Keys_20;
DROP TABLE Backups_Keys_20;
