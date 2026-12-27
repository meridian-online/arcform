//! The pins a manifest's `extensions:` holds, and the extensions a Protocol declares:
//! each installed, checked against its SHA-256, and hashed again when the run ends.

use super::extension_scan::{pinned_repository, repository_label};
use super::*;

/// The warning for a vetted extension whose entry does not name `engine_version`, or `None`
/// when it names it. `arc run` and `arc upgrade` print it and go ahead.
pub(crate) fn unvetted_version_warning(
    entry: &VettedExtensionInfo,
    engine_version: Option<&semver::Version>,
) -> Option<String> {
    let engine = engine_version.map(|v| format!("v{v}"));
    if engine
        .as_deref()
        .is_some_and(|v| entry.duckdb_versions.contains(&v))
    {
        return None;
    }
    let vetted_on = entry.duckdb_versions.join(", ");
    let engine = engine.as_deref().map_or_else(
        || "arc could not read this engine's version".to_string(),
        |v| format!("this engine is DuckDB {v}"),
    );
    Some(format!(
        "{} is vetted on DuckDB {vetted_on}, and {engine}; running it anyway ({VETTED_EXTENSIONS_DOC})",
        entry.name
    ))
}

/// A community extension the check before the run installed and found equal to its pin,
/// which [`recheck_extension_pins`] hashes again when the run ends.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PinnedExtension {
    pub(crate) name: String,
    /// The DuckDB version the pin is for, as DuckDB prints it: `v1.5.5`.
    pub(crate) version: String,
    pub(crate) platform: String,
    pub(crate) pin: String,
    /// The file DuckDB named as the extension's `install_path`.
    pub(crate) path: PathBuf,
}

/// The pins under a manifest's `extensions:` key: name, DuckDB version, platform, SHA-256.
pub(crate) type ExtensionPins = BTreeMap<String, BTreeMap<String, BTreeMap<String, String>>>;

/// Before any step or hook runs: install each community extension in `installed` that
/// `pins` pins for the engine's DuckDB version and platform, on the DuckDB the steps run on,
/// and refuse the run when the installed file's SHA-256 differs from its pin, when the
/// install fails, or when DuckDB names no installed file. Return the extensions it found
/// equal to their pins, and one warning for each extension in `installed` with no pin for
/// this version and platform.
///
/// DuckDB is asked its platform only when an extension in `installed` has a pin for the
/// engine's version, so a Protocol with no pin makes the engine calls it made before pins.
/// With no engine version, no pin can be chosen, and each extension is unpinned.
pub(crate) fn check_extension_pins(
    engine: &dyn Engine,
    installed: &[String],
    pins: &ExtensionPins,
    engine_version: Option<&semver::Version>,
) -> Result<(Vec<PinnedExtension>, Vec<String>)> {
    let version = engine_version.map(|v| format!("v{v}"));
    let for_version = |name: &String| {
        version
            .as_ref()
            .and_then(|v| pins.get(name)?.get(v))
            .filter(|platforms| !platforms.is_empty())
    };
    let mut refusals = Vec::new();
    let platform = if installed.iter().any(|name| for_version(name).is_some()) {
        match engine.extension_platform() {
            Ok(platform) => Some(platform),
            Err(e) => {
                for name in installed.iter().filter(|name| for_version(name).is_some()) {
                    refusals.push(format!(
                        "{name} has a pin for DuckDB {}, and arc could not choose it: {e}",
                        version.as_deref().unwrap_or_default()
                    ));
                }
                return Err(Error::ExtensionPinRefused { refusals });
            }
        }
    } else {
        None
    };
    let mut pinned = Vec::new();
    let mut warnings = Vec::new();
    for name in installed {
        let source = vetted_entry(name)
            .map(|entry| entry.source)
            .unwrap_or(ExtensionSource::Community);
        let served_by = source.description();
        let pin = for_version(name)
            .zip(platform.as_ref())
            .and_then(|(platforms, platform)| platforms.get(platform));
        let (Some(version), Some(platform), Some(pin)) = (&version, &platform, pin) else {
            let place = match (&version, &platform) {
                (None, _) => {
                    "arc could not read this engine's DuckDB version to choose one".to_string()
                }
                (Some(v), None) => format!("for DuckDB {v}"),
                (Some(v), Some(p)) => format!("for DuckDB {v} on {p}"),
            };
            warnings.push(format!(
                "{name} has no pin under the extensions: key of arcform.yaml ({place}), so arc runs whichever build DuckDB installs; `arc upgrade {name}` pins the build {served_by} serves ({VETTED_EXTENSIONS_DOC})"
            ));
            continue;
        };
        let at = format!("{name} on DuckDB {version}, {platform}");
        let path = match engine.install_vetted_extension(name, source) {
            Ok(Some(path)) => path,
            Ok(None) => {
                refusals.push(format!(
                    "{at}: DuckDB named no installed file for {name} after installing it"
                ));
                continue;
            }
            Err(e) => {
                refusals.push(format!(
                    "{at}: arc could not install {name} to compare it with its pin: {e}"
                ));
                continue;
            }
        };
        match crate::fetch_cache::hash_file(&path) {
            Ok(found) if found == *pin => pinned.push(PinnedExtension {
                name: name.clone(),
                version: version.clone(),
                platform: platform.clone(),
                pin: pin.clone(),
                path,
            }),
            Ok(found) => refusals.push(format!(
                "{at}: pinned {pin}, and the installed file {} hashes to {found}; `arc upgrade {name}` installs the build {served_by} serves and pins it",
                path.display()
            )),
            Err(e) => refusals.push(format!(
                "{at}: arc could not read the installed file {}: {e}",
                path.display()
            )),
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionPinRefused { refusals });
    }
    Ok((pinned, warnings))
}

