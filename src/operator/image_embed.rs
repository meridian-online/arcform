//! `image_embed@1`: a vector for each image file a table column names, from the CLIP
//! ViT-B/32 image encoder.
//!
//! The model is the local asset pack [`CLIP_PACK`], downloaded once and pinned in the
//! Protocol's `packs:`; after that the step reads nothing from the network. It runs in
//! arc's own process on `tract`, an ONNX runtime written in Rust, so no Python, no
//! native inference library and no service is needed on any platform arc is built for.
//!
//! An image is prepared the way the model was trained: its shorter side is resized to
//! 224 pixels, the middle square is cut out, and each colour channel is normalised.
//! Every vector is scaled to length one, so a cosine similarity is a dot product.

#![cfg_attr(not(feature = "image-embed"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    validate_column_name, validate_distinct_tables, validate_table_ref,
};
use crate::operator::{OpAssets, OpContext, Operator, PackRequirement};

const NAME: &str = "image_embed";

/// The Cargo feature that builds the model runtime and the image decoders.
#[cfg(not(feature = "image-embed"))]
const FEATURE: &str = "image-embed";

/// The pack holding the model, and the file in it.
pub(crate) const CLIP_PACK: &str = "clip-vit-b32";
pub(crate) const CLIP_MODEL_FILE: &str = "model.onnx";

const DEFAULT_COLUMN: &str = "embedding";

/// What to do with an image that cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ImageOnError {
    #[default]
    Fail,
    Skip,
}

fn default_column() -> String {
    DEFAULT_COLUMN.to_string()
}

/// Typed `with:` configuration for `image_embed@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageEmbedConfig {
    /// Source table or view in the pipeline database.
    pub(crate) input: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Column of `input` holding each image's path.
    pub(crate) column: String,
    /// Name of the vector column.
    #[serde(default = "default_column", rename = "as")]
    pub(crate) as_col: String,
    /// What to do with an image that cannot be read. Default: `fail`.
    #[serde(default)]
    pub(crate) on_error: ImageOnError,
}

impl ImageEmbedConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        validate_column_name(NAME, "as", &cfg.as_col)?;
        if cfg.as_col.eq_ignore_ascii_case(&cfg.column) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `as` ('{}') must name a new column, not the one holding the paths",
                cfg.as_col
            )));
        }
        Ok(cfg)
    }
}

/// Operator `image_embed@1`.
pub(crate) struct ImageEmbed;

impl Operator for ImageEmbed {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ImageEmbedConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn required_packs(&self, _with: &Value) -> Result<Vec<PackRequirement>> {
        Ok(vec![PackRequirement {
            pack_id: CLIP_PACK.to_string(),
            reason: "the model that turns an image into a vector".to_string(),
        }])
    }

    #[cfg(not(feature = "image-embed"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some(FEATURE)
    }

    #[cfg(not(feature = "image-embed"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(crate::operator::transport_missing(NAME, NAME, FEATURE))
    }

    #[cfg(feature = "image-embed")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        embed::run(&ImageEmbedConfig::parse(with)?, ctx)
    }
}

#[cfg(feature = "image-embed")]
mod embed {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Instant;

    use image::metadata::Orientation;
    use image::{DynamicImage, ImageDecoder, ImageReader, RgbImage, imageops::FilterType};
    use tract_onnx::prelude::*;

    use super::{CLIP_MODEL_FILE, CLIP_PACK, ImageEmbedConfig, ImageOnError, NAME};
    use crate::engine::StepOutput;
    use crate::error::{Error, Result};
    use crate::operator::OpContext;
    use crate::operator::column_transform::{
        SourceColumnType, SourceValue, TableRewrite, TargetColumnType, TargetValue, rewrite_column,
    };

    /// The model's input: a square of this many pixels a side.
    const SIDE: u32 = 224;
    /// Mean and standard deviation of each colour channel over CLIP's training images.
    const MEAN: [f32; 3] = [0.481_454_66, 0.457_827_5, 0.408_210_73];
    const STD: [f32; 3] = [0.268_629_54, 0.261_302_6, 0.275_777_1];
    /// An image longer than this many times its shorter side is cut to it before it is
    /// resized. Only the middle square is kept, so the cut changes nothing seen, and
    /// without it a one-pixel-wide strip would be resized to gigabytes.
    const LONGEST: u32 = 8;

