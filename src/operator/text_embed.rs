//! text_embed (transform) — PROVISIONAL. ON ITS WAY OUT. DO NOT HARDEN IT.
//!
//! Embeds a text column with the DuckDB embedding extension and writes a Parquet
//! carrying every input column plus a vector column of FLOAT. It writes vectors and
//! nothing else, which is the point of it being its own step: an analyst who wants
//! vectors for similarity, clustering, deduplication or classifier features stops
//! here, and one who wants a map feeds the vector column to `umap_project`, which
//! neither knows nor cares that an embedding produced it.
//!
//! IT NO LONGER COMPUTES AN EMBEDDING, and that is the change worth knowing about.
//! The script used to tokenise, index a `[vocab, dim]` matrix, mean-pool and
//! L2-normalise in Python, which made one capability exist twice in two languages.
//! The two disagreed — over the corpus in `tests/text_embed_parity.rs`, against the
//! same weights, the vectors agreed to float32 summation order for ordinary text and
//! departed for text carrying tokens the vocabulary does not have and for text past
//! the truncation boundary, and the Python side was the one that departed from the
//! reference implementation both claimed to follow. No magnitude is quoted: the Python
//! path is deleted, so nothing regenerates a difference against it and no test reddens
//! when a figure written here rots. The computation is deleted rather than corrected,
//! so a SQL `subtoken_embed()` call and a Protocol run agree by construction instead of by
//! tolerance.
//!
//! WHERE THIS IS GOING, and why nothing here should grow. What is left is a
//! Parquet-in/Parquet-out wrapper around one SQL statement, which is a step a Protocol
//! can write for itself. It survives only because the extension is a file a Protocol
//! has to carry rather than something installable; when that changes, this operator is
//! DELETED rather than maintained. A knob proposed here belongs on the extension.
//!
//! THE EXTENSION IS A DECLARED READ, NOT A DOWNLOAD, and that is the whole reason this
//! belongs in an asset-centric engine rather than beside one. An artifact the operator
//! fetched invisibly would be a graph edge that does not appear in the graph: the
//! Protocol would depend on bytes it never names, a re-run could silently embed
//! against a different build, and the run's cost would include a transfer nobody
//! declared. Declared as a read, it is hashed for staleness like any other input —
//! swap the extension and every downstream step re-runs — and `run` refuses before it
//! spawns `uv` when it is not on disk, naming the file that is missing.
//!
//! THE MODEL IS CHECKED, NOT LOADED. The weights live inside the extension binary, so
//! there is no directory to read them from and `model:` is optional. When it is set it
//! declares WHICH model the Protocol believes it is embedding with, and the script
//! refuses unless the extension's own content address over its bundled assets is
//! reproduced by the declared directory. That address covers three files, so `run`
//! refuses before `uv` when the directory carries fewer.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::packaged_script::{materialize_frozen_script, uv_run_args};
use super::process::{OutputMode, run_process};
use super::{OpAssets, OpContext, Operator};

/// The embedding script, pinned into the binary. `@1` == these exact bytes.
pub(super) const TEXT_EMBED_PY: &str = include_str!("../../operators/text_embed/text_embed.py");

/// The script cache directory `materialize_frozen_script` builds for this operator.
/// Test-only, for the same reason [`UMAP_PROJECT_CACHE_DIR`] is: production never
/// spells the path, and a test traps it to drive the cache's two failure paths.
#[cfg(test)]
pub(super) const TEXT_EMBED_CACHE_DIR: &str = "arcform-op-text_embed-1.0.0";

/// The three files a published `model2vec` / `potion` release ships, and the three
/// the extension's model address is computed over. Checked here, before `uv` is
/// spawned, so a Protocol pointed at a directory that cannot reproduce that address
/// fails in milliseconds naming the missing file instead of after a dependency
/// resolve. TWO of these are not enough: a directory holding only the weights and the
/// tokenizer produces a different digest, which is indistinguishable from the wrong
/// model — so the missing file is named rather than the check being weakened.
pub(super) const MODEL_PARTS: [&str; 3] = ["tokenizer.json", "model.safetensors", "config.json"];

