-- The medias in an area of the map (`gps_square`) and the map cells of a library
-- (`get_medias_geo`) read the medias by position. Only the medias with a position,
-- and with the dates the map cells read (the table being WITHOUT ROWID, `id` too):
-- nothing for a library without positions, no read of the table for the map.
CREATE INDEX IF NOT EXISTS idx_medias_lat_long ON medias(lat, long, created, added)
    WHERE lat IS NOT NULL AND long IS NOT NULL;