    pub(super) fn run(cfg: &ImageEmbedConfig, ctx: &OpContext) -> Result<StepOutput> {
        // Loading the model counts towards the step's time, but cannot be interrupted.
        let deadline = ctx.timeout.map(|limit| Instant::now() + limit);
        let out_of_time =
            || deadline.is_some_and(|at| at.saturating_duration_since(Instant::now()).is_zero());
        let timeout = || Error::StepTimeout {
            step: ctx.step_name.to_string(),
        };
        if out_of_time() {
            return Err(timeout());
        }
        let model = Model::load(&ctx.pack(CLIP_PACK)?.data_dir.join(CLIP_MODEL_FILE))?;
        // An empty table has no row to check the time at.
        if out_of_time() {
            return Err(timeout());
        }
        let mut timed_out = false;
        let mut skipped: Vec<String> = Vec::new();
        let written = rewrite_column(
            TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
            &cfg.column,
            Some(&cfg.as_col),
            |column, duck_type| {
                if duck_type.eq_ignore_ascii_case("VARCHAR") {
                    Ok(SourceColumnType::Varchar)
                } else {
                    Err(format!(
                        "column '{column}' has type '{duck_type}', expected VARCHAR holding the path of an image file"
                    ))
                }
            },
            TargetColumnType::FloatList,
            |row, cell| {
                if out_of_time() {
                    timed_out = true;
                    return Err("timed out".to_string());
                }
                let SourceValue::Varchar(Some(path)) = cell else {
                    return Ok(TargetValue::FloatList(None));
                };
                let pixels = match read_image(&locate(ctx.dir, &path)) {
                    Ok(image) => prepare(image),
                    Err(why) => {
                        let what = format!("row {row} of '{}', '{path}': {why}", cfg.column);
                        if cfg.on_error == ImageOnError::Fail {
                            return Err(what);
                        }
                        skipped.push(what);
                        return Ok(TargetValue::FloatList(None));
                    }
                };
                model
                    .vector(&pixels)
                    .map(|vector| TargetValue::FloatList(Some(vector)))
                    .map_err(|e| format!("row {row} of '{}', '{path}': {e}", cfg.column))
            },
        );
        if timed_out {
            return Err(timeout());
        }
        let rows = written?;
        let stderr = match skipped.first() {
            Some(first) => format!(
                "{NAME}: {} of {rows} rows have no vector, because their image could not be read; the first is {first}\n",
                skipped.len()
            ),
            None => String::new(),
        };
        Ok(StepOutput {
            stdout: None,
            stderr,
            report: None,
            child_run: None,
        })
    }

    /// Where a path in the table leads: from the Protocol's folder, as a file a SQL
    /// step reads is, or as written when it is absolute.
    fn locate(dir: &Path, path: &str) -> PathBuf {
        dir.join(path)
    }

    /// Decode an image, telling its format from its bytes rather than its name, and
    /// turn it the way up its camera recorded.
    fn read_image(path: &Path) -> std::result::Result<DynamicImage, String> {
        let said = |e: &dyn std::fmt::Display| e.to_string();
        let mut decoder = ImageReader::open(path)
            .and_then(ImageReader::with_guessed_format)
            .map_err(|e| said(&e))?
            .into_decoder()
            .map_err(|e| said(&e))?;
        let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
        // `from_decoder` makes room for whatever size the header claims, so hold it to the
        // memory limit `ImageReader::decode` keeps to.
        image::Limits::default()
            .reserve(decoder.total_bytes())
            .map_err(|e| said(&e))?;
        let mut image = DynamicImage::from_decoder(decoder).map_err(|e| said(&e))?;
        // Some decoders accept a header that gives no width or no height.
        if image.width() == 0 || image.height() == 0 {
            return Err("the image has no pixels".to_string());
        }
        image.apply_orientation(orientation);
        Ok(image)
    }

    /// The middle square of the image, its shorter side resized to [`SIDE`].
    fn prepare(image: DynamicImage) -> RgbImage {
        let image = DynamicImage::ImageRgb8(image.into_rgb8());
        let short = image.width().min(image.height());
        let longest = short.saturating_mul(LONGEST);
        let (w, h) = (image.width().min(longest), image.height().min(longest));
        let image = image.crop_imm((image.width() - w) / 2, (image.height() - h) / 2, w, h);
        let scaled = |side: u32| (u64::from(SIDE) * u64::from(side) / u64::from(short)) as u32;
        let (w, h) = (scaled(w), scaled(h));
        image
            .resize_exact(w, h, FilterType::CatmullRom)
            .crop_imm((w - SIDE) / 2, (h - SIDE) / 2, SIDE, SIDE)
            .into_rgb8()
    }

    struct Model(Arc<TypedRunnableModel>);

