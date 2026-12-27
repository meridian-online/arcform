//! The map-shape operations through the real `arc` binary: `make-geometry`,
//! `measure-geometry`, `buffer-geometry`, `transform-geometry`,
//! `overlay-geometry`, `test-geometry-relation`, `geocode-address`,
//! `grid-cell`, `route-network` and `join-spatial`.
//!
//! The offline tests hold what is refused and what is written. The live tests
//! carry `#[ignore]`: each records its steps on known coordinates, runs them on
//! a DuckDB 2.0.1 command line (`ARC_DUCKDB_RECORD_BIN`, else `duckdb` on
//! `PATH`) with the real `spatial`, `h3` and `onager` extensions, and compares
//! the tables with answers worked out by hand or published. CI runs them in its
//! DuckDB 2.0.1 step.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::OnceLock;

struct Protocol {
    _root: tempfile::TempDir,
    dir: PathBuf,
    history: PathBuf,
    live: bool,
}

impl Protocol {
    /// A Protocol of one SQL step for each `(name, query)`, making that table.
    fn new(tables: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("work");
        fs::create_dir_all(dir.join("models")).unwrap();
        let mut yaml = String::from("name: places\nengine: duckdb\ndb: work.duckdb\nsteps:\n");
        for (name, query) in tables {
            yaml.push_str(&format!("  - name: {name}\n    sql: models/{name}.sql\n"));
            fs::write(
                dir.join(format!("models/{name}.sql")),
                format!("CREATE OR REPLACE TABLE {name} AS {query};\n"),
            )
            .unwrap();
        }
        fs::write(dir.join("arcform.yaml"), yaml).unwrap();
        Protocol {
            history: root.path().join("history"),
            _root: root,
            dir,
            live: false,
        }
    }

    fn live(tables: &[(&str, &str)]) -> Self {
        ensure_extensions();
        Protocol {
            live: true,
            ..Self::new(tables)
        }
    }

    fn arc(&self, args: &[&str]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_arc"));
        cmd.current_dir(&self.dir)
            .env("ARCFORM_HISTORY_DIR", &self.history)
            .args(args);
        if self.live {
            cmd.env("ARC_DUCKDB_BIN", real_duckdb());
        }
        cmd.output().expect("spawn arc")
    }

    /// Record `operation` as the step `name`, its reads as `ROLE=TABLE` and its
    /// arguments as `KEY=VALUE`, each list split at the spaces.
    fn try_record(&self, operation: &str, name: &str, reads: &str, args: &[&str]) -> Output {
        let mut line = vec!["operation", "record", operation, "--name", name];
        for read in reads.split(' ') {
            line.extend(["--read", read]);
        }
        for arg in args {
            line.extend(["--arg", arg]);
        }
        self.arc(&line)
    }

    fn record(&self, operation: &str, name: &str, reads: &str, args: &[&str]) {
        let out = self.try_record(operation, name, reads, args);
        assert!(out.status.success(), "{operation} {name}: {}", said(&out));
    }

    fn run(&self) {
        let out = self.arc(&["run"]);
        assert!(out.status.success(), "arc run: {}", said(&out));
    }

