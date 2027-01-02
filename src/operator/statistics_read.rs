//! `statistics_read@1`: a SAS, SPSS or Stata data file as a table, over the
//! `polars-readstat-rs` crate, with what the file says of its variables as a second
//! table when the step asks for one. No DuckDB extension under a permissive licence
//! reads these formats.

#![cfg_attr(not(feature = "file-readers"), allow(dead_code))]

use serde::Deserialize;
use serde_yaml::Value;

use super::column_transform::{validate_distinct_tables, validate_table_ref};
use super::{OpAssets, OpContext, Operator, table_load};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};

const NAME: &str = "statistics_read";

/// What a coded value is loaded as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CodedValues {
    /// The value as stored, so a column keeps its type.
    #[default]
    Codes,
    /// The label the file gives the value, which makes the column text.
    Labels,
}

impl CodedValues {
    #[cfg(test)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Codes => "codes",
            Self::Labels => "labels",
        }
    }
}

/// Typed `with:` configuration for `statistics_read@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StatisticsReadConfig {
    /// The data file, relative to the manifest dir. Its extension names its format.
    pub(crate) path: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Optional second table: a row for each variable, with its label, format and
    /// value labels.
    #[serde(default)]
    pub(crate) variables: Option<String>,
    /// What a value with a label is loaded as. Default: `codes`.
    #[serde(default)]
    pub(crate) values: CodedValues,
}

impl StatisticsReadConfig {
    fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        table_load::validate(NAME, &cfg.path, &cfg.output)?;
        if let Some(variables) = &cfg.variables {
            validate_table_ref(NAME, "variables", variables)?;
            if validate_distinct_tables(NAME, &cfg.output, variables).is_err() {
                return Err(Error::ManifestValidation(format!(
                    "{NAME}: `variables` and `output` must name different tables, and both name \
                     '{variables}'"
                )));
            }
        }
        Ok(cfg)
    }
}

pub(crate) struct StatisticsRead;

impl Operator for StatisticsRead {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = StatisticsReadConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.path, AssetKind::File);
        assets.record_produces(cfg.output, AssetKind::Table);
        if let Some(variables) = cfg.variables {
            assets.record_produces(variables, AssetKind::Table);
        }
        Ok(assets)
    }

    #[cfg(not(feature = "file-readers"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("file-readers")
    }

    #[cfg(not(feature = "file-readers"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "file-readers"))
    }

    #[cfg(feature = "file-readers")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        read::run(&StatisticsReadConfig::parse(with)?, ctx)
    }
}

#[cfg(feature = "file-readers")]
mod read {
    use std::fs::File;
    use std::io::{BufReader, Read, Seek, SeekFrom};
    use std::path::Path;

    use duckdb::types::{TimeUnit, Value};
    use polars_core::prelude::{AnyValue, DataFrame, DataType, Series, TimeUnit as FrameUnit};
    use polars_readstat_rs::stata::{Endian, NumericType, StataReader, VarType};
    use polars_readstat_rs::{
        ReadStatFormat, ReadstatBatchIter, Sas7bdatReader, ScanOptions, metadata_json_por,
        read_por, read_xpt_metadata, readstat_batch_iter, readstat_metadata_json, readstat_schema,
    };

    use super::super::table_load::{
        Column, Loader, failed, no_panic, number_repeated_names, step_output, text,
    };
    use super::{CodedValues, NAME, StatisticsReadConfig};
    use crate::engine::StepOutput;
    use crate::error::Result;
    use crate::operator::OpContext;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum FileFormat {
        Sas,
        SasTransport,
        Spss,
        SpssPortable,
        Stata,
    }

    impl FileFormat {
        fn of(path: &Path) -> Option<Self> {
            let extension = path.extension()?.to_str()?.to_ascii_lowercase();
            Some(match extension.as_str() {
                "sas7bdat" => Self::Sas,
                "xpt" => Self::SasTransport,
                "sav" | "zsav" => Self::Spss,
                "por" => Self::SpssPortable,
                "dta" => Self::Stata,
                _ => return None,
            })
        }

        /// The crate's name for the format, or `None` for the portable one, which it
        /// reads through functions of its own.
        fn stream(self) -> Option<ReadStatFormat> {
            match self {
                Self::Sas => Some(ReadStatFormat::Sas),
                Self::SasTransport => Some(ReadStatFormat::SasXpt),
                Self::Spss => Some(ReadStatFormat::Spss),
                Self::Stata => Some(ReadStatFormat::Stata),
                Self::SpssPortable => None,
            }
        }

        fn has_value_labels(self) -> bool {
            matches!(self, Self::Spss | Self::Stata)
        }
    }

