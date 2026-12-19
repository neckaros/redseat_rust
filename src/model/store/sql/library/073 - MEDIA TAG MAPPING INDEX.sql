-- The medias of a tag, read when a tag is deleted (its cascade) or checked for medias:
-- without it, each lookup reads the whole table.
CREATE INDEX IF NOT EXISTS idx_media_tag_mapping_tag ON media_tag_mapping(tag_ref);
