//! Unit tests of the operators' `with:` schemas, their checks and their descriptions.

use super::archive_extract::ArchiveExtractConfig;
use super::datapackage_describe::DatapackageDescribeConfig;
use super::dlt::{DltConfig, dlt_invocation};
use super::find_topics::{FindTopicsConfig, find_topics_invocation};
use super::finetype_validate::{
    FinetypeExtension, FinetypeValidateConfig, resolve_finetype_ext_from,
};
use super::frictionless_validate::{FrictionlessValidateConfig, frictionless_validate_invocation};
use super::html_link_discover::HtmlLinkDiscoverConfig;
use super::http_fetch::{HttpFetchConfig, request_headers};
use super::opendal_fetch::OpendalFetchConfig;
use super::parquet_export::{ParquetExportConfig, parquet_export_sql};
use super::splink::{SplinkConfig, splink_invocation};
use super::statsforecast::{StatsforecastConfig, statsforecast_invocation};
use super::surprise::{SurpriseConfig, surprise_invocation};
use super::umap_project::{UmapProjectConfig, umap_project_invocation};
use super::uv::{UvConfig, uv_invocation};
use super::ydf::{YdfConfig, ydf_invocation};
use super::*;
use crate::storage::OpendalCredential;

/// Every keyword at a schema position, walking `properties`, `items` and an
/// `additionalProperties` schema.
fn keywords_in(schema: &serde_json::Value, found: &mut std::collections::BTreeSet<String>) {
    let Some(map) = schema.as_object() else {
        return;
    };
    found.extend(map.keys().cloned());
    if let Some(properties) = map.get("properties").and_then(|p| p.as_object()) {
        for property in properties.values() {
            keywords_in(property, found);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(inner) = map.get(key) {
            keywords_in(inner, found);
        }
    }
    if let Some(branches) = map.get("oneOf").and_then(|b| b.as_array()) {
        for branch in branches {
            keywords_in(branch, found);
        }
    }
}

#[test]
fn every_keyword_a_with_schema_uses_is_one_the_check_reads() {
    let mut found = std::collections::BTreeSet::new();
    for name in catalog_names() {
        keywords_in(&with_schema(name).unwrap(), &mut found);
    }
    for keyword in &found {
        assert!(
            READ_KEYWORDS.contains(&keyword.as_str())
                || IGNORED_KEYWORDS.contains(&keyword.as_str()),
            "a `with:` schema uses `{keyword}`, which `check_with` neither reads nor \
             lists as ignored — teach it, or list it"
        );
    }
}

#[test]
fn check_with_names_each_way_a_block_falls_short() {
    use serde_json::json;
    let faults = |op: &str, with: serde_json::Value| check_with(op, &with).unwrap();
    assert!(faults("http_fetch", json!({"url": "u", "out": "o"})).is_empty());
    assert!(check_with("no_such", &json!({})).is_none());

    let missing = faults("http_fetch", json!({"url": "u"}));
    assert_eq!(missing.len(), 1);
    assert!(missing[0].contains("`out`"), "{missing:?}");

    let wrong = faults("http_fetch", json!({"url": 3, "out": "o"}));
    assert!(wrong[0].contains("`with.url`") && wrong[0].contains("string"));

    let extra = faults("http_fetch", json!({"url": "u", "out": "o", "x": 1}));
    assert!(extra[0].contains("`with.x`"));

    let nested = faults(
        "http_fetch",
        json!({"url": "u", "out": "o", "headers": {"A": 1}}),
    );
    assert!(nested[0].contains("`with.headers.A`"));

    let not_object = faults("http_fetch", json!("text"));
    assert!(not_object[0].contains("must be an object"));

    let enumerated = faults(
        "umap_project",
        json!({"input": "i", "columns": ["a"], "out": "o", "metric": "taxicab"}),
    );
    assert!(enumerated[0].contains("not one of"), "{enumerated:?}");

    let bounded = faults(
        "umap_project",
        json!({"input": "i", "columns": [], "out": "o", "neighbors": 1, "min_dist": 1}),
    );
    assert_eq!(bounded.len(), 3, "{bounded:?}");

    let excl_min = faults(
        "find_topics",
        json!({"input": "i", "column": "c", "topics": 2, "out": "t", "weights": "w", "max_df": 0}),
    );
    assert_eq!(excl_min.len(), 1, "{excl_min:?}");
    assert!(excl_min[0].contains("must be above 0"), "{excl_min:?}");

    let max_bound = faults(
        "find_topics",
        json!({"input": "i", "column": "c", "topics": 2, "out": "t", "weights": "w", "max_df": 1.5}),
    );
    assert_eq!(max_bound.len(), 1, "{max_bound:?}");
    assert!(max_bound[0].contains("above the most, 1"), "{max_bound:?}");

    assert!(
        faults(
            "find_topics",
            json!({"input": "i", "column": "c", "topics": 2, "out": "t", "weights": "w", "max_df": 1}),
        )
        .is_empty(),
        "max_df: 1 is inclusive and accepted"
    );

    let pattern = faults(
        "uv",
        json!({"script": "s", "sha256": "xyz", "reads": ["a"], "produces": ["b"], "deps": ["numpy>=1"]}),
    );
    assert_eq!(pattern.len(), 2, "{pattern:?}");
    assert!(pattern[1].contains("`with.deps[0]`") || pattern[0].contains("`with.deps[0]`"));
}

#[test]
fn operator_check_resolves_assets_catches_semantic_rules_and_enforces_semver() {
    use crate::spec::{OperatorStepAsset, check_operator_with, operator_catalog_names};
    use serde_json::json;

    assert!(operator_catalog_names().contains(&"parquet_export"));
    assert!(operator_catalog_names().contains(&"ducklake_write"));

    let ok = check_operator_with(
        "parquet_export@1",
        &json!({"input": "orders", "dest": "build/orders.parquet"}),
    )
    .expect("parquet_export@1 resolves");
    assert!(ok.valid, "{ok:?}");
    assert!(ok.faults.is_empty(), "{ok:?}");
    let assets = ok.assets.expect("valid check populates assets");
    assert_eq!(
        assets.reads,
        vec![OperatorStepAsset {
            name: "orders".to_string(),
            kind: "table".to_string(),
        }]
    );
    assert_eq!(
        assets.produces,
        vec![OperatorStepAsset {
            name: "build/orders.parquet".to_string(),
            kind: "file".to_string(),
        }]
    );

    // Structural faults report exact field paths, including missing required keys.
    let missing =
        check_operator_with("parquet_export@1", &json!({"input": "orders"})).expect("resolves");
    assert!(!missing.valid);
    assert!(missing.assets.is_none());
    assert_eq!(missing.faults.len(), 1);
    assert_eq!(missing.faults[0].path.as_deref(), Some("with.dest"));

    let nested_missing = check_operator_with(
        "splink@1",
        &json!({
            "inputs": [{"path": "a.parquet"}],
            "model": "m.json",
            "out": "o.parquet"
        }),
    )
    .expect("resolves");
    assert!(!nested_missing.valid);
    assert_eq!(
        nested_missing.faults[0].path.as_deref(),
        Some("with.inputs[0].role")
    );

    // Semantic rule caught by op.assets() even when JSON Schema keywords pass.
    let splink_conflict = check_operator_with(
        "splink@1",
        &json!({
            "inputs": [{"role": "a", "path": "a.parquet"}],
            "model": "m.json",
            "out": "o.parquet",
            "threshold_match_probability": 0.9,
            "threshold_match_weight": 5.0
        }),
    )
    .expect("splink@1 resolves");
    assert!(!splink_conflict.valid, "{splink_conflict:?}");
    assert!(splink_conflict.assets.is_none());
    assert_eq!(splink_conflict.faults.len(), 1);
    assert!(
        splink_conflict.faults[0]
            .message
            .contains("threshold_match_probability"),
        "{:?}",
        splink_conflict.faults
    );

    // Semantic dlt source validation caught by op.assets().
    let dlt_missing_base_url =
        check_operator_with("dlt@1", &json!({"source": {}, "out": "out.jsonl"}))
            .expect("dlt@1 resolves");
    assert!(!dlt_missing_base_url.valid, "{dlt_missing_base_url:?}");
    assert!(dlt_missing_base_url.assets.is_none());
    assert!(
        dlt_missing_base_url.faults[0].message.contains("base_url"),
        "{:?}",
        dlt_missing_base_url.faults
    );

    // Unsatisfied semver returns Err(Error::ManifestValidation(_)).
    let err = check_operator_with("parquet_export@99", &json!({})).unwrap_err();
    assert!(
        matches!(err, Error::ManifestValidation(_)),
        "expected ManifestValidation, got {err:?}"
    );
    assert!(err.to_string().contains("not satisfied"), "{err}");
}

#[test]
fn operation_describe_for_operator_carries_kind_stage_version_with_schema_and_words() {
    let export = description("parquet_export").expect("parquet_export described");
    assert_eq!(export["kind"], "operator");
    assert_eq!(export["stage"], "publish");
    assert_eq!(export["version"], "1");
    assert!(export["with_schema"]["properties"]["input"].is_object());
    assert!(export["with_schema"]["properties"]["dest"].is_object());
    assert!(export["parameters"]["properties"].get("input").is_none());
    assert!(export["parameters"]["properties"].get("dest").is_none());
    assert_eq!(export["title"], "Export to Parquet");
    assert!(export["sentence"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(export["aliases"].is_array());

    // Internal operators carry kind, stage, version, and with_schema, without catalogue words.
    let internal = description("ducklake_write").expect("ducklake_write described");
    assert_eq!(internal["kind"], "operator");
    assert_eq!(internal["stage"], "publish");
    assert_eq!(internal["version"], "1");
    assert!(internal["with_schema"]["properties"]["catalog"].is_object());
    assert!(internal.get("title").is_none());
    assert!(internal.get("sentence").is_none());
    assert!(internal.get("aliases").is_none());
}

#[test]
fn every_catalog_operator_has_a_default_stage_or_a_reason() {
    // An operator whose step could be any stage, so arc gives it none, and the
    // test-only probe a debug build lists when a test asks for it.
    const NO_STAGE: [&str; 2] = ["run_protocol", "pack_probe"];
    for name in catalog_names() {
        if NO_STAGE.contains(&name) {
            assert_eq!(default_stage(name), None, "`{name}` takes no stage");
            continue;
        }
        let stage = default_stage(name).unwrap_or_else(|| {
            panic!(
                "operator `{name}` is in the catalog with no default stage — add it to \
                 `default_stage`, or to NO_STAGE with the reason its step could be any stage"
            )
        });
        assert!(
            crate::manifest::CANONICAL_STAGES.contains(&stage),
            "`{name}` defaults to `{stage}`, which is not one of the five stages"
        );
        assert_ne!(stage, "join", "no operator joins: a `sql:` step does");
    }
}

#[test]
fn a_default_stage_reads_a_versioned_reference_and_knows_no_unknown_operator() {
    assert_eq!(default_stage("http_fetch@1"), Some("acquire"));
    assert_eq!(default_stage("parquet_export@^1.0"), Some("publish"));
    assert_eq!(default_stage("splink"), Some("model"));
    assert_eq!(default_stage("archive_extract"), Some("shape"));
    assert_eq!(default_stage("no_such_operator"), None);
}

#[test]
fn every_catalog_operator_has_a_with_schema() {
    for name in catalog_names() {
        let schema = with_schema(name)
            .unwrap_or_else(|| panic!("operator `{name}` is in the catalog but has no `with:` schema — add one in `with_schema`"));
        assert_eq!(
            schema["type"], "object",
            "`{name}` schema must be an object"
        );
        assert!(
            schema["properties"].is_object(),
            "`{name}` schema must carry `properties`"
        );
    }
}

#[test]
fn every_example_step_loads() {
    for d in DESCRIBED {
        let steps: Vec<serde_yaml::Value> = serde_yaml::from_str(d.example)
            .unwrap_or_else(|e| panic!("`{}`'s example is not YAML: {e}", d.name));
        assert_eq!(steps.len(), 1, "`{}`'s example holds one step", d.name);
        let step = &steps[0];
        let op = step["op"].as_str().expect("the example names its `op`");
        assert_eq!(
            op.split('@').next(),
            Some(d.name),
            "`{}`'s example runs another operator",
            d.name
        );
        assert!(
            step["name"].is_string(),
            "`{}`'s example step has no name",
            d.name
        );
        let with = &step["with"];
        let as_json = serde_json::to_value(with).expect("YAML a JSON value can hold");
        let faults = check_with(d.name, &as_json).expect("a schema");
        assert!(faults.is_empty(), "`{}`'s example: {faults:?}", d.name);
        if catalog_names().contains(&d.name) {
            assets_for(op, Some(with))
                .unwrap_or_else(|e| panic!("`{}`'s example does not load: {e}", d.name));
        }
    }
}

#[test]
fn every_wrapped_project_is_named_and_linked() {
    for d in DESCRIBED {
        for w in d.wraps {
            assert!(
                !w.id.is_empty()
                    && w.id
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
                "`{}`: `{}` is not a kebab-case id",
                d.name,
                w.id
            );
            assert!(
                w.url.starts_with("https://"),
                "`{}`: {} has no https address",
                d.name,
                w.id
            );
            assert!(
                !w.name.is_empty() && w.use_.ends_with('.'),
                "`{}`: {} needs a name and one sentence",
                d.name,
                w.id
            );
        }
    }
}

#[test]
fn unknown_operator_has_no_schema() {
    assert!(with_schema("does_not_exist").is_none());
}

#[test]
fn ducklake_publish_schema_shape() {
    let schema = with_schema("ducklake_publish").expect("ducklake_publish has a schema");
    let required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert_eq!(required, ["file", "catalog", "table"]);
    // The credential is typed config like the rest: an authoring form offering a
    // key the operator's `deny_unknown_fields` would refuse builds a `with:` block
    // that will not load.
    let credential = &schema["properties"]["credential"];
    assert_eq!(credential["additionalProperties"], false);
    assert_eq!(credential["required"], serde_json::json!(["type", "env"]));
    assert_eq!(
        credential["properties"]["env"]["additionalProperties"]["type"],
        "string"
    );
}

#[test]
fn parquet_export_schema_shape() {
    let schema = with_schema("parquet_export").expect("parquet_export has a schema");
    assert_eq!(schema["type"], "object");
    assert!(schema["properties"]["input"].is_object());
    assert!(schema["properties"]["dest"].is_object());
    let required: Vec<&str> = schema["required"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(required.contains(&"input") && required.contains(&"dest"));

    // `metadata` is optional, and an authoring form has to know it is a
    // string→string mapping: the config is `BTreeMap<String, String>`, so a
    // form offering any other value type builds a `with:` block that will not
    // deserialize.
    let metadata = &schema["properties"]["metadata"];
    assert_eq!(metadata["type"], "object", "`metadata` must be an object");
    assert_eq!(
        metadata["additionalProperties"]["type"], "string",
        "`metadata` values must be declared as strings"
    );
    assert!(
        !required.contains(&"metadata"),
        "`metadata` must stay optional — an export declaring none must remain valid"
    );
}

// ── Each schema holds to what its operator reads ──────────────────────────────
//
// `with_schema` is written by hand, and the typed deserialize stays the gate, so
// nothing but these tests keeps the two in step. Each one reads the configuration
// by running it: the fields a derive asks serde for, and whether `assets_for` — the
// `parse`, then `validate()`, then pattern compile that manifest load runs — admits
// a manifest built from the schema's own values. The four frozen-script operators
// are held to the script as well, read out of the file their argv names.

use std::cell::RefCell;
use std::collections::BTreeSet;

use serde::de::{DeserializeSeed, MapAccess, Visitor};
use serde_json::{Value as Json, json};

/// The fields a configuration's derive asks serde for, at each struct it
/// deserializes, by path: `""` for the `with:` block, `"credential"` for a struct
/// inside it.
///
/// Read from the derive rather than the source: a derived `Deserialize` hands
/// `deserialize_struct` the names it accepts, renames applied, which are the keys
/// `deny_unknown_fields` admits. The recorder answers every field with a
/// placeholder of the type asked for, so the derive carries on into a nested struct
/// and names its fields too. A sequence is answered with one element, recorded at
/// the path `<key>.0`, so a struct inside a list is named as [`schema_objects`]
/// names the object a list's `items` describe; an enum takes its first variant. A
/// struct inside a map is not reached, because no entry is produced; no
/// configuration has one, and [`schema_objects`] refuses a schema that would need it.
fn configuration_fields<T: serde::de::DeserializeOwned>() -> BTreeMap<String, BTreeSet<String>> {
    let found = RefCell::new(BTreeMap::new());
    let recorder = FieldRecorder {
        path: String::new(),
        found: &found,
    };
    if let Err(e) = T::deserialize(recorder) {
        panic!(
            "recording the fields of {}: {e}",
            std::any::type_name::<T>()
        );
    }
    found.into_inner()
}

/// Each catalogue operator's configuration struct, recorded. An operator missing
/// here fails the test that asks for it, so a new one cannot pass unread.
fn configuration_fields_of(op: &str) -> BTreeMap<String, BTreeSet<String>> {
    match op {
        "parquet_export" => configuration_fields::<ParquetExportConfig>(),
        "http_fetch" => configuration_fields::<HttpFetchConfig>(),
        "opendal_fetch" => configuration_fields::<OpendalFetchConfig>(),
        "opendal_list" => configuration_fields::<opendal_list::OpendalListConfig>(),
        "opendal_put" => configuration_fields::<opendal_put::OpendalPutConfig>(),
        "html_link_discover" => configuration_fields::<HtmlLinkDiscoverConfig>(),
        "archive_extract" => configuration_fields::<ArchiveExtractConfig>(),
        "datapackage_describe" => configuration_fields::<DatapackageDescribeConfig>(),
        "finetype_validate" => configuration_fields::<FinetypeValidateConfig>(),
        "frictionless_validate" => configuration_fields::<FrictionlessValidateConfig>(),
        "splink" => configuration_fields::<SplinkConfig>(),
        "ydf" => configuration_fields::<YdfConfig>(),
        "ydf_analyze" => configuration_fields::<ydf_analyze::YdfAnalyzeConfig>(),
        "ydf_apply" => configuration_fields::<ydf_apply::YdfApplyConfig>(),
        "sklearn_linear" => configuration_fields::<sklearn_linear::SklearnLinearConfig>(),
        "model_store" => configuration_fields::<model_store::ModelStoreConfig>(),
        "statsforecast" => configuration_fields::<StatsforecastConfig>(),
        "surprise" => configuration_fields::<SurpriseConfig>(),
        "hmmlearn" => configuration_fields::<hmmlearn::HmmlearnConfig>(),
        "highs" => configuration_fields::<highs::HighsConfig>(),
        "sklearn_mlp" => configuration_fields::<sklearn_mlp::SklearnMlpConfig>(),
        "rules" => configuration_fields::<rules::RulesConfig>(),
        "dlt" => configuration_fields::<DltConfig>(),
        "umap_project" => configuration_fields::<UmapProjectConfig>(),
        "uv" => configuration_fields::<UvConfig>(),
        "bun" => configuration_fields::<pinned_script::BunConfig>(),
        "uvr" => configuration_fields::<pinned_script::UvrConfig>(),
        "ducklake_publish" => configuration_fields::<ducklake_publish::DucklakePublishConfig>(),
        "ducklake_write" => configuration_fields::<ducklake_write::DucklakeWriteConfig>(),
        "lake_descriptor" => configuration_fields::<lake_descriptor::LakeDescriptorConfig>(),
        "run_protocol" => configuration_fields::<run_protocol::RunProtocolConfig>(),
        "convert_charset" => configuration_fields::<convert_charset::ConvertCharsetConfig>(),
        "encrypt_column" => configuration_fields::<encrypt_column::EncryptColumnConfig>(),
        "describe_write" => configuration_fields::<describe_write::DescribeWriteConfig>(),
        "statistics_read" => configuration_fields::<statistics_read::StatisticsReadConfig>(),
        "pdf_read" => configuration_fields::<pdf_read::PdfReadConfig>(),
        "evtx_read" => configuration_fields::<evtx_read::EvtxReadConfig>(),
        "standardise_contact" => {
            configuration_fields::<standardise_contact::StandardiseContactConfig>()
        }
        "parse_international_address" => {
            configuration_fields::<parse_international_address::ParseInternationalAddressConfig>()
        }
        "reconcile" => configuration_fields::<reconcile::ReconcileConfig>(),
        "image_embed" => configuration_fields::<image_embed::ImageEmbedConfig>(),
        "analyse_text" => configuration_fields::<analyse_text::AnalyseTextConfig>(),
        "find_topics" => configuration_fields::<FindTopicsConfig>(),
        "archive_create" => configuration_fields::<archive_create::ArchiveCreateConfig>(),
        "stata_write" => configuration_fields::<stata_write::StataWriteConfig>(),
        "google_sheets_write" => {
            configuration_fields::<google_sheets_write::GoogleSheetsWriteConfig>()
        }
        "database_write" => configuration_fields::<database_write::DatabaseWriteConfig>(),
        "mongodb_read" => configuration_fields::<mongodb_read::MongodbReadConfig>(),
        "reduce_columns" => configuration_fields::<reduce_columns::ReduceColumnsConfig>(),
        other => panic!(
            "operator `{other}` is in the catalogue, but configuration_fields_of does \
             not name its configuration struct — add it there"
        ),
    }
}

struct FieldRecorder<'a> {
    path: String,
    found: &'a RefCell<BTreeMap<String, BTreeSet<String>>>,
}

macro_rules! placeholder {
    ($($method:ident => $visit:ident($($value:expr)?)),* $(,)?) => {$(
        fn $method<V: Visitor<'de>>(self, visitor: V) -> std::result::Result<V::Value, Self::Error> {
            visitor.$visit($($value)?)
        }
    )*};
}

impl<'de> serde::Deserializer<'de> for FieldRecorder<'_> {
    type Error = serde::de::value::Error;

    fn deserialize_any<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        // Internally tagged enums (`dlt`'s `auth`) buffer via `deserialize_any`.
        // Feed a minimal valid variant map so `DltConfig` finishes deserializing;
        // each `oneOf` variant's keys and closure are verified below against `admits`.
        if self.path == "auth" {
            let mut map = BTreeMap::new();
            map.insert("type", "bearer");
            map.insert("token_env", "");
            return visitor.visit_map(serde::de::value::MapDeserializer::new(map.into_iter()));
        }
        Err(serde::de::Error::custom(format!(
            "`{}` has a type the field recorder has no placeholder for",
            self.path
        )))
    }

    placeholder! {
        deserialize_bool => visit_bool(false),
        deserialize_u8 => visit_u64(0),
        deserialize_u16 => visit_u64(0),
        deserialize_u32 => visit_u64(0),
        deserialize_u64 => visit_u64(0),
        deserialize_i8 => visit_u64(0),
        deserialize_i16 => visit_u64(0),
        deserialize_i32 => visit_u64(0),
        deserialize_i64 => visit_u64(0),
        deserialize_f32 => visit_f64(0.0),
        deserialize_f64 => visit_f64(0.0),
        deserialize_str => visit_str(""),
        deserialize_string => visit_str(""),
        deserialize_unit => visit_unit(),
        deserialize_map => visit_map(serde::de::value::MapDeserializer::new(std::iter::empty::<(u8, u8)>())),
    }

    fn deserialize_option<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.found.borrow_mut().insert(
            self.path.clone(),
            fields.iter().map(|f| f.to_string()).collect(),
        );
        visitor.visit_map(StructFields {
            path: self.path,
            fields: fields.iter(),
            current: "",
            found: self.found,
        })
    }

    fn deserialize_seq<V: Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        visitor.visit_seq(OneElement(Some(FieldRecorder {
            path: joined(&self.path, "0"),
            found: self.found,
        })))
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        let first = variants.first().copied().unwrap_or_default();
        visitor.visit_enum(serde::de::value::StrDeserializer::<Self::Error>::new(first))
    }

    serde::forward_to_deserialize_any! {
        i128 u128 char bytes byte_buf unit_struct tuple tuple_struct identifier ignored_any
    }
}

