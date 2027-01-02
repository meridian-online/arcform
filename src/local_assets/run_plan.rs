//! The local asset packs a run needs: which steps require which packs, which revision
//! each resolves to, whether a step is stale because its pack changed, the preflight
//! report, and the download policy (`--offline`, the size threshold, the TTY prompt).
//!
//! Free of `clap` types: the CLI turns its flags into [`AssetRunOptions`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use serde::Serialize;

use super::catalogue::{
    PackCatalogue, PackDef, PackPolicy, PackRevision, snowflake_driver_pack_for_host,
};
use super::download::{DownloadEvent, pull_pack};
use super::inspect::format_bytes;
use super::store::{AssetStore, InstalledRevision, InstalledVia};
use crate::contract::PackUsage;
use crate::error::{Error, Result};
use crate::manifest::{Manifest, PackPin};
use crate::operator::{PackRequirement, ResolvedPack};

/// Environment variable overriding the auto-download size threshold, in bytes of
/// `download_bytes`.
pub(crate) const AUTO_DOWNLOAD_MAX_BYTES_ENV: &str = "ARCFORM_AUTO_DOWNLOAD_MAX_BYTES";

/// Default auto-download size threshold: 100 MB of `download_bytes`.
pub(crate) const DEFAULT_AUTO_DOWNLOAD_MAX_BYTES: u64 = 104_857_600;

/// Environment variable that, set to anything but empty or `0`, refuses every pack
/// download, as `--offline` does.
pub(crate) const OFFLINE_ENV: &str = "ARCFORM_OFFLINE";

/// The auto-download threshold from [`AUTO_DOWNLOAD_MAX_BYTES_ENV`], or the default.
pub(crate) fn auto_download_threshold() -> Result<u64> {
    match std::env::var(AUTO_DOWNLOAD_MAX_BYTES_ENV) {
        Ok(raw) if !raw.trim().is_empty() => {
            raw.trim()
                .parse::<u64>()
                .map_err(|_| Error::LocalAssetThresholdInvalid {
                    var: AUTO_DOWNLOAD_MAX_BYTES_ENV,
                    value: raw.clone(),
                })
        }
        _ => Ok(DEFAULT_AUTO_DOWNLOAD_MAX_BYTES),
    }
}

/// Whether [`OFFLINE_ENV`] asks for no downloads.
pub(crate) fn offline_from_env() -> bool {
    std::env::var(OFFLINE_ENV).is_ok_and(|v| {
        let v = v.trim();
        !v.is_empty() && v != "0"
    })
}

/// How `arc run` may treat packs it needs and does not have.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AssetRunOptions {
    /// `--download-assets`: consent to packs at or above the threshold without a prompt.
    pub download_assets: bool,
    /// `--no-download-assets`, `--offline` or `ARCFORM_OFFLINE=1`: never download packs.
    pub no_download: bool,
    /// `--offline`: never touch the network for packs or declared DuckDB extensions.
    /// Distinct from `no_download` (`--no-download-assets`), which stays packs-only.
    pub offline: bool,
    /// `--verify-assets`: re-hash every byte of each pack the run loads.
    pub verify_assets: bool,
}

