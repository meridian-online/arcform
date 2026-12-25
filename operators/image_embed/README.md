# image_embed

Writes a vector for each image file a table column names, so that pictures showing similar things have similar vectors. Its code lives in arc itself (`src/operator/image_embed.rs`), and its model runs on this machine.

## The model

The model is the image encoder of CLIP ViT-B/32, a 352 MB download arc keeps as the asset pack `clip-vit-b32`. Pin it in the Protocol and pull it once; every run after that works offline:

```yaml
packs:
  clip-vit-b32:
    rev: "2024-10"
    sha256: "bd47c04fd099228725cc6de90e40f0a1a9e574cd1917f98eb6181eb19fa1ae02"
```

```bash
arc assets pull clip-vit-b32
```

The pin is required because vectors from two models cannot be compared with each other.

## What it reads

- A path is read from the Protocol's folder, as a SQL step's `read_csv` path is, or as written when it is absolute. A NULL path has a NULL vector.
- PNG, JPEG, GIF, WebP, BMP and TIFF files, told apart by their content rather than their name. An animation is read by its first frame, and a photo is turned the way up its camera recorded.
- The model sees the middle square of an image. What lies at the two ends of a wide or tall picture does not count.
- The step runs again when its input table changes, not when an image file does. List the images with `list-files`, whose `last_modified` column changes with the file, and an edited image is embedded again.

## Using the vectors

Each vector is 512 numbers scaled to length one. `find-similar` ranks rows by them, and `umap_project` draws them as a map once `parquet_export` has written them to a file. They are not comparable with the vectors `embed-text` writes for text: the two come from different models.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Writes a vector for each image file a table column names, for similarity, clustering or a map, with a model that runs on this machine.

### What it wraps

- [CLIP ViT-B/32](https://huggingface.co/Qdrant/clip-ViT-B-32-vision): The image encoder that gives each vector, downloaded once as the asset pack `clip-vit-b32` and pinned under `packs:`.
- [tract](https://github.com/sonos/tract): Runs the encoder inside arc, with no Python and no other library to install.
- [image](https://github.com/image-rs/image): Decodes and resizes each image file.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding the images' paths. |
| `column` | column of `input` | yes | The column of `input` naming each image file. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: every input column and the vector column. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `as` | string | no | `embedding` | Name of the new vector column, a `FLOAT[]` of 512 numbers scaled to length one. |
| `on_error` | one of `fail`, `skip` | no | `fail` | What to do with an image that is missing or cannot be read: `fail` stops the step naming the first; `skip` leaves its vector NULL and says how many were skipped. |

### Example step

```yaml
- name: photo_vectors
  op: image_embed@1
  with:
    input: photos
    output: photo_vectors
    column: path
    as: embedding
```

<!-- arc:reference:end -->