/// A sequence of one element, recorded by the recorder it holds.
struct OneElement<'a>(Option<FieldRecorder<'a>>);

impl<'de> serde::de::SeqAccess<'de> for OneElement<'_> {
    type Error = serde::de::value::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> std::result::Result<Option<T::Value>, Self::Error> {
        self.0.take().map(|r| seed.deserialize(r)).transpose()
    }
}

struct StructFields<'a> {
    path: String,
    fields: std::slice::Iter<'static, &'static str>,
    current: &'static str,
    found: &'a RefCell<BTreeMap<String, BTreeSet<String>>>,
}

impl<'de> MapAccess<'de> for StructFields<'_> {
    type Error = serde::de::value::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        let Some(field) = self.fields.next() else {
            return Ok(None);
        };
        self.current = field;
        seed.deserialize(serde::de::value::BorrowedStrDeserializer::new(field))
            .map(Some)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        seed.deserialize(FieldRecorder {
            path: joined(&self.path, self.current),
            found: self.found,
        })
    }
}

fn joined(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

/// Each object a `with:` schema describes, by the path its keys are read at: `""`
/// for the block, the path of every property that is an object with `properties`
/// of its own, and `<key>.0` for the object a list's `items` describe (its first
/// item, as the probe and the field recorder build it).
fn schema_objects(schema: &Json) -> BTreeMap<String, &Json> {
    fn walk<'s>(path: String, object: &'s Json, out: &mut BTreeMap<String, &'s Json>) {
        for (key, prop) in properties(object) {
            if prop["type"] == "array" && prop["items"].get("properties").is_some() {
                walk(joined(&joined(&path, key), "0"), &prop["items"], out);
            }
            assert!(
                prop["additionalProperties"].get("properties").is_none(),
                "`{}` describes an object inside its `additionalProperties`, which the \
                 field recorder does not reach — extend it before relying on this check \
                 there",
                joined(&path, key)
            );
            if prop.get("properties").is_some() {
                walk(joined(&path, key), prop, out);
            }
        }
        out.insert(path, object);
    }
    let mut out = BTreeMap::new();
    walk(String::new(), schema, &mut out);
    out
}

fn properties(object: &Json) -> Vec<(&String, &Json)> {
    object["properties"]
        .as_object()
        .map(|p| p.iter().collect())
        .unwrap_or_default()
}

fn required(object: &Json) -> BTreeSet<String> {
    object["required"]
        .as_array()
        .map(|r| {
            r.iter()
                .filter_map(|k| k.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// A value `prop` admits, built from the schema alone: the last `enum` entry, a
/// number inside its bounds, two items for an array, every property for an object.
/// Each string carries `key`, so the script check can find in the argv where a
/// key's value went, and is an identifier, which the configurations that check a
/// name (`credential.type`, `table`) admit. A string with a `pattern` takes the
/// first candidate the pattern matches.
fn probe(key: &str, prop: &Json) -> Json {
    if let Some(branches) = prop["oneOf"].as_array() {
        return probe(
            key,
            branches.first().expect("an empty oneOf admits nothing"),
        );
    }
    if let Some(values) = prop["enum"].as_array() {
        return values
            .last()
            .cloned()
            .expect("an empty enum admits nothing");
    }
    // An address whose rules only the operator's own configuration states. A pattern
    // would have the schema check refuse a bad one first, and quote it back with any
    // password it holds.
    if let Some(example) = prop["examples"].get(0) {
        return example.clone();
    }
    match prop["type"].as_str() {
        Some("string") => {
            let candidates = [
                format!("probe_{key}"),
                format!("probe_{key}/"),
                "a".repeat(64),
                format!("probe_{key}==1.0"),
                "https://probe.example/".to_string(),
                format!("probe.{key}"),
                format!("./probe_{key}"),
                format!("probe_{key}.zip"),
                format!("probe_{key}.dta"),
                format!("probe_{key}.json"),
                format!("probe_{key}.ts"),
                format!("probe_{key}@1.0.0"),
                format!("probe.{}==1.0", key.replace('_', ".")),
                "4.5.1".to_string(),
            ];
            let Some(pattern) = prop["pattern"].as_str() else {
                return json!(candidates[0]);
            };
            let pattern = regex::Regex::new(pattern).expect("a schema pattern compiles");
            let hit = candidates.iter().find(|c| pattern.is_match(c));
            json!(hit.unwrap_or_else(|| panic!(
                "no probe value for `{key}` matches its pattern {pattern} — add a candidate to probe()"
            )))
        }
        Some("integer") => json!(prop["minimum"].as_i64().map_or(1, |m| m + 1)),
        Some("number") => {
            let low = prop["minimum"].as_f64().unwrap_or(0.0);
            let high = prop["exclusiveMaximum"]
                .as_f64()
                .or(prop["maximum"].as_f64())
                .unwrap_or(low + 1.0);
            json!((low + high) / 2.0)
        }
        Some("boolean") => json!(true),
        Some("array") => {
            let first = probe(&format!("{key}_0"), &prop["items"]);
            let mut second = probe(&format!("{key}_1"), &prop["items"]);
            // Two equal numbers would be refused where a list may not repeat one.
            if let Some(n) = first.as_i64().filter(|_| first == second) {
                second = json!(n + 1);
            }
            // Two items built from one object schema would carry equal strings,
            // which a configuration that keys a list by a field (`inputs`' roles)
            // refuses as a repeat. The second takes a `_1` suffix wherever its
            // property's pattern still admits it.
            if let (Some(props), Some(item)) = (
                prop["items"]["properties"].as_object(),
                second.as_object_mut(),
            ) {
                for (k, v) in item.iter_mut() {
                    let Some(s) = v.as_str() else { continue };
                    let suffixed = format!("{s}_1");
                    let admitted = props[k].get("enum").is_none()
                        && props[k]["pattern"].as_str().is_none_or(|p| {
                            regex::Regex::new(p).is_ok_and(|re| re.is_match(&suffixed))
                        });
                    if admitted {
                        *v = json!(suffixed);
                    }
                }
            }
            json!([first, second])
        }
        Some("object") => match prop.get("properties") {
            Some(_) => {
                // `x-at-most-one-of` names keys a manifest may not set together;
                // the probe sets the first and leaves the rest out, since a
                // manifest of every key would be refused.
                let excluded: Vec<&str> = prop["x-at-most-one-of"]
                    .as_array()
                    .map(|keys| keys.iter().skip(1).filter_map(Json::as_str).collect())
                    .unwrap_or_default();
                let mut held: serde_json::Map<_, _> = properties(prop)
                    .into_iter()
                    .filter(|(k, _)| !excluded.contains(&k.as_str()))
                    .map(|(k, p)| (k.clone(), probe(k, p)))
                    .collect();
                // Two keys at one whole number could not be told apart in an argv,
                // so a repeat counts up to the next number no key holds.
                let mut taken = BTreeSet::new();
                for value in held.values_mut() {
                    let numbers = match value {
                        Json::Array(items) => items.iter_mut().collect(),
                        other => vec![other],
                    };
                    for number in numbers {
                        let Some(mut n) = number.as_i64() else {
                            continue;
                        };
                        while !taken.insert(n) {
                            n += 1;
                        }
                        *number = json!(n);
                    }
                }
                held.into()
            }
            None if key == "source" && prop.get("additionalProperties").is_none() => json!({
                "client": { "base_url": "https://probe.example/" },
                "resources": ["probe_resource"],
            }),
            None => json!({
                format!("probe_{key}"): probe(&format!("{key}_value"), &prop["additionalProperties"])
            }),
        },
        // A schema with no type and nothing else that constrains a value admits any.
        None if prop.get("type").is_none() && prop.get("enum").is_none() => {
            json!(format!("probe_{key}"))
        }
        other => panic!("`{key}` has schema type {other:?}, which probe() cannot build"),
    }
}

/// `full` with the object at `path` replaced by `object`.
fn with_object_at(full: &Json, path: &str, object: Json) -> Json {
    if path.is_empty() {
        return object;
    }
    let mut out = full.clone();
    let pointer = format!("/{}", path.replace('.', "/"));
    *out.pointer_mut(&pointer)
        .expect("the path is in the manifest") = object;
    out
}

/// `full` with the key `key` of the object at `path` set to `value`.
fn with_key_at(full: &Json, path: &str, key: &str, value: Json) -> Json {
    let mut object = if path.is_empty() {
        full.clone()
    } else {
        full.pointer(&format!("/{}", path.replace('.', "/")))
            .expect("the path is in the manifest")
            .clone()
    };
    object[key] = value;
    with_object_at(full, path, object)
}

/// Whether manifest load admits `with` for `op`: the typed deserialize, then
/// `validate()` where there is one, then the pattern compile, as `assets_for` runs
/// them.
fn admits(op: &str, with: &Json) -> std::result::Result<(), String> {
    let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
    assets_for(op, Some(&with))
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn fail_on(faults: &[String], what: &str) {
    assert!(faults.is_empty(), "{what}:\n  {}", faults.join("\n  "));
}

/// A key the schema names is one the configuration reads, and the reverse, at
/// every object the schema describes; and a schema closed with
/// `additionalProperties: false` is closed in the configuration too.
#[test]
fn every_operators_schema_names_the_keys_its_configuration_reads() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let objects = schema_objects(&schema);
        let mut one_of_unions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, object) in &objects {
            for (key, prop) in properties(object) {
                if let Some(branches) = prop.get("oneOf").and_then(Json::as_array) {
                    let mut union = BTreeSet::new();
                    for branch in branches {
                        for (bk, _) in properties(branch) {
                            union.insert(bk.clone());
                        }
                    }
                    one_of_unions.insert(joined(path, key), union);
                }
            }
        }
        let fields = configuration_fields_of(op);
        let paths: BTreeSet<&String> = objects.keys().chain(fields.keys()).collect();
        for path in paths {
            let named: BTreeSet<String> = objects
                .get(path)
                .map(|o| properties(o).into_iter().map(|(k, _)| k.clone()).collect())
                .or_else(|| one_of_unions.get(path).cloned())
                .unwrap_or_default();
            let read = fields.get(path).cloned().unwrap_or_default();
            for key in named.difference(&read) {
                faults.push(format!(
                    "{op}: the schema names `{}`, which the configuration refuses as an unknown key",
                    joined(path, key)
                ));
            }
            for key in read.difference(&named) {
                faults.push(format!(
                    "{op}: the configuration reads `{}`, which the schema does not name",
                    joined(path, key)
                ));
            }
        }

        let full = probe("", &schema);
        if admits(op, &full).is_err() {
            // Every probe would be refused whatever it held, so there is nothing to
            // read closure from; the type test says why the manifest is refused.
            continue;
        }
        for (path, object) in &objects {
            let closed = object["additionalProperties"] == json!(false);
            let stray = with_key_at(&full, path, "probe_unknown_key", json!("probe"));
            let refused = admits(op, &stray).is_err();
            if closed != refused {
                faults.push(format!(
                    "{op}: the schema's object at `{path}` is {}, but the configuration {} a key it does not read",
                    if closed { "closed" } else { "open" },
                    if refused { "refuses" } else { "admits" },
                ));
            }
        }
    }
    fail_on(
        &faults,
        "a schema names a key its configuration does not read, or the reverse",
    );
}

/// A key is in the schema's `required` exactly when every manifest the
/// configuration admits holds it. Read by building every subset of an object's
/// keys at their probe values and asking manifest load which it admits: removing
/// one key from a full manifest is not the same question, and neither is the
/// required keys alone, since `archive_extract` wants `members` or `pattern`. An object
/// of 16 keys or more has too many subsets, so there it is every one within three keys
/// of the full manifest or of the required keys alone.
#[test]
fn every_operators_schema_requires_the_keys_every_admitted_manifest_holds() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let full = probe("", &schema);
        for (path, object) in schema_objects(&schema) {
            let keys = properties(object);
            assert!(
                keys.len() < 32,
                "{op}: `{path}` has more keys than a mask holds"
            );
            let declared = required(object);
            for key in &declared {
                if !keys.iter().any(|(k, _)| *k == key) {
                    faults.push(format!(
                        "{op}: the schema requires `{}`, which it does not describe",
                        joined(&path, key)
                    ));
                }
            }
            let subset = |mask: u32| -> Json {
                keys.iter()
                    .enumerate()
                    .filter(|(i, _)| mask & (1 << i) != 0)
                    .map(|(_, (k, p))| ((*k).clone(), probe(k, p)))
                    .collect::<serde_json::Map<_, _>>()
                    .into()
            };
            let every = (1u32 << keys.len()) - 1;
            let masks: Vec<u32> = if keys.len() < 16 {
                (0..=every).collect()
            } else {
                let needed = keys
                    .iter()
                    .enumerate()
                    .filter(|(_, (k, _))| declared.contains(*k))
                    .fold(0, |mask, (i, _)| mask | 1 << i);
                (0..=every)
                    .filter(|mask| {
                        [every, needed]
                            .iter()
                            .any(|from| (mask ^ from).count_ones() <= 3)
                    })
                    .collect()
            };
            let admitted: Vec<u32> = masks
                .into_iter()
                .filter(|&mask| admits(op, &with_object_at(&full, &path, subset(mask))).is_ok())
                .collect();
            if admitted.is_empty() {
                faults.push(format!(
                    "{op}: no manifest built from the schema's keys at `{path}` is admitted, so \
                     which keys are required cannot be read; the full manifest is refused: {}",
                    admits(op, &full).err().unwrap_or_default()
                ));
                continue;
            }
            for (i, (key, _)) in keys.iter().enumerate() {
                let omitted_by = admitted.iter().find(|&&mask| mask & (1 << i) == 0);
                // `x-required-for` states a key is required when another key holds a
                // given value, which the probe fixes at one of them: the subsets
                // cannot read it, and `required` cannot say it.
                let conditional = object["properties"][key.as_str()]
                    .get("x-required-for")
                    .is_some();
                match (omitted_by, declared.contains(*key)) {
                    (None, false) if conditional => {}
                    (None, false) => faults.push(format!(
                        "{op}: every manifest the configuration admits holds `{}`, but the \
                         schema does not list it in `required`",
                        joined(&path, key)
                    )),
                    (Some(&mask), true) => faults.push(format!(
                        "{op}: the schema requires `{}`, but the configuration admits a manifest \
                         without it: {}",
                        joined(&path, key),
                        subset(mask)
                    )),
                    _ => {}
                }
            }
        }
    }
    fail_on(
        &faults,
        "a schema's `required` disagrees with what its configuration admits",
    );
}