    impl Model {
        fn load(path: &Path) -> Result<Self> {
            let side = SIDE as usize;
            tract_onnx::onnx()
                .model_for_path(path)
                .and_then(|m| m.with_input_fact(0, f32::fact([1, 3, side, side]).into()))
                .and_then(|m| m.into_optimized())
                .and_then(|m| m.into_runnable())
                .map(Self)
                .map_err(|e| Error::StepFailed {
                    step: String::new(),
                    code: 1,
                    stderr: format!("{NAME}: load the model of pack {CLIP_PACK}: {e:#}"),
                })
        }

        /// The image's vector, scaled to length one.
        fn vector(&self, pixels: &RgbImage) -> std::result::Result<Vec<f32>, String> {
            let side = SIDE as usize;
            let input: Tensor =
                tract_ndarray::Array4::from_shape_fn((1, 3, side, side), |(_, c, y, x)| {
                    (f32::from(pixels[(x as u32, y as u32)][c]) / 255.0 - MEAN[c]) / STD[c]
                })
                .into();
            let output = self
                .0
                .run(tvec!(input.into()))
                .map_err(|e| format!("{e:#}"))?;
            let vector: Vec<f32> = output[0]
                .to_plain_array_view::<f32>()
                .map_err(|e| format!("{e:#}"))?
                .iter()
                .copied()
                .collect();
            let length = vector.iter().map(|v| v * v).sum::<f32>().sqrt();
            if !length.is_finite() || length == 0.0 {
                return Err("the model gave no vector for this image".to_string());
            }
            Ok(vector.into_iter().map(|v| v / length).collect())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use image::Rgb;

        #[test]
        fn a_path_is_read_from_the_protocol_folder_unless_it_is_absolute() {
            let dir = Path::new("/protocol");
            assert_eq!(locate(dir, "img/a.png"), Path::new("/protocol/img/a.png"));
            assert_eq!(locate(dir, "/photos/a.png"), Path::new("/photos/a.png"));
        }

        /// The step is given no model, so reaching for it fails in another way.
        #[test]
        fn a_step_with_no_time_left_stops_before_it_loads_the_model() {
            use crate::operator::{Operator, image_embed::ImageEmbed};
            let dir = tempfile::tempdir().unwrap();
            let env = std::collections::HashMap::new();
            let forwarded = std::sync::Mutex::new(Vec::new());
            let mut ctx = OpContext {
                dir: dir.path(),
                db_path: dir.path(),
                env: &env,
                dotenv: crate::operator::no_dotenv(),
                timeout: Some(std::time::Duration::ZERO),
                cache: None,
                packs: std::collections::HashMap::new(),
                step_name: "photo_vectors",
                workspace_key: None,
                source_dir: dir.path(),
                force: false,
                publish: false,
                no_publish: false,
                offline: false,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                forwarded_secrets: &forwarded,
                rotated_secrets: None,
                secrets: crate::operator::ResolvedStepSecrets::empty(),
                strip_env: crate::operator::no_strip_env(),
                scrubber: crate::operator::no_scrubber(),
                parent_inputs: crate::operator::no_parent_inputs(),
                connection: None,
            };
            let with = serde_yaml::from_str("{ input: a, output: b, column: c }").unwrap();
            let stopped = ImageEmbed.run(&with, &ctx).err();
            assert!(
                matches!(&stopped, Some(Error::StepTimeout { step }) if step == "photo_vectors"),
                "{stopped:?}"
            );

            // With no limit the step goes on to ask for the model this context lacks.
            ctx.timeout = None;
            let stopped = ImageEmbed.run(&with, &ctx).err();
            assert!(
                stopped.is_some() && !matches!(&stopped, Some(Error::StepTimeout { .. })),
                "{stopped:?}"
            );
        }

        /// A photo is stored as its sensor read it, with a note of which way up it was
        /// held. This one is red beside blue, noted as a quarter turn, so red is on top.
        #[test]
        fn a_photo_is_turned_the_way_up_it_was_taken() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("photo.jpg");
            RgbImage::from_fn(64, 32, |x, _| {
                Rgb(if x < 32 { [255, 0, 0] } else { [0, 0, 255] })
            })
            .save(&path)
            .unwrap();
            let note = b"Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
            let mut bytes = std::fs::read(&path).unwrap();
            let mut segment = vec![0xFF, 0xE1, 0, (note.len() + 2) as u8];
            segment.extend(note);
            bytes.splice(2..2, segment);
            std::fs::write(&path, bytes).unwrap();

            let seen = read_image(&path).unwrap().into_rgb8();
            assert_eq!(seen.dimensions(), (32, 64));
            assert!(
                seen[(16, 8)][0] > 200,
                "red is not on top: {:?}",
                seen[(16, 8)]
            );
            assert!(seen[(16, 56)][2] > 200, "blue is not below");
        }

