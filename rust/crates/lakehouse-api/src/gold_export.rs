//! ADR 0010 — Gold export to Iceberg, from Rust.
//!
//! Reads a Gold mart from a `ClickHouse` `MergeTree` table
//! (`lakehouse-clickhouse::ChClient`) and appends it to an Iceberg table in
//! the `gold` namespace through Lakekeeper (`lakehouse-iceberg`), using the
//! exact write path G1(a) proved end to end: `iceberg-rust` +
//! `iceberg-catalog-rest`, vended credentials, format-version 2.
//!
//! This module owns exactly the glue G1's own crate boundary left out on
//! purpose (`lakehouse-iceberg`'s doc comment: "Console/route wiring" is
//! not that crate's job) — `ClickHouse`'s `FORMAT JSON` row/column shape
//! in, an Arrow `RecordBatch` matching a Gold Iceberg schema out. Nothing
//! here is Iceberg- or `ClickHouse`-specific in a way that couldn't move
//! into either crate later; it stays here because it is the one piece that
//! genuinely needs both.
//!
//! # Why a fresh `RecordBatch` schema every export, not a stored one
//!
//! A Gold mart's column set is discovered from `ClickHouse`'s `FORMAT
//! JSON` response (`meta`), not declared anywhere in this codebase ahead
//! of time — the same "no hand-authored schema" stance `lakehouse-iceberg`
//! takes internally (`BronzeTable::schema`'s doc comment: derive the Arrow
//! schema from the Iceberg one, never hand-write it). [`ch_type_to_field`]
//! is the one place a `ClickHouse` type name is translated to an Iceberg
//! [`iceberg::spec::Type`]; unsupported types fail the export loudly
//! rather than silently dropping or mis-typing a column.
//!
//! # Why batches, a row cap, and `toTimeZone(..., 'UTC')` — three code-review fixes
//!
//! [`export_mart`] used to read an entire mart into memory in one
//! `ClickHouse` response, then build one Arrow `RecordBatch` from all of
//! it, then hand that whole batch to the Parquet writer — three full
//! copies of the mart alive at once, with no limit on how big the mart
//! could be. A large mart OOMs the whole `lakehouse-api` process, taking
//! down every other route it serves, not just this export. Three fixes,
//! all in this module:
//!
//! 1. **A hard row cap, checked before any row data is read.**
//!    [`export_mart`] first runs `SELECT count() FROM <mart>` and compares
//!    it against `GOLD_EXPORT_MAX_ROWS`
//!    (`crate::config::Config::gold_export_max_rows`); a mart over the cap
//!    fails with [`GoldExportError::RowCapExceeded`], naming both the mart
//!    and the cap, rather than silently truncating — truncating would
//!    publish a partial mart to Iceberg as though it were complete, which
//!    is a worse failure than refusing outright.
//! 2. **Bounded batches, not one whole-mart materialization.** Rows are
//!    read `GOLD_EXPORT_BATCH_SIZE`
//!    (`crate::config::Config::gold_export_batch_size`) at a time
//!    (`SELECT ... LIMIT n OFFSET n FORMAT JSON`) and written to Parquet
//!    one batch at a time with `GoldTable::stage_batch`. All the staged
//!    Parquet files are then committed in ONE `GoldTable::commit_staged`
//!    transaction after the loop (DATA-63): only the small `Vec<DataFile>`
//!    descriptors survive between batches, never the `RecordBatch` data,
//!    so peak memory is bounded by one batch, not the whole mart. An
//!    outside reader therefore sees either none of the new copy or ALL of
//!    it in one atomic snapshot, never a prefix of it. This is
//!    `LIMIT`/`OFFSET` pagination over repeated HTTP
//!    requests, not a single streaming response — a true single-pass
//!    streaming rewrite (reading `ClickHouse`'s `FORMAT JSONEachRow` as an
//!    incremental byte stream) would remove the pagination-stability
//!    caveat below, but requires a new streaming response mode on
//!    `lakehouse-clickhouse::ChClient` (which today always buffers a full
//!    response body — see that crate's `query`); this build accepts the
//!    caveat instead of taking on that broader change. Every batch query
//!    also carries an explicit `ORDER BY` over every source column (see
//!    [`export_mart`]'s "why `ORDER BY` every column" note) so that, absent
//!    concurrent writes to the SOURCE mart during the export (a separate
//!    concern from the single-flight guard on concurrent EXPORTS —
//!    `crate::gold_lock` — which only serializes callers of THIS API, not
//!    whatever else may be writing into `ClickHouse`), each `OFFSET` page
//!    reads a stable, non-overlapping slice.
//! 3. **`toTimeZone(col, 'UTC')` instead of blindly appending `Z`.** See
//!    [`select_projection`]'s doc comment.

use std::sync::Arc;

use arrow_array::{
    ArrayRef, BooleanArray, Date32Array, Decimal128Array, Float64Array, Int64Array, RecordBatch,
    StringArray, TimestampMicrosecondArray,
};
use iceberg::spec::{DataFile, NestedField, PrimitiveType, Type};
use lakehouse_clickhouse::{ChClient, ChColumn, ChError};
use lakehouse_core::ApiError;
use lakehouse_core::secret::SecretValue;
use lakehouse_iceberg::{
    IcebergClient, IcebergClientConfig, IcebergError,
    gold::{self, PublishZone},
};
use serde_json::{Map, Value};
use thiserror::Error;
use time::Date;
use time::format_description::well_known::Iso8601;

use crate::state::AppState;

/// Errors exporting a Gold mart to Iceberg.
#[derive(Debug, Error)]
pub enum GoldExportError {
    /// Reading the source mart from `ClickHouse` failed.
    ///
    /// Its `Display` is for the log, never for a response or a stored row
    /// (`DATA-49`, QA `LH-DATA-1-01`): `routes::gold`'s `From` impl classifies
    /// it into fixed words and a reference first.
    #[error("reading Gold mart from ClickHouse failed: {0}")]
    ClickHouse(#[from] ChError),
    /// A `ClickHouse` column type has no supported Iceberg/Arrow mapping —
    /// see [`ch_type_to_field`].
    #[error("column {column:?} has unsupported ClickHouse type {ch_type:?}: {reason}")]
    UnsupportedColumn {
        /// The offending column's name.
        column: String,
        /// The offending column's `ClickHouse` type string, verbatim.
        ch_type: String,
        /// Why the mapping failed.
        reason: String,
    },
    /// Building the Arrow batch from `ClickHouse` row data failed (a value
    /// did not parse as its declared column type).
    ///
    /// The text can hold a cell value and the Arrow or Iceberg library's own
    /// words, so its `Display` is for the log, never for a response or a
    /// stored row (`DATA-49`, QA `LH-DATA-1-01`): `routes::gold`'s `From` impl
    /// classifies it into fixed words and a reference first.
    #[error("failed to build export batch: {0}")]
    Batch(String),
    /// The Iceberg catalog/write path failed.
    ///
    /// Its `Display` can hold catalog URLs and object keys, so it is for the
    /// log, never for a response or a stored row (`DATA-49`, QA
    /// `LH-DATA-1-01`): `routes::gold`'s `From` impl classifies it first.
    #[error("Iceberg export failed: {0}")]
    Iceberg(#[from] IcebergError),
    /// The source mart has more rows than `GOLD_EXPORT_MAX_ROWS` allows.
    /// Refusing outright — rather than exporting the first `max_rows` rows
    /// and calling it done — is deliberate: a silently truncated mart in
    /// Iceberg looks complete to every downstream reader, and there is no
    /// way for them to tell it isn't. See the module doc comment's "Why
    /// batches, a row cap, ..." section.
    #[error(
        "mart {mart:?} has {row_count} rows, exceeding GOLD_EXPORT_MAX_ROWS \
         ({cap}); refusing to export a partial mart silently — raise \
         GOLD_EXPORT_MAX_ROWS or export a smaller mart"
    )]
    RowCapExceeded {
        /// The mart name the cap was checked against.
        mart: String,
        /// The source mart's actual row count (`SELECT count()`).
        row_count: u64,
        /// The configured `GOLD_EXPORT_MAX_ROWS` value.
        cap: u64,
    },
    /// WS7 item D2: [`export_batch_sql`] refused a batch query — a fixed,
    /// non-leaking message from
    /// `policy_engine::enforcement_error_message`, never the raw
    /// Postgres/`sqlparser` text (`AGENTS.md` rule 4). A refusal on the
    /// FIRST batch (the common case — a governed table's obligations
    /// don't usually change mid-export) aborts the whole export before
    /// any data is written to Iceberg at all.
    #[error("Gold export refused by the policy engine: {0}")]
    PolicyRefused(String),
    /// `GOV-7` D5: the export reads a table the owner's roles do not
    /// include. Carried as the answer itself, so the route returns the tenant
    /// gate's own 404 and sentence (`D2`) instead of folding it into the 422
    /// above.
    #[error("{0}")]
    PolicyTableRefused(ApiError),
    /// `SEC-50`: the tenant gate refused the export before it read
    /// anything. The gate's own error travels as it is, so the caller
    /// sees the status the gate would have answered — a fixed sentence,
    /// never an upstream text (`AGENTS.md` rule 4).
    ///
    /// No `#[from]`: a `From<ApiError>` on this variant would turn every
    /// future `?` on an `ApiError` anywhere in this file into "tenant
    /// gate refused" — a refusal the caller would read as the gate's own
    /// sentence when it is something else entirely. The one gate call
    /// wraps its error explicitly (`PR #281` review round 1, NIT).
    #[error("{0}")]
    TenantGateRefused(ApiError),
    /// `DATA-6` D7: the mart's own Iceberg table name is the latest-copy
    /// table of ANOTHER published table (it carries the
    /// `rantai.latest-copy-of` marker the Dagster op writes). Publishing
    /// into it would make the two features fight over one table, so the
    /// export refuses before it appends anything. The `Display` is a
    /// fixed sentence naming the mart — safe for a response, no upstream
    /// words — and the route maps it to a 422.
    #[error(
        "the Iceberg table for mart {mart:?} is the latest-copy table of another \
         published table; rename the mart"
    )]
    TargetIsLatestCopy {
        /// The mart whose sanitized name collides with a latest-copy table.
        mart: String,
    },
}

/// One column's resolved Iceberg + Arrow shape, plus enough to parse a
/// `ClickHouse` JSON cell into the right Arrow array.
struct ColumnPlan {
    name: String,
    field_id: i32,
    primitive: PrimitiveType,
    nullable: bool,
}

