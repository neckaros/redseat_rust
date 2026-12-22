-- Tags put on people. A media filter by a tag also finds the medias of the people who
-- have it (`build_media_query`); nothing is written on the medias.
CREATE TABLE IF NOT EXISTS people_tag_mapping (
    people_ref TEXT NOT NULL,
    tag_ref TEXT NOT NULL,
    PRIMARY KEY (people_ref, tag_ref)
) WITHOUT ROWID;
-- The people of a tag, read by the media filter and when a tag is deleted or merged.
CREATE INDEX IF NOT EXISTS idx_people_tag_mapping_tag ON people_tag_mapping(tag_ref);
-- The medias of a person, read by the media filter: the index alone.
CREATE INDEX IF NOT EXISTS idx_media_people_mapping_person ON media_people_mapping(people_ref, media_ref);

-- A person's changes always move `modified` forward, even within a millisecond or past a
-- date ahead of the clock: a sync reads those strictly after the last date it saw.
DROP TRIGGER IF EXISTS modified_people;
CREATE TRIGGER modified_people AFTER UPDATE ON people
WHEN NEW.modified <= OLD.modified OR NEW.modified IS NULL
BEGIN
    UPDATE people SET modified = max(coalesce(OLD.modified, 0) + 1,
        round((julianday('now') - 2440587.5)*86400.0 * 1000)) WHERE id = NEW.id;
END;
-- A person's tags are part of the person.
CREATE TRIGGER IF NOT EXISTS modified_people_tags_insert AFTER INSERT ON people_tag_mapping
BEGIN
    UPDATE people SET modified = max(coalesce(modified, 0) + 1,
        round((julianday('now') - 2440587.5)*86400.0 * 1000)) WHERE id = NEW.people_ref;
END;
CREATE TRIGGER IF NOT EXISTS modified_people_tags_delete AFTER DELETE ON people_tag_mapping
BEGIN
    UPDATE people SET modified = max(coalesce(modified, 0) + 1,
        round((julianday('now') - 2440587.5)*86400.0 * 1000)) WHERE id = OLD.people_ref;
END;

CREATE TRIGGER IF NOT EXISTS cleanup_people_tags AFTER DELETE ON people
BEGIN
    DELETE FROM people_tag_mapping WHERE people_ref = OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS cleanup_tag_people AFTER DELETE ON tags
BEGIN
    DELETE FROM people_tag_mapping WHERE tag_ref = OLD.id;
END;
