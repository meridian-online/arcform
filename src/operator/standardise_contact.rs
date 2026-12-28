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
    NewColumn, TableRewrite, derive_columns, text, validate_column_name, validate_distinct_tables,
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
    name_column: Option<String>,
    /// Column of `input` holding phone numbers.
    phone_column: Option<String>,
    /// ISO 3166-1 alpha-2 region a phone number with no `+` prefix is read in.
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
/// it does not know becomes a plain abbreviation, `LtGov.` as `Ltgov.`, so that it too has
/// one spelling. Initials such as `H.E.` stay as they are.
fn one_way_title(title: &str) -> String {
    let word = |word: &str| match word.strip_suffix('.') {
        Some(letters) if letters.len() > 1 && letters.chars().all(|c| c.is_ascii_alphabetic()) => {
            let capitals = letters.to_ascii_uppercase();
            let small = letters.to_ascii_lowercase();
            let capitalised = format!("{}{}", &capitals[..1], &small[1..]);
            let vowelless = !small.contains(['a', 'e', 'i', 'o', 'u', 'y']);
            // The crate finds some titles only capitalised and others only in capitals. A
            // capitalised word with no vowels given back unchanged is one it did not find.
            [&capitalised, &capitals]
                .into_iter()
                .find_map(|bare| {
                    human_name::Name::parse(&format!("{bare} Jane Smith"))?
                        .honorific_prefix()
                        .filter(|title| !(vowelless && bare == &capitalised && title == bare))
                        .map(str::to_string)
                })
                .unwrap_or_else(|| format!("{capitalised}."))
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
    let e164 = written(&number, phonenumber::Mode::E164);
    // The extension has its own column, so the national form is written without it.
    let national = with_national(&number, &number.national().to_string(), None)
        .and_then(|bare| written(&bare, phonenumber::Mode::National));
    vec![
        text(e164),
        text(national),
        text(number.extension().map(|e| e.to_string())),
        text(region_of(&number)),
        Boolean(number.is_valid()),
    ]
}

/// The region `number` belongs to, among those that share its country code.
///
/// The crate looks this up from the digits after any leading zeros, though it checks the
/// number is valid with them. An Italian landline starts with a zero, so it was valid and
/// in no region. Here every digit counts, by the crate's own rule: a region that has
/// leading digits is told by those, and any other by having a kind of number the digits
/// fit. Digits that fit no region, as in a number cut short, get the crate's own answer,
/// which is the country where only one has the code.
fn region_of(number: &phonenumber::PhoneNumber) -> Option<String> {
    use phonenumber::Type;
    const KINDS: [Type; 10] = [
        Type::FixedLine,
        Type::Mobile,
        Type::TollFree,
        Type::PremiumRate,
        Type::SharedCost,
        Type::Voip,
        Type::PersonalNumber,
        Type::Pager,
        Type::Uan,
        Type::Voicemail,
    ];
    let national = number.national().to_string();
    let regions = phonenumber::metadata::DATABASE
        .by_code(&number.code().value())
        .unwrap_or_default();
    let region = regions
        .into_iter()
        .find(|region| match region.leading_digits() {
            Some(digits) => digits.find(&national).is_some_and(|m| m.start() == 0),
            None => {
                let of = region.descriptors();
                let mut kinds = KINDS.into_iter().filter_map(|kind| of.get(kind));
                of.general().is_match(&national) && kinds.any(|kind| kind.is_match(&national))
            }
        });
    region
        .and_then(|region| region.id().parse().ok())
        .or_else(|| number.country().id())
        .map(|id: phonenumber::country::Id| id.as_ref().to_string())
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
        return Some(with_lost_digits(raw, number));
    }
    let number = phonenumber::parse(Some(region?), raw).ok()?;
    match number.code().source() {
        Source::Default | Source::Number => Some(with_lost_digits(raw, number)),
        // `+` can stand before the international prefix too, as in `+0044 20 7031 3000`.
        Source::Plus | Source::Idd => {
            let raw = with_plus(raw, region?);
            raw.and_then(|raw| Some(with_lost_digits(&raw, phonenumber::parse(None, &raw).ok()?)))
        }
    }
}

/// `number`, read from `raw`, with any leading digits the crate should not have taken off.
///
/// The crate takes off a national prefix, or the region's own country code, wherever the
/// digits start with one, though they can be part of the number: `+7 812 326-00-00` would
/// lose its 8. Its check that enough digits are left never fails, because its metadata
/// gives no lengths for a country as a whole. So a number that came out not valid is read
/// again from after its first national prefix, then with that prefix, then with its country
/// code, until it is valid. When it never is, its country code stays off, and the others
/// are used only where they start and are as long as the country's numbers can be.
fn with_lost_digits(raw: &str, number: phonenumber::PhoneNumber) -> phonenumber::PhoneNumber {
    use phonenumber::Type;
    use phonenumber::country::Source;
    if number.is_valid() {
        return number;
    }
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    let extension = number.extension().map(|e| e.to_string());
    let mut given = digits
        .strip_suffix(extension.as_deref().unwrap_or_default())
        .unwrap_or(&digits);
    let code = number.code().value();
    let code_digits = code.to_string();
    if number.code().source() == Source::Plus {
        given = given.strip_prefix(&code_digits).unwrap_or(given);
    }
    let kept = number.national().to_string();
    let Some(lost) = given.strip_suffix(&kept).map(str::len) else {
        return number;
    };
    let regions = phonenumber::metadata::DATABASE
        .by_code(&code)
        .unwrap_or_default();
    // What was taken off is a country code, where the number was read as holding one, then
    // the national prefix. The crate can take that off twice, or take the number's own next
    // digits with it as a carrier's code, so the number may start after the first prefix.
    let after_code = match number.code().source() {
        Source::Number => code_digits.len(),
        _ => 0,
    };
    let prefix = regions.first().and_then(|region| region.national_prefix());
    let after_prefix = given
        .get(after_code..)
        .and_then(|rest| rest.strip_prefix(prefix.unwrap_or_default()))
        .map_or(after_code, |rest| given.len() - rest.len());
    let longer = [after_prefix, after_code, 0].map(|start| &given[start.min(lost)..]);
    let valid = |digits: &str| with_national(&number, digits, None).is_some_and(|n| n.is_valid());
    let possible = |digits: &str| {
        regions.iter().map(|region| region.descriptors()).any(|of| {
            of.general().is_match(digits)
                && [Type::FixedLine, Type::Mobile, Type::TollFree]
                    .into_iter()
                    .filter_map(|kind| of.get(kind))
                    .any(|kind| kind.possible_length().contains(&(digits.len() as u16)))
        })
    };
    // Where nothing was taken off, these are the digits kept, which neither search picks. A
    // number already as long as its country's can be has lost nothing.
    let restored = longer.iter().find(|digits| valid(digits)).or_else(|| {
        let mut longer = longer.iter();
        let no_code = given.len().saturating_sub(after_code);
        longer.find(|digits| digits.len() <= no_code && !possible(&kept) && possible(digits))
    });
    restored
        .and_then(|digits| with_national(&number, digits, extension.as_deref()))
        .unwrap_or(number)
}

/// `number` with `national` as its national digits, `extension` and no carrier. The crate
/// makes a number only by parsing, which takes digits off, or from its serialised form.
fn with_national(
    number: &phonenumber::PhoneNumber,
    national: &str,
    extension: Option<&str>,
) -> Option<phonenumber::PhoneNumber> {
    let national: phonenumber::NationalNumber = national.parse().ok()?;
    serde_json::from_value(serde_json::json!({
        "code": number.code(),
        "national": national,
        "extension": extension,
        "carrier": null,
    }))
    .ok()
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
    raw.char_indices()
        .filter(|(_, c)| c.is_ascii_digit())
        .nth(prefix)
        .map(|(rest, _)| format!("+{}", &raw[rest..]))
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
            TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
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
            ("LtGov.", "Ltgov."),
            ("SgtMjr.", "Sgtmjr."),
            ("MRs.", "Mrs."),
            ("dR.", "Dr."),
            ("H.E.", "H.E."),
            ("h.", "h."),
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
        for (region, raw, e164, held_in) in [
            ("US", "+86 138 1234 5678", "+8613812345678", "CN"),
            ("US", "+49 151 23456789", "+4915123456789", "DE"),
            ("AU", "+39 02 3661 8300", "+390236618300", "IT"),
            ("US", "011 86 138 1234 5678", "+8613812345678", "CN"),
            ("US", "011 49 151 23456789", "+4915123456789", "DE"),
            ("AU", "+0011 86 138 1234 5678", "+8613812345678", "CN"),
            ("GB", "+0044 20 7031 3000", "+442070313000", "GB"),
        ] {
            let parts = shown(phone_parts(Some(raw), region.parse().ok()));
            assert_eq!(parts[0], e164, "{raw} in {region}");
            assert_eq!(parts[3], held_in, "{raw} in {region}");
            assert_eq!(parts[4], "true", "{raw} in {region}");
        }
    }

    /// Italy and the Vatican share 39 and are told apart by digits that include the leading
    /// zero; the other calling codes here are shared too, by numbers with none.
    #[test]
    fn a_number_under_a_shared_calling_code_has_its_own_region() {
        for (raw, region, valid) in [
            ("+39 02 3661 8300", "IT", "true"),
            ("+39 06 6971 2345", "IT", "true"),
            ("+39 06 6981 2345", "VA", "true"),
            ("+39 312 345 6789", "IT", "true"),
            ("+1 650 253 0000", "US", "true"),
            ("+1 416 555 0123", "CA", "true"),
            ("+44 20 7031 3000", "GB", "true"),
            ("+61 2 9374 4000", "AU", "true"),
            ("+7 812 326-00-00", "RU", "true"),
            // Too short to fit a kind of number, but only France has 33.
            ("+33 2 34 56 78 9", "FR", "false"),
        ] {
            let parts = shown(phone_parts(Some(raw), None));
            assert_eq!(parts[3..], [region, valid], "{raw}");
        }
    }

    /// Each number's own first digits are its country's national prefix or country code.
    #[test]
    fn a_number_starting_with_its_own_countrys_prefix_keeps_every_digit() {
        for (region, raw, e164, valid) in [
            ("", "+7 812 326-00-00", "+78123260000", "true"),
            ("", "+7 800 555-35-35", "+78005553535", "true"),
            ("AU", "0011 7 812 326-00-00", "+78123260000", "true"),
            ("RU", "8 (812) 326-00-00", "+78123260000", "true"),
            ("RU", "8 800 555-35-35", "+78005553535", "true"),
            ("RU", "812 326-00-00", "+78123260000", "true"),
            ("RU", "8 (495) 123-45-67", "+74951234567", "true"),
            ("", "+370 800 12345", "+37080012345", "true"),
            ("KZ", "8 (712) 234-56-78", "+77122345678", "true"),
            ("IN", "91234 56789", "+919123456789", "true"),
            // The crate takes 03 off this mobile number, as if 3 were a carrier's code.
            ("CO", "0 321 1234567", "+573211234567", "true"),
            // No area code starts 899, but the number still has the right length.
            ("", "+7 899 999-99-99", "+78999999999", "false"),
            // Here the prefix is not part of the number.
            ("", "+44 (0)20 7031 3000", "+442070313000", "true"),
            ("GB", "020 7031 3000", "+442070313000", "true"),
            ("GB", "44 20 7031 3000", "+442070313000", "true"),
            ("US", "1 650 253 0000", "+16502530000", "true"),
            // Digits that could also be a longer number are read as holding a country code.
            ("DE", "49 30 12345678", "+493012345678", "true"),
            ("DE", "49 151 23456789", "+4915123456789", "true"),
            ("ID", "62 21 5551234", "+62215551234", "true"),
            ("DE", "49 (0)30 123456", "+4930123456", "true"),
            // Valid once the code and both zeros are off, so not given them back, though the
            // crate calls the whole of it valid too.
            ("DE", "49 00 9546 794585", "+499546794585", "true"),
            // A number cut short is not made valid with part of a country code, nor longer
            // with a prefix no number in its country starts with.
            ("FR", "33 2 34 56 78 9", "+3323456789", "false"),
            ("FR", "01 23 45 67 8", "+3312345678", "false"),
            ("AU", "02 9374 400", "+6129374400", "false"),
            ("GB", "44 20 7031 30", "+4420703130", "false"),
            ("BE", "32 234 56 78", "+322345678", "false"),
            // Nor with part of a carrier's code: 017 in Bolivia, 0444 in Colombia.
            ("BO", "017 1234567", "+5911234567", "false"),
            ("CO", "0444 6123456", "+576123456", "false"),
            // This 3 may be a carrier's code or the start of a mobile number, which it fits.
            ("CO", "0 3 601 234567", "+573601234567", "false"),
            ("IN", "91 98765 4321", "+91987654321", "false"),
            ("RU", "7 495 123-45-6", "+7495123456", "false"),
            ("US", "1 650 253 000", "+1650253000", "false"),
        ] {
            let parts = shown(phone_parts(Some(raw), region.parse().ok()));
            assert_eq!(parts[0], e164, "{raw} in {region:?}");
            assert_eq!(parts[4], valid, "{raw} in {region:?}");
        }
        assert_eq!(
            shown(phone_parts(Some("+7 812 326-00-00 ext. 12"), None)),
            ["+78123260000", "8 (812) 326-00-00", "12", "RU", "true"]
        );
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