/// Before any step runs: refuse a run whose connections need an extension arc does not
/// admit, and pin-check the vetted ones, as [`check_extension_installs`] and
/// [`check_extension_pins`] do for the extensions a Protocol's SQL installs.
///
/// `required` is a session prelude's `required_extensions`. A `core` extension passes. A
/// `community` one must be on the vetted list as a community extension, and then goes
/// through [`check_extension_pins`] against `manifest_extensions`. Any other repository
/// must be in [`PINNED_REPOSITORIES`](super::extension_scan::PINNED_REPOSITORIES), with the extension vetted from it, on a DuckDB at
/// least as new as both the extension and the repository need. Every refusal is returned at
/// once, one line each, naming the connection. Returns the extensions found equal to their
/// pins, and the warnings for vetted extensions with no pin or not vetted on this version.
pub(crate) fn check_connection_extensions(
    required: &[RequiredExtension],
    engine_version: Option<&semver::Version>,
    manifest_extensions: &ExtensionPins,
    engine: &dyn Engine,
) -> Result<(Vec<PinnedExtension>, Vec<String>)> {
    let vetted = admit_connection_extensions(required, engine_version)?;
    let names: Vec<String> = vetted.iter().map(|entry| entry.name.to_string()).collect();
    let (pinned, pin_warnings) =
        check_extension_pins(engine, &names, manifest_extensions, engine_version)?;
    let warnings = vetted
        .into_iter()
        .filter_map(|entry| unvetted_version_warning(entry, engine_version))
        .chain(pin_warnings)
        .collect();
    Ok((pinned, warnings))
}

