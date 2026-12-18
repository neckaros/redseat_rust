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
| The model description | `src/tools/tagging/description.rs` |
| Image to input tensor | `src/tools/tagging/preprocess.rs` |
| Tag list and thresholds files | `src/tools/tagging/labels.rs` |
| Built-in models: descriptions, pinned files, download | `src/tools/tagging/builtin.rs` |
| Pinned, checked model file downloads (shared with the embeddings) | `src/tools/model_files.rs` |
| Built-in models as plugins (`tagger:<id>`) | `src/plugins/taggers.rs` |
| The model a plugin row runs (built-in or custom) | `src/model/plugins/taggers.rs` |
| Tagging a media, writing its tags | `prediction_with_video_images` in `src/model/medias.rs` |
| AI tags: ids, folders, merging | `get_ai_tag` in `src/model/tags.rs` (see "AI tags") |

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
   held between 2 and 100 (1 marks a person's choice).
3. When a tag already has a score on the media (another model, another frame), the
   higher score stays (`ADD_MEDIA_TAG` in `src/model/store/sql/library/medias.rs`). A
   confidence of none or 1 is a person's choice: it is written as given, and no score
   replaces it. The rule is in the query itself, so it also holds for a tag given twice
   in one update and for updates that run at the same time.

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
leaves `generated` out (`merge_tag` keeps its target's). Only the API's tag update
(`PATCH /libraries/:libraryid/tags/:id`) still makes a tag not generated when the request
leaves `generated` out: a person's edit makes the tag theirs. Moving the last alternative
name out leaves `alt` `NULL`, never an empty string.

**Merging into one's own tag.** Merging an AI tag into another tag (`merge_tag`) copies
its name and alternative names onto the target, and appends each of its `otherids`
entries the target lacks (plugin ids alike). The model's next prediction of that tag finds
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
higher score (step 3 of "How a media is tagged"). Custom models keep `ai/<name>`, so the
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

Both run with the same ONNX Runtime session builder as the custom models
(`crate::tools::onnx::session_builder`). Each puts its tags in its own folder,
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
stops without an answer (a panic, its task aborted) counts as failed. A media tagged
while the model was downloading is not tagged again by it on its own.

### Assigning a built-in model to libraries

The built-in models are always in the plugin list (`GET /plugins`), not installed. An
admin installs one like a wasm plugin (`POST /plugins/install` with its path,
`tagger:wd-v3` or `tagger:ram-plus`, and kind `imageClassification`): that gives it a
plugin row. Installed again, it answers the row it has, so a model never runs twice on
a media. With a filter, the list shows a built-in not installed only when it has no
row, never among a library's plugins (`?library=`), and only with its kind
(`?kind=imageClassification`). Its `libraries` (`PATCH /plugins/:id`) say which libraries it tags. Removing
the row (`DELETE /plugins/:id`) stops it; the downloaded files stay in the models folder.

## Image classification plugins installed by hand

Any other plugin row maps to `ModelDescription::custom`: NHWC, size read from the model, the
plugin's `bgr` and `normalize` settings (`normalize` is `Centered`), probabilities, a WD
CSV named like the model (`.csv` beside the `.onnx`), and a global 0.3 threshold. The tag
ids start with the model's file name (`wd-v1-4-tags:<id>`).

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
