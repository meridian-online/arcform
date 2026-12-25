//! Map-shape SQL catalogue operations: `make-geometry`, `measure-geometry`,
//! `buffer-geometry`, `transform-geometry`, `overlay-geometry`,
//! `test-geometry-relation`, `geocode-address`, `grid-cell`, `route-network`
//! and `join-spatial`.
//!
//! Shapes are DuckDB `GEOMETRY` values and go through the core `spatial`
//! extension; `grid-cell` adds the community `h3` and `route-network` uses the
//! community `onager` alone. Two rules hold across the family:
//!
//! - Longitude is x and latitude is y. DuckDB 2.0 refuses its earth-surface
//!   functions until `geometry_always_xy` is set, so a step that calls one sets
//!   it ([`XY_ORDER`]), and `ST_Transform` is given the order in its call.
//! - A shape measured on the earth's surface or put in a grid cell must hold
//!   degrees ([`lon_lat`]): DuckDB and `h3` both answer for coordinates off the
//!   earth, with a value that means nothing.

use super::extension_ops::{
    arg_bool, arg_str, check_non_empty_text, check_unique_names, forbid_args, require_arg,
};
use super::table_ops::sql_string;
use super::*;

pub(super) const MAKE_GEOMETRY: &str = "make-geometry";
pub(super) const MEASURE_GEOMETRY: &str = "measure-geometry";
pub(super) const BUFFER_GEOMETRY: &str = "buffer-geometry";
pub(super) const TRANSFORM_GEOMETRY: &str = "transform-geometry";
pub(super) const OVERLAY_GEOMETRY: &str = "overlay-geometry";
pub(super) const TEST_GEOMETRY_RELATION: &str = "test-geometry-relation";
pub(super) const GEOCODE_ADDRESS: &str = "geocode-address";
pub(super) const GRID_CELL: &str = "grid-cell";
pub(super) const ROUTE_NETWORK: &str = "route-network";
pub(super) const JOIN_SPATIAL: &str = "join-spatial";

const GEOMETRY_FORMATS: [&str; 5] = ["coordinates", "wkt", "wkb", "hex_wkb", "geojson"];
const UNREADABLE: [&str; 2] = ["fail", "null"];
const MEASURES: [&str; 4] = ["area", "length", "perimeter", "distance"];
const SURFACES: [&str; 2] = ["plane", "earth"];
const CHANGES: [&str; 6] = [
    "reproject",
    "simplify",
    "repair",
    "centroid",
    "envelope",
    "flip",
];
const OVERLAYS: [&str; 4] = ["intersection", "clip", "difference", "union"];
const RELATIONS: [&str; 5] = [
    "intersects",
    "contains",
    "within",
    "touches",
    "within_distance",
];
const SPATIAL_JOIN_KINDS: [&str; 2] = ["left", "inner"];
const GEOCODE_MODES: [&str; 2] = ["forward", "reverse"];
const ROUTE_MODES: [&str; 2] = ["path", "reach"];

/// Reads every coordinate pair as (longitude, latitude) for the functions that
/// measure on the earth's surface, which DuckDB 2.0 refuses to run until the
/// order is chosen.
const XY_ORDER: &str = "SET geometry_always_xy = true;\n";

/// The street words `geocode-address` writes out in full on both sides before
/// it compares two addresses.
const STREET_WORDS: [(&str, &str); 14] = [
    ("st", "street"),
    ("rd", "road"),
    ("ave", "avenue"),
    ("av", "avenue"),
    ("dr", "drive"),
    ("ln", "lane"),
    ("ct", "court"),
    ("pl", "place"),
    ("sq", "square"),
    ("tce", "terrace"),
    ("cres", "crescent"),
    ("blvd", "boulevard"),
    ("pde", "parade"),
    ("hwy", "highway"),
];

/// The most words a postcode is typed as: `1012PL` is one, `SE-111 22` three.
const POSTCODE_WORDS: usize = 4;

type Arguments = serde_json::Map<String, serde_json::Value>;

// ------------------------------------------------------------ roles

const fn table_role(name: &'static str, description: &'static str) -> Role {
    Role {
        name,
        kind: "table",
        list: false,
        required: true,
        of: None,
        min_items: None,
        description,
    }
}

const fn column_role(description: &'static str) -> Role {
    Role {
        name: "column",
        kind: "column",
        list: false,
        required: false,
        of: Some("table"),
        min_items: None,
        description,
    }
}

const SHAPE_COLUMN: Role =
    column_role("The column of shapes, which the `geometry` argument names.");

// ------------------------------------------------------------ entries

