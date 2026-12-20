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
  client picks the size from its zoom level and the cells stay put while it pans. The
  last cell of each axis also holds latitude 90 and longitude 180, and a position
  outside the world goes to the cell at its edge.
- Every filter of the media list (`MediaQuery`), as query fields or as one JSON
  `filter` like the list takes: `types`, `tags`, `people`, dates, ratings, `text`... Its
  order, `limit` and `pageKey` are not used. `text` matches the name and the
  description only: unlike the list, no search by content in a library with embeddings.
- `gpsSquare` for the area shown, below.

The most crowded cells come first, at most 10,000 (`MEDIA_GEO_MAX_CELLS`). The rights are
those of the media list (`media_listing_scope`, as for its count): the Read role, the
delay of a limited user, an upload key's own medias; a share link of one file reads
nothing.

## The medias of an area: `gpsSquare`

`MediaQuery::gps_square` is `[west, south, east, north]` in degrees, in the media list
(`GET /libraries/{id}/medias`), its count and the map cells. A west greater than east is
an area crossing the 180th meridian (west 170, east -160 is the Pacific). Ignored unless
it holds four values; a value that is not a finite number is refused.

The medias are read by position through the index `idx_medias_lat_long` (library database
version 75): only the medias with a position, with `created` and `added`, so the map
cells of a query without other filters never read the table.

## Where positions come from

A photo's position is read from its EXIF when it is added (`image_infos` in
`src/tools/image_tools.rs`): `GPSLatitude` and `GPSLongitude` signed by `GPSLatitudeRef`
("S" negative) and `GPSLongitudeRef` ("W" negative), whatever the order of the fields. A
video's comes from ffprobe, already signed. Plugins and apps may send positions too. With
`imagesUseIm` (ImageMagick reads the photos) no position is read from photos.

### Positions of photos read before

Until library database version 76 the references were ignored: a photo taken south of
the equator or west of Greenwich got a positive latitude or longitude (46°30' N, 1°49' W
stored as 46.51, 1.82). The database cannot tell such a position from a real one, so a
background pass (`src/model/gps_repair.rs`, task `GpsRepair`, 3 minutes after the server
starts) reads the position of those photos again from their files, once per library:

- It checks the photos (not videos) with a position and a positive latitude or
  longitude; both negative was never read that way. It reads only the EXIF: the first
  128 KB of the file (one ranged read), and for a local library the whole file, up to
  256 MB, when the EXIF block is not in them (some HEIC, such as one whose `meta` box
  comes after its pictures, RAW). A format whose EXIF is not read (GIF, BMP, JPEG XL...)
  is never read further. The picture is never decoded: about 14 ms a photo on a local
  disk (35,000 photos in 8 minutes, files not in cache).
- A coordinate is corrected only when the file says south (or west) and the stored
  value is the file's with the sign lost. A position set by a person or an app is left
  as it is, as is one changed while the pass runs. Nothing else of the media changes.
- Libraries: local ones are read as above. Those of a plugin (a cloud storage) get only
  the first 128 KB of each photo, with a pause of 250 ms between photos; a photo whose
  EXIF lies further keeps its position. Libraries their clients encrypt (`crypt`, the
  server reads no position from them) and virtual libraries (their files are links of
  other sites) are not read.
- The marker is the table `gps_repair_pending` of the library database: written by the
  migration for a library that held medias, it holds the id of the last media checked
  (saved every 200 medias) and is removed once the pass is done. A restart resumes after
  it, and a done library is never read again. A pass stopped (the server stopping, an
  encryption change, 20 files in a row that cannot be read, such as a source offline,
  a library folder that cannot be read) starts again an hour later. What is saved never
  passes files that failed after the last file read: they are read again by that later
  pass, and a library whose last photos failed is not done. A failure followed by a
  file read is passed over.
- A missing file (deleted since) is passed over only while the library's source is
  reachable: a disk or mount gone makes every file look missing. For a local library
  the source is its folder, reachable when it can be listed and holds something (a disk
  not mounted leaves an empty folder, or none). It is checked before the pass, after 20
  missing files in a row and when the photos run out after missing files; a file read
  proves it too. Not reachable, the pass stops before those missing files. A plugin's
  source is taken as reachable: an offline plugin fails, it does not answer missing.
- Each corrected media moves its `modified` forward and comes in `medias` events
  (`Updated`), up to 100 medias an event (see `docs/SSE.md`).

## Clients

The desktop app (GPUI) draws the map itself from Natural Earth data (public domain)
bundled in the app: no tile server, nothing leaves the machine. Street level detail may
come later from OpenStreetMap vector tiles (OpenFreeMap), with the bundled map kept as
the offline fallback: the map uses the Web Mercator projection of those tiles.
