# AI image tagging

The server can run ONNX tagging models on photos and video frames and add the tags they
see to the media, under `ai/<name>`. Today a model is an image classification plugin
(`PluginType::ImageClassification`): a `.onnx` file in the plugins folder with its tag
list beside it, assigned to libraries.

## Where the code is

| Part | Location |
| --- | --- |
| Loading and running a model (`Tagger`), error type, tag types | `src/tools/tagging/mod.rs` |
| The model description | `src/tools/tagging/description.rs` |
| Image to input tensor | `src/tools/tagging/preprocess.rs` |
| Tag list and thresholds files | `src/tools/tagging/labels.rs` |
| Tagging a media, writing its tags | `prediction_with_video_images` in `src/model/medias.rs` |
| `ai/<name>` tags | `get_ai_tag` in `src/model/tags.rs` |

`src/tools/tagging/` is self-contained on purpose, like `src/tools/embedding/`: it imports
nothing from `crate::model`, the routes or the store, and has its own error type
(`TaggingError`).

## How a media is tagged

1. Every image classification plugin assigned to the media's library is loaded once
   (`Tagger::load_async`) and run on the photo, or on each frame of a video.
2. Each tag kept is added to the media with its probability as confidence, rounded and
   held between 2 and 100 (1 marks a person's choice).
3. When a tag already has a score on the media (another model, another frame), the
   higher score stays (`ADD_MEDIA_TAG` in `src/model/store/sql/library/medias.rs`). A
   confidence of none or 1 is a person's choice: it is written as given, and no score
   replaces it. The rule is in the query itself, so it also holds for a tag given twice
   in one update and for updates that run at the same time.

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

## Image classification plugins

A plugin row maps to `ModelDescription::custom`: NHWC, size read from the model, the
plugin's `bgr` and `normalize` settings (`normalize` is `Centered`), probabilities, a WD
CSV named like the model (`.csv` beside the `.onnx`), and a global 0.3 threshold. The tag
ids start with the model's file name (`wd-v1-4-tags:<id>`).

## Testing with a real model

```bash
REDSEAT_PREDICTION_TEST_MODEL=<plugins>/wd-v1-4-tags.onnx \
REDSEAT_PREDICTION_TEST_IMAGE=test_data/image-thumb.jpg \
REDSEAT_PREDICTION_TEST_BGR=1 \
cargo test --bin redseat-rust prediction_smoke -- --ignored --nocapture
```