// ── Each description holds to its schema and to what its step records ─────────
//
// An operator's description names the `with:` keys its step reads and writes
// through, and takes them out of its `with:` schema to leave `parameters`. The
// roles are written by hand beside `with_schema`, so these tests read them against
// the two things that know: the schema, and `assets()` run on manifests the
// configuration admits.

/// The word a description uses for an asset of `kind`.
fn kind_word(kind: crate::asset_kind::AssetKind) -> &'static str {
    use crate::asset_kind::AssetKind;
    match kind {
        AssetKind::File => "file",
        AssetKind::Directory => "directory",
        AssetKind::Pattern => "pattern",
        AssetKind::Table => "table",
        AssetKind::Remote => "remote",
    }
}

/// The names of the roles in `description[direction]`, with each role's kind.
fn roles_of<'d>(description: &'d Json, direction: &str) -> Vec<(&'d str, &'d str)> {
    description[direction]
        .as_array()
        .unwrap_or_else(|| panic!("`{direction}` is not a list: {description}"))
        .iter()
        .map(|r| {
            (
                r["name"].as_str().expect("a role has a name"),
                r["kind"].as_str().expect("a role has a kind"),
            )
        })
        .collect()
}

#[test]
fn every_catalog_operator_is_described_and_every_description_names_one() {
    for op in catalog_names() {
        assert!(
            description(op).is_some(),
            "operator `{op}` is in the catalogue but has no description — add it to DESCRIBED"
        );
    }
    for described in DESCRIBED {
        assert!(
            with_schema(described.name).is_some(),
            "DESCRIBED holds `{}`, which is no operator",
            described.name
        );
    }
    assert!(
        description("does_not_exist").is_none(),
        "a name no operator has is described"
    );
}

#[test]
fn every_ingress_operator_names_its_web_source_and_resolves_a_url_from_its_example() {
    for op in catalog() {
        if op.ingress() {
            let d = described(op.name()).expect("ingress operator is described");
            assert!(
                !d.sources.is_empty(),
                "ingress operator `{}` must declare its web source key(s)",
                op.name()
            );
        }
    }
    for d in DESCRIBED {
        if d.sources.is_empty() {
            continue;
        }
        let steps: Vec<serde_yaml::Value> = serde_yaml::from_str(d.example)
            .unwrap_or_else(|e| panic!("{}: example did not parse: {e}", d.name));
        let with = steps[0].get("with");
        let found = remote_sources_for(d.name, with);
        assert!(
            !found.is_empty(),
            "{}: `sources` {:?} resolved no remote URL on its example",
            d.name,
            d.sources
        );
    }
}

#[test]
fn roles_in_any_build_describes_feature_gated_opendal_fetch_and_uv() {
    let opendal =
        roles_in_any_build("opendal_fetch@1").expect("opendal_fetch is described in any build");
    assert_eq!(opendal.name, "opendal_fetch");
    assert!(opendal.reads.is_empty());
    assert_eq!(opendal.writes.len(), 1);
    assert_eq!(opendal.writes[0].name, "to");
    assert_eq!(opendal.writes[0].kind, "file");
    assert_eq!(opendal.sources, &["from"]);

    let uv = roles_in_any_build("uv@1").expect("uv is described in any build");
    assert_eq!(uv.name, "uv");
    assert_eq!(uv.reads.len(), 1);
    assert_eq!(uv.reads[0].name, "reads");
    assert_eq!(uv.reads[0].kind, "any");
    assert!(uv.reads[0].list);
    assert_eq!(uv.writes.len(), 1);
    assert_eq!(uv.writes[0].name, "produces");
    assert_eq!(uv.writes[0].kind, "any");
    assert!(uv.writes[0].list);
    assert!(uv.sources.is_empty());

    assert!(roles_in_any_build("not_an_operator@1").is_none());
}

/// `parameters` is the `with:` schema with the role keys taken out of
/// `properties` and `required`, and nothing else changed; each role is a key the
/// schema describes, and its `list`, `required` and `min_items` are what the
/// schema says of that key.
#[test]
fn every_operators_parameters_are_its_with_schema_less_its_roles() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let described = description(op).expect("every catalogue operator is described");
        let parameters = &described["parameters"];
        let roles: BTreeSet<&str> = roles_of(&described, "reads")
            .into_iter()
            .chain(roles_of(&described, "writes"))
            .map(|(name, _)| name)
            .collect();

        for direction in ["reads", "writes"] {
            for role in described[direction].as_array().expect("a list") {
                let name = role["name"].as_str().expect("a name");
                // A dotted name is a key inside each item of a list: walk to it.
                let mut object = &schema;
                let mut found = true;
                let mut list = false;
                let mut required_all = true;
                let mut min_items = None;
                for part in name.split('.') {
                    let Some(entry) = object["properties"].get(part) else {
                        found = false;
                        break;
                    };
                    required_all &= required(object).contains(part);
                    if entry["type"] == "array" {
                        if !list {
                            min_items = Some(entry["minItems"].as_u64().unwrap_or(0));
                        }
                        list = true;
                        object = &entry["items"];
                    } else {
                        object = entry;
                    }
                }
                if !found {
                    faults.push(format!(
                        "{op}: {direction} `{name}`, which its `with:` schema does not describe"
                    ));
                    continue;
                }
                let expected = (list, required_all, min_items);
                let stated = (
                    role["list"].as_bool().unwrap_or(!list),
                    role["required"].as_bool().unwrap_or(!expected.1),
                    role["min_items"].as_u64(),
                );
                if stated != expected {
                    faults.push(format!(
                        "{op}: {direction} `{name}` states (list, required, min_items) \
                         {stated:?}, and its `with:` schema says {expected:?}"
                    ));
                }
            }
        }

        let mut rebuilt = schema.clone();
        rebuilt["properties"]
            .as_object_mut()
            .expect("a schema has properties")
            .retain(|key, _| !roles.contains(key.as_str()));
        rebuilt["required"]
            .as_array_mut()
            .expect("a schema has required")
            .retain(|key| !roles.contains(key.as_str().unwrap_or_default()));
        if *parameters != rebuilt {
            faults.push(format!(
                "{op}: `parameters` is not its `with:` schema less the roles {roles:?}:\n  \
                 parameters: {parameters}\n  expected:   {rebuilt}"
            ));
        }
    }
    fail_on(
        &faults,
        "an operator's `parameters` or roles disagree with its `with:` schema",
    );
}

#[test]
fn umap_projects_parameters_keep_neighbors_whole_and_its_bound_names_a_read() {
    let described = description("umap_project").expect("umap_project is described");
    let properties = described["parameters"]["properties"]
        .as_object()
        .expect("`parameters` has properties");
    for role in ["input", "columns", "out", "fit"] {
        assert!(
            !properties.contains_key(role),
            "`{role}` is a role and stays in `parameters`: {properties:?}"
        );
    }
    let schema = with_schema("umap_project").expect("umap_project has a schema");
    assert_eq!(
        properties["neighbors"], schema["properties"]["neighbors"],
        "`neighbors` must reach `parameters` whole, its `default` and `x-at-most` with it"
    );
    let rows_of = properties["neighbors"]["x-at-most"]["rows_of"]
        .as_str()
        .expect("`x-at-most` names the key whose rows bound it");
    assert!(
        roles_of(&described, "reads").contains(&(rows_of, "file")),
        "`x-at-most` counts the rows of `{rows_of}`, which is no file the step reads"
    );

    let described = description("splink").expect("splink is described");
    for role in ["model", "out"] {
        assert!(
            described["parameters"]["properties"].get(role).is_none()
                && !described["parameters"]["required"]
                    .as_array()
                    .expect("`required` is a list")
                    .contains(&json!(role)),
            "`{role}` is a role and stays in splink's `parameters`: {described}"
        );
    }
}

/// `x-ends` gives a number's range two words, for its low end and its high end,
/// so a client can label a bar drawn over the range in arc's words rather than its
/// own. The words follow each value's description: few neighbors read local
/// structure and many global, and a small `min_dist` packs points where a large one
/// spreads them.
#[test]
fn umap_projects_numbers_say_what_their_ends_mean() {
    let described = description("umap_project").expect("umap_project is described");
    let properties = &described["parameters"]["properties"];
    assert_eq!(
        properties["neighbors"]["x-ends"],
        json!(["local", "global"]),
        "{}",
        properties["neighbors"]
    );
    assert_eq!(
        properties["min_dist"]["x-ends"],
        json!(["packed", "spread"]),
        "{}",
        properties["min_dist"]
    );
}

/// `x-ends` is a label and says nothing about the value, so the `with:` check
/// passes over it: a block that fits umap_project's schema, `x-ends` and all, has
/// no fault.
#[test]
fn x_ends_is_an_annotation_the_checker_ignores() {
    assert!(IGNORED_KEYWORDS.contains(&"x-ends"));
    let schema = with_schema("umap_project").expect("umap_project has a with: schema");
    assert!(schema["properties"]["neighbors"].get("x-ends").is_some());
    let faults = check_with(
        "umap_project",
        &json!({"input": "i", "columns": ["a"], "out": "o", "neighbors": 5, "min_dist": 0.5}),
    )
    .expect("umap_project has a with: schema");
    assert!(faults.is_empty(), "{faults:?}");
}

/// Without its output probed, a step passes over a change someone else made there, so
/// the one operator that goes without is named.
#[test]
fn only_a_google_sheet_is_an_address_whose_headers_say_nothing() {
    for op in catalog() {
        assert_eq!(
            op.outputs_have_validators(),
            op.name() != "google_sheets_write",
            "{}",
            op.name()
        );
    }
}

/// Every name `assets()` records comes from a key the description lists in the
/// same direction, with the kind the role states or any kind for `any`; and every
/// role other than a column is one `assets()` records from when it is set. Read on
/// every manifest built from the schema's keys at their probe values that manifest
/// load admits, so each optional role is read set and unset, and `archive_extract`
/// with `members` and with `pattern`. A file recorded under the directory a
/// `directory` role names counts as that role: `archive_extract`'s `dest` with
/// `members` set. A sheet counts as the spreadsheet a `remote` role names:
/// `google_sheets_write`'s `spreadsheet`.
#[test]
fn every_operators_roles_are_the_keys_its_assets_record_from() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let described = description(op).expect("every catalogue operator is described");
        let keys = properties(&schema);
        let role_keys: BTreeSet<&str> = roles_of(&described, "reads")
            .into_iter()
            .chain(roles_of(&described, "writes"))
            .map(|(name, _)| name)
            .collect();
        let manifest = |mask: u32| -> Json {
            keys.iter()
                .enumerate()
                .filter(|(i, _)| mask & (1 << i) != 0)
                .map(|(_, (k, p))| ((*k).clone(), probe(k, p)))
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let mut every_role_set = false;
        let every = (1u32 << keys.len()) - 1;
        let masks: Vec<u32> = if keys.len() < 16 {
            (0..=every).collect()
        } else {
            let declared = required(&schema);
            let needed = keys
                .iter()
                .enumerate()
                .filter(|(_, (k, _))| declared.contains(*k))
                .fold(0, |mask, (i, _)| mask | 1 << i);
            let with_roles = keys
                .iter()
                .enumerate()
                .filter(|(_, (k, _))| declared.contains(*k) || role_keys.contains(k.as_str()))
                .fold(0, |mask, (i, _)| mask | 1 << i);
            (0..=every)
                .filter(|mask| {
                    [every, needed, with_roles]
                        .iter()
                        .any(|from| (mask ^ from).count_ones() <= 3)
                })
                .collect()
        };
        for mask in masks {
            let with = manifest(mask);
            let yaml: Value = serde_yaml::to_value(&with).expect("JSON converts to YAML");
            let Ok(assets) = resolve(op).expect("in the catalogue").assets(&yaml) else {
                continue;
            };
            every_role_set |= role_keys.iter().all(|k| !values_at(&with, k).is_empty());
            for (direction, recorded) in [("reads", &assets.reads), ("writes", &assets.produces)] {
                let roles = roles_of(&described, direction);
                let from = |name: &str, role: &str, role_kind: &str| -> bool {
                    let kind = kind_word(assets.kinds[name]);
                    let kind_holds = role_kind == "any" || role_kind == kind;
                    values_at(&with, role).into_iter().any(|at| match at {
                        Json::String(value) => {
                            (name == value && kind_holds)
                                || (role_kind == "directory"
                                    && kind == "file"
                                    && name
                                        .starts_with(&format!("{}/", value.trim_end_matches('/'))))
                                || (role_kind == "remote"
                                    && kind == "remote"
                                    && name.contains(&format!("/{value}/edit#")))
                                // A table in a connection is recorded under the
                                // connection's name, as a SQL step's is.
                                || (role_kind == "remote"
                                    && kind == "remote"
                                    && with["connection"]
                                        .as_str()
                                        .is_some_and(|c| *name == format!("{c}.{value}")))
                        }
                        Json::Array(values) => kind_holds && values.iter().any(|v| v == name),
                        Json::Object(map) => kind_holds && map.values().any(|v| v == name),
                        _ => false,
                    })
                };
                for name in recorded {
                    if !roles.iter().any(|(role, kind)| from(name, role, kind)) {
                        faults.push(format!(
                            "{op}: `assets()` records `{name}` ({}) as {direction}, from no \
                             key the description lists in `{direction}` with that kind; \
                             manifest {with}",
                            kind_word(assets.kinds[name])
                        ));
                    }
                }
                for (role, kind) in &roles {
                    if *kind == "column" || values_at(&with, role).is_empty() {
                        continue;
                    }
                    if !recorded.iter().any(|name| from(name, role, kind)) {
                        faults.push(format!(
                            "{op}: `{role}` is listed in `{direction}`, and `assets()` \
                             records nothing from it as {direction}; manifest {with}"
                        ));
                    }
                }
            }
        }
        if !every_role_set {
            faults.push(format!(
                "{op}: no manifest the configuration admits sets every role {role_keys:?}, \
                 so an optional role was never read against `assets()`"
            ));
        }
    }
    fail_on(
        &faults,
        "an operator's roles disagree with what its `assets()` records",
    );
}

