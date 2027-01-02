# Media files and range requests

`GET /libraries/:libraryid/medias/:id` serves a media's file (`routes/medias.rs::handler_get_file`, `model/medias.rs::library_file`). Query: `raw` (the file as stored), `unsupportedMime` (photos browsers cannot show, HEIC, RAW..., converted to JPEG with their colour profile), `page` (archives and albums).

## Ranges

`Range: bytes=start-end`, `bytes=start-` and `bytes=-count` (the last bytes) are answered `206` with `Content-Range` and the length of the part. A range outside the file is `416`. Without `Range`, the whole file is `200`. The path provider resolves ranges with `RangeDefinition::resolve`.

A link read by yt-dlp (a page, a playlist, a streaming manifest) is downloaded first, then its ranges are those of the downloaded video, a range the page itself could not answer included (`docs/PLUGINS.md`, "Requests" and "A yt-dlp read").

Files and ranges are never compressed: the server compresses only `application/json` answers (`json_compression` in `main.rs`), so `Content-Length` and `Content-Range` stay the file's bytes.

### Resuming a download

A file whose size is known is served with an `ETag`, the same for the whole file and its ranges (`routes/file_etag.rs`): a hash of the media, its source, the query, its size and, for a file on the server's machine, when it was last written. A download cut short asks for the rest with `Range` and `If-Range: <etag>`: the rest (`206`) while the file is the same, the whole file (`200`) otherwise, also when the range is past the end of a shorter one. iOS downloads need it: without an `ETag` they start again from the beginning after a pause or a lost connection. A redirect to the file's host has none, nor a file of a virtual library: what a link of another site gives may change under the same link. A file in a library's own storage never does: the server writes each file once.

## Share link of a file

A player can't send the user's token: `GET /libraries/:id/medias/:id/sharetoken` (Read role)
gives a token for `?sharetoken=`, usable by anyone for 6 hours (`ClaimsLocalType::File`,
its library and media). The server makes itself one for FFmpeg and the conversion plugins.

It only reads that file: its bytes, thumbnail, readiness and HLS stream (not its metadata,
which has its faces and backups). It has no role on its library nor on the server: `check_role` and `check_library_role` refuse it,
`check_file_role` accepts it for Read on its own file. What a media stored as a link takes
to be read runs with it (`exec_file_request`), a link it is given never does.
What one file's link must open is checked with `check_file_role`.

## Client-encrypted libraries (`crypt`)

