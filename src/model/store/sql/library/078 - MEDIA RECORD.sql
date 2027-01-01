-- All that is known about a media of a library with a keyring, encrypted by its clients,
-- and how many times it changed.
ALTER TABLE medias ADD COLUMN record TEXT;
ALTER TABLE medias ADD COLUMN recordv INTEGER;

-- A change of the record or of the date is a change of the media.
DROP TRIGGER IF EXISTS modified_medias;
CREATE TRIGGER modified_medias
AFTER UPDATE OF source, name, size, type, mimetype, width, height, duration, thumb,
    params, md5, iv, thumbsize, long, lat, model, origin, thumbv, pages, acodecs,
    achan, vcodecs, fps, bitrate, colorSpace, focal, iso, sspeed, orientation,
    phash, thumbhash, movie, description, created, record ON medias
WHEN NEW.modified <= OLD.modified OR NEW.modified IS NULL
BEGIN
    UPDATE medias
    SET modified = max(coalesce(OLD.modified, 0) + 1,
        round((julianday('now') - 2440587.5) * 86400.0 * 1000))
    WHERE id = NEW.id;
END;

-- Read for each file added (is it there already?) or replaced (does another media have it?).
CREATE INDEX IF NOT EXISTS idx_medias_md5 ON medias(md5);
CREATE INDEX IF NOT EXISTS idx_medias_originalhash ON medias(originalhash);
CREATE INDEX IF NOT EXISTS idx_medias_source ON medias(source);
