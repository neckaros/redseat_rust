-- A file is one media's. Two uploads of the same name at once could get the same file:
-- such medias become one, the first added, which gets what the others have and it lacks.
-- The file stays. The link of a virtual library's media is no file: several may have it.
CREATE TEMP TABLE same_file AS
    SELECT id AS extra, kept FROM (
        SELECT id, first_value(id) OVER (PARTITION BY source ORDER BY added, id) AS kept
        FROM medias
        WHERE source <> '' AND instr(source, '://') = 0 AND substr(source, 1, 7) <> 'magnet:'
    ) WHERE id <> kept;

-- A score a person gave wins over a model's.
INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence, model)
    SELECT kept, tag_ref, confidence, model
    FROM same_file JOIN media_tag_mapping ON media_ref = extra WHERE true
    ON CONFLICT DO UPDATE SET confidence = excluded.confidence, model = NULL
    WHERE model IS NOT NULL AND excluded.model IS NULL;

-- The faces of one media only: the others found the same ones.
CREATE TEMP TABLE same_file_faces AS
    SELECT kept, min(extra) AS extra FROM same_file
    WHERE (extra IN (SELECT media_ref FROM people_faces)
            OR extra IN (SELECT media_ref FROM unassigned_faces))
        AND kept NOT IN (SELECT media_ref FROM people_faces WHERE media_ref IS NOT NULL)
        AND kept NOT IN (SELECT media_ref FROM unassigned_faces)
    GROUP BY kept;
UPDATE people_faces SET media_ref = (SELECT kept FROM same_file_faces WHERE extra = media_ref)
    WHERE media_ref IN (SELECT extra FROM same_file_faces);
UPDATE unassigned_faces SET media_ref = (SELECT kept FROM same_file_faces WHERE extra = media_ref)
    WHERE media_ref IN (SELECT extra FROM same_file_faces);
INSERT OR IGNORE INTO media_people_mapping (media_ref, people_ref, confidence, rep, people_face_ref, similarity)
    SELECT kept, people_ref, confidence, rep, people_face_ref, similarity
    FROM same_file JOIN media_people_mapping ON media_ref = extra;

INSERT INTO media_serie_mapping (media_ref, serie_ref, season, episode)
    SELECT DISTINCT kept, serie_ref, season, episode
    FROM same_file JOIN media_serie_mapping AS former ON media_ref = extra
    WHERE NOT EXISTS (
        SELECT 1 FROM media_serie_mapping AS has
        WHERE has.media_ref = kept AND has.serie_ref IS former.serie_ref
            AND has.season IS former.season AND has.episode IS former.episode
    );

-- The last rating and progress of each user, chosen before any is written: the triggers
-- date what is written from now.
CREATE TEMP TABLE same_file_all AS
    SELECT kept, extra AS media FROM same_file UNION SELECT kept, kept FROM same_file;
INSERT OR REPLACE INTO ratings (type, ref, user_ref, rating)
    SELECT 'media', kept, user_ref, rating FROM (
        SELECT kept, media, user_ref, rating, row_number() OVER (
            PARTITION BY kept, user_ref ORDER BY modified DESC, media <> kept) AS place
        FROM same_file_all JOIN ratings ON type = 'media' AND ref = media
    ) WHERE place = 1 AND media <> kept;
INSERT OR REPLACE INTO media_progress (media_ref, user_ref, progress)
    SELECT kept, user_ref, progress FROM (
        SELECT kept, media, user_ref, progress, row_number() OVER (
            PARTITION BY kept, user_ref ORDER BY modified DESC, media <> kept) AS place
        FROM same_file_all JOIN media_progress ON media_ref = media
    ) WHERE place = 1 AND media <> kept;

INSERT OR IGNORE INTO shares (media_ref, platform, idex, params)
    SELECT kept, platform, idex, params FROM same_file JOIN shares ON media_ref = extra;
INSERT OR IGNORE INTO media_embeddings (media_ref, embedder, embedding)
    SELECT kept, embedder, embedding FROM same_file JOIN media_embeddings ON media_ref = extra;
INSERT OR IGNORE INTO media_tagging
        (media_ref, model, version, tagged, attempts, attempt_version, error, attempted)
    SELECT kept, model, version, tagged, attempts, attempt_version, error, attempted
    FROM same_file JOIN media_tagging ON media_ref = extra;
UPDATE request_processing SET media_ref = (SELECT kept FROM same_file WHERE extra = media_ref)
    WHERE media_ref IN (SELECT extra FROM same_file);

-- The earliest date: the other may be the one of the upload.
UPDATE medias SET
    (movie, book, description, origin, uploader, created, face_processed) = (
        SELECT coalesce(medias.movie, max(other.movie)), coalesce(medias.book, max(other.book)),
            coalesce(medias.description, max(other.description)),
            coalesce(medias.origin, max(other.origin)),
            coalesce(medias.uploader, max(other.uploader)),
            min(coalesce(medias.created, min(other.created)), coalesce(min(other.created), medias.created)),
            max(coalesce(medias.face_processed, 0), coalesce(max(other.face_processed), 0))
        FROM same_file JOIN medias AS other ON other.id = extra WHERE kept = medias.id
    )
    WHERE id IN (SELECT kept FROM same_file);

-- Told to the apps, which forget them.
INSERT OR REPLACE INTO deleted (type, id, date)
    SELECT 'media', extra, round((julianday('now') - 2440587.5) * 86400.0 * 1000) FROM same_file;
DELETE FROM medias WHERE id IN (SELECT extra FROM same_file);
DROP TABLE same_file_faces;
DROP TABLE same_file_all;
DROP TABLE same_file;

CREATE UNIQUE INDEX IF NOT EXISTS idx_medias_one_per_file ON medias(source)
    WHERE source <> '' AND instr(source, '://') = 0 AND substr(source, 1, 7) <> 'magnet:';
