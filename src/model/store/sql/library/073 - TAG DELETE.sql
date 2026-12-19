-- The medias of a tag, read when a tag is deleted (its cascade) or checked for medias:
-- without it, each lookup reads the whole table.
CREATE INDEX IF NOT EXISTS idx_media_tag_mapping_tag ON media_tag_mapping(tag_ref);
-- The children of a tag, read by the cascade below for every tag deleted.
CREATE INDEX IF NOT EXISTS idx_tags_parent ON tags(parent);

-- The tags under a deleted tag are those whose path starts with its own path: compared
-- as a prefix, never as a LIKE pattern, where `_` and `%` in a name (`long_hair`) match
-- other tags. The case is ignored, as LIKE did.
--
-- Only for a tag that has children (`parent` points at it), the trigger's WHEN: a path
-- names no tag alone (no UNIQUE(parent, name), and `/` may be in a name), so a childless
-- tag's path may be the prefix of another subtree (a generated `ai` next to a person's
-- `AI`, an AI tag `a/b` next to a folder `a` holding `b`). A childless tag, every tag a
-- model's removal deletes, also runs no scan of the whole table. `remove_tag` deletes a
-- tag's descendants by `parent` itself, deepest first, before the tag: when this would
-- fire, none has a child left. The relations of the tag itself go in the trigger below,
-- for every tag.
DROP TRIGGER IF EXISTS cascade_delete_tag_children;
CREATE TRIGGER cascade_delete_tag_children AFTER DELETE ON tags
WHEN EXISTS (SELECT 1 FROM tags WHERE parent = OLD.id)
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
END;
DROP TRIGGER IF EXISTS cleanup_tag_relations;
CREATE TRIGGER cleanup_tag_relations AFTER DELETE ON tags
BEGIN
    DELETE FROM media_tag_mapping WHERE tag_ref = OLD.id;
    DELETE FROM book_tag_mapping WHERE tag_ref = OLD.id;
    DELETE FROM channel_tag_mapping WHERE tag_ref = OLD.id;
END;