    /// The rows of `query` on the Protocol's database, as DuckDB prints them in
    /// its list mode: `|` between values, a missing one as `NULL`.
    fn rows(&self, query: &str) -> Vec<String> {
        let out = Command::new(real_duckdb())
            .arg("-no-init")
            .args(["-readonly", "-list", "-noheader", "-nullvalue", "NULL"])
            .arg(self.dir.join("work.duckdb"))
            .args(["-c", &format!("LOAD spatial; {query}")])
            .env_remove("AI_AGENT")
            .output()
            .expect("spawn duckdb");
        assert!(out.status.success(), "{query}: {}", said(&out));
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Run the Protocol, which must fail saying `why`.
    fn run_fails(&self, why: &str) {
        let out = self.arc(&["run"]);
        assert!(
            !out.status.success(),
            "arc run did not fail: {}",
            said(&out)
        );
        assert!(said(&out).contains(why), "no {why:?} in: {}", said(&out));
    }
}

fn said(out: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn real_duckdb() -> PathBuf {
    if let Some(bin) = std::env::var_os("ARC_DUCKDB_RECORD_BIN") {
        return PathBuf::from(bin);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("duckdb"))
        .find(|bin| bin.is_file())
        .expect("a DuckDB 2.0.1 CLI via ARC_DUCKDB_RECORD_BIN or on PATH")
}

/// Install the three extensions once, before the tests run side by side.
fn ensure_extensions() {
    static READY: OnceLock<()> = OnceLock::new();
    READY.get_or_init(|| {
        let out = Command::new(env!("CARGO_BIN_EXE_arc"))
            .env("ARC_DUCKDB_BIN", real_duckdb())
            .args(["extensions", "ensure"])
            .args(["--ext", "spatial", "--ext", "h3", "--ext", "onager"])
            .output()
            .expect("spawn arc extensions ensure");
        assert!(out.status.success(), "extensions: {}", said(&out));
    });
}

const SQUARES: &str = "SELECT * FROM (VALUES \
    (1, 'home', 'POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY), \
    (2, 'far', 'POLYGON ((10 10, 11 10, 11 11, 10 11, 10 10))'::GEOMETRY), \
    (3, 'beside', 'POLYGON ((6 2, 8 2, 8 6, 6 6, 6 2))'::GEOMETRY), \
    (4, 'inside', 'POLYGON ((3 3, 4 3, 4 4, 3 4, 3 3))'::GEOMETRY), \
    (5, 'missing', NULL)) t(id, label, geom)";
const WINDOWS: &str = "SELECT * FROM (VALUES \
    ('a', 'POLYGON ((2 2, 6 2, 6 6, 2 6, 2 2))'::GEOMETRY), \
    ('b', 'POLYGON ((20 20, 21 20, 21 21, 20 21, 20 20))'::GEOMETRY)) t(win, geom)";
const CITIES: &str = "SELECT * FROM (VALUES \
    ('London', -0.1276, 51.5072), ('Paris', 2.3522, 48.8566), ('Sydney', 151.2093, -33.8688), \
    ('Nowhere', NULL, NULL)) t(city, lon, lat)";

// ============================================================ offline

#[test]
fn arguments_that_do_not_belong_together_are_refused_naming_them() {
    let p = Protocol::new(&[("a", "SELECT 1 AS g"), ("b", "SELECT 1 AS g")]);
    let cases: &[(&str, &str, &[&str], &str)] = &[
        (
            "make-geometry",
            "table=a",
            &["x=g"],
            "needs the argument `y`",
        ),
        (
            "make-geometry",
            "table=a",
            &["format=wkt", "column=g", "x=g"],
            "takes no `x`",
        ),
        (
            "make-geometry",
            "table=a",
            &["format=wkt"],
            "needs the argument `column`",
        ),
        (
            "make-geometry",
            "table=a",
            &["x=g", "y=g", "crs= "],
            "`crs`",
        ),
        (
            "measure-geometry",
            "table=a",
            &["geometry=g", "measure=distance"],
            "needs the argument `other_geometry`",
        ),
        (
            "measure-geometry",
            "table=a",
            &["geometry=g", "other_geometry=g"],
            "takes no `other_geometry`",
        ),
        (
            "buffer-geometry",
            "table=a",
            &["geometry=g", "distance=0"],
            "changes no shape",
        ),
        (
            "transform-geometry",
            "table=a",
            &["geometry=g", "change=reproject"],
            "needs the argument `to_crs`",
        ),
        (
            "transform-geometry",
            "table=a",
            &["geometry=g", "change=simplify"],
            "needs the argument `tolerance`",
        ),
        (
            "transform-geometry",
            "table=a",
            &["geometry=g", "change=repair", "tolerance=1"],
            "takes no `tolerance`",
        ),
        (
            "transform-geometry",
            "table=a",
            &["geometry=g", "change=flip", "from_crs=EPSG:4326"],
            "takes no `from_crs`",
        ),
        (
            "overlay-geometry",
            "table=a other=a",
            &["geometry=g"],
            "it needs two tables",
        ),
        (
            "overlay-geometry",
            "table=a other=b",
            &["geometry=g", "kind=clip", "prefix=x_"],
            "takes no `prefix`",
        ),
        (
            "overlay-geometry",
            "table=a other=b",
            &["geometry=g", "prefix="],
            "is empty",
        ),
        (
            "test-geometry-relation",
            "table=a",
            &["geometry=g", "other_geometry=g", "relation=within_distance"],
            "needs the argument `distance`",
        ),
        (
            "test-geometry-relation",
            "table=a",
            &["geometry=g", "other_geometry=g", "surface=earth"],
            "takes no `surface`",
        ),
        (
            "geocode-address",
            "table=a addresses=b",
            &["address_columns=g", "address_geometry=g"],
            "needs the argument `address`",
        ),
        (
            "geocode-address",
            "table=a addresses=b",
            &[
                "mode=reverse",
                "geometry=g",
                "address=g",
                "address_columns=g",
                "address_geometry=g",
            ],
            "takes no `address`",
        ),
        (
            "geocode-address",
            "table=a addresses=a",
            &["address=g", "address_columns=g", "address_geometry=g"],
            "it needs two tables",
        ),
        (
            "geocode-address",
            "table=a addresses=b",
            &[
                "address=g",
                "address_columns=g",
                "address_geometry=g",
                "into=matched_on",
            ],
            "twice",
        ),
        (
            "geocode-address",
            "table=a addresses=b",
            &[
                "address=g",
                "address_columns=g",
                "address_geometry=g",
                "matched_on_column=Geometry",
            ],
            "twice",
        ),
        (
            "geocode-address",
            "table=a addresses=b",
            &[
                "mode=reverse",
                "geometry=g",
                "address_columns=g",
                "address_geometry=g",
                "distance_column=address",
            ],
            "twice",
        ),
        (
            "grid-cell",
            "table=a",
            &["geometry=g", "resolution=16"],
            "maximum of 15",
        ),
        (
            "grid-cell",
            "table=a",
            &["geometry=g", "resolution=5", "boundary_column=Cell"],
            "twice",
        ),
        (
            "route-network",
            "table=a",
            &["from_column=g", "to_column=G", "start=1", "end=2"],
            "two ends",
        ),
        (
            "route-network",
            "table=a",
            &["from_column=g", "to_column=h", "start=1"],
            "needs the argument `end`",
        ),
        (
            "route-network",
            "table=a",
            &[
                "from_column=g",
                "to_column=h",
                "start=1",
                "end=2",
                "max_cost=3",
            ],
            "takes no `max_cost`",
        ),
        (
            "route-network",
            "table=a",
            &[
                "from_column=g",
                "to_column=h",
                "start=1",
                "end=2",
                "mode=reach",
            ],
            "takes no `end`",
        ),
        (
            "join-spatial",
            "table=a other=b",
            &["geometry=g", "distance=5"],
            "takes no `distance`",
        ),
        (
            "join-spatial",
            "table=a other=a",
            &["geometry=g"],
            "it needs two tables",
        ),
    ];
    for (operation, reads, args, why) in cases {
        let out = p.try_record(operation, "bad", reads, args);
        assert!(!out.status.success(), "{operation} {args:?} was recorded");
        assert!(
            said(&out).contains(why),
            "{operation} {args:?}: {}",
            said(&out)
        );
    }
}

#[test]
fn a_step_loads_its_extensions_and_sets_the_axis_order_only_to_measure_the_earth() {
    let p = Protocol::new(&[("a", "SELECT 1 AS g"), ("b", "SELECT 1 AS g")]);
    p.record("measure-geometry", "flat", "table=a", &["geometry=g"]);
    p.record(
        "measure-geometry",
        "round",
        "table=a",
        &["geometry=g", "surface=earth"],
    );
    p.record(
        "grid-cell",
        "cells",
        "table=a",
        &["geometry=g", "resolution=5"],
    );
    p.record(
        "route-network",
        "way",
        "table=a",
        &["from_column=g", "to_column=h", "start=1", "end=2"],
    );
    let model = |step: &str| {
        let path = fs::read_dir(p.dir.join("models"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|f| f.to_str().unwrap().ends_with(&format!("_{step}.sql")))
            .unwrap_or_else(|| panic!("no model for {step}"));
        fs::read_to_string(path).unwrap()
    };
    let order = "SET geometry_always_xy = true;";
    assert!(!model("flat").contains(order), "{}", model("flat"));
    assert!(
        model("round").contains(&format!("LOAD spatial;\n{order}")),
        "{}",
        model("round")
    );
    assert!(
        model("cells").contains("LOAD h3;\nLOAD spatial;"),
        "{}",
        model("cells")
    );
    assert!(model("way").contains("LOAD onager;"), "{}", model("way"));
    let yaml = fs::read_to_string(p.dir.join("arcform.yaml")).unwrap();
    for ext in ["spatial", "h3", "onager"] {
        assert!(
            yaml.contains(&format!("- {ext}\n")),
            "{ext} not declared:\n{yaml}"
        );
    }
}

#[test]
fn a_distance_on_a_plane_is_recorded_with_a_note_of_its_unit() {
    let p = Protocol::new(&[("a", "SELECT 1 AS g"), ("b", "SELECT 1 AS g")]);
    let near = ["geometry=g", "relation=within_distance", "distance=5"];
    let flat = said(&p.try_record("join-spatial", "flat", "table=a other=b", &near));
    assert!(flat.contains("unit of the coordinates"), "{flat}");
    let round = [&near[..], &["surface=earth"]].concat();
    let round = said(&p.try_record("join-spatial", "round", "table=a other=b", &round));
    assert!(!round.contains("unit of the coordinates"), "{round}");
}

// ============================================================ live

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn shapes_are_made_from_coordinates_and_each_written_form() {
    let p = Protocol::live(&[
        ("cities", CITIES),
        (
            "written",
            "SELECT 'POINT (1 2)' AS wkt, '\\x01\\x01\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\xF0\\x3F\\x00\\x00\\x00\\x00\\x00\\x00\\x00\\x40'::BLOB AS wkb, \
             '0101000000000000000000F03F0000000000000040' AS hex, '{\"type\":\"Point\",\"coordinates\":[1,2]}' AS gj, 'not a shape' AS junk",
        ),
    ]);
    p.record(
        "make-geometry",
        "points",
        "table=cities",
        &["x=lon", "y=lat", "crs=EPSG:4326", "into=pt"],
    );
    for (format, column) in [
        ("wkt", "wkt"),
        ("wkb", "wkb"),
        ("hex_wkb", "hex"),
        ("geojson", "gj"),
    ] {
        p.record(
            "make-geometry",
            &format!("from_{format}"),
            "table=written",
            &[&format!("format={format}"), &format!("column={column}")],
        );
    }
    p.record(
        "make-geometry",
        "lenient",
        "table=written",
        &["format=wkt", "column=junk", "unreadable=null"],
    );
    p.run();
    assert_eq!(
        p.rows("SELECT city, ST_AsText(pt), typeof(pt) FROM points ORDER BY city"),
        [
            "London|POINT (-0.1276 51.5072)|GEOMETRY('EPSG:4326')",
            "Nowhere|NULL|GEOMETRY('EPSG:4326')",
            "Paris|POINT (2.3522 48.8566)|GEOMETRY('EPSG:4326')",
            "Sydney|POINT (151.2093 -33.8688)|GEOMETRY('EPSG:4326')",
        ]
    );
    for format in ["wkt", "wkb", "hex_wkb", "geojson"] {
        assert_eq!(
            p.rows(&format!("SELECT ST_AsText(geometry) FROM from_{format}")),
            ["POINT (1 2)"],
            "{format}"
        );
    }
    assert_eq!(p.rows("SELECT geometry IS NULL FROM lenient"), ["true"]);

    p.record(
        "make-geometry",
        "strict",
        "table=written",
        &["format=wkt", "column=junk"],
    );
    p.run_fails("Expected geometry type");

    let q = Protocol::live(&[(
        "odd",
        "SELECT * FROM (VALUES (1, 1.0::DOUBLE, 'inf'::DOUBLE), (2, NULL, 'nan'::DOUBLE), (3, 1, 2)) t(id, x, y)",
    )]);
    q.record(
        "make-geometry",
        "lenient",
        "table=odd",
        &["x=x", "y=y", "unreadable=null"],
    );
    q.run();
    assert_eq!(
        q.rows("SELECT id, ST_AsText(geometry) FROM lenient ORDER BY id"),
        ["1|NULL", "2|NULL", "3|POINT (1 2)"]
    );
    q.record("make-geometry", "strict", "table=odd", &["x=x", "y=y"]);
    q.run_fails("a coordinate is infinite or not a number");
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn shapes_are_measured_on_a_plane_and_on_the_earth() {
    let p = Protocol::live(&[
        (
            "shapes",
            "SELECT * FROM (VALUES \
         ('box', 'POLYGON ((0 0, 1 0, 1 1, 0 1, 0 0))'::GEOMETRY, NULL::GEOMETRY), \
         ('road', 'LINESTRING (0 0, 3 4, 3 10)'::GEOMETRY, NULL), \
         ('pair', 'POINT (-0.1276 51.5072)'::GEOMETRY, 'POINT (2.3522 48.8566)'::GEOMETRY), \
         ('empty', 'POINT EMPTY'::GEOMETRY, 'POINT (0 0)'::GEOMETRY)) t(name, geom, other)",
        ),
        (
            "metres",
            "SELECT 'POLYGON ((0 0, 1000 0, 1000 1000, 0 1000, 0 0))'::GEOMETRY AS geom",
        ),
        (
            "points",
            "SELECT * FROM shapes WHERE name IN ('pair', 'empty')",
        ),
    ]);
    p.record(
        "measure-geometry",
        "area",
        "table=shapes",
        &["geometry=geom"],
    );
    p.record(
        "measure-geometry",
        "length",
        "table=shapes",
        &["geometry=geom", "measure=length"],
    );
    p.record(
        "measure-geometry",
        "perimeter",
        "table=shapes",
        &["geometry=geom", "measure=perimeter"],
    );
    p.record(
        "measure-geometry",
        "area_m2",
        "table=shapes",
        &["geometry=geom", "surface=earth"],
    );
    p.record(
        "measure-geometry",
        "around_m",
        "table=shapes",
        &["geometry=geom", "surface=earth", "measure=perimeter"],
    );
    let apart = ["geometry=geom", "measure=distance", "other_geometry=other"];
    p.record("measure-geometry", "apart", "table=points", &apart);
    p.record(
        "measure-geometry",
        "apart_m",
        "table=points",
        &[&apart[..], &["surface=earth", "into=metres"]].concat(),
    );
    p.run();
    let of = |table: &str, name: &str, value: &str| {
        p.rows(&format!(
            "SELECT {value} FROM {table} WHERE name = '{name}'"
        ))
    };
    assert_eq!(of("area", "box", "area"), ["1.0"]);
    assert_eq!(of("area", "road", "area"), ["0.0"]);
    assert_eq!(of("length", "road", "length"), ["11.0"]);
    assert_eq!(of("perimeter", "box", "perimeter"), ["4.0"]);
    // GeographicLib's figures for the one-degree box and for London to Paris.
    assert_eq!(of("area_m2", "box", "round(area, 3)"), ["12308778361.469"]);
    assert_eq!(
        of("around_m", "box", "round(perimeter, 6)"),
        ["443770.917248"]
    );
    assert_eq!(of("apart_m", "pair", "round(metres, 6)"), ["343896.891267"]);
    assert_eq!(of("apart_m", "empty", "metres"), ["NULL"]);
    assert_eq!(of("apart", "empty", "distance"), ["NULL"]);
    assert_eq!(of("apart", "pair", "round(distance, 6)"), ["3.62975"]);

    p.record(
        "measure-geometry",
        "off_earth",
        "table=metres",
        &["geometry=geom", "surface=earth"],
    );
    p.run_fails("not degrees of longitude");
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn shapes_are_grown_shrunk_and_changed() {
    let p = Protocol::live(&[
        ("squares", SQUARES),
        (
            "odd",
            "SELECT 'POLYGON ((0 0, 2 2, 2 0, 0 2, 0 0))'::GEOMETRY AS bow, \
             'LINESTRING (0 0, 1 0.01, 2 0)'::GEOMETRY AS line, 'POINT (180 0)'::GEOMETRY AS edge",
        ),
    ]);
    p.record(
        "buffer-geometry",
        "grown",
        "table=squares",
        &["geometry=geom", "distance=1", "into=zone"],
    );
    p.record(
        "buffer-geometry",
        "shrunk",
        "table=squares",
        &["geometry=geom", "distance=-1"],
    );
    p.record(
        "transform-geometry",
        "centre",
        "table=squares",
        &["geometry=geom", "change=centroid"],
    );
    p.record(
        "transform-geometry",
        "boxed",
        "table=odd",
        &["geometry=line", "change=envelope"],
    );
    p.record(
        "transform-geometry",
        "flipped",
        "table=odd",
        &["geometry=edge", "change=flip"],
    );
    p.record(
        "transform-geometry",
        "mended",
        "table=odd",
        &["geometry=bow", "change=repair", "into=ok"],
    );
    p.record(
        "transform-geometry",
        "plain",
        "table=odd",
        &["geometry=line", "change=simplify", "tolerance=0.1"],
    );
    p.record(
        "transform-geometry",
        "mercator",
        "table=odd",
        &[
            "geometry=edge",
            "change=reproject",
            "from_crs=EPSG:4326",
            "to_crs=EPSG:3857",
        ],
    );
    p.record(
        "transform-geometry",
        "back",
        "table=mercator",
        &["geometry=edge", "change=reproject", "to_crs=EPSG:4326"],
    );
    p.run();
    // The square, four strips of 4 by 1, and four quarter circles of 8 pieces each.
    assert_eq!(
        p.rows("SELECT round(ST_Area(zone), 6), ST_Area(geom) FROM grown WHERE id = 1"),
        ["35.121445|16.0"]
    );
    assert_eq!(
        p.rows("SELECT ST_Area(geom) FROM shrunk WHERE id = 1"),
        ["4.0"]
    );
    assert_eq!(
        p.rows("SELECT ST_AsText(geom) FROM centre ORDER BY id"),
        [
            "POINT (2 2)",
            "POINT (10.5 10.5)",
            "POINT (7 4)",
            "POINT (3.5 3.5)",
            "NULL"
        ]
    );
    assert_eq!(p.rows("SELECT ST_Area(line) FROM boxed"), ["0.02"]);
    assert_eq!(
        p.rows("SELECT ST_AsText(edge) FROM flipped"),
        ["POINT (0 180)"]
    );
    assert_eq!(
        p.rows("SELECT ST_IsValid(bow), ST_IsValid(ok), ST_Area(ok) FROM mended"),
        ["false|true|2.0"]
    );
    assert_eq!(
        p.rows("SELECT ST_AsText(line) FROM plain"),
        ["LINESTRING (0 0, 2 0)"]
    );
    // Half the equator of the sphere web maps use: pi * 6378137.
    assert_eq!(
        p.rows(
            "SELECT round(ST_X(edge), 3), round(abs(ST_Y(edge)), 3), typeof(edge) FROM mercator"
        ),
        ["20037508.343|0.0|GEOMETRY('EPSG:3857')"]
    );
    assert_eq!(p.rows("SELECT round(ST_X(edge), 6) FROM back"), ["180.0"]);
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn an_overlay_keeps_the_pieces_its_kind_names() {
    let p = Protocol::live(&[
        ("squares", SQUARES),
        ("windows", WINDOWS),
        (
            "streets",
            "SELECT 'LINESTRING (0 3, 10 3)'::GEOMETRY AS geom",
        ),
        (
            "rails",
            "SELECT 'LINESTRING (5 0, 5 10)'::GEOMETRY AS track",
        ),
        (
            "halves",
            "SELECT unnest(['POLYGON ((0 0, 2 0, 2 4, 0 4, 0 0))', 'POLYGON ((2 0, 4 0, 4 4, 2 4, 2 0))'])::GEOMETRY AS geom",
        ),
    ]);
    let two = "table=squares other=windows";
    p.record("overlay-geometry", "shared", two, &["geometry=geom"]);
    p.record(
        "overlay-geometry",
        "clipped",
        two,
        &["geometry=geom", "kind=clip"],
    );
    p.record(
        "overlay-geometry",
        "outside",
        two,
        &["geometry=geom", "kind=difference"],
    );
    p.record(
        "overlay-geometry",
        "every",
        two,
        &["geometry=geom", "kind=union", "prefix=w_"],
    );
    p.record(
        "overlay-geometry",
        "crossing",
        "table=streets other=rails",
        &["geometry=geom", "other_geometry=track"],
    );
    p.record(
        "overlay-geometry",
        "whole",
        "table=squares other=halves",
        &["geometry=geom", "kind=clip"],
    );
    p.run();
    // `beside` meets window a along an edge alone, and is not cut by it.
    assert_eq!(
        p.rows(
            "SELECT id, windows_win, ST_Area(geom), ST_Area(windows_geom) FROM shared ORDER BY id"
        ),
        ["1|a|4.0|16.0", "4|a|1.0|16.0"]
    );
    assert_eq!(
        p.rows("SELECT id, ST_Area(geom) FROM clipped ORDER BY id"),
        ["1|4.0", "4|1.0"]
    );
    assert_eq!(
        p.rows("SELECT id, ST_Area(geom) FROM outside ORDER BY id"),
        ["1|12.0", "2|1.0", "3|8.0", "5|NULL"]
    );
    // What is left of window a is all but the square's 4, which holds `inside`.
    assert_eq!(
        p.rows(
            "SELECT id, w_win, ST_Area(geom) FROM every ORDER BY id NULLS LAST, w_win NULLS LAST"
        ),
        [
            "1|a|4.0",
            "1|NULL|12.0",
            "2|NULL|1.0",
            "3|NULL|8.0",
            "4|a|1.0",
            "5|NULL|NULL",
            "NULL|a|12.0",
            "NULL|b|1.0"
        ]
    );
    assert_eq!(
        p.rows("SELECT ST_AsText(geom) FROM crossing"),
        ["POINT (5 3)"]
    );
    // Cut by two halves, a shape is one row and not one for each half.
    assert_eq!(
        p.rows("SELECT id, ST_Area(geom) FROM whole ORDER BY id"),
        ["1|16.0", "4|1.0"]
    );
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn an_overlay_union_keeps_apart_columns_that_take_the_same_name() {
    let tagged = format!(
        "SELECT id, 'own' AS windows_win, geom AS windows_geom FROM ({SQUARES}) WHERE id < 3"
    );
    let p = Protocol::live(&[
        ("squares", SQUARES),
        ("windows", WINDOWS),
        ("tagged", &tagged),
    ]);
    p.record(
        "overlay-geometry",
        "shared",
        "table=squares other=windows",
        &["geometry=geom"],
    );
    p.record(
        "overlay-geometry",
        "again",
        "table=shared other=windows",
        &["geometry=geom", "kind=union"],
    );
    // Here the shapes of `table` are in a column that `other`'s are renamed to.
    p.record(
        "overlay-geometry",
        "own",
        "table=tagged other=windows",
        &["geometry=windows_geom", "other_geometry=geom", "kind=union"],
    );
    p.run();
    // The pieces of a window that `table` does not cover have none of its values.
    assert_eq!(
        p.rows(
            "SELECT id, label, windows_win, ST_Area(windows_geom), windows_win_1, \
             ST_Area(windows_geom_1), ST_Area(geom) FROM again \
             ORDER BY id NULLS LAST, windows_win_1"
        ),
        [
            "1|home|a|16.0|a|16.0|4.0",
            "4|inside|a|16.0|a|16.0|1.0",
            "NULL|NULL|NULL|NULL|a|16.0|12.0",
            "NULL|NULL|NULL|NULL|b|1.0|1.0"
        ]
    );
    assert_eq!(
        p.rows(
            "SELECT id, windows_win, windows_win_1, ST_Area(windows_geom), \
             ST_Area(windows_geom_1) FROM own ORDER BY id NULLS LAST, windows_win_1 NULLS LAST"
        ),
        [
            "1|own|a|4.0|16.0",
            "1|own|NULL|12.0|NULL",
            "2|own|NULL|1.0|NULL",
            "NULL|NULL|a|12.0|16.0",
            "NULL|NULL|b|1.0|1.0"
        ]
    );
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn two_shapes_in_a_row_are_tested_for_each_relation() {
    let p = Protocol::live(&[
        (
            "pairs",
            "SELECT * FROM (VALUES \
         (1, 'POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY, 'POINT (1 1)'::GEOMETRY), \
         (2, 'POINT (1 1)'::GEOMETRY, 'POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY), \
         (3, 'POINT (4 1)'::GEOMETRY, 'POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY), \
         (4, 'POINT (7 4)'::GEOMETRY, 'POLYGON ((0 0, 4 0, 4 4, 0 4, 0 0))'::GEOMETRY), \
         (5, NULL, 'POINT (1 1)'::GEOMETRY), \
         (6, 'POINT EMPTY'::GEOMETRY, 'POINT (1 1)'::GEOMETRY)) t(id, a, b)",
        ),
        (
            "trips",
            "SELECT 'POINT (-0.1276 51.5072)'::GEOMETRY AS a, 'POINT (2.3522 48.8566)'::GEOMETRY AS b",
        ),
    ]);
    let shapes = ["geometry=a", "other_geometry=b"];
    let expected = [
        ("intersects", "true true true false NULL false"),
        ("contains", "true false false false NULL false"),
        ("within", "false true false false NULL false"),
        ("touches", "false false true false NULL false"),
    ];
    for (relation, _) in expected {
        let relation_arg = format!("relation={relation}");
        p.record(
            "test-geometry-relation",
            &format!("r_{relation}"),
            "table=pairs",
            &[&shapes[..], &[&relation_arg]].concat(),
        );
    }
    let near =
        |distance: &'static str| [&shapes[..], &["relation=within_distance", distance]].concat();
    p.record(
        "test-geometry-relation",
        "near",
        "table=pairs",
        &near("distance=3"),
    );
    let earth = |distance| [near(distance), vec!["surface=earth"]].concat();
    p.record(
        "test-geometry-relation",
        "in_343",
        "table=trips",
        &earth("distance=343000"),
    );
    p.record(
        "test-geometry-relation",
        "in_344",
        "table=trips",
        &earth("distance=344000"),
    );
    p.run();
    for (relation, flags) in expected {
        assert_eq!(
            p.rows(&format!("SELECT {relation} FROM r_{relation} ORDER BY id"))
                .join(" "),
            flags,
            "{relation}"
        );
    }
    assert_eq!(
        p.rows("SELECT within_distance FROM near ORDER BY id")
            .join(" "),
        "true true true true NULL false"
    );
    assert_eq!(p.rows("SELECT within_distance FROM in_343"), ["false"]);
    assert_eq!(p.rows("SELECT within_distance FROM in_344"), ["true"]);
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn addresses_are_found_in_a_supplied_table_and_back() {
    let p = Protocol::live(&[
        (
            "known",
            "SELECT number, street, city, postcode, pt::GEOMETRY AS pt FROM (VALUES \
             ('10', 'Downing Street', 'London', 'SW1A 2AA', 'POINT (-0.1276 51.5034)'), \
             ('11', 'Downing Street', 'London', 'SW1A 2AB', 'POINT (-0.1278 51.5036)'), \
             ('12', 'Downing Street', 'London', 'SW1A 2AB', 'POINT (-0.128 51.5038)'), \
             ('221B', 'Baker Street', 'London', 'NW1 6XE', 'POINT (-0.1585 51.5237)'), \
             ('1', 'Café Rd', 'Lyon', NULL, 'POINT (4.8 45.7)'), \
             ('10', 'Damrak', 'Amsterdam', '1012 PL', 'POINT (4.8952 52.3752)'), \
             ('12', 'Damrak', 'Amsterdam', '1012PL', 'POINT (4.8954 52.3754)'), \
             ('10', 'Drottninggatan', 'Stockholm', 'SE-111 22', 'POINT (18.0632 59.3326)'), \
             (NULL, NULL, NULL, 'SW1A 2AA', 'POINT (-0.1276 51.5034)'), \
             ('', '', '', 'SW1A 2AA', 'POINT (-0.1276 51.5034)'), \
             ('1', 'Marunouchi', 'Tokyo', '100-0001', 'POINT (139.7528 35.6852)'), \
             ('1', 'Karl Johans gate', 'Oslo', '0001', 'POINT (10.7461 59.9127)')) t(number, street, city, postcode, pt)",
        ),
        (
            "asked",
            "SELECT * FROM (VALUES (1, '10 downing st, LONDON'), (2, '221b  Baker St., London NW1 6XE'), \
             (3, '99 Downing Street, London SW1A2AB'), (4, '1 Cafe Road Lyon'), (5, '7 Nowhere Lane'), (6, NULL), (7, 'SW1A 2AA'), \
             (8, '11 Downing Street, London SW1A2AB'), (9, '11 Downing Street, London SW1A 2AB'), \
             (10, '10 Damrak, Amsterdam 1012PL'), (11, '10 Damrak, Amsterdam 1012 PL'), \
             (12, '12 Damrak, Amsterdam 1012 PL'), (13, '99 Damrak, Amsterdam 1012 PL'), \
             (14, '10 Drottninggatan, Stockholm SE-111 22'), (15, '10 Drottninggatan, Stockholm SE11122'), \
             (16, '99 Drottninggatan, Stockholm SE-11122'), \
             (17, '99 Marunouchi, Tokyo 100-0001'), (18, '99 Karl Johans gate, Oslo 0001')) t(q, address)",
        ),
        (
            "spots",
            "SELECT q, g::GEOMETRY AS g FROM (VALUES (1, 'POINT (-0.12761 51.50341)'), (2, 'POINT (-0.5 51)'), (3, NULL)) t(q, g)",
        ),
    ]);
    let known = ["address_columns=number,street,city", "address_geometry=pt"];
    let forward = [&known[..], &["address=address"]].concat();
    p.record(
        "geocode-address",
        "found",
        "table=asked addresses=known",
        &[&forward[..], &["postcode_column=postcode"]].concat(),
    );
    p.record(
        "geocode-address",
        "exact",
        "table=asked addresses=known",
        &forward,
    );
    let reverse = [&known[..], &["mode=reverse", "geometry=g"]].concat();
    p.record(
        "geocode-address",
        "nearest",
        "table=spots addresses=known",
        &reverse,
    );
    p.record(
        "geocode-address",
        "wide",
        "table=spots addresses=known",
        &[&reverse[..], &["max_distance=100000"]].concat(),
    );
    p.run();
    let answer =
        "SELECT q, round(ST_X(geometry), 4), round(ST_Y(geometry), 4), matched_on, match_count";
    assert_eq!(
        p.rows(&format!("{answer} FROM found ORDER BY q")),
        [
            "1|-0.1276|51.5034|address|1",
            "2|-0.1585|51.5237|address|1",
            "3|-0.1279|51.5037|postcode|2",
            "4|4.8|45.7|address|1",
            "5|NULL|NULL|NULL|NULL",
            "6|NULL|NULL|NULL|NULL",
            "7|-0.1276|51.5034|postcode|3",
            "8|-0.1278|51.5036|address|1",
            "9|-0.1278|51.5036|address|1",
            "10|4.8952|52.3752|address|1",
            "11|4.8952|52.3752|address|1",
            "12|4.8954|52.3754|address|1",
            "13|4.8953|52.3753|postcode|2",
            "14|18.0632|59.3326|address|1",
            "15|18.0632|59.3326|address|1",
            "16|18.0632|59.3326|postcode|1",
            "17|139.7528|35.6852|postcode|1",
            "18|10.7461|59.9127|postcode|1",
        ]
    );
    assert_eq!(
        p.rows("SELECT q FROM exact WHERE matched_on = 'address' ORDER BY q"),
        ["1", "4"]
    );
    assert_eq!(
        p.rows("SELECT q, address, distance < 2 FROM nearest ORDER BY q"),
        [
            "1|10 Downing Street London|true",
            "2|NULL|NULL",
            "3|NULL|NULL"
        ]
    );
    assert_eq!(
        p.rows("SELECT q, address FROM wide ORDER BY q"),
        [
            "1|10 Downing Street London",
            "2|10 Downing Street London",
            "3|NULL"
        ]
    );
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn a_known_address_with_an_empty_point_is_not_a_match() {
    let p = Protocol::live(&[
        (
            "known",
            "SELECT address, postcode, pt::GEOMETRY AS pt FROM (VALUES \
             ('1 High Street', 'AB1 2CD', 'POINT EMPTY'), \
             ('2 High Street', 'AB1 2CE', 'POINT (-1.5 52.5)'), \
             ('2 High Street', 'AB1 2CE', 'POINT EMPTY'), \
             ('3 High Street', 'AB1 2CE', 'POINT EMPTY')) t(address, postcode, pt)",
        ),
        (
            "asked",
            "SELECT * FROM (VALUES (1, '1 High St'), (2, '2 High St'), (3, '2 High St AB1 2CE'), \
             (4, '3 High St AB1 2CE'), (5, 'AB1 2CD')) t(q, address)",
        ),
    ]);
    p.record(
        "geocode-address",
        "found",
        "table=asked addresses=known",
        &[
            "address=address",
            "address_columns=address",
            "address_geometry=pt",
            "postcode_column=postcode",
        ],
    );
    p.run();
    assert_eq!(
        p.rows(
            "SELECT q, ST_X(geometry), ST_Y(geometry), matched_on, match_count FROM found ORDER BY q"
        ),
        [
            "1|NULL|NULL|NULL|NULL",
            "2|-1.5|52.5|address|1",
            "3|-1.5|52.5|address|1",
            "4|-1.5|52.5|postcode|1",
            "5|NULL|NULL|NULL|NULL",
        ]
    );
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn points_are_put_in_their_h3_cells() {
    let p = Protocol::live(&[
        (
            "points",
            "SELECT n, g::GEOMETRY AS g FROM (VALUES (1, 'POINT (-122.418307270836 37.7752702151959)'), (2, NULL), (3, 'POINT EMPTY')) t(n, g)",
        ),
        ("off", "SELECT 'POINT (200000 500000)'::GEOMETRY AS g"),
    ]);
    p.record(
        "grid-cell",
        "cells",
        "table=points",
        &["geometry=g", "resolution=9", "boundary_column=outline"],
    );
    p.run();
    // The cell H3's own documentation gives for this point.
    assert_eq!(
        p.rows("SELECT cell FROM cells ORDER BY n"),
        ["8928308280fffff", "NULL", "NULL"]
    );
    assert_eq!(
        p.rows("SELECT ST_Contains(outline, g), ST_NPoints(outline) FROM cells WHERE n = 1"),
        ["true|7"]
    );
    p.record(
        "grid-cell",
        "wrong",
        "table=off",
        &["geometry=g", "resolution=9"],
    );
    p.run_fails("not degrees of longitude");
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn a_route_is_the_cheapest_path_and_a_reach_every_place_within_a_cost() {
    // A to B is listed three times, the cheapest neither first nor last; D and E
    // are joined both ways at no cost; A to D has no cost and is no link.
    let p = Protocol::live(&[(
        "roads",
        "SELECT * FROM (VALUES ('A', 'B', 40), ('A', 'B', 4), ('A', 'B', 400), ('B', 'C', 3), ('A', 'C', 9), \
         ('C', 'D', 5), ('D', 'E', 0), ('E', 'D', 0), ('X', 'Y', 1), (NULL, 'Y', 1), ('A', 'D', NULL)) t(src, dst, mins)",
    )]);
    let ends = ["from_column=src", "to_column=dst"];
    let costed = [&ends[..], &["cost_column=mins"]].concat();
    let with = |base: &[&'static str], more: &[&'static str]| [base, more].concat();
    p.record(
        "route-network",
        "path",
        "table=roads",
        &with(&costed, &["start='A'", "end='E'"]),
    );
    p.record(
        "route-network",
        "backward",
        "table=roads",
        &with(&costed, &["start='E'", "end='A'"]),
    );
    p.record(
        "route-network",
        "both_ways",
        "table=roads",
        &with(&costed, &["start='E'", "end='A'", "directed=false"]),
    );
    p.record(
        "route-network",
        "fewest",
        "table=roads",
        &with(&ends, &["start='A'", "end='D'"]),
    );
    p.record(
        "route-network",
        "stay",
        "table=roads",
        &with(&costed, &["start='A'", "end='A'"]),
    );
    p.record(
        "route-network",
        "within_7",
        "table=roads",
        &with(&costed, &["start='A'", "mode=reach", "max_cost=7"]),
    );
    p.run();
    let path = |table: &str| {
        p.rows(&format!(
            "SELECT step, place, cost, total_cost FROM {table} ORDER BY step"
        ))
    };
    assert_eq!(
        path("path"),
        [
            "0|A|0.0|0.0",
            "1|B|4.0|4.0",
            "2|C|3.0|7.0",
            "3|D|5.0|12.0",
            "4|E|0.0|12.0"
        ]
    );
    assert!(path("backward").is_empty(), "no link leads back to A");
    assert_eq!(
        path("both_ways"),
        [
            "0|E|0.0|0.0",
            "1|D|0.0|0.0",
            "2|C|5.0|5.0",
            "3|B|3.0|8.0",
            "4|A|4.0|12.0"
        ]
    );
    // With no cost column A to D is a link like any other.
    assert_eq!(path("fewest"), ["0|A|0.0|0.0", "1|D|1.0|1.0"]);
    assert_eq!(path("stay"), ["0|A|0.0|0.0"]);
    assert_eq!(
        p.rows("SELECT place, total_cost, links FROM within_7"),
        ["A|0.0|0", "B|4.0|1", "C|7.0|2"]
    );

    p.record(
        "route-network",
        "typo",
        "table=roads",
        &with(&costed, &["start='A'", "end='Z'"]),
    );
    p.run_fails("the `end` of the route is on no link");
    let q = Protocol::live(&[("roads", "SELECT 1 AS src, 2 AS dst")]);
    q.record(
        "route-network",
        "typo",
        "table=roads",
        &with(&ends, &["start=7", "end=2"]),
    );
    q.run_fails("the `start` of the route is on no link");

    // A cost below zero would make the cheapest path meaningless, on any link.
    let r = Protocol::live(&[(
        "roads",
        "SELECT * FROM (VALUES ('A', 'B', 5), ('A', 'C', 10), ('C', 'B', -7)) t(src, dst, mins)",
    )]);
    r.record(
        "route-network",
        "trip",
        "table=roads",
        &[
            "from_column=src",
            "to_column=dst",
            "cost_column=mins",
            "start='A'",
            "end='B'",
        ],
    );
    r.run_fails("nonnegative edge weights");
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn tables_are_joined_by_place_and_an_unchanged_run_repeats_nothing() {
    let p = Protocol::live(&[
        ("squares", SQUARES),
        ("windows", WINDOWS),
        (
            "cities",
            "SELECT city, g::GEOMETRY AS geom FROM (VALUES ('London', 'POINT (-0.1276 51.5072)'), ('Sydney', 'POINT (151.2093 -33.8688)'), ('Nowhere', NULL)) t(city, g)",
        ),
        (
            "hubs",
            "SELECT hub, g::GEOMETRY AS spot FROM (VALUES ('Paris', 'POINT (2.3522 48.8566)'), ('Suva', 'POINT (178.4419 -18.1416)')) t(hub, g)",
        ),
    ]);
    let two = "table=squares other=windows";
    p.record("join-spatial", "meets", two, &["geometry=geom"]);
    for relation in ["touches", "contains", "within"] {
        p.record(
            "join-spatial",
            &format!("j_{relation}"),
            two,
            &[
                "geometry=geom",
                "kind=inner",
                &format!("relation={relation}"),
            ],
        );
    }
    p.record(
        "join-spatial",
        "near",
        two,
        &[
            "geometry=geom",
            "kind=inner",
            "relation=within_distance",
            "distance=6",
            "prefix=w_",
        ],
    );
    p.record(
        "join-spatial",
        "hops",
        "table=cities other=hubs",
        &[
            "geometry=geom",
            "other_geometry=spot",
            "relation=within_distance",
            "distance=344000",
            "surface=earth",
        ],
    );
    p.run();
    let ids = |table: &str| {
        p.rows(&format!("SELECT id FROM {table} ORDER BY id"))
            .join(" ")
    };
    assert_eq!(
        p.rows("SELECT id, windows_win FROM meets ORDER BY id"),
        ["1|a", "2|NULL", "3|a", "4|a", "5|NULL"]
    );
    assert_eq!(ids("j_touches"), "3");
    assert_eq!(ids("j_contains"), "");
    assert_eq!(ids("j_within"), "4");
    // `far` is 4 across and 4 up from window a: about 5.66.
    assert_eq!(ids("near"), "1 2 3 4");
    assert_eq!(
        p.rows("SELECT city, hubs_hub FROM hops ORDER BY city"),
        ["London|Paris", "Nowhere|NULL", "Sydney|NULL"]
    );

    let again = p.arc(&["run"]);
    assert!(again.status.success(), "{}", said(&again));
    let runs = p.dir.join("build/.arcform/runs");
    let newest = fs::read_dir(runs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|f| f.extension().is_some_and(|x| x == "json"))
        .max_by_key(|f| fs::metadata(f).unwrap().modified().unwrap())
        .unwrap();
    let log: serde_json::Value = serde_json::from_slice(&fs::read(newest).unwrap()).unwrap();
    for step in log["steps"].as_array().unwrap() {
        assert_eq!(step["status"]["state"], "skipped", "{step}");
    }
}

#[test]
#[ignore = "needs the DuckDB 2.0.1 CLI and downloads extensions"]
fn a_table_holding_a_column_a_step_adds_and_drops_fails_the_run_and_names_it() {
    let overlay: &[&str] = &["geometry=geom"];
    let near: &[&str] = &[
        "geometry=geom",
        "relation=within_distance",
        "distance=10",
        "surface=earth",
    ];
    let forward: &[&str] = &[
        "address=note",
        "address_columns=note",
        "address_geometry=geom",
    ];
    let reverse: &[&str] = &[
        "mode=reverse",
        "geometry=geom",
        "address_columns=note",
        "address_geometry=geom",
    ];
    // The operation, the role of its second table, its arguments, the table that holds
    // the column and the column.
    for (operation, role, args, holder, column) in [
        ("overlay-geometry", "other", overlay, "one", "__arc_row"),
        ("overlay-geometry", "other", overlay, "two", "__arc_row"),
        ("overlay-geometry", "other", overlay, "one", "__arc_least"),
        ("join-spatial", "other", near, "one", "__arc_at"),
        ("join-spatial", "other", near, "two", "__arc_at"),
        ("geocode-address", "addresses", forward, "one", "__arc_text"),
        (
            "geocode-address",
            "addresses",
            forward,
            "one",
            "__arc_words",
        ),
        ("geocode-address", "addresses", reverse, "one", "__arc_at"),
        ("geocode-address", "addresses", reverse, "one", "__arc_row"),
    ] {
        let query = |table: &str| {
            let extra = if table == holder { column } else { "other" };
            format!("SELECT 'POINT (1 2)'::GEOMETRY AS geom, 'a' AS note, 'kept' AS {extra}")
        };
        let p = Protocol::live(&[("one", &query("one")), ("two", &query("two"))]);
        p.record(operation, "out", &format!("table=one {role}=two"), args);
        p.run_fails(&format!(
            "the table {holder} already has a column called {column},"
        ));
    }

    // The second table's columns are prefixed by the time this one is added.
    let shape = "SELECT 'POLYGON ((0 0, 2 0, 2 2, 0 2, 0 0))'::GEOMETRY AS geom";
    let p = Protocol::live(&[
        ("one", shape),
        ("two", &format!("{shape}, 'kept' AS __arc_least")),
    ]);
    p.record("overlay-geometry", "out", "table=one other=two", overlay);
    p.run();
    assert_eq!(p.rows("SELECT two___arc_least FROM out"), ["kept"]);
}
