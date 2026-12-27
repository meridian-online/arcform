# standardise_contact

Splits people's names into their parts and writes phone numbers in one form, keeping every other column. Its code lives in arc itself (`src/operator/standardise_contact.rs`), and it uses no network.

## What it writes

- **Names** (`name_column`): `name_title`, `name_given`, `name_middle`, `name_family`, `name_suffix` and `name_full`. "DR. JOHN QUINCY PUBLIC JR." and "Public, John" are both read. Text that is not a person's name gives NULLs. The reader is built for names in Latin script and expects a given and a family name, so check a sample before relying on it for names from other traditions.
- **Phone numbers** (`phone_column`): `phone_e164` (`+61293744000`), `phone_national` (`(02) 9374 4000`), `phone_extension`, `phone_region` and `phone_valid`. A number written without `+` is read in `phone_region`. A number that cannot be read has `phone_valid` false and nothing else; `phone_valid` says the number fits its country's numbering plan, not that anyone answers it.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Splits people's names into their parts and writes phone numbers in one form, marking each number valid or not.

### What it wraps

- [human_name](https://github.com/djudd/human-name): Splits a person's name into its parts, whatever its order and capitals.
- [phonenumber](https://github.com/whisperfish/rust-phonenumber): Reads and writes phone numbers by each country's numbering plan, from libphonenumber's data.
- [DuckDB](https://duckdb.org): Reads the source table and writes it with the new columns inside a single transaction.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `input` | table | yes | The table or view in the pipeline's database holding names, phone numbers or both. |
| `name_column` | column of `input` | no | The column of `input` holding people's names. |
| `phone_column` | column of `input` | no | The column of `input` holding phone numbers. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `output` | table | yes | The table written in the pipeline's database: every column of `input`, then the parts of each name and phone number. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `name_prefix` | string | no | `name_` | Text put before the name columns `title`, `given`, `middle`, `family`, `suffix` and `full`. A name already in `input` is refused. |
| `phone_prefix` | string | no | `phone_` | Text put before the phone columns `e164`, `national`, `extension`, `region` and `valid`. A name already in `input` is refused. |
| `phone_region` | one of `AC`, `AD`, `AE`, `AF`, `AG`, `AI`, `AL`, `AM`, `AO`, `AR`, `AS`, `AT`, `AU`, `AW`, `AX`, `AZ`, `BA`, `BB`, `BD`, `BE`, `BF`, `BG`, `BH`, `BI`, `BJ`, `BL`, `BM`, `BN`, `BO`, `BQ`, `BR`, `BS`, `BT`, `BW`, `BY`, `BZ`, `CA`, `CC`, `CD`, `CF`, `CG`, `CH`, `CI`, `CK`, `CL`, `CM`, `CN`, `CO`, `CR`, `CU`, `CV`, `CW`, `CX`, `CY`, `CZ`, `DE`, `DJ`, `DK`, `DM`, `DO`, `DZ`, `EC`, `EE`, `EG`, `EH`, `ER`, `ES`, `ET`, `FI`, `FJ`, `FK`, `FM`, `FO`, `FR`, `GA`, `GB`, `GD`, `GE`, `GF`, `GG`, `GH`, `GI`, `GL`, `GM`, `GN`, `GP`, `GQ`, `GR`, `GT`, `GU`, `GW`, `GY`, `HK`, `HN`, `HR`, `HT`, `HU`, `ID`, `IE`, `IL`, `IM`, `IN`, `IO`, `IQ`, `IR`, `IS`, `IT`, `JE`, `JM`, `JO`, `JP`, `KE`, `KG`, `KH`, `KI`, `KM`, `KN`, `KP`, `KR`, `KW`, `KY`, `KZ`, `LA`, `LB`, `LC`, `LI`, `LK`, `LR`, `LS`, `LT`, `LU`, `LV`, `LY`, `MA`, `MC`, `MD`, `ME`, `MF`, `MG`, `MH`, `MK`, `ML`, `MM`, `MN`, `MO`, `MP`, `MQ`, `MR`, `MS`, `MT`, `MU`, `MV`, `MW`, `MX`, `MY`, `MZ`, `NA`, `NC`, `NE`, `NF`, `NG`, `NI`, `NL`, `NO`, `NP`, `NR`, `NU`, `NZ`, `OM`, `PA`, `PE`, `PF`, `PG`, `PH`, `PK`, `PL`, `PM`, `PR`, `PS`, `PT`, `PW`, `PY`, `QA`, `RE`, `RO`, `RS`, `RU`, `RW`, `SA`, `SB`, `SC`, `SD`, `SE`, `SG`, `SH`, `SI`, `SJ`, `SK`, `SL`, `SM`, `SN`, `SO`, `SR`, `SS`, `ST`, `SV`, `SX`, `SY`, `SZ`, `TA`, `TC`, `TD`, `TG`, `TH`, `TJ`, `TK`, `TL`, `TM`, `TN`, `TO`, `TR`, `TT`, `TV`, `TW`, `TZ`, `UA`, `UG`, `US`, `UY`, `UZ`, `VA`, `VC`, `VE`, `VG`, `VI`, `VN`, `VU`, `WF`, `WS`, `XK`, `YE`, `YT`, `ZA`, `ZM`, `ZW` | no | none | Country a phone number written without `+` and a country code is read in, as a two-letter ISO 3166-1 code such as `AU`. Omitted, only numbers in international form can be read, and any other is marked not valid. |

### Example step

```yaml
- name: tidy_contacts
  op: standardise_contact@1
  with:
    input: contacts
    output: contacts_tidy
    name_column: full_name
    phone_column: phone
    phone_region: AU
```

<!-- arc:reference:end -->