pub(super) const MAKE_GEOMETRY_OP: Operation = Operation {
    long_name: MAKE_GEOMETRY,
    stage: Stage::Model,
    summary: "Makes a column of map shapes from coordinate columns, or from shapes written as well-known text, well-known binary or GeoJSON.",
    reads: &[
        table_role(
            "table",
            "The table holding the coordinates or written shapes.",
        ),
        column_role("The x coordinate or written shape, which `x` or `column` names."),
    ],
    writes: &[STEP_TABLE],
    parameters: make_geometry_parameters,
    sql: make_geometry_sql,
    recognised: None,
    checks: Some(make_geometry_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const MEASURE_GEOMETRY_OP: Operation = Operation {
    long_name: MEASURE_GEOMETRY,
    stage: Stage::Model,
    summary: "Adds the area, length or perimeter of each shape, or its distance to a second shape in the same row, on a flat plane or on the earth's surface.",
    reads: &[
        table_role("table", "The table whose shapes are measured."),
        SHAPE_COLUMN,
    ],
    writes: &[STEP_TABLE],
    parameters: measure_geometry_parameters,
    sql: measure_geometry_sql,
    recognised: None,
    checks: Some(measure_geometry_checks),
    reads_checks: None,
    notes: Some(measure_geometry_notes),
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const BUFFER_GEOMETRY_OP: Operation = Operation {
    long_name: BUFFER_GEOMETRY,
    stage: Stage::Model,
    summary: "Grows each shape outward by a distance, or shrinks it inward by a negative one.",
    reads: &[
        table_role("table", "The table whose shapes are grown or shrunk."),
        SHAPE_COLUMN,
    ],
    writes: &[STEP_TABLE],
    parameters: buffer_geometry_parameters,
    sql: buffer_geometry_sql,
    recognised: None,
    checks: Some(buffer_geometry_checks),
    reads_checks: None,
    notes: Some(buffer_geometry_notes),
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TRANSFORM_GEOMETRY_OP: Operation = Operation {
    long_name: TRANSFORM_GEOMETRY,
    stage: Stage::Model,
    summary: "Changes each shape: moves it to another coordinate system, simplifies or repairs it, takes its centre or bounding box, or swaps its x and y.",
    reads: &[
        table_role("table", "The table whose shapes are changed."),
        SHAPE_COLUMN,
    ],
    writes: &[STEP_TABLE],
    parameters: transform_geometry_parameters,
    sql: transform_geometry_sql,
    recognised: None,
    checks: Some(transform_geometry_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const OVERLAY_GEOMETRY_OP: Operation = Operation {
    long_name: OVERLAY_GEOMETRY,
    stage: Stage::Model,
    summary: "Cuts the shapes of one table by the shapes of another, keeping what they share, what lies outside, or every piece.",
    reads: &[
        table_role("table", "The table whose shapes are cut."),
        SHAPE_COLUMN,
        table_role(
            "other",
            "The table whose shapes do the cutting; `intersection` and `union` bring its columns through under `prefix`.",
        ),
    ],
    writes: &[STEP_TABLE],
    parameters: overlay_geometry_parameters,
    sql: overlay_geometry_sql,
    recognised: None,
    checks: Some(overlay_geometry_checks),
    reads_checks: Some(overlay_geometry_reads_checks),
    notes: None,
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const TEST_GEOMETRY_RELATION_OP: Operation = Operation {
    long_name: TEST_GEOMETRY_RELATION,
    stage: Stage::Model,
    summary: "Flags whether two shapes in the same row intersect, contain, lie within or touch each other, or lie within a distance.",
    reads: &[
        table_role("table", "The table holding both shapes."),
        SHAPE_COLUMN,
    ],
    writes: &[STEP_TABLE],
    parameters: test_geometry_relation_parameters,
    sql: test_geometry_relation_sql,
    recognised: None,
    checks: Some(test_geometry_relation_checks),
    reads_checks: None,
    notes: Some(relation_notes),
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const GEOCODE_ADDRESS_OP: Operation = Operation {
    long_name: GEOCODE_ADDRESS,
    stage: Stage::Model,
    summary: "Finds the point of each written address in a table of addresses you supply, or the nearest address to each point.",
    reads: &[
        table_role("table", "The table of addresses or points to look up."),
        column_role("The written address or point, which `address` or `geometry` names."),
        table_role(
            "addresses",
            "The table of known addresses, one row each with its point.",
        ),
    ],
    writes: &[STEP_TABLE],
    parameters: geocode_address_parameters,
    sql: geocode_address_sql,
    recognised: None,
    checks: Some(geocode_address_checks),
    reads_checks: Some(geocode_address_reads_checks),
    notes: None,
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const GRID_CELL_OP: Operation = Operation {
    long_name: GRID_CELL,
    stage: Stage::Model,
    summary: "Puts each point in a hexagonal H3 grid cell, and can add the cell's outline.",
    reads: &[
        table_role("table", "The table of points."),
        column_role("The column of points, which the `geometry` argument names."),
    ],
    writes: &[STEP_TABLE],
    parameters: grid_cell_parameters,
    sql: grid_cell_sql,
    recognised: None,
    checks: Some(grid_cell_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(grid_cell_extensions),
    extension_hint: Some(ExtensionHint::Fixed(&["h3", "spatial"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const ROUTE_NETWORK_OP: Operation = Operation {
    long_name: ROUTE_NETWORK,
    stage: Stage::Model,
    summary: "Finds the cheapest path between two places over a table of links, or every place reachable from one within a cost.",
    reads: &[
        table_role("table", "The table of links, one row for each."),
        column_role("A `from_column`, `to_column` or `cost_column` of `table`."),
    ],
    writes: &[STEP_TABLE],
    parameters: route_network_parameters,
    sql: route_network_sql,
    recognised: None,
    checks: Some(route_network_checks),
    reads_checks: None,
    notes: None,
    extensions: Some(route_network_extensions),
    extension_hint: Some(ExtensionHint::Fixed(&["onager"])),
    preview_sql: None,
    outputs: None,
};

pub(super) const JOIN_SPATIAL_OP: Operation = Operation {
    long_name: JOIN_SPATIAL,
    stage: Stage::Model,
    summary: "Joins two tables where their shapes intersect, contain, lie within or touch each other, or lie within a distance.",
    reads: &[
        table_role(
            "table",
            "The table joined to `other`, whose columns keep their names.",
        ),
        SHAPE_COLUMN,
        table_role(
            "other",
            "The table joined to `table` by place, whose columns come through under `prefix`.",
        ),
    ],
    writes: &[STEP_TABLE],
    parameters: join_spatial_parameters,
    sql: join_spatial_sql,
    recognised: None,
    checks: Some(join_spatial_checks),
    reads_checks: Some(join_spatial_reads_checks),
    notes: Some(relation_notes),
    extensions: Some(spatial_extension),
    extension_hint: Some(ExtensionHint::Fixed(&["spatial"])),
    preview_sql: None,
    outputs: None,
};

// ------------------------------------------------------------ shared

fn spatial_extension(_recording: &Recording) -> Vec<&'static str> {
    vec!["spatial"]
}

/// The string argument `key`, or the first of `choices`, its default.
fn choice<'a>(arguments: &'a Arguments, key: &str, choices: &[&'static str]) -> &'a str {
    arg_str(arguments, key).unwrap_or(choices[0])
}

/// The number argument `key` as SQL, or `default`.
fn number(arguments: &Arguments, key: &str, default: &str) -> String {
    arguments
        .get(key)
        .map_or_else(|| default.to_string(), ToString::to_string)
}

/// The column argument `key`, or the column called `default`.
fn column_or(arguments: &Arguments, key: &str, default: &str) -> String {
    column_ident(arg_str(arguments, key).unwrap_or(default))
}

/// `shape` as degrees of longitude and latitude: missing when it is empty, and
/// an error when any part of it is off the earth, which is what a projected
/// coordinate read as degrees looks like. DuckDB measures such a shape as `nan`
/// or a meaningless number, and `h3` gives it a cell.
fn lon_lat(shape: &str) -> String {
    format!(
        "CASE WHEN ST_IsEmpty({shape}) THEN NULL \
         WHEN ST_XMin({shape}) < -180 OR ST_XMax({shape}) > 180 \
         OR ST_YMin({shape}) < -90 OR ST_YMax({shape}) > 90 \
         THEN error('a shape has coordinates that are not degrees of longitude (x, -180 to 180) \
         and latitude (y, -90 to 90); reproject it to EPSG:4326 first') \
         ELSE {shape} END"
    )
}

/// `shape`, or missing when it is empty: DuckDB puts an empty shape at no
/// distance from every other, which reads as a perfect match.
fn not_empty(shape: &str) -> String {
    format!("CASE WHEN NOT ST_IsEmpty({shape}) THEN {shape} END")
}

/// A step that keeps every row and column of its table and adds `columns`, each
/// an expression and the name it is given. A name the table already has fails
/// the step, because DuckDB would otherwise keep both under one name.
fn adds_columns(recording: &Recording, prelude: &str, columns: &[(String, String)]) -> String {
    let from = from_ident(recording.on);
    let body = columns
        .iter()
        .enumerate()
        .map(|(i, (expression, _))| format!(",\n       {expression} AS __arc_new_{i}"))
        .collect::<String>();
    let names: Vec<&str> = columns.iter().map(|(_, name)| name.as_str()).collect();
    makes_and_names(
        recording,
        prelude,
        &format!("SELECT *{body}\nFROM {from}"),
        &names,
    )
}

/// The step's table made from `query`, whose columns `__arc_new_0`, `__arc_new_1`
/// and so on are then renamed to `names`, all in one transaction.
fn makes_and_names(recording: &Recording, prelude: &str, query: &str, names: &[&str]) -> String {
    let table = quote_ident(recording.name);
    let renames: String = names
        .iter()
        .enumerate()
        .map(|(i, name)| format!("ALTER TABLE {table} RENAME COLUMN __arc_new_{i} TO {name};\n"))
        .collect();
    format!(
        "{prelude}BEGIN TRANSACTION;\nCREATE OR REPLACE TABLE {table} AS\n{query};\n{renames}COMMIT;\n"
    )
}

/// A step that changes the shapes in `geometry` to `expression`: in place, or in
/// a new column when `into` names one.
fn changes_shape(recording: &Recording, prelude: &str, expression: String) -> String {
    if recording.arguments.contains_key("into") {
        return adds_columns(
            recording,
            prelude,
            &[(expression, recording.column("into"))],
        );
    }
    format!(
        "{prelude}CREATE OR REPLACE TABLE {} AS\nSELECT * REPLACE ({expression} AS {})\nFROM {};\n",
        quote_ident(recording.name),
        recording.column("geometry"),
        from_ident(recording.on),
    )
}

/// The condition `relation` puts between shapes `a` and `b`. On the earth's
/// surface both are points that [`lon_lat`] has already held to degrees.
fn relation_condition(arguments: &Arguments, a: &str, b: &str) -> String {
    let distance = number(arguments, "distance", "0");
    match choice(arguments, "relation", &RELATIONS) {
        "intersects" => format!("ST_Intersects({a}, {b})"),
        "contains" => format!("ST_Contains({a}, {b})"),
        "within" => format!("ST_Within({a}, {b})"),
        "touches" => format!("ST_Touches({a}, {b})"),
        "within_distance" if on_earth(arguments) => {
            format!("ST_Distance_Spheroid({a}, {b}) <= {distance}")
        }
        "within_distance" => format!("ST_DWithin({a}, {b}, {distance})"),
        _ => unreachable!("admitted relation enum"),
    }
}

/// Whether point `b` is close enough in latitude to be within `distance` metres
/// of point `a`. A degree of latitude is at least 110,574 m, so this keeps every
/// pair in range, and it is a range DuckDB can join on without measuring every pair.
fn near_in_latitude(a: &str, b: &str, distance: &str) -> String {
    format!(
        "ST_Y({b}) BETWEEN ST_Y({a}) - {distance} / 110000.0 AND ST_Y({a}) + {distance} / 110000.0"
    )
}

fn on_earth(arguments: &Arguments) -> bool {
    choice(arguments, "surface", &SURFACES) == "earth"
}

fn check_relation(long_name: &str, arguments: &Arguments) -> Result<()> {
    let relation = choice(arguments, "relation", &RELATIONS);
    let context = format!("with `relation` `{relation}`");
    if relation == "within_distance" {
        require_arg(long_name, &context, arguments, "distance")?;
        Ok(())
    } else {
        forbid_args(long_name, &context, arguments, &["distance", "surface"])
    }
}

fn check_text(long_name: &str, arguments: &Arguments, key: &str) -> Result<()> {
    arg_str(arguments, key).map_or(Ok(()), |text| check_non_empty_text(long_name, key, text))
}

fn check_prefix(long_name: &str, arguments: &Arguments) -> Result<()> {
    arg_str(arguments, "prefix").map_or(Ok(()), |prefix| validate_prefix(long_name, prefix))
}

fn check_two_tables(long_name: &str, reads: &Reads, second: &str) -> Result<()> {
    let (table, other) = (reads.one("table"), reads.one(second));
    if table.to_lowercase() == other.to_lowercase() {
        return Err(refused(format!(
            "`{long_name}` reads `{other}` as both `table` and `{second}`; it needs two tables"
        )));
    }
    Ok(())
}

/// Said of a distance or measure taken on a flat plane, which is in whatever
/// unit the coordinates are.
const PLANE_NOTE: &str = "On a flat plane, distances and areas are in the unit of the coordinates: \
     degrees for longitude and latitude.";

fn plane_note(remedy: &str) -> Vec<String> {
    vec![format!("{PLANE_NOTE} {remedy}")]
}

fn relation_notes(arguments: &Arguments) -> Vec<String> {
    if choice(arguments, "relation", &RELATIONS) == "within_distance" && !on_earth(arguments) {
        plane_note(
            "For points in degrees, set `surface` to `earth` to give the distance in metres.",
        )
    } else {
        Vec::new()
    }
}

fn geometry_property(table: &str, description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "x-kind": "column",
        "x-of": [table],
        "description": description,
    })
}

fn new_column_property(description: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "x-kind": "column",
        "x-new": true,
        "description": description,
    })
}

fn relation_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "enum": RELATIONS,
        "default": RELATIONS[0],
        "description": "How the first shape relates to the second: `intersects` (default) shares any point with it, \
            `contains` holds all of it, `within` lies inside it, `touches` meets it at the edge alone, \
            and `within_distance` lies no further than `distance` from it.",
    })
}

fn distance_property() -> serde_json::Value {
    serde_json::json!({
        "type": "number",
        "minimum": 0,
        "description": "The furthest apart two shapes may be, in metres on the `earth` and in the unit of the \
            coordinates on a `plane`. Required for `within_distance`, refused otherwise.",
    })
}

fn relation_surface_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "enum": SURFACES,
        "default": SURFACES[0],
        "description": "Where `within_distance` measures: on a flat `plane` (default), between shapes of any kind, \
            or on the `earth`'s surface, between points in degrees of longitude (x) and latitude (y). \
            Refused for the other relations.",
    })
}

fn prefix_property() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": "What each column of `other` is renamed with, put before its name; `<other>_` by default. \
            A prefix that is empty or holds a `\\` or a control character is refused.",
    })
}

fn closed_object(required: &[&str], properties: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties,
    })
}