/// The repository and vetting half of [`check_connection_extensions`], with no engine
/// asked: refuse a connection's extension arc does not admit, every refusal at once, one
/// line each, naming the connection. Returns the vetted entries of the community and
/// pinned-repository extensions, which still have their pins to be checked; a `core`
/// extension passes and is not returned. Read-only inspection uses it on its own.
pub(crate) fn admit_connection_extensions(
    required: &[RequiredExtension],
    engine_version: Option<&semver::Version>,
) -> Result<Vec<&'static VettedExtensionInfo>> {
    let mut refusals = Vec::new();
    let mut vetted: Vec<&'static VettedExtensionInfo> = Vec::new();
    for ext in required {
        let at = format!(
            "connection '{}' needs the {} extension",
            ext.connection, ext.name
        );
        let source = match ext.repository.as_str() {
            "core" => continue,
            "community" => ExtensionSource::Community.alias(),
            alias => {
                let floors: Vec<&str> = ext
                    .min_duckdb
                    .iter()
                    .map(String::as_str)
                    .chain(pinned_repository(alias).map(|repo| repo.min_duckdb))
                    .collect();
                // A floor arc cannot read is not dropped: it refuses.
                if let Some(bad) = floors
                    .iter()
                    .find(|min| semver::Version::parse(min).is_err())
                {
                    refusals.push(format!(
                        "{at} from the {} extension repository, which needs DuckDB >={bad}, \
                         and arc cannot read that version",
                        repository_label(alias)
                    ));
                    continue;
                }
                let too_old = floors
                    .iter()
                    .filter_map(|min| semver::Version::parse(min).ok())
                    .filter(|min| engine_version.is_none_or(|found| found < min))
                    .max();
                if let Some(min) = too_old {
                    let found = engine_version.map_or_else(
                        || "arc could not read this engine's version".to_string(),
                        |v| format!("this engine is DuckDB {v}"),
                    );
                    refusals.push(format!(
                        "{at} from the {} extension repository, which needs DuckDB >={min}, and {found}",
                        repository_label(alias)
                    ));
                    continue;
                }
                match pinned_repository(alias) {
                    Some(repo) => repo.alias,
                    None => {
                        refusals.push(format!(
                            "{at}, and arc has pinned no public key for the {} extension repository yet, so it cannot install from it",
                            repository_label(alias)
                        ));
                        continue;
                    }
                }
            }
        };
        match vetted_entry(&ext.name) {
            Some(entry) if entry.source.alias() == source => {
                if !vetted.iter().any(|seen| seen.name == entry.name) {
                    vetted.push(entry);
                }
            }
            _ => refusals.push(format!(
                "{at} from {source}, and {} is not on the vetted list as a {source} extension",
                ext.name
            )),
        }
    }
    if !refusals.is_empty() {
        return Err(Error::ExtensionRefused { refusals });
    }
    Ok(vetted)
}

/// Compile-time static core extensions built into every standard DuckDB release.
const STATIC_CORE_EXTENSIONS: &[&str] = &[
    "core_functions",
    "icu",
    "json",
    "parquet",
    "autocomplete",
    "shell",
];

/// Unified classifier for a declared DuckDB extension name:
///
/// 1. If `name` is in `vetted_extensions.json`, returns its vetted source (`Community` or `QueryFarm`).
/// 2. Otherwise, if `name` is in [`STATIC_CORE_EXTENSIONS`] or reported by `catalog`
///    (`duckdb_extensions()`, matching `extension_name` or `aliases`, case-insensitively) with
///    `install_mode = 'STATICALLY_LINKED'`, `installed = false`, or `installed_from = 'core'`,
///    returns [`ExtensionSource::Core`].
/// 3. Otherwise (including an unvetted third-party extension manually installed on disk with
///    `installed_from = 'community'` or `install_mode = 'UNKNOWN'`), returns an error naming the
///    extension.
pub(crate) fn classify_extension(
    name: &str,
    catalog: &ExtensionCatalog,
) -> std::result::Result<ExtensionSource, String> {
    let lower = name.to_ascii_lowercase();
    if !is_plain_extension_name(&lower) {
        return Err(format!(
            "extension '{name}' is not a plain extension name and is not on the vetted list"
        ));
    }
    if let Some(entry) = vetted_entry(&lower) {
        return Ok(entry.source);
    }
    if STATIC_CORE_EXTENSIONS.contains(&lower.as_str()) {
        return Ok(ExtensionSource::Core);
    }
    if let Some(ext) = catalog.find_extension(&lower)
        && (ext.install_mode.eq_ignore_ascii_case("STATICALLY_LINKED")
            || !ext.installed
            || ext.installed_from.eq_ignore_ascii_case("core"))
    {
        return Ok(ExtensionSource::Core);
    }
    Err(format!(
        "extension '{name}' is not a DuckDB core extension and is not on the vetted list"
    ))
}

