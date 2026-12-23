//! `standardise_contact@1`: split people's names into their parts, and write phone
//! numbers in one form.
//!
//! Names are read by the `human_name` crate and phone numbers by `phonenumber`, a port of
//! Google's libphonenumber with its numbering-plan metadata compiled in, so the step uses
//! no network and no downloaded data.

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    NewColumn, derive_columns, text, validate_column_name, validate_distinct_tables,
    validate_table_ref,
};
use crate::operator::{OpAssets, OpContext, Operator};

const NAME: &str = "standardise_contact";

/// The parts of a name, each written to a `VARCHAR` column named with `name_prefix`.
const NAME_PARTS: [&str; 6] = ["title", "given", "middle", "family", "suffix", "full"];

/// The parts of a phone number, each written to a column named with `phone_prefix`.
const PHONE_PARTS: [(&str, &str); 5] = [
    ("e164", "VARCHAR"),
    ("national", "VARCHAR"),
    ("extension", "VARCHAR"),
    ("region", "VARCHAR"),
    ("valid", "BOOLEAN"),
];

/// The regions `phonenumber` holds a numbering plan for, as ISO 3166-1 alpha-2 codes, and
/// the enum of `phone_region` in the operator's JSON Schema.
#[rustfmt::skip]
pub(crate) const PHONE_REGIONS: &[&str] = &[
    "AC", "AD", "AE", "AF", "AG", "AI", "AL", "AM", "AO", "AR", "AS", "AT", "AU", "AW", "AX",
    "AZ", "BA", "BB", "BD", "BE", "BF", "BG", "BH", "BI", "BJ", "BL", "BM", "BN", "BO", "BQ",
    "BR", "BS", "BT", "BW", "BY", "BZ", "CA", "CC", "CD", "CF", "CG", "CH", "CI", "CK", "CL",
    "CM", "CN", "CO", "CR", "CU", "CV", "CW", "CX", "CY", "CZ", "DE", "DJ", "DK", "DM", "DO",
    "DZ", "EC", "EE", "EG", "EH", "ER", "ES", "ET", "FI", "FJ", "FK", "FM", "FO", "FR", "GA",
    "GB", "GD", "GE", "GF", "GG", "GH", "GI", "GL", "GM", "GN", "GP", "GQ", "GR", "GT", "GU",
    "GW", "GY", "HK", "HN", "HR", "HT", "HU", "ID", "IE", "IL", "IM", "IN", "IO", "IQ", "IR",
    "IS", "IT", "JE", "JM", "JO", "JP", "KE", "KG", "KH", "KI", "KM", "KN", "KP", "KR", "KW",
    "KY", "KZ", "LA", "LB", "LC", "LI", "LK", "LR", "LS", "LT", "LU", "LV", "LY", "MA", "MC",
    "MD", "ME", "MF", "MG", "MH", "MK", "ML", "MM", "MN", "MO", "MP", "MQ", "MR", "MS", "MT",
    "MU", "MV", "MW", "MX", "MY", "MZ", "NA", "NC", "NE", "NF", "NG", "NI", "NL", "NO", "NP",
    "NR", "NU", "NZ", "OM", "PA", "PE", "PF", "PG", "PH", "PK", "PL", "PM", "PR", "PS", "PT",
    "PW", "PY", "QA", "RE", "RO", "RS", "RU", "RW", "SA", "SB", "SC", "SD", "SE", "SG", "SH",
    "SI", "SJ", "SK", "SL", "SM", "SN", "SO", "SR", "SS", "ST", "SV", "SX", "SY", "SZ", "TA",
    "TC", "TD", "TG", "TH", "TJ", "TK", "TL", "TM", "TN", "TO", "TR", "TT", "TV", "TW", "TZ",
    "UA", "UG", "US", "UY", "UZ", "VA", "VC", "VE", "VG", "VI", "VN", "VU", "WF", "WS", "XK",
    "YE", "YT", "ZA", "ZM", "ZW",
];

fn name_prefix() -> String {
    "name_".to_string()
}