// ------------------------------------------------------------ make-geometry

fn make_geometry_parameters() -> serde_json::Value {
    closed_object(
        &[],
        serde_json::json!({
            "format": {
                "type": "string",
                "enum": GEOMETRY_FORMATS,
                "default": GEOMETRY_FORMATS[0],
                "description": "What the shapes are made from: `coordinates` (default, a point from `x` and `y`), \
                    or `column` holding `wkt` (well-known text such as `POINT (1 2)`), `wkb` (well-known binary), \
                    `hex_wkb` (well-known binary as hexadecimal text) or `geojson` (a GeoJSON geometry).",
            },
            "x": geometry_property("table", "The x coordinate or longitude, required for `coordinates`."),
            "y": geometry_property("table", "The y coordinate or latitude, required for `coordinates`."),
            "column": geometry_property("table", "The column holding each shape as text or binary, required for every format but `coordinates`."),
            "crs": {
                "type": "string",
                "description": "The coordinate system the coordinates are already in, such as `EPSG:4326` for longitude \
                    and latitude. It labels the shapes and moves nothing; `transform-geometry` can then reproject them.",
            },
            "unreadable": {
                "type": "string",
                "enum": UNREADABLE,
                "default": UNREADABLE[0],
                "description": "What a value that is not a shape does: `fail` (default) stops the step, and `null` leaves \
                    the shape missing. A missing value always gives a missing shape.",
            },
            "into": new_column_property("The new column of shapes; `geometry` by default."),
        }),
    )
}

fn make_geometry_checks(arguments: &Arguments) -> Result<()> {
    let format = choice(arguments, "format", &GEOMETRY_FORMATS);
    let context = format!("with `format` `{format}`");
    if format == "coordinates" {
        forbid_args(MAKE_GEOMETRY, &context, arguments, &["column"])?;
        require_arg(MAKE_GEOMETRY, &context, arguments, "x")?;
        require_arg(MAKE_GEOMETRY, &context, arguments, "y")?;
    } else {
        forbid_args(MAKE_GEOMETRY, &context, arguments, &["x", "y"])?;
        require_arg(MAKE_GEOMETRY, &context, arguments, "column")?;
    }
    check_text(MAKE_GEOMETRY, arguments, "crs")
}

fn make_geometry_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let column = recording.column("column");
    let lenient = choice(arguments, "unreadable", &UNREADABLE) == "null";
    let mut shape = match choice(arguments, "format", &GEOMETRY_FORMATS) {
        "coordinates" => {
            let x = format!("CAST({} AS DOUBLE)", recording.column("x"));
            let y = format!("CAST({} AS DOUBLE)", recording.column("y"));
            // DuckDB refuses `error` inside the `TRY` a lenient step wraps this in.
            let refuse = if lenient {
                String::new()
            } else {
                format!(
                    " WHEN {x} IS NOT NULL AND {y} IS NOT NULL \
                     THEN error('a coordinate is infinite or not a number, so it makes no point')"
                )
            };
            format!("CASE WHEN isfinite({x}) AND isfinite({y}) THEN ST_Point({x}, {y}){refuse} END")
        }
        "wkt" => format!("ST_GeomFromText(CAST({column} AS VARCHAR))"),
        "wkb" => format!("ST_GeomFromWKB({column})"),
        "hex_wkb" => format!("ST_GeomFromHEXWKB({column})"),
        "geojson" => format!("ST_GeomFromGeoJSON(CAST({column} AS VARCHAR))"),
        _ => unreachable!("admitted geometry format enum"),
    };
    if lenient {
        shape = format!("TRY({shape})");
    }
    if let Some(crs) = arg_str(arguments, "crs") {
        shape = format!("ST_SetCRS({shape}, {})", sql_string(crs));
    }
    adds_columns(
        recording,
        &load_extensions_sql(&["spatial"]),
        &[(shape, column_or(arguments, "into", "geometry"))],
    )
}

// ------------------------------------------------------------ measure-geometry

fn measure_geometry_parameters() -> serde_json::Value {
    closed_object(
        &["geometry"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of shapes to measure."),
            "measure": {
                "type": "string",
                "enum": MEASURES,
                "default": MEASURES[0],
                "description": "What to measure: `area` (default, zero for a line or point), `length` (of a line, zero for an \
                    area), `perimeter` (of an area, zero for a line), or `distance` to the shape in `other_geometry`.",
            },
            "surface": {
                "type": "string",
                "enum": SURFACES,
                "default": SURFACES[0],
                "description": "Where to measure: on a flat `plane` (default), in the unit of the coordinates, or on the \
                    `earth`'s surface (the WGS84 ellipsoid), in metres and square metres from degrees of longitude (x) and \
                    latitude (y). A `distance` on the `earth` is between points.",
            },
            "other_geometry": geometry_property("table", "The second shape in the row, required for `distance` and refused otherwise."),
            "into": new_column_property("The new column of measures; named after the measure by default."),
        }),
    )
}