/// Strips a `ClickHouse` `Nullable(X)` wrapper, returning `(inner_type,
/// nullable)`.
fn unwrap_nullable(ch_type: &str) -> (&str, bool) {
    ch_type
        .strip_prefix("Nullable(")
        .and_then(|rest| rest.strip_suffix(')'))
        .map_or((ch_type, false), |inner| (inner, true))
}

/// The most digits an Iceberg `decimal` holds (`iceberg::spec`'s
/// `MAX_DECIMAL_PRECISION`): `Decimal128` is 16 bytes, and 38 digits is the
/// largest base-10 precision that fits.
const MAX_ICEBERG_DECIMAL_PRECISION: u32 = 38;

/// The precision and scale of a `ClickHouse` decimal type name, or `None` when
/// `base` is not one (`DATA-48`, QA `LH-DATA-1-51`).
///
/// Accepts `Decimal(P, S)`, `Decimal(P)` (scale 0) and the width aliases
/// `Decimal32(S)` (9), `Decimal64(S)` (18), `Decimal128(S)` (38) and
/// `Decimal256(S)` (76). Spaces around the numbers are trimmed, nothing else is
/// lenient. A precision above [`MAX_ICEBERG_DECIMAL_PRECISION`] is an error
/// here, before any row is read or written, because Iceberg cannot hold it and
/// rounding would be a silent lie.
fn ch_decimal(base: &str) -> Option<Result<(u32, u32), String>> {
    let unreadable = || Some(Err("its precision and scale could not be read".to_owned()));
    let (fixed_precision, args) = if let Some(rest) = base.strip_prefix("Decimal(") {
        (None, rest.strip_suffix(')')?)
    } else {
        // The width aliases carry only the scale; their precision is fixed.
        [
            ("Decimal32(", 9_u32),
            ("Decimal64(", 18),
            ("Decimal128(", 38),
            ("Decimal256(", 76),
        ]
        .into_iter()
        .find_map(|(prefix, precision)| {
            let args = base.strip_prefix(prefix)?.strip_suffix(')')?;
            Some((Some(precision), args))
        })?
    };

    let (precision, scale) = if let Some(precision) = fixed_precision {
        let Ok(scale) = args.trim().parse::<u32>() else {
            return unreadable();
        };
        (precision, scale)
    } else {
        let mut parts = args.split(',');
        let (Some(precision), scale, None) = (parts.next(), parts.next(), parts.next()) else {
            return unreadable();
        };
        let Ok(precision) = precision.trim().parse::<u32>() else {
            return unreadable();
        };
        // `Decimal(P)` is scale 0; `Decimal(P, S)` names both.
        let scale = match scale {
            None => 0,
            Some(scale) => {
                let Ok(scale) = scale.trim().parse::<u32>() else {
                    return unreadable();
                };
                scale
            }
        };
        (precision, scale)
    };

    if precision == 0 || scale > precision {
        return unreadable();
    }
    if precision > MAX_ICEBERG_DECIMAL_PRECISION {
        return Some(Err(format!(
            "open format (Iceberg) holds decimals of at most \
             {MAX_ICEBERG_DECIMAL_PRECISION} digits, and this column has {precision}"
        )));
    }
    Some(Ok((precision, scale)))
}

/// Maps one `ClickHouse` column to its Iceberg [`PrimitiveType`].
///
/// Deliberately narrow: only the types a `serving.*` aggregate mart
/// realistically carries (strings, integers, floats, booleans, dates,
/// timestamps, decimals). Anything else — `Array(...)`, `Map(...)`, `Tuple(...)`,
/// `AggregateFunction(...)`, `UUID`, ... — is rejected with
/// [`GoldExportError::UnsupportedColumn`] rather than silently coerced to
/// a string, so a mart with an unsupported column fails the export
/// visibly instead of exporting corrupted data.
///
/// A `Decimal(P, S)` becomes an Iceberg `decimal(P, S)` of the same precision
/// and scale (`DATA-48`, QA `LH-DATA-1-51`); a precision above 38 digits is
/// refused, with a sentence naming the column and its type.
///
/// # Errors
///
/// Returns an error message (wrapped by the caller into
/// [`GoldExportError::UnsupportedColumn`]) for any type not in the list
/// above, and for a decimal whose precision and scale cannot be read or whose
/// precision Iceberg cannot hold.
fn ch_type_to_primitive(ch_type: &str) -> Result<(PrimitiveType, bool), String> {
    let (base, nullable) = unwrap_nullable(ch_type);
    if let Some(decimal) = ch_decimal(base) {
        let (precision, scale) = decimal?;
        return Ok((PrimitiveType::Decimal { precision, scale }, nullable));
    }
    let primitive = match base {
        "String" | "UUID" => PrimitiveType::String,
        s if s.starts_with("FixedString(") => PrimitiveType::String,
        "Int8" | "Int16" | "Int32" | "Int64" | "UInt8" | "UInt16" | "UInt32" | "UInt64" => {
            PrimitiveType::Long
        }
        "Float32" | "Float64" => PrimitiveType::Double,
        "Bool" | "Boolean" => PrimitiveType::Boolean,
        "Date" | "Date32" => PrimitiveType::Date,
        "DateTime" => PrimitiveType::Timestamp,
        s if s.starts_with("DateTime64(") || s.starts_with("DateTime(") => PrimitiveType::Timestamp,
        other => return Err(format!("no Iceberg mapping for ClickHouse type {other:?}")),
    };
    Ok((primitive, nullable))
}

/// Builds the per-column [`ColumnPlan`]s for `columns`, field ids starting
/// at [`gold::FIRST_DOMAIN_FIELD_ID`] in `ClickHouse`'s own column order.
///
/// # Errors
///
/// Returns [`GoldExportError::UnsupportedColumn`] for the first column
/// whose type has no mapping.
fn plan_columns(columns: &[ChColumn]) -> Result<Vec<ColumnPlan>, GoldExportError> {
    columns
        .iter()
        .enumerate()
        .map(|(i, col)| {
            let (primitive, nullable) = ch_type_to_primitive(&col.ty).map_err(|reason| {
                GoldExportError::UnsupportedColumn {
                    column: col.name.clone(),
                    ch_type: col.ty.clone(),
                    reason,
                }
            })?;
            Ok(ColumnPlan {
                name: col.name.clone(),
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    reason = "a Gold mart has nowhere near i32::MAX columns"
                )]
                field_id: gold::FIRST_DOMAIN_FIELD_ID + i as i32,
                primitive,
                nullable,
            })
        })
        .collect()
}

/// Builds the Iceberg [`NestedField`]s for [`gold::gold_schema`] from a
/// resolved column plan.
fn plan_to_iceberg_fields(plan: &[ColumnPlan]) -> Vec<NestedField> {
    plan.iter()
        .map(|c| {
            let ty = Type::Primitive(c.primitive.clone());
            if c.nullable {
                NestedField::optional(c.field_id, &c.name, ty)
            } else {
                NestedField::required(c.field_id, &c.name, ty)
            }
        })
        .collect()
}

fn cell_as_str<'a>(row: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    match row.get(name) {
        Some(Value::String(s)) => Some(s.as_str()),
        _ => None,
    }
}

/// The exact unscaled integer of a decimal's text, for a column of
/// `precision`/`scale` (`DATA-48`, QA `LH-DATA-1-51`). Never a float.
///
/// The rules, in order:
///
/// 1. An optional leading `-`. Nothing else before the digits (no `+`, no
///    spaces).
/// 2. Digits, then optionally `.` and digits — a `.` with nothing after it is
///    not a number. Nothing else (no exponent, no separators).
/// 3. The fraction may be shorter than `scale` (`ClickHouse` drops trailing
///    zeros by default): pad it on the right with `0`. A longer fraction is an
///    error.
/// 4. The unscaled value is the integer digits followed by the padded fraction,
///    read as an `i128`, negated when there was a `-`. More than `precision`
///    digits (after leading zeros) is an error.
/// 5. A value that is not such a text is an error: nothing is rounded or
///    coerced.
fn decimal_text_to_unscaled(text: &str, precision: u32, scale: u32) -> Result<i128, String> {
    let not_a_decimal = || format!("{text:?} is not a decimal number");
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (integer, fraction) = match digits.split_once('.') {
        // A point with nothing after it is not a decimal number (D14 rule 2: digits,
        // then optionally `.` and digits) — review round 1 R8; QA `LH-DATA-1-51`.
        // `12.` used to pass as `12`, which is exact but not a shape ClickHouse prints.
        Some((_, "")) => return Err(not_a_decimal()),
        Some((integer, fraction)) => (integer, fraction),
        None => (digits, ""),
    };
    if integer.is_empty()
        || !integer.bytes().all(|b| b.is_ascii_digit())
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(not_a_decimal());
    }
    if fraction.len() > scale as usize {
        return Err(format!(
            "{text:?} has more than {scale} fractional digits, so it cannot be stored exactly"
        ));
    }
    let mut unscaled_text = format!("{integer}{fraction}");
    unscaled_text.extend(std::iter::repeat_n('0', scale as usize - fraction.len()));
    let significant = unscaled_text.trim_start_matches('0');
    if significant.len() > precision as usize {
        return Err(format!(
            "{text:?} has more than {precision} digits, so it cannot be stored exactly"
        ));
    }
    let unscaled = if significant.is_empty() {
        0
    } else {
        unscaled_text
            .parse::<i128>()
            .map_err(|e| format!("{text:?} is not a decimal number: {e}"))?
    };
    Ok(if negative { -unscaled } else { unscaled })
}

/// One decimal cell, already projected as text by [`select_projection`].
///
/// A JSON `null` or a missing cell is `None` (an optional Iceberg field). A
/// JSON string goes through [`decimal_text_to_unscaled`]; anything else — a
/// JSON number included — is a [`GoldExportError::Batch`] naming the column, so
/// a value that would need rounding fails the run instead of being coerced.
fn cell_as_decimal(
    row: &Map<String, Value>,
    name: &str,
    precision: u32,
    scale: u32,
) -> Result<Option<i128>, GoldExportError> {
    match row.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => decimal_text_to_unscaled(s, precision, scale)
            .map(Some)
            .map_err(|reason| GoldExportError::Batch(format!("{name}: {reason}"))),
        Some(other) => Err(GoldExportError::Batch(format!(
            "{name}: expected a decimal as text, got {other}"
        ))),
    }
}

fn cell_as_i64(row: &Map<String, Value>, name: &str) -> Result<Option<i64>, GoldExportError> {
    match row.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| GoldExportError::Batch(format!("{name}: {n} does not fit in i64"))),
        Some(Value::String(s)) => s.parse::<i64>().map(Some).map_err(|e| {
            GoldExportError::Batch(format!("{name}: {s:?} is not a valid integer: {e}"))
        }),
        Some(other) => Err(GoldExportError::Batch(format!(
            "{name}: expected an integer, got {other}"
        ))),
    }
}