    /// Refuse a SAS transport file of several datasets, of which the crate would read
    /// the first and take the others' bytes for its rows, or one cut off mid-record.
    fn check_transport(path: &Path) -> Result<()> {
        let unreadable = |e: std::io::Error| failed(NAME, format!("read {}: {e}", path.display()));
        let mut file = BufReader::new(File::open(path).map_err(unreadable)?);
        let mut record = [0u8; 80];
        let mut datasets = 0;
        loop {
            let mut filled = 0;
            while filled < record.len() {
                match file.read(&mut record[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(unreadable(e)),
                }
            }
            if filled == 0 {
                break;
            }
            if filled < record.len() {
                return Err(failed(
                    NAME,
                    format!(
                        "read {}: file is cut off mid-record ({filled} of {} bytes in the last \
                         record)",
                        path.display(),
                        record.len()
                    ),
                ));
            }
            if [
                b"MEMBER  HEADER RECORD".as_slice(),
                b"MEMBV8  HEADER RECORD",
            ]
            .iter()
            .any(|name| record[20..].starts_with(name))
                && record.starts_with(b"HEADER RECORD*******")
            {
                datasets += 1;
            }
        }
        if datasets > 1 {
            return Err(failed(
                NAME,
                format!(
                    "{} holds {datasets} datasets, and only a transport file of one can be read",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    /// Refuse a SAS transport file whose last 80-byte record holds a partial row instead
    /// of space padding, which the crate otherwise drops quietly on `UnexpectedEof`.
    fn check_transport_tail(path: &Path) -> Result<()> {
        let unreadable =
            |e: &dyn std::fmt::Display| failed(NAME, format!("read {}: {e}", path.display()));
        let meta = read_xpt_metadata(path).map_err(|e| unreadable(&e))?;
        let mut file = File::open(path).map_err(|e| unreadable(&e))?;
        let file_len = file.metadata().map_err(|e| unreadable(&e))?.len();
        if !file_len.is_multiple_of(80) {
            return Err(failed(
                NAME,
                format!(
                    "read {}: file is cut off mid-record ({} of 80 bytes in the last record)",
                    path.display(),
                    file_len % 80
                ),
            ));
        }
        if meta.row_length == 0 {
            return Ok(());
        }
        let Some(data_bytes) = file_len.checked_sub(meta.data_offset) else {
            return Err(failed(
                NAME,
                format!("read {}: file is shorter than its header", path.display()),
            ));
        };
        let rem = (data_bytes % meta.row_length as u64) as usize;
        if rem == 0 {
            return Ok(());
        }
        if rem >= 80 {
            return Err(failed(
                NAME,
                format!(
                    "read {}: file ends in a partial row ({rem} trailing bytes after the last \
                     complete row)",
                    path.display()
                ),
            ));
        }
        file.seek(SeekFrom::Start(file_len - rem as u64))
            .map_err(|e| unreadable(&e))?;
        let mut tail = [0u8; 80];
        file.read_exact(&mut tail[..rem])
            .map_err(|e| unreadable(&e))?;
        if tail[..rem].iter().any(|&b| b != b' ') {
            return Err(failed(
                NAME,
                format!(
                    "read {}: file ends in a partial row ({rem} trailing bytes after the last \
                     complete row)",
                    path.display()
                ),
            ));
        }
        Ok(())
    }

    /// Check that a `.sas7bdat` file is at least as long as its header says
    /// (`header_length + page_count * page_length`), and return the row count its metadata
    /// declares. The crate treats `UnexpectedEof` on a page read as a quiet end of data.
    fn check_sas(path: &Path) -> Result<usize> {
        let unreadable =
            |e: &dyn std::fmt::Display| failed(NAME, format!("read {}: {e}", path.display()));
        let reader = Sas7bdatReader::open(path).map_err(|e| unreadable(&e))?;
        let header = reader.header();
        let expected_bytes = (header.page_count as u64)
            .checked_mul(header.page_length as u64)
            .and_then(|pages| pages.checked_add(header.header_length as u64))
            .ok_or_else(|| {
                failed(
                    NAME,
                    format!(
                        "read {}: header gives a size too large ({} pages of {} bytes)",
                        path.display(),
                        header.page_count,
                        header.page_length
                    ),
                )
            })?;
        let actual_bytes = std::fs::metadata(path).map_err(|e| unreadable(&e))?.len();
        if actual_bytes < expected_bytes {
            return Err(failed(
                NAME,
                format!(
                    "read {}: file is cut off at {actual_bytes} bytes; its header says \
                     {expected_bytes}",
                    path.display()
                ),
            ));
        }
        Ok(reader.metadata().row_count)
    }

    /// What a Stata display format says its variable's number counts, from 1 January 1960.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum StataPeriod {
        Milliseconds,
        Days,
        /// Of 52 a year, the last taking the days left over.
        Weeks,
        /// Periods of this many months.
        Months(i64),
    }

    impl StataPeriod {
        /// The period a format such as `%tm` or `%tcDD_Mon_CCYY` counts. `None` for a
        /// number that is not a date, and for those that are loaded as stored: a year
        /// (`%ty`), a time counting leap seconds (`%tC`) and a business calendar (`%tb`).
        fn of(format: &str) -> Option<Self> {
            let format = format.trim().strip_prefix('%')?;
            let format = format.strip_prefix('-').unwrap_or(format);
            if format.starts_with('d') {
                return Some(Self::Days);
            }
            Some(match format.strip_prefix('t')?.chars().next()? {
                'c' => Self::Milliseconds,
                'd' => Self::Days,
                'w' => Self::Weeks,
                'm' => Self::Months(1),
                'q' => Self::Months(3),
                'h' => Self::Months(6),
                _ => return None,
            })
        }

        fn sql_type(self) -> &'static str {
            match self {
                Self::Milliseconds => "TIMESTAMP",
                _ => "DATE",
            }
        }

        /// The date or time `count` periods from the start of 1960: the first day of a
        /// week, month, quarter or half-year. `None` when DuckDB cannot hold it.
        fn value(self, count: f64) -> Option<Value> {
            // Far inside i64, and past any date either program holds.
            if !count.is_finite() || count.abs() > 1e15 {
                return None;
            }
            let count = count.floor() as i64;
            let days = match self {
                Self::Milliseconds => {
                    let micros = (count - EPOCH_DAYS * 86_400_000).checked_mul(1_000)?;
                    return Some(Value::Timestamp(TimeUnit::Microsecond, micros));
                }
                Self::Days => count - EPOCH_DAYS,
                Self::Weeks => first_of_month(count.div_euclid(52) * 12) + count.rem_euclid(52) * 7,
                Self::Months(months) => first_of_month(count * months),
            };
            i32::try_from(days).ok().map(Value::Date32)
        }
    }

    /// Days from 1 January 1960 to the Unix epoch.
    const EPOCH_DAYS: i64 = 3653;

    /// The first day of the month `months` after January 1960, in days since the Unix
    /// epoch.
    fn first_of_month(months: i64) -> i64 {
        // Counted from March, so that a leap day ends its year.
        let from_march = months + 1960 * 12 - 2;
        let (year, month) = (from_march.div_euclid(12), from_march.rem_euclid(12));
        365 * year + year.div_euclid(4) - year.div_euclid(100)
            + year.div_euclid(400)
            + (153 * month + 2) / 5
            - 719_468
    }

    /// A number of a Stata row, decoded from its bytes.
    struct StataNumber {
        /// Its variable's place in the file.
        variable: usize,
        /// Its value labels are loaded in its place, so only its missing values are used.
        labelled: bool,
        /// Where its bytes start in the row.
        at: usize,
        stored_as: NumericType,
        /// `None` loads the number as stored.
        period: Option<StataPeriod>,
    }

    impl StataNumber {
        fn sql_type(&self) -> &'static str {
            match (self.period, self.stored_as) {
                (Some(period), _) => period.sql_type(),
                (None, NumericType::Byte) => "TINYINT",
                (None, NumericType::Int) => "SMALLINT",
                (None, NumericType::Long) => "INTEGER",
                (None, NumericType::Float) => "FLOAT",
                (None, NumericType::Double) => "DOUBLE",
            }
        }

        /// The number in `row`, or `None` for one of Stata's missing values: the largest
        /// numbers of each type, of which releases from 8 (format 113) set aside 27.
        /// `Err` holds a number too far off to be a date.
        fn read(&self, row: &[u8], big: bool, version: u16) -> std::result::Result<Value, f64> {
            macro_rules! number {
                ($t:ty) => {{
                    let mut bytes = [0u8; size_of::<$t>()];
                    bytes.copy_from_slice(&row[self.at..self.at + size_of::<$t>()]);
                    if big {
                        bytes.reverse();
                    }
                    <$t>::from_le_bytes(bytes)
                }};
            }
            let old = version < 113;
            let (count, stored) = match self.stored_as {
                NumericType::Byte => {
                    let v = number!(i8);
                    let present = v <= if old { 126 } else { 100 };
                    (present.then_some(f64::from(v)), Value::TinyInt(v))
                }
                NumericType::Int => {
                    let v = number!(i16);
                    let present = v <= if old { 32_766 } else { 32_740 };
                    (present.then_some(f64::from(v)), Value::SmallInt(v))
                }
                NumericType::Long => {
                    let v = number!(i32);
                    let present = v <= if old { 2_147_483_646 } else { 2_147_483_620 };
                    (present.then_some(f64::from(v)), Value::Int(v))
                }
                NumericType::Float => {
                    let v = number!(f32);
                    let present = v < f32::from_bits(0x7f00_0000);
                    (present.then_some(f64::from(v)), Value::Float(v))
                }
                NumericType::Double => {
                    let v = number!(f64);
                    let present = v < f64::from_bits(0x7fe0_0000_0000_0000);
                    (present.then_some(v), Value::Double(v))
                }
            };
            match (count, self.period) {
                (None, _) => Ok(Value::Null),
                (Some(_), None) => Ok(stored),
                (Some(count), Some(period)) => period.value(count).ok_or(count),
            }
        }
    }

    /// The numbers of a Stata file that arc reads from its rows: the dates, and what the
    /// crate gives as text that is not a label.
    ///
    /// The crate converts them itself with no way to turn that off, taking weeks, months,
    /// quarters and years for days, and dropping a time whose display format shows a date.
    /// Of a labelled variable it gives an extended missing value as the text `NaN`, and it
    /// takes a variable naming a label set the file does not define for a labelled one.
    struct StataDates {
        rows: BufReader<File>,
        row: Vec<u8>,
        big: bool,
        version: u16,
        /// In the order of their variables.
        numbers: Vec<StataNumber>,
    }

    impl StataDates {
        /// `labels` says whether value labels are loaded in place of the numbers they label.
        fn open(path: &Path, labels: bool) -> std::result::Result<Self, String> {
            let reader = StataReader::open(path).map_err(|e| e.to_string())?;
            let (header, metadata) = (reader.header(), reader.metadata());
            let mut numbers = Vec::new();
            let mut at = 0;
            for (i, (variable, width)) in metadata
                .variables
                .iter()
                .zip(&metadata.storage_widths)
                .enumerate()
            {
                // A number's own formats start with a digit, as in `%9.0g`.
                let format = variable.format.as_deref().unwrap_or_default().trim();
                let dated = format
                    .trim_start_matches('%')
                    .trim_start_matches('-')
                    .starts_with(|c: char| c.is_ascii_alphabetic());
                let label_set = variable.value_label_name.as_ref().filter(|_| labels);
                let labelled = label_set
                    .is_some_and(|name| metadata.value_labels.iter().any(|set| set.name == *name));
                if let VarType::Numeric(stored_as) = variable.var_type
                    && (dated || label_set.is_some())
                {
                    numbers.push(StataNumber {
                        variable: i,
                        labelled,
                        at,
                        stored_as,
                        period: StataPeriod::of(format).filter(|_| !labelled),
                    });
                }
                at += usize::from(*width);
            }
            // From format 117 the rows follow a `<data>` tag.
            let tag = if header.version >= 117 { 6 } else { 0 };
            let start = metadata
                .data_offset
                .ok_or("it does not say where its rows are")?
                + tag;
            let mut rows = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
            rows.seek(SeekFrom::Start(start))
                .map_err(|e| e.to_string())?;
            Ok(Self {
                rows,
                row: vec![0; at],
                big: header.endian == Endian::Big,
                version: header.version,
                numbers,
            })
        }

        /// Each number's values in the next `height` rows.
        fn next(&mut self, height: usize) -> std::result::Result<Vec<Vec<Value>>, String> {
            let mut columns = vec![Vec::with_capacity(height); self.numbers.len()];
            if self.numbers.is_empty() {
                return Ok(columns);
            }
            for _ in 0..height {
                self.rows
                    .read_exact(&mut self.row)
                    .map_err(|e| e.to_string())?;
                for (column, number) in columns.iter_mut().zip(&self.numbers) {
                    column.push(number.read(&self.row, self.big, self.version).map_err(
                        |count| {
                            format!(
                                "variable {} holds {count}, too far off to be a date",
                                number.variable + 1
                            )
                        },
                    )?);
                }
            }
            Ok(columns)
        }
    }

    /// The crate's batches of rows.
    ///
    /// Dropped with rows still to come, as on an error, its iterators for every format but
    /// `.sas7bdat` wait for threads that are themselves waiting to hand over a batch. A
    /// thread of its own takes what is left, so those finish and the error is not kept
    /// waiting for the rest of the file.
    struct Batches {
        /// `None` once every row is read.
        rows: Option<ReadstatBatchIter>,
        waits_when_dropped: bool,
    }

    impl Iterator for Batches {
        type Item = <ReadstatBatchIter as Iterator>::Item;

        fn next(&mut self) -> Option<Self::Item> {
            let batch = self.rows.as_mut()?.next();
            if batch.is_none() {
                self.rows = None;
            }
            batch
        }
    }

    impl Drop for Batches {
        fn drop(&mut self) {
            if let Some(rows) = self.rows.take()
                && self.waits_when_dropped
            {
                std::thread::spawn(move || rows.for_each(drop));
            }
        }
    }

    /// How a column's cells become DuckDB values.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Conversion {
        AsRead,
        /// SPSS and SAS times: seconds elapsed, which may pass a day or be negative.
        Elapsed,
        /// A Stata number read by [`StataDates`], and its DuckDB type.
        Stored(&'static str),
        /// A Stata variable's labels, `NULL` where [`StataDates`] finds a missing value.
        Labelled,
    }

    impl Conversion {
        fn sql_type(self, data_type: &DataType) -> &'static str {
            match self {
                Self::Elapsed => return "INTERVAL",
                Self::Stored(sql_type) => return sql_type,
                Self::Labelled => return "VARCHAR",
                Self::AsRead => {}
            }
            match data_type {
                DataType::Boolean => "BOOLEAN",
                DataType::Int8 => "TINYINT",
                DataType::Int16 => "SMALLINT",
                DataType::Int32 => "INTEGER",
                DataType::Int64 => "BIGINT",
                DataType::Float32 => "FLOAT",
                DataType::Float64 => "DOUBLE",
                DataType::Date => "DATE",
                DataType::Datetime(..) => "TIMESTAMP",
                _ => "VARCHAR",
            }
        }
    }

    fn value(cell: AnyValue) -> Value {
        let at = |t: i64, unit: FrameUnit| {
            // DuckDB's TIMESTAMP is in microseconds, whatever unit the frame uses.
            let micros = match unit {
                FrameUnit::Nanoseconds => t.div_euclid(1_000),
                FrameUnit::Microseconds => t,
                FrameUnit::Milliseconds => t.saturating_mul(1_000),
            };
            Value::Timestamp(TimeUnit::Microsecond, micros)
        };
        match cell {
            AnyValue::Null => Value::Null,
            AnyValue::Boolean(v) => Value::Boolean(v),
            AnyValue::Int8(v) => Value::TinyInt(v),
            AnyValue::Int16(v) => Value::SmallInt(v),
            AnyValue::Int32(v) => Value::Int(v),
            AnyValue::Int64(v) => Value::BigInt(v),
            // The crate's reading of Stata's extended missing values, `.a` to `.z`. None
            // of these programs stores a NaN of its own.
            AnyValue::Float32(v) if v.is_nan() => Value::Null,
            AnyValue::Float64(v) if v.is_nan() => Value::Null,
            AnyValue::Float32(v) => Value::Float(v),
            AnyValue::Float64(v) => Value::Double(v),
            AnyValue::Date(days) => Value::Date32(days),
            AnyValue::Datetime(t, unit, _) => at(t, unit),
            AnyValue::DatetimeOwned(t, unit, _) => at(t, unit),
            AnyValue::String(v) => Value::Text(v.to_string()),
            AnyValue::StringOwned(v) => Value::Text(v.to_string()),
            other => Value::Text(other.to_string()),
        }
    }

    /// A value of a portable file without the spaces that pad a text, which the crate takes
    /// off for every other format. A text of nothing else is missing.
    fn unpadded(value: Value) -> Value {
        match value {
            Value::Text(text) => match text.trim_end_matches(' ') {
                "" => Value::Null,
                kept => Value::Text(kept.to_string()),
            },
            other => other,
        }
    }

    /// A time column's values as intervals.
    ///
    /// The crate gives elapsed seconds as a time of day, and the frame marks one outside
    /// 0 to 24 hours as missing. It keeps the number it marked, where a value the file has
    /// missing is stored as 0, so the two can be told apart. An SPSS
    /// time is already cut to the whole second.
    fn elapsed(series: &Series) -> polars_core::error::PolarsResult<Vec<Value>> {
        let stored = series.to_physical_repr();
        let mut values = Vec::with_capacity(series.len());
        for chunk in stored.i64()?.downcast_iter() {
            let present = chunk.validity();
            for (row, nanos) in chunk.values().iter().enumerate() {
                let missing = *nanos == 0 && present.is_some_and(|p| !p.get_bit(row));
                values.push(if missing {
                    Value::Null
                } else {
                    Value::Interval {
                        months: 0,
                        days: 0,
                        nanos: *nanos,
                    }
                });
            }
        }
        Ok(values)
    }

    /// Push a frame's rows. `stored` holds the numbers [`StataDates`] read, in order.
    fn append(
        frame: &DataFrame,
        conversions: &[Conversion],
        stored: Vec<Vec<Value>>,
        push: &mut dyn FnMut(Vec<Value>) -> Result<()>,
    ) -> Result<()> {
        let mut stored = stored.into_iter();
        let mut columns = Vec::with_capacity(conversions.len());
        for (column, conversion) in frame.columns().iter().zip(conversions) {
            let series = column.as_materialized_series();
            let cells = match conversion {
                Conversion::AsRead => series.rechunk().iter().map(value).collect(),
                Conversion::Elapsed => elapsed(series).map_err(|e| failed(NAME, e))?,
                Conversion::Stored(_) => stored.next().unwrap_or_default(),
                Conversion::Labelled => series
                    .rechunk()
                    .iter()
                    .zip(stored.next().unwrap_or_default())
                    .map(|(label, number)| match number {
                        Value::Null => Value::Null,
                        _ => value(label),
                    })
                    .collect(),
            };
            columns.push(cells.into_iter());
        }
        for _ in 0..frame.height() {
            push(
                columns
                    .iter_mut()
                    .map(|cells| cells.next().unwrap_or(Value::Null))
                    .collect(),
            )?;
        }
        Ok(())
    }

    /// The table's columns and how each is converted.
    fn layout<'a>(
        fields: impl Iterator<Item = (impl std::fmt::Display, &'a DataType)>,
        dates: Option<&StataDates>,
    ) -> (Vec<Column>, Vec<Conversion>) {
        fields
            .enumerate()
            .map(|(i, (name, data_type))| {
                let number = dates.and_then(|d| d.numbers.iter().find(|n| n.variable == i));
                let conversion = match (number, data_type) {
                    (Some(number), _) if number.labelled => Conversion::Labelled,
                    (Some(number), _) => Conversion::Stored(number.sql_type()),
                    (None, DataType::Time) => Conversion::Elapsed,
                    _ => Conversion::AsRead,
                };
                (
                    Column::new(name.to_string(), conversion.sql_type(data_type)),
                    conversion,
                )
            })
            .unzip()
    }

    /// SPSS's name for a print format's numeric code.
    fn spss_format(code: i64) -> Option<&'static str> {
        Some(match code {
            1 => "A",
            2 => "AHEX",
            3 => "COMMA",
            4 => "DOLLAR",
            5 => "F",
            6 => "IB",
            7 => "PIBHEX",
            8 => "P",
            9 => "PIB",
            10 => "PK",
            11 => "RB",
            12 => "RBHEX",
            15 => "Z",
            16 => "N",
            17 => "E",
            20 => "DATE",
            21 => "TIME",
            22 => "DATETIME",
            23 => "ADATE",
            24 => "JDATE",
            25 => "DTIME",
            26 => "WKDAY",
            27 => "MONTH",
            28 => "MOYR",
            29 => "QYR",
            30 => "WKYR",
            31 => "PCT",
            32 => "DOT",
            33 => "CCA",
            34 => "CCB",
            35 => "CCC",
            36 => "CCD",
            37 => "CCE",
            38 => "EDATE",
            39 => "SDATE",
            40 => "MTIME",
            41 => "YMDHMS",
            _ => return None,
        })
    }

    /// A variable's display format as its own program writes it, such as `F8.2`.
    fn format_of(variable: &serde_json::Value) -> Option<String> {
        if let Some(format) = variable["format"].as_str() {
            return Some(format.to_string()).filter(|f| !f.is_empty());
        }
        let name = spss_format(variable["format_type"].as_i64()?)?;
        let width = variable["format_width"].as_i64().unwrap_or(0);
        Some(match variable["format_decimals"].as_i64() {
            Some(decimals) if decimals > 0 => format!("{name}{width}.{decimals}"),
            _ if width > 0 => format!("{name}{width}"),
            _ => name.to_string(),
        })
    }

    pub(super) fn run(cfg: &StatisticsReadConfig, ctx: &OpContext) -> Result<StepOutput> {
        let path = ctx.dir.join(&cfg.path);
        let format = FileFormat::of(&path).ok_or_else(|| {
            failed(
                NAME,
                format!(
                    "{} is not a file it reads: `path` ends in .sas7bdat or .xpt (SAS), .sav, \
                     .zsav or .por (SPSS), or .dta (Stata)",
                    path.display()
                ),
            )
        })?;
        if cfg.values == CodedValues::Labels && !format.has_value_labels() {
            return Err(failed(
                NAME,
                format!(
                    "`values: labels` needs value labels, and they can be read only from .sav, \
                     .zsav and .dta files, not from {}",
                    path.display()
                ),
            ));
        }
        File::open(&path).map_err(|e| failed(NAME, format!("open {}: {e}", path.display())))?;
        if format == FileFormat::SasTransport {
            check_transport(&path)?;
        }
        no_panic(NAME, &path, || load(cfg, ctx, &path, format))
    }

    fn load(
        cfg: &StatisticsReadConfig,
        ctx: &OpContext,
        path: &Path,
        format: FileFormat,
    ) -> Result<StepOutput> {
        let unreadable =
            |e: &dyn std::fmt::Display| failed(NAME, format!("read {}: {e}", path.display()));
        let expected_rows = match format {
            FileFormat::Sas => Some(check_sas(path)?),
            FileFormat::SasTransport => {
                check_transport_tail(path)?;
                None
            }
            _ => None,
        };
        let loader = Loader::open(NAME, ctx.db_path)?;
        let mut columns;
        let conversions;
        let names: Vec<String>;
        let renames;
        let labels = cfg.values == CodedValues::Labels;
        if let Some(stream) = format.stream() {
            let options = || ScanOptions {
                preserve_order: Some(true),
                value_labels_as_strings: Some(labels),
                ..ScanOptions::default()
            };
            let schema =
                readstat_schema(path, Some(options()), Some(stream)).map_err(|e| unreadable(&e))?;
            let mut dates = if format == FileFormat::Stata {
                Some(StataDates::open(path, labels).map_err(|e| unreadable(&e))?)
            } else {
                None
            };
            (columns, conversions) = layout(schema.iter(), dates.as_ref());
            names = columns.iter().map(|c| c.name.clone()).collect();
            renames = number_repeated_names(&mut columns);
            let rows = readstat_batch_iter(path, Some(options()), Some(stream), None, None, None)
                .map_err(|e| unreadable(&e))?;
            let batches = Batches {
                rows: Some(rows),
                waits_when_dropped: format != FileFormat::Sas,
            };
            let loaded = loader.table(&cfg.output, &columns, |push| {
                for batch in batches {
                    let batch = batch.map_err(|e| unreadable(&e))?;
                    let stored = match &mut dates {
                        Some(dates) => dates.next(batch.height()).map_err(|e| unreadable(&e))?,
                        None => Vec::new(),
                    };
                    append(&batch, &conversions, stored, push)?;
                }
                Ok(())
            })?;
            if let Some(expected_rows) = expected_rows
                && loaded < expected_rows
            {
                return Err(failed(
                    NAME,
                    format!(
                        "read {}: file ended after {loaded} of the {expected_rows} rows its header \
                         says",
                        path.display()
                    ),
                ));
            }
        } else {
            let (_, frame) = read_por(path).map_err(|e| unreadable(&e))?;
            (columns, conversions) = layout(frame.schema().iter(), None);
            names = columns.iter().map(|c| c.name.clone()).collect();
            renames = number_repeated_names(&mut columns);
            loader.table(&cfg.output, &columns, |push| {
                append(&frame, &conversions, Vec::new(), &mut |row| {
                    push(row.into_iter().map(unpadded).collect())
                })
            })?;
        }

        if let Some(table) = &cfg.variables {
            let json = match format.stream() {
                Some(stream) => {
                    readstat_metadata_json(path, Some(stream)).map_err(|e| unreadable(&e))?
                }
                None => metadata_json_por(path).map_err(|e| unreadable(&e))?,
            };
            let metadata: serde_json::Value =
                serde_json::from_str(&json).map_err(|e| unreadable(&e))?;
            let variables = metadata["variables"]
                .as_array()
                .or_else(|| metadata["columns"].as_array())
                .map(Vec::as_slice)
                .unwrap_or_default();
            let layout = [
                Column::new("position", "INTEGER"),
                Column::new("column_name", "VARCHAR"),
                Column::new("label", "VARCHAR"),
                Column::new("format", "VARCHAR"),
                Column::new("value_labels", "JSON"),
            ];
            loader.table(table, &layout, |push| {
                for (position, (name, column)) in (1..).zip(names.iter().zip(&columns)) {
                    let none = serde_json::Value::Null;
                    let variable = variables
                        .iter()
                        .find(|v| v["name"].as_str() == Some(name))
                        .unwrap_or(&none);
                    push(vec![
                        Value::Int(position),
                        Value::Text(column.name.clone()),
                        text(variable["label"].as_str().filter(|l| !l.is_empty())),
                        text(format_of(variable)),
                        text(variable.get("value_labels").map(|l| l.to_string())),
                    ])?;
                }
                Ok(())
            })?;
        }
        loader.finish()?;
        let mut notes: String = renames
            .iter()
            .map(|(was, now)| {
                format!(
                    "{NAME}: column '{was}' is loaded as '{now}', since another differs from it \
                     only in case\n"
                )
            })
            .collect();
        if format == FileFormat::SpssPortable {
            notes.push_str(&format!(
                "{NAME}: missing values declared in a .por file are not read, so any are loaded \
                 as stored\n"
            ));
        }
        Ok(step_output(notes))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_portable_text_loses_its_padding_and_nothing_else() {
            for (stored, want) in [
                ("", None),
                ("   ", None),
                ("Bo ", Some("Bo")),
                (" a b", Some(" a b")),
            ] {
                assert_eq!(
                    unpadded(Value::Text(stored.to_string())),
                    text(want),
                    "{stored:?}"
                );
            }
            assert_eq!(unpadded(Value::Int(1)), Value::Int(1));
        }

        #[test]
        fn a_format_is_written_as_its_own_program_writes_it() {
            for (variable, want) in [
                (serde_json::json!({"format": "%9.0g"}), Some("%9.0g")),
                (
                    serde_json::json!({"format_type": 5, "format_width": 8, "format_decimals": 2}),
                    Some("F8.2"),
                ),
                (
                    serde_json::json!({"format_type": 20, "format_width": 11, "format_decimals": 0}),
                    Some("DATE11"),
                ),
                (serde_json::json!({"format": null}), None),
                (serde_json::json!({"format_type": 99}), None),
            ] {
                assert_eq!(format_of(&variable).as_deref(), want, "{variable}");
            }
        }

        #[test]
        fn a_stata_number_is_dated_by_the_period_its_format_counts() {
            let day = |date: &str| {
                let at = humantime::parse_rfc3339(&format!("{date}T00:00:00Z")).unwrap();
                let seconds = at.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
                Value::Date32(i32::try_from(seconds / 86_400).unwrap())
            };
            for (format, count, want) in [
                ("%td", 24108.0, day("2026-01-02")),
                ("%d", 24108.0, day("2026-01-02")),
                ("%-tdDD_Mon_CCYY", 24108.0, day("2026-01-02")),
                ("%tw", 3433.0, day("2026-01-08")),
                ("%tm", 792.0, day("2026-01-01")),
                ("%tm", 529.0, day("2004-02-01")),
                ("%tm", 530.0, day("2004-03-01")),
                ("%tq", 265.0, day("2026-04-01")),
                ("%th", 133.0, day("2026-07-01")),
                ("%tm", -1.0, Value::Date32(-3684)),
                (
                    "%tcHH:MM",
                    315_619_200_000.0,
                    Value::Timestamp(TimeUnit::Microsecond, 0),
                ),
            ] {
                let period = StataPeriod::of(format).unwrap();
                assert_eq!(period.value(count), Some(want), "{format} {count}");
            }
            for format in ["%ty", "%tC", "%tbnyse", "%9.0g", "%10s", ""] {
                assert_eq!(StataPeriod::of(format), None, "{format}");
            }
            assert_eq!(StataPeriod::Days.value(1e12), None);
        }

        #[test]
        fn a_stata_number_is_read_in_either_byte_order_with_its_missing_values() {
            let read = |stored_as, bytes: &[u8], big, version| {
                let number = StataNumber {
                    variable: 0,
                    labelled: false,
                    at: 1,
                    stored_as,
                    period: None,
                };
                number.read(&[&[9], bytes].concat(), big, version)
            };
            use NumericType::{Byte, Double, Float, Int, Long};
            for (big, version) in [(false, 118), (true, 118), (true, 110)] {
                let order = |mut bytes: Vec<u8>| {
                    if !big {
                        bytes.reverse();
                    }
                    bytes
                };
                let check = |stored_as, bytes: Vec<u8>, want| {
                    let got = read(stored_as, &order(bytes), big, version);
                    assert_eq!(got, Ok(want), "{stored_as:?} {big} {version}");
                };
                check(Int, vec![0x07, 0xea], Value::SmallInt(2026));
                check(Long, 792i32.to_be_bytes().to_vec(), Value::Int(792));
                check(Float, 792f32.to_be_bytes().to_vec(), Value::Float(792.0));
                check(Double, (-1f64).to_be_bytes().to_vec(), Value::Double(-1.0));
                // `.`, and the `.a` that releases from 8 added.
                check(
                    Double,
                    0x7fe0_0000_0000_0000u64.to_be_bytes().to_vec(),
                    Value::Null,
                );
                check(
                    Double,
                    0x7fe0_0100_0000_0000u64.to_be_bytes().to_vec(),
                    Value::Null,
                );
                check(Float, 0x7f00_0800u32.to_be_bytes().to_vec(), Value::Null);
            }
            assert_eq!(read(Byte, &[101], false, 118), Ok(Value::Null));
            assert_eq!(read(Byte, &[101], false, 110), Ok(Value::TinyInt(101)));
            assert_eq!(read(Byte, &[127], false, 110), Ok(Value::Null));
        }

        #[test]
        fn a_transport_file_of_two_datasets_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            let one = std::fs::read("tests/fixtures/readers/survey.xpt").unwrap();
            let path = dir.path().join("two.xpt");
            std::fs::write(&path, &one).unwrap();
            check_transport(&path).unwrap();
            // The library header takes three records; what follows is a dataset.
            std::fs::write(&path, [&one[..], &one[240..]].concat()).unwrap();
            let error = check_transport(&path).unwrap_err().to_string();
            assert!(error.contains("holds 2 datasets"), "{error}");
        }

        #[test]
        fn a_cut_off_transport_file_is_refused() {
            let dir = tempfile::tempdir().unwrap();
            for fixture in ["survey.xpt", "elapsed.xpt"] {
                let path = Path::new("tests/fixtures/readers").join(fixture);
                check_transport(&path).unwrap();
                check_transport_tail(&path).unwrap();
            }
            let xpt = std::fs::read("tests/fixtures/readers/survey.xpt").unwrap();
            let path = dir.path().join("cut.xpt");
            // Cut mid-record (not a multiple of 80 bytes).
            std::fs::write(&path, &xpt[..1550]).unwrap();
            let error = check_transport(&path).unwrap_err().to_string();
            assert!(error.contains("cut off mid-record"), "{error}");
            let tail_error = check_transport_tail(&path).unwrap_err().to_string();
            assert!(tail_error.contains("cut off mid-record"), "{tail_error}");

            // Cut on an 80-byte boundary mid-row (trailing bytes are not space padding).
            std::fs::write(&path, &xpt[..1520]).unwrap();
            check_transport(&path).unwrap();
            let error = check_transport_tail(&path).unwrap_err().to_string();
            assert!(error.contains("partial row"), "{error}");

            // A wide row (> 80 bytes) cut on an 80-byte boundary inside >= 80 bytes of
            // leading ASCII spaces still leaves rem >= 80 and must be refused.
            let mut wide = xpt[..1440].to_vec();
            // Widen the second variable (NAME, namestr at 640 + 140) from 3 to 168 bytes
            // so row_length becomes 200.
            wide[640 + 140 + 4..640 + 140 + 6].copy_from_slice(&168u16.to_be_bytes());
            let valid_wide = [&wide[..], &[b' '; 240]].concat();
            std::fs::write(&path, &valid_wide).unwrap();
            check_transport(&path).unwrap();
            check_transport_tail(&path).unwrap();
            let cut_wide = [&wide[..], &[b' '; 320]].concat();
            std::fs::write(&path, &cut_wide).unwrap();
            check_transport(&path).unwrap();
            let error = check_transport_tail(&path).unwrap_err().to_string();
            assert!(error.contains("partial row"), "{error}");
        }

        #[test]
        fn a_cut_off_sas_file_is_refused() {
            assert_eq!(
                check_sas(Path::new("tests/fixtures/readers/airline.sas7bdat")).unwrap(),
                32
            );
            let dir = tempfile::tempdir().unwrap();
            let mut file = std::fs::read("tests/fixtures/readers/airline.sas7bdat").unwrap();
            // Claim 2 pages in the header while keeping only page 0 on disk.
            file[204..208].copy_from_slice(&2u32.to_le_bytes());
            let path = dir.path().join("cut.sas7bdat");
            std::fs::write(&path, &file).unwrap();
            let error = check_sas(&path).unwrap_err().to_string();
            assert!(
                error.contains("cut off at 5120 bytes; its header says 9216"),
                "{error}"
            );
        }
    }
}

/// What the step does, for the described-examples test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = StatisticsReadConfig::parse(with)?;
    Ok(serde_json::json!({
        "path": cfg.path,
        "output": cfg.output,
        "variables": cfg.variables,
        "values": cfg.values.as_str(),
    }))
}