fn measure_geometry_checks(arguments: &Arguments) -> Result<()> {
    let measure = choice(arguments, "measure", &MEASURES);
    let context = format!("with `measure` `{measure}`");
    if measure == "distance" {
        require_arg(MEASURE_GEOMETRY, &context, arguments, "other_geometry").map(|_| ())
    } else {
        forbid_args(MEASURE_GEOMETRY, &context, arguments, &["other_geometry"])
    }
}

fn measure_geometry_notes(arguments: &Arguments) -> Vec<String> {
    if on_earth(arguments) {
        Vec::new()
    } else {
        plane_note("For shapes in degrees, set `surface` to `earth` to measure in metres.")
    }
}

fn measure_geometry_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let earth = on_earth(arguments);
    let measure = choice(arguments, "measure", &MEASURES);
    let shape = |key: &str| {
        let column = recording.column(key);
        if earth {
            lon_lat(&column)
        } else if measure == "distance" {
            not_empty(&column)
        } else {
            column
        }
    };
    let function = match measure {
        "area" => "ST_Area",
        "length" => "ST_Length",
        "perimeter" => "ST_Perimeter",
        "distance" => "ST_Distance",
        _ => unreachable!("admitted measure enum"),
    };
    let suffix = if earth { "_Spheroid" } else { "" };
    let mut operands = shape("geometry");
    if measure == "distance" {
        operands = format!("{operands}, {}", shape("other_geometry"));
    }
    let mut prelude = load_extensions_sql(&["spatial"]);
    if earth {
        prelude.push_str(XY_ORDER);
    }
    adds_columns(
        recording,
        &prelude,
        &[(
            format!("{function}{suffix}({operands})"),
            column_or(arguments, "into", measure),
        )],
    )
}

// ------------------------------------------------------------ buffer-geometry

fn buffer_geometry_parameters() -> serde_json::Value {
    closed_object(
        &["geometry", "distance"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of shapes to grow or shrink."),
            "distance": {
                "type": "number",
                "description": "How far to grow each shape outward, in the unit of the coordinates; a negative distance \
                    shrinks an area inward. For metres, reproject the shapes to a system in metres first.",
            },
            "segments": {
                "type": "integer",
                "minimum": 1,
                "maximum": 1000,
                "default": 8,
                "description": "How many straight pieces draw each quarter of a circle; more is rounder and slower.",
            },
            "into": new_column_property("A new column for the grown shapes; without it they replace the shapes in `geometry`."),
        }),
    )
}

fn buffer_geometry_checks(arguments: &Arguments) -> Result<()> {
    if arguments
        .get("distance")
        .and_then(serde_json::Value::as_f64)
        == Some(0.0)
    {
        return Err(refused(format!(
            "the argument `distance` of `{BUFFER_GEOMETRY}` is 0, which changes no shape"
        )));
    }
    Ok(())
}

fn buffer_geometry_notes(_arguments: &Arguments) -> Vec<String> {
    plane_note(
        "To buffer by metres, first use `transform-geometry` to reproject to a system in metres.",
    )
}

fn buffer_geometry_sql(recording: &Recording) -> String {
    let shape = recording.column("geometry");
    let distance = number(recording.arguments, "distance", "0");
    let segments = number(recording.arguments, "segments", "8");
    changes_shape(
        recording,
        &load_extensions_sql(&["spatial"]),
        format!("ST_Buffer({shape}, {distance}, {segments})"),
    )
}

// ------------------------------------------------------------ transform-geometry

fn transform_geometry_parameters() -> serde_json::Value {
    closed_object(
        &["geometry", "change"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of shapes to change."),
            "change": {
                "type": "string",
                "enum": CHANGES,
                "description": "What to do to each shape: `reproject` it to the coordinate system `to_crs`, `simplify` it by \
                    dropping points closer to the line than `tolerance`, `repair` one that crosses itself, or replace it with \
                    its `centroid` (centre point) or `envelope` (bounding box), or `flip` its x and y.",
            },
            "to_crs": {
                "type": "string",
                "description": "The coordinate system to reproject to, such as `EPSG:3857`. Required for `reproject`, refused \
                    otherwise. Longitude or easting is always x.",
            },
            "from_crs": {
                "type": "string",
                "description": "The coordinate system the shapes are in, such as `EPSG:4326`, for `reproject`; without it, the \
                    one the column was labelled with when the shapes were made.",
            },
            "tolerance": {
                "type": "number",
                "exclusiveMinimum": 0,
                "description": "How far a simplified line may move, in the unit of the coordinates. Required for `simplify`, \
                    refused otherwise.",
            },
            "into": new_column_property("A new column for the changed shapes; without it they replace the shapes in `geometry`."),
        }),
    )
}

fn transform_geometry_checks(arguments: &Arguments) -> Result<()> {
    let change = arg_str(arguments, "change").unwrap_or_default();
    let context = format!("with `change` `{change}`");
    if change == "reproject" {
        require_arg(TRANSFORM_GEOMETRY, &context, arguments, "to_crs")?;
    } else {
        forbid_args(
            TRANSFORM_GEOMETRY,
            &context,
            arguments,
            &["to_crs", "from_crs"],
        )?;
    }
    if change == "simplify" {
        require_arg(TRANSFORM_GEOMETRY, &context, arguments, "tolerance")?;
    } else {
        forbid_args(TRANSFORM_GEOMETRY, &context, arguments, &["tolerance"])?;
    }
    check_text(TRANSFORM_GEOMETRY, arguments, "to_crs")?;
    check_text(TRANSFORM_GEOMETRY, arguments, "from_crs")
}

fn transform_geometry_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let shape = recording.column("geometry");
    let changed = match recording.text("change") {
        "reproject" => {
            let to = sql_string(recording.text("to_crs"));
            // Labelled with the new system, so a later step can tell which it is in.
            match arg_str(arguments, "from_crs") {
                Some(from) => format!(
                    "ST_SetCRS(ST_Transform({shape}, {}, {to}, always_xy := true), {to})",
                    sql_string(from)
                ),
                None => format!("ST_Transform({shape}, {to}, always_xy := true)"),
            }
        }
        "simplify" => format!(
            "ST_SimplifyPreserveTopology({shape}, {})",
            number(arguments, "tolerance", "0")
        ),
        "repair" => format!("ST_MakeValid({shape})"),
        "centroid" => format!("ST_Centroid({shape})"),
        "envelope" => format!("ST_Envelope({shape})"),
        "flip" => format!("ST_FlipCoordinates({shape})"),
        _ => unreachable!("admitted change enum"),
    };
    changes_shape(recording, &load_extensions_sql(&["spatial"]), changed)
}

// ------------------------------------------------------------ overlay-geometry

fn overlay_geometry_parameters() -> serde_json::Value {
    closed_object(
        &["geometry"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of shapes of `table`, which holds each piece in the result."),
            "other_geometry": geometry_property("other", "The column of shapes of `other`; the same name as `geometry` by default."),
            "kind": {
                "type": "string",
                "enum": OVERLAYS,
                "default": OVERLAYS[0],
                "description": "Which pieces to keep: `intersection` (default) gives one row for each pair of shapes that overlap, \
                    holding the part they share and the columns of both; `clip` keeps the part of each shape of `table` that lies \
                    inside any shape of `other`; `difference` keeps the part that lies outside all of them; and `union` gives every \
                    `intersection` piece and then what is left of each table. A shape with no such part is left out, and an area \
                    that only shares an edge or a corner does not overlap.",
            },
            "prefix": prefix_property(),
        }),
    )
}

fn overlay_geometry_checks(arguments: &Arguments) -> Result<()> {
    let kind = choice(arguments, "kind", &OVERLAYS);
    if matches!(kind, "clip" | "difference") {
        let context = format!("with `kind` `{kind}`, which keeps the columns of `table` alone,");
        forbid_args(OVERLAY_GEOMETRY, &context, arguments, &["prefix"])?;
    }
    check_prefix(OVERLAY_GEOMETRY, arguments)
}

fn overlay_geometry_reads_checks(reads: &Reads, _arguments: &Arguments) -> Result<()> {
    check_two_tables(OVERLAY_GEOMETRY, reads, "other")
}

/// The fewest dimensions the part `a` and `b` share must have to count as an
/// overlap: that of the smaller shape, so two areas that share only an edge do
/// not overlap, except that two lines overlap at the point where they cross.
fn least_dimension(a: &str, b: &str) -> String {
    format!(
        "CASE WHEN ST_Dimension({a}) = 1 AND ST_Dimension({b}) = 1 THEN 0 \
         ELSE least(ST_Dimension({a}), ST_Dimension({b})) END"
    )
}