fn cell_as_f64(row: &Map<String, Value>, name: &str) -> Result<Option<f64>, GoldExportError> {
    match row.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(Value::String(s)) => s.parse::<f64>().map(Some).map_err(|e| {
            GoldExportError::Batch(format!("{name}: {s:?} is not a valid float: {e}"))
        }),
        Some(other) => Err(GoldExportError::Batch(format!(
            "{name}: expected a float, got {other}"
        ))),
    }
}

fn cell_as_bool(row: &Map<String, Value>, name: &str) -> Result<Option<bool>, GoldExportError> {
    match row.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(Value::Number(n)) => Ok(Some(n.as_i64().unwrap_or(0) != 0)),
        Some(Value::String(s)) => Ok(Some(s == "1" || s.eq_ignore_ascii_case("true"))),
        Some(other) => Err(GoldExportError::Batch(format!(
            "{name}: expected a boolean, got {other}"
        ))),
    }
}

/// Days since the Unix epoch for a `ClickHouse` `Date`/`Date32` string
/// (`"YYYY-MM-DD"`).
fn cell_as_date_days(row: &Map<String, Value>, name: &str) -> Result<Option<i32>, GoldExportError> {
    let Some(raw) = cell_as_str(row, name) else {
        return Ok(None);
    };
    let format =
        time::macros::format_description!("[year]-[month padding:zero]-[day padding:zero]");
    let date = Date::parse(raw, &format)
        .map_err(|e| GoldExportError::Batch(format!("{name}: {raw:?} is not a valid Date: {e}")))?;
    let epoch = Date::from_ordinal_date(1970, 1)
        .map_err(|e| GoldExportError::Batch(format!("internal epoch date error: {e}")))?;
    Ok(Some((date - epoch).whole_days().try_into().map_err(
        |e| GoldExportError::Batch(format!("{name}: date out of i32 range: {e}")),
    )?))
}

/// Microseconds since the Unix epoch for a `ClickHouse`
/// `DateTime`/`DateTime64` string (`"YYYY-MM-DD HH:MM:SS[.ffffff]"`).
///
/// # Why appending `Z` is safe HERE and was not before
///
/// This function still appends a literal `Z` when the string carries no
/// offset of its own — but by the time a value reaches this function, it
/// was read through [`select_projection`]'s `toString(toTimeZone(col,
/// 'UTC'))` wrapper for every `DateTime`/`DateTime64` column (see
/// [`export_mart`]). That is what makes appending `Z` correct: the string
/// genuinely IS UTC, converted by `ClickHouse` itself (which owns the
/// correct IANA timezone database for the column's declared zone, or its
/// server-default zone when the column has none), not merely assumed to
/// be. The prior version of this function appended `Z` directly to
/// whatever `ClickHouse` rendered a `DateTime`/`DateTime64` column as —
/// which, for a column with an explicit (or server-default) non-UTC
/// timezone, is a string in THAT timezone, not UTC — silently shifting
/// every value in the column by the zone's offset. Do not call this
/// function on a raw (non-`toTimeZone`-wrapped) `ClickHouse` `DateTime`
/// string and rely on its `Z`-appending fallback to be correct; it is only
/// correct because [`export_mart`] guarantees the projection upstream.
fn cell_as_timestamp_micros(
    row: &Map<String, Value>,
    name: &str,
) -> Result<Option<i64>, GoldExportError> {
    let Some(raw) = cell_as_str(row, name) else {
        return Ok(None);
    };
    // Accept both the plain ClickHouse rendering ("2024-01-02 03:04:05" /
    // "...05.123456") and a full ISO 8601 timestamp, since either can
    // appear depending on the source table's exact type and ClickHouse
    // version.
    let normalized = raw.replacen(' ', "T", 1);
    let with_offset = if normalized.contains('Z') || normalized.contains('+') {
        normalized
    } else {
        format!("{normalized}Z")
    };
    let odt = time::OffsetDateTime::parse(&with_offset, &Iso8601::DEFAULT).map_err(|e| {
        GoldExportError::Batch(format!("{name}: {raw:?} is not a valid DateTime: {e}"))
    })?;
    Ok(Some(
        odt.unix_timestamp() * 1_000_000 + i64::from(odt.microsecond()),
    ))
}

/// Parses a `ClickHouse` `UInt64`/`Int64` cell (rendered as a quoted
/// string in `FORMAT JSON`, to avoid the precision loss a JS/JSON number
/// would suffer past 2^53 — same reason `ClickHouse`'s JSON output always
/// quotes 64-bit integers). Used only for `SELECT count()`'s result.
fn cell_as_u64(row: &Map<String, Value>, name: &str) -> Result<u64, GoldExportError> {
    match row.get(name) {
        Some(Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| GoldExportError::Batch(format!("{name}: {n} does not fit in u64"))),
        Some(Value::String(s)) => s
            .parse::<u64>()
            .map_err(|e| GoldExportError::Batch(format!("{name}: {s:?} is not a valid u64: {e}"))),
        other => Err(GoldExportError::Batch(format!(
            "{name}: expected an unsigned integer, got {other:?}"
        ))),
    }
}

/// Builds one column's `SELECT` projection for the per-batch data query
/// [`export_mart`] issues.
///
/// # Why `toTimeZone(col, 'UTC')`, not appending `Z` in Rust
///
/// `ClickHouse` `DateTime`/`DateTime64` columns are either explicitly
/// typed with a timezone (`DateTime('Asia/Jakarta')`,
/// `DateTime64(3, 'Asia/Jakarta')`) or fall back to the server's default
/// timezone — there is no such thing as a genuinely timezone-free
/// `ClickHouse` `DateTime` value; `FORMAT JSON` always renders one as a
/// string in ITS zone. The code this replaces appended a literal `Z` to
/// that string regardless, asserting it was already UTC — for any column
/// whose zone is not UTC, that silently shifted every exported value by
/// the zone's offset (e.g. `Asia/Jakarta` is UTC+7: a row timestamped
/// `03:00` local reads as `03:00Z`, seven hours off). Rather than
/// reimplementing an IANA timezone database in Rust to compute the
/// correct offset ourselves (including the DST-transition cases a named
/// zone can have), this reprojects the column through `ClickHouse`'s OWN
/// `toTimeZone` function before reading it back — `ClickHouse` already
/// carries the full timezone database and does this conversion correctly
/// for any zone, named or server-default. After this projection the
/// string genuinely IS UTC, which is what makes
/// [`cell_as_timestamp_micros`]'s `Z`-append correct again.
///
/// Every other column type is selected unchanged (correctness for those
/// types was never in question — only `DateTime`/`DateTime64` carries an
/// ambiguous, non-UTC-by-default timezone). `Nullable(DateTime...)` is
/// handled the same way: `toTimeZone` on a `NULL` `DateTime` still
/// produces `NULL` (`ClickHouse`'s datetime functions are null-preserving
/// over `Nullable` arguments), so no separate branch is needed.
///
/// A decimal is selected as `toString(col) AS col` (`DATA-48`, QA
/// `LH-DATA-1-51`): `FORMAT JSON` would render it as a JSON number, and this
/// crate's `serde_json` has no arbitrary precision, so the value would pass
/// through a float. The text is converted exactly by
/// [`decimal_text_to_unscaled`], and `toString` of a `NULL` is still `NULL`.
fn select_projection(col: &ChColumn) -> String {
    let (base, _nullable) = unwrap_nullable(&col.ty);
    let quoted = format!("`{}`", col.name);
    if base == "DateTime" || base.starts_with("DateTime64(") || base.starts_with("DateTime(") {
        format!("toString(toTimeZone({quoted}, 'UTC')) AS {quoted}")
    } else if ch_decimal(base).is_some() {
        format!("toString({quoted}) AS {quoted}")
    } else {
        quoted
    }
}

/// Builds the full `SELECT <projections> FROM <source_table>` prefix
/// shared by every batch query — see [`select_projection`] for what each
/// column's projection is.
fn select_clause(source_table: &str, columns: &[ChColumn]) -> String {
    let projections = columns
        .iter()
        .map(select_projection)
        .collect::<Vec<_>>()
        .join(", ");
    format!("SELECT {projections} FROM {source_table}")
}

