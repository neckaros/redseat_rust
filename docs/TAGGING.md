# AI image tagging

The server can run ONNX tagging models on photos and video frames and add the tags they
see to the media, under `ai/<name>` (`ai/<model id>/<name>` for a built-in model). A
model is an image classification plugin (`PluginType::ImageClassification`) assigned to
libraries: one of the built-in models (downloaded on first use), or a `.onnx` file
installed by hand in the plugins folder with its tag list beside it.

## Where the code is

| Part | Location |
| --- | --- |
| Loading and running a model (`Tagger`), error type, tag types | `src/tools/tagging/mod.rs` |
| Where a model runs, GPU or CPU (shared with the face models) | `DeviceSession` in `src/tools/onnx.rs` |
| The model description | `src/tools/tagging/description.rs` |
| Image to input tensor | `src/tools/tagging/preprocess.rs` |
| Tag list and thresholds files | `src/tools/tagging/labels.rs` |
| A tag list read alone, without the model (names by id, ids by name), cached per file | `src/tools/tagging/tag_list.rs` |
| Built-in models: descriptions, pinned files, download | `src/tools/tagging/builtin.rs` |
| Pinned, checked model file downloads (shared with the embeddings) | `src/tools/model_files.rs` |
| Built-in models as plugins (`tagger:<id>`) | `src/plugins/taggers.rs` |
| The model a plugin row runs (built-in or custom) | `src/model/plugins/taggers.rs` |
| Tagging a media, writing its tags | `prediction_with_video_images` in `src/model/medias.rs` |
| AI tags: ids, folders, merging | `get_ai_tag` in `src/model/tags.rs` (see "AI tags") |
| What each model did, versions, start dates, status, re-tagging, removing a model's tags, the backend (`TaggingBackend`) | `src/model/tagging.rs` |
| Tables and queries of the pass, of re-tagging and of the removal | `src/model/store/sql/library/tagging.rs`, migrations `072 - MEDIA TAGGING.sql` and `073 - TAG DELETE.sql` |
| The one-time legacy step (needs both databases) | `apply_tagging_legacy` in `src/model/store.rs` |
| The background pass | `src/tools/scheduler/tagging.rs` |
| Managing a model's tags: listing its ids, moving one to a tag, copying another model's choices | `src/model/model_tags.rs` |
| Who gave a score (`media_tag_mapping.model`), migration `074 - MAPPING MODEL.sql` and its backfill | `ADD_MEDIA_TAG` in `src/model/store/sql/library/medias.rs`, `backfill_mapping_models` in `src/model/store/sql/library/tagging.rs` |
| Routes | `src/routes/medias.rs` (`/tagging/...`) |
| API types (`MediaTaggingStatus`, `TaggingProgressMessage`, `ModelTagsPage`...) | `domain::tagging` of the shared crate `rs-plugin-common-interfaces` |

`src/tools/tagging/` is self-contained on purpose, like `src/tools/embedding/`: it imports
nothing from `crate::model`, the routes or the store, and has its own error type
(`TaggingError`).

## How a media is tagged

1. Every image classification plugin assigned to the media's library is loaded once
   (`Tagger::load_async`) and run on the photo, or on each frame of a video. One model
   is loaded at a time and let go once it tagged the media (the GPU is shared). A
   built-in model whose files are still downloading is skipped. Which models can run is
   settled before the media is read: when none can (every one still downloads), the
   photo is not read nor the video frames taken, and the media gets no tags.