fn overlay_geometry_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let step = quote_ident(recording.name);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let g = recording.column("geometry");
    let h = column_or(arguments, "other_geometry", recording.text("geometry"));
    let prefix = join_prefix(arguments.get("prefix"), other);

    // Rows are joined back by number, so each table is numbered once.
    let rows = format!(
        "__arc_left AS MATERIALIZED (SELECT *, row_number() OVER () AS __arc_row FROM {t}),\n     \
         __arc_right AS MATERIALIZED (SELECT *, row_number() OVER () AS __arc_row FROM {o})"
    );
    // Every shape of one table with the shapes of the other that meet it, as one.
    let cover = |name: &str, side: &str, shape: &str, by: &str, by_shape: &str| {
        format!(
            "{name} AS (\n       \
               SELECT {side}.__arc_row, ST_Union_Agg({by}.{by_shape}) AS __arc_cover\n       \
               FROM {side} JOIN {by} ON ST_Intersects({side}.{shape}, {by}.{by_shape})\n       \
               GROUP BY {side}.__arc_row)"
        )
    };
    let other_columns = format!("COLUMNS(__arc_right.* EXCLUDE (__arc_row)) AS '{prefix}\\0'");
    let shared = format!(
        "__arc_shared AS (\n       \
           SELECT __arc_left.* EXCLUDE (__arc_row) REPLACE (\n                \
             ST_CollectionExtract(ST_Intersection(__arc_left.{g}, __arc_right.{h})) AS {g}),\n              \
             {other_columns},\n              \
             {} AS __arc_least\n       \
           FROM __arc_left JOIN __arc_right ON ST_Intersects(__arc_left.{g}, __arc_right.{h}))",
        least_dimension(&format!("__arc_left.{g}"), &format!("__arc_right.{h}")),
    );
    let keep_shared = format!(
        "SELECT * EXCLUDE (__arc_least)\nFROM __arc_shared\n\
         WHERE NOT ST_IsEmpty({g}) AND ST_Dimension({g}) >= __arc_least"
    );
    let outside = |side: &str, shape: &str| {
        format!(
            "CASE WHEN __arc_cover IS NULL THEN {side}.{shape} \
             ELSE ST_Difference({side}.{shape}, __arc_cover) END"
        )
    };
    let some_left = |side: &str, shape: &str| {
        format!("__arc_cover IS NULL OR NOT ST_IsEmpty(ST_Difference({side}.{shape}, __arc_cover))")
    };
    // What is left of `side`, with `more` columns from the tables `joined` adds.
    let remainder = |side: &str, shape: &str, more: &str, joined: &str| {
        format!(
            "SELECT __arc_left.* EXCLUDE (__arc_row) REPLACE ({} AS {g}){more}\n\
             FROM {side} LEFT JOIN {side}_cover USING (__arc_row){joined}\n\
             WHERE {}",
            outside(side, shape),
            some_left(side, shape),
        )
    };
    let left_cover = cover("__arc_left_cover", "__arc_left", &g, "__arc_right", &h);

    let query = match choice(arguments, "kind", &OVERLAYS) {
        "intersection" => format!("WITH {rows},\n     {shared}\n{keep_shared}"),
        "clip" => format!(
            "WITH {rows},\n     {left_cover},\n     \
             __arc_clipped AS (\n       \
               SELECT __arc_left.* EXCLUDE (__arc_row) REPLACE (\n                \
                 ST_CollectionExtract(ST_Intersection(__arc_left.{g}, __arc_cover)) AS {g}),\n              \
                 {} AS __arc_least\n       \
               FROM __arc_left JOIN __arc_left_cover USING (__arc_row))\n\
             SELECT * EXCLUDE (__arc_least)\nFROM __arc_clipped\n\
             WHERE NOT ST_IsEmpty({g}) AND ST_Dimension({g}) >= __arc_least",
            least_dimension(&format!("__arc_left.{g}"), "__arc_cover"),
        ),
        "difference" => format!(
            "WITH {rows},\n     {left_cover}\n{}",
            remainder("__arc_left", &g, "", ""),
        ),
        // Every part lists the columns of both tables in one order, and is matched
        // by position: a prefixed name `table` already has is given a suffix in the
        // first part alone, so by name `other`'s values would land in `table`'s
        // column. Joining on `false` fills the absent table's columns with NULL.
        "union" => format!(
            "WITH {rows},\n     {shared},\n     {left_cover},\n     {}\n\
             {keep_shared}\nUNION ALL\n{}\nUNION ALL\n{}",
            cover("__arc_right_cover", "__arc_right", &h, "__arc_left", &g),
            remainder(
                "__arc_left",
                &g,
                &format!(",\n       {other_columns}"),
                "\nLEFT JOIN __arc_right ON false",
            ),
            remainder(
                "__arc_right",
                &h,
                &format!(",\n       {other_columns}"),
                "\nLEFT JOIN __arc_left ON false",
            ),
        ),
        _ => unreachable!("admitted overlay enum"),
    };
    // What is added beside each table's own columns: `other`'s are prefixed by the time
    // the least dimension joins them.
    let (on_table, on_other): (&[&str], &[&str]) = match choice(arguments, "kind", &OVERLAYS) {
        "intersection" => (&["__arc_row", "__arc_least"], &["__arc_row"]),
        "clip" => (&["__arc_row", "__arc_cover", "__arc_least"], &["__arc_row"]),
        "difference" => (&["__arc_row", "__arc_cover"], &["__arc_row"]),
        _ => (
            &["__arc_row", "__arc_cover", "__arc_least"],
            &["__arc_row", "__arc_cover"],
        ),
    };
    let guard = refuse_working_columns(
        OVERLAY_GEOMETRY,
        &[(recording.on, on_table), (other, on_other)],
    );
    format!(
        "{}{guard}CREATE OR REPLACE TABLE {step} AS\n{query};\n",
        load_extensions_sql(&["spatial"])
    )
}

// ------------------------------------------------------------ test-geometry-relation

fn test_geometry_relation_parameters() -> serde_json::Value {
    closed_object(
        &["geometry", "other_geometry"],
        serde_json::json!({
            "geometry": geometry_property("table", "The first shape in the row."),
            "other_geometry": geometry_property("table", "The second shape in the row."),
            "relation": relation_property(),
            "distance": distance_property(),
            "surface": relation_surface_property(),
            "into": new_column_property("The new true or false column, missing where either shape is; named after the relation by default."),
        }),
    )
}

fn test_geometry_relation_checks(arguments: &Arguments) -> Result<()> {
    check_relation(TEST_GEOMETRY_RELATION, arguments)
}

fn test_geometry_relation_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let earth = on_earth(arguments);
    let shape = |key: &str| {
        let column = recording.column(key);
        if earth { lon_lat(&column) } else { column }
    };
    let mut prelude = load_extensions_sql(&["spatial"]);
    if earth {
        prelude.push_str(XY_ORDER);
    }
    adds_columns(
        recording,
        &prelude,
        &[(
            relation_condition(arguments, &shape("geometry"), &shape("other_geometry")),
            column_or(arguments, "into", choice(arguments, "relation", &RELATIONS)),
        )],
    )
}

// ------------------------------------------------------------ geocode-address

fn geocode_address_parameters() -> serde_json::Value {
    closed_object(
        &["address_columns", "address_geometry"],
        serde_json::json!({
            "mode": {
                "type": "string",
                "enum": GEOCODE_MODES,
                "default": GEOCODE_MODES[0],
                "description": "`forward` (default) finds the point of each written `address`; `reverse` finds the nearest address \
                    to each point in `geometry`. Every row of `table` is kept, with nothing filled in where none is found.",
            },
            "address": geometry_property("table", "The written address to look up, required for `forward`."),
            "geometry": geometry_property("table", "The point to look up, in degrees of longitude (x) and latitude (y), required for `reverse`."),
            "address_columns": {
                "type": "array",
                "minItems": 1,
                "items": { "type": "string", "x-kind": "column", "x-of": ["addresses"] },
                "description": "The columns of `addresses` that make up a written address, in the order it is written, such as number, \
                    street and city. Letter case, accents, punctuation and common short forms (`St` for `Street`) make no difference.",
            },
            "address_geometry": geometry_property("addresses", "The point of each known address; for `reverse`, in degrees of longitude (x) and latitude (y)."),
            "postcode_column": geometry_property("addresses", "The postcode of each known address, for `forward`. An address not found as written then takes the centre of the known addresses in the postcode it ends with."),
            "max_distance": {
                "type": "number",
                "exclusiveMinimum": 0,
                "default": 100,
                "description": "The furthest an address may be from the point, in metres, for `reverse`.",
            },
            "into": new_column_property("The new column holding what was found; `geometry` by default for `forward` and `address` for `reverse`."),
            "matched_on_column": new_column_property("The new column saying whether a `forward` match was on the `address` or its `postcode`; `matched_on` by default."),
            "match_count_column": new_column_property("The new column counting the known addresses a `forward` match is the centre of; `match_count` by default. More than one for an `address` means it is listed more than once."),
            "distance_column": new_column_property("The new column holding the metres to the address found by `reverse`; `distance` by default."),
        }),
    )
}

