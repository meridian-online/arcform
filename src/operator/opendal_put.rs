//! `opendal_put@1`: copy a file of the Protocol, byte for byte, to a storage service or a
//! file server.
//!
//! It publishes, so an error-severity check on what it reads has to come before it, and
//! it runs on every run: arc cannot tell from its inputs whether the store still holds
//! what the last run put there.

use serde::Deserialize;
use serde_yaml::Value;

use super::table_cells::check_relative_path;
use super::{OpAssets, OpContext, Operator, store};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::storage::{OpendalCredential, ParsedStorageUri};

const NAME: &str = "opendal_put";

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct OpendalPutConfig {
    /// The file to copy, relative to the manifest directory.
    from: String,
    /// Where to put it: a URL naming a file.
    to: String,
    #[serde(default)]
    pub(super) credential: Option<OpendalCredential>,
}

impl OpendalPutConfig {
    pub(super) fn parse(with: &Value) -> Result<(Self, ParsedStorageUri)> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        check_relative_path(NAME, "from", &cfg.from)?;
        let place = store::parse_place(NAME, "to", &cfg.to, cfg.credential.as_ref())?;
        store::require_file(NAME, "to", &place)?;
        Ok((cfg, place))
    }
}

pub(super) struct OpendalPut;

impl Operator for OpendalPut {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn publishes(&self) -> bool {
        true
    }

    fn always_runs(&self) -> bool {
        true
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let (cfg, _) = OpendalPutConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.from, AssetKind::File);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        let (cfg, _) = OpendalPutConfig::parse(with)?;
        Ok(cfg.credential.map(|c| c.requirements()).unwrap_or_default())
    }

    #[cfg(not(feature = "opendal"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("opendal")
    }

    #[cfg(not(feature = "opendal"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "opendal"))
    }

    #[cfg(feature = "opendal")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let (cfg, place) = OpendalPutConfig::parse(with)?;
        // Before the store is opened, so a missing file is not blamed on the network.
        let from = super::table_cells::ready_source(NAME, "from", ctx.dir, &cfg.from)?;
        store::Store::open(
            NAME,
            &place.scheme,
            &place.bucket,
            cfg.credential.as_ref(),
            None,
            ctx,
        )?
        .write(&from, &place.prefix)?;
        Ok(StepOutput {
            stderr: String::new(),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(with: &str) -> String {
        OpendalPutConfig::parse(&serde_yaml::from_str(with).unwrap())
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn the_destination_names_one_file_in_a_store_that_can_be_written() {
        for (to, says) in [
            ("ftp://files.example/", "must name a file"),
            ("ftp://files.example/out/", "must name a file"),
            ("s3://bucket", "must name a file"),
            ("https://files.example/a.csv", "must start with one of"),
            ("s3://bucket/a/../b.csv", ".."),
            ("sftp://files.example/a.csv", "require a `credential:`"),
        ] {
            let said = refusal(&format!("from: a.csv\nto: {to}"));
            assert!(said.contains(says), "{to}: {said}");
        }
    }

    #[test]
    fn the_file_beside_the_address_is_inside_the_protocols_folder() {
        for path in ["/etc/hosts", "../.env", "s3://bucket/a.csv"] {
            let said = refusal(&format!("from: {path}\nto: ftp://files.example/a.csv"));
            assert!(said.contains("`from` is a"), "{said}");
            let with = format!("from: ftp://files.example/\nto: {path}");
            let with = serde_yaml::from_str(&with).unwrap();
            let said = crate::operator::opendal_list::OpendalListConfig::parse(&with)
                .unwrap_err()
                .to_string();
            assert!(said.contains("`to` is a"), "{said}");
        }
    }

    #[test]
    fn a_password_in_the_address_is_refused_and_not_repeated() {
        let said = refusal("from: a.csv\nto: ftp://sam:hunter2@files.example/a.csv");
        assert!(!said.contains("hunter2"), "{said}");

        // The same by the check a step goes through when it is recorded, which reads the
        // schema first.
        for (op, key, address) in [
            ("opendal_put", "to", "ftp://sam:hunter2@files.example/out/"),
            (
                "opendal_put",
                "to",
                "https://sam:hunter2@files.example/a.csv",
            ),
            ("opendal_list", "from", "https://sam:hunter2@files.example/"),
        ] {
            let mut with = serde_json::json!({ "from": "a.csv", "to": "b.csv" });
            with[key] = address.into();
            let checked = crate::operator::check_with_full(op, &with).unwrap();
            assert!(!checked.valid, "{op} admits {address}");
            for fault in checked.faults {
                assert!(!fault.message.contains("hunter2"), "{}", fault.message);
            }
        }
        assert!(said.contains("credential"), "{said}");
    }

    #[test]
    fn it_reads_its_file_and_publishes_on_every_run() {
        let with =
            serde_yaml::from_str("from: build/a.csv\nto: ftp://files.example/a.csv").unwrap();
        assert_eq!(OpendalPut.assets(&with).unwrap().reads, ["build/a.csv"]);
        assert!(OpendalPut.publishes() && OpendalPut.always_runs());
    }
}