/// Builds an `ORDER BY` clause over every source column, quoted, in
/// `ClickHouse`'s own column order.
///
/// # Why `ORDER BY` every column
///
/// [`export_mart`] pages through the mart with repeated `LIMIT n OFFSET n`
/// queries rather than one single-pass streaming read (see the module doc
/// comment's "Why batches..." section for why). Plain `LIMIT`/`OFFSET`
/// with no `ORDER BY` has no defined row order in `ClickHouse` (or any
/// SQL engine) — successive queries are not guaranteed to partition the
/// table consistently, which could read some rows twice and miss others
/// entirely across page boundaries. Ordering by every column, rather than
/// e.g. just a primary key the mart may not even have, guarantees a
/// deterministic, reproducible order for ANY mart shape as long as the
/// underlying data does not change between batch queries — the accepted
/// caveat this module doc comment names for the `LIMIT`/`OFFSET` fallback.
fn order_by_clause(columns: &[ChColumn]) -> String {
    columns
        .iter()
        .map(|c| format!("`{}`", c.name))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The statement the export's row cap reads: `SELECT count() AS c FROM
/// <mart>`.
///
/// It is also the statement the `SEC-50` gate checks, because it names
/// the mart the export reads — one statement, one name, one gate, and
/// the gate and the read can never drift apart.
///
/// `source_table` is the fully-qualified name the caller built (the
/// schema, a dot, and the mart in backticks), so the statement names
/// the same table the export reads.
#[must_use]
pub(crate) fn mart_count_sql(source_table: &str) -> String {
    format!("SELECT count() AS c FROM {source_table}")
}

/// WS7 item D2: builds the exact same `SELECT`/`ORDER BY`/`LIMIT`/
/// `OFFSET` batch query [`export_mart`]'s loop always built inline
/// (unmasked — [`select_projection`]'s `DateTime`-cast-only behavior is
/// UNCHANGED; masking now happens structurally, not per-column), then
/// rewrites it through `policy_engine::rewrite_sql_for_roles` — the SAME
/// shared entry point `routes::query::run` (WS7 item C2) and
/// `routes::support::run_spec_sql` (WS7 item D1) call, never a parallel,
/// simplified masking primitive (WS7 plan Hard Requirement 1).
///
/// Deliberately never includes `FORMAT JSON` in the SQL text handed to
/// `rewrite_sql_for_roles` — WS7 item B5 refuses an inline `FORMAT`
/// clause outright (see `sql_rewrite`'s own
/// `parses_real_repository_query_shapes` doc comment: "`FORMAT JSON` is
/// handled by WS7 item B5's pre-split"). The rewritten SQL is returned
/// with no `FORMAT` clause; `ChClient::query` appends `FORMAT JSON`
/// itself when one is absent, so the caller does not need to re-append
/// it either.
///
/// # Errors
/// [`GoldExportError::PolicyRefused`] if obligations cannot be resolved
/// or the rewrite is refused — a fixed, non-leaking message
/// (`policy_engine::enforcement_error_message`), never the raw
/// Postgres/`sqlparser` text.
pub(crate) async fn export_batch_sql(
    source_table: &str,
    columns: &[ChColumn],
    batch_size: u64,
    offset: u64,
    roles: &[String],
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &crate::policy_engine::PolicyEngineObligations<'_>,
) -> Result<String, GoldExportError> {
    let select_clause = select_clause(source_table, columns);
    let order_by = order_by_clause(columns);
    let batch_sql = if order_by.is_empty() {
        format!("{select_clause} LIMIT {batch_size} OFFSET {offset}")
    } else {
        format!("{select_clause} ORDER BY {order_by} LIMIT {batch_size} OFFSET {offset}")
    };
    crate::policy_engine::rewrite_sql_for_roles(
        &batch_sql,
        &sqlparser::dialect::ClickHouseDialect {},
        crate::sql_rewrite::Engine::ClickHouse,
        roles,
        placeholders,
        obligations,
    )
    .await
    // GOV-7 D5: a table the owner's roles do not include answers the tenant
    // gate's own 404 through the one mapping every caller uses; every other
    // refusal keeps this variant's 422 with the fixed sentence.
    .map_err(|err| {
        if matches!(
            err,
            crate::policy_engine::EnforcementError::TableNotReadable(_)
                | crate::policy_engine::EnforcementError::Unresolvable
        ) {
            GoldExportError::PolicyTableRefused(crate::routes::support::enforcement_refusal(
                &batch_sql, &err,
            ))
        } else {
            GoldExportError::PolicyRefused(crate::policy_engine::enforcement_error_message(&err))
        }
    })
}

/// Builds one Arrow [`ArrayRef`] for `plan` from every row in `rows`.
fn build_array(
    plan: &ColumnPlan,
    rows: &[Map<String, Value>],
) -> Result<ArrayRef, GoldExportError> {
    Ok(match plan.primitive {
        PrimitiveType::String => Arc::new(StringArray::from(
            rows.iter()
                .map(|r| cell_as_str(r, &plan.name).map(str::to_owned))
                .collect::<Vec<_>>(),
        )),
        PrimitiveType::Long => {
            let values = rows
                .iter()
                .map(|r| cell_as_i64(r, &plan.name))
                .collect::<Result<Vec<_>, _>>()?;
            Arc::new(Int64Array::from(values))
        }
        PrimitiveType::Double => {
            let values = rows
                .iter()
                .map(|r| cell_as_f64(r, &plan.name))
                .collect::<Result<Vec<_>, _>>()?;
            Arc::new(Float64Array::from(values))
        }
        PrimitiveType::Boolean => {
            let values = rows
                .iter()
                .map(|r| cell_as_bool(r, &plan.name))
                .collect::<Result<Vec<_>, _>>()?;
            Arc::new(BooleanArray::from(values))
        }
        PrimitiveType::Date => {
            let values = rows
                .iter()
                .map(|r| cell_as_date_days(r, &plan.name))
                .collect::<Result<Vec<_>, _>>()?;
            Arc::new(Date32Array::from(values))
        }
        PrimitiveType::Timestamp => {
            let values = rows
                .iter()
                .map(|r| cell_as_timestamp_micros(r, &plan.name))
                .collect::<Result<Vec<_>, _>>()?;
            Arc::new(TimestampMicrosecondArray::from(values))
        }
        PrimitiveType::Decimal { precision, scale } => {
            let values = rows
                .iter()
                .map(|r| cell_as_decimal(r, &plan.name, precision, scale))
                .collect::<Result<Vec<_>, _>>()?;
            let precision = u8::try_from(precision).map_err(|e| {
                GoldExportError::Batch(format!(
                    "{}: decimal precision does not fit in u8: {e}",
                    plan.name
                ))
            })?;
            let scale = i8::try_from(scale).map_err(|e| {
                GoldExportError::Batch(format!(
                    "{}: decimal scale does not fit in i8: {e}",
                    plan.name
                ))
            })?;
            let array = Decimal128Array::from(values)
                .with_precision_and_scale(precision, scale)
                .map_err(|e| {
                    GoldExportError::Batch(format!(
                        "{}: the decimal array could not be built: {e}",
                        plan.name
                    ))
                })?;
            Arc::new(array)
        }
        ref other => {
            return Err(GoldExportError::Batch(format!(
                "internal error: no array builder for {other:?}"
            )));
        }
    })
}

/// Builds one publish batch's Arrow [`RecordBatch`] from `rows`, stamping
/// every row with the publish's single `_exported_at` value (`DATA-6` M2).
/// Split out of [`export_mart`] so its stage-accumulate-commit loop stays
/// small enough to review in one screen.
fn build_publish_batch(
    plan: &[ColumnPlan],
    arrow_schema: &Arc<arrow_schema::Schema>,
    copy_exported_at: i64,
    rows: &[Map<String, Value>],
) -> Result<RecordBatch, GoldExportError> {
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(plan.len() + 1);
    arrays.push(exported_at_column(copy_exported_at, rows.len()));
    for column in plan {
        arrays.push(build_array(column, rows)?);
    }
    RecordBatch::try_new(arrow_schema.clone(), arrays)
        .map_err(|e| GoldExportError::Batch(format!("RecordBatch::try_new failed: {e}")))
}

/// The result of one export run.
pub struct GoldExportResult {
    /// The Iceberg namespace exported into (`gold` or `silver`, matching
    /// [`PublishZone::namespace_name`]).
    pub namespace: String,
    /// The sanitized Iceberg table name exported into.
    pub table: String,
    /// The Iceberg format version of the target table (always 2).
    pub format_version: u8,
    /// How many rows were read from `ClickHouse` and appended. `0` means
    /// the source query returned no rows — no snapshot is committed in
    /// that case (see [`export_mart`]'s doc comment).
    pub rows_exported: usize,
    /// The id of the `Iceberg` snapshot this export just committed —
    /// `None` only when `rows_exported == 0` (the documented no-op path:
    /// no table is created, no snapshot exists).
    pub snapshot_id: Option<i64>,
    /// When that snapshot was committed (Unix ms) — `None` under the same
    /// condition as `snapshot_id`.
    pub exported_at_ms: Option<i64>,
    /// The ONE `_exported_at` value (microseconds, UTC) this publish
    /// stamped on every row it wrote (`DATA-6` M2) — `None` only when
    /// `rows_exported == 0`, where no copy exists to identify. One value
    /// per publish, not per batch, so "the rows of this one publish" can
    /// be picked out of the table (the latest-copy op filters on it), and
    /// so `DATA-2`'s trim counts copies, not batches: a mart over
    /// `GOLD_EXPORT_BATCH_SIZE` rows used to carry one value per batch,
    /// and `run_trim_for_mart` counted distinct values, keeping 7
    /// *batches* instead of 7 copies.
    pub copy_exported_at_micros: Option<i64>,
}

/// The `_exported_at` value (microseconds, UTC) one publish stamps on
/// every row it writes — computed ONCE per publish, not per batch
/// (`DATA-6` M2), so the rows of one publish are identifiable in the
/// Iceberg table and `DATA-2`'s trim counts copies, not batches. The
/// nanosecond clock is truncated to microseconds because that is the
/// column's Iceberg/Arrow precision; a value that overflows `i64`
/// micros (year ~294 million) saturates rather than panicking — the
/// caller treats it as an opaque stamp, never does arithmetic on it.
pub(crate) fn copy_exported_at_micros(now: time::OffsetDateTime) -> i64 {
    i64::try_from(now.unix_timestamp_nanos() / 1_000).unwrap_or(i64::MAX)
}

/// Builds the `_exported_at` column for one batch: the publish's ONE stamp
/// (`copy_exported_at_micros`, computed once before the loop, `DATA-6` M2)
/// repeated for every row of the batch — one value per publish, so a copy
/// is identifiable (the latest-copy op filters on it) and the trim's
/// distinct-value count is a copy count, not a batch count. It still
/// matches the "one partition value per batch" assumption
/// `gold::partition_key_for` documents (each batch is staged as one Parquet
/// file, so each needs exactly one partition value derived from it; the
/// whole publish's files are committed together afterward — DATA-63).
fn exported_at_column(now_micros: i64, batch_rows: usize) -> ArrayRef {
    Arc::new(TimestampMicrosecondArray::from(vec![
        now_micros;
        batch_rows
    ]))
}

/// Reads every row of `source_table` (a fully-qualified `ClickHouse`
/// table name, e.g. `"serving.sales_by_region"`) and appends it to the
/// Gold Iceberg table named `mart_name` (ADR 0010), in batches of at most
/// `batch_size` rows, refusing outright if the source has more than
/// `max_rows` rows — see the module doc comment's "Why batches, a row
/// cap, ..." section for why both exist, and [`crate::config::Config`]'s
/// `gold_export_max_rows`/`gold_export_batch_size` doc comments for where
/// callers should source these two values from (`routes::gold::export`
/// does, from `AppState::config`).
///
/// If the source query returns zero rows, this is a no-op: no namespace
/// or table is created, no snapshot is committed. `iceberg-rust`'s
/// partition-key derivation needs at least one non-null `_exported_at`
/// value (see `gold::partition_key_for`'s doc comment), and there is
/// nothing useful to export from an empty mart anyway — a caller that
/// wants the table to exist ahead of the mart having data should call
/// `IcebergClient::create_gold_table` directly.
///
/// # Errors
///
/// See [`GoldExportError`]'s variants. In particular,
/// [`GoldExportError::RowCapExceeded`] is returned (and no `ClickHouse` row
/// data is read at all) when `source_table` has more than `max_rows` rows;
/// [`GoldExportError::PolicyRefused`] (WS7 item D2) is returned when
/// [`export_batch_sql`] cannot resolve obligations for `roles` or the
/// rewrite is refused — checked on every batch, so a refusal aborts
/// before that batch's rows are read, and a refusal on any batch after
/// the first discards the earlier staged batches without committing them:
/// the single commit happens only after the loop, so no partial copy
/// becomes visible (DATA-63; see [`export_batch_sql`]'s own doc comment
/// on why this is re-checked per batch rather than assumed stable for the
/// whole export); and [`GoldExportError::TenantGateRefused`] (`SEC-50`) is
/// returned when the tenant gate refuses the export — before any row is
/// read.
///
/// # Who the export acts as (`SEC-50` R4)
///
/// The `actor` says whose reach the gate measures the export against: a
/// signed-in person as themselves, a job with no user (a service
/// identity, the shared run token) as the tenant that owns the shared
/// catalog. `routes::gold::gold_export_gate_actor` is the one place that
/// decides.
///
/// `pub(crate)`, not `pub`: the actor type is `routes::query`'s
/// `pub(crate)` `GateActor` (the plan's T1), and this function is called
/// from inside this crate only -- the route and the copilot's tool.
#[allow(
    clippy::too_many_arguments,
    reason = "WS7 item D2 added roles/placeholders/obligations to the existing six \
              ch/iceberg_config/source_table/mart_name/max_rows/batch_size parameters; \
              SEC-50 added the state, which carries the gate's own answers \
              (the deployment's tenants and CATALOG_TENANT_ID), and the actor, \
              which says whose reach the gate measures the export against; grouping \
              them into a struct would only move the same facts one level of \
              indirection away from every call site, not reduce what a caller must \
              supply"
)]
#[allow(
    dead_code,
    reason = "the pre-DATA-65 Gold-only export entry point is kept for backward compatibility \
              and its own gate/round-trip tests; production callers now pass an explicit zone"
)]
pub(crate) async fn export_mart(
    state: &AppState,
    actor: crate::routes::query::GateActor<'_>,
    ch: &ChClient,
    iceberg_config: &IcebergClientConfig,
    source_table: &str,
    mart_name: &str,
    max_rows: u64,
    batch_size: u64,
    roles: &[String],
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &crate::policy_engine::PolicyEngineObligations<'_>,
) -> Result<GoldExportResult, GoldExportError> {
    export_mart_for_zone(
        state,
        actor,
        ch,
        iceberg_config,
        source_table,
        mart_name,
        max_rows,
        batch_size,
        roles,
        placeholders,
        obligations,
        PublishZone::Gold,
    )
    .await
}