fn geocode_address_checks(arguments: &Arguments) -> Result<()> {
    let mode = choice(arguments, "mode", &GEOCODE_MODES);
    let context = format!("with `mode` `{mode}`");
    let forward_only = [
        "address",
        "postcode_column",
        "matched_on_column",
        "match_count_column",
    ];
    let reverse_only = ["geometry", "max_distance", "distance_column"];
    // Each new column with the name it takes when none is given, which can clash too.
    let (needed, refused_here, new_columns): (_, &[&str], &[(&str, &str)]) = if mode == "forward" {
        (
            "address",
            &reverse_only,
            &[
                ("into", "geometry"),
                ("matched_on_column", "matched_on"),
                ("match_count_column", "match_count"),
            ],
        )
    } else {
        (
            "geometry",
            &forward_only,
            &[("into", "address"), ("distance_column", "distance")],
        )
    };
    forbid_args(GEOCODE_ADDRESS, &context, arguments, refused_here)?;
    require_arg(GEOCODE_ADDRESS, &context, arguments, needed)?;
    check_unique_names(
        GEOCODE_ADDRESS,
        "address_columns",
        &string_list(arguments, "address_columns"),
    )?;
    let named: Vec<&str> = new_columns
        .iter()
        .map(|(key, default)| arg_str(arguments, key).unwrap_or(default))
        .collect();
    check_unique_names(GEOCODE_ADDRESS, "the new columns", &named)
}

fn geocode_address_reads_checks(reads: &Reads, _arguments: &Arguments) -> Result<()> {
    check_two_tables(GEOCODE_ADDRESS, reads, "addresses")
}

/// `text` as its words alone: lower case, without accents, apostrophes or
/// punctuation, and one space between words.
fn plain_words(text: &str) -> String {
    format!(
        "trim(regexp_replace(regexp_replace(\
         lower(strip_accents(CAST({text} AS VARCHAR))), '[''’]', '', 'g'), \
         '[^\\p{{L}}\\p{{N}}]+', ' ', 'g'))"
    )
}

/// The [`plain_words`] of `text` with the short forms in [`STREET_WORDS`] written
/// out, for comparing two addresses.
fn address_words(text: &str) -> String {
    let cases: String = STREET_WORDS
        .iter()
        .map(|(short, long)| format!(" WHEN '{short}' THEN '{long}'"))
        .collect();
    format!(
        "array_to_string(list_transform(string_split({}, ' '), \
         lambda __arc_word: CASE __arc_word{cases} ELSE __arc_word END), ' ')",
        plain_words(text)
    )
}

fn geocode_address_sql(recording: &Recording) -> String {
    if choice(recording.arguments, "mode", &GEOCODE_MODES) == "forward" {
        geocode_forward_sql(recording)
    } else {
        geocode_reverse_sql(recording)
    }
}

/// The known address as it is written, from its `address_columns`.
fn written_address(recording: &Recording) -> String {
    let columns: Vec<String> = string_list(recording.arguments, "address_columns")
        .into_iter()
        .map(column_ident)
        .collect();
    format!("concat_ws(' ', {})", columns.join(", "))
}

fn geocode_forward_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let (t, known) = (
        from_ident(recording.on),
        from_ident(recording.reads.one("addresses")),
    );
    let at = recording.column("address_geometry");
    // A postcode is compared without its space, since it is often typed so, and
    // without writing out short forms: `1012 PL` is no `place`.
    let postcode = arguments.get("postcode_column").map_or_else(
        || "CAST(NULL AS VARCHAR)".to_string(),
        |_| {
            format!(
                "replace({}, ' ', '')",
                plain_words(&recording.column("postcode_column"))
            )
        },
    );
    // An asked address may end with its postcode, typed as one word or as several, so
    // each of its last few words, run together, is tried as one. The most come first, so
    // `100-0001` is not taken for another country's `0001`.
    let (mut found, mut by_postcode) = (vec!["__arc_a".to_string()], Vec::new());
    let mut joins = String::new();
    for n in (1..=POSTCODE_WORDS).rev() {
        joins.push_str(&format!(
            "\nLEFT JOIN __arc_by_full AS __arc_f{n}\n  \
               ON __arc_f{n}.__arc_text = array_to_string(string_split(__arc_asked.__arc_text, ' ')[:-{}], ' ')\n \
               AND __arc_f{n}.__arc_postcode = array_to_string(__arc_asked.__arc_words[-{n}:], '')\n\
             LEFT JOIN __arc_by_postcode AS __arc_p{n}\n  \
               ON __arc_p{n}.__arc_postcode = array_to_string(__arc_asked.__arc_words[-{n}:], '')",
            n + 1
        ));
        found.push(format!("__arc_f{n}"));
        by_postcode.push(format!("__arc_p{n}"));
    }
    let first = |matches: &[String], column: &str| {
        let columns: Vec<String> = matches.iter().map(|m| format!("{m}.{column}")).collect();
        format!("coalesce({})", columns.join(", "))
    };
    let every = [&found[..], &by_postcode[..]].concat();
    let middle = "ST_Centroid(ST_Collect(list(__arc_at))) AS __arc_at, count(*) AS __arc_n";
    let query = format!(
        "WITH __arc_known AS (\n       \
           SELECT {} AS __arc_text, {postcode} AS __arc_postcode, {at} AS __arc_at\n       \
           FROM {known}\n       \
           WHERE {at} IS NOT NULL AND NOT ST_IsEmpty({at})),\n     \
         __arc_by_address AS (\n       \
           SELECT __arc_text, {middle}\n       \
           FROM __arc_known WHERE __arc_text <> '' GROUP BY __arc_text),\n     \
         __arc_by_full AS (\n       \
           SELECT __arc_text, __arc_postcode, {middle}\n       \
           FROM __arc_known WHERE __arc_text <> '' AND __arc_postcode <> '' GROUP BY __arc_text, __arc_postcode),\n     \
         __arc_by_postcode AS (\n       \
           SELECT __arc_postcode, {middle}\n       \
           FROM __arc_known WHERE __arc_postcode <> '' GROUP BY __arc_postcode),\n     \
         __arc_asked AS (\n       \
           SELECT *, {} AS __arc_text, string_split({}, ' ') AS __arc_words\n       \
           FROM {t})\n\
         SELECT __arc_asked.* EXCLUDE (__arc_text, __arc_words),\n       \
           {} AS __arc_new_0,\n       \
           CASE WHEN {} IS NOT NULL THEN 'address'\n            \
                WHEN {} IS NOT NULL THEN 'postcode' END AS __arc_new_1,\n       \
           {} AS __arc_new_2\n\
         FROM __arc_asked\n\
         LEFT JOIN __arc_by_address AS __arc_a ON __arc_a.__arc_text = __arc_asked.__arc_text{joins}",
        address_words(&written_address(recording)),
        address_words(&recording.column("address")),
        plain_words(&recording.column("address")),
        first(&every, "__arc_at"),
        first(&found, "__arc_n"),
        first(&by_postcode, "__arc_n"),
        first(&every, "__arc_n"),
    );
    let guard = refuse_working_columns(
        GEOCODE_ADDRESS,
        &[(recording.on, &["__arc_text", "__arc_words"])],
    );
    makes_and_names(
        recording,
        &format!("{}{guard}", load_extensions_sql(&["spatial"])),
        &query,
        &[
            &column_or(arguments, "into", "geometry"),
            &column_or(arguments, "matched_on_column", "matched_on"),
            &column_or(arguments, "match_count_column", "match_count"),
        ],
    )
}