/// The values a role's key names in `with`: the key's own value, or for a dotted
/// key such as `tables.from`, the value at `from` in each item of `tables`.
fn values_at<'w>(with: &'w Json, key: &str) -> Vec<&'w Json> {
    let mut at = vec![with];
    for part in key.split('.') {
        at = at
            .into_iter()
            .flat_map(|v| match v {
                Json::Array(items) => items.iter().collect(),
                other => vec![other],
            })
            .filter_map(|v| v.get(part))
            .collect();
    }
    at
}

const JSON_TYPES: [&str; 6] = ["string", "integer", "number", "boolean", "array", "object"];

fn generic_value(json_type: &str) -> Json {
    match json_type {
        "string" => json!("probe"),
        "integer" => json!(3),
        "number" => json!(0.5),
        "boolean" => json!(true),
        "array" => json!(["probe"]),
        _ => json!({ "probe": "probe" }),
    }
}

/// Whether a schema typed `declared` admits a value of `json_type`: an integer is a
/// number too.
fn schema_admits(declared: &str, json_type: &str) -> bool {
    declared == json_type || (declared == "number" && json_type == "integer")
}

/// A key's schema type is the type its configuration admits it as. A manifest of
/// every key at a value of its schema type is admitted; when it is not, the key at
/// fault is found by giving it a value of each other type in turn. And a value of a
/// type the schema does not admit is refused, inside a manifest that is otherwise
/// admitted. A `null` is not probed: YAML writes an unset optional value that way,
/// and serde reads it as unset.
#[test]
fn every_operators_schema_types_agree_with_what_its_configuration_admits() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let full = probe("", &schema);
        let full_admitted = admits(op, &full);
        if let Err(e) = &full_admitted {
            faults.push(format!(
                "{op}: a manifest holding every key the schema names, each at a value of its \
                 schema type, is refused: {e}"
            ));
        }
        for (path, object) in schema_objects(&schema) {
            for (key, prop) in properties(object) {
                let declared = prop["type"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{op}: `{}` has no schema type", joined(&path, key)));
                let at = |value: Json| with_key_at(&full, &path, key, value);
                if full_admitted.is_ok() {
                    for json_type in JSON_TYPES.iter().filter(|t| !schema_admits(declared, t)) {
                        if admits(op, &at(generic_value(json_type))).is_ok() {
                            faults.push(format!(
                                "{op}: the schema types `{}` as {declared}, but the configuration \
                                 also admits it as {json_type} ({})",
                                joined(&path, key),
                                generic_value(json_type)
                            ));
                        }
                    }
                } else {
                    let admitted_as: Vec<&str> = JSON_TYPES
                        .into_iter()
                        .filter(|t| admits(op, &at(generic_value(t))).is_ok())
                        .collect();
                    if !admitted_as.is_empty() {
                        faults.push(format!(
                            "{op}: the configuration refuses `{}` as the schema's {declared} ({}) \
                             and admits it as {}",
                            joined(&path, key),
                            probe(key, prop),
                            admitted_as.join(" or ")
                        ));
                    }
                }
            }
        }
    }
    fail_on(
        &faults,
        "a schema's type for a key disagrees with what its configuration admits",
    );
}

/// The operators that run a frozen Python script and hand it their keys as options.
/// `sklearn_linear` runs one too, but gives most of its keys to DuckDB, so [`plan_of`]
/// builds its plan.
const SCRIPT_OPERATORS: [&str; 14] = [
    "frictionless_validate",
    "splink",
    "ydf",
    "ydf_analyze",
    "ydf_apply",
    "statsforecast",
    "surprise",
    "hmmlearn",
    "highs",
    "sklearn_mlp",
    "rules",
    "dlt",
    "umap_project",
    "find_topics",
];

/// Options a frozen script declares that no `with:` key reaches, each with the
/// reason arc never passes it. Every run through arc takes the script's default for
/// these, so none is a value an analyst could set and not see. None at present.
const OPTIONS_ARC_NEVER_PASSES: &[(&str, &str, &str)] = &[];

/// The argv a frozen-script operator's `run` hands `uv` for `with`, built by the
/// function `run` calls, without spawning `uv`.
fn script_invocation(op: &str, with: &Value, dir: &Path) -> Result<Vec<String>> {
    match op {
        "frictionless_validate" => {
            frictionless_validate_invocation(&FrictionlessValidateConfig::parse(with)?, dir)
        }
        "splink" => {
            let cfg = SplinkConfig::parse(with)?;
            cfg.validate()?;
            splink_invocation(&cfg, dir)
        }
        "ydf" => {
            let cfg = YdfConfig::parse(with)?;
            cfg.validate()?;
            ydf_invocation(&cfg, dir)
        }
        "statsforecast" => {
            let cfg = StatsforecastConfig::parse(with)?;
            cfg.validate()?;
            statsforecast_invocation(&cfg, dir)
        }
        "ydf_analyze" => ydf_analyze::invocation(&ydf_analyze::YdfAnalyzeConfig::parse(with)?, dir),
        "ydf_apply" => ydf_apply::invocation(&ydf_apply::YdfApplyConfig::parse(with)?, dir),
        "surprise" => {
            let cfg = SurpriseConfig::parse(with)?;
            cfg.validate()?;
            surprise_invocation(&cfg, dir)
        }
        "hmmlearn" => {
            let cfg = hmmlearn::HmmlearnConfig::parse(with)?;
            cfg.validate()?;
            hmmlearn::invocation(&cfg, dir)
        }
        "highs" => {
            let cfg = highs::HighsConfig::parse(with)?;
            cfg.validate()?;
            highs::invocation(&cfg, dir)
        }
        "sklearn_mlp" => sklearn_mlp::invocation(&sklearn_mlp::SklearnMlpConfig::parse(with)?, dir),
        "rules" => rules::invocation(&rules::RulesConfig::parse(with)?, dir),
        "dlt" => {
            let cfg = DltConfig::parse(with)?;
            let auth_file = cfg.auth.as_ref().map(|_| dir.join("probe_auth.json"));
            dlt_invocation(&cfg, dir, auth_file.as_deref())
        }
        "umap_project" => {
            let cfg = UmapProjectConfig::parse(with)?;
            cfg.validate()?;
            umap_project_invocation(&cfg, dir)
        }
        "find_topics" => {
            let cfg = FindTopicsConfig::parse(with)?;
            cfg.validate()?;
            find_topics_invocation(&cfg, dir)
        }
        other => panic!("`{other}` is not a frozen-script operator"),
    }
}

/// One `add_argument(...)` call in a Python source.
#[derive(Debug)]
struct ScriptOption {
    flags: Vec<String>,
    required: bool,
    type_name: Option<String>,
    action: Option<String>,
    /// The text of its `default=`, as written.
    default: Option<String>,
    /// Its `dest=`, when it names one.
    dest: Option<String>,
}

/// Every `add_argument(...)` call in a Python source, found past comments and
/// string literals, so a call that is only mentioned is not read as one.
fn script_options(source: &str) -> Vec<ScriptOption> {
    let s = source.as_bytes();
    let mut options = Vec::new();
    let mut i = 0;
    while i < s.len() {
        match s[i] {
            b'#' => i = skip_comment(s, i),
            b'"' | b'\'' => i = skip_string(s, i),
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < s.len() && (s[i].is_ascii_alphanumeric() || s[i] == b'_') {
                    i += 1;
                }
                let mut open = i;
                while open < s.len() && s[open].is_ascii_whitespace() {
                    open += 1;
                }
                if &source[start..i] == "add_argument" && s.get(open) == Some(&b'(') {
                    let (arguments, end) = call_arguments(source, open);
                    options.push(script_option(&arguments));
                    i = end;
                }
            }
            _ => i += 1,
        }
    }
    options
}

fn skip_comment(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i] != b'\n' {
        i += 1;
    }
    i
}

/// The index just past the string literal whose opening quote is at `i`.
fn skip_string(s: &[u8], i: usize) -> usize {
    let quote = s[i];
    let triple = s.get(i..i + 3) == Some(&[quote; 3][..]);
    let mut j = if triple { i + 3 } else { i + 1 };
    while j < s.len() {
        if s[j] == b'\\' {
            j += 2;
        } else if triple && s.get(j..j + 3) == Some(&[quote; 3][..]) {
            return j + 3;
        } else if !triple && s[j] == quote {
            return j + 1;
        } else {
            j += 1;
        }
    }
    s.len()
}

/// The top-level arguments of the call whose `(` is at `open`, and the index just
/// past its `)`.
fn call_arguments(source: &str, open: usize) -> (Vec<&str>, usize) {
    let s = source.as_bytes();
    let mut arguments = Vec::new();
    let mut depth = 0;
    let mut start = open + 1;
    let mut i = open + 1;
    while i < s.len() {
        match s[i] {
            b'#' => i = skip_comment(s, i),
            b'"' | b'\'' => i = skip_string(s, i),
            b'(' | b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b')' if depth == 0 => {
                arguments.push(source[start..i].trim());
                arguments.retain(|a| !a.is_empty());
                return (arguments, i + 1);
            }
            b')' | b']' | b'}' => {
                depth -= 1;
                i += 1;
            }
            b',' if depth == 0 => {
                arguments.push(source[start..i].trim());
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    panic!("an add_argument call at byte {open} never closes")
}

fn script_option(arguments: &[&str]) -> ScriptOption {
    let mut option = ScriptOption {
        flags: Vec::new(),
        required: false,
        type_name: None,
        action: None,
        default: None,
        dest: None,
    };
    for argument in arguments {
        let keyword = argument.find('=').filter(|&at| {
            let name = argument[..at].trim();
            !name.is_empty()
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                && !argument[at + 1..].starts_with('=')
        });
        match keyword {
            None => option
                .flags
                .push(string_literal(argument).unwrap_or_else(|| argument.to_string())),
            Some(at) => {
                let value = argument[at + 1..].trim();
                match argument[..at].trim() {
                    "required" => option.required = value == "True",
                    "type" => option.type_name = Some(value.to_string()),
                    "action" => option.action = string_literal(value),
                    "default" => option.default = Some(value.to_string()),
                    "dest" => option.dest = string_literal(value),
                    _ => {}
                }
            }
        }
    }
    option
}

fn string_literal(text: &str) -> Option<String> {
    let text = text
        .trim()
        .trim_start_matches(|c: char| "rRbBuUfF".contains(c));
    ["\"\"\"", "'''", "\"", "'"].iter().find_map(|quote| {
        text.strip_prefix(quote)
            .and_then(|t| t.strip_suffix(quote))
            .map(String::from)
    })
}

/// The schema type an option's values arrive as, and its items' type for an
/// option that collects a list.
fn argparse_schema_type(
    option: &ScriptOption,
) -> std::result::Result<(&'static str, Option<&'static str>), String> {
    let scalar = match option.type_name.as_deref() {
        None | Some("str") => "string",
        Some("int") => "integer",
        Some("float") => "number",
        Some(other) => return Err(format!("argparse type `{other}`")),
    };
    match option.action.as_deref() {
        None | Some("store") => Ok((scalar, None)),
        Some("append") | Some("extend") => Ok(("array", Some(scalar))),
        Some("store_true") | Some("store_false") => Ok(("boolean", None)),
        Some(other) => Err(format!("argparse action `{other}`")),
    }
}

/// The strings a key's probe value reaches the argv as.
fn rendered(value: &Json) -> Vec<String> {
    match value {
        Json::String(s) => vec![s.clone()],
        Json::Number(n) => vec![n.to_string()],
        Json::Bool(b) => vec![b.to_string()],
        Json::Array(items) => items.iter().flat_map(rendered).collect(),
        Json::Object(fields) => fields.values().flat_map(rendered).collect(),
        _ => Vec::new(),
    }
}

/// Whether an argv value carries a probe: as given, or as a path under the
/// protocol directory.
fn carries(argument: &str, probe: &str) -> bool {
    // `ROLE=PATH` carries the role and the path it joins.
    let part_carries = |a: &str| a == probe || Path::new(a).ends_with(probe);
    part_carries(argument)
        || argument
            .split_once('=')
            .is_some_and(|(left, right)| part_carries(left) || part_carries(right))
}

/// A frozen-script operator's step, built as far as the argv its `run` hands `uv`:
/// the source of the script that argv names, and each option the argv passes with
/// every value that follows it.
struct ScriptCall {
    source: String,
    passed: BTreeMap<String, Vec<String>>,
}

fn script_call(op: &str, with: &Json) -> std::result::Result<ScriptCall, String> {
    let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
    let dir = tempfile::tempdir().unwrap();
    let argv = script_invocation(op, &with, dir.path())
        .map_err(|e| format!("the manifest is refused: {e}"))?;
    let [run, script_flag, script, tail @ ..] = argv.as_slice() else {
        return Err(format!("the argv is too short to name a script: {argv:?}"));
    };
    if (run.as_str(), script_flag.as_str()) != ("run", "--script") {
        return Err(format!("the argv does not run a script: {argv:?}"));
    }
    let source = std::fs::read_to_string(script)
        .unwrap_or_else(|e| panic!("{op}: reading the script the argv names, {script}: {e}"));
    let mut passed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut current = None;
    for argument in tail {
        if argument.starts_with("--") {
            // `--flag=value` carries its one value with it.
            let (flag, value) = match argument.split_once('=') {
                Some((flag, value)) => (flag, Some(value.to_string())),
                None => (argument.as_str(), None),
            };
            passed.entry(flag.to_string()).or_default().extend(value);
            current = Some(flag);
        } else if let Some(option) = current {
            passed.get_mut(option).unwrap().push(argument.clone());
        } else {
            return Err(format!("the argv passes {argument:?} ahead of any option"));
        }
    }
    Ok(ScriptCall { source, passed })
}

/// The manifests that together carry every key of `schema`. One manifest of every
/// key, unless the schema names keys a manifest may not set together
/// (`x-at-most-one-of`): then each such key gets a manifest of its own, the others
/// left out.
fn manifests_covering_every_key(schema: &Json) -> Vec<Json> {
    let first = probe("", schema);
    let mut manifests = vec![first.clone()];
    let exclusive: Vec<&str> = schema["x-at-most-one-of"]
        .as_array()
        .map(|keys| keys.iter().filter_map(Json::as_str).collect())
        .unwrap_or_default();
    for other in exclusive.iter().skip(1) {
        let mut manifest = first.clone();
        manifest
            .as_object_mut()
            .unwrap()
            .remove(*exclusive.first().unwrap());
        let mut taken: BTreeSet<i64> = manifest
            .as_object()
            .unwrap()
            .values()
            .flat_map(|v| match v {
                Json::Array(items) => items.iter().filter_map(Json::as_i64).collect(),
                other => other.as_i64().into_iter().collect::<Vec<_>>(),
            })
            .collect();
        let mut value = probe(other, &schema["properties"][*other]);
        if let Some(mut n) = value.as_i64() {
            while !taken.insert(n) {
                n += 1;
            }
            value = json!(n);
        }
        manifest[*other] = value;
        manifests.push(manifest);
    }
    manifests
}

/// A key a frozen script's options are read against.
struct ScriptKey<'s> {
    /// The key, dotted when it is inside an object (`expect_total.path`).
    name: String,
    schema: &'s Json,
    /// Whether the object holding it requires it.
    required_here: bool,
    /// Whether every step's `with:` holds it: required at every level.
    required: bool,
}

/// The keys a frozen script's options are read against: each top-level key, and in
/// place of a key whose value is an object of named keys (`dlt`'s `expect_total`,
/// which reaches the script as one option per key), each of its keys, dotted.
fn script_keys(schema: &Json) -> Vec<ScriptKey<'_>> {
    let top = required(schema);
    let mut keys = Vec::new();
    for (key, prop) in properties(schema) {
        if prop.get("properties").is_some() {
            let inner = required(prop);
            for (k, p) in properties(prop) {
                keys.push(ScriptKey {
                    name: joined(key, k),
                    schema: p,
                    required_here: inner.contains(k),
                    required: top.contains(key) && inner.contains(k),
                });
            }
        } else {
            keys.push(ScriptKey {
                name: key.clone(),
                schema: prop,
                required_here: top.contains(key),
                required: top.contains(key),
            });
        }
    }
    keys
}

/// The value at a dotted key of `with`, if `with` holds it.
fn value_at_key<'w>(with: &'w Json, key: &str) -> Option<&'w Json> {
    with.pointer(&format!("/{}", key.replace('.', "/")))
}