/// The fingerprint recorded as [`crate::state::StepState::pack_hash`]: each pack's id and
/// `pack_sha256`, sorted by id, as `<id>@<sha256>` joined by `,`. Empty for no packs.
pub(crate) fn pack_fingerprint<'a>(packs: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    let sorted: BTreeMap<&str, &str> = packs.into_iter().collect();
    sorted
        .iter()
        .map(|(id, sha)| format!("{id}@{sha}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// Read a fingerprint back into `pack id -> pack_sha256`.
fn parse_fingerprint(raw: &str) -> HashMap<&str, &str> {
    raw.split(',')
        .filter_map(|entry| entry.split_once('@'))
        .collect()
}

/// One pack the Protocol needs, resolved against the catalogue and the local store.
#[derive(Debug, Clone)]
pub(crate) struct PackTarget {
    pub def: PackDef,
    /// The Protocol's pin under top-level `packs:`, if it has one.
    pub pin: Option<PackPin>,
    /// The catalogue revision to install when the pack is missing: the pinned revision,
    /// or the newest for an unpinned rolling pack. `None` when a pin names a revision this
    /// catalogue does not hold.
    pub revision: Option<PackRevision>,
    /// The installed revision the run would load, if there is one.
    pub installed: Option<InstalledRevision>,
    /// Steps that require the pack, in manifest order, with the reason each gave.
    pub steps: Vec<(String, String)>,
}

impl PackTarget {
    /// The policy that applies: a pinned pack, or any pack with an explicit pin, loads
    /// exactly that revision; an unpinned rolling pack floats on the active install.
    fn effective_policy(&self) -> PackPolicy {
        if self.pin.is_some() {
            PackPolicy::Pinned
        } else {
            self.def.policy
        }
    }

    /// The `pack_sha256` a step would run with now, if it can be known without the pack:
    /// the pin's digest, or the active rolling install's. `None` for an unpinned rolling
    /// pack with nothing installed, which leaves a clean step clean.
    fn current_sha256(&self) -> Option<&str> {
        if let Some(pin) = &self.pin {
            return Some(pin.sha256.as_str());
        }
        self.installed.as_ref().map(|i| i.pack_sha256.as_str())
    }

    fn install_via(&self) -> InstalledVia {
        match self.effective_policy() {
            PackPolicy::Pinned => InstalledVia::Pinned,
            PackPolicy::Rolling => InstalledVia::Rolling,
        }
    }

    /// The `arc assets pull` argument that installs the revision this target needs:
    /// `<id>@<rev>` for a pin, so a pin on an older revision is not answered with the
    /// newest; the bare id for an unpinned rolling pack, so it installs as the rolling one.
    fn pull_spec(&self) -> String {
        match &self.pin {
            Some(pin) => format!("{}@{}", self.def.id, pin.rev),
            None => self.def.id.clone(),
        }
    }

    /// The steps among `steps` that require this pack, in manifest order.
    fn steps_among<'a>(
        &'a self,
        steps: &'a HashSet<String>,
    ) -> impl Iterator<Item = &'a (String, String)> {
        self.steps.iter().filter(move |(s, _)| steps.contains(s))
    }

    /// The preflight entry for this pack, naming only the steps among `steps` (those that
    /// would run) and their reasons. An installed pack is described by the revision on
    /// disk; a missing one by the revision a run would download.
    fn preflight_entry(&self, steps: &HashSet<String>) -> PreflightPack {
        let (rev, pack_sha256, download_bytes, unpacked_bytes) = match &self.installed {
            Some(installed) => {
                let known = self.def.find_revision(&installed.rev);
                (
                    installed.rev.clone(),
                    installed.pack_sha256.clone(),
                    known.map(PackRevision::download_bytes).unwrap_or(0),
                    known
                        .map(PackRevision::unpacked_bytes)
                        .unwrap_or(installed.installed_bytes),
                )
            }
            None => match &self.revision {
                Some(r) => (
                    r.rev.clone(),
                    r.pack_sha256.clone(),
                    r.download_bytes(),
                    r.unpacked_bytes(),
                ),
                None => (String::new(), String::new(), 0, 0),
            },
        };
        let used_by_hooks = self.steps_among(steps).any(|(s, _)| s == HOOK_PACK_KEY);
        PreflightPack {
            pack_id: self.def.id.clone(),
            name: self.def.name.clone(),
            policy: self.effective_policy().as_str().to_string(),
            rev,
            pack_sha256,
            download_bytes,
            unpacked_bytes,
            steps: self
                .steps_among(steps)
                .filter(|(s, _)| s != HOOK_PACK_KEY)
                .map(|(s, _)| s.clone())
                .collect(),
            used_by_hooks,
            reasons: self
                .steps_among(steps)
                .map(|(_, r)| r.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            pull: self.pull_spec(),
        }
    }
}

/// One pack in a [`PreflightReport`] list.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PreflightPack {
    pub pack_id: String,
    pub name: String,
    pub policy: String,
    pub rev: String,
    pub pack_sha256: String,
    pub download_bytes: u64,
    pub unpacked_bytes: u64,
    pub steps: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub used_by_hooks: bool,
    pub reasons: Vec<String>,
    /// The `arc assets pull` argument that installs this revision: `<id>@<rev>` for a
    /// pin, the bare id for an unpinned rolling pack.
    pub pull: String,
}

/// A pin under `packs:` naming a revision this arc's catalogue does not hold.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct UnknownPin {
    pub pack_id: String,
    pub rev: String,
    pub sha256: String,
    pub steps: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub used_by_hooks: bool,
}

/// What `arc run --preflight-assets` reports: the packs the steps that would run need,
/// by what a run would have to do about each. Nothing is downloaded and nothing runs.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PreflightReport {
    pub assets_root: PathBuf,
    pub free_bytes: u64,
    pub threshold_bytes: u64,
    /// Installed and passing the fast check.
    pub satisfied: Vec<PreflightPack>,
    /// Missing, smaller than the threshold: a run downloads them without asking.
    pub auto_download: Vec<PreflightPack>,
    /// Missing, at or above the threshold: a run asks first (or needs `--download-assets`).
    pub confirm_required: Vec<PreflightPack>,
    /// Installed, but failing the fast check: `arc assets pull --force <pull>` repairs them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub corrupt: Vec<PreflightPack>,
    /// Pins naming a revision this arc does not know: upgrade arc.
    pub unknown_pins: Vec<UnknownPin>,
}

/// Resolve a caller-supplied Snowflake ADBC driver library value, returning `Some(path)`
/// only when it is non-empty and names an existing regular file.
fn process_snowflake_driver_path_from(raw: Option<std::ffi::OsString>) -> Option<PathBuf> {
    raw.filter(|v| !v.is_empty() && std::path::Path::new(v).is_file())
        .map(PathBuf::from)
}

/// Path to a caller-supplied Snowflake ADBC driver library from `SNOWFLAKE_ADBC_DRIVER_PATH`,
/// when set in the process environment to an existing regular file.
pub(crate) fn process_snowflake_driver_path() -> Option<PathBuf> {
    process_snowflake_driver_path_from(std::env::var_os(super::catalogue::SNOWFLAKE_DRIVER_ENV))
}

/// Every pack the Protocol's steps require, resolved once per run.
#[derive(Debug, Default)]
pub(crate) struct PackPlan {
    /// Step name -> the packs it requires.
    by_step: HashMap<String, Vec<PackRequirement>>,
    /// Pack id -> its resolution.
    targets: BTreeMap<String, PackTarget>,
    store: Option<AssetStore>,
    #[cfg(test)]
    snowflake_driver_override: bool,
    #[cfg(test)]
    simulate_no_snowflake_driver_pack: bool,
}