2. Each tag kept is added to the media with its probability as confidence, rounded and
   held between 2 and 100 (1 marks a person's choice), and the model's id prefix as the
   mapping's `model` (see "Who gave a score").
3. Before a model writes its tags on a media, the tags it gave the media before are
   taken off (see "Tagged again"), so a media tagged again keeps only what the model
   gives now. The model runs on every image first: one that fails on an image writes
   nothing and leaves the media as it was.
4. Once a model wrote its tags on a media, the media is recorded as tagged by that
   model (see "The tagging pass"), so the pass does not tag it again. Nothing is
   recorded when the tags are only shown, not written (`/predict` without inserting
   them), nor for a media with no image to look at. Tagging a media, `/predict`
   included, takes write access to the library: a user who can only read it runs no
   model and charges no media a failed attempt. A share link to one file of the
   library is not enough either, nor for the routes of the tagging pass (status,
   process, clearing a start date).
5. A media has one mapping per tag (`ADD_MEDIA_TAG` in
   `src/model/store/sql/library/medias.rs`). When a model's tag already has a score on
   the media from a model (another model, another frame), the higher score stays, with
   its model. A mapping without a model (a person's choice, an import's) is never
   replaced by a model's score. The rule is in the query itself, so it also holds for a
   tag given twice in one update and for updates that run at the same time.

### Who gave a score

Each mapping of a media to a tag says which model gave its score: `model`, the model's
id prefix (`wd-v3`, `ram-plus`, `wd-v1-4-tags`), the start of its tag ids. **A score
with a model is the model's; everything else is a person's** (or a tag found during an
import, written with 100). `confidence` stays the score shown.

- A model's write sets `model`. A write without one (any client's add, an import's)
  never names a model, whatever the client sent: a tag a client adds is a person's.
- A person's add replaces a model's mapping: that is how a person validates a model's
  tag (added again without a score). Against a person's mapping, a confidence of none
  or 1 is written as given, and no other score replaces it, the higher score staying.
- Two models scoring one tag on one media keep one mapping: the higher score's, with its
  model.
- A media's tags are read with it (`MediaItemReference::model`, JSON `model`), so a
  client shows the validate check on any model's score, 100 included, and names the
  model. A confidence of 100 without a model is a person's: read without `conf`.

Library database version 74 (`074 - MAPPING MODEL.sql`, the work done in Rust by
`backfill_mapping_models` in one transaction with the version) adds the column, with a
partial index on it (`WHERE model IS NOT NULL`), and gives the scores there are their
model, one plain rule per mapping with a confidence of 2 to 99 (100, 1 and none were
always a person's or an import's, and stay without a model):

1. the model whose ids the tag holds, when it holds ids of exactly one model;
2. else the model that tagged that media (its `media_tagging` rows, the plugin path
   turned into its id prefix), when exactly one did;
3. when several did, the one among them whose id the tag holds, else the one with a
   `legacy` row;
4. else none: unknown is kept as a person's, never removed.

The models are the known prefixes (`wd-v1-4-tags`, `wd-v3`, `ram-plus`) and those of the
models that tagged medias of the library, whose ids still among alternative names move
to `otherids` first; another entry of `otherids` (a plugin's id, `tmdb:...`) names no
model. An id is a model's by one rule, everywhere: `<prefix>:<tag id>`, the tag id not
empty and without `:` (`model_tag_id_of`); `foo` never owns `foo:bar:7`, an id of a model
`foo:bar`.

The backfill only fills rows without a model. A library older than version 72 learns
which models tagged its medias only once the plugins are known (`apply_tagging_legacy`,
after the migrations): while its legacy marker (`tagging_legacy_pending`) is there, the
migration skips the backfill, and `apply_tagging_legacy` runs it in the transaction that
writes those `legacy` rows, every model known (run before, a tag holding `wd-v3:1` and
`custom:5` would look like `wd-v3`'s alone, its scores given `wd-v3` for good). A
mapping or tag without an id (an old database's) is skipped. The medias whose scores it
gives a model are marked modified, in the same transaction and one statement (an UPDATE
of a mapping fires no trigger), so clients syncing by `modified` read their tags again,
with `model`.

### Tagged again

A media can be tagged again by a model: re-tagged (see "Re-tagging"), processed again,
or tagged by hand (`/predict` writing its tags). The model's earlier scores are taken
off the media and its new ones written in one transaction (`replace_media_model_tags`):
every mapping whose `model` is this model's id prefix (see "Who gave a score"), never a
person's choice nor another model's score. A media or tag deleted meanwhile gets no row
(`ADD_MEDIA_TAG` checks both exist). Nothing is taken off a media with no image to look
at.

Before that, the ids of the models assigned to the library still among alternative
names (a custom model's, written before ids were kept apart, under a prefix migration
070 did not know) move to `otherids`, as before a re-tag, so the model finds its tags by
id. This is done once per library and set of assigned models for the server run
(`TaggingService::moved_ai_ids`), not for every media.

The model runs first. Its earlier tags are taken off, the new ones written and the
media recorded as done under the library's tagging write gate (`tagging_write_gates`),
once checked that the model is still assigned to the library. A removal of the model's
tags (below) holds the same gate: a model taken off the library while it ran on a
media writes nothing back, and records nothing (`ModelTagging::NoLongerAssigned`). A
failure to read a media's images is recorded under the gate too, only while the model
is still assigned: no failure row comes back after a removal.

With events on (`/predict`), a media whose tags changed (added, or only taken off) gets
one media event.

## CPU or GPU

A model runs on the GPU in a `gpu` build (`cargo build --release --features gpu`, the
WebGPU provider of ONNX Runtime, see `EMBEDDINGS.md` "GPU" for the libraries it needs),
else on the CPU with 4 threads (RAM++ always, see below). `DeviceSession`
(`src/tools/onnx.rs`) decides, the same way for the face models:

- The GPU is tried when the build has it and its library is there
  (`tools::onnx::gpu_supported`). A model the GPU fails to load is loaded on the CPU.
- A run that fails on the GPU (lost, out of memory: the GPU is shared with other
  programs) says nothing about the image: the model moves to the CPU for the rest of
  its run, and the image goes through it there. The next model loaded tries the GPU
  again (a model is loaded for each media).
- The log says where the models run, once, and again only when it changes ("Tagging on
  the GPU", "Tagging on the CPU, the GPU failed: ...").
- `REDSEAT_TAGGING_CPU=true` keeps the tagging on the CPU (`REDSEAT_FACES_CPU=true` the
  face models). Like any environment variable, it takes a restart.

Measured on a Ryzen 5 5600X and an RTX 3090 (release build, `builtin_gpu_matches_cpu`
and `faces_gpu_match_cpu`), on a video's worth of frames at 512 pixels:

| Model | CPU: time, CPU used | GPU: time, CPU used | Results |
| --- | --- | --- | --- |
| WD v3, 22 frames | 20.2 s, 56.8 s | 3.8 s, 1.9 s | the same tags |
| RAM++, 22 frames | 25.0 s, 73.5 s | 40.2 s, 60.0 s | other tags at their thresholds |
| Face models, 20 images | 8.3 s, 7.6 s | 2.6 s, 1.8 s | the same boxes and embeddings |

So **RAM++ stays on the CPU** (`BuiltinTagger::device`): its INT8 layers (integer matrix
products, `MatMulInteger`) have no GPU kernel and go back to the CPU anyway, with the
image copied back and forth. A custom model tries the GPU; a quantized one may be slower
there, which `REDSEAT_TAGGING_CPU` settles. A model's load takes 3 to 4 s on either.

## AI tags

Each tag a model gives has an id, `<model>:<tag id>`: `wd-v3:212816`, `ram-plus:17`, or
for a custom model its file name, `wd-v1-4-tags:475775`. Every AI tag keeps that id in
its `otherids` (the JSON array of `key:value` entries tags already have for plugin ids),
never among its alternative names: an id is no name to show or to look up. A tag can hold
several ids, also of one model: merging `ai/wd-v3/dog` and `ai/wd-v3/puppy` into one's own
"Dog" gives it `wd-v3:1` and `wd-v3:2`. An AI id is therefore appended when missing (exact
match), never written with `OtherIds::add`, which replaces the entry of the same key.
`get_ai_tag` looks for a model's tag in order:

1. **By id**: the tag whose `otherids` hold the id, wherever it is in the tree
   (`get_tag_by_otherids`: an exact, case-sensitive match of a text element of the JSON
   array, never a pattern; a row whose `otherids` is not a JSON array is skipped).
2. **By id among alternative names**: the tag whose name or alternative name is exactly
   the id (the lookup ignores the case, the id found must not). Ids were written there
   before; the id is moved then, out of the alternative names and into `otherids`, so
   the next time it is found by step 1. This catches the ids the migration below
   leaves, such as those of a custom model named after another file.
3. **By path**: `ai/<name>` for a custom model, `ai/<model id>/<name>` for a built-in one
   (`ai/wd-v3/dog`, `ai/ram-plus/dog`), its name or one of the model's alternative names
   for that tag. A tag found there without the id (made before ids were written) is
   given it then, so the next time it is found by id. A folder found there (a tag with
   child tags: a custom model predicting a tag named `wd-v3` finds the folder
   `ai/wd-v3`) is no AI tag: it is never given the id, and that prediction is skipped
   with a log line.
4. **Made**: at that path, with the model's alternative names and the id in `otherids`.
   The folders on the way (`ai`, `ai/wd-v3`) get no alternative names and no id.

The folders of a path (`get_or_create_path`) are found by their name only, ignoring the
case, never by an alternative name, and the first one among root tags only: `ai` finds a
root tag named `AI`, never a tag named `ai` elsewhere in the tree nor an AI tag named
`ai`. Only the last element is matched on its alternative names too, under its folder.
A tag looked up by name (`TagQuery` `name`) matches a whole name or alternative name,
case-insensitive, and `_` or `%` in it are no wildcards.

`get_ai_tag` runs one call at a time per library (a `tokio::sync::Mutex` per library,
`ModelController::ai_tag_locks`): two medias tagged at once never make the same folder or
tag twice.

Giving a tag its id keeps it generated or not, as it was; so does any store update that
leaves `generated` out. The API's tag update (`PATCH /libraries/:libraryid/tags/:id`)
still makes a tag not generated when the request leaves `generated` out: a person's edit
makes the tag theirs. So does a merge (`PATCH .../tags/:id/merge`, `merge_tag`, only run
for a person's request): the tag receiving it is no longer generated, and removing a
model's tags keeps it. Moving the last alternative
name out leaves `alt` `NULL`, never an empty string.

**Merging into one's own tag.** Merging an AI tag into another tag (`merge_tag`) copies
its name and alternative names onto the target, and appends each of its `otherids`
entries the target lacks (plugin ids alike). Its medias move with the rule of any write
(`ADD_MEDIA_TAG`): a person's choice on either tag wins over a model's score, between
scores the higher stays, with its model; its books likewise (a book's tag without a
confidence is a person's); channels, movies and shows keep the target's row. Rows are
replaced and deleted, never updated, so the medias and books are marked modified, and
each media and book that had the merged tag gets an `Updated` event. Its child tags
move under the target with their relations, as a tag move does (their paths and their
descendants' follow); a child named as one the target already has is kept beside it
(names are not unique among siblings). The whole merge (the target's names, ids and
`generated`, the relations, the children moved, the deletion of the merged tag) is one
transaction (`SqliteLibraryStore::merge_tag`). A share link to one file never changes
the library's tags (a merge, an edit, a deletion, a tag made, an AI tag made or found
for a prediction: `check_library_wide_access`), nor lists or reads them through the tags
routes: it gets that file's tags with the file. A merge into
the tag itself or one of its descendants is refused (400) before anything is written.
Every merge, the tags route's included, holds the library's tagging write gate (write),
then its `get_ai_tag` lock, always in that order: no model writes its tags or makes a
tag meanwhile, and no removal, move nor copy runs. The model's next prediction of that tag finds
the target by id (step 1) and adds it to the media: no new `ai/` tag comes back.

**Ids moved out of the alternative names.** Library database version 70
(`070 - AI TAG IDS IN OTHERIDS.sql`, the work done in Rust by `move_ai_ids_to_otherids` in
`src/model/store/sql/library/tags.rs`, in one transaction with the version) moves, once,
every alternative name that is an id of a known prefix followed by digits
(`wd-v1-4-tags:<digits>`, `wd-v3:<digits>`, `ram-plus:<digits>`) into the tag's
`otherids`, appended when missing. Every other alternative name stays, in its order;
empty segments (`|wd-v3:5|`) are dropped, and a tag left without any has `alt` `NULL` (no
empty separator). A tag whose `otherids` cannot be read is
left as it is. A library without such ids is not changed.

**One folder per built-in model.** Two built-in models never share a tag by name:
`ai/wd-v3/dog` and `ai/ram-plus/dog` are two tags. To see them as one, merge one into
the other, or both into a tag of one's own; a media given the tag by both keeps the
higher score (step 5 of "How a media is tagged"). Custom models keep `ai/<name>`, so the
tags they made before are found by path and given their id.

## The model description

`ModelDescription` says everything the engine needs to know about a model:

| Field | Values |
| --- | --- |
| `id_prefix` | Start of the tag ids, `<prefix>:<tag id>` |
| `layout` | `Nhwc` (`[1, h, w, 3]`) or `Nchw` (`[1, 3, h, w]`) |
| `input_size` | Side of the square input; `None` reads it from the model's input shape |
| `color` | `Rgb` or `Bgr` |
| `normalization` | `None` (0 to 255), `Centered` (`(v - 127) / 128`), `MeanStd` (`(v / 255 - mean) / std`, in the model's channel order; `Normalization::IMAGENET`) |
| `square` | `Pad` (default: resized so the long side fits, then padded with white), `Resize` (stretched), `CenterCrop` (the centred square, the rest lost) |
| `activation` | `Probabilities` (already 0 to 1) or `Logits` (a sigmoid is applied) |
| `tag_list` | `WdCsv` (`tag_id,name,category[,count]`, a first line whose second column is `name` is a header and skipped, any other first line is a tag; category 9 rating, 4 character, anything else general) or `PlainList` (one name per line) |
| `thresholds` | A `global` threshold and one per category; a tag's own threshold, from a thresholds file, wins over both |

Transparent parts of an image are put on white before anything else. In a tag name `_`
stands for a space and `|` separates alternative names. A line of the tag list or of the
thresholds file that is empty, or a name left empty once read (such as `|_|`), keeps its
place with no tag (the output scores are matched by index). A byte order mark at the
start of either file is ignored, and a threshold must be a finite number.

`TaggingFiles` holds the paths: the model, its tag list and an optional thresholds file
(one number per line, as many lines as tags).

## Built-in models

| Model | Plugin path | Tag ids | Folder in `<config dir>/models/` | Download |
| --- | --- | --- | --- | --- |
| WD SwinV2 Tagger v3 (`SmilingWolf/wd-swinv2-tagger-v3`, Apache-2.0) | `tagger:wd-v3` | `wd-v3:<Danbooru id>` | `wd-swinv2-tagger-v3` | 468 MB |
| RAM++, Recognize Anything Plus (Apache-2.0), dynamic INT8 | `tagger:ram-plus` | `ram-plus:<line>` | `ram-plus-int8` | 873 MB |

**WD v3**: `model.onnx` and `selected_tags.csv` (with a header). NHWC 448, BGR, 0 to 255,
padded with white, probabilities. Thresholds 0.35, characters 0.85 (the defaults of its
official demo, the `SmilingWolf/wd-tagger` space). Rating tags (category 9) are kept as
tags, as for custom plugins.

**RAM++**: about 4,585 everyday tags for photos (objects, scenes, actions). The model
is anakhiu's dynamic INT8 quantization (`anakhiu/ram-plus-onnx-int8`) of
CannotFindObject's ONNX export (`CannotFindObject/RAM_ONNX`) of the official weights;
the tag list (`ram_tag_list.txt`, `PlainList`) and the per tag thresholds
(`ram_tag_list_threshold.txt`) are the official files of the `xinyu1205/recognize-anything`
repository. NCHW 384, RGB, ImageNet mean and std, stretched to the square as the
official `ram/transform.py` does (`SquareMode::Resize`), logits. Every tag has its own
threshold (most at 0.65; ten at 1.0 are switched off); 0.68 is only the default of the
official code. On six photos the INT8 export gave the tags of the fp32 one (1.86 GB)
but for a few at their threshold, at half the size, loaded in 2.2 s instead of 5 s and
tagged a photo in about 2.1 s instead of 3.4 s (debug build on a Ryzen 5 5600X CPU,
decoding and resizing included).

Both run like the custom models, on the GPU when it can be used (see "CPU or GPU").
Each puts its tags in its own folder,
`ai/wd-v3/` and `ai/ram-plus/` (see "AI tags").

### Downloads

Each file is pinned to one commit of its repository and checked against its SHA-256
(`src/tools/model_files.rs`, also used by the embedding model). A file downloads into
`<name>.tmp` first and is renamed once checked, so a cut download never looks complete.
On any failure (a refused status, a cut or stalled transfer, another checksum, a failed
rename) the `.tmp` is closed and removed. Downloads use one client that gives up after
30 seconds without a connection or 60 seconds without new bytes; there is no total
timeout, so a large file on a slow link still finishes.

The first media tagged with a built-in model that is not downloaded starts the download
in the background, with a log line (`Downloading the ... tagging model (... MB) into
...: medias tagged meanwhile skip it`), and the model is skipped for that media and the
ones after until the download ends. One download runs per model at a time, however
many medias ask (the files are looked for again under the lock, so a download that
just ended is not started again). A download that failed is logged and tried again
15 minutes later at the earliest, so a lasting failure is no loop; a download that
stops without an answer (a panic, its task aborted) counts as failed. A media
imported while the model was downloading is tagged by it later, by the tagging pass.

### Assigning a built-in model to libraries

The built-in models are always in the plugin list (`GET /plugins`), not installed. An
admin installs one like a wasm plugin (`POST /plugins/install` with its path,
`tagger:wd-v3` or `tagger:ram-plus`, and kind `imageClassification`): that gives it a
plugin row. Installed again, it answers the row it has, so a model never runs twice on
a media. With a filter, the list shows a built-in not installed only when it has no
row, never among a library's plugins (`?library=`), and only with its kind
(`?kind=imageClassification`). Its `libraries` (`PATCH /plugins/:id`) say which libraries it tags (see
"Assigning a model, only for new medias"). Removing the row (`DELETE /plugins/:id`) stops it; the
downloaded files stay in the models folder.

## Image classification plugins installed by hand

Any other plugin row maps to `ModelDescription::custom`: NHWC, size read from the model, the
plugin's `bgr` and `normalize` settings (`normalize` is `Centered`), probabilities, a WD
CSV named like the model (`.csv` beside the `.onnx`), and a global 0.3 threshold. The tag
ids start with the model's file name (`wd-v1-4-tags:<id>`).

## The tagging pass

A model tags the medias imported while it is assigned to their library. The tagging
pass tags the others: the medias a library held before the model was assigned, and
those imported while a built-in model was downloading. A built-in model that changes
does not tag the library again by itself: that only happens when asked (see
"Re-tagging").

### What each model did

Per library database (migration 072):

```sql
CREATE TABLE media_tagging (
    media_ref TEXT NOT NULL,
    model TEXT NOT NULL,     -- plugin path
    version TEXT,            -- version that tagged it; NULL: never tagged
    tagged INTEGER,          -- ms
    attempts INTEGER NOT NULL DEFAULT 0,
    attempt_version TEXT,    -- version the attempts were made with
    error TEXT,              -- last error
    attempted INTEGER,       -- ms, last failed attempt
    PRIMARY KEY (media_ref, model)
) WITHOUT ROWID;

CREATE TABLE tagging_models (model TEXT PRIMARY KEY NOT NULL, start INTEGER) WITHOUT ROWID;
```

A model is keyed by its plugin path (`tagger:wd-v3`, `wd-v1-4-tags.onnx`), never by
its plugin row id: removing and installing it again keeps what it did. A trigger
deletes the rows of a media with it.

A row with a version means the model **really tagged** the media: its tags are on
it. Nothing else writes one. The version is:

| Model | Version |
| --- | --- |
| Built-in | `<id>/<12 hex>`: a SHA-256 of the names and checksums of its pinned files and of its description (`BuiltinTagger::version`, now `wd-v3/385e7f992534` and `ram-plus/18597052ff29`). Moving the model to other files, or changing its description, changes it. The medias it tagged before stay done, counted as `outdated` in the status, until someone asks for them to be tagged again (see "Re-tagging"). The test `versions_are_pinned` holds the values, so it never changes by accident. |
| Installed by hand | `custom`, always: replacing the `.onnx` does not tag the library again, and its medias are never outdated. |
| Recorded at the upgrade | `legacy`, see below. Never outdated. |

A media is done for a model once it has a row with a version, whatever the version.

A failure is counted on the row (`attempts`, `error`), with the version it was made
with: a new version starts its attempts again (a media given up on is tried again by
the new version). A success forgets them.

### Libraries that existed before

The medias a library held before version 72 were tagged at import by the models
assigned to it then. So, once per library, they are recorded as done (`legacy`) for
each image classification model assigned to the library at that moment, photos and
videos, and the pass leaves them alone. A model assigned later tags them like any
other library's. A `legacy` row is never outdated: a re-tag of the outdated medias
leaves them as they are, only a re-tag of `all` tags them again.

Which models are assigned is in the server database, which a library migration
cannot read: migration 072 only leaves a marker (`tagging_legacy_pending`) in a
library that held medias before, and `SqliteStore::apply_tagging_legacy` writes the
rows when the library database is opened (at startup, or when a library is loaded
again), in one transaction with the removal of the marker. It never runs twice, and
a library created since has no marker. A client-side encrypted library gets no
rows (its medias were never tagged: the server cannot read them), only the marker
removed.

### Pending medias

For each library and each model assigned to it, a photo or video is pending when:

1. it has no row saying the model tagged it, in any version (or `legacy`);
2. the model has no start date in the library, or the media was added after it;
3. it has not failed 3 times with this version (`TAGGING_MAX_ATTEMPTS`).

`get_medias_pending_tagging` is the queue, newest first. A media that failed comes
after the others, and is tried at most once per pass.

### Assigning a model, only for new medias

A model is assigned to libraries with `PATCH /plugins/:id` (`libraries`,
`addLibraries`). By default, a library the update newly assigns the model to has all
its medias tagged in the background. With `onlyNewMedias`, only its medias added from
now on are:

```
PATCH /plugins/{pluginId}
{ "addLibraries": ["<library id>"], "onlyNewMedias": true }
```

One model per id prefix in a library: an assignment is refused (409 Conflict, naming the
model already there) when the library already has a model of the same path or the same
id prefix (`wd-v3.onnx` and the built-in `tagger:wd-v3`): the two would replace each
other's scores, and removing one's tags would take the other's
(`check_tagging_prefix_free_in`, for image classification plugins only). Checked before
anything is written, on `POST /plugins` (a model added already assigned to libraries,
against every model but none of its own) and on `PATCH /plugins/{id}` (the libraries it
newly gets; every library of the row when the update changes its path or makes it an
image classification model; the row itself never counts).

The choice is the model's **start date** in the library (`tagging_models.start`): now
with `onlyNewMedias`, none without. It is written before the assignment itself, so a
pass that sees the model on the library always sees its start date too: there is no
moment where the pass starts on the older medias. It applies to the libraries the
update assigns the model to, never to those it already had. A model taken off a
library and assigned again makes the choice again. A newly assigned model has a pass
queued on its libraries at once. A model created with libraries (`POST /plugins`) is
assigned as without `onlyNewMedias`: a start date left by an earlier row of the same
path is cleared.

To have the older medias tagged after all, clear the start date (a full pass, queued
at once):

```
DELETE /libraries/{libraryId}/medias/tagging/models/{pluginId}/start
```

Library admin only; it answers the status below.

### The pass

The `Tagging` scheduler task runs every 10 minutes, and when queued by the routes.
A pass asked for while one runs (another library assigned, the routes below) makes
the running one go over every library once more when it is done. One pass runs at a
time, over the libraries one after the other (the client-side
encrypted ones are skipped: the server cannot read them), and in each library over
its models one after the other, by plugin path:

- A model with nothing pending is skipped, unloaded.
- A built-in model whose files are missing starts their download and is skipped: its
  medias wait for a later pass.
- The model is loaded once for its pass and let go when it ends, before the next one
  loads (one model in memory at a time; the GPU is shared with other programs). A
  model that cannot load ends its pass (`failed`) without charging any media.
- Medias are read 20 at a time from the queue. The images of the next 2 medias are
  read while the model is on the current one; each media is tagged and recorded in
  the order of the queue. Taking the model off the library stops the pass once the
  media in progress is done (`stopped`), and so does deleting the library. A media
  whose write finds the model taken off meanwhile is neither counted as tagged nor
  announced, and the pass stops there (`stopped`).
- After 5 failures in a row (a file that cannot be decoded, or a media deleted while
  the pass ran, does not count) the pass leaves the model until the next pass
  (`interrupted`). So does a chunk that comes back unchanged: nothing in it could be
  tagged nor recorded as failed (the library briefly unreadable).

A media is tagged from the same images as at import: a photo from its stored
thumbnail (at most 512 pixels on its long side, larger than the inputs of the
built-in models, 448 and 384), a video from its thumbnail and frames taken along it
(`video_processing_images`), each scaled by FFmpeg to fit in 512 pixels before it leaves
it (`get_video_thumb`): a 4K frame written whole as a PNG, then decoded and scaled by the
server, took more CPU than the models on 4K videos. The face scan reads the same frames. Its tags are written as at import, then one `medias`
event (`Updated`) is sent for the media. Progress is sent as `tagging_progress`
events (see `SSE.md`).

### API

Under `/libraries/{libraryId}/medias`:

`GET /tagging/status` (library read access):

```json
{
  "running": false,
  "models": [
    {
      "plugin": "plugin-id",
      "path": "tagger:wd-v3",
      "name": "WD SwinV2 Tagger v3",
      "version": "wd-v3/385e7f992534",
      "start": 1797000000000,
      "model": "available",
      "total": 12000,
      "done": 9000,
      "outdated": 0,
      "pending": 48,
      "failed": 2,
      "skipped": 2950
    }
  ]
}
```

| Field | Meaning |
| --- | --- |
| `running` | A tagging pass is running on the server, for any library. |
| `start` | The model's start date in the library (ms); left out when every media is tagged. |
| `model` | `available` (its files are there), `downloading` (a built-in model downloading), `missing` (a built-in model not downloaded yet, or the model or tag list file of a model installed by hand gone). |
| `total` | The photos and videos of the library. |
| `done` | Tagged by the model, in any of its versions, or recorded at the upgrade. |
| `outdated` | Of `done`: tagged by an older version of the model (not recorded at the upgrade). Tagged again only when asked (`/retag`). Always 0 for a model installed by hand. Read as 0 from a server without it. |
| `skipped` | Not done, added before the start date: left alone. |
| `failed` | Not done, given up on after 3 attempts with the current version. |
| `pending` | The rest: what the pass still has to tag. |

The same models are in the library stats (`processing.tagging`, see
`LIBRARY_STATS.md`).

`POST /tagging/process?retryFailed=false` (library admin): queues a pass on the
library at once. `status` is `started`, or `alreadyRunning` when a pass is running
(it then goes over every library once more when it is done). With `retryFailed=true` the
failures of the library's models are forgotten first. Refused when no model is
assigned to the library.

`DELETE /tagging/models/{pluginId}/start` (library admin): see above.

`POST /tagging/models/{pluginId}/retag?all=false` (library admin): see "Re-tagging".
Answers the status above.

`DELETE /tagging/models/{pluginId}/tags` (library admin): see "Removing a model's
tags". Answers the status above, of the models left.

`GET /tagging/models/{pluginId}/tags`, `PUT /tagging/models/{pluginId}/tags/{modelTagId}`
and `POST /tagging/models/{pluginId}/tags/copy` (library admin): see "Managing a model's
tags".

These routes, like `process` and clearing a start date, need access to the whole
library: a share link to one of its files is never enough.

### Re-tagging

A model tags a media again only when asked:

```
POST /libraries/{libraryId}/medias/tagging/models/{pluginId}/retag?all=false
```

- Library admin only, for a model assigned to the library; refused for a library its
  clients encrypt (the server cannot read it).
- By default, the model's `outdated` medias become pending again: those a built-in
  model tagged in an older version. With `all=true`, every media the model tagged,
  legacy and current version included.
- A media added before the model's start date is left as it is, done or skipped: the
  pass would not take it. Clear the start date first to have those tagged again too.
- The model's failures are forgotten too (as `process?retryFailed=true`), and a pass
  is queued at once.
- The model's ids still among alternative names (a custom model's, written before ids
  were kept apart, under a prefix migration 070 did not know) move to `otherids`
  first, so the model finds its tags by id.
- Each media tagged again loses the tags the model gave it before (see "Tagged
  again"), so it is left with what the new version gives, plus a person's choices.

### Removing a model's tags

Taking a model off a library (`PATCH /plugins/{id}`) keeps the tags it gave. Removing
them is a separate, explicit step, once the model is no longer assigned:

```
DELETE /libraries/{libraryId}/medias/tagging/models/{pluginId}/tags
```

- Library admin only. Refused with 409 Conflict while the model, another row of the
  same plugin path, or another model of the same id prefix (`wd-v3.onnx` and the
  built-in `tagger:wd-v3`) is still assigned to the library: the removal works by
  prefix, and would take that model's scores and ids.
- In one transaction (`remove_model_tags` in the store), once the model's ids still
  among alternative names moved to `otherids` (as for a re-tag):
  1. Every score of the model (`model` is its id prefix, see "Who gave a score") is
     deleted, on every media of the library. A person's choice and another model's
     score stay.
  2. Then the tags left without any media (nor book, channel, movie or show) are
     deleted when they are the model's AI tags: `generated` (a tag a person edited, or
     one an AI tag was merged into, is theirs and stays, only its scores go), without
     child tags, holding no id other than the model's (another model's id, or a
     plugin's, keeps it, and so do `otherids` that are not a JSON array: they may hold
     anything; NULL, empty or `[]` hold none), and carrying an id of the model or sitting directly in its
     built-in folder (`ai/<model id>`, for the tags made before ids were written).
     Then the model's folder is deleted if left empty, and `ai` if left empty, each
     only while still the folder the models made: `generated` and holding no other
     id (a person's own `ai` folder stays). A model
     installed by hand has no folder of its own: under `ai/` only the tags with its id
     go.
  3. The model's ids (`<prefix>:...`) are taken out of the `otherids` of every tag it
     keeps (a person's tags, a tag another model shares, an AI tag a person chose on a
     media), the other entries kept in their order, `NULL` once none is left: assigned
     again, the model starts as one never assigned, with no dead id leading it to a tag.
  4. The model's rows of what it did in the library (`media_tagging`) and its start
     date go: assigned again, it starts clean, as a model never assigned.
- The tags deleted are found unused in the same transaction, then deleted as any tag
  (their delete triggers run). Since migration 073 a tag's cascade trigger runs only
  for a tag with children (`WHEN` one has it as `parent`, the index `idx_tags_parent`),
  and finds them by the exact prefix of their path, never a `LIKE` pattern (a name with
  `_` or `%` such as `long_hair` takes no other tag with it). A path names no tag
  alone (no unique name among siblings, `/` may be in a name): the childless tags a
  removal deletes never scan it, so a generated `ai` next to a person's `AI`, or an AI
  tag `a/b` next to a folder `a` holding `b`, takes nothing else. `remove_tag` (the
  tags route) deletes a tag's descendants by `parent`, deepest first, before the tag.
  With the index of migration 073 on the medias' mappings (`tag_ref`), on a library of
  30,000 medias with 240,000 scores over 5,000 tags, the removal takes about 2 seconds
  in a debug build, nearly all of it deleting the scores (the ignored test
  `removing_a_models_tags_from_a_large_library_is_quick`).
- Each tag deleted gets a deletion record, written in the same transaction. The
  library's tagging write gate is let go once the store is done, before the events
  and the status are read. The events are few: `tags` (`Deleted`, then `Updated` for
  the tags that lost the model's ids) and `medias` (`Updated`), 100 items each at most
  (see `SSE.md`).

## Managing a model's tags

A library admin sees which tags of the library hold a model's ids, moves an id to a tag
of their choice, and gives a new model the choices made on an old model's tags. Under
`/libraries/{libraryId}/medias/tagging/models/{pluginId}`, for any image classification
plugin of the server, assigned to the library or not (a model taken off keeps its
tags); a share link to one file is never enough. Code: `src/model/model_tags.rs`.

### The model's tag list

The names come from the model's tag list, read without loading the model
(`TaggingBackend::tag_list`, `src/tools/tagging/tag_list.rs`): a hand-installed model's
`.csv` beside its `.onnx`; a built-in model's tag list file, fetched alone when the model
is not downloaded yet (`BuiltinTagger::ensure_tag_list`: small, pinned and checked like
its other files; the model itself stays not downloaded, its state unchanged). A fetch
and the download of the whole model never write the same file at once. A parsed list
is kept per file and read again once the file changes (its size or modification
time). A name is the one an AI tag made from the list gets (`_` as a space, the first
of the names separated by `|`).

### Listing a model's ids

```
GET /tagging/models/{pluginId}/tags?q=&state=&all=false&offset=0&limit=100
```

One row (`ModelTag`) per tag of the library and id of the model it holds (an exact text
element of its `otherids` starting with `<prefix>:`; `wd-v3` never matches `wd-v3x:1`):

| Field | Meaning |
| --- | --- |
| `id` | The model's id, `wd-v3:444`. |
| `name` | Its name in the model's tag list; left out when the list can't be read or lacks the id. |
| `state` | `generated`: the tag is generated (the model's, untouched). `validated`: not generated, still directly in the model's folder (`ai/<model id>/` for a built-in model, `ai/` for a model installed by hand). `merged`: anywhere else (merged or moved into a person's tag). `absent`: only with `all=true`, an id of the model's list no tag holds. |
| `tag` | The tag holding it: `id`, `name`, `path`; left out when absent. |
| `medias` | The medias having the holding tag, a refusal (confidence -1) left out, as the media queries do; 0 when absent. |
| `merges` | Moving this id to another tag merges the holding tag into it (the rule of a move, below: the model's own tag, holding only that id, without child tags), its medias following; false: only the id moves. False when absent. |

`q` keeps the rows whose name, holding tag's name or path contains it, ignoring the
case; `state` keeps one state; `all=true` adds the absent ids. Most medias first, then
by name. `limit` is 100 by default, 500 at most (more is refused). The answer
(`ModelTagsPage`) has `tags`, `total` (the rows matching, over every page), `counts`
(the rows of each state for the whole model with `q` applied, not `state`) and
`listAvailable`. When the list can't be read, the rows from the tags still come, without
names, and there are no absent ones.

### Moving a model's id to a tag

```
PUT /tagging/models/{pluginId}/tags/{modelTagId}
{ "tag": "<target tag id>" }
```

The id must be the model's (`<prefix>:<tag id>`, see "Who gave a score"); held by no
tag, it must be in the model's list (which must be readable, and is read before any
lock is taken). The target must exist and be neither the model's folder
(`ai/<model id>`) nor `ai`. It runs under the library's tagging write gate (write), then
its `get_ai_tag` lock, always in that order: no model writes its tags nor makes a tag
for that id meanwhile. The model's ids still among alternative names move to `otherids`
first (the listing and the copy do so too). One plain rule, for each tag holding the id:

- the model's own AI tag (state `generated` or `validated`) holding only that id and
  without child tags is merged into the target (`merge_tag`: its name and alternative
  names, ids and medias follow, then it is deleted);
- any other holder (a person's tag, a tag holding other ids) only loses the id, and the
  target gets it: the holder keeps its medias (they can't be split per id), the model's
  next predictions of that tag go to the target.

The target becomes a person's (not generated), as after a merge. Moved to the tag
already holding it, nothing changes. Answers the id's row (`ModelTag`), held by the
target. Events: `tags` `Updated` for the tags whose ids changed, and those of a merge.

### Copying another model's choices

```
POST /tagging/models/{pluginId}/tags/copy
{ "from": "<source plugin id>", "dryRun": true }
```

Gives the model of `pluginId` (the target) the choices people made on the tags of
another model (the source: another image classification plugin of the server, of
another path and prefix, assigned or not):

- The candidates are the library's tags that are not generated and hold an id of the
  source model.
- Matching is by name only, never by id (ids mean the same only inside one model): the
  source id's names in the source's list (its name, then its alternative names); when
  that list can't be read and the tag holds exactly one source id, the tag's name and
  alternative names. Names are compared trimmed, lowercase, `_` as a space, against the
  target's list (each tag's name first, then the alternative names no tag has as its
  own). The target's list is required: when it can't be read, the copy is refused
  (409, the reason in the message).
- For each match: the target id already on this tag, nothing; on a generated tag (the
  target model's own), the rule of a move: that tag, holding only that id and without
  child tags, is merged into the person's tag (`merge_tag`, listed in `merged`); any
  other generated tag only loses the id, which the person's tag gets (listed in
  `copied`). On another tag that is not generated, a conflict (skipped, listed with the
  tag holding it). Two person's tags matching one target id: the one with more medias
  gets it, the other is a conflict. Otherwise the target id is added to the person's tag
  (the source id stays).
- `dryRun` takes no lock and writes nothing: the holders are read as applying finds
  them, the ids still among alternative names moved in a transaction rolled back
  (`preview_model_id_holders`). Applied, it runs under the library's tagging write gate,
  then its `get_ai_tag` lock (as a move); the ids added and taken out are written in one
  transaction, then the merges. Events as usual.

The answer (`ModelTagsCopyResult`): `copied`, `merged`, `conflicts` and `unmatched`
(each item with the tag, `sourceId`, `targetId` when any, the `name` matched or tried,
and for a conflict `conflictWith`), `sourceAssigned` and `applied`. `sourceAssigned`
says the source, or another model of its id prefix, is still assigned to the library: neither model then replaces the
other's scores on the tags they share (each replaces only its own, see "Who gave a
score"), so clients warn that the copy belongs after taking the old model off.

## Testing with a real model

The built-in models (download them into `REDSEAT_TAGGING_TEST_MODELS`, else a folder of
the temporary directory, then tag `test_data/image.jpg`):

```bash
cargo test --bin redseat-rust builtin_wd_v3_smoke -- --ignored --nocapture
cargo test --bin redseat-rust builtin_ram_plus_smoke -- --ignored --nocapture
```

A custom model:

```bash
REDSEAT_PREDICTION_TEST_MODEL=<plugins>/wd-v1-4-tags.onnx \
REDSEAT_PREDICTION_TEST_IMAGE=test_data/image-thumb.jpg \
REDSEAT_PREDICTION_TEST_BGR=1 \
cargo test --bin redseat-rust prediction_smoke -- --ignored --nocapture
```
