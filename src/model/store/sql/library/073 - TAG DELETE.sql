-- The medias of a tag, read when a tag is deleted (its cascade) or checked for medias:
-- without it, each lookup reads the whole table.
CREATE INDEX IF NOT EXISTS idx_media_tag_mapping_tag ON media_tag_mapping(tag_ref);

-- The tags under a deleted tag are those whose path starts with its own path: compared
-- as a prefix, never as a LIKE pattern, where `_` and `%` in a name (`long_hair`) match
-- other tags. The case is ignored, as LIKE did.
DROP TRIGGER IF EXISTS cascade_delete_tag_children;
CREATE TRIGGER cascade_delete_tag_children AFTER DELETE ON tags
BEGIN
    -- Clean up mappings for all descendant tags first
    DELETE FROM media_tag_mapping WHERE tag_ref IN (SELECT id FROM tags
        WHERE substr(path, 1, length(OLD.path || OLD.name || '/')) = OLD.path || OLD.name || '/' COLLATE NOCASE);
    DELETE FROM book_tag_mapping WHERE tag_ref IN (SELECT id FROM tags
        WHERE substr(path, 1, length(OLD.path || OLD.name || '/')) = OLD.path || OLD.name || '/' COLLATE NOCASE);
    DELETE FROM channel_tag_mapping WHERE tag_ref IN (SELECT id FROM tags
        WHERE substr(path, 1, length(OLD.path || OLD.name || '/')) = OLD.path || OLD.name || '/' COLLATE NOCASE);
    -- Delete all descendant tags
    DELETE FROM tags
        WHERE substr(path, 1, length(OLD.path || OLD.name || '/')) = OLD.path || OLD.name || '/' COLLATE NOCASE;
    -- Clean up mappings for this tag itself
    DELETE FROM media_tag_mapping WHERE tag_ref = OLD.id;
    DELETE FROM book_tag_mapping WHERE tag_ref = OLD.id;
    DELETE FROM channel_tag_mapping WHERE tag_ref = OLD.id;
END;
