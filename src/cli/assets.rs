//! `arc assets`: the local asset store's verbs.

use super::*;

/// Execute an `arc assets` verb.
pub(super) fn dispatch_assets(cmd: AssetsCmd, out: &mut impl Write) -> Result<()> {
    use crate::local_assets::{
        AssetStore, ClearCategory, DownloadEvent, InstalledVia, PackCatalogue, PackPolicy,
        clear_category, error_code, format_bytes, inspect_pack, inspect_storage,
        packs_with_updates, parse_pack_spec, pull_pack, remove_pack, verify_packs,
    };

    let emit_ndjson_event = |out: &mut dyn Write, event: &DownloadEvent| {
        if let Ok(line) = serde_json::to_string(event) {
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    };

    let style = terminal::Style::stdout();
    let mut pack_started: Option<std::time::Instant> = None;
    let mut emit_human_event = |out: &mut dyn Write, event: &DownloadEvent| match event {
        DownloadEvent::PackStart {
            pack_id,
            rev,
            download_bytes,
            ..
        } => {
            pack_started = Some(std::time::Instant::now());
            let detail = style.dimmed(format!("({rev}, {})", format_bytes(*download_bytes)));
            let _ = writeln!(
                out,
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Running,
                    "Downloading",
                    pack_id,
                    Some(&detail),
                    None,
                )
            );
            let _ = out.flush();
        }
        DownloadEvent::PackComplete {
            pack_id,
            rev,
            installed_bytes,
            path,
            ..
        } => {
            let elapsed = pack_started.take().map(|s| s.elapsed());
            let detail = format!(
                "{} {}",
                style.dimmed(format!("({rev}, {})", format_bytes(*installed_bytes))),
                style.dimmed(format!("at {}", path.display()))
            );
            let _ = writeln!(
                out,
                "{}",
                terminal::format_verb_line(
                    style,
                    VerbTone::Done,
                    "Installed",
                    pack_id,
                    Some(&detail),
                    elapsed,
                )
            );
            let _ = out.flush();
        }
        DownloadEvent::PackProgress { .. }
        | DownloadEvent::PackVerifying { .. }
        | DownloadEvent::PackExtracting { .. }
        | DownloadEvent::PackError { .. } => {}
    };

    let emit_lookup_error = |out: &mut dyn Write, pack_id: &str, err: &Error, json: bool| {
        if json {
            let ev = DownloadEvent::PackError {
                pack_id: pack_id.to_string(),
                code: error_code(err).to_string(),
                message: err.to_string(),
            };
            emit_ndjson_event(out, &ev);
        }
    };

    match cmd {
        AssetsCmd::List { protocol, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let summary = inspect_storage(&store, &catalogue, protocol.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&summary).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                writeln!(
                    out,
                    "Downloaded assets ({} on disk, {} free at {})",
                    format_bytes(summary.total_bytes),
                    format_bytes(summary.free_bytes),
                    summary.assets_root.display()
                )?;
                writeln!(out, "\nOperator packs:")?;
                if summary.operator_packs.is_empty() {
                    writeln!(out, "  (none)")?;
                } else {
                    for pack in &summary.operator_packs {
                        let size = if pack.total_installed_bytes > 0 {
                            format_bytes(pack.total_installed_bytes)
                        } else {
                            format!("{} download", format_bytes(pack.download_bytes))
                        };
                        let rev_part = match (&pack.active_rev, &pack.latest_rev) {
                            (Some(active), Some(latest)) if active != latest => {
                                format!("rev {active} -> {latest}")
                            }
                            (Some(active), _) => format!("rev {active}"),
                            (None, Some(latest)) => format!("latest {latest}"),
                            (None, None) => String::new(),
                        };
                        writeln!(
                            out,
                            "  {} ({})  {}  {}  {}",
                            pack.name,
                            pack.id,
                            pack.status.label(),
                            rev_part,
                            size
                        )?;
                    }
                }
                writeln!(
                    out,
                    "\nCached datasets: {} files ({})",
                    summary.cached_datasets.file_count,
                    format_bytes(summary.cached_datasets.bytes)
                )?;
                writeln!(
                    out,
                    "\nRuntime artefacts: {}",
                    format_bytes(summary.runtime_artefacts.bytes)
                )?;
                for item in &summary.runtime_artefacts.items {
                    let note = item
                        .note
                        .as_deref()
                        .map(|n| format!(" ({n})"))
                        .unwrap_or_default();
                    writeln!(
                        out,
                        "  {:<28} {}{}",
                        item.name,
                        format_bytes(item.bytes),
                        note
                    )?;
                }
            }
            Ok(())
        }

        AssetsCmd::Pull { pack, force, json } => {
            let store = AssetStore::from_env()?;
            let catalogue = PackCatalogue::from_env()?;
            let (pack_id, opt_rev) = match parse_pack_spec(&pack) {
                Ok(parsed) => parsed,
                Err(err) => {
                    emit_lookup_error(out, &pack, &err, json);
                    return Err(err);
                }
            };
            let Some(def) = catalogue.get(pack_id) else {
                let err = Error::LocalAssetUnknownPack {
                    pack_id: pack_id.to_string(),
                };
                emit_lookup_error(out, pack_id, &err, json);
                return Err(err);
            };
            let rev = match opt_rev {
                Some(r) => match def.find_revision(r) {
                    Some(found) => found,
                    None => {
                        let err = Error::LocalAssetUnknownRevision {
                            pack_id: pack_id.to_string(),
                            rev: r.to_string(),
                        };
                        emit_lookup_error(out, pack_id, &err, json);
                        return Err(err);
                    }
                },
                None => match def.latest_revision() {
                    Some(latest) => latest,
                    None => {
                        let err = Error::LocalAssetUnknownRevision {
                            pack_id: pack_id.to_string(),
                            rev: "latest".to_string(),
                        };
                        emit_lookup_error(out, pack_id, &err, json);
                        return Err(err);
                    }
                },
            };
            let via = if opt_rev.is_some() || def.policy == PackPolicy::Pinned {
                InstalledVia::Pinned
            } else {
                InstalledVia::Rolling
            };

            let mut on_event = |ev: DownloadEvent| {
                if json {
                    emit_ndjson_event(out, &ev);
                } else {
                    emit_human_event(out, &ev);
                }
            };
            pull_pack(&store, def, rev, via, force, &mut on_event)?;
            Ok(())
        }

        AssetsCmd::Update { pack_id, all, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let index = store.load_index()?;

            let targets: Vec<(
                &crate::local_assets::PackDef,
                &crate::local_assets::PackRevision,
            )> = if all {
                packs_with_updates(&store, &catalogue, &index)
            } else {
                let id = pack_id.as_deref().unwrap_or("");
                let Some(def) = catalogue.get(id) else {
                    let err = Error::LocalAssetUnknownPack {
                        pack_id: id.to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                };
                let Some(latest) = def.latest_revision() else {
                    let err = Error::LocalAssetUnknownRevision {
                        pack_id: id.to_string(),
                        rev: "latest".to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                };
                if index.packs.get(id).is_none_or(|e| e.revisions.is_empty()) {
                    let err = Error::LocalAssetNotInstalled {
                        pack_id: id.to_string(),
                    };
                    emit_lookup_error(out, id, &err, json);
                    return Err(err);
                }
                vec![(def, latest)]
            };

            if targets.is_empty() && !json {
                writeln!(out, "All installed packs are up to date.")?;
                return Ok(());
            }

            let mut on_event = |ev: DownloadEvent| {
                if json {
                    emit_ndjson_event(out, &ev);
                } else {
                    emit_human_event(out, &ev);
                }
            };
            let mut first_err: Option<Error> = None;
            for (def, latest) in targets {
                let via = match def.policy {
                    PackPolicy::Rolling => InstalledVia::Rolling,
                    PackPolicy::Pinned => InstalledVia::Pinned,
                };
                if let Err(err) = pull_pack(&store, def, latest, via, false, &mut on_event)
                    && first_err.is_none()
                {
                    first_err = Some(err);
                }
            }
            if let Some(err) = first_err {
                return Err(err);
            }
            Ok(())
        }

        AssetsCmd::Remove { pack, json } => {
            let start = std::time::Instant::now();
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let (pack_id, rev) = parse_pack_spec(&pack)?;
            let report = remove_pack(&store, pack_id, rev)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else if report.removed_revisions.is_empty() {
                writeln!(
                    out,
                    "{}",
                    style.dimmed(format!("Nothing installed to remove for {pack}."))
                )?;
            } else {
                let detail = style.dimmed(format!(
                    "({}, reclaimed {})",
                    report.removed_revisions.join(", "),
                    format_bytes(report.reclaimed_bytes)
                ));
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Removed",
                        &report.pack_id,
                        Some(&detail),
                        Some(start.elapsed()),
                    )
                )?;
            }
            Ok(())
        }

        AssetsCmd::Inspect { pack_id, json } => {
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let catalogue = PackCatalogue::from_env()?;
            let report = inspect_pack(&store, &catalogue, &pack_id)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                writeln!(out, "{} ({})", report.name, report.id)?;
                if !report.description.is_empty() {
                    writeln!(out, "  {}", report.description)?;
                }
                writeln!(
                    out,
                    "  Status: {}  Policy: {}",
                    report.status.label(),
                    report.policy.as_str()
                )?;
                if !report.operators.is_empty() {
                    writeln!(out, "  Operators: {}", report.operators.join(", "))?;
                }
                if !report.connections.is_empty() {
                    writeln!(out, "  Connections: {}", report.connections.join(", "))?;
                }
                if !report.licence.is_empty() {
                    writeln!(out, "  Licence: {}", report.licence)?;
                }
                writeln!(
                    out,
                    "  Installed revisions ({}, {}):",
                    report.installed_revisions.len(),
                    format_bytes(report.total_installed_bytes)
                )?;
                for inst in &report.installed_revisions {
                    let health = if inst.healthy { "ok" } else { "corrupt" };
                    writeln!(
                        out,
                        "    {}  {}  {} files  {}  {}",
                        inst.rev,
                        format_bytes(inst.installed_bytes),
                        inst.file_count,
                        health,
                        inst.path.display()
                    )?;
                }
            }
            Ok(())
        }

        AssetsCmd::Clear { category, json } => {
            let start = std::time::Instant::now();
            let cat = match category {
                ClearCategoryArg::CachedDatasets => ClearCategory::CachedDatasets,
                ClearCategoryArg::WorkingDbs => ClearCategory::WorkingDbs,
            };
            let report = clear_category(cat)?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else {
                let detail = style.dimmed(format!(
                    "({} reclaimed)",
                    format_bytes(report.reclaimed_bytes)
                ));
                writeln!(
                    out,
                    "{}",
                    terminal::format_verb_line(
                        style,
                        VerbTone::Done,
                        "Cleared",
                        &report.category,
                        Some(&detail),
                        Some(start.elapsed()),
                    )
                )?;
            }
            Ok(())
        }

        AssetsCmd::Verify { pack_id, json } => {
            let start = std::time::Instant::now();
            let store = AssetStore::from_env()?;
            let _ = store.cleanup_stale_staging();
            let report = verify_packs(&store, pack_id.as_deref())?;
            if json {
                let text = serde_json::to_string_pretty(&report).map_err(std::io::Error::other)?;
                writeln!(out, "{text}")?;
            } else if report.results.is_empty() {
                writeln!(out, "{}", style.dimmed("No installed packs to verify."))?;
            } else {
                for r in &report.results {
                    if r.ok {
                        let detail = style.dimmed(format!("({})", r.rev));
                        writeln!(
                            out,
                            "{}",
                            terminal::format_verb_line(
                                style,
                                VerbTone::Done,
                                "Verified",
                                &r.pack_id,
                                Some(&detail),
                                None,
                            )
                        )?;
                    } else {
                        let detail = format!(
                            "{}: {}",
                            style.dimmed(format!("({})", r.rev)),
                            r.error.as_deref().unwrap_or("verification failed")
                        );
                        writeln!(
                            out,
                            "{}",
                            terminal::format_verb_line(
                                style,
                                VerbTone::Fail,
                                "Failed",
                                &r.pack_id,
                                Some(&detail),
                                None,
                            )
                        )?;
                    }
                }
                let n = report.results.len();
                let count_text = format!("{n} {}", if n == 1 { "pack" } else { "packs" });
                let extra = (report.failed > 0).then(|| format!("{} failed", report.failed));
                writeln!(
                    out,
                    "{}",
                    terminal::format_summary_line(
                        style,
                        "Verified",
                        &count_text,
                        extra.as_deref(),
                        start.elapsed(),
                    )
                )?;
            }
            if !report.ok {
                let first = report.results.iter().find(|r| !r.ok);
                return Err(Error::LocalAssetCorrupt {
                    pack_id: first
                        .map(|r| r.pack_id.clone())
                        .unwrap_or_else(|| "unknown".to_string()),
                    detail: first.and_then(|r| r.error.clone()).unwrap_or_else(|| {
                        format!("{} pack(s) failed verification", report.failed)
                    }),
                });
            }
            Ok(())
        }
    }
}
