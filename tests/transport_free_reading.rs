//! A Protocol naming the operators a transport feature carries, read through the
//! published surface in a build that may leave every transport out.
//!
//! A tool that reads Protocols without running them links arc with
//! `default-features = false`. Each fetch and lake operator is in its catalogue all
//! the same: the manifest loads, each step resolves to its operator and version, and
//! each declares the assets its `with:` names. CI runs this file with the default
//! features off: `cargo test --no-default-features --test library transport_free_reading::`.

use arcform::spec::{Manifest, ReadOptions, StepKind, read_protocol};

const MANIFEST: &str = "\
name: transports
steps:
  - name: fetch
    op: http_fetch@1
    with:
      url: https://example.invalid/a.csv
      out: build/a.csv
  - name: discover
    op: html_link_discover@1
    with:
      url: https://example.invalid/
      pattern: 'b.*\\.zip'
      out: build/urls.txt
  - name: descriptors
    op: lake_descriptor@1
    with:
      catalog: lake/open.ducklake
      all: build/all.json
  - name: mirror
    op: opendal_fetch@1
    with:
      from: s3://bucket/c.parquet
      to: build/c.parquet
  - name: publish
    op: ducklake_write@1
    with:
      public_base: https://lake.example/
      catalog: catalog/t.ducklake
      data_path: lake/
      local_catalog: build/lake/t.ducklake
      tables:
        - table: demo.codes
          from: build/c.parquet
          descriptor: build/codes.json
      credential:
        type: r2
        bucket: b
        env: { key_id: K, secret: S, account_id: A }
";

#[test]
fn a_manifest_naming_every_transport_operator_loads() {
    let manifest = Manifest::from_yaml_str(MANIFEST).expect("the manifest loads in any build");
    assert_eq!(manifest.top_level_steps().len(), 5);
}

#[test]
fn a_protocol_naming_every_transport_operator_is_read() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("arcform.yaml"), MANIFEST).unwrap();
    let reading = read_protocol(dir.path(), &ReadOptions::default()).expect("read");

    let step = |name: &str| {
        reading
            .steps
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no step {name}"))
    };
    for (name, op) in [
        ("fetch", "http_fetch"),
        ("discover", "html_link_discover"),
        ("descriptors", "lake_descriptor"),
        ("mirror", "opendal_fetch"),
        ("publish", "ducklake_write"),
    ] {
        let s = step(name);
        assert_eq!(s.kind, StepKind::Op, "{name}");
        let operator = s.operator.as_ref().unwrap_or_else(|| panic!("{name}"));
        assert_eq!(operator.name, op);
        assert!(operator.known, "{op} is in this build's catalogue");
    }
    assert_eq!(step("fetch").creates, ["build/a.csv"]);
    assert_eq!(step("discover").creates, ["build/urls.txt"]);
    assert_eq!(step("descriptors").creates, ["build/all.json"]);
    assert_eq!(step("mirror").creates, ["build/c.parquet"]);
    assert_eq!(
        step("publish").reads,
        ["build/c.parquet", "build/codes.json"]
    );
}