/// Which option each schema key reaches in `call`, the step built from `full`, by
/// option: the one whose values carry the key's probe value, or, for an object
/// passed whole, the one whose single value is that object as JSON (`dlt`'s
/// `source` as `--source-json`). A key is found by the value it carries, so a flag
/// that carries none would need this extended; no key reaches one. The faults name
/// each key that cannot be found.
fn options_keys_reach(
    schema: &Json,
    full: &Json,
    call: &ScriptCall,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut key_of = BTreeMap::new();
    let mut faults = Vec::new();
    let mut seen = BTreeSet::new();
    for ScriptKey { name: key, .. } in script_keys(schema) {
        // A key the manifest leaves out (one of `x-at-most-one-of`'s others) reaches
        // nothing in this call; another call carries it.
        let Some(value) = value_at_key(full, &key) else {
            continue;
        };
        // `dlt`'s `auth` intentionally never puts its fields or resolved secrets in argv;
        // it hands the script a mode-0600 file via `--auth-file`.
        if key == "auth" && call.passed.contains_key("--auth-file") {
            key_of.insert("--auth-file".to_string(), key.clone());
            continue;
        }
        let values = rendered(value);
        if values.is_empty() || !values.iter().all(|v| seen.insert(v.clone())) {
            faults.push(format!(
                "`{key}`'s probe value {value} cannot be told apart in the argv"
            ));
            continue;
        }
        let as_json = |given: &[String]| {
            value.is_object()
                && matches!(given, [one] if serde_json::from_str::<Json>(one).ok().as_ref() == Some(value))
        };
        let reached = call.passed.iter().find(|(_, given)| {
            values.iter().all(|v| given.iter().any(|a| carries(a, v))) || as_json(given)
        });
        match reached {
            Some((option, _)) => {
                key_of.insert(option.clone(), key.clone());
            }
            None => faults.push(format!(
                "the schema's `{key}` reaches the script as no option — a manifest setting it \
                 to {value} passes {:?}",
                call.passed
            )),
        }
    }
    (key_of, faults)
}

/// The value an option takes when the argv leaves it out, as JSON, `null` for none:
/// its `default=`, or argparse's own without one — `False` for `store_true`, `True`
/// for `store_false`. `Err` names a `default=` this reader cannot evaluate.
fn script_default(option: &ScriptOption, source: &str) -> std::result::Result<Json, String> {
    match option.default.as_deref() {
        Some(text) => python_value(text, source, 0),
        None => Ok(match option.action.as_deref() {
            Some("store_true") => json!(false),
            Some("store_false") => json!(true),
            _ => Json::Null,
        }),
    }
}

/// A Python literal as JSON — `None`, `True`, `False`, a number or a string — or a
/// name `source` assigns once at module level, read through to the literal it holds.
fn python_value(text: &str, source: &str, depth: usize) -> std::result::Result<Json, String> {
    let text = text.trim();
    match text {
        "None" => return Ok(Json::Null),
        "True" => return Ok(json!(true)),
        "False" => return Ok(json!(false)),
        _ => {}
    }
    if let Some(literal) = string_literal(text) {
        return Ok(Json::String(literal));
    }
    if let Ok(number) = serde_json::from_str::<serde_json::Number>(&text.replace('_', "")) {
        return Ok(Json::Number(number));
    }
    let is_name = text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !is_name || depth > 8 {
        return Err(format!(
            "`{text}` is not a literal or a name this check can read"
        ));
    }
    let assigned: Vec<&str> = source
        .lines()
        .filter_map(|line| module_assignment(line, text))
        .collect();
    match assigned.as_slice() {
        [value] => python_value(value, source, depth + 1),
        [] => Err(format!(
            "the script assigns `{text}` nowhere at module level"
        )),
        _ => Err(format!(
            "the script assigns `{text}` {} times at module level",
            assigned.len()
        )),
    }
}

/// The value `line` assigns to `name` at module level — at column 0, annotated or
/// not — less any trailing comment.
fn module_assignment<'s>(line: &'s str, name: &str) -> Option<&'s str> {
    let rest = line.strip_prefix(name)?.trim_start();
    let rest = match rest.strip_prefix(':') {
        Some(annotated) => &annotated[annotated.find('=')?..],
        None => rest,
    };
    let value = rest.strip_prefix('=').filter(|v| !v.starts_with('='))?;
    let s = value.as_bytes();
    let mut i = 0;
    while i < s.len() && s[i] != b'#' {
        i = if s[i] == b'"' || s[i] == b'\'' {
            skip_string(s, i)
        } else {
            i + 1
        };
    }
    Some(value[..i].trim())
}

/// The value an option takes from the argv, as JSON of its argparse type.
fn argv_value(option: Option<&ScriptOption>, values: &[String]) -> Json {
    let scalar = |v: &String| match option.and_then(|o| o.type_name.as_deref()) {
        Some("int") | Some("float") => serde_json::from_str(v).unwrap_or(json!(v)),
        _ => json!(v),
    };
    match values {
        [] => json!(true),
        [one] => scalar(one),
        many => many.iter().map(scalar).collect(),
    }
}

/// The attribute an option's parsed value is held under: its `dest=`, or else its
/// first long flag less the leading `--`, with each `-` turned to `_`.
fn option_dest(option: &ScriptOption) -> Option<String> {
    option.dest.clone().or_else(|| {
        option
            .flags
            .iter()
            .find_map(|flag| flag.strip_prefix("--"))
            .map(|flag| flag.replace('-', "_"))
    })
}

/// `source` with each comment and string literal blanked to spaces, its newlines
/// kept, so an offset into it is the same offset into `source`.
fn code_only(source: &str) -> String {
    let s = source.as_bytes();
    let mut out = s.to_vec();
    let mut i = 0;
    while i < s.len() {
        let end = match s[i] {
            b'#' => skip_comment(s, i),
            b'"' | b'\'' => skip_string(s, i),
            _ => {
                i += 1;
                continue;
            }
        };
        for byte in &mut out[i..end] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
        i = end;
    }
    String::from_utf8(out).expect("blanking whole literals and comments keeps UTF-8")
}

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Where the word `word` starts in `text`, each time it stands alone.
fn word_at(text: &str, word: &str) -> Vec<usize> {
    let s = text.as_bytes();
    text.match_indices(word)
        .map(|(at, _)| at)
        .filter(|&at| {
            (at == 0 || !is_ident(s[at - 1]))
                && s.get(at + word.len()).is_none_or(|&b| !is_ident(b))
        })
        .collect()
}

