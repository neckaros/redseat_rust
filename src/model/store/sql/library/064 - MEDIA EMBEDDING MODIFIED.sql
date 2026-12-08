-- A media listing can return each media's vector (`embedding=true`), so storing or
-- removing a vector changes the media: its `modified` moves forward, as the trigger
-- `modified_medias` does, and a sync by modified date picks the vector up.
-- `INSERT OR REPLACE` fires the insert trigger when it replaces a vector.
CREATE TRIGGER modified_medias_embedding_insert AFTER INSERT ON media_embeddings
BEGIN
    UPDATE medias
    SET modified = max(coalesce(modified, 0) + 1,
        round((julianday('now') - 2440587.5) * 86400.0 * 1000))
    WHERE id = NEW.media_ref;
END;

CREATE TRIGGER modified_medias_embedding_delete AFTER DELETE ON media_embeddings
BEGIN
    UPDATE medias
    SET modified = max(coalesce(modified, 0) + 1,
        round((julianday('now') - 2440587.5) * 86400.0 * 1000))
    WHERE id = OLD.media_ref;
END;
