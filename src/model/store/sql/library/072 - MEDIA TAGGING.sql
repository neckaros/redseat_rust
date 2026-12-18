-- What each image classification model did to each media, keyed by the model's plugin
-- path (stable across reinstalls). A row with a version means the model tagged the
-- media; the attempts are the failures since, with the version they were made with.
CREATE TABLE IF NOT EXISTS media_tagging (
    media_ref TEXT NOT NULL,
    model TEXT NOT NULL,           -- plugin path: tagger:wd-v3, wd-v1-4-tags.onnx
    version TEXT,                  -- version that tagged it (legacy, custom, wd-v3/<id>); NULL: never tagged
    tagged INTEGER,                -- ms
    attempts INTEGER NOT NULL DEFAULT 0,
    attempt_version TEXT,          -- version the attempts were made with
    error TEXT,                    -- last error
    attempted INTEGER,             -- ms, last failed attempt
    PRIMARY KEY (media_ref, model)
) WITHOUT ROWID;

-- The settings of a model in this library. start (ms): only medias added after it are
-- tagged by the model, the "only for new medias" choice; NULL: every media.
CREATE TABLE IF NOT EXISTS tagging_models (
    model TEXT PRIMARY KEY NOT NULL,
    start INTEGER
) WITHOUT ROWID;

-- A row while the medias held before this version still have to be marked as tagged by
-- the models assigned to the library at the upgrade (written at startup, with the
-- server database: `apply_tagging_legacy`).
CREATE TABLE IF NOT EXISTS tagging_legacy_pending (pending INTEGER NOT NULL);

CREATE TRIGGER IF NOT EXISTS cleanup_media_tagging AFTER DELETE ON medias BEGIN
    DELETE FROM media_tagging WHERE media_ref = OLD.id;
END;