fn phone_prefix() -> String {
    "phone_".to_string()
}

/// Typed `with:` configuration for `standardise_contact@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandardiseContactConfig {
    /// Source table or view in the pipeline database.
    input: String,
    /// Destination table created or replaced in the pipeline database.
    output: String,
    /// Column of `input` holding people's names.
    #[serde(default)]
    name_column: Option<String>,
    /// Column of `input` holding phone numbers.
    #[serde(default)]
    phone_column: Option<String>,
    /// ISO 3166-1 alpha-2 region a phone number with no `+` prefix is read in.
    #[serde(default)]
    phone_region: Option<String>,
    /// Text before each name column's name. Default: `name_`.
    #[serde(default = "name_prefix")]
    name_prefix: String,
    /// Text before each phone column's name. Default: `phone_`.
    #[serde(default = "phone_prefix")]
    phone_prefix: String,
}

impl StandardiseContactConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        if cfg.name_column.is_none() && cfg.phone_column.is_none() {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: give `name_column`, `phone_column` or both"
            )));
        }
        if let Some(column) = &cfg.name_column {
            validate_column_name(NAME, "name_column", column)?;
        }
        if let Some(column) = &cfg.phone_column {
            validate_column_name(NAME, "phone_column", column)?;
        }
        for (field, prefix) in [
            ("name_prefix", &cfg.name_prefix),
            ("phone_prefix", &cfg.phone_prefix),
        ] {
            if !prefix.is_empty() {
                validate_column_name(NAME, field, prefix)?;
            }
        }
        cfg.region()?;
        Ok(cfg)
    }

    fn region(&self) -> Result<Option<phonenumber::country::Id>> {
        let Some(region) = &self.phone_region else {
            return Ok(None);
        };
        if self.phone_column.is_none() {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `phone_region` is given with no `phone_column`"
            )));
        }
        let known = PHONE_REGIONS.contains(&region.as_str());
        let id = region.parse().ok().filter(|_| known);
        id.map(Some).ok_or_else(|| {
            Error::ManifestValidation(format!(
                "{NAME}: `phone_region: {region}` is not a region with a numbering plan, written as \
                 a two-letter code in capitals such as AU, GB or US"
            ))
        })
    }

    /// The columns read, and the columns added in the order [`derive`] fills them.
    fn columns(&self) -> (Vec<&str>, Vec<NewColumn>) {
        let mut sources = Vec::new();
        let mut added = Vec::new();
        if let Some(column) = &self.name_column {
            sources.push(column.as_str());
            added.extend(NAME_PARTS.map(|part| NewColumn {
                name: format!("{}{part}", self.name_prefix),
                sql_type: "VARCHAR",
            }));
        }
        if let Some(column) = &self.phone_column {
            sources.push(column.as_str());
            added.extend(PHONE_PARTS.map(|(part, sql_type)| NewColumn {
                name: format!("{}{part}", self.phone_prefix),
                sql_type,
            }));
        }
        (sources, added)
    }
}

/// A name's parts in the order of [`NAME_PARTS`], every one NULL when `human_name` does
/// not read the text as a person's name.
fn name_parts(raw: Option<&str>) -> Vec<duckdb::types::Value> {
    let Some(name) = raw.and_then(human_name::Name::parse) else {
        return vec![duckdb::types::Value::Null; NAME_PARTS.len()];
    };
    vec![
        text(name.honorific_prefix().map(one_way_title)),
        text(name.given_name()),
        text(name.middle_name()),
        text(Some(name.surname())),
        // A name can carry both, as in "Jr., MD".
        text(
            match (name.generational_suffix(), name.honorific_suffix()) {
                (Some(generation), Some(honour)) => Some(format!("{generation} {honour}")),
                (one, other) => one.or(other).map(str::to_string),
            },
        ),
        text(Some(name.display_full())),
    ]
}