/// Synthetic step key tracking packs required by lifecycle hooks.
pub(crate) const HOOK_PACK_KEY: &str = "__arc_hooks__";

impl PackPlan {
    /// Resolve the packs `manifest`'s operator steps require. Opens neither the catalogue
    /// file nor the store when no step requires a pack.
    pub(crate) fn build(manifest: &Manifest) -> Result<Self> {
        let mut plan = Self::default();
        let mut order: Vec<(String, PackRequirement)> = Vec::new();
        for step in manifest.leaves_to_read() {
            let Some(op_ref) = step.op.as_deref() else {
                continue;
            };
            let reqs = crate::operator::required_packs_for(op_ref, step.with.as_ref())?;
            if reqs.is_empty() {
                continue;
            }
            for req in &reqs {
                order.push((step.name.clone(), req.clone()));
            }
            plan.by_step.insert(step.name.clone(), reqs);
        }
        if order.is_empty() {
            return Ok(plan);
        }
        plan.resolve_requirements(manifest, order)?;
        Ok(plan)
    }

    #[cfg(test)]
    pub(crate) fn set_store(&mut self, store: AssetStore) {
        self.store = Some(store);
    }

    #[cfg(test)]
    pub(crate) fn set_snowflake_driver_override(&mut self, present: bool) {
        self.snowflake_driver_override = present;
    }

    #[cfg(test)]
    pub(crate) fn set_simulate_no_snowflake_driver_pack(&mut self, missing: bool) {
        self.simulate_no_snowflake_driver_pack = missing;
    }

    /// Add packs required by connections that planned steps or lifecycle hooks use
    /// (currently the host's pinned Snowflake ADBC driver pack whenever a step or hook
    /// attaches a Snowflake connection and `SNOWFLAKE_ADBC_DRIVER_PATH` does not already
    /// point to an existing file).
    pub(crate) fn add_connection_packs(
        &mut self,
        manifest: &Manifest,
        step_needs: &HashMap<String, crate::connection::Needs>,
        hook_needs: &[crate::connection::Needs],
    ) -> Result<()> {
        #[cfg(test)]
        if self.simulate_no_snowflake_driver_pack {
            return Ok(());
        }
        #[cfg(test)]
        let has_driver =
            process_snowflake_driver_path().is_some() || self.snowflake_driver_override;
        #[cfg(not(test))]
        let has_driver = process_snowflake_driver_path().is_some();
        self.add_connection_packs_with(manifest, step_needs, hook_needs, has_driver)
    }

    fn add_connection_packs_with(
        &mut self,
        manifest: &Manifest,
        step_needs: &HashMap<String, crate::connection::Needs>,
        hook_needs: &[crate::connection::Needs],
        has_process_snowflake_driver: bool,
    ) -> Result<()> {
        if has_process_snowflake_driver {
            return Ok(());
        }
        let Some((pack_id, _)) = snowflake_driver_pack_for_host() else {
            return Ok(());
        };
        let implicit_snowflake =
            crate::connection::ConnectionType::from_engine_name(&manifest.engine)
                == Some(crate::connection::ConnectionType::Snowflake);
        let needs_snowflake = |needs: &crate::connection::Needs, skip_write_dest: Option<&str>| {
            manifest.connections.iter().any(|(name, conn)| {
                conn.r#type == crate::connection::ConnectionType::Snowflake
                    && needs.includes(name)
                    && !skip_write_dest.is_some_and(|dest| dest.eq_ignore_ascii_case(name))
            }) || (implicit_snowflake && needs.includes(crate::connection::IMPLICIT_ENGINE_ALIAS))
        };

        let write_dest_by_step: HashMap<&str, &str> = manifest
            .in_run_order()
            .into_iter()
            .filter_map(|step| {
                let uses = crate::operator::step_connection(step).filter(|u| u.writes)?;
                Some((step.name.as_str(), uses.name))
            })
            .collect();

        let mut order: Vec<(String, PackRequirement)> = Vec::new();
        let reason = "Snowflake ADBC driver for DuckDB's snowflake extension";
        let mut step_names: Vec<&String> = step_needs.keys().collect();
        step_names.sort();
        for step_name in step_names {
            let needs = &step_needs[step_name];
            // `database_write@1` writes to Snowflake through `snowflake-connector-python`,
            // so its own destination does not need the DuckDB Snowflake ADBC driver pack.
            let skip_dest = write_dest_by_step.get(step_name.as_str()).copied();
            if needs_snowflake(needs, skip_dest) {
                let req = PackRequirement {
                    pack_id: pack_id.to_string(),
                    reason: reason.to_string(),
                };
                let entry = self.by_step.entry(step_name.clone()).or_default();
                if !entry.iter().any(|r| r.pack_id == pack_id) {
                    entry.push(req.clone());
                    order.push((step_name.clone(), req));
                }
            }
        }
        if hook_needs.iter().any(|n| needs_snowflake(n, None)) {
            let req = PackRequirement {
                pack_id: pack_id.to_string(),
                reason: reason.to_string(),
            };
            let entry = self.by_step.entry(HOOK_PACK_KEY.to_string()).or_default();
            if !entry.iter().any(|r| r.pack_id == pack_id) {
                entry.push(req.clone());
                order.push((HOOK_PACK_KEY.to_string(), req));
            }
        }
        if !order.is_empty() {
            self.resolve_requirements(manifest, order)?;
        }
        Ok(())
    }