        /// A file whose header gives it no size is an image that cannot be read, not one
        /// to scale up from nothing.
        #[test]
        fn an_image_of_no_size_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            for (name, bytes) in [
                (
                    "empty.gif",
                    b"GIF89a\0\0\0\0\0\0\0,\0\0\0\0\x01\0\x01\0\x80\0\0\0\xff\xff\xff\x02\x02D\x01\0;".to_vec(),
                ),
                ("empty.bmp", {
                    let mut bmp = b"BM\x36\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
                    bmp.extend([0u8; 8]);
                    bmp.extend([1, 0, 24, 0]);
                    bmp.extend([0u8; 24]);
                    bmp
                }),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, bytes).unwrap();
                assert!(read_image(&path).is_err(), "{name} was read");
            }
        }

        /// A small file that claims to be 60,000 pixels a side is refused before any room
        /// is made for it.
        #[test]
        fn an_image_that_claims_too_much_memory_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("huge.bmp");
            let mut bmp = b"BM\x36\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
            bmp.extend(60_000i32.to_le_bytes());
            bmp.extend(60_000i32.to_le_bytes());
            bmp.extend([1, 0, 24, 0]);
            bmp.extend([0u8; 24]);
            std::fs::write(&path, bmp).unwrap();
            let why = read_image(&path).expect_err("the image was read");
            assert_eq!(why, "Memory limit exceeded");
        }

        /// The shorter side fills the square and the ends of the longer are cut off
        /// evenly, whichever side is longer and however long it is.
        #[test]
        fn the_middle_square_is_what_the_model_sees() {
            for (long, short) in [(300, 100), (4000, 10), (100, 100), (3, 1)] {
                for wide in [true, false] {
                    let (w, h) = if wide { (long, short) } else { (short, long) };
                    // Red at one end, blue at the other and green across the middle.
                    let image = RgbImage::from_fn(w, h, |x, y| {
                        let at = if wide { x } else { y };
                        if at < (long - short) / 2 {
                            Rgb([255, 0, 0])
                        } else if at >= (long - short) / 2 + short {
                            Rgb([0, 0, 255])
                        } else {
                            Rgb([0, 255, 0])
                        }
                    });
                    let seen = prepare(DynamicImage::ImageRgb8(image));
                    assert_eq!(seen.dimensions(), (SIDE, SIDE), "{w}x{h}");
                    assert_eq!(
                        seen[(SIDE / 2, SIDE / 2)],
                        Rgb([0, 255, 0]),
                        "{w}x{h}: the middle is not the middle"
                    );
                }
            }
        }
    }
}

/// Deterministic plan emitted for the operator schema-agreement test suite.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ImageEmbedConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "as": cfg.as_col,
        "on_error": match cfg.on_error {
            ImageOnError::Fail => "fail",
            ImageOnError::Skip => "skip",
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(with: &str) -> String {
        ImageEmbedConfig::parse(&serde_yaml::from_str(with).unwrap())
            .expect_err(with)
            .to_string()
    }

    #[test]
    fn the_vector_goes_in_a_new_column_of_another_table() {
        assert!(
            refusal("{input: photos, output: main.PHOTOS, column: path}")
                .contains("different table")
        );
        assert!(
            refusal("{input: photos, output: out, column: path, as: Path}")
                .contains("must name a new column")
        );
    }

    /// The pack in the catalogue is the one the operator asks for, holds the file it
    /// opens, and must be pinned, since another model's vectors are not comparable.
    #[test]
    fn the_pack_it_asks_for_ships_in_the_catalogue() {
        use crate::local_assets::catalogue::{PackCatalogue, PackPolicy, PackSource};
        let asked = ImageEmbed.required_packs(&Value::Null).unwrap();
        assert_eq!(asked.len(), 1);
        let catalogue = PackCatalogue::builtin();
        let pack = catalogue.get(&asked[0].pack_id).expect("a built-in pack");
        assert_eq!(pack.policy, PackPolicy::Pinned);
        assert_eq!(pack.operators, [NAME]);
        let PackSource::Files(files) = &pack.latest_revision().unwrap().source else {
            panic!("the pack is not a list of files");
        };
        assert!(files.iter().any(|f| f.rel_path == CLIP_MODEL_FILE));
    }
}
