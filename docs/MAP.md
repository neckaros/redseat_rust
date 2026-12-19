# Photo map

A library's medias with a position (`lat`, `long`, read from the file's EXIF) can be
shown on a map: heat zones where they were taken, and the medias of the area shown.

## Map cells: `GET /libraries/{id}/medias/geo`

Groups the medias with a position into the cells of a world grid and answers a list of
`MediaGeoCell` (shared crate):

| Field | |
|---|---|
| `lat`, `long` | Average position of the cell's medias |
| `count` | Number of medias in the cell |
| `media` | Id of the cell's most recent media (by `created`, else `added`), its cover |

Query:

- `cell` (`MediaGeoQuery`, required): size of a cell in degrees, of latitude and of
  longitude, kept between 0.0001 and 180. Cells are aligned on a grid from latitude -90
  and longitude -180, so the same size gives the same cells whatever area is asked: a
  client picks the size from its zoom level and the cells stay put while it pans.
- Every filter of the media list (`MediaQuery`), as query fields or as one JSON
  `filter` like the list takes: `types`, `tags`, `people`, dates, ratings, `text`... Its
  order, `limit` and `pageKey` are not used.
- `gpsSquare` for the area shown, below.

The most crowded cells come first, at most 10,000 (`MEDIA_GEO_MAX_CELLS`). The rights are
those of the media list: the Read role, the delay of a limited user, an upload key's own
medias.

## The medias of an area: `gpsSquare`

`MediaQuery::gps_square` is `[west, south, east, north]` in degrees, in the media list
(`GET /libraries/{id}/medias`), its count and the map cells. A west greater than east is
an area crossing the 180th meridian (west 170, east -160 is the Pacific). Ignored unless
it holds four values.

The medias are read by position through the index `idx_medias_lat_long` (library database
version 75).

## Clients

The desktop app (GPUI) draws the map itself from Natural Earth data (public domain)
bundled in the app: no tile server, nothing leaves the machine. Street level detail may
come later from OpenStreetMap vector tiles (OpenFreeMap), with the bundled map kept as
the offline fallback: the map uses the Web Mercator projection of those tiles.
