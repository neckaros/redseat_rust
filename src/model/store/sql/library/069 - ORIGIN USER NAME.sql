-- A media added from a link was tagged with the name its account shows as if it were
-- a person id: a person the library doesn't have. That name goes in its origin
-- (`user_name`), a person of that name, or with it among their other names, is tagged
-- in its place, and the tags of people the library doesn't have are removed.
UPDATE medias SET origin = json_set(origin, '$.user_name', (
        SELECT m.people_ref FROM media_people_mapping m
        WHERE m.media_ref = medias.id AND m.people_ref NOT IN (SELECT id FROM people)
        LIMIT 1))
    WHERE json_valid(origin)
    AND json_extract(origin, '$.user_name') IS NULL
    AND EXISTS (SELECT 1 FROM media_people_mapping m
        WHERE m.media_ref = medias.id AND m.people_ref NOT IN (SELECT id FROM people));

INSERT OR IGNORE INTO media_people_mapping (media_ref, people_ref, confidence)
    SELECT m.media_ref, p.id, 100 FROM media_people_mapping m
    JOIN people p ON lower(p.name) = lower(m.people_ref)
        OR instr('|' || lower(ifnull(p.alt, '')) || '|', '|' || lower(m.people_ref) || '|') > 0
    WHERE m.people_ref NOT IN (SELECT id FROM people);

DELETE FROM media_people_mapping WHERE people_ref NOT IN (SELECT id FROM people);
