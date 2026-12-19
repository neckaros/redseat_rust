-- The model that gave a media's tag its score (`media_tag_mapping.model`): the id prefix
-- of a tagging model (`wd-v3`, `ram-plus`, the file name of a model installed by hand).
-- NULL: a person's choice, or a tag found during an import. The column is added before
-- this runs, when missing, and filled for the rows there are by `backfill_mapping_models`
-- (src/model/store/sql/library/tagging.rs), in the same transaction.
-- A model's scores, read when its tags are removed or a media is tagged again.
CREATE INDEX IF NOT EXISTS idx_media_tag_mapping_model ON media_tag_mapping(model)
    WHERE model IS NOT NULL;