/// `title` with each abbreviation ending in a full stop, such as `DR.`, `Pfc.` or `MSgt.`,
/// written as the crate writes it without one: `Dr.`, `PFC` and `MSgt`. The crate keeps a
/// title with a full stop as it came, which would give one title several spellings. A word
/// it does not know keeps any capitals inside it, and initials such as `H.E.` stay as they are.
fn one_way_title(title: &str) -> String {
    let word = |word: &str| match word.strip_suffix('.') {
        Some(letters) if letters.len() > 1 && letters.chars().all(|c| c.is_ascii_alphabetic()) => {
            let capitals = letters.to_ascii_uppercase();
            let small = letters.to_ascii_lowercase();
            let capitalised = format!("{}{}", &capitals[..1], &small[1..]);
            let abbreviated = format!("{capitalised}.");
            // The crate finds some titles only capitalised and others only in capitals. Two
            // of its answers do not mean it knows the word: one it made up by adding the full
            // stop, and a capitalised word with no vowels given back unchanged.
            let vowelless = !small.contains(['a', 'e', 'i', 'o', 'u', 'y']);
            let known = [&capitalised, &capitals].into_iter().find_map(|bare| {
                human_name::Name::parse(&format!("{bare} Jane Smith"))?
                    .honorific_prefix()
                    .filter(|title| *title != abbreviated)
                    .filter(|title| !(vowelless && bare == &capitalised && title == bare))
                    .map(str::to_string)
            });
            known.unwrap_or_else(|| {
                if letters[1..] == small[1..] || letters == capitals {
                    abbreviated
                } else {
                    word.to_string()
                }
            })
        }
        _ => word.to_string(),
    };
    title
        .split_whitespace()
        .map(word)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A phone number's parts in the order of [`PHONE_PARTS`]. A number that cannot be read is
/// not valid and has no parts; a missing one is NULL throughout.
fn phone_parts(
    raw: Option<&str>,
    region: Option<phonenumber::country::Id>,
) -> Vec<duckdb::types::Value> {
    use duckdb::types::Value::{Boolean, Null};
    let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return vec![Null; PHONE_PARTS.len()];
    };
    let Some(number) = read_phone(raw, region) else {
        return vec![Null, Null, Null, Null, Boolean(false)];
    };
    // E.164 carries no extension, so reading it back gives the number without one, and the
    // national form is written from that. The extension has its own column.
    let e164 = written(&number, phonenumber::Mode::E164);
    let national = e164
        .as_deref()
        .and_then(|e164| phonenumber::parse(None, e164).ok())
        .and_then(|bare| written(&bare, phonenumber::Mode::National));
    vec![
        text(e164),
        text(national),
        text(number.extension().map(|e| e.to_string())),
        text(number.country().id().map(|id| id.as_ref().to_string())),
        Boolean(number.is_valid()),
    ]
}

/// The number `raw` holds, read in `region` when it does not carry a country code.
///
/// The crate strips the national prefix of the region it is given even from a number of
/// another country: in the US, `+86 138 1234 5678` would lose its leading 1. So a number
/// with a country code, after `+` or the region's own international prefix, is read with
/// no region at all.
fn read_phone(
    raw: &str,
    region: Option<phonenumber::country::Id>,
) -> Option<phonenumber::PhoneNumber> {
    use phonenumber::country::Source;
    if let Ok(number) = phonenumber::parse(None, raw) {
        return Some(number);
    }
    let number = phonenumber::parse(Some(region?), raw).ok()?;
    match number.code().source() {
        Source::Default | Source::Number => Some(number),
        // `+` can stand before the international prefix too, as in `+0044 20 7031 3000`.
        Source::Plus | Source::Idd => phonenumber::parse(None, with_plus(raw, region?)?).ok(),
    }
}

/// `raw`, dialled from `region`, with its international prefix written as `+`.
fn with_plus(raw: &str, region: phonenumber::country::Id) -> Option<String> {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    let prefix = phonenumber::metadata::DATABASE
        .by_id(region.as_ref())?
        .international_prefix()?
        .find(&digits)
        .filter(|found| found.start() == 0)?
        .end();
    let (rest, _) = raw
        .char_indices()
        .filter(|(_, c)| c.is_ascii_digit())
        .nth(prefix)?;
    Some(format!("+{}", &raw[rest..]))
}