fn geocode_reverse_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let (t, known) = (
        from_ident(recording.on),
        from_ident(recording.reads.one("addresses")),
    );
    let max = number(arguments, "max_distance", "100");
    let query = format!(
        "WITH __arc_known AS (\n       \
           SELECT {} AS __arc_text, {} AS __arc_at\n       \
           FROM {known}\n       \
           WHERE {} <> ''),\n     \
         __arc_asked AS MATERIALIZED (\n       \
           SELECT *, {} AS __arc_at, row_number() OVER () AS __arc_row\n       \
           FROM {t}),\n     \
         __arc_near AS (\n       \
           SELECT __arc_asked.__arc_row,\n              \
             min({{'metres': ST_Distance_Spheroid(__arc_asked.__arc_at, __arc_known.__arc_at), \
         'address': __arc_known.__arc_text}}) AS __arc_found\n       \
           FROM __arc_asked JOIN __arc_known\n         \
             ON {}\n        \
             AND ST_Distance_Spheroid(__arc_asked.__arc_at, __arc_known.__arc_at) <= {max}\n       \
           GROUP BY __arc_asked.__arc_row)\n\
         SELECT __arc_asked.* EXCLUDE (__arc_at, __arc_row),\n       \
           __arc_found.address AS __arc_new_0,\n       \
           __arc_found.metres AS __arc_new_1\n\
         FROM __arc_asked LEFT JOIN __arc_near USING (__arc_row)",
        written_address(recording),
        lon_lat(&recording.column("address_geometry")),
        plain_words(&written_address(recording)),
        lon_lat(&recording.column("geometry")),
        near_in_latitude("__arc_asked.__arc_at", "__arc_known.__arc_at", &max),
    );
    let guard = refuse_working_columns(
        GEOCODE_ADDRESS,
        &[(recording.on, &["__arc_at", "__arc_row"])],
    );
    makes_and_names(
        recording,
        &format!("{}{XY_ORDER}{guard}", load_extensions_sql(&["spatial"])),
        &query,
        &[
            &column_or(arguments, "into", "address"),
            &column_or(arguments, "distance_column", "distance"),
        ],
    )
}

// ------------------------------------------------------------ grid-cell

fn grid_cell_parameters() -> serde_json::Value {
    closed_object(
        &["geometry", "resolution"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of points, in degrees of longitude (x) and latitude (y)."),
            "resolution": {
                "type": "integer",
                "minimum": 0,
                "maximum": 15,
                "description": "How fine the grid is, from 0 (cells about 4,250,000 square kilometres) to 15 (about 1 square metre); \
                    5 is about 250 square kilometres, 7 about 5, and 9 about 0.1. Each step is about seven times finer.",
            },
            "into": new_column_property("The new column holding each point's H3 cell, as its usual hexadecimal text; `cell` by default."),
            "boundary_column": new_column_property("A second new column holding the cell's outline as a shape, for a map; left out when not given."),
        }),
    )
}

fn grid_cell_checks(arguments: &Arguments) -> Result<()> {
    let names: Vec<&str> = [
        Some(arg_str(arguments, "into").unwrap_or("cell")),
        arg_str(arguments, "boundary_column"),
    ]
    .into_iter()
    .flatten()
    .collect();
    check_unique_names(GRID_CELL, "the new columns", &names)
}

fn grid_cell_extensions(_recording: &Recording) -> Vec<&'static str> {
    vec!["h3", "spatial"]
}

fn grid_cell_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let point = lon_lat(&recording.column("geometry"));
    let resolution = number(arguments, "resolution", "0");
    let cell = format!("h3_latlng_to_cell_string(ST_Y({point}), ST_X({point}), {resolution})");
    let mut columns = vec![(cell.clone(), column_or(arguments, "into", "cell"))];
    if arguments.contains_key("boundary_column") {
        columns.push((
            format!("ST_GeomFromText(h3_cell_to_boundary_wkt({cell}))"),
            recording.column("boundary_column"),
        ));
    }
    adds_columns(
        recording,
        &load_extensions_sql(&grid_cell_extensions(recording)),
        &columns,
    )
}

// ------------------------------------------------------------ route-network

fn route_network_parameters() -> serde_json::Value {
    closed_object(
        &["from_column", "to_column", "start"],
        serde_json::json!({
            "from_column": geometry_property("table", "The place each link starts at."),
            "to_column": geometry_property("table", "The place each link ends at. Must differ from `from_column`."),
            "cost_column": geometry_property("table", "What each link costs to follow, such as its length or time, zero or more; 1 for every link by default, which finds the fewest links. A link with no cost, or missing an end, is not followed, and the cheapest of several links between the same places is."),
            "directed": {
                "type": "boolean",
                "default": true,
                "description": "Whether a link is followed only from `from_column` to `to_column` (`true`, default) or both ways (`false`).",
            },
            "mode": {
                "type": "string",
                "enum": ROUTE_MODES,
                "default": ROUTE_MODES[0],
                "description": "`path` (default) gives the cheapest path from `start` to `end`, one row for each place on it in order \
                    (`step`, `place`, `cost` of the link into it and `total_cost`), and no rows when there is none; `reach` gives every \
                    place that can be reached from `start` (`place`, `total_cost` and the number of `links`).",
            },
            "start": {
                "type": "string",
                "x-kind": "expression",
                "description": "The place to start from, as a SQL literal such as `'Central'` or `1`. A place on no link fails the step.",
            },
            "end": {
                "type": "string",
                "x-kind": "expression",
                "description": "The place to reach, as a SQL literal, required for `path` and refused for `reach`. A place on no link fails the step.",
            },
            "max_cost": {
                "type": "number",
                "minimum": 0,
                "description": "The most a place may cost to reach, for `reach`; no limit by default.",
            },
        }),
    )
}

fn route_network_checks(arguments: &Arguments) -> Result<()> {
    let mode = choice(arguments, "mode", &ROUTE_MODES);
    let context = format!("with `mode` `{mode}`");
    if mode == "path" {
        require_arg(ROUTE_NETWORK, &context, arguments, "end")?;
        forbid_args(ROUTE_NETWORK, &context, arguments, &["max_cost"])?;
    } else {
        forbid_args(ROUTE_NETWORK, &context, arguments, &["end"])?;
    }
    let text = |key| arg_str(arguments, key).unwrap_or_default();
    if text("from_column").to_lowercase() == text("to_column").to_lowercase() {
        return Err(refused(format!(
            "`{ROUTE_NETWORK}` reads `{}` as both `from_column` and `to_column`; a link has two ends",
            text("to_column")
        )));
    }
    Ok(())
}

fn route_network_extensions(_recording: &Recording) -> Vec<&'static str> {
    vec!["onager"]
}

