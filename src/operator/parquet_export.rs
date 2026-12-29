//! parquet_export (activate) — the terminal Parquet output as a first-class asset.
//!
//! Replaces the opaque `COPY … (COMPRESSION zstd)` step whose SQL the engine can't
//! introspect, so it becomes a graph island that can silently skip and ship a stale
//! artifact. By declaring `reads: [input]`, the export sits *in* the graph downstream
//! of the table it exports — no manual `depends_on`, no silent stale-ship.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_yaml::Value;

use crate::engine::StepOutput;
use crate::error::{Error, Result};

use super::{OpAssets, OpContext, Operator, sql_string_literal};

pub(super) struct ParquetExport;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct ParquetExportConfig {
    /// Source table or view in the pipeline DB to export.
    pub(super) input: String,
    /// Destination Parquet path, relative to the manifest directory.
    pub(super) dest: String,
    /// Parquet codec. Defaults to `zstd`.
    #[serde(default = "default_zstd")]
    pub(super) compression: String,
    /// Optional Parquet row-group size.
    #[serde(default)]
    pub(super) row_group_size: Option<u64>,
    /// Optional `ORDER BY` clause applied to the export.
    #[serde(default)]
    pub(super) order_by: Option<String>,
    /// Optional Parquet **key-value metadata**, written into the file's footer.
    ///
    /// Keys and values are both strings and are written as their **UTF-8 bytes**.
    /// Parquet's footer map is untyped bytes, so DuckDB reads them back as `BLOB`:
    /// `SELECT decode(key), decode(value) FROM parquet_kv_metadata('f.parquet')`
    /// recovers the strings. **`value::VARCHAR` does not** — casting a `BLOB` to
    /// `VARCHAR` yields DuckDB's escaped rendering (`"` becomes `\x22`), not the
    /// text that was written. `decode()` is the read-back.
    ///
    /// Deliberately untyped: this operator carries whatever a protocol wants
    /// stamped and takes no view on what the keys mean.
    ///
    /// A `BTreeMap`, so the entries are emitted in sorted key order however the
    /// `with:` block lists them. Parquet stores the map as an ordered list and
    /// DuckDB writes it in the order given, so an unordered map here would move
    /// the output bytes between runs. See [`parquet_export_sql`].
    #[serde(default)]
    pub(super) metadata: BTreeMap<String, String>,
    /// A Data Package descriptor to write into the footer under
    /// [`DESCRIPTOR_KEY`], in its [`embedded_descriptor`] form, so the file
    /// describes itself from its own address.
    #[serde(default)]
    pub(super) descriptor: Option<String>,
    /// Where the finished descriptor goes: `descriptor` with the chosen
    /// resource's `bytes` and `hash` measured off the written file, and `created`
    /// carried over when the file is the one published before.
    #[serde(default)]
    pub(super) descriptor_out: Option<String>,
    /// The resource `descriptor_out` measures, by name; needed only when the
    /// descriptor declares more than one.
    #[serde(default)]
    pub(super) resource: Option<String>,
    /// A descriptor of the copy published before, read for its `created`.
    /// Omitted: `descriptor_out` as the last run left it.
    #[serde(default)]
    pub(super) carry_created_from: Option<String>,
}

/// The footer key a self-describing Parquet carries its descriptor under: the
/// filename the Data Package standard gives it, so a reader looking for it
/// needs nothing else to know.
pub(crate) const DESCRIPTOR_KEY: &str = "datapackage.json";

fn default_zstd() -> String {
    "zstd".to_string()
}

/// The files the descriptor half of an export reads and writes, resolved against
/// the Protocol's directory: what `run` acts on for those keys.
pub(super) struct DescriptorFiles {
    /// The descriptor written into the footer.
    pub(super) descriptor: Option<PathBuf>,
    /// Where the finished descriptor goes.
    pub(super) out: Option<PathBuf>,
    /// The resource `out` measures, by name.
    pub(super) resource: Option<String>,
    /// The finished descriptor of the copy published before, read for its
    /// `created`, with the key that names it.
    pub(super) previous: Option<(&'static str, PathBuf)>,
}

impl ParquetExportConfig {
    /// The descriptor files this export reads and writes. With `descriptor_out`
    /// set and `carry_created_from` left out, the previous copy is `descriptor_out`
    /// as the last run left it, as the schema says.
    pub(super) fn descriptor_files(&self, dir: &Path) -> DescriptorFiles {
        DescriptorFiles {
            descriptor: self.descriptor.as_ref().map(|p| dir.join(p)),
            out: self.descriptor_out.as_ref().map(|p| dir.join(p)),
            resource: self.resource.clone(),
            previous: self
                .descriptor_out
                .as_ref()
                .map(|out| match &self.carry_created_from {
                    Some(from) => ("carry_created_from", dir.join(from)),
                    None => ("descriptor_out", dir.join(out)),
                }),
        }
    }