/// `number` in one written form, or `None` where its country code has no numbering plan:
/// the crate answers that with a formatting error, which `to_string` would panic on.
fn written(number: &phonenumber::PhoneNumber, mode: phonenumber::Mode) -> Option<String> {
    use std::fmt::Write;
    let mut form = String::new();
    write!(form, "{}", number.format().mode(mode))
        .ok()
        .map(|()| form)
}

/// Operator `standardise_contact@1`.
pub(crate) struct StandardiseContact;

impl Operator for StandardiseContact {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = StandardiseContactConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = StandardiseContactConfig::parse(with)?;
        let region = cfg.region()?;
        let (sources, added) = cfg.columns();
        derive_columns(
            NAME,
            ctx.db_path,
            &cfg.input,
            &cfg.output,
            &sources,
            &added,
            |given| {
                let mut given = given.iter().map(Option::as_deref);
                let mut values = Vec::with_capacity(added.len());
                if cfg.name_column.is_some() {
                    values.extend(name_parts(given.next().flatten()));
                }
                if cfg.phone_column.is_some() {
                    values.extend(phone_parts(given.next().flatten(), region));
                }
                Ok(values)
            },
            |_| Ok(()),
        )?;
        Ok(StepOutput {
            stdout: None,
            stderr: String::new(),
            report: None,
            child_run: None,
        })
    }
}