/// DATA-65: the zone-aware export behind [`export_mart`]. `source_table`
/// is the fully-qualified `ClickHouse` table the caller chose from `zone` —
/// `silver.<mart>` for Silver, `{gold_source_schema}.<mart>` for Gold — so
/// the SEC-50 gate and every batch read name exactly the table being
/// published. The Iceberg table is created/loaded in `zone`'s namespace
/// through the same format-v2, `day(_exported_at)`, single-snapshot
/// `append_batches` mechanics ADR 0010/DATA-63 established for Gold.
#[allow(
    clippy::too_many_arguments,
    reason = "same parameter set as export_mart plus the DATA-65 zone; grouping them \
              into a struct would only add indirection at every call site"
)]
pub(crate) async fn export_mart_for_zone(
    state: &AppState,
    actor: crate::routes::query::GateActor<'_>,
    ch: &ChClient,
    iceberg_config: &IcebergClientConfig,
    source_table: &str,
    mart_name: &str,
    max_rows: u64,
    batch_size: u64,
    roles: &[String],
    placeholders: &crate::sql_rewrite::PlaceholderValues,
    obligations: &crate::policy_engine::PolicyEngineObligations<'_>,
    zone: PublishZone,
) -> Result<GoldExportResult, GoldExportError> {
    let namespace = zone.namespace_name().to_owned();
    let sanitized_table =
        gold::sanitize_mart_name(mart_name).map_err(|e| GoldExportError::Batch(e.to_string()))?;

    // Zero is never a useful batch size (it would loop forever re-reading
    // offset 0) — clamp rather than fail the export over a misconfigured
    // env var, same "don't refuse to boot/run over a non-load-bearing
    // knob" posture `Config::gold_export_batch_size` documents.
    let batch_size = batch_size.max(1);

    // SEC-50: the export reads the SHARED catalog (`serving.*`, Silver,
    // Gold), so the gate asks whose reach covers it: a signed-in person's
    // own tenant, or the catalog's own tenant for a job with no user
    // (R4, D3). The caller decides — `routes::gold::gold_export_gate_actor`
    // is the one place that decides — and this gate is the SAME gate the
    // route asks before the fingerprint, never a second copy of the reach
    // logic (`AGENTS.md` rule 4).
    //
    // The gate runs BEFORE the first read of the mart — the row count
    // below — so a deployment that holds several tenants and names no
    // catalog tenant refuses the export before anything reaches
    // `ClickHouse`.
    let count_sql = mart_count_sql(source_table);
    crate::routes::query::gate_statement(
        state,
        &count_sql,
        &sqlparser::dialect::ClickHouseDialect {},
        actor,
    )
    .await
    .map_err(GoldExportError::TenantGateRefused)?;

    // Fix (1/3): the row cap is checked BEFORE any row data is read — a
    // mart already over the cap must never start streaming batches only
    // to be cut off midway (which would look, from the caller's
    // perspective, exactly like the silent truncation this cap exists to
    // prevent).
    let count_result = ch.query(&count_sql, None).await?;
    let total_rows = match count_result.data.first() {
        Some(row) => cell_as_u64(row, "c")?,
        None => 0,
    };
    if total_rows > max_rows {
        return Err(GoldExportError::RowCapExceeded {
            mart: mart_name.to_owned(),
            row_count: total_rows,
            cap: max_rows,
        });
    }
    if total_rows == 0 {
        return Ok(GoldExportResult {
            namespace,
            table: sanitized_table,
            format_version: 2,
            rows_exported: 0,
            snapshot_id: None,
            exported_at_ms: None,
            // No rows were written, so no copy exists to identify
            // (`DATA-6` D6: a zero-row publish is a skip, not a copy).
            copy_exported_at_micros: None,
        });
    }

    // Discover the column set/types with a zero-row query — `FORMAT
    // JSON`'s `meta` is populated regardless of how many rows `LIMIT`
    // allows through, so this is a schema-only round trip, not a second
    // whole-mart read.
    let schema_probe = ch
        .query(&format!("SELECT * FROM {source_table} LIMIT 0"), None)
        .await?;
    let plan = plan_columns(&schema_probe.meta)?;
    let domain_fields = plan_to_iceberg_fields(&plan);

    let client = IcebergClient::connect(iceberg_config).await?;
    let mut table = client
        .create_or_load_published_table(zone, mart_name, domain_fields)
        .await?;
    // DATA-6 D7: a mart whose own Iceberg table is ANOTHER mart's
    // latest-copy table (the `rantai.latest-copy-of` marker the Dagster op
    // writes) must never be published into — the two features would fight
    // over one table (the op's overwrite would delete the publish's rows,
    // the publish's appends would fake a copy). Refused before the grant
    // and before any append: nothing has been written at this point.
    // The check is on the LOADED table's marker, not on the mart's name,
    // because the collision is about which Iceberg table the name lands
    // on, and only the table itself knows whether it is a latest copy.
    if table.latest_copy_of().is_some() {
        return Err(GoldExportError::TargetIsLatestCopy {
            mart: mart_name.to_owned(),
        });
    }
    // ADR 0016 point 3 + 2026-11-29 addendum (DATA-4): the `outside-readers`
    // principal must be able to `select` in the published zone's namespace
    // (`gold` or `silver`) — and only there. The namespace exists now (the
    // export just created or loaded its table in it), so the grant can be
    // made idempotently.
    grant_outside_readers_select(state, &client, zone).await;

    let arrow_schema = Arc::new(
        iceberg::arrow::schema_to_arrow_schema(table.schema())
            .map_err(|e| GoldExportError::Batch(format!("schema_to_arrow_schema failed: {e}")))?,
    );

    // DATA-6 M2: ONE `_exported_at` per publish, computed before the loop
    // and reused by every batch. The batch loop below still stages one
    // Parquet file per batch (all committed in one snapshot after it), but
    // every row of this publish carries the same stamp, so "the rows of
    // this one publish" can be picked
    // out of the table (the latest-copy op filters on it). This also
    // corrects DATA-2's trim: `run_trim_for_mart` counts DISTINCT
    // `_exported_at` values as copies, and a mart over the batch size
    // used to carry one value per batch, so the trim kept 7 *batches*
    // rather than 7 copies.
    let copy_exported_at = copy_exported_at_micros(time::OffsetDateTime::now_utc());

    // DATA-63: stage each batch's Parquet file(s) into this accumulator but
    // do NOT commit until every batch has succeeded. Only the small
    // `DataFile` descriptors live across iterations; the `RecordBatch` data
    // is dropped as soon as it is staged, keeping peak memory at one batch.
    let mut staged_data_files: Vec<DataFile> = Vec::new();
    let mut offset = 0u64;
    let mut rows_exported = 0usize;
    loop {
        // WS7 item D2: the batch query is built AND rewritten/refused
        // through the same policy engine every other read site uses —
        // see `export_batch_sql`'s own doc comment. `ORDER BY` every
        // column — see `order_by_clause`'s doc comment for why this, not
        // just a mart-specific key, is needed for `LIMIT`/`OFFSET`
        // pagination to be well-defined at all.
        let batch_sql = export_batch_sql(
            source_table,
            &schema_probe.meta,
            batch_size,
            offset,
            roles,
            placeholders,
            obligations,
        )
        .await?;
        let batch_result = ch.query(&batch_sql, None).await?;
        if batch_result.data.is_empty() {
            break;
        }
        let batch_rows = batch_result.data.len();

        let record_batch =
            build_publish_batch(&plan, &arrow_schema, copy_exported_at, &batch_result.data)?;

        staged_data_files.extend(table.stage_batch(record_batch).await?);
        rows_exported += batch_rows;

        if (batch_rows as u64) < batch_size {
            // A short page means this was the last one — no need to issue
            // one more query that would just come back empty.
            break;
        }
        offset += batch_size;
    }

    // DATA-63: ONE commit for the whole publish. Every staged Parquet file
    // lands in the same fast-append snapshot, so an outside reader sees
    // either none of the new copy (a failure above returned before here)
    // or all of it — never a prefix of it. An empty accumulator (a publish
    // that staged nothing) is a documented no-op in `commit_staged`.
    table
        .commit_staged(client.as_catalog(), staged_data_files)
        .await?;

    Ok(GoldExportResult {
        namespace,
        table: sanitized_table,
        format_version: 2,
        rows_exported,
        snapshot_id: table.current_snapshot_id(),
        exported_at_ms: table.current_snapshot_timestamp_ms(),
        copy_exported_at_micros: Some(copy_exported_at),
    })
}

