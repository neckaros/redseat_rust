-- The keys of the encrypted backups, one for each password a backup had: its files name the
-- one they are encrypted with. A former one stays as long as the backup, to read its files.
CREATE TABLE Backups_Keys (
    backup TEXT NOT NULL,
    password TEXT NOT NULL,
    id TEXT NOT NULL,
    key BLOB NOT NULL,
    slot BLOB NOT NULL,
    PRIMARY KEY (backup, password)
);
ALTER TABLE Backups_Files ADD COLUMN key TEXT;
-- A backup sent again whole looks up, writes and removes its files one by one.
CREATE INDEX Backups_Files_file ON Backups_Files (file, backup);
CREATE INDEX Backups_Files_id ON Backups_Files (id);
