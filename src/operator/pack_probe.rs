//! `pack_probe`: a test-only operator that requires the local asset packs its `with:`
//! names and writes, for each, the revision and `data/` directory the run resolved.
//!
//! The shipped operator that needs a pack, `parse_international_address@1`, needs a large
//! download and a build feature, so the run's pack handling (preflight, download policy,
//! staleness, the run log) is tested end to end through this one.
//! It is compiled into debug builds only, and is in the operator catalogue only when
//! [`PACK_PROBE_ENV`] is `1`.
//!
//! ```yaml
//! - name: probe
//!   op: pack_probe@1
//!   with:
//!     packs: [fixture-addresses]
//!     out: build/probe.tsv
//! ```

use serde::Deserialize;
use serde_yaml::Value;

use super::{OpAssets, OpContext, Operator, PackRequirement};
use crate::engine::StepOutput;
use crate::error::{Error, Result};

/// Set to `1` to put `pack_probe` in the operator catalogue of a debug build.
pub(crate) const PACK_PROBE_ENV: &str = "ARCFORM_TEST_PACK_PROBE";

pub(crate) static PACK_PROBE: PackProbe = PackProbe;

/// Whether the tests asked for `pack_probe`.
pub(crate) fn enabled() -> bool {
    std::env::var(PACK_PROBE_ENV).is_ok_and(|v| v == "1")
}

pub(crate) struct PackProbe;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    packs: Vec<String>,
    out: String,
    /// Free text, so a test can change the step's config without changing its packs.
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

fn parse(with: &Value) -> Result<Config> {
    serde_yaml::from_value(with.clone())
        .map_err(|e| Error::ManifestValidation(format!("pack_probe: {e}")))
}

impl Operator for PackProbe {
    fn name(&self) -> &'static str {
        "pack_probe"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_produces(cfg.out, crate::asset_kind::AssetKind::File);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = parse(with)?;
        let mut lines = String::from("pack_id\trevision\tpack_sha256\tdata_dir\tfiles\n");
        for id in &cfg.packs {
            let pack = ctx.pack(id)?;
            let files = std::fs::read_dir(&pack.data_dir)
                .map(|entries| entries.count())
                .unwrap_or(0);
            lines.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\n",
                pack.pack_id,
                pack.revision,
                pack.pack_sha256,
                pack.data_dir.display(),
                files
            ));
        }
        let out = ctx.dir.join(&cfg.out);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&out, lines)?;
        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }

    fn required_packs(&self, with: &Value) -> Result<Vec<PackRequirement>> {
        Ok(parse(with)?
            .packs
            .into_iter()
            .map(|pack_id| PackRequirement {
                pack_id,
                reason: "pack_probe reads it".to_string(),
            })
            .collect())
    }
}