pub(super) struct TextEmbed;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct TextEmbedConfig {
    /// Parquet holding the corpus (a `reads` asset). Resolved against ctx.dir.
    input: String,
    /// The column to embed. A column that is not in the Parquet is the script's
    /// refusal, not a load-time one — the manifest cannot know the schema.
    text_column: String,
    /// The loadable embedding-extension artifact (a `reads` asset). Resolved against
    /// ctx.dir. The Protocol is what puts it there; this operator never downloads it,
    /// and never installs one from a registry.
    pub(super) extension: String,
    /// Parquet to write: every input column, plus the vector column (the `produces`
    /// asset). Resolved against ctx.dir.
    out: String,
    /// The column the vector is written into. OMITTED from the argv when unset, so
    /// the script's own default stands. Name another to embed a second column of the
    /// same corpus in a later step without colliding with this one's output.
    #[serde(default)]
    vector_column: Option<String>,
    /// A model directory to CHECK the extension against (a `reads` asset, Directory
    /// kind). Optional, and never read for weights — the weights are inside the
    /// extension. Set with `model_release`, or not at all.
    #[serde(default)]
    pub(super) model: Option<String>,
    /// `<model-id>@<revision>` naming the release `model` was taken from. The
    /// extension hashes both into its content address, so the address cannot be
    /// reproduced from the directory alone and this is not a label.
    #[serde(default)]
    model_release: Option<String>,
}