/// ADR 0016 point 3 + 2026-11-29 addendum (`DATA-4`): grant the
/// `outside-readers` principal the `select` relation on `zone`'s namespace
/// (`gold` or `silver`) — and only there.
///
/// The door (`routes::iceberg_door`) forwards an outside tool's catalog
/// call under this principal, so without the grant the catalog itself
/// refuses the read, even though the API's own path guard allowed it.
/// The grant is NAMESPACE-scoped, which is the point: the catalog refuses
/// anything outside `gold` and `silver` (such as `bronze`) even if the API
/// had a bug (ADR 0016 point 3).
///
/// # Why this does NOT fail the export
///
/// The export's own work — publishing the table — is done by the time this
/// runs. Failing the export because a DIFFERENT feature's setup did not
/// work would report a failure that did not happen (the table IS
/// published), and it would break export on every deployment that has no
/// admin token and never wants outside reading. So a failure here is
/// logged with its reason, and the next export tries again: the grant is
/// idempotent, so a repaired deployment heals on its next export.
///
/// The tool's own read then fails honestly at the catalog if the grant
/// never landed, which is the truthful answer for a door that was not
/// set up.
async fn grant_outside_readers_select(state: &AppState, client: &IcebergClient, zone: PublishZone) {
    let Some(admin) = state.lakekeeper_admin.as_deref() else {
        let ns_name = zone.namespace_name();
        tracing::warn!(
            namespace = ns_name,
            "no Lakekeeper admin token on this deployment: the outside-readers principal \
             cannot be granted the {ns_name} namespace, so outside reading stays off"
        );
        return;
    };
    grant_outside_readers_select_with(admin, client, zone).await;
}

/// Core implementation of [`grant_outside_readers_select`], factored so
/// unit tests can exercise both `PublishZone::Gold` and
/// `PublishZone::Silver` against a `wiremock` `Lakekeeper` without
/// spinning up a full [`AppState`].
async fn grant_outside_readers_select_with(
    admin: &lakehouse_auth::openfga::LakekeeperAdminClient,
    client: &IcebergClient,
    zone: PublishZone,
) {
    let ns_name = zone.namespace_name();
    let namespace = match zone.namespace() {
        Ok(namespace) => namespace,
        Err(err) => {
            tracing::warn!(%err, namespace = ns_name, "the {ns_name} namespace's name could not be built");
            return;
        }
    };
    // The catalog's own namespace load answers with the namespace's UUID
    // in its properties — the id the namespace assignments endpoint
    // wants (the namespace's NAME is not an id there).
    let namespace = match client.as_catalog().get_namespace(&namespace).await {
        Ok(namespace) => namespace,
        Err(err) => {
            tracing::warn!(%err, namespace = ns_name, "the {ns_name} namespace could not be read from the catalog");
            return;
        }
    };
    let Some(namespace_id) = namespace.properties().get("namespace_id") else {
        tracing::warn!(
            namespace = ns_name,
            "the catalog's {ns_name} namespace carries no namespace_id: the outside-readers \
             principal cannot be granted the namespace, so outside reading stays off"
        );
        return;
    };
    if let Err(err) = admin
        .grant_namespace_select(
            namespace_id,
            crate::routes::iceberg_door::OUTSIDE_READERS_PRINCIPAL,
        )
        .await
    {
        tracing::warn!(
            %err,
            namespace = ns_name,
            "the outside-readers principal could not be granted select on the {ns_name} namespace; \
             outside reading stays off until a later export grants it"
        );
    }
}

/// The result of reading a Gold table back through `iceberg-rust`,
/// independent of whatever the last export claimed.
pub struct GoldReadBack {
    /// The Iceberg format version of the table read.
    pub format_version: u8,
    /// The number of rows visible across every snapshot's data files.
    pub rows: usize,
    /// Mirrors `GoldExportResult::snapshot_id`'s "only `None` for an
    /// export that committed nothing" caveat — here it can also be `None`
    /// for a table that exists (created via
    /// `IcebergClient::create_gold_table`) but has never been appended to,
    /// which `export_mart` itself never leaves in that state, but a caller
    /// of `IcebergClient::create_gold_table` directly could.
    pub snapshot_id: Option<i64>,
    /// Mirrors `GoldExportResult::exported_at_ms`.
    pub exported_at_ms: Option<i64>,
}

/// Loads the Gold table named `mart_name` and reads back every row
/// currently visible — used by `routes::gold::read_back` to prove the
/// export round trip without exposing the Gold data itself over the API.
///
/// `Ok(None)` means the catalog says the table does not exist — a mart never
/// published, which is a state and not an error (`DATA-49`, QA
/// `LH-DATA-1-01`).
///
/// # Errors
///
/// Returns [`GoldExportError::Iceberg`] if the catalog refuses or fails the
/// call for any other reason, or if the read fails.
pub async fn read_back_row_count(
    iceberg_config: &IcebergClientConfig,
    mart_name: &str,
) -> Result<Option<GoldReadBack>, GoldExportError> {
    read_back_row_count_for_zone(iceberg_config, mart_name, PublishZone::Gold).await
}

/// DATA-65: read back the published table in `zone`'s namespace. The
/// mechanics are identical to [`read_back_row_count`]; only the namespace
/// changes.
///
/// # Errors
///
/// See [`read_back_row_count`].
pub async fn read_back_row_count_for_zone(
    iceberg_config: &IcebergClientConfig,
    mart_name: &str,
    zone: PublishZone,
) -> Result<Option<GoldReadBack>, GoldExportError> {
    let client = IcebergClient::connect(iceberg_config).await?;
    let Some(table) = client
        .load_published_table_if_exists(zone, mart_name)
        .await?
    else {
        return Ok(None);
    };
    let format_version = table.format_version() as u8;
    let snapshot_id = table.current_snapshot_id();
    let exported_at_ms = table.current_snapshot_timestamp_ms();
    let batches = table.read_all().await?;
    let rows = batches.iter().map(RecordBatch::num_rows).sum();
    Ok(Some(GoldReadBack {
        format_version,
        rows,
        snapshot_id,
        exported_at_ms,
    }))
}

