-- Photos read before this version lost the hemisphere of their EXIF position: a
-- photo taken south of the equator or west of Greenwich got a positive latitude or
-- longitude. A row while the repair pass (`src/model/gps_repair.rs`) still has photos
-- of this library to check; `after` is the id of the last media checked, the pass
-- resumes after it. Written for a library that held medias before this version, removed
-- once the pass is done.
CREATE TABLE IF NOT EXISTS gps_repair_pending (after TEXT NOT NULL);