impl TextEmbedConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("text_embed: invalid `with:` config: {}", e))
        })
    }

    pub(super) fn validate(&self) -> Result<()> {
        if let Some(name) = &self.vector_column
            && name.trim().is_empty()
        {
            return Err(Error::ManifestValidation(
                "text_embed: `vector_column:` is blank — it names the column the \
                 vectors are written into, so it has to be a name."
                    .to_string(),
            ));
        }
        if self.model.is_some() != self.model_release.is_some() {
            return Err(Error::ManifestValidation(
                "text_embed: `model:` and `model_release:` are checked against each \
                 other and against the extension, so neither means anything alone. \
                 Set both, or neither."
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Build text_embed.py's argv tail (everything after the script path). The optional
/// vector-column name is emitted ONLY when the manifest set it, so the frozen
/// script's own default stays the single place it is written down. Factored out so
/// that rule — and the arg order — is unit-testable without spawning `uv`.
pub(super) fn text_embed_args(
    input: &str,
    text_column: &str,
    extension: &str,
    out: &str,
    vector_column: Option<&str>,
    model: Option<(&str, &str)>,
) -> Vec<String> {
    let mut a = vec![
        "--input".to_string(),
        input.to_string(),
        "--text-column".to_string(),
        text_column.to_string(),
        "--extension".to_string(),
        extension.to_string(),
        "--out".to_string(),
        out.to_string(),
    ];
    if let Some(name) = vector_column {
        a.push("--vector-column".to_string());
        a.push(name.to_string());
    }
    if let Some((dir, release)) = model {
        a.push("--model".to_string());
        a.push(dir.to_string());
        a.push("--model-release".to_string());
        a.push(release.to_string());
    }
    a
}

/// What is missing from the declared model asset, or `None` when it is all there.
///
/// Answers with the path that is absent rather than a bare bool, because that path is
/// the whole message: the fix for "the model is not here" is to run the step that
/// puts it here, and the reader needs to know which file the operator looked for.
/// A `model` that is not a directory is left to the script — the directory layout is
/// this operator's contract, and a caller pointing at something else deserves the
/// script's reading of it rather than a guess made here.
pub(super) fn missing_model_part(model: &Path) -> Option<PathBuf> {
    if !model.exists() {
        return Some(model.to_path_buf());
    }
    if model.is_dir() {
        return MODEL_PARTS
            .iter()
            .map(|part| model.join(part))
            .find(|part| !part.is_file());
    }
    None
}

impl Operator for TextEmbed {
    fn name(&self) -> &'static str {
        "text_embed"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = TextEmbedConfig::parse(with)?;
        cfg.validate()?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::File);
        // The extension is an input like any other, and it is the one that decides
        // what a vector IS: swap the artifact and every vector downstream of it is
        // from a different model, so it is hashed for staleness like the corpus.
        assets.record_reads(cfg.extension.clone(), crate::asset_kind::AssetKind::File);
        // The model directory, when declared, is read only to be hashed against what
        // the extension reports. Directory kind, so editing a file in it re-runs the
        // step rather than leaving a check that passed against different bytes.
        if let Some(model) = &cfg.model {
            assets.record_reads(model.clone(), crate::asset_kind::AssetKind::Directory);
        }
        assets.record_produces(cfg.out.clone(), crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = TextEmbedConfig::parse(with)?;
        cfg.validate()?;
        let args = text_embed_invocation(&cfg, ctx.dir)?;
        run_process("uv", &args, ctx, OutputMode::Capture, "text_embed")
    }
}

/// Everything that has to be decided BEFORE `uv` is spawned: refuse a model that is
/// not on disk, materialise the frozen script, and build the full argv. Split out for
/// the same reason [`umap_project_invocation`] is — a machine without `uv` can still
/// drive this half of `run`.
pub(super) fn text_embed_invocation(cfg: &TextEmbedConfig, dir: &Path) -> Result<Vec<String>> {
    let input = dir.join(&cfg.input);
    let extension = dir.join(&cfg.extension);
    let out = dir.join(&cfg.out);
    if let Some(parent) = out.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Before `uv`, and before anything that could be mistaken for a fetch or an
    // install.
    //
    // NON-retryable (`StepExecution`, the missing-binary class) rather than
    // `StepFailed`. An artifact that is not on disk will not be on disk on the second
    // attempt either, so a Protocol carrying `defaults.retry` would otherwise pay its
    // backoff three times over to be told the same thing.
    if !extension.is_file() {
        return Err(Error::StepExecution {
            step: "text_embed".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the extension asset {} is not on disk — {} is missing. The \
                     embedding extension is a declared input, so a step in this \
                     Protocol has to put it there; this operator does not download \
                     one and does not install one from a registry.",
                    cfg.extension,
                    extension.display()
                ),
            ),
        });
    }

    // The model directory, when declared, has to be able to reproduce the extension's
    // content address, and it cannot do that with a file missing. Refused here so the
    // reader is told WHICH file rather than being told the address did not match.
    let model = cfg.model.as_ref().map(|m| dir.join(m));
    if let (Some(name), Some(path)) = (&cfg.model, &model)
        && let Some(part) = missing_model_part(path)
    {
        return Err(Error::StepExecution {
            step: "text_embed".to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "the declared model asset {} cannot be checked against the \
                     extension — {} is missing. The extension's model address covers \
                     {}, so a directory carrying fewer than all three cannot \
                     reproduce it. This operator does not download one.",
                    name,
                    part.display(),
                    MODEL_PARTS.join(", ")
                ),
            ),
        });
    }

    let script = materialize_frozen_script("text_embed", "1.0.0", TEXT_EMBED_PY)?;
    let model_arg = model
        .as_ref()
        .map(|p| p.display().to_string())
        .zip(cfg.model_release.clone());
    let extra = text_embed_args(
        &input.display().to_string(),
        &cfg.text_column,
        &extension.display().to_string(),
        &out.display().to_string(),
        cfg.vector_column.as_deref(),
        model_arg
            .as_ref()
            .map(|(dir, release)| (dir.as_str(), release.as_str())),
    );
    Ok(uv_run_args(&script.to_string_lossy(), &extra))
}