    pub(super) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("parquet_export: invalid `with:` config: {}", e))
        })?;
        cfg.check_descriptor_keys()?;
        Ok(cfg)
    }

    /// The descriptor keys hang together: each of the others needs the one it
    /// serves, no key names a file another key writes, and `metadata` leaves the
    /// descriptor's footer key to `descriptor`.
    fn check_descriptor_keys(&self) -> Result<()> {
        let invalid =
            |msg: String| Err(Error::ManifestValidation(format!("parquet_export: {msg}")));
        if self.descriptor.is_none() {
            for (key, set) in [
                ("descriptor_out", self.descriptor_out.is_some()),
                ("resource", self.resource.is_some()),
                ("carry_created_from", self.carry_created_from.is_some()),
            ] {
                if set {
                    return invalid(format!(
                        "`{key}` needs `descriptor`, the descriptor it finishes"
                    ));
                }
            }
        }
        if self.descriptor_out.is_none() {
            for (key, set) in [
                ("resource", self.resource.is_some()),
                ("carry_created_from", self.carry_created_from.is_some()),
            ] {
                if set {
                    return invalid(format!(
                        "`{key}` needs `descriptor_out`, the finished descriptor it goes into"
                    ));
                }
            }
        }
        if let Some(out) = &self.descriptor_out {
            if Some(out) == self.descriptor.as_ref() {
                return invalid(format!(
                    "`descriptor_out` names `descriptor`'s own file ({out}); a step that \
                     writes what it reads rewrites its own input, so name another file"
                ));
            }
            if out == &self.dest {
                return invalid(format!("`descriptor_out` and `dest` both name {out}"));
            }
        }
        if self.descriptor.is_some() && self.metadata.contains_key(DESCRIPTOR_KEY) {
            return invalid(format!(
                "`metadata` declares `{DESCRIPTOR_KEY}`, the key `descriptor` writes; \
                 drop one of them"
            ));
        }
        Ok(())
    }
}

/// A JSON value that keeps each object's keys in the order they were read.
///
/// arc's `serde_json` sorts object keys, so a descriptor round-tripped through
/// `serde_json::Value` would come back reordered: `name` and `title` after
/// `resources`, and the finished descriptor no longer diffing line by line against
/// the one describe wrote. This keeps the author's order, and so the footer's
/// bytes, without changing how the rest of arc writes JSON.
#[derive(Deserialize, serde::Serialize, Clone, Debug, PartialEq)]
#[serde(untagged)]
enum OrderedJson {
    Object(Descriptor),
    Array(Vec<OrderedJson>),
    Scalar(serde_json::Value),
}

/// A descriptor document: a JSON object, its keys in their written order.
type Descriptor = indexmap::IndexMap<String, OrderedJson>;

impl OrderedJson {
    fn as_str(&self) -> Option<&str> {
        match self {
            OrderedJson::Scalar(value) => value.as_str(),
            _ => None,
        }
    }
}