    /// Whether any lifecycle hook requires a pack.
    pub(crate) fn hooks_require_packs(&self) -> bool {
        self.by_step.contains_key(HOOK_PACK_KEY)
    }

    /// Full path to the installed Snowflake ADBC driver library on this host, once ensured.
    pub(crate) fn snowflake_driver_path(&self) -> Option<PathBuf> {
        let (pack_id, lib_name) = snowflake_driver_pack_for_host()?;
        let installed = self.targets.get(pack_id)?.installed.as_ref()?;
        Some(installed.data_dir().join(lib_name))
    }

    fn resolve_requirements(
        &mut self,
        manifest: &Manifest,
        order: Vec<(String, PackRequirement)>,
    ) -> Result<()> {
        let catalogue = PackCatalogue::from_env()?;
        let store = match &self.store {
            Some(store) => store.clone(),
            None => {
                let store = AssetStore::from_env()?;
                self.store = Some(store.clone());
                store
            }
        };
        for (step_name, req) in order {
            if let Some(target) = self.targets.get_mut(&req.pack_id) {
                if !target.steps.iter().any(|(s, _)| s == &step_name) {
                    target.steps.push((step_name, req.reason));
                }
                continue;
            }
            let def = catalogue.get(&req.pack_id).cloned().ok_or_else(|| {
                Error::LocalAssetUnknownPack {
                    pack_id: req.pack_id.clone(),
                }
            })?;
            let pin = manifest.packs.get(&req.pack_id).cloned();
            let revision = match &pin {
                Some(pin) => def.find_revision(&pin.rev).cloned(),
                None => def.latest_revision().cloned(),
            };
            let installed = store.resolve_installed(&def.id, pin.as_ref(), def.policy)?;
            self.targets.insert(
                req.pack_id.clone(),
                PackTarget {
                    def,
                    pin,
                    revision,
                    installed,
                    steps: vec![(step_name, req.reason)],
                },
            );
        }
        Ok(())
    }

    /// Whether any step requires a pack.
    pub(crate) fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Whether `step` requires a pack.
    pub(crate) fn requires_packs(&self, step: &str) -> bool {
        self.by_step.contains_key(step)
    }

    fn step_targets(&self, step: &str) -> impl Iterator<Item = &PackTarget> {
        self.by_step
            .get(step)
            .into_iter()
            .flatten()
            .filter_map(|req| self.targets.get(&req.pack_id))
    }

    /// Why `step`, otherwise clean, is stale because of its packs, measured against the
    /// fingerprint its last run recorded; `None` when its packs leave it clean.
    ///
    /// A pack whose digest cannot be known without it (an unpinned rolling pack with
    /// nothing installed) is not compared: removing a rolling pack after a clean run
    /// keeps the step skipped.
    pub(crate) fn staleness_reason(&self, step: &str, prior_pack_hash: &str) -> Option<String> {
        let prior = parse_fingerprint(prior_pack_hash);
        for target in self.step_targets(step) {
            let Some(current) = target.current_sha256() else {
                continue;
            };
            match prior.get(target.def.id.as_str()) {
                Some(recorded) if recorded.eq_ignore_ascii_case(current) => {}
                Some(_) => return Some(format!("pack '{}' updated", target.def.id)),
                None => {
                    return Some(format!(
                        "pack '{}' not recorded at the step's last run",
                        target.def.id
                    ));
                }
            }
        }
        None
    }