/// Builds an [`IcebergClientConfig`] for the Gold export path from
/// resolved config + secret values.
#[must_use]
pub fn iceberg_config(
    catalog_uri: String,
    warehouse: String,
    catalog_token: Option<SecretValue>,
) -> IcebergClientConfig {
    IcebergClientConfig {
        catalog_uri,
        warehouse,
        catalog_credential: None,
        catalog_token,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use std::collections::HashSet;

    use arrow_array::Array as _;

    use super::*;

    #[test]
    fn gold_export_result_carries_snapshot_fields() {
        let result = GoldExportResult {
            namespace: "gold".to_owned(),
            table: "sales".to_owned(),
            format_version: 2,
            rows_exported: 7,
            snapshot_id: Some(123),
            exported_at_ms: Some(1_700_000_000_000),
            copy_exported_at_micros: Some(1_763_632_800_123_456),
        };
        assert_eq!(result.snapshot_id, Some(123));
        assert_eq!(result.exported_at_ms, Some(1_700_000_000_000));
        assert_eq!(result.copy_exported_at_micros, Some(1_763_632_800_123_456));
    }

    // DATA-6 M2: the copy stamp keeps microsecond precision, because two
    // publishes can fall in one second and the latest-copy op must tell
    // them apart (`run_config` carries this exact value). The asserted
    // constant is the true epoch-micros of the stated datetime — the plan
    // text wrote `1_763_632_800_123_456`, which is 2025-11-20; one year
    // earlier than the datetime it named.
    #[test]
    fn copy_exported_at_micros_keeps_sub_second_precision() {
        let now = time::macros::datetime!(2026-11-20 10:00:00.123456 UTC);
        assert_eq!(copy_exported_at_micros(now), 1_795_168_800_123_456);
    }

    // DATA-6 review R4: the DATA-62 fix had no test that failed on the old
    // code. The old loop recomputed the stamp for every batch at SECOND
    // precision, so a mart over `batch_size` rows carried several distinct
    // `_exported_at` values and DATA-2's trim kept 7 batches, not 7 copies.
    // The stamp is now computed once, before the loop, and handed to every
    // batch; this pins that invariant across three simulated batches.
    #[test]
    fn one_publish_stamps_every_batch_with_the_same_micros() {
        let publish_stamp =
            copy_exported_at_micros(time::macros::datetime!(2026-11-20 10:00:00.123456 UTC));
        assert_ne!(
            publish_stamp % 1_000_000,
            0,
            "the stamp keeps sub-second precision"
        );
        let batch_rows = [2usize, 1, 3];
        let batches: Vec<ArrayRef> = batch_rows
            .iter()
            .map(|&rows| exported_at_column(publish_stamp, rows))
            .collect();
        let mut distinct: HashSet<i64> = HashSet::new();
        for (batch, &rows) in batches.iter().zip(batch_rows.iter()) {
            let stamps = batch
                .as_any()
                .downcast_ref::<TimestampMicrosecondArray>()
                .expect("a timestamp-microsecond column");
            assert_eq!(stamps.len(), rows);
            distinct.extend(stamps.values().iter().copied());
        }
        assert_eq!(distinct, HashSet::from([publish_stamp]));
    }

    fn row_with(name: &str, value: Value) -> Map<String, Value> {
        let mut row = Map::new();
        row.insert(name.to_owned(), value);
        row
    }

    fn ch_column(name: &str, ty: &str) -> ChColumn {
        ChColumn {
            name: name.to_owned(),
            ty: ty.to_owned(),
        }
    }

    // -- decimals in open format (DATA-48, QA LH-DATA-1-51) ----------------

    #[test]
    fn a_clickhouse_decimal_maps_to_an_iceberg_decimal_of_the_same_precision_and_scale() {
        for (ch_type, precision, scale) in [
            ("Decimal(12, 2)", 12, 2),
            ("Decimal(38, 10)", 38, 10),
            ("Decimal(9, 0)", 9, 0),
            ("Decimal(10)", 10, 0),
        ] {
            let (primitive, nullable) =
                ch_type_to_primitive(ch_type).unwrap_or_else(|e| panic!("{ch_type}: {e}"));
            assert_eq!(
                primitive,
                PrimitiveType::Decimal { precision, scale },
                "{ch_type}"
            );
            assert!(!nullable, "{ch_type} is not nullable");
        }
    }

    #[test]
    fn a_nullable_decimal_is_an_optional_decimal() {
        let plan = plan_columns(&[ch_column("amount", "Nullable(Decimal(12, 2))")])
            .expect("a nullable decimal plans");
        let fields = plan_to_iceberg_fields(&plan);
        assert!(!fields[0].required, "an optional Iceberg field");
        assert_eq!(fields[0].field_type.to_string(), "decimal(12, 2)");
    }

    #[test]
    fn the_decimal_aliases_map_to_their_fixed_precisions() {
        for (ch_type, precision, scale) in [
            ("Decimal32(2)", 9, 2),
            ("Decimal64(4)", 18, 4),
            ("Decimal128(10)", 38, 10),
        ] {
            let (primitive, _) = ch_type_to_primitive(ch_type).expect(ch_type);
            assert_eq!(
                primitive,
                PrimitiveType::Decimal { precision, scale },
                "{ch_type}"
            );
        }
    }

    #[test]
    fn a_decimal_wider_than_38_digits_is_refused_and_the_sentence_names_the_column() {
        for ch_type in ["Decimal(76, 10)", "Decimal256(10)"] {
            let err = plan_columns(&[ch_column("big", ch_type)])
                .err()
                .unwrap_or_else(|| panic!("{ch_type} must be refused"));
            assert!(
                matches!(err, GoldExportError::UnsupportedColumn { .. }),
                "{err}"
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "column \"big\" has unsupported ClickHouse type \"{ch_type}\": \
                     open format (Iceberg) holds decimals of at most 38 digits, \
                     and this column has 76"
                )
            );
        }
    }

    #[test]
    fn select_projection_reads_a_decimal_as_text() {
        assert_eq!(
            select_projection(&ch_column("amount", "Decimal(12, 2)")),
            "toString(`amount`) AS `amount`"
        );
        assert_eq!(
            select_projection(&ch_column("amount", "Nullable(Decimal(12, 2))")),
            "toString(`amount`) AS `amount`"
        );
    }

    #[test]
    fn decimal_text_becomes_the_exact_unscaled_integer() {
        for (text, precision, scale, expected) in [
            ("12.5", 12, 2, 1250_i128),
            ("12.50", 12, 2, 1250),
            ("-0.01", 12, 2, -1),
            ("-0.5", 3, 1, -5),
            ("0", 12, 2, 0),
            ("123", 9, 0, 123),
            (
                "-1234567890123456789012345678.0123456789",
                38,
                10,
                -12_345_678_901_234_567_890_123_456_780_123_456_789_i128,
            ),
            // Review round 1 R8: the largest value a decimal(38, 0) can hold, which
            // must not be refused as "more than 38 digits".
            (
                "99999999999999999999999999999999999999",
                38,
                0,
                10_i128.pow(38) - 1,
            ),
        ] {
            assert_eq!(
                decimal_text_to_unscaled(text, precision, scale),
                Ok(expected),
                "{text} at decimal({precision}, {scale})"
            );
        }
    }

    #[test]
    fn decimal_text_that_is_not_an_exact_decimal_is_refused() {
        for (text, precision, scale) in [
            ("1.234", 12_u32, 2_u32),
            ("1e5", 12, 2),
            ("+1", 12, 2),
            ("", 12, 2),
            ("abc", 12, 2),
            ("1,5", 12, 2),
            (" 1", 12, 2),
            ("1234567890123", 12, 0),
            // Review round 1 R8: D14 rule 2 is digits, then optionally `.` AND digits
            // — a point with nothing after it is not a decimal number, and neither is
            // any of these shapes.
            ("12.", 12, 2),
            ("-", 12, 2),
            (".", 12, 2),
            (".5", 12, 2),
            ("-.5", 12, 2),
            ("--1", 12, 2),
            ("1.2.3", 12, 2),
            // 11 integer digits and 2 fraction digits are 13 for a precision of 12.
            ("12345678901.5", 12, 2),
        ] {
            assert!(
                decimal_text_to_unscaled(text, precision, scale).is_err(),
                "{text:?} at decimal({precision}, {scale}) must be refused"
            );
        }
    }

    #[test]
    fn a_decimal_cell_that_arrives_as_a_json_number_is_refused() {
        let row = row_with("amount", serde_json::json!(12.5));
        let err = cell_as_decimal(&row, "amount", 12, 2)
            .expect_err("a JSON number is not an exact decimal");
        assert!(err.to_string().contains("amount"), "{err}");
        assert!(matches!(err, GoldExportError::Batch(_)), "{err}");
    }

    #[test]
    fn build_array_makes_a_decimal128_column_with_the_columns_precision_and_scale_and_keeps_nulls()
    {
        let plan = plan_columns(&[ch_column("amount", "Decimal(12, 2)")]).expect("a decimal plans");
        let rows = vec![
            row_with("amount", Value::String("12.50".to_owned())),
            row_with("amount", Value::Null),
            row_with("amount", Value::String("-0.01".to_owned())),
        ];
        let array = build_array(&plan[0], &rows).expect("the column builds");
        assert_eq!(array.data_type().to_string(), "Decimal128(12, 2)");
        let decimals = array
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .expect("a Decimal128 array");
        assert_eq!(decimals.value(0), 1250);
        assert!(decimals.is_null(1));
        assert_eq!(decimals.value(2), -1);
    }

    // -- select_projection: the actual fix for defect (3) ------------------

    #[test]
    fn select_projection_wraps_datetime_in_to_time_zone_utc() {
        let col = ch_column("created_at", "DateTime('Asia/Jakarta')");
        assert_eq!(
            select_projection(&col),
            "toString(toTimeZone(`created_at`, 'UTC')) AS `created_at`"
        );
    }

    #[test]
    fn select_projection_wraps_datetime64_in_to_time_zone_utc() {
        let col = ch_column("created_at", "DateTime64(3, 'Asia/Jakarta')");
        assert_eq!(
            select_projection(&col),
            "toString(toTimeZone(`created_at`, 'UTC')) AS `created_at`"
        );
    }

    #[test]
    fn select_projection_wraps_bare_datetime_with_no_explicit_zone() {
        // No explicit zone still means "the server's default zone", not
        // "no zone" — see the doc comment on select_projection. It must
        // still be routed through toTimeZone.
        let col = ch_column("created_at", "DateTime");
        assert_eq!(
            select_projection(&col),
            "toString(toTimeZone(`created_at`, 'UTC')) AS `created_at`"
        );
    }

    #[test]
    fn select_projection_wraps_nullable_datetime() {
        let col = ch_column("created_at", "Nullable(DateTime('Asia/Jakarta'))");
        assert_eq!(
            select_projection(&col),
            "toString(toTimeZone(`created_at`, 'UTC')) AS `created_at`"
        );
    }

    #[test]
    fn select_projection_leaves_non_datetime_columns_unchanged() {
        assert_eq!(
            select_projection(&ch_column("region", "String")),
            "`region`"
        );
        assert_eq!(
            select_projection(&ch_column("amount", "Float64")),
            "`amount`"
        );
        assert_eq!(select_projection(&ch_column("day", "Date")), "`day`");
        assert_eq!(
            select_projection(&ch_column("count", "Nullable(UInt64)")),
            "`count`"
        );
    }

    #[test]
    fn select_clause_projects_every_column() {
        let columns = vec![ch_column("region", "String"), ch_column("ts", "DateTime")];
        assert_eq!(
            select_clause("serving.sales", &columns),
            "SELECT `region`, toString(toTimeZone(`ts`, 'UTC')) AS `ts` FROM serving.sales"
        );
    }

    #[test]
    fn order_by_clause_lists_every_column_quoted() {
        let columns = vec![ch_column("region", "String"), ch_column("ts", "DateTime")];
        assert_eq!(order_by_clause(&columns), "`region`, `ts`");
    }

    #[test]
    fn order_by_clause_is_empty_for_no_columns() {
        assert_eq!(order_by_clause(&[]), "");
    }

    // -- the tz-shift bug itself: proof the fix removes it ------------------

    /// The actual defect: appending `Z` directly to a `ClickHouse`
    /// `DateTime` string rendered in a non-UTC zone silently shifts every
    /// value by that zone's offset. `select_projection` closes this by
    /// making sure the string [`cell_as_timestamp_micros`] ever sees for a
    /// `DateTime`/`DateTime64` column has already been converted to UTC BY
    /// `ClickHouse` (`toTimeZone`) — this test proves what the shift would
    /// have been had that projection been skipped, by feeding
    /// [`cell_as_timestamp_micros`] both strings directly and diffing them.
    #[test]
    fn naive_z_append_on_a_non_utc_local_string_would_have_shifted_by_the_zone_offset() {
        // "Asia/Jakarta" is UTC+7: a row whose true instant is 03:00 UTC
        // renders as 10:00 in that zone. `select_projection` guarantees
        // only the FIRST string ever reaches `cell_as_timestamp_micros` in
        // this codebase; the second represents what the pre-fix code path
        // would have parsed instead, had it been given the raw
        // (non-`toTimeZone`-converted) local rendering.
        let correctly_projected_utc =
            row_with("ts", Value::String("2024-01-02 03:00:00".to_owned()));
        let raw_local_jakarta_rendering =
            row_with("ts", Value::String("2024-01-02 10:00:00".to_owned()));

        let correct = cell_as_timestamp_micros(&correctly_projected_utc, "ts")
            .unwrap()
            .unwrap();
        let would_have_been_wrong = cell_as_timestamp_micros(&raw_local_jakarta_rendering, "ts")
            .unwrap()
            .unwrap();

        let seven_hours_in_micros: i64 = 7 * 3600 * 1_000_000;
        assert_eq!(
            would_have_been_wrong - correct,
            seven_hours_in_micros,
            "this is exactly the corruption defect (3) describes: a whole \
             zone-offset shift from blindly appending Z to a non-UTC string"
        );
    }

    #[test]
    fn timestamp_parses_utc_projected_string_to_the_matching_instant() {
        let row = row_with("ts", Value::String("2024-01-02 03:04:05".to_owned()));
        let micros = cell_as_timestamp_micros(&row, "ts").unwrap().unwrap();
        let expected = time::OffsetDateTime::parse("2024-01-02T03:04:05Z", &Iso8601::DEFAULT)
            .unwrap()
            .unix_timestamp()
            * 1_000_000;
        assert_eq!(micros, expected);
    }

    // -- cell_as_u64: SELECT count() parsing --------------------------------

    #[test]
    fn cell_as_u64_parses_quoted_string_uint64() {
        let row = row_with("c", Value::String("123456789012".to_owned()));
        assert_eq!(cell_as_u64(&row, "c").unwrap(), 123_456_789_012);
    }

    #[test]
    fn cell_as_u64_parses_json_number() {
        let row = row_with("c", Value::Number(42.into()));
        assert_eq!(cell_as_u64(&row, "c").unwrap(), 42);
    }

    #[test]
    fn cell_as_u64_rejects_non_numeric_string() {
        let row = row_with("c", Value::String("nope".to_owned()));
        assert!(cell_as_u64(&row, "c").is_err());
    }

    // -- RowCapExceeded: the error must name both the mart and the cap ------

    #[test]
    fn row_cap_exceeded_error_names_mart_and_cap() {
        let err = GoldExportError::RowCapExceeded {
            mart: "sales_by_region".to_owned(),
            row_count: 10_000_000,
            cap: 5_000_000,
        };
        let message = err.to_string();
        assert!(message.contains("sales_by_region"));
        assert!(message.contains("5000000") || message.contains("5_000_000"));
        assert!(message.contains("GOLD_EXPORT_MAX_ROWS"));
    }

    /// The pool's own URL, for a state that reads it.
    fn database_url_for(pool: &lakehouse_store::PgPool) -> String {
        let options = pool.connect_options();
        format!(
            "postgres://{}:postgres@{}:{}/{}",
            options.get_username(),
            options.get_host(),
            options.get_port(),
            options
                .get_database()
                .expect("#[sqlx::test] always targets a named database"),
        )
    }

    /// `SEC-50` S5: `export_mart`'s OWN gate.
    ///
    /// The HTTP route gates before the fingerprint, so every test through
    /// the route proves the ROUTE's gate and never this one — and the
    /// copilot's tool calls `export_mart` directly, so this gate is the
    /// only one it passes. A deployment with several tenants (the four
    /// the seeded identity migration creates) and no `CATALOG_TENANT_ID`
    /// has no tenant whose reach covers the shared catalog, so the export
    /// is refused with D6's sentence — before anything reaches the
    /// engine.
    #[sqlx::test(migrations = "../../migrations")]
    async fn a_job_with_no_catalog_tenant_is_refused_before_the_engine_is_asked(
        pool: lakehouse_store::PgPool,
    ) -> sqlx::Result<()> {
        // A BARE mock server: wiremock's pooled one can be handed to
        // another test, and then this test's request log would carry that
        // test's requests.
        let engine = wiremock::MockServer::builder().start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"meta": [], "data": [], "rows": 0})),
            )
            .mount(&engine)
            .await;

        let mut env = std::collections::HashMap::new();
        env.insert("DATABASE_URL".to_owned(), database_url_for(&pool));
        env.insert("CH_URL".to_owned(), engine.uri());
        // NO `CATALOG_TENANT_ID`: that is the deployment this refusal is
        // about.
        let state = AppState::new(
            crate::config::Config::from_map(&env).expect("a valid config from a map"),
        );
        let obligations = crate::policy_engine::PolicyEngineObligations::from_state(&state);

        let outcome = export_mart(
            &state,
            crate::routes::query::GateActor::CatalogTenant,
            &state.clickhouse,
            &iceberg_config(
                "http://127.0.0.1:1".to_owned(),
                "warehouse".to_owned(),
                None,
            ),
            "serving.gold_smoke",
            "gold_smoke",
            1_000,
            100,
            &[],
            &crate::sql_rewrite::PlaceholderValues::none(),
            &obligations,
        )
        .await;

        let Err(err) = outcome else {
            panic!("a deployment that names no catalog tenant must refuse the export");
        };
        assert_eq!(
            err.to_string(),
            crate::routes::query::JOB_NEEDS_CATALOG_TENANT
        );
        let requests = engine
            .received_requests()
            .await
            .expect("the mock engine records requests");
        assert!(
            requests.is_empty(),
            "the refusal precedes the engine: nothing may be asked: {requests:?}"
        );
        Ok(())
    }
}

