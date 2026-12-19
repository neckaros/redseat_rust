-- The medias in an area of the map (`gps_square`) and the map cells of a library
-- (`get_medias_geo`) read the medias by position.
CREATE INDEX IF NOT EXISTS idx_medias_lat_long ON medias(lat, long);