/// What a step from `with` acts on, for the catalogue's plan test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = StandardiseContactConfig::parse(with)?;
    let (sources, added) = cfg.columns();
    let added: Vec<&str> = added.iter().map(|c| c.name.as_str()).collect();
    let (names, phones) = added.split_at(cfg.name_column.as_ref().map_or(0, |_| NAME_PARTS.len()));
    // Each kind of column is in the plan only when the step names a column to make it from.
    let added: serde_json::Map<String, serde_json::Value> = [("names", names), ("phones", phones)]
        .into_iter()
        .filter(|(_, columns)| !columns.is_empty())
        .map(|(kind, columns)| (kind.to_string(), columns.into()))
        .collect();
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "sources": sources,
        "added": added,
        "region": cfg.region()?.map(|id| id.as_ref().to_string()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::types::Value as Cell;

    fn shown(cells: Vec<Cell>) -> Vec<String> {
        cells
            .into_iter()
            .map(|cell| match cell {
                Cell::Null => "-".to_string(),
                Cell::Text(t) => t,
                Cell::Boolean(b) => b.to_string(),
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn every_region_offered_is_one_the_phone_crate_reads() {
        for region in PHONE_REGIONS {
            assert!(
                region.parse::<phonenumber::country::Id>().is_ok(),
                "{region}"
            );
        }
        assert!(PHONE_REGIONS.contains(&"AU"));
    }

    #[test]
    fn a_name_is_split_whatever_its_order_and_case() {
        let parts = |raw| shown(name_parts(Some(raw)));
        assert_eq!(
            parts("DR. JOHN QUINCY PUBLIC JR."),
            [
                "Dr.",
                "John",
                "Quincy",
                "Public",
                "Jr.",
                "John Quincy Public, Jr."
            ]
        );
        assert_eq!(
            parts("van der Berg, Anna"),
            ["-", "Anna", "-", "van der Berg", "-", "Anna van der Berg"]
        );
        assert_eq!(parts("12345"), ["-"; 6]);
        assert_eq!(shown(name_parts(None)), ["-"; 6]);
    }

    #[test]
    fn a_phone_number_is_written_one_way_and_said_to_be_valid_or_not() {
        let au = "AU".parse().ok();
        let parts = |raw| shown(phone_parts(Some(raw), au));
        for raw in ["(02) 9374 4000", "+61 2 9374 4000", "0293744000"] {
            assert_eq!(
                parts(raw),
                ["+61293744000", "(02) 9374 4000", "-", "AU", "true"],
                "{raw}"
            );
        }
        // A number carrying its own country code is not read in the default region.
        assert_eq!(
            parts("+44 20 7031 3000"),
            ["+442070313000", "020 7031 3000", "-", "GB", "true"]
        );
        assert_eq!(
            parts("+1 650-253-0000 ext. 123"),
            ["+16502530000", "(650) 253-0000", "123", "US", "true"]
        );
        assert_eq!(parts("not a number"), ["-", "-", "-", "-", "false"]);
        // Dialled from Australia, with its international prefix.
        assert_eq!(parts("0011 86 138 1234 5678")[0], "+8613812345678");
        assert_eq!(
            parts("0011 44 20 7031 3000 ext. 9")[..3],
            ["+442070313000", "020 7031 3000", "9"]
        );
        assert_eq!(parts("  "), ["-"; 5]);
        // With no region, only a number in international form can be read.
        assert_eq!(
            shown(phone_parts(Some("(02) 9374 4000"), None))
                .last()
                .unwrap(),
            "false"
        );
    }

    #[test]
    fn a_title_is_written_one_way_whatever_case_it_came_in() {
        for (given, written) in [
            ("DR.", "Dr."),
            ("dr.", "Dr."),
            ("Dr.", "Dr."),
            ("LT. COL.", "Lt. Col."),
            ("LtCol.", "Lt. Col."),
            ("MSgt.", "MSgt"),
            ("MSGT.", "MSgt"),
            ("CCMSGT.", "CCM"),
            ("Sir.", "Sir"),
            ("Bishop.", "Bishop"),
            ("PASTOR.", "Pastor"),
            ("LtGov.", "LtGov."),
            ("SgtMjr.", "SgtMjr."),
            ("H.E.", "H.E."),
            ("Miss", "Miss"),
        ] {
            assert_eq!(one_way_title(given), written);
        }
        for (dotted, bare) in [
            ("PFC. JOHN SMITH", "PFC JOHN SMITH"),
            ("DR. JOHN SMITH", "DR JOHN SMITH"),
            ("COL. JOHN SMITH", "COL JOHN SMITH"),
            ("Pfc. John Smith", "Pfc John Smith"),
            ("PFC. John Smith", "Pfc John Smith"),
            ("Revd. John Smith", "Revd John Smith"),
            ("CPT. JOHN SMITH", "Cpt John Smith"),
            ("MAJGEN. JOHN SMITH", "MAJGEN JOHN SMITH"),
        ] {
            assert_eq!(
                shown(name_parts(Some(dotted))),
                shown(name_parts(Some(bare)))
            );
        }
    }

    /// Each number's first digits are the national prefix of the region the step names.
    #[test]
    fn a_number_with_its_own_country_code_keeps_every_digit_whatever_the_region() {
        for (region, raw, e164) in [
            ("US", "+86 138 1234 5678", "+8613812345678"),
            ("US", "+49 151 23456789", "+4915123456789"),
            ("AU", "+39 02 3661 8300", "+390236618300"),
            ("US", "011 86 138 1234 5678", "+8613812345678"),
            ("AU", "+0011 86 138 1234 5678", "+8613812345678"),
            ("GB", "+0044 20 7031 3000", "+442070313000"),
        ] {
            let parts = shown(phone_parts(Some(raw), region.parse().ok()));
            assert_eq!(parts[0], e164, "{raw} in {region}");
            assert_eq!(parts[4], "true", "{raw} in {region}");
        }
    }

    #[test]
    fn a_step_names_a_column_and_a_region_it_can_use() {
        let refused = |yaml: &str| {
            StandardiseContactConfig::parse(&serde_yaml::from_str(yaml).unwrap())
                .unwrap_err()
                .to_string()
        };
        assert!(refused("{input: a, output: b}").contains("`name_column`, `phone_column` or both"));
        assert!(
            refused("{input: a, output: b, phone_column: p, phone_region: au}")
                .contains("phone_region: au")
        );
        assert!(
            refused("{input: a, output: b, name_column: n, phone_region: AU}")
                .contains("no `phone_column`")
        );
        assert!(refused("{input: a, output: main.A, name_column: n}").contains("different table"));
    }
}