/// `onager_pth_dijkstra` gives the cost of reaching each node and not the path,
/// takes whole-number nodes and a constant source, and of several links between
/// the same two nodes follows the last rather than the cheapest. So the step
/// numbers the places with the start as 0, keeps the cheapest link of each pair,
/// and reads the path off the links that lie on a cheapest route: a second search
/// over those alone counts the links from the start, and each place's link back
/// is from one a single link nearer. Counting links, not comparing costs, is
/// what keeps the walk back from circling between places joined at no cost.
fn route_network_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let step = quote_ident(recording.name);
    let from = from_ident(recording.on);
    let (a, b) = (
        recording.column("from_column"),
        recording.column("to_column"),
    );
    let cost = arguments.get("cost_column").map_or_else(
        || "CAST(1 AS DOUBLE)".to_string(),
        |_| format!("CAST({} AS DOUBLE)", recording.column("cost_column")),
    );
    let start = recording.text("start");
    let back = if arg_bool(arguments, "directed", true) {
        String::new()
    } else {
        "\n             UNION ALL\n             \
         SELECT __arc_v, __arc_u, __arc_cost FROM __arc_numbered"
            .to_string()
    };
    let search = format!(
        "__arc_links AS (\n       \
           SELECT {a} AS __arc_a, {b} AS __arc_b, {cost} AS __arc_cost\n       \
           FROM {from}\n       \
           WHERE {a} IS NOT NULL AND {b} IS NOT NULL AND isfinite({cost})),\n     \
         __arc_places AS MATERIALIZED (\n       \
           SELECT __arc_place, CASE WHEN __arc_place = ({start}) THEN 0\n              \
             ELSE row_number() OVER (ORDER BY __arc_place) END AS __arc_id\n       \
           FROM (SELECT __arc_a AS __arc_place FROM __arc_links UNION SELECT __arc_b FROM __arc_links)),\n     \
         __arc_numbered AS (\n       \
           SELECT __arc_f.__arc_id AS __arc_u, __arc_t.__arc_id AS __arc_v, __arc_cost\n       \
           FROM __arc_links\n       \
           JOIN __arc_places AS __arc_f ON __arc_f.__arc_place = __arc_links.__arc_a\n       \
           JOIN __arc_places AS __arc_t ON __arc_t.__arc_place = __arc_links.__arc_b),\n     \
         __arc_edges AS MATERIALIZED (\n       \
           SELECT __arc_u, __arc_v, min(__arc_cost) AS __arc_cost\n       \
           FROM (SELECT __arc_u, __arc_v, __arc_cost FROM __arc_numbered{back}\n             \
             UNION ALL\n             \
             SELECT CASE WHEN (SELECT count(*) FROM __arc_places WHERE __arc_id = 0) = 0\n                    \
               THEN error('the `start` of the route is on no link of the network') ELSE 0 END, 0, 0)\n       \
           GROUP BY __arc_u, __arc_v),\n     \
         __arc_reached AS MATERIALIZED (\n       \
           SELECT node_id AS __arc_id, distance AS __arc_total\n       \
           FROM onager_pth_dijkstra((SELECT CAST(__arc_u AS BIGINT), CAST(__arc_v AS BIGINT), __arc_cost FROM __arc_edges), \
         source := 0, directed := true)\n       \
           WHERE isfinite(distance)),\n     \
         __arc_cheapest AS MATERIALIZED (\n       \
           SELECT __arc_u, __arc_v, __arc_cost\n       \
           FROM __arc_edges\n       \
           JOIN __arc_reached AS __arc_f ON __arc_f.__arc_id = __arc_u\n       \
           JOIN __arc_reached AS __arc_t ON __arc_t.__arc_id = __arc_v\n       \
           WHERE __arc_f.__arc_total + __arc_cost <= __arc_t.__arc_total),\n     \
         __arc_counted AS MATERIALIZED (\n       \
           SELECT node_id AS __arc_id, CAST(distance AS BIGINT) AS __arc_count\n       \
           FROM onager_pth_dijkstra((SELECT CAST(__arc_u AS BIGINT), CAST(__arc_v AS BIGINT), CAST(1 AS DOUBLE) FROM __arc_cheapest), \
         source := 0, directed := true))"
    );
    let query = if choice(arguments, "mode", &ROUTE_MODES) == "reach" {
        let limit = arguments
            .get("max_cost")
            .map(|max| format!("\nWHERE __arc_total <= {max}"))
            .unwrap_or_default();
        format!(
            "WITH {search}\n\
             SELECT __arc_place AS place, __arc_total AS total_cost, __arc_count AS links\n\
             FROM __arc_reached\n\
             JOIN __arc_places USING (__arc_id)\n\
             JOIN __arc_counted USING (__arc_id){limit}\n\
             ORDER BY total_cost, links, place"
        )
    } else {
        let end = recording.text("end");
        format!(
            "WITH RECURSIVE {search},\n     \
             __arc_back AS MATERIALIZED (\n       \
               SELECT __arc_v AS __arc_id, min({{'from': __arc_u, 'cost': __arc_cost}}) AS __arc_link\n       \
               FROM __arc_cheapest\n       \
               JOIN __arc_counted AS __arc_f ON __arc_f.__arc_id = __arc_u\n       \
               JOIN __arc_counted AS __arc_t ON __arc_t.__arc_id = __arc_v\n       \
               WHERE __arc_f.__arc_count = __arc_t.__arc_count - 1\n       \
               GROUP BY __arc_v),\n     \
             __arc_walk AS (\n       \
               SELECT CASE WHEN (SELECT count(*) FROM __arc_places WHERE __arc_place = ({end})) = 0\n                \
                 THEN error('the `end` of the route is on no link of the network')\n                \
                 ELSE (SELECT __arc_id FROM __arc_places WHERE __arc_place = ({end})) END AS __arc_id\n       \
               UNION ALL\n       \
               SELECT __arc_back.__arc_link['from']\n       \
               FROM __arc_walk JOIN __arc_back ON __arc_back.__arc_id = __arc_walk.__arc_id)\n\
             SELECT __arc_count AS step, __arc_place AS place,\n       \
               coalesce(__arc_link['cost'], 0) AS cost, __arc_total AS total_cost\n\
             FROM __arc_walk\n\
             JOIN __arc_reached USING (__arc_id)\n\
             JOIN __arc_counted USING (__arc_id)\n\
             JOIN __arc_places USING (__arc_id)\n\
             LEFT JOIN __arc_back USING (__arc_id)\n\
             ORDER BY step"
        )
    };
    format!(
        "{}CREATE OR REPLACE TABLE {step} AS\n{query};\n",
        load_extensions_sql(&["onager"])
    )
}

// ------------------------------------------------------------ join-spatial

fn join_spatial_parameters() -> serde_json::Value {
    closed_object(
        &["geometry"],
        serde_json::json!({
            "geometry": geometry_property("table", "The column of shapes of `table`, the first shape in the relation."),
            "other_geometry": geometry_property("other", "The column of shapes of `other`, the second shape; the same name as `geometry` by default."),
            "relation": relation_property(),
            "distance": distance_property(),
            "surface": relation_surface_property(),
            "kind": {
                "type": "string",
                "enum": SPATIAL_JOIN_KINDS,
                "default": SPATIAL_JOIN_KINDS[0],
                "description": "Which rows to keep: `left` (default) keeps every row of `table`, with nulls where no shape of `other` \
                    matches, and `inner` keeps only matched rows. A row that matches several shapes is repeated for each.",
            },
            "prefix": prefix_property(),
        }),
    )
}

fn join_spatial_checks(arguments: &Arguments) -> Result<()> {
    check_relation(JOIN_SPATIAL, arguments)?;
    check_prefix(JOIN_SPATIAL, arguments)
}

fn join_spatial_reads_checks(reads: &Reads, _arguments: &Arguments) -> Result<()> {
    check_two_tables(JOIN_SPATIAL, reads, "other")
}

fn join_spatial_sql(recording: &Recording) -> String {
    let arguments = recording.arguments;
    let step = quote_ident(recording.name);
    let other = recording.reads.one("other");
    let (t, o) = (from_ident(recording.on), from_ident(other));
    let g = recording.column("geometry");
    let h = column_or(arguments, "other_geometry", recording.text("geometry"));
    let kind = choice(arguments, "kind", &SPATIAL_JOIN_KINDS).to_ascii_uppercase();
    let prefix = join_prefix(arguments.get("prefix"), other);
    let load = load_extensions_sql(&["spatial"]);
    if !on_earth(arguments) {
        let (left, right) = (format!("__arc_left.{g}"), format!("__arc_right.{h}"));
        let condition = relation_condition(arguments, &left, &right);
        return format!(
            "{load}CREATE OR REPLACE TABLE {step} AS\n\
             SELECT __arc_left.*, COLUMNS(__arc_right.*) AS '{prefix}\\0'\n\
             FROM {t} AS __arc_left\n\
             {kind} JOIN {o} AS __arc_right\n  \
               ON {condition};\n"
        );
    }
    let (at, other_at) = ("__arc_left.__arc_at", "__arc_right.__arc_at");
    let guard = refuse_working_columns(
        JOIN_SPATIAL,
        &[(recording.on, &["__arc_at"]), (other, &["__arc_at"])],
    );
    format!(
        "{load}{XY_ORDER}{guard}CREATE OR REPLACE TABLE {step} AS\n\
         WITH __arc_left AS (SELECT *, {} AS __arc_at FROM {t}),\n     \
              __arc_right AS (SELECT *, {} AS __arc_at FROM {o})\n\
         SELECT __arc_left.* EXCLUDE (__arc_at), COLUMNS(__arc_right.* EXCLUDE (__arc_at)) AS '{prefix}\\0'\n\
         FROM __arc_left\n\
         {kind} JOIN __arc_right\n  \
           ON {}\n  \
           AND {};\n",
        lon_lat(&g),
        lon_lat(&h),
        near_in_latitude(at, other_at, &number(arguments, "distance", "0")),
        relation_condition(arguments, at, other_at),
    )
}