/// The objects of a descriptor's `resources` list; empty when it has none.
fn resources(descriptor: &Descriptor) -> Vec<&Descriptor> {
    match descriptor.get("resources") {
        Some(OrderedJson::Array(list)) => list
            .iter()
            .filter_map(|r| match r {
                OrderedJson::Object(o) => Some(o),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn resource_mut(descriptor: &mut Descriptor, index: usize) -> Option<&mut Descriptor> {
    match descriptor.get_mut("resources") {
        Some(OrderedJson::Array(list)) => match list.get_mut(index) {
            Some(OrderedJson::Object(o)) => Some(o),
            _ => None,
        },
        _ => None,
    }
}

fn resource_name(resource: &Descriptor) -> Option<&str> {
    resource.get("name").and_then(OrderedJson::as_str)
}

/// The descriptor as it travels inside the file it describes: the package less
/// its `created`, and each resource less its `bytes` and `hash`.
///
/// A file cannot state its own size or digest, because stating them changes
/// them, and `created` is the wall-clock time the descriptor was written, which
/// would make a rerun over unchanged data a different file. All three stay in the
/// finished descriptor beside the file. The lake's stored descriptor drops the
/// same three ([`crate::lake::meta`]).
fn embedded_descriptor(descriptor: &Descriptor) -> Descriptor {
    let mut copy = descriptor.clone();
    copy.shift_remove("created");
    if let Some(OrderedJson::Array(list)) = copy.get_mut("resources") {
        for resource in list.iter_mut() {
            if let OrderedJson::Object(o) = resource {
                o.shift_remove("bytes");
                o.shift_remove("hash");
            }
        }
    }
    copy
}

/// A descriptor as text: two-space indent, non-ASCII written as itself, and a
/// trailing newline, the layout `datapackage_describe` writes, so a copy read back
/// out of a footer diffs against the file beside it line by line.
fn descriptor_text(descriptor: &Descriptor) -> String {
    let mut text =
        serde_json::to_string_pretty(descriptor).expect("a JSON value always serialises");
    text.push('\n');
    text
}

/// A descriptor file: a JSON object declaring at least one resource, each an object.
fn read_descriptor(path: &Path, key: &str) -> Result<Descriptor> {
    let failed = |msg: String| Error::StepFailed {
        step: String::new(),
        code: 1,
        stderr: format!("parquet_export: `{key}` {}: {msg}", path.display()),
    };
    let text = std::fs::read_to_string(path).map_err(|e| failed(e.to_string()))?;
    let document: OrderedJson =
        serde_json::from_str(&text).map_err(|e| failed(format!("not JSON: {e}")))?;
    let OrderedJson::Object(document) = document else {
        return Err(failed("is not a JSON object".into()));
    };
    match document.get("resources") {
        Some(OrderedJson::Array(list))
            if !list.is_empty() && list.iter().all(|r| matches!(r, OrderedJson::Object(_))) =>
        {
            Ok(document)
        }
        _ => Err(failed(
            "must declare `resources`, a non-empty list of objects".into(),
        )),
    }
}

/// Which resource of `descriptor` is the written file: the one named `name`, or
/// the only one when no name is given.
fn chosen_resource(
    descriptor: &Descriptor,
    name: Option<&str>,
) -> std::result::Result<usize, String> {
    let resources = resources(descriptor);
    match name {
        Some(name) => resources
            .iter()
            .position(|r| resource_name(r) == Some(name))
            .ok_or_else(|| format!("declares no resource named `{name}`")),
        None if resources.len() == 1 => Ok(0),
        None => {
            let names: Vec<&str> = resources
                .iter()
                .map(|r| resource_name(r).unwrap_or("?"))
                .collect();
            Err(format!(
                "declares {} resources ({}); name the one `dest` is with `resource`",
                resources.len(),
                names.join(", ")
            ))
        }
    }
}

/// The `created` a descriptor of an earlier copy vouches for: its own, when its
/// resource (by `name`, or its only one) declares `hash`. `None` when it declares
/// neither, or when the hashes differ, in which case the fresh `created` is the
/// truthful one.
fn carried_created(previous: &Descriptor, name: Option<&str>, hash: &str) -> Option<String> {
    let resources = resources(previous);
    let resource = match name {
        Some(name) => *resources.iter().find(|r| resource_name(r) == Some(name))?,
        None if resources.len() == 1 => resources[0],
        None => return None,
    };
    if resource.get("hash").and_then(OrderedJson::as_str) != Some(hash) {
        return None;
    }
    previous
        .get("created")
        .and_then(OrderedJson::as_str)
        .filter(|created| !created.is_empty())
        .map(str::to_string)
}

/// `(size, "sha256:<hex>")` of a whole file, the form a Data Package resource
/// declares its `bytes` and `hash` in.
pub(super) fn measure_file(path: &Path) -> std::io::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, format!("sha256:{:x}", digest.finalize())))
}

/// Build the `COPY … TO … (…)` statement a `parquet_export` step executes, with
/// `metadata` as the footer's key-value map: the step's `metadata`, plus its
/// descriptor under [`DESCRIPTOR_KEY`] when it embeds one.
///
/// Split out of [`Operator::run`] so the statement — and above all its option list,
/// which is where the output bytes are decided — is testable without a DuckDB
/// connection or a written file.
///
/// **Byte-reproducibility.** An export declaring no `metadata` emits no
/// `KV_METADATA` option at all, so its statement is character-identical to the one
/// this operator built before key-value metadata existed and its output bytes do not
/// move. An export that does declare metadata necessarily changes the footer and so
/// the file's hash; the `order_by` clause that makes an export reproducible still
/// does, because the entries are emitted in sorted key order. An empty map takes the
/// no-metadata path for the same reason it must: DuckDB rejects `KV_METADATA {}` as a
/// syntax error.
pub(super) fn parquet_export_sql(
    cfg: &ParquetExportConfig,
    metadata: &BTreeMap<String, String>,
    dest: &Path,
) -> String {
    let order = cfg
        .order_by
        .as_deref()
        .map(|o| format!(" ORDER BY {}", o))
        .unwrap_or_default();
    let mut opts = format!("FORMAT parquet, COMPRESSION {}", cfg.compression);
    if let Some(rg) = cfg.row_group_size {
        opts.push_str(&format!(", ROW_GROUP_SIZE {}", rg));
    }
    if !metadata.is_empty() {
        let entries: Vec<String> = metadata
            .iter()
            .map(|(k, v)| format!("{}: {}", sql_string_literal(k), sql_string_literal(v)))
            .collect();
        opts.push_str(&format!(", KV_METADATA {{{}}}", entries.join(", ")));
    }
    format!(
        "COPY (SELECT * FROM {input}{order}) TO '{dest}' ({opts});",
        input = cfg.input,
        order = order,
        dest = dest.display(),
        opts = opts,
    )
}

impl Operator for ParquetExport {
    fn name(&self) -> &'static str {
        "parquet_export"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 1, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ParquetExportConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input.clone(), crate::asset_kind::AssetKind::Table);
        if let Some(descriptor) = &cfg.descriptor {
            assets.record_reads(descriptor.clone(), crate::asset_kind::AssetKind::File);
        }
        if let Some(previous) = &cfg.carry_created_from {
            assets.record_reads(previous.clone(), crate::asset_kind::AssetKind::File);
        }
        assets.record_produces(cfg.dest.clone(), crate::asset_kind::AssetKind::File);
        if let Some(out) = &cfg.descriptor_out {
            assets.record_produces(out.clone(), crate::asset_kind::AssetKind::File);
        }
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = ParquetExportConfig::parse(with)?;
        let mut writes = vec![("dest", cfg.dest.as_str())];
        if let Some(out) = &cfg.descriptor_out {
            writes.push(("descriptor_out", out.as_str()));
        }
        super::packaged_script::refuse_protected_writes("parquet_export", &writes, ctx.dir)?;
        let dest = ctx.dir.join(&cfg.dest);
        if let Some(parent) = dest.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let failed = |msg: String| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: {msg}"),
        };

        let files = cfg.descriptor_files(ctx.dir);
        let descriptor = match &files.descriptor {
            Some(path) => Some(read_descriptor(path, "descriptor")?),
            None => None,
        };
        let resource = match (&descriptor, &files.out) {
            (Some(descriptor), Some(_)) => Some(
                chosen_resource(descriptor, files.resource.as_deref())
                    .map_err(|e| failed(format!("`descriptor` {e}")))?,
            ),
            _ => None,
        };
        // Read before the export, since by default it is the finished descriptor
        // this step is about to replace.
        let previous = match &files.previous {
            Some((key, path)) if path.exists() => Some(read_descriptor(path, key)?),
            _ => None,
        };

        let mut metadata = cfg.metadata.clone();
        if let Some(descriptor) = &descriptor {
            metadata.insert(
                DESCRIPTOR_KEY.to_string(),
                descriptor_text(&embedded_descriptor(descriptor)),
            );
        }
        let sql = parquet_export_sql(&cfg, &metadata, &dest);

        let conn = crate::scratch_duckdb::open(ctx.db_path).map_err(|e| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: open db {}: {}", ctx.db_path.display(), e),
        })?;
        conn.execute_batch(&sql).map_err(|e| Error::StepFailed {
            step: String::new(),
            code: 1,
            stderr: format!("parquet_export: {}", e),
        })?;

        let mut said = String::new();
        if let (Some(mut finished), Some(out), Some(index)) =
            (descriptor, &cfg.descriptor_out, resource)
        {
            let (size, hash) = measure_file(&dest)
                .map_err(|e| failed(format!("measure {}: {e}", dest.display())))?;
            let name = resources(&finished)[index]
                .get("name")
                .and_then(OrderedJson::as_str)
                .map(str::to_string);
            if let Some(created) = previous
                .as_ref()
                .and_then(|previous| carried_created(previous, name.as_deref(), &hash))
            {
                said = format!("{} is unchanged; {out} keeps created {created}\n", cfg.dest);
                finished.insert("created".into(), OrderedJson::Scalar(created.into()));
            }
            let entry = resource_mut(&mut finished, index)
                .expect("read_descriptor admits only object resources");
            entry.insert("bytes".into(), OrderedJson::Scalar(size.into()));
            entry.insert("hash".into(), OrderedJson::Scalar(hash.into()));
            let out_path = files.out.as_ref().expect("`descriptor_out` is set");
            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            crate::edit::write_atomic(out_path, descriptor_text(&finished).as_bytes())
                .map_err(|e| failed(format!("write `descriptor_out` {out}: {e}")))?;
        }

        Ok(StepOutput {
            stderr: said,
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}