/// Validate, install, pin-check, and report readiness for every declared DuckDB extension
/// outside step SQL.
///
/// Used by `arc run` preflight:
/// - Classifies every declared extension before running any `INSTALL`, refusing unvetted
///   extensions (including locally installed unvetted community extensions) with
///   [`Error::ExtensionRefused`].
/// - Checks `engine.statically_linked_extensions()` first so statically linked extensions
///   (including a compiled-in vetted extension such as `finetype` carrying a top-level pin)
///   skip `INSTALL`, emit one warning when pinned, and succeed without touching disk or network.
/// - Respects `offline`: refuses missing local extensions (or a missing/unpinned `query_farm`
///   repository definition) with [`Error::ExtensionEnsureFailed`] without calling `INSTALL`.
/// - Verifies SHA-256 pins for pinned third-party extensions, returning [`PinnedExtension`]s
///   for end-of-run tamper rechecks and refusing mismatches with [`Error::ExtensionPinRefused`].
pub(crate) fn ensure_declared_extensions(
    engine: &dyn Engine,
    declared: &[String],
    pins: &ExtensionPins,
    engine_version: Option<&semver::Version>,
    offline: bool,
    mut on_event: impl FnMut(EnsureEvent),
) -> Result<(
    Vec<ExtensionEnsureOutcome>,
    Vec<PinnedExtension>,
    Vec<String>,
)> {
    if declared.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }

    let mut unique: Vec<String> = Vec::with_capacity(declared.len());
    for raw in declared {
        let lower = raw.to_ascii_lowercase();
        if !unique.iter().any(|seen| seen == &lower) {
            unique.push(lower);
        }
    }

    let catalog = engine.extension_catalog()?;

    // Phase 1: Classify every declared extension before installing anything.
    let mut classified: Vec<(String, ExtensionSource)> = Vec::with_capacity(unique.len());
    let mut unvetted_refusals: Vec<String> = Vec::new();
    for name in &unique {
        match classify_extension(name, &catalog) {
            Ok(source) => classified.push((name.clone(), source)),
            Err(message) => {
                on_event(EnsureEvent::Refused {
                    extension: name.clone(),
                    code: EnsureRefusalCode::Unvetted,
                    message: message.clone(),
                });
                unvetted_refusals.push(message);
            }
        }
    }
    if !unvetted_refusals.is_empty() {
        return Err(Error::ExtensionRefused {
            refusals: unvetted_refusals,
        });
    }

    let version = engine_version.map(|v| format!("v{v}"));
    let for_version = |name: &str| {
        version
            .as_ref()
            .and_then(|v| pins.get(name)?.get(v))
            .filter(|platforms| !platforms.is_empty())
    };

    // Resolve platform lazily only when at least one declared third-party extension carries a
    // pin for the active DuckDB version.
    let needs_platform = classified
        .iter()
        .any(|(name, source)| *source != ExtensionSource::Core && for_version(name).is_some());
    let platform_result: Option<Result<String>> =
        needs_platform.then(|| engine.extension_platform());
    if let Some(Err(ref e)) = platform_result {
        let mut refusals = Vec::new();
        for (name, source) in &classified {
            let is_static = catalog.is_statically_linked(name);
            if *source != ExtensionSource::Core && !is_static && for_version(name).is_some() {
                let msg = format!(
                    "{name} has a pin for DuckDB {}, and arc could not choose it: {e}",
                    version.as_deref().unwrap_or_default()
                );
                on_event(EnsureEvent::Refused {
                    extension: name.clone(),
                    code: EnsureRefusalCode::PinMismatch,
                    message: msg.clone(),
                });
                refusals.push(msg);
            }
        }
        if !refusals.is_empty() {
            return Err(Error::ExtensionPinRefused { refusals });
        }
    }
    let platform = platform_result.and_then(Result::ok);

    // Phase 2: Check static-link skip, local readiness, install if online, and verify pins.
    let mut outcomes = Vec::with_capacity(classified.len());
    let mut pinned_list = Vec::new();
    let mut all_warnings = Vec::new();
    let mut pin_refusals = Vec::new();
    let mut ensure_refusals = Vec::new();

    for (name, source) in classified {
        on_event(EnsureEvent::Checking {
            extension: name.clone(),
            source,
        });
        let canonical_name = if source == ExtensionSource::Core {
            catalog
                .find_extension(&name)
                .map(|ext| ext.name.to_ascii_lowercase())
                .unwrap_or_else(|| name.clone())
        } else {
            name.clone()
        };
        let mut ext_warnings = Vec::new();
        if source != ExtensionSource::Core
            && let Some(entry) = vetted_entry(&name)
            && let Some(w) = unvetted_version_warning(entry, engine_version)
        {
            ext_warnings.push(w);
        }

        // Statically linked fast path (checked before source-specific install/pin branches so
        // compiled-in vetted third-party extensions such as `finetype` on Store succeed cleanly).
        if catalog.is_statically_linked(&name) {
            if source != ExtensionSource::Core {
                let has_pin = match (&version, &platform) {
                    (Some(_), Some(plat)) => {
                        for_version(&name).is_some_and(|plats| plats.contains_key(plat))
                    }
                    (Some(_), None) => for_version(&name).is_some(),
                    _ => false,
                };
                if has_pin {
                    ext_warnings.push(format!(
                        "{name} is statically linked into this DuckDB build, so its manifest file pin cannot be checked; running the built-in build"
                    ));
                }
            }
            all_warnings.extend(ext_warnings.iter().cloned());
            let outcome = ExtensionEnsureOutcome {
                name,
                canonical_name,
                source,
                status: ExtensionEnsureStatus::StaticallyLinked,
                install_path: Some(PathBuf::from(BUILT_IN)),
                pinned: false,
                sha256: None,
                warnings: ext_warnings,
            };
            on_event(EnsureEvent::Ready(outcome.clone()));
            outcomes.push(outcome);
            continue;
        }

        match source {
            ExtensionSource::Core => {
                let local_core = catalog
                    .find_extension(&name)
                    .filter(|ext| ext.installed && ext.installed_from.eq_ignore_ascii_case("core"));
                let (status, install_path) = if let Some(ext) = local_core {
                    (
                        ExtensionEnsureStatus::AlreadyInstalled,
                        ext.install_path.clone(),
                    )
                } else if offline {
                    let message = format!(
                        "{name} is not installed locally and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can install it",
                        crate::local_assets::run_plan::OFFLINE_ENV,
                        crate::local_assets::run_plan::OFFLINE_ENV
                    );
                    on_event(EnsureEvent::Refused {
                        extension: name.clone(),
                        code: EnsureRefusalCode::OfflineMissing,
                        message: message.clone(),
                    });
                    ensure_refusals.push(message);
                    continue;
                } else {
                    on_event(EnsureEvent::Installing {
                        extension: name.clone(),
                        source,
                    });
                    match engine.install_vetted_extension(&name, ExtensionSource::Core) {
                        Ok(path) => (ExtensionEnsureStatus::Installed, path),
                        Err(e) => {
                            let message =
                                format!("arc could not install core extension {name}: {e}");
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                    }
                };
                let sha256 = install_path
                    .as_deref()
                    .and_then(|p| crate::fetch_cache::hash_file(p).ok());
                all_warnings.extend(ext_warnings.iter().cloned());
                let outcome = ExtensionEnsureOutcome {
                    name,
                    canonical_name,
                    source,
                    status,
                    install_path,
                    pinned: false,
                    sha256,
                    warnings: ext_warnings,
                };
                on_event(EnsureEvent::Ready(outcome.clone()));
                outcomes.push(outcome);
            }
            ExtensionSource::Community | ExtensionSource::QueryFarm => {
                let served_by = source.description();
                let pin = for_version(&name)
                    .zip(platform.as_ref())
                    .and_then(|(platforms, plat)| platforms.get(plat));
                if pin.is_none() {
                    let place = match (&version, &platform) {
                        (None, _) => {
                            "arc could not read this engine's DuckDB version to choose one"
                                .to_string()
                        }
                        (Some(v), None) => format!("for DuckDB {v}"),
                        (Some(v), Some(p)) => format!("for DuckDB {v} on {p}"),
                    };
                    ext_warnings.push(format!(
                        "{name} has no pin under the extensions: key of arcform.yaml ({place}), so arc runs whichever build DuckDB installs; `arc upgrade {name}` pins the build {served_by} serves ({VETTED_EXTENSIONS_DOC})"
                    ));
                }

                let local_ready = match source {
                    ExtensionSource::Community => catalog
                        .find_extension(&name)
                        .filter(|ext| {
                            ext.installed && ext.installed_from.eq_ignore_ascii_case("community")
                        })
                        .and_then(|ext| ext.install_path.clone()),
                    ExtensionSource::QueryFarm => {
                        if catalog.query_farm_repo_valid() {
                            catalog.repo_extension_path(QUERY_FARM_ALIAS, &name)
                        } else {
                            None
                        }
                    }
                    ExtensionSource::Core => unreachable!(),
                };

                let (status, path) = if let Some(path) = local_ready {
                    (ExtensionEnsureStatus::AlreadyInstalled, path)
                } else if offline {
                    let message = if source == ExtensionSource::QueryFarm
                        && !catalog.query_farm_repo_valid()
                        && catalog
                            .repo_extension_path(QUERY_FARM_ALIAS, &name)
                            .is_some()
                    {
                        format!(
                            "{name} needs the pinned query_farm repository definition to be registered, and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can register it",
                            crate::local_assets::run_plan::OFFLINE_ENV,
                            crate::local_assets::run_plan::OFFLINE_ENV
                        )
                    } else {
                        format!(
                            "{name} is not installed locally and this run is offline (--offline or {}); run without --offline (and unset {}) so arc can install it",
                            crate::local_assets::run_plan::OFFLINE_ENV,
                            crate::local_assets::run_plan::OFFLINE_ENV
                        )
                    };
                    on_event(EnsureEvent::Refused {
                        extension: name.clone(),
                        code: EnsureRefusalCode::OfflineMissing,
                        message: message.clone(),
                    });
                    ensure_refusals.push(message);
                    continue;
                } else {
                    on_event(EnsureEvent::Installing {
                        extension: name.clone(),
                        source,
                    });
                    match engine.install_vetted_extension(&name, source) {
                        Ok(Some(path)) => (ExtensionEnsureStatus::Installed, path),
                        Ok(None) => {
                            let message = format!(
                                "DuckDB named no installed file for {name} after installing it"
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                        Err(e) => {
                            let message =
                                format!("arc could not install {name} from {served_by}: {e}");
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::InstallFailed,
                                message: message.clone(),
                            });
                            ensure_refusals.push(message);
                            continue;
                        }
                    }
                };

                let (is_pinned, sha256) = if let (Some(ver), Some(plat), Some(expected_pin)) =
                    (&version, &platform, pin)
                {
                    let at = format!("{name} on DuckDB {ver}, {plat}");
                    match crate::fetch_cache::hash_file(&path) {
                        Ok(found) if found == *expected_pin => {
                            pinned_list.push(PinnedExtension {
                                name: name.clone(),
                                version: ver.clone(),
                                platform: plat.clone(),
                                pin: expected_pin.clone(),
                                path: path.clone(),
                            });
                            (true, Some(found))
                        }
                        Ok(found) => {
                            let message = format!(
                                "{at}: pinned {expected_pin}, and the installed file {} hashes to {found}; `arc upgrade {name}` installs the build {served_by} serves and pins it",
                                path.display()
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::PinMismatch,
                                message: message.clone(),
                            });
                            pin_refusals.push(message);
                            continue;
                        }
                        Err(e) => {
                            let message = format!(
                                "{at}: arc could not read the installed file {}: {e}",
                                path.display()
                            );
                            on_event(EnsureEvent::Refused {
                                extension: name.clone(),
                                code: EnsureRefusalCode::PinMismatch,
                                message: message.clone(),
                            });
                            pin_refusals.push(message);
                            continue;
                        }
                    }
                } else {
                    (false, crate::fetch_cache::hash_file(&path).ok())
                };

                all_warnings.extend(ext_warnings.iter().cloned());
                let outcome = ExtensionEnsureOutcome {
                    name,
                    canonical_name,
                    source,
                    status,
                    install_path: Some(path),
                    pinned: is_pinned,
                    sha256,
                    warnings: ext_warnings,
                };
                on_event(EnsureEvent::Ready(outcome.clone()));
                outcomes.push(outcome);
            }
        }
    }

    if !pin_refusals.is_empty() {
        pin_refusals.extend(ensure_refusals);
        return Err(Error::ExtensionPinRefused {
            refusals: pin_refusals,
        });
    }
    if !ensure_refusals.is_empty() {
        return Err(Error::ExtensionEnsureFailed {
            refusals: ensure_refusals,
        });
    }

    Ok((outcomes, pinned_list, all_warnings))
}

/// When the run ends: hash each file [`check_extension_pins`] found equal to its pin
/// again, and fail the run when one differs, because a step replaced it.
pub(crate) fn recheck_extension_pins(pinned: &[PinnedExtension]) -> Result<()> {
    let changes: Vec<String> = pinned
        .iter()
        .filter_map(|ext| {
            let at = format!("{} on DuckDB {}, {}", ext.name, ext.version, ext.platform);
            match crate::fetch_cache::hash_file(&ext.path) {
                Ok(found) if found == ext.pin => None,
                Ok(found) => Some(format!(
                    "{at}: pinned {}, and when the run ended {} hashed to {found}",
                    ext.pin,
                    ext.path.display()
                )),
                Err(e) => Some(format!(
                    "{at}: pinned {}, and when the run ended {} could not be read: {e}",
                    ext.pin,
                    ext.path.display()
                )),
            }
        })
        .collect();
    if changes.is_empty() {
        Ok(())
    } else {
        Err(Error::ExtensionChanged { changes })
    }
}