    /// The pack targets the steps in `steps` require, each once, in pack-id order.
    fn targets_for<'a>(&'a self, steps: &HashSet<String>) -> Vec<&'a PackTarget> {
        let needed: BTreeSet<&str> = steps
            .iter()
            .flat_map(|s| self.by_step.get(s).into_iter().flatten())
            .map(|req| req.pack_id.as_str())
            .collect();
        needed
            .into_iter()
            .filter_map(|id| self.targets.get(id))
            .collect()
    }

    /// Classify the packs the steps in `steps` need, touching neither the network nor
    /// any step.
    pub(crate) fn preflight(&self, steps: &HashSet<String>) -> Result<PreflightReport> {
        let threshold_bytes = auto_download_threshold()?;
        let store = match &self.store {
            Some(store) => store.clone(),
            None => AssetStore::from_env()?,
        };
        let mut report = PreflightReport {
            assets_root: store.root().to_path_buf(),
            free_bytes: store.free_bytes().unwrap_or(0),
            threshold_bytes,
            satisfied: Vec::new(),
            auto_download: Vec::new(),
            confirm_required: Vec::new(),
            corrupt: Vec::new(),
            unknown_pins: Vec::new(),
        };
        for target in self.targets_for(steps) {
            if let Some(installed) = &target.installed {
                if store.fast_check(installed).is_ok() {
                    report.satisfied.push(target.preflight_entry(steps));
                } else {
                    report.corrupt.push(target.preflight_entry(steps));
                }
                continue;
            }
            let Some(revision) = &target.revision else {
                let pin = target.pin.clone().unwrap_or(PackPin {
                    rev: String::new(),
                    sha256: String::new(),
                });
                let used_by_hooks = target.steps_among(steps).any(|(s, _)| s == HOOK_PACK_KEY);
                report.unknown_pins.push(UnknownPin {
                    pack_id: target.def.id.clone(),
                    rev: pin.rev,
                    sha256: pin.sha256,
                    steps: target
                        .steps_among(steps)
                        .filter(|(s, _)| s != HOOK_PACK_KEY)
                        .map(|(s, _)| s.clone())
                        .collect(),
                    used_by_hooks,
                });
                continue;
            };
            if revision.download_bytes() < threshold_bytes {
                report.auto_download.push(target.preflight_entry(steps));
            } else {
                report.confirm_required.push(target.preflight_entry(steps));
            }
        }
        Ok(report)
    }

    /// Make every pack the steps in `steps` need present and checked, downloading what
    /// `options` and the threshold allow, before any step runs.
    ///
    /// Everything that can refuse the run does so before the first byte is fetched: an
    /// unknown pin, a run that may not download, an installed pack that fails its check,
    /// and a declined prompt. Only then are the missing packs downloaded.
    pub(crate) fn ensure(
        &mut self,
        steps: &HashSet<String>,
        options: AssetRunOptions,
    ) -> Result<()> {
        let needed: Vec<String> = self
            .targets_for(steps)
            .into_iter()
            .map(|t| t.def.id.clone())
            .collect();
        if needed.is_empty() {
            return Ok(());
        }
        let store = self.store.clone().ok_or(Error::LocalAssetRootMissing)?;
        let threshold = auto_download_threshold()?;
        let no_download = options.no_download || offline_from_env();

        // An unknown pin can never be satisfied; the rest are the packs to download.
        let mut missing: Vec<&PackTarget> = Vec::new();
        for id in &needed {
            let target = &self.targets[id];
            if target.installed.is_some() {
                continue;
            }
            if target.revision.is_none() {
                return Err(Error::LocalAssetUnknownRevision {
                    pack_id: id.clone(),
                    rev: target
                        .pin
                        .as_ref()
                        .map(|p| p.rev.clone())
                        .unwrap_or_default(),
                });
            }
            missing.push(target);
        }
        if no_download && !missing.is_empty() {
            return Err(Error::LocalAssetDownloadRefused {
                is_are: if missing.len() == 1 { "is" } else { "are" },
                pack_ids: missing
                    .iter()
                    .map(|t| t.def.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                pull: missing
                    .iter()
                    .map(|t| format!("`arc assets pull {}`", t.pull_spec()))
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }

        // The installed packs are checked before anything is downloaded.
        for id in &needed {
            let target = &self.targets[id];
            if let Some(installed) = &target.installed {
                let checked = if options.verify_assets {
                    store.full_verify(installed)
                } else {
                    store.fast_check(installed)
                };
                checked.map_err(|e| corrupt(target, e))?;
            }
        }

        // Every pack at or above the threshold is agreed to before the first download.
        let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        for target in &missing {
            let revision = target
                .revision
                .as_ref()
                .expect("unknown pins refused above");
            let bytes = revision.download_bytes();
            if bytes < threshold || options.download_assets {
                continue;
            }
            if interactive {
                if !confirm_download(&target.def, bytes)? {
                    return Err(Error::LocalAssetDownloadDeclined {
                        pack_id: target.def.id.clone(),
                        pull: target.pull_spec(),
                    });
                }
            } else {
                eprintln!(
                    "note: downloading {} ({}, {}): at or above the {} auto-download \
                     threshold; pass --no-download-assets to refuse",
                    target.def.name,
                    target.def.id,
                    format_bytes(bytes),
                    format_bytes(threshold)
                );
            }
        }

        let missing: Vec<String> = missing.iter().map(|t| t.def.id.clone()).collect();
        for id in &missing {
            let target = &self.targets[id];
            let revision = target.revision.clone().expect("unknown pins refused above");
            let installed = pull_pack(
                &store,
                &target.def,
                &revision,
                target.install_via(),
                false,
                &mut stderr_progress(),
            )?;
            if options.verify_assets {
                store
                    .full_verify(&installed)
                    .map_err(|e| corrupt(target, e))?;
            }
            self.targets.get_mut(id).expect("target exists").installed = Some(installed);
        }
        Ok(())
    }

    /// The resolved packs handed to `step`'s operator through `OpContext::packs`.
    pub(crate) fn resolved_for_step(&self, step: &str) -> Result<HashMap<String, ResolvedPack>> {
        let mut packs = HashMap::new();
        for target in self.step_targets(step) {
            let installed =
                target
                    .installed
                    .as_ref()
                    .ok_or_else(|| Error::LocalAssetNotInstalled {
                        pack_id: target.def.id.clone(),
                    })?;
            packs.insert(
                target.def.id.clone(),
                ResolvedPack {
                    pack_id: target.def.id.clone(),
                    revision: installed.rev.clone(),
                    pack_sha256: installed.pack_sha256.clone(),
                    policy: target.effective_policy(),
                    data_dir: installed.data_dir(),
                },
            );
        }
        Ok(packs)
    }

    /// What the run records for `step`: its packs for the run contract, and the
    /// fingerprint for the state backend. Empty for a step that uses no pack.
    pub(crate) fn usage_for_step(&self, step: &str) -> (Vec<PackUsage>, String) {
        let mut usages: Vec<PackUsage> = self
            .step_targets(step)
            .filter_map(|target| {
                target.installed.as_ref().map(|installed| PackUsage {
                    pack_id: target.def.id.clone(),
                    revision: installed.rev.clone(),
                    pack_sha256: installed.pack_sha256.clone(),
                    policy: target.effective_policy().as_str().to_string(),
                })
            })
            .collect();
        usages.sort_by(|a, b| a.pack_id.cmp(&b.pack_id));
        usages.dedup_by(|a, b| a.pack_id == b.pack_id);
        let fingerprint = pack_fingerprint(
            usages
                .iter()
                .map(|u| (u.pack_id.as_str(), u.pack_sha256.as_str())),
        );
        (usages, fingerprint)
    }
}

/// Return the installed host Snowflake ADBC driver library path in `store` without
/// downloading anything, or `None` if no pack is published for this host or it is not yet
/// installed.
pub(crate) fn installed_snowflake_driver_path_in(store: &AssetStore) -> Option<PathBuf> {
    let (pack_id, lib_name) = snowflake_driver_pack_for_host()?;
    let catalogue = PackCatalogue::from_env().ok()?;
    let def = catalogue.get(pack_id)?;
    let installed = store.resolve_installed(pack_id, None, def.policy).ok()??;
    store.fast_check(&installed).ok()?;
    let lib = installed.data_dir().join(lib_name);
    lib.is_file().then_some(lib)
}

/// Return the installed host Snowflake ADBC driver library path without downloading
/// anything, or `None` if no pack is published for this host or it is not yet installed.
pub(crate) fn installed_snowflake_driver_path() -> Option<PathBuf> {
    let store = AssetStore::from_env().ok()?;
    installed_snowflake_driver_path_in(&store)
}

/// Ensure the host's pinned Snowflake ADBC driver pack is installed in `store` and return
/// the path to its shared library (`libadbc_driver_snowflake.{dylib,so}`).
pub(crate) fn ensure_snowflake_driver_path_in(
    store: &AssetStore,
    offline: bool,
) -> Result<PathBuf> {
    let Some((pack_id, lib_name)) = snowflake_driver_pack_for_host() else {
        return Err(Error::ConnectionUnavailable {
            connection: "snowflake".to_string(),
            reason: "no pinned Snowflake ADBC driver pack is published for this platform"
                .to_string(),
        });
    };
    let catalogue = PackCatalogue::from_env()?;
    let def = catalogue
        .get(pack_id)
        .ok_or_else(|| Error::LocalAssetUnknownPack {
            pack_id: pack_id.to_string(),
        })?;
    let revision = def
        .latest_revision()
        .ok_or_else(|| Error::LocalAssetUnknownRevision {
            pack_id: pack_id.to_string(),
            rev: "latest".to_string(),
        })?;
    if let Some(installed) = store.resolve_installed(pack_id, None, def.policy)? {
        store.fast_check(&installed)?;
        return Ok(installed.data_dir().join(lib_name));
    }
    if offline || offline_from_env() {
        return Err(Error::LocalAssetDownloadRefused {
            is_are: "is",
            pack_ids: pack_id.to_string(),
            pull: format!("`arc assets pull {pack_id}`"),
        });
    }
    let installed = pull_pack(
        store,
        def,
        revision,
        InstalledVia::Rolling,
        false,
        &mut stderr_progress(),
    )?;
    Ok(installed.data_dir().join(lib_name))
}

/// Ensure the host's pinned Snowflake ADBC driver pack is installed and return the path
/// to its shared library (`libadbc_driver_snowflake.{dylib,so}`), for standalone callers
/// such as `arc database` that run outside `arc run`.
pub(crate) fn ensure_snowflake_driver_path(offline: bool) -> Result<PathBuf> {
    let store = AssetStore::from_env()?;
    ensure_snowflake_driver_path_in(&store, offline)
}

/// A pack that failed its check on load, named as the `arc assets pull --force`
/// argument that repairs the revision the run loads: `<id>@<rev>` for a pin, since the
/// bare id would install the newest revision and leave the pinned one broken.
fn corrupt(target: &PackTarget, error: Error) -> Error {
    let detail = match error {
        Error::LocalAssetCorrupt { detail, .. } => detail,
        other => other.to_string(),
    };
    Error::LocalAssetCorrupt {
        pack_id: target.pull_spec(),
        detail,
    }
}

/// Ask on the terminal before a download at or above the threshold.
fn confirm_download(def: &PackDef, bytes: u64) -> Result<bool> {
    let mut stderr = std::io::stderr();
    let _ = write!(
        stderr,
        "Download {} ({})? [y/N] ",
        def.name,
        format_bytes(bytes)
    );
    let _ = stderr.flush();
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

/// Download progress written to stderr, a line per stage and per whole ten percent.
fn stderr_progress() -> impl FnMut(DownloadEvent) {
    use crate::terminal::{self, VerbTone};
    let style = terminal::Style::stderr();
    let mut last_decile: Option<u64> = None;
    let mut started: Option<std::time::Instant> = None;
    move |event| match event {
        DownloadEvent::PackStart {
            pack_id,
            rev,
            download_bytes,
            ..
        } => {
            started = Some(std::time::Instant::now());
            let detail = style.dimmed(format!("(rev {rev}, {})", format_bytes(download_bytes)));
            eprintln!(
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Running,
                    "Downloading",
                    &pack_id,
                    Some(&detail),
                    None,
                )
            );
        }
        DownloadEvent::PackProgress {
            pack_id,
            downloaded_bytes,
            total_bytes,
            ..
        } if total_bytes > 0 => {
            let decile = downloaded_bytes.saturating_mul(10) / total_bytes;
            if last_decile != Some(decile) {
                last_decile = Some(decile);
                eprintln!(
                    "  {pack_id}: {} of {}",
                    format_bytes(downloaded_bytes),
                    format_bytes(total_bytes)
                );
            }
        }
        DownloadEvent::PackComplete {
            pack_id,
            rev,
            installed_bytes,
            ..
        } => {
            let elapsed = started.take().map(|s| s.elapsed());
            let detail = style.dimmed(format!("(rev {rev}, {})", format_bytes(installed_bytes)));
            eprintln!(
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Done,
                    "Installed",
                    &pack_id,
                    Some(&detail),
                    elapsed,
                )
            );
        }
        _ => {}
    }
}

#[cfg(test)]
impl PackPlan {
    /// Build a single-pack plan in tests with a pinned installed digest for `step`.
    pub(crate) fn for_step_digest(step: &str, pack_id: &str, sha256: &str) -> Self {
        let mut plan = Self::default();
        plan.by_step.insert(
            step.to_string(),
            vec![PackRequirement {
                pack_id: pack_id.to_string(),
                reason: "test".to_string(),
            }],
        );
        plan.targets.insert(
            pack_id.to_string(),
            PackTarget {
                def: PackDef {
                    id: pack_id.to_string(),
                    name: pack_id.to_string(),
                    description: String::new(),
                    operators: vec![],
                    connections: Vec::new(),
                    policy: PackPolicy::Rolling,
                    revisions: vec![],
                },
                pin: None,
                revision: None,
                installed: Some(InstalledRevision {
                    rev: "r1".to_string(),
                    pack_sha256: sha256.to_string(),
                    installed_bytes: 1,
                    installed_at: "t".to_string(),
                    installed_via: InstalledVia::Rolling,
                    path: PathBuf::from("/test-pack"),
                }),
                steps: vec![(step.to_string(), "test".to_string())],
            },
        );
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_is_sorted_and_round_trips() {
        let fp = pack_fingerprint([("zeta", "22"), ("alpha", "11")]);
        assert_eq!(fp, "alpha@11,zeta@22");
        let parsed = parse_fingerprint(&fp);
        assert_eq!(parsed.get("alpha"), Some(&"11"));
        assert_eq!(parsed.get("zeta"), Some(&"22"));
        assert_eq!(pack_fingerprint(std::iter::empty()), "");
        assert!(parse_fingerprint("").is_empty());
    }

    fn target(policy: PackPolicy, pin: Option<&str>, installed: Option<&str>) -> PackTarget {
        PackTarget {
            def: PackDef {
                id: "p".into(),
                name: "P".into(),
                description: "d".into(),
                operators: vec![],
                connections: Vec::new(),
                policy,
                revisions: vec![],
            },
            pin: pin.map(|sha| PackPin {
                rev: "r".into(),
                sha256: sha.into(),
            }),
            revision: None,
            installed: installed.map(|sha| InstalledRevision {
                rev: "r".into(),
                pack_sha256: sha.into(),
                installed_bytes: 1,
                installed_at: "t".into(),
                installed_via: InstalledVia::Rolling,
                path: PathBuf::from("/x"),
            }),
            steps: vec![("s".into(), "why".into())],
        }
    }

    fn plan_with(target: PackTarget) -> PackPlan {
        let mut plan = PackPlan::default();
        plan.by_step.insert(
            "s".into(),
            vec![PackRequirement {
                pack_id: "p".into(),
                reason: "why".into(),
            }],
        );
        plan.targets.insert("p".into(), target);
        plan
    }

    #[test]
    fn absent_rolling_pack_leaves_a_clean_step_clean() {
        let plan = plan_with(target(PackPolicy::Rolling, None, None));
        assert_eq!(plan.staleness_reason("s", "p@aaa"), None);
    }

    #[test]
    fn a_different_active_rolling_revision_is_a_pack_update() {
        let plan = plan_with(target(PackPolicy::Rolling, None, Some("bbb")));
        assert_eq!(
            plan.staleness_reason("s", "p@aaa").as_deref(),
            Some("pack 'p' updated")
        );
        assert_eq!(plan.staleness_reason("s", "p@bbb"), None);
    }

    #[test]
    fn a_changed_pin_is_stale_even_when_nothing_is_installed() {
        let plan = plan_with(target(PackPolicy::Pinned, Some("ccc"), None));
        assert_eq!(
            plan.staleness_reason("s", "p@aaa").as_deref(),
            Some("pack 'p' updated")
        );
        assert_eq!(plan.staleness_reason("s", "p@ccc"), None);
        assert!(plan.staleness_reason("s", "").is_some());
    }

    #[test]
    fn a_step_with_no_packs_is_never_pack_stale() {
        let plan = plan_with(target(PackPolicy::Rolling, None, Some("bbb")));
        assert_eq!(plan.staleness_reason("other", ""), None);
    }

    #[test]
    fn add_connection_packs_skips_snowflake_driver_when_env_points_to_existing_file() {
        let Some((pack_id, _)) = snowflake_driver_pack_for_host() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let driver = dir.path().join("libadbc_driver_snowflake.dylib");
        std::fs::write(&driver, b"fake").unwrap();
        let missing = dir.path().join("does-not-exist.dylib");

        assert_eq!(
            process_snowflake_driver_path_from(Some(driver.as_os_str().to_os_string())),
            Some(driver.clone())
        );
        assert_eq!(
            process_snowflake_driver_path_from(Some(missing.as_os_str().to_os_string())),
            None
        );
        assert_eq!(
            process_snowflake_driver_path_from(Some(std::ffi::OsString::new())),
            None
        );
        assert_eq!(process_snowflake_driver_path_from(None), None);

        let manifest: Manifest = serde_yaml::from_str(
            "name: sf_env_pack\n\
             connections:\n\
             \x20 sf:\n\
             \x20   type: snowflake\n\
             \x20   host: acme-test\n\
             steps:\n\
             \x20 - name: pull\n\
             \x20   sql: pull.sql\n\
             \x20   connection: sf\n",
        )
        .unwrap();
        let mut step_needs = HashMap::new();
        let mut needs = crate::connection::Needs::none();
        needs.insert("sf");
        step_needs.insert("pull".to_string(), needs);

        let mut plan_with_env = PackPlan::default();
        plan_with_env.set_store(AssetStore::at(dir.path().join("empty_assets")));
        plan_with_env
            .add_connection_packs_with(&manifest, &step_needs, &[], true)
            .unwrap();
        assert!(
            plan_with_env.is_empty(),
            "valid SNOWFLAKE_ADBC_DRIVER_PATH must skip adding {pack_id}"
        );

        let mut plan_missing = PackPlan::default();
        plan_missing.set_store(AssetStore::at(dir.path().join("empty_assets")));
        plan_missing
            .add_connection_packs_with(&manifest, &step_needs, &[], false)
            .unwrap();
        assert!(
            plan_missing.targets.contains_key(pack_id),
            "unset or invalid SNOWFLAKE_ADBC_DRIVER_PATH must still register {pack_id}"
        );

        // Hook-only Snowflake need appears in preflight report with `used_by_hooks: true`
        // and never leaks the synthetic `HOOK_PACK_KEY` into `steps`.
        let mut hook_plan = PackPlan::default();
        hook_plan.set_store(AssetStore::at(dir.path().join("empty_assets")));
        let mut hook_needs = crate::connection::Needs::none();
        hook_needs.insert("sf");
        hook_plan
            .add_connection_packs_with(&manifest, &HashMap::new(), &[hook_needs], false)
            .unwrap();
        let mut ensure = HashSet::new();
        ensure.insert(HOOK_PACK_KEY.to_string());
        let report = hook_plan.preflight(&ensure).unwrap();
        let entries: Vec<&PreflightPack> = report
            .satisfied
            .iter()
            .chain(&report.auto_download)
            .chain(&report.confirm_required)
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].pack_id, pack_id);
        assert!(
            entries[0].steps.is_empty(),
            "synthetic hook key must not appear in PreflightPack.steps: {:?}",
            entries[0].steps
        );
        assert!(entries[0].used_by_hooks);
        let hook_json = serde_json::to_value(entries[0]).unwrap();
        assert_eq!(hook_json["used_by_hooks"], true);

        // Step-only Snowflake need lists the real step name and omits `used_by_hooks` from JSON.
        let mut step_only_ensure = HashSet::new();
        step_only_ensure.insert("pull".to_string());
        let step_report = plan_missing.preflight(&step_only_ensure).unwrap();
        let step_entries: Vec<&PreflightPack> = step_report
            .satisfied
            .iter()
            .chain(&step_report.auto_download)
            .chain(&step_report.confirm_required)
            .collect();
        assert_eq!(step_entries.len(), 1);
        assert_eq!(step_entries[0].steps, vec!["pull".to_string()]);
        assert!(!step_entries[0].used_by_hooks);
        let step_json = serde_json::to_value(step_entries[0]).unwrap();
        assert!(
            step_json.get("used_by_hooks").is_none(),
            "used_by_hooks must be omitted when false: {step_json}"
        );

        // UnknownPin also separates `HOOK_PACK_KEY` from real step names and omits
        // `used_by_hooks` when false.
        let mut unknown_hook_plan = plan_with(target(PackPolicy::Pinned, Some("ccc"), None));
        unknown_hook_plan.set_store(AssetStore::at(dir.path().join("empty_assets")));
        unknown_hook_plan.by_step.insert(
            HOOK_PACK_KEY.to_string(),
            vec![PackRequirement {
                pack_id: "p".into(),
                reason: "hook".into(),
            }],
        );
        unknown_hook_plan
            .targets
            .get_mut("p")
            .unwrap()
            .steps
            .push((HOOK_PACK_KEY.to_string(), "hook".to_string()));
        let hook_only_set = HashSet::from([HOOK_PACK_KEY.to_string()]);
        let unknown_hook_report = unknown_hook_plan.preflight(&hook_only_set).unwrap();
        assert_eq!(unknown_hook_report.unknown_pins.len(), 1);
        assert!(unknown_hook_report.unknown_pins[0].steps.is_empty());
        assert!(unknown_hook_report.unknown_pins[0].used_by_hooks);
        let unknown_hook_json = serde_json::to_value(&unknown_hook_report.unknown_pins[0]).unwrap();
        assert_eq!(unknown_hook_json["used_by_hooks"], true);

        let step_only_set = HashSet::from(["s".to_string()]);
        let unknown_step_report = unknown_hook_plan.preflight(&step_only_set).unwrap();
        assert_eq!(unknown_step_report.unknown_pins.len(), 1);
        assert_eq!(
            unknown_step_report.unknown_pins[0].steps,
            vec!["s".to_string()]
        );
        assert!(!unknown_step_report.unknown_pins[0].used_by_hooks);
        let unknown_step_json = serde_json::to_value(&unknown_step_report.unknown_pins[0]).unwrap();
        assert!(
            unknown_step_json.get("used_by_hooks").is_none(),
            "UnknownPin.used_by_hooks must be omitted when false: {unknown_step_json}"
        );
    }
}