// ── WS7 item D2: `export_batch_sql` goes through the same
//    `policy_engine::rewrite_sql_for_roles` Query Studio/dashboards use ────
#[cfg(test)]
mod export_batch_sql_enforcement {
    //! Same real-Postgres-plus-wiremock harness as
    //! `routes::query::tests::enforcement` (WS7 item C2) and
    //! `routes::support::run_spec_sql_enforcement` (WS7 item D1) — the
    //! WS7 plan's `fake_clickhouse_returning_columns`/
    //! `fake_policy_engine_obligations_masking` helpers do not exist in
    //! this codebase (see `run_spec_sql_enforcement`'s own doc comment
    //! for why).

    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use lakehouse_clickhouse::ChClient;
    use lakehouse_store::PgPool;
    use lakehouse_store::governance::{self, CreatePolicyInput};
    use wiremock::matchers::{body_string_contains, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{ChColumn, export_batch_sql};
    use crate::policy_engine::PolicyEngineObligations;
    use crate::sql_rewrite::PlaceholderValues;

    async fn mount_customers_system_columns(server: &MockServer) {
        Mock::given(method("POST"))
            .and(body_string_contains("system.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "meta": [
                    {"name": "name", "type": "String"},
                    {"name": "default_kind", "type": "String"},
                    {"name": "default_expression", "type": "String"},
                ],
                "data": [
                    {"name": "id", "default_kind": "", "default_expression": ""},
                    {"name": "email", "default_kind": "", "default_expression": ""},
                ],
                "rows": 2,
            })))
            .mount(server)
            .await;
    }

    /// Failing-test-first for WS7 item D2: before this task,
    /// `export_batch_sql`/`GoldExportError::PolicyRefused` did not exist at
    /// all — the batch loop built `batch_sql` inline and executed it with
    /// no obligations check of any kind (`gold_export.rs`'s pre-D2
    /// `export_mart`, `LIMIT`/`OFFSET` loop). Quoted failure text
    /// (`cargo test -p lakehouse-api gold_export::export_batch_sql 2>&1 |
    /// tail -40` against the pre-D2 module): ``error[E0425]: cannot find
    /// function `export_batch_sql` in this scope``.
    #[sqlx::test(migrations = "../../migrations")]
    async fn export_mart_rewrites_each_batch_query_for_the_triggering_principals_roles(
        pool: PgPool,
    ) -> sqlx::Result<()> {
        governance::create_policy(
            &pool,
            &CreatePolicyInput {
                name: "gold-export-masking-test".to_owned(),
                kind: "Row filter".to_owned(),
                subjects: "Analyst".to_owned(),
                resources: "silver.customers".to_owned(),
                effect: "Permit with obligation".to_owned(),
                conditions: Some(
                    r#"{"roles":["Analyst"],"table":"silver.customers","mask":["email"]}"#
                        .to_owned(),
                ),
                activate: true,
                owner: None,
            },
        )
        .await
        .expect("seeding the governing policy must succeed");

        let server = MockServer::start().await;
        mount_customers_system_columns(&server).await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let columns = vec![
            ChColumn {
                name: "id".to_owned(),
                ty: "UInt64".to_owned(),
            },
            ChColumn {
                name: "email".to_owned(),
                ty: "String".to_owned(),
            },
        ];

        let sql = export_batch_sql(
            "silver.customers",
            &columns,
            500,
            0,
            &["Analyst".to_owned()],
            &PlaceholderValues::none(),
            &obligations,
        )
        .await
        .expect("a masked batch query must be built, not refused");

        assert!(
            sql.contains("replaceRegexpOne(toString(`email`)"),
            "expected the masking wrapper in the returned batch SQL: {sql}"
        );
        Ok(())
    }

    /// Failing-test-first for WS7 item D2's Hard Requirement 2 half: same
    /// pre-D2 state as above — `export_batch_sql` did not exist, so no
    /// batch query could ever be refused before reaching `ClickHouse`.
    #[sqlx::test(migrations = "../../migrations")]
    async fn export_batch_sql_refuses_when_enforce_refuses(pool: PgPool) -> sqlx::Result<()> {
        let server = MockServer::start().await;
        let ch = ChClient::new(server.uri(), "default".to_owned(), String::new());
        let obligations = PolicyEngineObligations::new(Some(&pool), &ch);
        let columns = vec![ChColumn {
            name: "id".to_owned(),
            ty: "UInt64".to_owned(),
        }];

        // A table-function source is refused unconditionally
        // (`ALLOWED_TABLE_FUNCTIONS` is empty, WS7 item B5) — never
        // reachable through a real Gold export's own mart-name validation
        // in practice, but this exercises the SAME refusal path a
        // governed real table would take if its obligations proved
        // unprovable, without needing a second policy fixture.
        let err = export_batch_sql(
            "url('h', 'CSV')",
            &columns,
            500,
            0,
            &[],
            &PlaceholderValues::none(),
            &obligations,
        )
        .await
        .expect_err("a table-function source must be refused");

        assert!(matches!(err, super::GoldExportError::PolicyRefused(_)));
        Ok(())
    }

    /// DATA-4 / ADR 0016 addendum: `grant_outside_readers_select_with`
    /// grants `select` on the `silver` namespace for `PublishZone::Silver`
    /// and on the `gold` namespace for `PublishZone::Gold`.
    #[tokio::test]
    async fn grant_outside_readers_select_targets_the_published_zones_namespace() {
        use lakehouse_auth::Secret;
        use lakehouse_auth::openfga::LakekeeperAdminClient;
        use lakehouse_core::secret::SecretValue;
        use lakehouse_iceberg::gold::PublishZone;
        use lakehouse_iceberg::{IcebergClient, IcebergClientConfig};
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = MockServer::start().await;
        let prefix = "wh-test-prefix";

        Mock::given(method("GET"))
            .and(path("/v1/config"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "overrides": {},
                "defaults": { "prefix": prefix },
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/v1/{prefix}/namespaces/silver")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "namespace": ["silver"],
                "properties": { "namespace_id": "ns-silver-id" },
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/v1/{prefix}/namespaces/gold")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "namespace": ["gold"],
                "properties": { "namespace_id": "ns-gold-id" },
            })))
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/management/v1/permissions/namespace/ns-silver-id/assignments",
            ))
            .and(body_json(serde_json::json!({
                "writes": [{ "type": "select", "user": "oidc~outside-readers" }],
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("POST"))
            .and(path(
                "/management/v1/permissions/namespace/ns-gold-id/assignments",
            ))
            .and(body_json(serde_json::json!({
                "writes": [{ "type": "select", "user": "oidc~outside-readers" }],
            })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let iceberg_cfg = IcebergClientConfig {
            catalog_uri: server.uri(),
            warehouse: "default".to_owned(),
            catalog_credential: None,
            catalog_token: Some(SecretValue::new("test-catalog-token")),
        };
        let client = IcebergClient::connect(&iceberg_cfg)
            .await
            .expect("connect to mock catalog");
        let admin = LakekeeperAdminClient::new(server.uri(), Secret::new("test-admin-token"));

        super::grant_outside_readers_select_with(&admin, &client, PublishZone::Silver).await;
        super::grant_outside_readers_select_with(&admin, &client, PublishZone::Gold).await;
        // `expect(1)` on both mocks verifies each zone targeted its own namespace_id.
    }
}