/// The end of the operand that starts at `from` in `code`, before `limit`: the
/// first `,`, `:` or closing bracket outside the brackets it opens, or a following
/// `if`, `else`, `and` or `or`. Line breaks inside a logical line are spaces.
fn operand_end(code: &str, from: usize, limit: usize) -> usize {
    let s = code.as_bytes();
    let mut depth = 0;
    let mut i = from;
    while i < limit {
        match s[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return i,
            b')' | b']' | b'}' => depth -= 1,
            b',' | b':' if depth == 0 => return i,
            b if depth == 0 && is_ident(b) && (i == 0 || !is_ident(s[i - 1])) => {
                let len = s[i..].iter().take_while(|&&b| is_ident(b)).count();
                if ["if", "else", "and", "or"].contains(&&code[i..i + len]) {
                    return i;
                }
                i += len;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    limit
}

/// Each logical line of `code` as a span: one ends at a line break outside
/// brackets that no `\` continues.
fn logical_lines(code: &str) -> Vec<(usize, usize)> {
    let s = code.as_bytes();
    let (mut lines, mut start, mut depth) = (Vec::new(), 0, 0i32);
    for (i, &b) in s.iter().enumerate() {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = (depth - 1).max(0),
            b'\n' if depth == 0 && (i == 0 || s[i - 1] != b'\\') => {
                lines.push((start, i));
                start = i + 1;
            }
            _ => {}
        }
    }
    lines.push((start, s.len()));
    lines
}

/// The offset of the first `:` in `text` outside brackets.
fn top_level_colon(text: &str) -> Option<usize> {
    let mut depth = 0;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b':' if depth == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

/// The names a script binds to the namespace `parse_args` returns: each name
/// assigned from a call of a function whose name ends in `parse_args`, so a helper
/// such as `_parse_args(argv)` that returns the namespace counts.
fn parsed_namespaces(code: &str) -> Vec<String> {
    let assignment = regex::Regex::new(
        r"(?m)^[ \t]*([A-Za-z_][A-Za-z0-9_]*)[ \t]*(?::[^=\n]*)?=[ \t]*[A-Za-z0-9_.]*parse_args[ \t]*\(",
    )
    .expect("the pattern compiles");
    let mut names: Vec<String> = assignment
        .captures_iter(code)
        .map(|c| c[1].to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

/// One place a script's body reads an option's parsed value.
#[derive(Debug, PartialEq)]
enum ParsedRead {
    /// The value as parsed.
    AsParsed,
    /// `ns.dest or <fallback>`: the fallback, whenever the parsed value is falsy.
    Or(String),
    /// `<present> if ns.dest else <absent>` (`when_falsy`), or
    /// `<present> if ns.dest is not None else <absent>`: `absent` when the parsed
    /// value is falsy, or `None`.
    Conditional { absent: String, when_falsy: bool },
    /// A read whose value when the option is absent this check cannot work out,
    /// with the line that makes it.
    Unread(String),
}

/// Each place `source`'s body reads the parsed value held as `dest`, past comments
/// and strings, and through a name the value is bound to (`delay =
/// args.page_delay_seconds`) within that name's block. A fallback is any read that
/// takes a value of its own where the parsed one is absent or falsy: `or`, a
/// conditional expression, or an `if` that branches on it, with an `else`, or on
/// the value being absent. Those this check cannot place are faults: an `if` that
/// branches on it, an assignment to it or its name, the namespace read by name
/// (`getattr`, `setattr`, `vars`) or handed whole to other code, and a
/// `set_defaults` call. A read in any other form is a read of the value as parsed.
fn parsed_reads(source: &str, dest: &str) -> Vec<ParsedRead> {
    let code = code_only(source);
    let lines = logical_lines(&code);
    let shown = |at: usize| {
        let (start, end) = lines[lines.partition_point(|&(_, end)| end < at)];
        source[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let mut reads = Vec::new();
    let namespaces = parsed_namespaces(&code);
    if namespaces.is_empty() {
        reads.push(ParsedRead::Unread(
            "the script binds no name to what parse_args returns".to_string(),
        ));
    }
    if let Some(&at) = word_at(&code, "set_defaults").first() {
        reads.push(ParsedRead::Unread(shown(at)));
    }
    // Reads are found across the whole script: a binding may sit in an `if` or `try`
    // block, or at module level under a `main()` that reads it.
    let by_name_call = regex::Regex::new(r"\b(?:getattr|setattr|delattr|vars)\s*\($")
        .expect("the pattern compiles");
    for ns in &namespaces {
        let by_name = regex::Regex::new(&format!(
            r"\b(?:getattr|setattr|delattr|vars)\s*\(\s*{}\b",
            regex::escape(ns)
        ))
        .expect("the pattern compiles");
        if let Some(found) = by_name.find(&code) {
            reads.push(ParsedRead::Unread(shown(found.start())));
        }
        // The namespace handed whole to other code, which may read any value. A
        // binding of it, a keyword argument, a `*args` parameter and a parameter
        // of a `def` that shares its name are not.
        for at in word_at(&code, ns) {
            let before = code[..at].trim_end();
            let after = code[at + ns.len()..].trim_start();
            let k = lines.partition_point(|&(_, end)| end < at);
            let statement = code[lines[k].0..lines[k].1].trim_start();
            let assigned = after.starts_with('=') && !after.starts_with("==");
            let binding = assigned && code[lines[k].0..at].trim().is_empty();
            let keyword = assigned && (before.ends_with('(') || before.ends_with(','));
            let parameter = before.ends_with('*')
                || ((statement.starts_with("def ") || statement.starts_with("async def "))
                    && at < lines[k].0 + code[lines[k].0..lines[k].1].rfind(')').unwrap_or(0));
            if !before.ends_with('.')
                && !after.starts_with('.')
                && !binding
                && !keyword
                && !parameter
                && !by_name_call.is_match(before)
            {
                reads.push(ParsedRead::Unread(shown(at)));
            }
        }
        let read = regex::Regex::new(&format!(
            r"\b{}[ \t]*\.[ \t]*{}\b",
            regex::escape(ns),
            regex::escape(dest)
        ))
        .expect("the pattern compiles");
        let found = read
            .find_iter(&code)
            .map(|m| (m.start(), m.end()))
            .collect();
        let read_text = format!("{ns}.{dest}");
        reads_at(&code, source, &lines, &read_text, found, 0, &mut reads);
    }
    reads
}

/// `text` less a trailing `#` comment, read past string literals.
fn without_comment(text: &str) -> &str {
    let s = text.as_bytes();
    let mut i = 0;
    while i < s.len() && s[i] != b'#' {
        i = if s[i] == b'"' || s[i] == b'\'' {
            skip_string(s, i)
        } else {
            i + 1
        };
    }
    text[..i.min(s.len())].trim_end()
}

/// Whether `between`, the code from the end of a read to a following `if`, keeps
/// the read inside that conditional's first branch: it never leaves for a bracket
/// the `if` is outside of, and has no `,` or `:` at the `if`'s own level.
fn in_first_branch(between: &str) -> bool {
    let mut depth = 0i32;
    let mut lowest = 0;
    let mut separated_at = Vec::new();
    for b in between.bytes() {
        match b {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                lowest = lowest.min(depth);
            }
            b',' | b':' => separated_at.push(depth),
            _ => {}
        }
    }
    depth == lowest && !separated_at.contains(&depth)
}

/// The logical line of the `def` whose body holds line `k`, if any.
fn enclosing_def(code: &str, lines: &[(usize, usize)], k: usize) -> Option<usize> {
    let mut level = indent(code, lines[k]);
    for j in (0..k).rev() {
        let text = code[lines[j].0..lines[j].1].trim_start();
        if text.is_empty() || indent(code, lines[j]) >= level {
            continue;
        }
        if text.starts_with("def ") || text.starts_with("async def ") {
            return Some(j);
        }
        level = indent(code, lines[j]);
    }
    None
}

/// The indent of the logical line `line`.
fn indent(code: &str, line: (usize, usize)) -> usize {
    code[line.0..line.1]
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count()
}

/// Each read in `found`, spans of `code` reading `read_text`, classified into
/// `reads`; a read that binds the value to a name is followed through that name.
fn reads_at(
    code: &str,
    source: &str,
    lines: &[(usize, usize)],
    read_text: &str,
    found: Vec<(usize, usize)>,
    depth: usize,
    reads: &mut Vec<ParsedRead>,
) {
    let squashed = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let assigns = regex::Regex::new(r"^(?:[-+*/%|&^@]|//|\*\*|<<|>>)?=(?:[^=]|$)")
        .expect("the pattern compiles");
    let alias = regex::Regex::new(&format!(
        r"^([A-Za-z_][A-Za-z0-9_]*) ?(?::[^=]*)?= ?{}$",
        regex::escape(read_text)
    ))
    .expect("the pattern compiles");
    for (start, end) in found {
        let k = lines.partition_point(|&(_, line_end)| line_end < start);
        let (ls, le) = lines[k];
        let line = &code[ls..le];
        let shown = squashed(&source[ls..le]);
        let after = code[end..le].trim_start_matches(|c: char| c.is_whitespace() || c == '\\');
        let after_at = le - after.len();
        if assigns.is_match(after) {
            let before = code[ls..start].trim_end();
            // A keyword argument named as the bound name is no read of it.
            if !(depth > 0 && (before.ends_with('(') || before.ends_with(','))) {
                reads.push(ParsedRead::Unread(shown));
            }
            continue;
        }
        if word_at(after, "or").first() == Some(&0) {
            let from = after_at + 2;
            let to = operand_end(code, from, le);
            reads.push(ParsedRead::Or(squashed(without_comment(&source[from..to]))));
            continue;
        }
        // The value bound to a name: follow the name through the function it is
        // bound in, or the rest of the module when it is bound at module level.
        if let Some(name) = alias.captures(&squashed(line)).map(|c| c[1].to_string()) {
            if depth >= 3 {
                reads.push(ParsedRead::Unread(shown));
                continue;
            }
            let scope_end = enclosing_def(code, lines, k).map_or(code.len(), |def| {
                let block = indent(code, lines[def]);
                lines[def + 1..]
                    .iter()
                    .find(|&&l| !code[l.0..l.1].trim().is_empty() && indent(code, l) <= block)
                    .map_or(code.len(), |l| l.0)
            });
            let named = word_at(&code[le..scope_end], &name)
                .into_iter()
                .map(|at| le + at)
                .filter(|&at| !code[..at].ends_with('.'))
                .map(|at| (at, at + name.len()))
                .collect();
            reads_at(code, source, lines, &name, named, depth + 1, reads);
            continue;
        }
        let statement = line.trim_start();
        let head = ["if ", "elif ", "while "]
            .iter()
            .find(|head| statement.starts_with(*head));
        let mut expression_from = ls;
        if let Some(head) = head {
            let test_from = le - statement.len() + head.len();
            let colon = top_level_colon(&code[test_from..le]).map(|c| test_from + c);
            if colon.is_none_or(|colon| start < colon) {
                let mut test = squashed(&code[test_from..colon.unwrap_or(le)]);
                while test.starts_with('(') && test.ends_with(')') {
                    test = test[1..test.len() - 1].trim().to_string();
                }
                let absent = [format!("{read_text} is None"), format!("not {read_text}")];
                let present = [read_text.to_string(), format!("{read_text} is not None")];
                let block = indent(code, (ls, le));
                let has_else = lines[k + 1..]
                    .iter()
                    .find(|&&l| !code[l.0..l.1].trim().is_empty() && indent(code, l) <= block)
                    .is_some_and(|&l| {
                        indent(code, l) == block && {
                            let next = code[l.0..l.1].trim_start();
                            word_at(next, "else").first() == Some(&0)
                                || word_at(next, "elif").first() == Some(&0)
                        }
                    });
                // A presence test whose body assigns from the value, after a default
                // was set before it, is an if/else in another spelling.
                let body_assigns = {
                    let from_value = regex::Regex::new(&format!(
                        r"^[A-Za-z_][A-Za-z0-9_.]* ?(?::[^=]*)?= ?[^=].*\b{}\b",
                        regex::escape(read_text)
                    ))
                    .expect("the pattern compiles");
                    let one_line = colon.map(|c| &code[c + 1..le]);
                    let body = lines[k + 1..]
                        .iter()
                        .take_while(|&&l| {
                            code[l.0..l.1].trim().is_empty() || indent(code, l) > block
                        })
                        .map(|&l| &code[l.0..l.1]);
                    one_line
                        .into_iter()
                        .chain(body)
                        .any(|text| from_value.is_match(&squashed(text)))
                };
                if absent.contains(&test) || (present.contains(&test) && (has_else || body_assigns))
                {
                    reads.push(ParsedRead::Unread(shown));
                } else {
                    reads.push(ParsedRead::AsParsed);
                }
                continue;
            }
            expression_from = colon.map_or(le, |c| c + 1);
        }
        let guards = |test: &str| {
            let test = squashed(test);
            if test == read_text {
                Some(true)
            } else if test == format!("{read_text} is not None") {
                Some(false)
            } else {
                None
            }
        };
        // A read in a conditional's test: its `else` is the value taken when absent.
        let if_before = word_at(&code[expression_from..start], "if").last().copied();
        let else_after = word_at(&code[end..le], "else").first().copied();
        if let (Some(if_at), Some(else_at)) = (if_before, else_after) {
            let from = end + else_at + 4;
            let to = operand_end(code, from, le);
            let absent = squashed(without_comment(&source[from..to]));
            match guards(&code[expression_from + if_at + 2..end + else_at]) {
                Some(when_falsy) => reads.push(ParsedRead::Conditional { absent, when_falsy }),
                None => reads.push(ParsedRead::Unread(shown)),
            }
            continue;
        }
        // A read in a conditional's first branch, guarded by a test of the value: the
        // read in the test stands for it.
        let if_after = word_at(&code[end..le], "if").first().map(|at| end + at);
        if let Some(if_at) = if_after {
            let else_at = word_at(&code[if_at..le], "else")
                .first()
                .map(|at| if_at + at);
            if in_first_branch(&code[end..if_at])
                && else_at.is_some_and(|else_at| guards(&code[if_at + 2..else_at]).is_some())
            {
                continue;
            }
        }
        reads.push(ParsedRead::AsParsed);
    }
}

/// Whether Python reads `value` as false.
fn python_falsy(value: &Json) -> bool {
    match value {
        Json::Null => true,
        Json::Bool(b) => !b,
        Json::Number(n) => n.as_f64() == Some(0.0),
        Json::String(s) => s.is_empty(),
        Json::Array(items) => items.is_empty(),
        Json::Object(fields) => fields.is_empty(),
    }
}

/// The value `read` takes where the option's parsed value is `parsed`, and how;
/// `Err` says why it cannot be worked out.
fn value_read(
    read: &ParsedRead,
    parsed: &Json,
    source: &str,
) -> std::result::Result<Option<(Json, String)>, String> {
    let fallback = |text: &str, how: String| {
        python_value(text, source, 0)
            .map(|value| Some((value, how)))
            .map_err(|e| format!("its fallback {text} cannot be read: {e}"))
    };
    match read {
        ParsedRead::AsParsed => Ok(None),
        ParsedRead::Or(text) if python_falsy(parsed) => {
            fallback(text, format!("the script's `or {text}`"))
        }
        ParsedRead::Conditional { absent, when_falsy }
            if (*when_falsy && python_falsy(parsed)) || parsed.is_null() =>
        {
            fallback(absent, format!("the script's `else {absent}`"))
        }
        ParsedRead::Or(_) | ParsedRead::Conditional { .. } => Ok(None),
        ParsedRead::Unread(line) => Err(format!(
            "the script reads it in `{line}`, which takes a value this check cannot work out"
        )),
    }
}

/// A fallback a script's body takes for an absent value is read as the value the
/// step takes, and a read whose value cannot be worked out is named.
#[test]
fn parsed_reads_find_each_fallback_a_script_body_takes() {
    let source = r#"
SAMPLE = 5
def _parse_args(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--sample", type=int, default=0)
    return p.parse_args(argv)

def main(argv=None):
    a = _parse_args(argv)
    # a.sample or 9 in a comment is no read
    print("a.sample or 9 in a string is no read")
    run(a.sample or 5)  # a trailing comment
    run(a.sample or SAMPLE, a.other or 7)
    fit = Path(a.sample) if a.sample else None
    fit = Path(a.sample) if a.sample is not None else 3
    fit = 1 if a.sample > 2 else 2
    if a.sample is None:
        a.sample = 5
    if a.sample:
        pass
    if (not a.sample): n = 5
    if a.sample is not None:
        n = a.sample
    else:
        n = 5
    wrapped = (
        a.sample
        or 6
    )
    held = (
        Path(a.sample)
        if a.sample
        else 4
    )
    size = a.sample
    run(size, size=1)
    if size > 3:
        pass
    total = size or 8
    named = a.sample or "a#b"  # a comment
    named = a.sample if a.sample else r"c"
    run(a.sample, Path(a.sample) if a.sample is not None else 9)
    getattr(a, "sample", 5)
    helper(a)
    m = 5
    if a.sample:
        m = a.sample
    try:
        kept = a.sample
    finally:
        pass
    total = kept or 11

def later(*a, **kwargs):
    return a

if __name__ == "__main__":
    if sys.argv:
        a = _parse_args(None)
    else:
        a = _parse_args([])
    run(a.sample or 12)
"#;
    assert_eq!(
        parsed_reads(source, "sample"),
        [
            ParsedRead::Unread(r#"getattr(a, "sample", 5)"#.to_string()),
            ParsedRead::Unread("helper(a)".to_string()),
            // Another function's parameter that shares the name fails closed.
            ParsedRead::Unread("return a".to_string()),
            ParsedRead::Or("5".to_string()),
            ParsedRead::Or("SAMPLE".to_string()),
            ParsedRead::Conditional {
                absent: "None".to_string(),
                when_falsy: true
            },
            ParsedRead::Conditional {
                absent: "3".to_string(),
                when_falsy: false
            },
            ParsedRead::Unread("fit = 1 if a.sample > 2 else 2".to_string()),
            ParsedRead::Unread("if a.sample is None:".to_string()),
            ParsedRead::Unread("a.sample = 5".to_string()),
            ParsedRead::AsParsed,
            ParsedRead::Unread("if (not a.sample): n = 5".to_string()),
            ParsedRead::Unread("if a.sample is not None:".to_string()),
            // `n`, bound to the value, is set again in the `else`.
            ParsedRead::Unread("n = 5".to_string()),
            ParsedRead::Or("6".to_string()),
            ParsedRead::Conditional {
                absent: "4".to_string(),
                when_falsy: true
            },
            ParsedRead::AsParsed,
            ParsedRead::AsParsed,
            ParsedRead::Or("8".to_string()),
            ParsedRead::Or(r#""a#b""#.to_string()),
            ParsedRead::Conditional {
                absent: r#"r"c""#.to_string(),
                when_falsy: true
            },
            ParsedRead::AsParsed,
            ParsedRead::Conditional {
                absent: "9".to_string(),
                when_falsy: false
            },
            ParsedRead::Unread("if a.sample:".to_string()),
            ParsedRead::Or("11".to_string()),
            ParsedRead::Or("12".to_string()),
        ]
    );
    // A step that leaves `sample` out parses 0, which `a.sample or 5` turns to 5.
    let taken = |read: &ParsedRead, parsed: Json| {
        value_read(read, &parsed, source).map(|v| v.map(|(value, _)| value))
    };
    assert_eq!(
        taken(&ParsedRead::Or("5".into()), json!(0)),
        Ok(Some(json!(5)))
    );
    assert_eq!(
        taken(&ParsedRead::Or("SAMPLE".into()), json!(0)),
        Ok(Some(json!(5)))
    );
    assert_eq!(taken(&ParsedRead::Or("5".into()), json!(2)), Ok(None));
    let none_on_falsy = ParsedRead::Conditional {
        absent: "None".into(),
        when_falsy: true,
    };
    assert_eq!(taken(&none_on_falsy, json!("")), Ok(Some(Json::Null)));
    let three_on_none = ParsedRead::Conditional {
        absent: "3".into(),
        when_falsy: false,
    };
    assert_eq!(taken(&three_on_none, json!(0)), Ok(None));
    assert_eq!(taken(&three_on_none, Json::Null), Ok(Some(json!(3))));
    assert!(taken(&ParsedRead::Or("compute()".into()), json!(0)).is_err());
    assert!(taken(&ParsedRead::Unread("a.sample = 5".into()), json!(0)).is_err());
}

/// `add_argument` calls are read past comments and strings: a call that is only
/// mentioned is not an option.
#[test]
fn script_options_reads_calls_not_mentions() {
    let source = r#"
"""Mentions ap.add_argument("--in-docstring") in prose."""
# ap.add_argument("--commented-out")
HELP = 'ap.add_argument("--in-a-string")'
ap.add_argument("--real", required=True, type=int, help="a (parenthesised) note, with commas")
ap.add_argument(
    "--listed",
    action="append",
    help=("two " "parts"),
)
"#;
    let options = script_options(source);
    let flags: Vec<&str> = options.iter().map(|o| o.flags[0].as_str()).collect();
    assert_eq!(flags, ["--real", "--listed"]);
    assert!(options[0].required && options[0].type_name.as_deref() == Some("int"));
    assert_eq!(options[1].action.as_deref(), Some("append"));
}

/// Each frozen script reads the options its operator's schema reaches, and no
/// other: every option the script declares is reached by a key, or is on
/// [`OPTIONS_ARC_NEVER_PASSES`]; every key reaches the script as an option in the
/// argv `run` builds; an option the script marks `required=True` comes from a key
/// the schema requires; and an option's argparse type is its key's schema type.
///
/// The options are read from the script file the argv names, which is the one `uv`
/// runs. A key is matched to its option by where its probe value lands in that
/// argv, so a key renamed on its way to the script (`columns` reaches
/// `umap_project.py` as one `--column` per entry) needs no table here. A key is
/// found by the value it carries, so a flag that carries none would need this
/// check extended; no key reaches one.
#[test]
fn every_frozen_scripts_options_agree_with_its_operators_schema() {
    let catalogue = catalog_names();
    let mut faults = Vec::new();
    for (op, flag, _) in OPTIONS_ARC_NEVER_PASSES {
        if !SCRIPT_OPERATORS.contains(op) {
            faults.push(format!("the list of options arc never passes names {op}'s {flag}, and {op} runs no frozen script"));
        }
    }
    for op in SCRIPT_OPERATORS {
        assert!(catalogue.contains(&op), "`{op}` is not in the catalogue");
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let keys = script_keys(&schema);
        let manifests = manifests_covering_every_key(&schema);
        let mut passed: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut key_of = BTreeMap::new();
        let mut source = String::new();
        for full in &manifests {
            let call = match script_call(op, full) {
                Ok(call) => call,
                Err(e) => {
                    faults.push(format!("{op}, from a manifest of every schema key: {e}"));
                    continue;
                }
            };
            let (reached, unreached) = options_keys_reach(&schema, full, &call);
            faults.extend(unreached.into_iter().map(|f| format!("{op}: {f}")));
            key_of.extend(reached);
            passed.extend(call.passed);
            source = call.source;
        }
        if source.is_empty() {
            continue;
        }
        let (source, passed) = (&source, &passed);

        let never: BTreeSet<&str> = OPTIONS_ARC_NEVER_PASSES
            .iter()
            .filter(|(o, _, _)| *o == op)
            .map(|(_, flag, _)| *flag)
            .collect();
        let declared = script_options(source);
        for option in &declared {
            let name = option.flags.join("/");
            let passed_as = option
                .flags
                .iter()
                .find(|f| passed.contains_key(f.as_str()));
            let Some(flag) = passed_as else {
                if !option.flags.iter().any(|f| never.contains(f.as_str())) {
                    faults.push(format!(
                        "{op}: the script reads {name}, which no schema key reaches and which \
                         is not on the list of options arc never passes"
                    ));
                }
                continue;
            };
            if never.contains(flag.as_str()) {
                faults.push(format!(
                    "{op}: {flag} is on the list of options arc never passes, but arc passes it"
                ));
            }
            let Some(key) = key_of.get(flag.as_str()) else {
                continue;
            };
            let key = keys
                .iter()
                .find(|k| k.name == *key)
                .expect("an option is reached from a script key");
            let (prop, key) = (key.schema, &key.name);
            if option.required && !keys.iter().any(|k| k.name == *key && k.required) {
                faults.push(format!(
                    "{op}: the script marks {flag} required=True, but the schema does not require `{key}`"
                ));
            }
            let schema_type = (prop["type"].as_str(), prop["items"]["type"].as_str());
            match argparse_schema_type(option) {
                Ok((t, items)) if (Some(t), items) == schema_type => {}
                // An object per item reaches the script folded into one string
                // (`inputs`' role and path as `--input ROLE=PATH`).
                Ok(("array", Some("string")))
                    if schema_type == (Some("array"), Some("object")) => {}
                // An object of no named keys reaches the script whole, as one JSON
                // string (`dlt`'s `source` as `--source-json`).
                Ok(("string", None)) if schema_type == (Some("object"), None) => {}
                Ok((t, items)) => faults.push(format!(
                    "{op}: the script reads {flag} as {t}{}, but the schema types `{key}` as {}{}",
                    items.map(|i| format!(" of {i}")).unwrap_or_default(),
                    schema_type.0.unwrap_or("nothing"),
                    schema_type.1.map(|i| format!(" of {i}")).unwrap_or_default(),
                )),
                Err(what) => faults.push(format!(
                    "{op}: the script reads {flag} with {what}, which this check cannot match to a schema type"
                )),
            }
        }
        for flag in passed.keys() {
            if !declared.iter().any(|o| o.flags.iter().any(|f| f == flag)) {
                faults.push(format!(
                    "{op}: arc passes {flag}, which the script does not declare"
                ));
            }
        }
        for flag in &never {
            if !declared.iter().any(|o| o.flags.iter().any(|f| f == flag)) {
                faults.push(format!(
                    "{op}: the list of options arc never passes names {flag}, which the script does not declare"
                ));
            }
        }
    }
    fail_on(
        &faults,
        "a frozen script and its operator's schema disagree",
    );
}

/// A `default=` is read through the name it gives to the literal that name is
/// assigned at module level, past a comment; a name assigned twice, or nowhere, is
/// not read.
#[test]
fn script_defaults_are_read_through_module_names() {
    let source = r#"
LIMIT = 15  # the fallback
RATE: float = 0.1
AGENT = "a (b; c)"
TWICE = 1
TWICE = 2
ap.add_argument("--limit", type=int, default=LIMIT)
ap.add_argument("--rate", type=float, default=RATE)
ap.add_argument("--agent", default=AGENT)
ap.add_argument("--size", type=int, default=200)
ap.add_argument("--flag", action="store_true")
ap.add_argument("--given")
ap.add_argument("--twice", default=TWICE)
ap.add_argument("--nowhere", default=NOWHERE)
"#;
    let read: Vec<std::result::Result<Json, String>> = script_options(source)
        .iter()
        .map(|option| script_default(option, source))
        .collect();
    assert_eq!(
        read[..6],
        [
            Ok(json!(15)),
            Ok(json!(0.1)),
            Ok(json!("a (b; c)")),
            Ok(json!(200)),
            Ok(json!(false)),
            Ok(Json::Null),
        ]
    );
    assert!(
        read[6].as_ref().is_err_and(|e| e.contains("2 times")),
        "{:?}",
        read[6]
    );
    assert!(
        read[7].as_ref().is_err_and(|e| e.contains("nowhere")),
        "{:?}",
        read[7]
    );
}

/// Each value a frozen-script operator's step takes when its key is left out is the
/// `default` its schema states for the key, and a key whose step takes none states
/// none. Each optional key is left out in turn, from a manifest of every other key,
/// and again with every optional key left out at once, from a manifest of the
/// required keys. What the step takes is read where it is decided: the value the argv
/// passes for the key's option, or else the script's own default for that option,
/// read through a module-level name when the `default=` gives one; and then each
/// place the script's body reads the parsed value, where a fallback such as
/// `a.sample or 5` or `x if a.fit else None` takes a value of its own. A read whose
/// value this check cannot work out (an `if` that branches on the value being
/// absent, an assignment to it, a read of the namespace by name) is a fault. A
/// required key is always set, so a `default` stated for one is a fault as well. A
/// key inside an object of named keys (`expect_total.tolerance`) is left out with
/// the object kept, since its default is the one a step setting the object takes.
#[test]
fn every_default_a_frozen_script_takes_is_the_default_its_schema_states() {
    let mut faults = Vec::new();
    for op in SCRIPT_OPERATORS {
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let schema_required = required(&schema);
        let full = probe("", &schema);
        let required_only: Json = full
            .as_object()
            .expect("a probe of a schema object is an object")
            .iter()
            .filter_map(|(key, value)| {
                let prop = &schema["properties"][key];
                if prop.get("properties").is_some() {
                    let inner = required(prop);
                    let held: serde_json::Map<_, _> = value
                        .as_object()
                        .expect("a probe of a schema object is an object")
                        .iter()
                        .filter(|(k, _)| inner.contains(*k))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    Some((key.clone(), held.into()))
                } else {
                    schema_required
                        .contains(key)
                        .then(|| (key.clone(), value.clone()))
                }
            })
            .collect::<serde_json::Map<_, _>>()
            .into();
        let every_key = match script_call(op, &full) {
            Ok(every_key) => every_key,
            Err(e) => {
                faults.push(format!("{op}, from a manifest of every schema key: {e}"));
                continue;
            }
        };
        let covering = manifests_covering_every_key(&schema);
        let mut key_of = options_keys_reach(&schema, &full, &every_key).0;
        for other in covering.iter().skip(1) {
            if let Ok(call) = script_call(op, other) {
                key_of.extend(options_keys_reach(&schema, other, &call).0);
            }
        }
        if let Err(e) = script_call(op, &required_only) {
            faults.push(format!("{op}, from a manifest of the required keys: {e}"));
        }
        let source = &every_key.source;
        let declared = script_options(source);
        for script_key in script_keys(&schema) {
            let (key, prop) = (&script_key.name, script_key.schema);
            let stated = prop.get("default");
            if script_key.required_here {
                if let Some(stated) = stated {
                    faults.push(format!(
                        "{op}: the schema requires `{key}` and states {stated} as its default"
                    ));
                }
                continue;
            }
            let Some(option) = key_of.iter().find(|(_, k)| *k == key).map(|(o, _)| o) else {
                faults.push(format!(
                    "{op}: `{key}` reaches no option this check can find, so the value a \
                     step takes when it is left out is unread"
                ));
                continue;
            };
            let Some(script_option) = declared.iter().find(|o| o.flags.contains(option)) else {
                faults.push(format!(
                    "{op}: the script does not declare {option}, which `{key}` reaches"
                ));
                continue;
            };
            let Some(dest) = option_dest(script_option) else {
                faults.push(format!(
                    "{op}: {option} names no attribute its value is held as"
                ));
                continue;
            };
            let reads = parsed_reads(source, &dest);
            let (path, leaf) = key.rsplit_once('.').unwrap_or(("", key.as_str()));
            let Some(with_key) = covering.iter().find(|m| value_at_key(m, key).is_some()) else {
                faults.push(format!("{op}: no manifest this check builds sets `{key}`"));
                continue;
            };
            let left_out = [
                ("every other key", without_key_at(with_key, path, leaf)),
                ("the required keys", required_only.clone()),
            ];
            for (manifest, with) in left_out {
                let call = match script_call(op, &with) {
                    Ok(call) => call,
                    // Leaving a key with no default out may leave a step arc refuses,
                    // as an optional key that needs another does.
                    Err(_) if stated.is_none() && manifest == "every other key" => continue,
                    // A refused manifest of the required keys is a fault of its own,
                    // reported once above.
                    Err(_) if manifest == "the required keys" => continue,
                    Err(e) => {
                        faults.push(format!(
                            "{op}: the schema states {} as `{key}`'s default, and a step \
                             from a manifest of {manifest} that leaves it out is refused: {e}",
                            stated.unwrap()
                        ));
                        continue;
                    }
                };
                let (parsed, from) = match call.passed.get(option) {
                    Some(values) => (
                        argv_value(Some(script_option), values),
                        format!("arc passing {option} {values:?}"),
                    ),
                    None => match script_default(script_option, &call.source) {
                        Ok(parsed) => (
                            parsed,
                            match &script_option.default {
                                Some(text) => format!("the script's {option} default={text}"),
                                None => {
                                    format!("the script's {option}, which gives no default=")
                                }
                            },
                        ),
                        Err(e) => {
                            faults.push(format!(
                                "{op}: the default of `{key}`'s option {option} cannot be read: {e}"
                            ));
                            continue;
                        }
                    },
                };
                // The values the step takes: the parsed one wherever the body reads it
                // as parsed (or reads it nowhere), and each fallback's where one is
                // taken.
                let mut taken = Vec::new();
                if reads.is_empty() {
                    taken.push((parsed.clone(), from.clone()));
                }
                for read in &reads {
                    match value_read(read, &parsed, &call.source) {
                        Ok(Some((value, how))) => {
                            taken.push((value, format!("{from}, then {how}")))
                        }
                        Ok(None) => taken.push((parsed.clone(), from.clone())),
                        Err(e) => faults.push(format!(
                            "{op}: a step that leaves `{key}` out parses {parsed}, from {from}; {e}"
                        )),
                    }
                }
                taken.dedup();
                for (taken, from) in taken {
                    match stated {
                        None if taken.is_null() => {}
                        None => faults.push(format!(
                            "{op}: a step from a manifest of {manifest} that leaves `{key}` \
                             out takes {taken}, from {from}, and the schema states no \
                             default for `{key}`"
                        )),
                        Some(stated) if *stated == taken => {}
                        Some(stated) => faults.push(format!(
                            "{op}: the schema states {stated} as `{key}`'s default, and a \
                             step from a manifest of {manifest} that leaves `{key}` out \
                             takes {taken}, from {from}"
                        )),
                    }
                }
            }
        }
    }
    faults.sort();
    faults.dedup();
    fail_on(
        &faults,
        "a value a frozen script takes when its key is left out differs from the default \
         its schema states",
    );
}

/// The configuration a `with:` block is read into, written out, or why it is
/// refused: the typed deserialize a manifest passes.
fn configured(op: &str, with: &Json) -> std::result::Result<String, String> {
    fn read_as<T: serde::de::DeserializeOwned + std::fmt::Debug>(
        with: &Json,
    ) -> std::result::Result<String, String> {
        let with: Value = serde_yaml::to_value(with).expect("a JSON value converts to YAML");
        serde_yaml::from_value::<T>(with)
            .map(|configuration| format!("{configuration:?}"))
            .map_err(|e| e.to_string())
    }
    match op {
        "parquet_export" => read_as::<ParquetExportConfig>(with),
        "http_fetch" => read_as::<HttpFetchConfig>(with),
        "opendal_fetch" => read_as::<OpendalFetchConfig>(with),
        "opendal_list" => read_as::<opendal_list::OpendalListConfig>(with),
        "opendal_put" => read_as::<opendal_put::OpendalPutConfig>(with),
        "html_link_discover" => read_as::<HtmlLinkDiscoverConfig>(with),
        "archive_extract" => read_as::<ArchiveExtractConfig>(with),
        "datapackage_describe" => read_as::<DatapackageDescribeConfig>(with),
        "finetype_validate" => read_as::<FinetypeValidateConfig>(with),
        "frictionless_validate" => read_as::<FrictionlessValidateConfig>(with),
        "splink" => read_as::<SplinkConfig>(with),
        "ydf" => read_as::<YdfConfig>(with),
        "ydf_analyze" => read_as::<ydf_analyze::YdfAnalyzeConfig>(with),
        "ydf_apply" => read_as::<ydf_apply::YdfApplyConfig>(with),
        "sklearn_linear" => read_as::<sklearn_linear::SklearnLinearConfig>(with),
        "model_store" => read_as::<model_store::ModelStoreConfig>(with),
        "statsforecast" => read_as::<StatsforecastConfig>(with),
        "surprise" => read_as::<SurpriseConfig>(with),
        "hmmlearn" => read_as::<hmmlearn::HmmlearnConfig>(with),
        "highs" => read_as::<highs::HighsConfig>(with),
        "sklearn_mlp" => read_as::<sklearn_mlp::SklearnMlpConfig>(with),
        "rules" => read_as::<rules::RulesConfig>(with),
        "dlt" => read_as::<DltConfig>(with),
        "umap_project" => read_as::<UmapProjectConfig>(with),
        "uv" => read_as::<UvConfig>(with),
        "bun" => read_as::<pinned_script::BunConfig>(with),
        "uvr" => read_as::<pinned_script::UvrConfig>(with),
        "ducklake_publish" => read_as::<ducklake_publish::DucklakePublishConfig>(with),
        "ducklake_write" => read_as::<ducklake_write::DucklakeWriteConfig>(with),
        "lake_descriptor" => read_as::<lake_descriptor::LakeDescriptorConfig>(with),
        "run_protocol" => read_as::<run_protocol::RunProtocolConfig>(with),
        "convert_charset" => read_as::<convert_charset::ConvertCharsetConfig>(with),
        "encrypt_column" => read_as::<encrypt_column::EncryptColumnConfig>(with),
        "describe_write" => read_as::<describe_write::DescribeWriteConfig>(with),
        "statistics_read" => read_as::<statistics_read::StatisticsReadConfig>(with),
        "pdf_read" => read_as::<pdf_read::PdfReadConfig>(with),
        "evtx_read" => read_as::<evtx_read::EvtxReadConfig>(with),
        "standardise_contact" => read_as::<standardise_contact::StandardiseContactConfig>(with),
        "parse_international_address" => {
            read_as::<parse_international_address::ParseInternationalAddressConfig>(with)
        }
        "reconcile" => read_as::<reconcile::ReconcileConfig>(with),
        "image_embed" => read_as::<image_embed::ImageEmbedConfig>(with),
        "analyse_text" => read_as::<analyse_text::AnalyseTextConfig>(with),
        "find_topics" => read_as::<FindTopicsConfig>(with),
        "archive_create" => read_as::<archive_create::ArchiveCreateConfig>(with),
        "stata_write" => read_as::<stata_write::StataWriteConfig>(with),
        "google_sheets_write" => read_as::<google_sheets_write::GoogleSheetsWriteConfig>(with),
        "database_write" => read_as::<database_write::DatabaseWriteConfig>(with),
        "mongodb_read" => read_as::<mongodb_read::MongodbReadConfig>(with),
        "reduce_columns" => read_as::<reduce_columns::ReduceColumnsConfig>(with),
        other => panic!(
            "operator `{other}` is in the catalogue, but configured does not name its \
             configuration struct — add it there"
        ),
    }
}

/// `full` with the key `key` of the object at `path` left out.
fn without_key_at(full: &Json, path: &str, key: &str) -> Json {
    let mut object = if path.is_empty() {
        full.clone()
    } else {
        full.pointer(&format!("/{}", path.replace('.', "/")))
            .expect("the path is in the manifest")
            .clone()
    };
    object
        .as_object_mut()
        .expect("a schema object's probe is an object")
        .remove(key);
    with_object_at(full, path, object)
}

/// Each value an operator's configuration takes when its key is left out is the
/// `default` its schema states for the key, and a key whose configuration takes
/// none states none. It is read by running the typed deserialize a manifest passes:
/// a manifest that leaves a key out is read into the configuration a manifest
/// setting it to its stated default is read into. With no default stated, it is
/// read into the configuration a manifest setting it to null is, or, for a list or
/// a map, an empty one: an unset value, and an empty list or map, is no value
/// taken. A frozen-script operator's values are taken by its script, and the test
/// above holds them.
#[test]
fn every_default_a_configuration_takes_is_the_default_its_schema_states() {
    let mut faults = Vec::new();
    for op in catalog_names() {
        if SCRIPT_OPERATORS.contains(&op) {
            continue;
        }
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let full = probe("", &schema);
        for (path, object) in schema_objects(&schema) {
            let object_required = required(object);
            for (key, prop) in properties(object) {
                let name = joined(&path, key);
                let stated = prop.get("default");
                if object_required.contains(key) {
                    if let Some(stated) = stated {
                        faults.push(format!(
                            "{op}: the schema requires `{name}` and states {stated} as its default"
                        ));
                    }
                    continue;
                }
                let left_out = configured(op, &without_key_at(&full, &path, key));
                let set_to = |value: Json| configured(op, &with_key_at(&full, &path, key, value));
                match (stated, &left_out) {
                    (Some(stated), Err(e)) => faults.push(format!(
                        "{op}: the schema states {stated} as `{name}`'s default, and a manifest \
                         that leaves `{name}` out is refused: {e}"
                    )),
                    (Some(stated), Ok(read)) => {
                        let set = set_to(stated.clone());
                        if set != left_out {
                            faults.push(format!(
                                "{op}: the schema states {stated} as `{name}`'s default, and a \
                                 manifest that leaves `{name}` out is read as {read}, where one \
                                 setting it to {stated} is read as {}",
                                set.unwrap_or_else(|e| format!("refused: {e}"))
                            ));
                        }
                    }
                    (None, Err(_)) => {}
                    (None, Ok(read)) => {
                        let unset = [
                            Some(Json::Null),
                            (prop["type"] == "array").then(|| json!([])),
                            (prop["type"] == "object").then(|| json!({})),
                        ];
                        if !unset.into_iter().flatten().any(|u| set_to(u) == left_out) {
                            faults.push(format!(
                                "{op}: a manifest that leaves `{name}` out is read as {read}, \
                                 which no manifest setting it to null or to nothing is, so it \
                                 takes a value when left out, and the schema states no default \
                                 for `{name}`"
                            ));
                        }
                    }
                }
            }
        }
    }
    fail_on(
        &faults,
        "a value a configuration takes when its key is left out differs from the default its \
         schema states",
    );
}

fn credential_plan(c: &OpendalCredential) -> Json {
    json!({
        "type": c.kind.as_str(),
        "region": c.region,
        "endpoint": c.endpoint,
        "account_id": c.account_id,
        "account_name": c.account_name,
        "host_key": c.host_key,
        "env": c.env,
    })
}

/// What a step from `with` acts on for each of its keys, built by the functions
/// its `run` builds it with: the SQL it runs, the argv it spawns, the headers it
/// sends, and the paths it reads and writes. `Err` when the operator refuses
/// the manifest. Environment variables read as `value_of_<name>`, a descriptor's
/// primary key as `primary_key`, and no `FINETYPE_DUCKDB_EXT` is set.
fn plan_of(op: &str, with: &Json, dir: &Path) -> std::result::Result<Json, String> {
    let mut with = with.clone();
    if pinned_script::runs_a_carried_script(op) {
        // The argv is built only once the script's bytes match the pin.
        let script = dir.join(with["script"].as_str().expect("the step names its script"));
        std::fs::write(&script, b"print('probe')\n").expect("write the probe script");
        with["sha256"] = json!(crate::state::content_hash(b"print('probe')\n"));
    }
    let with: Value = serde_yaml::to_value(&with).expect("a JSON value converts to YAML");
    let refused = |e: Error| e.to_string();
    let lookup = |var: &str| Some(format!("value_of_{var}"));
    Ok(match op {
        "parquet_export" => {
            let cfg = ParquetExportConfig::parse(&with).map_err(refused)?;
            let files = cfg.descriptor_files(dir);
            json!({
                "sql": parquet_export_sql(&cfg, &cfg.metadata, &dir.join(&cfg.dest)),
                "descriptor": files.descriptor,
                "out": files.out,
                "resource": files.resource,
                "previous": files.previous,
            })
        }
        "http_fetch" => {
            let cfg = HttpFetchConfig::parse(&with).map_err(refused)?;
            let secret_headers: Vec<(String, String)> = cfg
                .headers_env
                .iter()
                .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                .collect();
            json!({
                "headers": request_headers(&cfg.headers, &[], true),
                "headers_env": secret_headers,
                "headers_after_a_redirect": request_headers(&cfg.headers, &secret_headers, false),
                "pin": cfg.pinned_digest().map_err(refused)?,
                "method": cfg.method.as_str(),
                "body": cfg.body,
                "body_file": cfg.body_file,
            })
        }
        "opendal_fetch" => {
            let cfg = OpendalFetchConfig::parse(&with).map_err(refused)?;
            let secret_headers: Vec<(String, String)> = cfg
                .headers_env
                .iter()
                .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                .collect();
            let credential = cfg.credential.as_ref().map(credential_plan);
            json!({
                "headers": cfg.request_headers(),
                "headers_env": secret_headers,
                "credential": credential,
            })
        }
        "opendal_list" => {
            let (cfg, place) = opendal_list::OpendalListConfig::parse(&with).map_err(refused)?;
            json!({
                "from": place.canonical_uri,
                "recursive": cfg.recursive,
                "credential": cfg.credential.as_ref().map(credential_plan),
            })
        }
        "opendal_put" => {
            let (cfg, place) = opendal_put::OpendalPutConfig::parse(&with).map_err(refused)?;
            json!({
                "to": place.canonical_uri,
                "credential": cfg.credential.as_ref().map(credential_plan),
            })
        }
        "html_link_discover" => {
            let cfg = HtmlLinkDiscoverConfig::parse(&with).map_err(refused)?;
            cfg.compiled_pattern().map_err(refused)?;
            let secret_headers: Vec<(String, String)> = cfg
                .headers_env
                .iter()
                .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
                .collect();
            json!({
                "headers": request_headers(&cfg.headers, &[], true),
                "headers_env": secret_headers,
                "headers_after_a_redirect": request_headers(&cfg.headers, &secret_headers, false),
            })
        }
        "archive_extract" => {
            let plan = ArchiveExtractConfig::parse(&with)
                .and_then(|cfg| cfg.extraction(dir))
                .map_err(refused)?;
            json!({
                "archive": plan.archive,
                "dest": plan.dest,
                "members": plan.members,
                "pattern": plan.pattern.map(|p| p.as_str().to_string()),
                "dates": plan.dates,
                "remove_stale": plan.remove_stale,
            })
        }
        "datapackage_describe" => {
            let inputs = DatapackageDescribeConfig::parse(&with)
                .map_err(refused)?
                .finetype_inputs(dir);
            json!({
                "nominations": inputs.nominations,
                "expect_version": inputs.expect_version,
                "references": inputs.references,
            })
        }
        "finetype_validate" => {
            let cfg = FinetypeValidateConfig::parse(&with).map_err(refused)?;
            match resolve_finetype_ext_from(cfg.extension.as_deref(), Some(dir), None)
                .map_err(|(_, e)| e)?
            {
                FinetypeExtension::File(path) => json!({ "extension": path }),
                FinetypeExtension::Community => json!({ "extension": "community" }),
            }
        }
        "uv" => {
            let cfg = UvConfig::parse(&with).map_err(refused)?;
            json!({ "argv": uv_invocation(&cfg, dir).map_err(refused)? })
        }
        "bun" => pinned_script::bun_plan(&with, dir).map_err(refused)?,
        "uvr" => pinned_script::uvr_plan(&with, dir).map_err(refused)?,
        "ducklake_publish" => ducklake_publish::plan(&with, dir, lookup).map_err(refused)?,
        "ducklake_write" => ducklake_write::plan(&with, dir, &["primary_key".to_string()], lookup)
            .map_err(refused)?,
        "lake_descriptor" => lake_descriptor::plan(&with, dir).map_err(refused)?,
        "run_protocol" => run_protocol::plan(&with, dir).map_err(refused)?,
        "convert_charset" => convert_charset::plan(&with).map_err(refused)?,
        "encrypt_column" => encrypt_column::plan(&with).map_err(refused)?,
        "sklearn_linear" => sklearn_linear::plan(&with).map_err(refused)?,
        "model_store" => model_store::plan(&with).map_err(refused)?,
        "describe_write" => describe_write::plan(&with).map_err(refused)?,
        "statistics_read" => statistics_read::plan(&with).map_err(refused)?,
        "pdf_read" => pdf_read::plan(&with).map_err(refused)?,
        "evtx_read" => evtx_read::plan(&with).map_err(refused)?,
        "standardise_contact" => standardise_contact::plan(&with).map_err(refused)?,
        "parse_international_address" => {
            parse_international_address::plan(&with).map_err(refused)?
        }
        "reconcile" => reconcile::plan(&with).map_err(refused)?,
        "image_embed" => image_embed::plan(&with).map_err(refused)?,
        "analyse_text" => analyse_text::plan(&with).map_err(refused)?,
        "archive_create" => archive_create::plan(&with).map_err(refused)?,
        "stata_write" => stata_write::plan(&with).map_err(refused)?,
        "google_sheets_write" => google_sheets_write::plan(&with).map_err(refused)?,
        "database_write" => database_write::plan(&with).map_err(refused)?,
        "mongodb_read" => mongodb_read::plan(&with).map_err(refused)?,
        "reduce_columns" => reduce_columns::plan(&with).map_err(refused)?,
        other => panic!(
            "operator `{other}` is in the catalogue, but plan_of does not build its plan \
             — add it there"
        ),
    })
}

/// Keys with no stated default whose step, left without them, takes a value the
/// schema describes in words: one read from another key, a file or the
/// environment, which no `default` could state. Each is listed with that reason.
const DESCRIBED_FALLBACKS: &[(&str, &str, &str)] = &[
    (
        "reduce_columns",
        "perplexity",
        "omitted, 30 or a third of the other rows, whichever is smaller",
    ),
    (
        "parquet_export",
        "carry_created_from",
        "omitted, the step reads `descriptor_out` as the last run left it",
    ),
    (
        "finetype_validate",
        "extension",
        "omitted, FINETYPE_DUCKDB_EXT, else DuckDB's community finetype extension",
    ),
    (
        "ducklake_write",
        "tables.0.key",
        "omitted, the descriptor's primaryKey",
    ),
    (
        "ducklake_write",
        "reference_index.key",
        "omitted, reference-index.json.gz beside catalog",
    ),
];

/// Keys with no stated default that a step from the probe manifest sets and its
/// plan does not show, each with the reason.
const NOT_IN_THE_PLAN: &[(&str, &str, &str)] = &[(
    "ducklake_write",
    "credential.env.account_id",
    "read only for a credential of type r2, and the probe's type is s3",
)];

/// A value `prop` admits that is easy to find in a plan: the probe, with an
/// integer moved well away from the small numbers a statement carries anyway.
fn marked(key: &str, prop: &Json) -> Json {
    match prop["type"].as_str() {
        Some("integer") if prop.get("enum").is_none() => {
            json!(prop["minimum"].as_i64().unwrap_or(0) + 7919)
        }
        _ => probe(key, prop),
    }
}

/// Each string, number and object key in `value`: the text a plan carries
/// where the value lands.
fn markers(value: &Json, out: &mut Vec<String>) {
    match value {
        Json::String(s) if !s.is_empty() => out.push(s.clone()),
        Json::Number(n) => out.push(n.to_string()),
        Json::Array(items) => items.iter().for_each(|v| markers(v, out)),
        Json::Object(map) => {
            for (k, v) in map {
                out.push(k.clone());
                markers(v, out);
            }
        }
        _ => {}
    }
}

/// A plan as one line of text per place in it, by JSON pointer. A null, an empty
/// list and an empty object hold no value, so give no line; a list of plain
/// values (an argv, a key's columns) is one line, its items apart.
fn flattened(plan: &Json) -> BTreeMap<String, String> {
    fn scalar(v: &Json) -> Option<String> {
        match v {
            Json::String(s) => Some(s.clone()),
            Json::Number(n) => Some(n.to_string()),
            Json::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }
    fn walk(at: String, v: &Json, out: &mut BTreeMap<String, String>) {
        match v {
            Json::Null => {}
            Json::Array(items) if items.is_empty() => {}
            Json::Object(map) if map.is_empty() => {}
            Json::Array(items) if items.iter().all(|i| scalar(i).is_some()) => {
                let texts: Vec<String> = items.iter().filter_map(scalar).collect();
                out.insert(at, texts.join(" \u{1f} "));
            }
            Json::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(format!("{at}/{i}"), item, out);
                }
            }
            Json::Object(map) => {
                for (k, item) in map {
                    walk(format!("{at}/{k}"), item, out);
                }
            }
            other => {
                out.insert(at, scalar(other).expect("a plain value"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(String::new(), plan, &mut out);
    out
}

/// Whether `left` is `set` with only text deleted, each run of it deleted
/// carrying one of `markers`: the clause, flag or entry the value brought, and
/// nothing put in its place. Read by words and single marks.
fn only_the_value_removed(set: &str, left: &str, markers: &[String]) -> bool {
    let words = regex::Regex::new(r"[A-Za-z0-9_]+|\S").expect("the word pattern compiles");
    let marked: Vec<(usize, usize)> = markers
        .iter()
        .flat_map(|m| {
            set.match_indices(m.as_str())
                .map(|(at, s)| (at, at + s.len()))
        })
        .collect();
    let set: Vec<(&str, bool)> = words
        .find_iter(set)
        .map(|w| {
            let hit = marked.iter().any(|&(a, b)| w.start() < b && a < w.end());
            (w.as_str(), hit)
        })
        .collect();
    let left: Vec<&str> = words.find_iter(left).map(|w| w.as_str()).collect();
    // reach[i][j][run]: the first i words of `set` read against the first j of
    // `left`, with no deleted run open (0), one open that carries no marker yet
    // (1), or one open that does (2).
    let (n, m) = (set.len(), left.len());
    let mut reach = vec![vec![[false; 3]; m + 1]; n + 1];
    reach[0][0][0] = true;
    for i in 0..=n {
        for j in 0..=m {
            for run in 0..3 {
                if !reach[i][j][run] {
                    continue;
                }
                if i < n {
                    let next = if run == 2 || set[i].1 { 2 } else { 1 };
                    reach[i + 1][j][next] = true;
                    if j < m && run != 1 && set[i].0 == left[j] {
                        reach[i + 1][j + 1][0] = true;
                    }
                }
            }
        }
    }
    reach[n][m][0] || reach[n][m][2]
}

/// The plans of a manifest with `key` and one without it, and the other keys
/// left out of the one without it only. `full` sets every key, and a step may
/// refuse it without `key` alone, since another key needs it (`descriptor_out`
/// needs `descriptor`). The fewest other optional keys are left out of both
/// manifests that let the step take each, and none is returned; when the key is
/// admitted only with another that needs it (`table` and `out`), the manifest
/// with it is `full` and those left out of the other are returned. `None` when
/// the step refuses every manifest without the key.
fn left_out_pair(
    op: &str,
    full: &Json,
    path: &str,
    key: &str,
    others: &[&String],
    dir: &Path,
) -> Option<(Json, Json, Vec<String>)> {
    let without = |manifest: &Json, keys: &[&String]| {
        keys.iter()
            .fold(manifest.clone(), |m, k| without_key_at(&m, path, k))
    };
    let mut subsets: Vec<Vec<&String>> = (0u32..1 << others.len())
        .map(|bits| {
            (0..others.len())
                .filter(|i| bits & (1 << i) != 0)
                .map(|i| others[i])
                .collect()
        })
        .collect();
    subsets.sort_by_key(Vec::len);
    let mut left_only = None;
    for dropped in subsets {
        let base = without(full, &dropped);
        let Ok(left) = plan_of(op, &without_key_at(&base, path, key), dir) else {
            continue;
        };
        if let Ok(set) = plan_of(op, &base, dir) {
            return Some((set, left, Vec::new()));
        }
        if left_only.is_none() {
            left_only = Some((left, dropped.iter().map(|k| k.to_string()).collect()));
        }
    }
    let (left, dropped) = left_only?;
    let set = plan_of(op, full, dir).expect("the manifest setting the key is admitted");
    Some((set, left, dropped))
}

/// A key with no stated default takes no value when it is left out: wherever
/// the value a manifest sets lands in the step's plan (the SQL, argv, request or
/// paths its `run` builds), a manifest that leaves the key out has nothing
/// there. A fallback such as `row_group_size.unwrap_or(100_000)` puts a value
/// where the set one stood. The configuration test above cannot see it, since
/// the configuration reads the key as unset either way. A key whose fallback
/// the schema describes in words is listed in [`DESCRIBED_FALLBACKS`]. A
/// frozen-script operator's values are its script's, held by the tests above.
#[test]
fn a_key_with_no_stated_default_left_out_puts_nothing_in_the_plan() {
    let dir = tempfile::tempdir().expect("a scratch directory");
    let dir = dir.path();
    // `extension` names a file the step refuses unless it is there.
    std::fs::write(dir.join("probe_extension"), b"").expect("write the probe extension");
    let mut faults = Vec::new();
    let mut used = BTreeSet::new();
    for op in catalog_names() {
        if SCRIPT_OPERATORS.contains(&op) {
            continue;
        }
        let schema = with_schema(op).expect("every catalogue operator has a schema");
        let full = probe("", &schema);
        if let Err(e) = plan_of(op, &full, dir) {
            faults.push(format!("{op}: the probe manifest is refused: {e}"));
            continue;
        }
        for (path, object) in schema_objects(&schema) {
            let object_required = required(object);
            for (key, prop) in properties(object) {
                if object_required.contains(key) || prop.get("default").is_some() {
                    continue;
                }
                let name = joined(&path, key);
                let value = marked(key, prop);
                // A key the probe leaves out for another it may not be set with
                // gets a manifest without that other.
                let rivals = object["x-at-most-one-of"]
                    .as_array()
                    .filter(|keys| keys.iter().any(|k| k == key.as_str()));
                let set_full = rivals
                    .into_iter()
                    .flatten()
                    .filter(|k| *k != key.as_str())
                    .fold(with_key_at(&full, &path, key, value.clone()), |m, k| {
                        without_key_at(&m, &path, k.as_str().expect("a key's name"))
                    });
                if let Err(e) = plan_of(op, &set_full, dir) {
                    faults.push(format!(
                        "{op}: a manifest setting `{name}` to {value} is refused: {e}"
                    ));
                    continue;
                }
                let others: Vec<&String> = properties(object)
                    .into_iter()
                    .filter(|(k, _)| *k != key && !object_required.contains(*k))
                    .map(|(k, _)| k)
                    .collect();
                // A manifest the step refuses without the key takes no value: the
                // key is skipped only when no admitted manifest leaves it out.
                let Some((set, left, dropped)) =
                    left_out_pair(op, &set_full, &path, key, &others, dir)
                else {
                    continue;
                };
                let (set, left) = (flattened(&set), flattened(&left));
                // Where the key's own value lands; and, for what a manifest
                // without it may lose, that value and those of the keys left out
                // with it.
                let mut own = Vec::new();
                markers(&value, &mut own);
                let mut marks = own.clone();
                for other in &dropped {
                    let at = joined(&path, other);
                    let pointer = format!("/{}", at.replace('.', "/"));
                    markers(
                        &full.pointer(&pointer).cloned().unwrap_or(Json::Null),
                        &mut marks,
                    );
                }
                let carries = |text: &str| marks.iter().any(|m| text.contains(m.as_str()));
                let holds_own = |text: &str| own.iter().any(|m| text.contains(m.as_str()));

                let lands: Vec<&String> = set
                    .iter()
                    .filter(|(at, text)| holds_own(text) && left.get(*at) != Some(*text))
                    .map(|(at, _)| at)
                    .collect();
                let mut taken = Vec::new();
                for (at, text) in &left {
                    match set.get(at) {
                        None => taken.push(format!("{at} holds {text:?}")),
                        Some(s) if s == text => {}
                        Some(s) if carries(s) && only_the_value_removed(s, text, &marks) => {}
                        Some(s) => taken.push(format!(
                            "{at} holds {text:?} where the set value gives {s:?}"
                        )),
                    }
                }

                let listed = |list: &[(&str, &str, &str)]| {
                    list.iter().any(|(o, k, _)| *o == op && *k == name)
                };
                if listed(DESCRIBED_FALLBACKS) {
                    used.insert((op, name.clone()));
                    if taken.is_empty() {
                        faults.push(format!(
                            "{op}: `{name}` is listed as taking a described fallback, and a \
                             step that leaves it out takes nothing — take it off the list"
                        ));
                    }
                } else if !taken.is_empty() {
                    faults.push(format!(
                        "{op}: a step that leaves `{name}` out takes a value, and the schema \
                         states no default for it: {}",
                        taken.join("; ")
                    ));
                }
                if listed(NOT_IN_THE_PLAN) {
                    used.insert((op, name.clone()));
                    if !lands.is_empty() {
                        faults.push(format!(
                            "{op}: `{name}` is listed as not in the plan, and its value lands \
                             at {lands:?} — take it off the list"
                        ));
                    }
                } else if lands.is_empty() {
                    faults.push(format!(
                        "{op}: a step that sets `{name}` to {value} shows it nowhere in its \
                         plan, so the plan cannot show it left out — build the plan from \
                         what `run` acts on, or list it in NOT_IN_THE_PLAN with the reason"
                    ));
                }
            }
        }
    }
    for (op, name, _) in DESCRIBED_FALLBACKS.iter().chain(NOT_IN_THE_PLAN) {
        if !used.contains(&(*op, name.to_string())) {
            faults.push(format!(
                "{op}: `{name}` is listed, and is no optional key without a stated default \
                 there — take it off the list"
            ));
        }
    }
    fail_on(
        &faults,
        "a step that leaves out a key with no stated default takes a value for it",
    );
}