Files are stored as `[312-byte header][encrypted thumbnail][encrypted data]` (redseat-crypto, AES-256-CBC with the media's IV). `media.size` is the size of the encrypted data.

- **Without `raw`**: the server serves the encrypted data only, after the header and thumbnail. A range addresses that data: `bytes=0-15` is its first block, and `Content-Range` is relative to it (`bytes 0-15/<media.size>`). Clients decrypt it themselves.
- **With `raw=true`**: the file as stored, header included; a range addresses the whole file.

**Thumbnail** (`GET .../medias/:id/image`): the one embedded in the file (`thumbsize` bytes after the header), encrypted with the media's IV. A new one (`POST .../medias/:id/image`) comes encrypted by the client the same way (AES-256-CBC, the media's key and IV, PKCS#7); the server cannot read it, so it keeps it as sent, without resizing, in the media's `.thumbs` slot and raises `thumbv`. That slot, when it exists, is served before the embedded thumbnail (`Content-Type: application/octet-stream`). Its video is not read again for faces and tags, as it is in other libraries.

Ranges let a player stream and seek encrypted data. CBC decrypts any block on its own: plaintext block `i` is `AES-decrypt(C[i]) XOR C[i-1]`, and `C[-1]` is the media's IV. To read plaintext bytes `a..b`, fetch from the block before the one holding `a` (or block 0) through the block holding `b`, then decrypt with the first fetched block as the IV. Only the last block of the data carries the PKCS#7 padding.

### Libraries with a keyring

A `crypt` library gets a **keyring** (`keyring` of the library, see `docs/LIBRARIES.md` "The keyring of a library") when its clients move it to the second version of the format, described in `docs/FORMAT_V2.md` of redseat-crypto. From then on it takes only files of that version. The server has no key: it keeps what clients send and checks the little it can read (`src/model/encrypted_medias.rs`). The medias already there stay as above until a client replaces their files, one by one.

A media of the second version is one that has a **`record`**: one encrypted text with everything about the media the server must not read, under the names of the API's `Media` (its real `name`, `mimetype` and `size`, `description`, place, camera, origin...). Its other fields say nothing of it:

| Field | Value |
|-------|-------|
| `name`, `mimetype` | `<id>.bin`, `application/octet-stream`, set by the server |
| `size` | the size of the encrypted file |
| `md5`, `originalHash` | a keyed hash (`h2.`...) of the SHA-256 of the plain file: the same file is still found again |
| `type`, `created`, `width`, `height`, `duration`, tags, people, series, movie, book, rating, progress | in clear: the server sorts and filters by them |

Anything else beside a record is refused (`names_in_clear`: a new field of `MediaForUpdate` has to be put on a side).

- **Add**: `POST /libraries/:id/medias`, a form with its parts in this order: `info` (`MediaForUpdate` with the `id` the client chose, 16 to 64 characters of `A-Z a-z 0-9 - _`, as the file is encrypted for it, `record` and `md5`), `thumb` if there is one, `file`. A file already in the library answers its media, as in other libraries. The server keeps the files as sent, writes nothing of a refused one, and reads what is left of it first, so the client gets the answer. A file of the first version is refused, as is anything the server would make itself (a download, a conversion, a split, a merge).
- **Read**: the whole file, header included, `raw` or not; ranges address it. `Layout` and `ObjectCipher` of redseat-crypto give the range of the stored file to ask for, and check what comes.
- **Thumbnail**: an encrypted file of its own (`.thumbs/<id>`), never in the media's file. Sent with the file or by `POST .../medias/:id/image`, it must be the one of this media, with the current key.
- **Change the infos**: `PATCH .../medias/:id` with the new `record` and the `recordRevision` of the one it is based on. Changed by another device meanwhile: `409 CHANGED_SINCE_READ` and nothing is written; read the media again and apply the change to its new record. The fields in clear can change without a record.
- **Replace the file**: `PUT .../medias/:id/file`, the same form with a `MediaFileReplacement` as its `info`: `modified` (the media's, as the client read it: `409 CHANGED_SINCE_READ` when it changed), `record`, `md5`, `originalHash`. The file, its thumbnail and all that was known of the former one (place, camera, description, origin...) change at once, and the former file is removed; the fields in clear of the table above and the relations stay. Without `thumb`, a thumbnail of the second version stays and one of the first is removed. This moves a media to the second version, and edits it after. An upload key can't: it only adds medias, and changes the infos of its own.

Errors: `400 INVALID_ENCRYPTION { reason }` (the name of the error in the format: `WrongKey` for another key than the current one, `WrongObject` for a file encrypted for another media...; or what is missing or in clear), `409 CHANGED_SINCE_READ { id }`, `409 MEDIA_ID_TAKEN { id }`.

## Libraries protected by the server

The server can protect the files of a library (`passwordProtected`): it encrypts all it writes for it, media files and images, and decrypts them for its users, who never enter anything. It hides them from the storage they are on; the server has the key. Code: `src/model/library_crypt.rs`. The calls, and where the key is kept: `docs/LIBRARIES.md` "Protection by the server".

Files are objects of the second version of the format (redseat-crypto, `docs/FORMAT_V2.md`), made with a random key of the library. Each says which file it is, and it is refused in the place of another: a media's file is `Subject::media(<media id>)`, an image the one of its slot, whatever its size and format (`image_subject`: `.series/<id>.Poster.small.webp` is the poster of that serie).

Files written by earlier servers are `[16-byte nonce][AES-256-CTR data]`, with a key made from a password. They are read as before, told apart by their first bytes, until they are converted (below). Nothing is written this way anymore: a library whose key can't be read, or that has none, is not written to.

While the protection is being turned on or off the library also has files in clear (`Form::Plain`). A stored file is the server's when it is an object its key opens; any other is in clear, as it is, even one in the same format made with another key. An object of the server found in the place of another file stays an error. Once the protection is on, a file in clear is refused again. Files are written with `library_writing_keys` (none while the protection is turned off) and read with `library_file_keys`.

**Ranges** address the plain file, in the answer too. A stored file is opened with its first 1024 bytes and its last chunk, which proves its size, then only the chunks of the range are read (`StoredFile`). For a plugin's storage what opening read is kept in memory (64 files, 30 minutes), so the next ranges are one request each. A storage that doesn't answer ranges gives the whole file (`200`).

A media's `size` and `md5` are those of the plain file, never of what is stored: the same file is found again however it is encrypted. FFmpeg converts or merges a video in a folder from a decrypted copy in the temporary folder of the system, removed at the end. The plain bytes are hashed as they are written (`HashingWriter` in `src/model/plain_infos.rs`), also on a plugin's storage, and a hash the sender gives is not kept.

### Conversion of the files

The same pass converts the files of the first version, those of a library whose protection is turned on, and those of one whose protection is turned off. What it does is in the key of the library (`converted`, `change`: `docs/LIBRARIES.md`), so a server that starts again goes on with it. A library turned off that still has files of the first version has them converted to the second one first: nothing tells them from files in clear.

`EncryptionUpgradeTask` (`src/tools/scheduler/encryption_upgrade.rs`) starts three minutes after the server and converts, one library and one file at a time, what isn't as it must be (`src/model/library_crypt_upgrade.rs`), resting after each file as long as it took (a minute at most). Turning a protection on or off starts a pass at once, for that library only. A library has one pass at a time: another one waits for it, and one under way when the protection is turned the other way goes on with what is asked now. The library stays usable: both kinds of files are read.

- **Who was writing** when the protection was turned on or off writes as before: the pass holds the library alone for a moment before it lists the files, so those are there.

- **On this machine**: the file is written again beside itself (`.redseat-converting-<media id>`), checked, then renamed over the former one.
- **On a plugin's storage**: the file is downloaded and uploaded again once, under a new name (that of the media when it is in clear). The upload is read back (its header, its last chunk and its size), again once the library is held, as cleaning the library removes files that are of no media; then the media gets it and the former file is removed. Until then any error leaves the media with its file.
- **Images**: as the AVIF conversion does, under the lock of the images, with a suffix of its own (`.encrypting`): both may work on a slot at once.
- A file is replaced only while nobody reads or writes the library, and only if the media still has it. The task tries every two seconds and never waits in line, so it never holds up a reader; a long video only delays it.
- Medias stored long ago had the size and hash of their encrypted file: they get those of the plain one, so a second upload of them is recognized. It is written before the file is replaced, so a server stopped in between leaves nothing wrong.
- **Resuming**: what is left is found by reading the start of each file. A pass can be stopped at any moment. A file that can't be read (its disk is away) stays as it is, and the pass starts again a day later: the library is used as it is meanwhile. So does a library whose folder of images is empty though it has thumbnails.
- Once nothing is left the library says so in its key (`converted`) and the task has nothing more to do for it. The password it had stays with the key: backups made before have files it opens. After a protection was turned on or off they don't: the next backup of the library sends its files again (`docs/BACKUPS.md`).
- **Progress**: the log (`Scheduler`), a line a minute, then the totals; the status of the library and `library-status` events for a protection turned on or off.

## Album pages (`page`)

`?page=N` (1-based) on an album or a RAR answers that page's image, the archive's image files in their stored order.

- **ZIP on a source that answers ranges** (a plugin's link: pCloud...): `tools/zip_range.rs` reads the ZIP's end, its central directory, then the one page (its local header and data in one request), never the whole archive. In a library the server protects, the stored file is opened as for a range (see above) and only the chunks of each part are read and decrypted. The page list is kept in memory per archive (16 archives, 30 minutes, keyed by library, media, source and size), so a page after the first is one request; a kept list that fails (the file changed) is read again.
- **Otherwise**: a plain local file is read in place. An encrypted one, a RAR from a remote source, a source without ranges, or a ranged read that failed: the archive is read from its start (decrypted in a library the server protects) to a temporary file, and the page is taken from it.

## Virtual libraries: readiness

A virtual library's media is a stored link (its permanent form, `docs/PLUGINS.md`,
"`permanent`"), read through the request plugins each time. Its source may not be
readable yet: a debrid service doesn't have the torrent, a site wants an anti-bot check.

Before playing a virtual media, the app asks:

```
GET /libraries/:libraryid/medias/:id/readiness
```

It answers a `MediaReadiness` (`state`): `ready`; `requireAdd` with the `request` (it
names its plugin); `requireUser` with the `request` (`request.requireUser` gives the
action and the URL); or `preparing` with the `processing` (`RsRequestProcessing`). A media
of any other library is always `ready`. Asking runs the request plugins, as a read would,
and starts nothing.

Reading a media that isn't ready (`GET .../medias/:id` from an old app or an external
player) answers **409** with the same `MediaReadiness` as its body, and starts nothing.
Any other read of a request waiting for the user (`requireAdd`, `requireUser`) answers
the same 409.

A `requireUser` + `verify` (an anti-bot check on the link's site) opens a `verify`
blocker on that domain (`docs/PLUGINS.md`, "Blockers"). While it is open, readiness
answers `requireUser` + `verify` at once, without running a plugin, and a read of a link
on that domain answers the same 409 (its `request` is the check's URL alone). Once the
check is solved (a session stored for the domain), the same request is processed again:
ask the readiness again, or play it.

Adding a link to a virtual library that meets a check (its permanent link or its
processing waiting for one, a plugin of the link wanting a sign-in) stores nothing: the
add waits for the blocker and runs again once it is solved, as a download does
(`docs/SSE.md`, "Blockers").

**Prepare** (the user's choice on `requireAdd`) is the add flow: `POST
/libraries/:libraryid/plugins/requests/add` with `{"request": <the readiness request>,
"mediaRef": "<media id>"}`. While it runs, readiness and reads answer `preparing`, and its
progress comes as `request_processing` events (`docs/SSE.md`). Once finished, the
processing is deleted (nothing is downloaded: the media's stored link reads now), and
the media is ready.

## Adding a source already in the library

Adding a source (`POST .../medias/download`, `.../medias/request`, a movie, episode or
person lookup add, an add flow that downloads once finished) whose media is already in
the library, by its origin link or its file's hash, is not an error: the add answers the
media already there (`200`), as it answers a new one, and adds to it the people the add
names that it lacks (a person's lookup add tags it with the person, sending a `medias`
`updated` event). Nothing else of it changes. Uploading a file already there
(`POST .../medias`, and copying a media into another library) answers the same way
(`upload_library_file`): a phone backup marks the photo backed up. The upload's
progress event still says `duplicate`. Only a duplicate with no media to answer (a
movie, show or book added twice) answers `409 Conflict` with the `DUPLICATE` error body
(`{"type": "DUPLICATE", "id": ..., "element": ...}`).

## A file written but not saved

A file written to a library (an upload, a download, an album, a split album) goes under
its final name at once, and becomes a media only once written. Until then it is an
`UnsavedFile` (`src/plugins/sources/mod.rs`): whatever stops it (a failed write, a client
gone, a duplicate, a database error) removes the file from the storage, tried again for
a few seconds while Windows still holds it. Nothing is renamed after the write, which a
plugin's storage would do slowly.

On a disk, a name already taken gets a number (`video-2.mp4`). The name is taken by
creating the file (`PathProvider::create_unused`), so two writes of the same name at once
never share a file.

**A file is one media's**: the database refuses a second media with the same `source`
(`079 - ONE MEDIA PER FILE.sql`, which made one media of those that had the same file: the
first added, with the tags, people, ratings and progress of the others). Such a refusal
never removes the file, which is the other media's. The link of a virtual library's media
is no file: several medias may have the same one.

A plugin's storage gets only a finished file: its upload is sent when the writer is shut
down. A write stopped before (which ends the upload's stream as a shutdown does) fails
the upload instead of storing what came so far as the whole file. A writer of a library
or backup is therefore always shut down, never only flushed or dropped.

A server stopped in the middle of a write (a crash, a restart) still leaves the partial
file under its name: "Clean library" (`clean_library`, admin) moves the files no media
points to into the recycle bin.

## Temporary files

`TempFilesTask` (`src/tools/scheduler/temp_files.rs`, every hour) removes what nothing
touched for a day (`TEMP_FILES_MAX_AGE`, `src/tools/temp_files.rs`) in the temporary
folders: a file by its last change, a folder by the newest change of anything in it, so
a conversion, download or HLS session still writing keeps its files.

- The server's `.cache`: conversions, downloads, the server's own downloads of its tools.
  Its `lookup_pictures` stays: those pictures expire on their own (`docs/PLUGINS.md`
  "Medias of a person, kept"). So do the `hls_*` folders: an HLS session's go with it
  (or at the next start), as a video can be watched long after its segments were made.
- `gallery-dl/runs`: run configurations and the folders of runs keeping their cookies
  (`docs/GALLERY_DL.md`).
- The `.cache` of each data folder of a library or backup (`libraries/<id>/`, a folder
  library's `.redseat`, a `data_path`): uploads to a plugin's storage staged there.

What can't be removed (a file still open on Windows) is left to the next pass. A
duplicate's file is removed at once (`UnsavedFile::discard`, with the same tries); one
still failing is left to the removal of the drop. The
startup cleanup still removes the HLS and yt-dlp folders at once, none of them being in
use after a restart.

## The account a media comes from

A media's origin names the account that posted it: `user`, its id on the platform (its
handle), and `user_name`, the name it shows, when known (for a link yt-dlp reads, its
uploader). Neither is ever a person id: an update tags a media only with people the
library has (`add_people` of an id it doesn't have is left out).

Each update with an origin tags the media with the people of its account
(`src/model/store/sql/library/account_people.rs`): those who have the account among
their links, on its site (`sites::account_key`: `x` is `twitter`, the case and a
leading `@` aside, a profile link for its id); without any, those whose name, or another
of their names, is the account's id or its shown name. A client can offer to make a
person of an account no one has, with its shown name and its account.

A person given an account later (added with links, `socials` or `add_socials` changed,
a plain link read as an account by `person_links.rs`) is tagged, in the background, on
the medias the account already posted, those they lack, with a `medias` `updated`
event. Migration 69 moves the shown names that had been kept as person ids into their
medias' `user_name`, and leaves the same tagging for the accounts people already have
to be done once (`pending_tasks`, `account_medias`): the task reading people's links
does it once the plugins and gallery-dl's sites are loaded (an account written as its
profile link needs them), trying again every minute after a failure.

## Tags of people

A person has tags of their own (`Person::tags`, tag ids; `PATCH
/libraries/{libraryId}/people/{id}` with `addTags` and `removeTags`, `tags` when creating
one; an id the library lacks is ignored, an upload key changes none), stored in
`people_tag_mapping` (migration 077).

- **A media filter by a tag also finds the medias of the people who have it**, or have a
  tag under it: read when the query runs (`build_media_query`, so the listing, its count,
  the map, the ids and the backups filtered by tag), never copied on the medias. A tag
  taken off a person, a face corrected or people merged change what is found at once,
  and tagging a person of thousands of medias writes one row and sends one `people`
  event. A media's own tags (`relations.tags`) stay what is on the media itself.
- With several tags, each must be found, on the media or on any of its people.
- `excludedTags` leaves out the medias any of its tags would find in `tags`, by the same
  rules (a tag under it, the people, the confidence asked).
- `tagsConfidence` applies to the medias' own tags: a person's have no confidence. A tag
  refused on a media (confidence -1) never counts as on it, asked with a confidence or not.
- A change of a person's tags moves the person's `modified`, not their medias'.
- Deleting a tag takes it off its people (triggers); merging it moves it (`merge_tag`);
  merging people gives the tags of both to the one kept. Removing a model's tags keeps
  one that a person has (`UNUSED`).
- A share link to one file changes no person nor face of the library.
- Books, movies, shows and channels are not found by the tags of their people.

## Photo positions

A photo's `lat` and `long` come from its EXIF, signed by its `GPSLatitudeRef` and
`GPSLongitudeRef`. Photos read before library database version 76 lost that sign; a
one-time pass reads their position again from the files, reading only the start of each
file, never decoding it. See `docs/MAP.md` "Where positions come from".

## Stored images

The images the server makes are lossy WebP (libwebp through the `webp` crate; the `image` crate's own WebP encoder is lossless only): media thumbnails, posters, backdrops and logos of movies, series, books and channels, face crops, person portraits made from a face, and the entity image cache. `save_image_native` gives the encoder 8 bits a channel, RGB or RGBA, the only pixels it takes: a frame of a 10-bit video (16 bits) or a gray picture is converted first. ImageMagick (`imagesUseIm`) encodes WebP too. Qualities are `THUMB_QUALITY`, `POSTER_QUALITY` and `PORTRAIT_QUALITY` in `tools/image_tools.rs`.

They live in the library's local folder (`dataPath`, `.redseat` of a path library, or `libraries/<id>` in the server folder), one file per slot: `{folder}/{id}{.kind}{.size}.webp`, with `folder` one of `.thumbs`, `.portraits`, `.faces`, `.movies`, `.series` (episode stills in `.series/<serieId>/`), `.books`, `.channels`, and `cache/{prefix}-{externalId}-{kind}.webp` for the cache. A person has one portrait, without a kind (`.portraits/{id}.webp`): asked or sent as a `Poster`, it is that one. Downloaded episode stills and uploaded portraits are stored as they come (often JPEG) under the same name, and so is a thumbnail uploaded in a `crypt` library (encrypted by its client, see above). In a library the server protects each file is encrypted like media files.

- **Serving**: the `Content-Type` is read from the image's first bytes (`image_tools::with_sniffed_image_mime`), never from the file name, and the `Content-Disposition` name gets the matching extension. Clients get WebP, AVIF (a slot not converted yet) or JPEG/PNG (stored as they came).
- **Reading a slot** (`model/image_files.rs`): its `.avif` file first, then its `.webp`. Since the move to WebP nothing writes AVIF, and every write of a slot removes its `.avif` and `.webp` (and every size, for the original), so an `.avif` that exists is the newest image of its slot. Servers before AVIF wrote `.webp` files that the AVIF servers ignored: a stale one beside an `.avif` is never read, and the conversion replaces it; a slot that only has such a `.webp` is served from it again, as those servers did.
- **Writing a slot**: under `image_files::IMAGE_FILES_LOCK`, remove its files, write the `.webp`.

### Caching of images

Every image route answers through `routes/image_cache.rs` (`ImageCache`): `GET .../medias/:id/image`, `.../series/:id/image`, `.../series/:id/seasons/:season/episodes/:number/image`, `.../movies/:id/image`, `.../books/:id/image`, `.../people/:id/image`, `.../people/faces/:faceId/image` and `.../channels/:id/image`. Images need authentication and belong to their user, so every answer is `private`, never `public`.

- **Versioned URL**: a request whose `v` query parameter is the image's current version gets `Cache-Control: private, max-age=31536000, immutable`. A new image has a new version, so a new URL.
- **Every image response** has `Vary: authorization, sharetoken` (added beside any other `Vary`): a browser never reuses one user's cached image for another who signs in with other headers.
- **Larger than 64 MiB** (`image_files::MAX_IMAGE_BYTES`, read before trusting the declared size, which for a `crypt` library is the uploader's): streamed as it is, `private, no-cache` without an `ETag`.
- **Anything else** (no `v`, another version, an image without version): `Cache-Control: private, no-cache` and an `ETag`, the first 16 bytes of the SHA-256 of the bytes served (decrypted for a library the server protects, as stored for a `crypt` one). A request whose `If-None-Match` names it gets `304 Not Modified` without body.

| Image | Version |
|-------|---------|
| Media thumbnail (`crypt` libraries too) | `thumbv` (`0` when null) |
| Serie, movie | `posterv`, `backgroundv` or `cardv` by `type` (`poster` when absent); other types have none |
| Person | `posterv`, raised by a new image of any type |
| Channel | `posterv` (`0` when null), raised by a new image of any type |
| Book, episode, face, any external id (`imdb:...`) | none |

A `defaulting` answer that serves another image than asked (a serie or movie card that falls back to its background) is revalidated, never immutable.

The rule that makes it safe: **every write of a versioned slot raises its version, after writing the file**, and the route reads the version before the image. The bytes it sends are never older than the version it compares, so an immutable answer never holds an image older than its URL. Media thumbnails raise `thumbv` both when uploaded and when the server generates them (`generate_thumb`). The AVIF to WebP conversion keeps the versions: the image is the same, and a client that cached the AVIF keeps it.

### Conversion of the AVIF images

`WebpImagesTask` (`tools/scheduler/webp_images.rs`) starts two minutes after each start of the server. It goes through the libraries one at a time and converts every `.avif` file of their image folders, one at a time, resting after each file as long as it took (about half of one core at most). An AVIF image is decoded and encoded again as WebP at the quality of its folder; another format stored under the `.avif` name is moved to the `.webp` name as it is. The image versions (`thumbv`...) do not change: clients that cached an AVIF keep it.

Each file: read and decrypt the `.avif`, encode, write `<slot>.webp.converting`, sync it, read it back and decode it, then, under the lock and only if the `.avif` is unchanged since it was read (otherwise a newer image took the slot), rename the staged file over the `.webp` and remove the `.avif`. A file that fails (unreadable, not an image, empty) stays as it is and is still served; it is tried again at the next start.

- **Resuming**: the `.avif` files left are what remains to do. A start removes the `.converting` files a stopped pass left. Stopped between the rename and the removal, a slot has both files; the next pass converts its `.avif` again. A pass with nothing to convert only lists the image folders.
- **Encryption**: libraries the clients encrypt (`crypt`) are skipped: the server has no key. Libraries the server protects are converted with their key, each file holding the library's encryption gate like any image write; a library whose encryption change is running is left and the task runs again an hour later.
- **Progress**: the log (`Scheduler`): the number of AVIF images found in a library, a line a minute, then the totals (converted, moved, replaced meanwhile, failed, bytes before and after). A library is done when a pass logs nothing for it, or when no `.avif` file is left in its image folders.

## Video conversions

`POST /libraries/:libraryid/medias/:id/convert` (body `VideoConvertRequest`) queues a conversion of a video by the server's own converter (ffmpeg); `.../convert/plugin/:pluginid` hands it to a converter plugin instead (`GET .../plugins/videoconvert` lists them, `VideoConvertPlugin`; their jobs are in `GET .../plugins/videoconvert/jobs`). Both answer at once; progress comes as `convert_progress` events (`docs/SSE.md`), the last one `completed` with the new media's id, `failed` or `canceled`.

- **Queue** (`model/medias.rs::convert`): the server's own converter runs one conversion at a time, in order. A new request is queued at once while one runs; the loop that runs them stops when the queue is empty, and a request queued after that starts a new one.
- **Cancel**: `DELETE /libraries/:libraryid/medias/convert/:id` (the request's `id`, write role; `model/medias.rs::cancel_convert`). One waiting leaves the queue (`canceled` at once); the one running has its ffmpeg killed (`VideoCommandBuilder::set_cancel`) and its partial file removed, then `canceled` is sent (one past ffmpeg, adding its file, ends anyway). Any other id is a plugin's job: removed as by `DELETE .../plugins/videoconvert/jobs/:id`, cancelled on the plugin while it runs (a plugin that cannot cancel, or fails to, has it removed anyway: its service runs it to its end, unread). `404` when none has that id.
- A conversion that fails now sends `failed` (it sent nothing before); one waiting for an encrypted library's key goes back to the queue and is tried again a minute later.
- **Time left** (`src/model/convert_progress.rs`): each `convert_progress` event of a conversion downloading, measuring or converting carries `remainingSecondes`, the seconds left of that step, worked out from how fast its percent moved since the step's first event (`ConvertTimesLeft`, filled in `send_convert_progress`, for the server's converter, plugins' jobs and merges alike). Left empty until the step moved by 1 %; counted again from the start when the step changes or its percent goes back. While measuring it is rough: how many `crf` are scored isn't known before. A time told by a plugin is sent as it is.
- **Plugin jobs** (`tick_plugin_convert_queue`, every 2 s): their status (`convert_status`) gives `progress`, the whole job's from 0 to 1 (`plugin_job_progress` still reads 0 to 100 from older services: past 1, it is divided by 100; a 1 while the job runs and was not past 1 % is 1 %, not the end), and `remaining`, the seconds left when the service can tell, sent as `remainingSecondes` in place of the server's own. A job the plugin refuses (code 400, e.g. settings its service cannot apply) fails with the plugin's reason as its `error`; other submission errors say "Unable to start conversion". A job whose status cannot be read fails ("Unable to retrieve conversion status", cancelled on the plugin) only after 3 failed reads in a row over 3 minutes at least (`PLUGIN_CONVERT_STATUS_FAILURE_GRACE`): a serverless converter starting cold answers errors, or times out, for a while.
- **Saving a plugin's file** (`src/model/convert_saves.rs`): a job its plugin says is done is shown at 100 % (`processing`), then its file is downloaded into the library by a task of its own, 2 at once at most, the others waiting: the other jobs' statuses are still read, and the plugin's place is free for the next queued one. The job keeps an active status until its media is added, so a server stopped meanwhile finds it done again and saves it; a file the library has already completes the job with that media. A job is saved once: `PluginConvertSaves::ids`, read before the rows, says which to leave alone. Removing the job stops the download (`UntilCancelled`: the read fails, `UnsavedFile` removes what was written, its `upload_progress` ends with `failed`) and cleans the plugin's copy; once the file is read, its media is added anyway (the job stays `canceled`).

### Least saving (`minGain`) and denoising (`denoise`)

- **`minGain`**: the least the converted file must save, in percent of the source's size (0 to 100, else `400`, `minGain: <value>`, `vmaf::check_request`). Once ffmpeg is done, `convert_element` compares the two files' sizes (`file_gain`): saving less, the converted file is removed, no media is added, and the last `convert_progress` is `canceled` with `gain`, the percent saved (`ConvertGainTooSmall`, the queue sends nothing more). A conversion that keeps its file sends `gain` on its `completed` events too. Checked on the file only: the sizes of the quality samples, 4 s each, were tried and missed a 1080p conversion's saving by about 20 points (each part of a video compresses differently), so they would cancel conversions worth doing.
- **`denoise`** (`light`, `medium`, `strong`): FFmpeg's `hqdn3d` (`hqdn3d_params`: 1.5:1.5:3:3, 3:2.5:5:4, 5:4:8:6), the first of the conversion's filters. With a `vmaf`, the `crf` is found without it (the measure compares to the source, noise included, and would count the noise removed as loss), then the conversion runs with it: a smaller file than the target alone, its VMAF against the source a bit lower. On a 1080p H.264 at CRF 23, `hevc_nvenc` at the same `cq` saved about 7, 10 and 12 % more; a grainy source saves more. A plugin's converter gets both in the request as they are.

### Encoders

`VideoCommandBuilder::set_video_codec` (`src/tools/video_tools.rs`): H.264 uses `h264_nvenc` when CUDA works, H.265 `hevc_nvenc` when HEVC encodes work too (not on Kepler nor the first Maxwell GPUs), else `libx264` and `libx265`; AV1 `av1_nvenc` when AV1 encodes work (Ada Lovelace GPUs and later), else `libsvtav1` (preset 10). What the GPU can do is found once by one-frame test encodes (`nvenc_support`, kept until a restart; not kept while FFmpeg is being downloaded or fails, or a test encode can't tell: no answer in 10 s, every NVENC session taken): CUDA (an `h264_nvenc` encode), HEVC (an `hevc_nvenc` encode with the options always given), HEVC in 10 bits, HEVC temporal AQ, HEVC B-frames as references, AV1 (an `av1_nvenc` encode with every option a conversion gives). `hevc_nvenc` (`hevc_nvenc_args`) encodes at constant quality: `-rc vbr -cq <crf> -b:v 0`, preset `p7`, tune `hq`, `-multipass fullres`, 20 frames of lookahead, spatial AQ (strength 15), temporal AQ when the GPU has it, 3 B-frames (`b_ref_mode middle`) when it has them (none on Maxwell and Pascal), 3 references, a keyframe every 250 frames, `hvc1` tag, and Main 10 (`p010le`) when it encodes 10 bits, else Main (`nv12`: Maxwell GPUs encode HEVC in 8 bits only and FFmpeg refuses Main 10 there). Level 5.1: without a level NVENC picks the lowest the picture allows (4 for 1080p) and caps the bitrate to it (12 Mb/s), whatever `cq`; 5.1 caps at 40 Mb/s and is what 4K players decode. Only when the output is known to fit: a source beyond 5.1 (4K above 60 fps, above 4K, its sides counted in whole blocks of 64 as NVENC does, a side above 8444: `fits_hevc_level_51`), one ffprobe can't read, or a conversion that resizes, pads, reframes or changes the frame rate gets no level, and NVENC picks the one the output needs (it refuses 5.1 beyond it). `av1_nvenc` (`av1_nvenc_args`) takes the same options, every GPU encoding AV1 having them all: 10 bits (`p010le`), temporal AQ, 3 B-frames as references, a keyframe every 250 frames, and level 5.1 under the same rule (`fits_av1_level_51`: the same sample counts and bitrate caps, and no side above 4352, the level's height cap, as the conversion applies the file's rotation); its `cq` is on SVT-AV1's 0 to 63 scale. No `-qmin`/`-qmax` (they pinned the quality around `cq`) and none of the x264 options NVENC ignores. Without `crf`: `cq` 28 for `hevc_nvenc`, 26 for `libx265`, 24 for H.264, 32 for AV1, either encoder (`default_crf`).

### Target quality (`vmaf`)

`VideoConvertRequest::vmaf` asks for a quality instead of a `crf`: the VMAF score (0 to 100) the converted video must keep against its source, 95 being no visible difference. The server's converter (`src/tools/video_tools/vmaf.rs`, called by `convert_element`) finds the highest `crf` keeping it before the conversion, which then runs with that `crf` (the request's `crf` is replaced, and the `convert_progress` events carry it). While it measures, its `convert_progress` events say `measuring: true` (status `processing`) with `percent` how far the measure is: samples scored out of those of 3 `crf` (more once it scores more), never going back, below 1; the conversion's own events follow, from 0, without `measuring`, their time left counted from the conversion's start (not the measure's).

- **Accepted** (`vmaf::check_request`, at `convert`): a target in (0, 100]; for the server's converter, only on a plain re-encode: codec H.264, H.265 or AV1, and no size, crop, aspect ratio, frame rate, overlay, texts or cut (the samples compare frame to frame with the source). Anything else is refused with `400` (`InvalidParams`, a short technical message: `vmaf: <value>`, `vmaf: not a plain re-encode`). A plugin's conversion takes any request; only a plain re-encode is measured (see below), another is sent as it is.
- **Samples**: 4 of 4 s, centered at 1/8, 3/8, 5/8 and 7/8 of the video; a video shorter than 20 s is one sample, the whole video (the length is the picture's own when the container says it: the sound may last longer). Each is encoded with the conversion's own settings at the `crf` tried, video only, from the same source file and stream (the one FFmpeg converts: the largest picture, a stream marked default counting 5 million pixels more, a cover only without anything else, `converted_video_stream`; the score reads it too) (`-ss` and `-t` on the input: frame-accurate, the frames the score reads), not rotated (a GPU decode can't be; the score reads both as coded), into a folder of the library's `.cache` (where the conversion writes, removed after, swept by `TempFilesTask` after a crash). With NVENC, samples are decoded by the GPU too (NVDEC, `-hwaccel cuda`, into the encoder's pixel format); a source NVDEC can't decode (4:4:4, 10-bit H.264) goes back to the CPU for the rest of the search. The next sample is encoded while one is scored.
- **Score**: `libvmaf` against the source decoded from the same position and length, both at their own size (never scaled) and as coded (`-noautorotate`: a phone video's rotation applied to one only gave a size mismatch, or a score of 0 upside down), up to the end of the shorter (`shortest=1`: a frame left over is not scored against a repeated one), both in 10 bits, each frame given its number as timestamp (the containers' own timestamps round differently, which paired a frame with its neighbor every few frames), every second frame scored (`n_subsample=2`), one thread per core up to 16. Model `vmaf_v0.6.1` for a picture of 1080p or less (shorter side up to 1080 lines), `vmaf_4k_v0.6.1` above: a 4K source is scored at 4K, as downscaling it would hide the loss of fine detail a 4K screen shows. The score is the pooled mean of libvmaf's JSON log.
- **Rule**: a `crf` passes when every sample's mean VMAF keeps the target. Ranges: 16 to 51 for H.264 and H.265 (the end of the x264, x265 and NVENC scale), 16 to 63 for AV1 (SVT-AV1 and `av1_nvenc`), so a low target (a small file for phones, VMAF 85) is reached too. The search starts from the target: the encoder's default `crf` (about VMAF 95) moved one `crf` per point of target (VMAF 85 starts 10 above it, 99 starts 4 below; `start_crf`). It then guesses where the worst sample's score crosses the target from a line through the two scores nearest the target (a point per `crf` assumed while one is known: real videos lose about 0.9 to 1.6 near the targets), kept between the highest passing and the lowest failing `crf`, and ends once the highest passing `crf` is next to the lowest failing one (or an end of the range is reached): usually 2 to 4 `crf` scored, 8 at most; scores too irregular to interpolate are halved instead (after 4 guesses, a flat slope, or a line between a passing and a failing `crf` pointing beyond them with more than 5 left between: a score falling faster near the end of the range would otherwise creep one `crf` at a time). None passing gives 16, the lowest of the range. Each `crf` costs about 4 sample encodes (about 30 s for a 4K source on an RTX 3090).
- **Fallback**: an FFmpeg without `libvmaf` (looked once per FFmpeg installed), a video of unknown length or a measure failing: the conversion uses the request's `crf` (or the default) and the server logs it. Cancelling stops the search between and during sample encodes and scores, like the conversion.
- **A plugin's conversion** (`src/model/convert_quality.rs`): the server measures it too, before the plugin gets the job, in two steps: an estimate with its own encoder, then short tries on the plugin's. The job stays queued meanwhile, its events saying `measuring: true` (status `processing`), then `queued` again until the plugin takes it. One plugin job is measured at a time, beside the server's own conversion, once its plugin has room for it. The jobs of a plugin start in the queue's order, each taking a place, a measure too (its samples are encoded there); one that can't be measured yet lets the next go. The source is read through the server's own media route (a library in a plugin's storage or encrypted works too), the samples written in the server's `.cache`. **The estimate** is the search above, run with the encoder this server has, which may not be the plugin's: the plugin says which codecs it encodes in hardware (`videoCodecsHw`), and between NVENC and a software encoder the `crf` found is moved by a fixed number (`crf_for_encoder`: NVENC keeps the same quality 7 `crf` higher for H.265, 5 for H.264). An estimate, a few VMAF points off at times: measured on four videos, the gap went from 5.5 to 9.4 for H.265 and 3.1 to 7.9 for H.264. AV1 has no such number: from SVT-AV1 to `av1_nvenc` (an L4) it went from -4.8 to 16.3. So for an AV1 the plugin encodes in hardware, a server whose GPU encodes H.265 and not AV1 measures the samples in H.265 (`measuring_codec`) and adds 10: between the two NVENC encoders the gap stayed within 7.8 to 12.7. A server without NVENC measures with SVT-AV1 and keeps the `crf` as found, the roughest estimate. **The tries** (`test_crf_on_plugin`) correct it with the plugin's own encoder, whatever it is: the samples are cut from the source without re-encoding (`CutSamples`: from the keyframe before each place, joined in one file, their rotation dropped; more than 60 s in all, a video with few keyframes, is not tried), and the plugin encodes that file as an ordinary small job (the job's settings, without sound, denoising nor `vmaf`) at the estimate. The server downloads the result and scores each sample (one frame out of 3); a result without the same frames at the same times can't be paired and is an error (a variable frame rate loses some; the frames of an open GOP that a cut leaves undecodable are not counted). 3 tries at most, ended by one that keeps the target by less than a point (`PLUGIN_TESTS`); without any keeping it, the next guess is used. The plugin downloads the samples from `GET /convert-samples/:id`, without sign-in: an id of 40 random characters, gone once the tries end. A plugin that fails, or hasn't encoded them in 10 minutes, leaves the estimate. The small job is cleaned from the plugin once ended; one that fails or is given up is cancelled first, and one the plugin can't cancel keeps its place there until it ends (`plugin_convert_leftovers`), 2 hours at most or until its status can't be read for 3 minutes. The `crf` replaces the request's, `vmaf` stays in it; not measurable, the request keeps its own. Removing the job stops its measure, the plugin's try cancelled, and one lasting 2 hours (a source that stalls) is given up, keeping the estimate if it was found; a server restarted meanwhile measures again.
- The chosen `crf` is in the log (`VMAF <target>: crf …`), the scores of each `crf` too with `REDSEAT_LOG_DEBUG=true` (`VMAF of crf …`).
