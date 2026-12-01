//! `{{name}}` parameters in SQL (`QS-5` part 1, decisions 8 to 12 of `query-parameters.md`): find
//! the placeholders an author wrote, check the value each one gets, and
//! print the checked value into the statement as a literal.
//!
//! # Why the printer is the only route from a value into SQL
//!
//! A value arrives as JSON from a person or from the assistant. Nothing of
//! it is copied into the statement as text. [`substitute`] first turns each
//! value into a `lakehouse_bi::params::ParamValue` with `check_value`, which
//! rejects anything that is not a finite number, a real `YYYY-MM-DD` date,
//! text of at most 200 characters without a control character, or (for a
//! dropdown or multi-select) an entry of the definition's own list, and
//! which hands back the stored entry, not the request's text. Then one
//! printer per engine writes the value again from the parsed form:
//! a number from its `f64`, a date from its parts, text as a string literal
//! escaped by the engine's own rule. So the only characters that can come
//! from a caller are inside a quoted text literal, and the escaping closes
//! that literal on the same character the engine closes it.
//!
//! The scanner follows the same rule. `ClickHouse` reads a backslash in a
//! string as an escape and `Trino` does not, so [`Engine`] decides how a
//! quoted run ends, in the scanner and in the printer alike. If the two
//! disagreed about where a literal ends, a value could leave its literal.
//!
//! A `ClickHouse` heredoc (`$$ … $$`) holds raw text, and a value printed
//! into one would be read by the engine as it stands. So the scanner
//! refuses a placeholder inside a heredoc (`#420`), and the only place a
//! value can land is still the quoted literal the printer writes.
//!
//! The guards in [`crate::sql_guard`] read each engine's text the way that
//! engine reads it, so the `Trino` guard ends a quoted run at the quote,
//! like `Trino` does. The `Trino` printer keeps writing a backslash as
//! `chr(92)` pieces, so that no raw backslash reaches the statement and no
//! reader of it can take the backslash for an escape: see `trino_text`.
//!
//! # What is scanned, and when
//!
//! The scanner reads the text the author wrote, once per request, and never
//! the printer's output: a text value that itself reads `{{x}}` is printed
//! inside a quoted literal and stays there. The statement is rebuilt from
//! slices of the original text, so a statement without a placeholder comes
//! back byte for byte.
//!
//! A placeholder in a comment is ignored. A well-formed placeholder inside a
//! quoted string or identifier is refused, because writing `'{{region}}'`
//! looks like it would work and would not. A `{{` outside both that is not a
//! well-formed placeholder is refused.
//!
//! On `ClickHouse` the scanner knows two more places where a value could
//! hide. A heredoc (`$$ … $$` and `$tag$ … $tag$`) holds raw text, so a
//! placeholder inside one is refused like one inside quotes, and a heredoc
//! that is never closed runs to the end of the statement, as an unterminated
//! quote does. That last one is the scanner's reading and not the engine's:
//! `ClickHouse` opens a heredoc only when its closing delimiter is found
//! again, so the tail of one that is never closed is ordinary SQL to the
//! engine. The scanner cannot know that the author meant a heredoc, so it
//! reads that tail as raw text and refuses a placeholder in it as it
//! refuses one inside quotes. A heredoc opens only where its `$` starts a
//! token: the engine reads `a$$b` as one identifier, so the `$$` belongs to
//! that name and the text after it is ordinary SQL, but it reads a number
//! without the `$`, so `1$$` opens a heredoc. A block comment nests there
//! (`#437`), so the comment runs to the `*/` that closes the outermost one
//! and a placeholder inside it is ignored as any other comment's is.
//! `Trino` has neither a heredoc nor nested comments, and nothing changes
//! there.
//!
//! The rules that say all this live in [`crate::sql_lex`], one set for both
//! engines, and the scanner reads the statement with them (`SEC-62`).
//!
//! # What a refusal says
//!
//! [`ParamError`]'s `Display` is the sentence for the person. It names a
//! parameter only after the name passed the `BI-11` name rule, and it never
//! repeats a value.

use std::collections::BTreeMap;
use std::fmt;

use lakehouse_bi::formula::compile::print_number;
use lakehouse_bi::params::{
    ListEntry, MAX_LIST_VALUES, MAX_NAME_LEN, ParamDef, ParamType, ParamValue, check_value,
    valid_name, validate_def,
};
use lakehouse_core::ident::SqlLiteral;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::sql_lex::{SpanKind, lex};
pub use crate::sql_rewrite::Engine;

/// Most parameters one query takes (feature decision 6).
pub const MAX_QUERY_PARAMS: usize = 20;

/// The type of a query parameter (feature decision 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QueryParamType {
    /// Text of at most 200 characters.
    Text,
    /// A finite number.
    Number,
    /// A calendar day, `YYYY-MM-DD`.
    Date,
    /// Two calendar days, written `{{name.start}}` and `{{name.end}}`.
    DateRange,
    /// One entry of a fixed list.
    Dropdown,
    /// Several entries of a fixed list.
    MultiSelect,
}

/// A saved query's definition of one parameter (feature decision 10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QueryParamDef {
    /// The name written between the braces.
    pub name: String,
    /// Its type.
    #[serde(rename = "type")]
    pub ty: QueryParamType,
    /// The value used when a run gives none. `null` means no default.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub default: Value,
    /// The choices of a dropdown or multi-select.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<ListEntry>,
}

/// Why a statement or a definition was refused. `Display` is the sentence
/// for the person.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParamError {
    /// A `{{` that is not a parameter, or a bare range.
    NotAParameter,
    /// A well-formed placeholder inside quotes. Holds the text between the
    /// braces, trimmed.
    InsideQuotes(String),
    /// No value and no default.
    Missing(String),
    /// A multi-select with nothing picked.
    EmptySelection(String),
    /// `.start` or `.end` on a parameter that is not a date range.
    RangeOnly(String),
    /// `check_value`'s sentence, or the shape of a range or list.
    Invalid(String),
    /// More than [`MAX_QUERY_PARAMS`] parameters.
    TooManyParams,
    /// More than 200 values in a multi-select.
    TooManyValues(String),
    /// More than 200 options in a dropdown or multi-select.
    TooManyOptions(String),
    /// A definition whose name fails the name rule.
    BadName,
    /// A definition that does not hold together; the reason is a fixed
    /// sentence.
    BadDefinition(String, String),
    /// Two definitions with one name.
    Duplicate(String),
    /// A definition whose name the SQL does not use.
    NotInSql(String),
    /// A placeholder with no definition.
    NoDefinition(String),
}

/// `{{name}}`, the way a person writes a placeholder.
fn braced(name: &str) -> String {
    ["{{", name, "}}"].concat()
}

impl fmt::Display for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAParameter => f.write_str("This query has a {{ that is not a parameter."),
            Self::InsideQuotes(written) => {
                let p = braced(written);
                write!(
                    f,
                    "{p} is inside quotes: write it without them, for example = {p}."
                )
            }
            Self::Missing(name) => write!(f, "Fill in {} to run this query.", braced(name)),
            Self::EmptySelection(name) => {
                write!(f, "Pick at least one value for {}.", braced(name))
            }
            Self::RangeOnly(name) => write!(
                f,
                "{} is for a date range, and {name} is not one.",
                braced(&[name, ".start"].concat())
            ),
            Self::Invalid(sentence) => f.write_str(sentence),
            Self::TooManyParams => {
                write!(f, "A query takes at most {MAX_QUERY_PARAMS} parameters.")
            }
            Self::TooManyValues(name) => {
                write!(
                    f,
                    "{} takes at most {MAX_LIST_VALUES} values.",
                    braced(name)
                )
            }
            Self::TooManyOptions(name) => write!(
                f,
                "{} has more than {MAX_LIST_VALUES} options; a dropdown or multi-select takes at most {MAX_LIST_VALUES}.",
                braced(name)
            ),
            Self::BadName => write!(
                f,
                "A parameter name is 1 to {MAX_NAME_LEN} letters, digits or _, and does not start with a digit."
            ),
            Self::BadDefinition(name, reason) => {
                write!(
                    f,
                    "The definition of {} is not valid: {reason}",
                    braced(name)
                )
            }
            Self::Duplicate(name) => write!(f, "Two parameters are named {}.", braced(name)),
            Self::NotInSql(name) => write!(
                f,
                "{} has a definition but the SQL does not use it.",
                braced(name)
            ),
            Self::NoDefinition(name) => write!(
                f,
                "{} is used in the SQL but has no definition.",
                braced(name)
            ),
        }
    }
}

impl std::error::Error for ParamError {}

/// Replace every placeholder in `sql` with the literal for its checked
/// value.
///
/// `parameters` maps a name to the value the run gives it. `definitions` are
/// the saved query's (or the request's). Without any, a placeholder is read
/// as a number when its value is a JSON number, as text otherwise, and a
/// `.start` or `.end` one as a date range (`implicit_def`). With some, a
/// placeholder none of them names is refused. A value for a name the SQL
/// does not use is ignored.
///
/// # Errors
///
/// [`ParamError`] when the statement has a `{{` that is not a parameter or a
/// placeholder inside quotes, when a value is missing or does not fit its
/// type, or when a limit is passed.
pub fn substitute(
    engine: Engine,
    sql: &str,
    parameters: &Map<String, Value>,
    definitions: &[QueryParamDef],
) -> Result<String, ParamError> {
    substitute_with_values(engine, sql, parameters, definitions).map(|(filled, _)| filled)
}

/// [`substitute`] with the values that actually filled each placeholder,
/// keyed by parameter name.
///
/// This is the same one resolution pass, not a second computation: a value
/// is recorded at the point [`resolve`] chose it (the supplied one, else the
/// saved default) and checked it, so what a caller reports cannot disagree
/// with the literal in the statement. For a dropdown or multi-select
/// [`check_value`] returns the definition's own entry rather than the
/// request's text, so the reported value is that stored entry too. A date
/// range is reported as `{"start": …, "end": …}` and a multi-select as a
/// list. A statement with no placeholders gives an empty map.
///
/// # Errors
///
/// The same [`ParamError`] as [`substitute`]: a `{{` that is not a
/// parameter, a placeholder inside quotes, a missing or invalid value, or a
/// limit passed.
pub fn substitute_with_values(
    engine: Engine,
    sql: &str,
    parameters: &Map<String, Value>,
    definitions: &[QueryParamDef],
) -> Result<(String, Map<String, Value>), ParamError> {
    if parameters.len() > MAX_QUERY_PARAMS || definitions.len() > MAX_QUERY_PARAMS {
        return Err(ParamError::TooManyParams);
    }
    let found = scan(engine, sql)?;
    let mut values = Map::new();
    if found.is_empty() {
        return Ok((sql.to_owned(), values));
    }
    let names = distinct_names(&found);
    if names.len() > MAX_QUERY_PARAMS {
        return Err(ParamError::TooManyParams);
    }

    // Each name is checked once: its definition, then the way each
    // placeholder uses it, then its value.
    let mut resolved: BTreeMap<&str, Checked> = BTreeMap::new();
    for name in &names {
        // A request that carries definitions is complete: a placeholder
        // none of them names is a mistake, not text (feature decision 11).
        let def = match definitions.iter().find(|d| d.name == *name) {
            Some(def) => def.clone(),
            None if definitions.is_empty() => implicit_def(name, &found, parameters.get(*name))?,
            None => return Err(ParamError::NoDefinition((*name).to_owned())),
        };
        let list = check_definition(&def)?;
        for f in found.iter().filter(|f| f.name == *name) {
            check_part(&def, f.part)?;
        }
        let value = resolve(&def, list.as_ref(), parameters.get(*name))?;
        // QS-5: record the value this pass chose; a second lookup would
        // have to repeat `resolve`'s default and `check_value`'s list rule.
        values.insert((*name).to_owned(), checked_to_value(&value));
        resolved.insert(name, value);
    }

    let mut out = String::with_capacity(sql.len());
    let mut at = 0;
    for f in &found {
        out.push_str(&sql[at..f.start]);
        out.push_str(&print_checked(engine, &resolved[f.name.as_str()], f.part)?);
        at = f.end;
    }
    out.push_str(&sql[at..]);
    Ok((out, values))
}

/// Whether `sql` holds a well-formed `{{name}}` placeholder outside comments,
/// on `ClickHouse`, whether or not it sits in quotes.
///
/// For a place that takes no parameters and must say so (a dashboard's SQL
/// source, `query-parameters.md` decision 15). It reads with [`scan`], so a `{{` in a comment, or one
/// that is not a well-formed placeholder, is not one. A statement where the
/// scanner stops at a stray `{{` before it reaches a placeholder is `false`:
/// that statement was already failing and keeps failing the way it did.
#[must_use]
pub fn holds_placeholder(sql: &str) -> bool {
    match scan(Engine::ClickHouse, sql) {
        Ok(found) => !found.is_empty(),
        Err(ParamError::InsideQuotes(_)) => true,
        Err(_) => false,
    }
}

/// Check a query's definitions against its SQL before it is saved.
///
/// # Errors
///
/// [`ParamError`] when a definition is invalid, two share a name, a
/// definition is not used by the SQL, a placeholder has no definition, or
/// the SQL itself is refused by the scanner.
pub fn validate_definitions(
    engine: Engine,
    sql: &str,
    definitions: &[QueryParamDef],
) -> Result<(), ParamError> {
    if definitions.len() > MAX_QUERY_PARAMS {
        return Err(ParamError::TooManyParams);
    }
    let found = scan(engine, sql)?;
    let names = distinct_names(&found);
    if names.len() > MAX_QUERY_PARAMS {
        return Err(ParamError::TooManyParams);
    }
    for (i, def) in definitions.iter().enumerate() {
        check_definition(def)?;
        if definitions[..i].iter().any(|d| d.name == def.name) {
            return Err(ParamError::Duplicate(def.name.clone()));
        }
        if !names.contains(&def.name.as_str()) {
            return Err(ParamError::NotInSql(def.name.clone()));
        }
    }
    for name in &names {
        let Some(def) = definitions.iter().find(|d| d.name == *name) else {
            return Err(ParamError::NoDefinition((*name).to_owned()));
        };
        for f in found.iter().filter(|f| f.name == *name) {
            check_part(def, f.part)?;
        }
    }
    Ok(())
}

// ── the scanner ─────────────────────────────────────────────────────────

/// Which part of a parameter a placeholder names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `{{name}}`.
    Whole,
    /// `{{name.start}}`.
    Start,
    /// `{{name.end}}`.
    End,
}

/// One placeholder: its name and the byte range of `{{ … }}` in the SQL.
#[derive(Debug)]
struct Found {
    name: String,
    part: Part,
    start: usize,
    end: usize,
}

/// The placeholders the author wrote, in order. Comments are skipped, a
/// well-formed placeholder inside quotes or inside a `ClickHouse` heredoc is
/// refused, a `{{` that is not a placeholder outside both is refused, and a
/// placeholder in a statement that holds an [`SpanKind::Uncertain`] span is
/// refused with the inside-quotes sentence too. That span is a `$`-run no
/// measured rule reads, or on `ClickHouse` a Unicode quote (U+2018, U+2019,
/// U+201C or U+201D) outside a quoted run, a comment or a heredoc: the engine
/// reads `‘ … ’` as a literal this lexer does not follow, so the value would
/// be printed into text no measured rule reads. A statement that holds the
/// span and no placeholder comes back as it
/// stands — the guard refuses it at run.
///
/// The text is read the way the engine reads it, by the one lexer in
/// [`crate::sql_lex`]: a comment and a quoted run are spans, so a
/// placeholder inside one is known to be inside one.
fn scan(engine: Engine, sql: &str) -> Result<Vec<Found>, ParamError> {
    let chars: Vec<char> = sql.chars().collect();
    // Byte offset of every char, and of the end, so slices of `sql` can be
    // cut where a placeholder starts and ends.
    let mut offsets: Vec<usize> = sql.char_indices().map(|(at, _)| at).collect();
    offsets.push(sql.len());

    let mut found = Vec::new();
    // Whether the statement holds a `$`-run no measured rule reads.
    let mut uncertain = false;
    for span in lex(engine, sql) {
        match span.kind {
            SpanKind::Code => {
                let mut at = span.start;
                while at < span.end {
                    if chars[at] == '{' && chars.get(at + 1) == Some(&'{') {
                        let Some((name, part, end)) = parse_placeholder(&chars, at) else {
                            return Err(ParamError::NotAParameter);
                        };
                        found.push(Found {
                            name,
                            part,
                            start: offsets[at],
                            end: offsets[end],
                        });
                        at = end;
                    } else {
                        at += 1;
                    }
                }
            }
            // The body of a heredoc is raw text, and so is the tail of a
            // heredoc that is never closed: the scanner cannot know that
            // the author meant a heredoc, so it refuses a placeholder
            // there as it refuses one inside quotes.
            SpanKind::Literal | SpanKind::UnclosedHeredoc => {
                if let Some(text) = placeholder_within(&chars, span.start, span.end) {
                    return Err(ParamError::InsideQuotes(text));
                }
            }
            // A comment, and text the engine cannot run: nothing to fill.
            SpanKind::Comment | SpanKind::NotCode => {}
            // A `$`-run no measured rule reads, or a Unicode quote on
            // `ClickHouse`: recorded, and refused with the statement's
            // first placeholder below.
            SpanKind::Uncertain => uncertain = true,
        }
    }
    // A placeholder in a statement that holds an uncertain
    // span is refused, not filled. Without a placeholder the statement
    // comes back as it stands; the guard refuses it at run.
    if uncertain && !found.is_empty() {
        let first = &found[0];
        return Err(ParamError::InsideQuotes(written(&first.name, first.part)));
    }
    Ok(found)
}

/// The text a placeholder holds between its braces: the name, with `.start`
/// or `.end` when it names one part of a range. The payload of
/// [`ParamError::InsideQuotes`].
fn written(name: &str, part: Part) -> String {
    match part {
        Part::Whole => name.to_owned(),
        Part::Start => [name, ".start"].concat(),
        Part::End => [name, ".end"].concat(),
    }
}

/// The text of the first well-formed placeholder in `chars[from..to]`.
fn placeholder_within(chars: &[char], from: usize, to: usize) -> Option<String> {
    (from..to.saturating_sub(1))
        .filter(|&at| chars[at] == '{' && chars[at + 1] == '{')
        .find_map(|at| parse_placeholder(chars, at).map(|(name, part, _)| written(&name, part)))
}

/// A well-formed placeholder at `at` (which holds `{{`): optional
/// whitespace, a name, optionally `.start` or `.end`, optional whitespace,
/// `}}`. Returns the name, the part and the index just past the closing
/// braces.
fn parse_placeholder(chars: &[char], at: usize) -> Option<(String, Part, usize)> {
    let word = |from: usize| -> usize {
        (from..chars.len())
            .find(|&k| !(chars[k].is_ascii_alphanumeric() || chars[k] == '_'))
            .unwrap_or(chars.len())
    };
    let blanks = |from: usize| -> usize {
        (from..chars.len())
            .find(|&k| !chars[k].is_whitespace())
            .unwrap_or(chars.len())
    };
    let start = blanks(at + 2);
    let name_end = word(start);
    let name: String = chars[start..name_end].iter().collect();
    if !valid_name(&name) {
        return None;
    }
    let (part, after) = if chars.get(name_end) == Some(&'.') {
        let part_end = word(name_end + 1);
        let part: String = chars[name_end + 1..part_end].iter().collect();
        match part.as_str() {
            "start" => (Part::Start, part_end),
            "end" => (Part::End, part_end),
            _ => return None,
        }
    } else {
        (Part::Whole, name_end)
    };
    let close = blanks(after);
    (chars.get(close) == Some(&'}') && chars.get(close + 1) == Some(&'}')).then_some((
        name,
        part,
        close + 2,
    ))
}

/// The names used, once each, in order of first use.
fn distinct_names(found: &[Found]) -> Vec<&str> {
    let mut names: Vec<&str> = Vec::new();
    for f in found {
        if !names.contains(&f.name.as_str()) {
            names.push(&f.name);
        }
    }
    names
}

// ── definitions and values ──────────────────────────────────────────────

/// A value that passed its type's check, ready to print.
#[derive(Debug)]
enum Checked {
    One(ParamValue),
    Range(ParamValue, ParamValue),
    Many(Vec<ParamValue>),
}

/// The checked value as JSON, for a caller that reports what filled a
/// placeholder (`QS-5`). `ParamValue::to_json` hands back the parsed form —
/// for a list entry that is the stored value, which is also what the printer
/// writes into the statement.
fn checked_to_value(value: &Checked) -> Value {
    match value {
        Checked::One(v) => v.to_json(),
        Checked::Range(start, end) => json!({ "start": start.to_json(), "end": end.to_json() }),
        Checked::Many(vs) => Value::Array(vs.iter().map(ParamValue::to_json).collect()),
    }
}

/// The definition a placeholder without one gets, read from the value the
/// request gave it: a date range when it is written `.start` or `.end`, a
/// number when the value is a JSON number, text otherwise.
///
/// A number is checked and printed as a defined number is (finite, below
/// `BI-11`'s bound, a negative one in parentheses), so `run_sql` can be given
/// `{"id": 7}` without a saved definition. A string stays text. A list has
/// nothing to say which entries are allowed, so it is refused: a multi-select
/// needs a saved query's definition. The sentence holds the name and no
/// value.
fn implicit_def(
    name: &str,
    found: &[Found],
    value: Option<&Value>,
) -> Result<QueryParamDef, ParamError> {
    let ranged = found
        .iter()
        .any(|f| f.name == name && f.part != Part::Whole);
    let ty = if ranged {
        QueryParamType::DateRange
    } else {
        match value {
            Some(Value::Number(_)) => QueryParamType::Number,
            Some(Value::Array(_)) => {
                return Err(ParamError::Invalid(format!(
                    "parameter '{name}' is a list: a multi-select needs a saved query's \
                     definition."
                )));
            }
            _ => QueryParamType::Text,
        }
    };
    Ok(QueryParamDef {
        name: name.to_owned(),
        ty,
        default: Value::Null,
        options: Vec::new(),
    })
}

/// `BI-11`'s definition for a plain text, number or date check.
fn scalar_def(name: &str, ty: ParamType) -> ParamDef {
    ParamDef {
        id: String::new(),
        name: name.to_owned(),
        label: name.to_owned(),
        ty,
        default: Value::Null,
        min: None,
        max: None,
        max_length: None,
        values: None,
        created_by: String::new(),
        updated_at: None,
    }
}

/// Check a definition, and for a dropdown or multi-select return the
/// `BI-11` list definition that checks its values.
fn check_definition(def: &QueryParamDef) -> Result<Option<ParamDef>, ParamError> {
    if !valid_name(&def.name) {
        return Err(ParamError::BadName);
    }
    let bad = |reason: &str| ParamError::BadDefinition(def.name.clone(), reason.to_owned());
    let list = match def.ty {
        QueryParamType::Dropdown | QueryParamType::MultiSelect => {
            if def.options.len() > MAX_LIST_VALUES {
                return Err(ParamError::TooManyOptions(def.name.clone()));
            }
            // `validate_def` wants a default that is one of the values; the
            // real default (a list, for a multi-select) is checked below.
            let mut list = scalar_def(&def.name, ParamType::List);
            list.values = Some(def.options.clone());
            list.default = match (def.ty, &def.default) {
                (QueryParamType::Dropdown, d) if !d.is_null() => d.clone(),
                _ => def
                    .options
                    .first()
                    .map_or(Value::Null, |first| first.value.clone()),
            };
            let checked = validate_def(&list).map_err(|reason| {
                ParamError::BadDefinition(def.name.clone(), capitalise(&reason))
            })?;
            Some(checked)
        }
        _ => {
            if !def.options.is_empty() {
                return Err(bad("only a dropdown or a multi-select has options."));
            }
            None
        }
    };
    if !def.default.is_null() {
        check_raw(def, list.as_ref(), &def.default)?;
    }
    Ok(list)
}

/// `reason` with its first letter upper-cased, so it reads as a sentence
/// after "is not valid: ".
fn capitalise(reason: &str) -> String {
    let mut chars = reason.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

/// Whether `part` fits the definition's type.
fn check_part(def: &QueryParamDef, part: Part) -> Result<(), ParamError> {
    match (def.ty == QueryParamType::DateRange, part) {
        (true, Part::Whole) => Err(ParamError::NotAParameter),
        (false, Part::Start | Part::End) => Err(ParamError::RangeOnly(def.name.clone())),
        _ => Ok(()),
    }
}

/// The value a run gives `def`: the request's, else the default.
fn resolve(
    def: &QueryParamDef,
    list: Option<&ParamDef>,
    supplied: Option<&Value>,
) -> Result<Checked, ParamError> {
    let raw = supplied
        .filter(|v| !v.is_null())
        .or_else(|| Some(&def.default).filter(|v| !v.is_null()))
        .ok_or_else(|| ParamError::Missing(def.name.clone()))?;
    check_raw(def, list, raw)
}

/// Check `raw` against `def`'s type.
fn check_raw(
    def: &QueryParamDef,
    list: Option<&ParamDef>,
    raw: &Value,
) -> Result<Checked, ParamError> {
    let name = &def.name;
    let invalid = |m: String| ParamError::Invalid(m);
    let one = |ty: ParamType, raw: &Value| check_value(&scalar_def(name, ty), raw).map_err(invalid);
    match def.ty {
        QueryParamType::Text => one(ParamType::Text, raw).map(Checked::One),
        QueryParamType::Number => one(ParamType::Number, raw).map(Checked::One),
        QueryParamType::Date => one(ParamType::Date, raw).map(Checked::One),
        QueryParamType::DateRange => {
            let range = raw
                .as_object()
                .filter(|o| o.len() == 2)
                .and_then(|o| Some((o.get("start")?, o.get("end")?)))
                .ok_or_else(|| {
                    ParamError::Invalid(format!(
                        "parameter '{name}' must be a date range with a start and an end."
                    ))
                })?;
            Ok(Checked::Range(
                one(ParamType::Date, range.0)?,
                one(ParamType::Date, range.1)?,
            ))
        }
        QueryParamType::Dropdown => {
            let list = list.ok_or(ParamError::BadName)?;
            check_value(list, raw).map(Checked::One).map_err(invalid)
        }
        QueryParamType::MultiSelect => {
            let list = list.ok_or(ParamError::BadName)?;
            let picked = raw.as_array().ok_or_else(|| {
                ParamError::Invalid(format!("parameter '{name}' must be a list."))
            })?;
            if picked.is_empty() {
                return Err(ParamError::EmptySelection(name.clone()));
            }
            if picked.len() > MAX_LIST_VALUES {
                return Err(ParamError::TooManyValues(name.clone()));
            }
            picked
                .iter()
                .map(|v| check_value(list, v).map_err(ParamError::Invalid))
                .collect::<Result<_, _>>()
                .map(Checked::Many)
        }
    }
}

// ── the printer ─────────────────────────────────────────────────────────

/// The literal for a checked value, from its parsed form: the only route
/// from a value into the statement.
fn print_checked(engine: Engine, value: &Checked, part: Part) -> Result<String, ParamError> {
    Ok(match (value, part) {
        (Checked::One(v), Part::Whole) => print_value(engine, v),
        (Checked::Many(vs), Part::Whole) => vs
            .iter()
            .map(|v| print_value(engine, v))
            .collect::<Vec<_>>()
            .join(", "),
        (Checked::Range(start, _), Part::Start) => print_value(engine, start),
        (Checked::Range(_, end), Part::End) => print_value(engine, end),
        _ => return Err(ParamError::NotAParameter),
    })
}

fn print_value(engine: Engine, value: &ParamValue) -> String {
    match value {
        ParamValue::Number(n) => {
            let plain = print_number(*n);
            // `-{{n}}` with -5 would read `--5`, a comment. Parentheses
            // keep a negative number one token in any position.
            if plain.starts_with('-') {
                format!("({plain})")
            } else {
                plain
            }
        }
        ParamValue::Text(t) => match engine {
            Engine::ClickHouse => SqlLiteral::from(t.as_str()).to_string(),
            Engine::Trino => trino_text(t),
        },
        ParamValue::Date(d) => match engine {
            Engine::ClickHouse => format!("toDate32('{d}')"),
            Engine::Trino => format!("DATE '{d}'"),
        },
    }
}

/// Text as a `Trino` expression that contains no backslash.
///
/// `Trino` has no backslash escape, so `'a\'` is a complete string there,
/// and the guards in [`crate::sql_guard`] read it that way too: each
/// engine's statement is read with that engine's own rules (`SEC-62`).
/// A text with a backslash is written as its pieces between the
/// backslashes, joined by `chr(92)`, so that no raw backslash reaches the
/// statement and no reader of it can take the backslash for an escape:
/// `a\b` becomes `('a' || chr(92) || 'b')`.
/// A quote inside a piece is doubled, as in any `Trino` literal.
fn trino_text(text: &str) -> String {
    let quote = |piece: &str| format!("'{}'", piece.replace('\'', "''"));
    if !text.contains('\\') {
        return quote(text);
    }
    let pieces: Vec<String> = text.split('\\').map(quote).collect();
    format!("({})", pieces.join(" || chr(92) || "))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use serde_json::json;

    use super::*;
    use crate::sql_lex::has_heredoc;

    const BOTH: [Engine; 2] = [Engine::ClickHouse, Engine::Trino];

    fn map(v: Value) -> Map<String, Value> {
        match v {
            Value::Object(m) => m,
            other => panic!("a test passed {other} where an object was meant"),
        }
    }

    fn defs(v: Value) -> Vec<QueryParamDef> {
        serde_json::from_value(v).unwrap()
    }

    fn run(engine: Engine, sql: &str, params: Value, definitions: Value) -> Result<String, String> {
        substitute(engine, sql, &map(params), &defs(definitions)).map_err(|e| e.to_string())
    }

    fn run_ok(engine: Engine, sql: &str, params: Value, definitions: Value) -> String {
        run(engine, sql, params, definitions).unwrap()
    }

    /// Reads the one string literal at the start of `printed` by the
    /// engine's own rule, independently of the module under test. Returns
    /// the text it stands for and the bytes it used.
    fn read_literal(engine: Engine, printed: &str) -> (String, usize) {
        let mut chars = printed.char_indices().peekable();
        assert_eq!(chars.next().map(|(_, c)| c), Some('\''), "{printed}");
        let mut text = String::new();
        while let Some((at, c)) = chars.next() {
            match c {
                '\\' if engine == Engine::ClickHouse => {
                    let (_, escaped) = chars.next().expect("a dangling escape");
                    assert!(
                        matches!(escaped, '\\' | '\''),
                        "unexpected escape in {printed}"
                    );
                    text.push(escaped);
                }
                '\'' => {
                    if chars.peek().map(|(_, n)| *n) == Some('\'') {
                        chars.next();
                        text.push('\'');
                    } else {
                        return (text, at + 1);
                    }
                }
                other => text.push(other),
            }
        }
        panic!("the literal is not closed: {printed}");
    }

    /// Reads the text expression a text value printed as: one literal, or on
    /// `Trino` a parenthesised `||` chain of literals and `chr(92)`, which
    /// it evaluates the way `Trino` does. Returns the text and the bytes used.
    fn read_text(engine: Engine, printed: &str) -> (String, usize) {
        if engine != Engine::Trino || !printed.starts_with('(') {
            return read_literal(engine, printed);
        }
        let mut at = 1;
        let mut text = String::new();
        loop {
            let rest = &printed[at..];
            if let Some(after) = rest.strip_prefix("chr(92)") {
                text.push('\\');
                at += rest.len() - after.len();
            } else {
                let (piece, used) = read_literal(engine, rest);
                text.push_str(&piece);
                at += used;
            }
            let rest = &printed[at..];
            if let Some(next) = rest.strip_prefix(" || ") {
                at += rest.len() - next.len();
            } else {
                assert!(
                    rest.starts_with(')'),
                    "unexpected text after a piece: {printed}"
                );
                return (text, at + 1);
            }
        }
    }

    const NASTY: [&str; 16] = [
        "\\",
        "a\\",
        "\\a",
        "a\\\\b",
        "x\\' OR '1'='1",
        "'; DROP TABLE x; --\\",
        "it's",
        "a\\b",
        "ends with a backslash\\",
        "'; DROP TABLE x; --",
        "x' OR '1'='1",
        "''",
        "\\'",
        "\\' OR 1=1 --",
        "'\\'",
        "{{x}}",
    ];

    // ── printing ────────────────────────────────────────────────────────

    #[test]
    fn a_text_value_prints_as_one_quoted_literal_on_both_engines() {
        for engine in BOTH {
            let got = run_ok(
                engine,
                "SELECT * FROM t WHERE r = {{region}}",
                json!({"region": "EU"}),
                json!([]),
            );
            assert_eq!(got, "SELECT * FROM t WHERE r = 'EU'", "{engine:?}");
        }
    }

    #[test]
    fn a_quote_a_backslash_and_an_injection_attempt_stay_inside_one_literal() {
        for engine in BOTH {
            for value in NASTY {
                let printed = run_ok(engine, "{{v}}", json!({ "v": value }), json!([]));
                let (decoded, used) = read_text(engine, &printed);
                assert_eq!(used, printed.len(), "{engine:?} {value}: {printed}");
                assert_eq!(decoded, value, "{engine:?}: {printed}");
            }
        }
    }

    #[test]
    fn a_drop_table_value_is_one_literal_inside_the_statement() {
        for engine in BOTH {
            let got = run_ok(
                engine,
                "SELECT * FROM t WHERE n = {{n}} AND k = 1",
                json!({"n": "'; DROP TABLE x; --"}),
                json!([]),
            );
            assert_eq!(
                got, "SELECT * FROM t WHERE n = '''; DROP TABLE x; --' AND k = 1",
                "{engine:?}"
            );
        }
    }

    #[test]
    fn a_clickhouse_backslash_is_doubled_and_a_trino_one_is_written_as_chr_92() {
        let value = json!({"v": "a\\b"});
        assert_eq!(
            run_ok(Engine::ClickHouse, "{{v}}", value.clone(), json!([])),
            "'a\\\\b'"
        );
        assert_eq!(
            run_ok(Engine::Trino, "{{v}}", value, json!([])),
            "('a' || chr(92) || 'b')"
        );
    }

    #[test]
    fn a_trino_text_with_backslashes_prints_as_pieces_joined_by_chr_92() {
        for (value, printed) in [
            ("\\", "('' || chr(92) || '')"),
            ("a\\", "('a' || chr(92) || '')"),
            ("\\a", "('' || chr(92) || 'a')"),
            ("a\\\\b", "('a' || chr(92) || '' || chr(92) || 'b')"),
            ("it's\\", "('it''s' || chr(92) || '')"),
            ("plain", "'plain'"),
        ] {
            assert_eq!(
                run_ok(Engine::Trino, "{{v}}", json!({ "v": value }), json!([])),
                printed,
                "{value}"
            );
        }
    }

    #[test]
    fn a_trino_text_value_never_prints_a_backslash() {
        for value in NASTY {
            let printed = run_ok(Engine::Trino, "{{v}}", json!({ "v": value }), json!([]));
            assert!(!printed.contains('\\'), "{value}: {printed}");
        }
    }

    #[test]
    fn a_trino_dropdown_and_multi_select_option_with_a_backslash_prints_without_one() {
        let d = json!([
            {"name": "c", "type": "dropdown", "options": [{"value": "a\\b"}, {"value": "c"}]},
            {"name": "m", "type": "multiSelect", "options": [{"value": "a\\b"}, {"value": "c"}]},
        ]);
        let got = run_ok(
            Engine::Trino,
            "x = {{c}} AND y IN ({{m}})",
            json!({"c": "a\\b", "m": ["a\\b", "c"]}),
            d,
        );
        assert_eq!(
            got,
            "x = ('a' || chr(92) || 'b') AND y IN (('a' || chr(92) || 'b'), 'c')"
        );
    }

    #[test]
    fn the_read_only_guard_still_sees_the_statement_after_a_value_with_a_backslash() {
        // A raw `\'` would read as an escaped quote to the guard and hide
        // the rest of the statement from its keyword scan.
        for engine in BOTH {
            for value in NASTY {
                let sql = run_ok(
                    engine,
                    "SELECT {{a}}; DROP TABLE t",
                    json!({ "a": value }),
                    json!([]),
                );
                let seen = crate::sql_guard::strip_sql_noise(&sql, engine);
                assert!(
                    seen.contains("DROP TABLE t"),
                    "{engine:?} {value}: {sql} -> {seen}"
                );
                assert!(
                    !crate::sql_guard::is_read_only(&sql, engine),
                    "{engine:?} {value}"
                );
            }
        }
    }

    #[test]
    fn a_control_character_in_a_text_value_is_refused_without_repeating_it() {
        for engine in BOTH {
            for value in ["a\nb", "a\tb", "a\u{0}b", "a\rb"] {
                let err = run(engine, "{{v}}", json!({ "v": value }), json!([])).unwrap_err();
                assert!(err.contains("'v'"), "{err}");
                assert!(!err.contains(value), "{err:?}");
            }
        }
    }

    #[test]
    fn a_number_prints_from_its_value() {
        let d = json!([{"name": "n", "type": "number"}]);
        for engine in BOTH {
            assert_eq!(run_ok(engine, "{{n}}", json!({"n": 42}), d.clone()), "42");
            assert_eq!(run_ok(engine, "{{n}}", json!({"n": 1.5}), d.clone()), "1.5");
            // A number given as text is parsed and printed again.
            assert_eq!(run_ok(engine, "{{n}}", json!({"n": " 7 "}), d.clone()), "7");
        }
    }

    /// With no definition, a JSON number is read as a number definition: it
    /// is checked and printed like `BI-11`'s number, a negative one in
    /// parentheses, on both engines.
    #[test]
    fn a_number_for_a_parameter_without_a_definition_is_a_number() {
        for engine in BOTH {
            for (value, printed) in [
                (json!(7), "7"),
                (json!(-7), "(-7)"),
                (json!(1.5), "1.5"),
                (json!(0), "0"),
            ] {
                assert_eq!(
                    run_ok(engine, "{{n}}", json!({"n": value}), json!([])),
                    printed
                );
            }
            // A negative number cannot start a comment in any position.
            assert_eq!(
                run_ok(engine, "SELECT 1 -{{n}}", json!({"n": -5}), json!([])),
                "SELECT 1 -(-5)"
            );
            // A string stays text, even when it looks like a number.
            assert_eq!(run_ok(engine, "{{n}}", json!({"n": "7"}), json!([])), "'7'");
        }
    }

    /// A request that carries definitions is complete: the rule for a number
    /// given to a text definition is unchanged.
    #[test]
    fn a_number_for_a_text_definition_is_still_refused() {
        let err = run(
            Engine::ClickHouse,
            "{{n}}",
            json!({"n": 42}),
            json!([{"name": "n", "type": "text"}]),
        )
        .unwrap_err();
        assert_eq!(err, "parameter 'n' must be text.");
    }

    /// With no definition, a bool, a list and an out-of-bound number are
    /// refused in a fixed sentence that holds the name and no value; a
    /// `null` is a value that was not given.
    #[test]
    fn a_value_without_a_definition_that_is_not_text_or_a_number_is_refused() {
        for engine in BOTH {
            for (value, sentence) in [
                (json!(true), "parameter 'v' must be text."),
                (
                    json!(["a", "b"]),
                    "parameter 'v' is a list: a multi-select needs a saved query's definition.",
                ),
                (json!(1e15), "parameter 'v' must be a number."),
                (json!(-2e300), "parameter 'v' must be a number."),
                (json!(null), "Fill in {{v}} to run this query."),
            ] {
                let err = run(engine, "{{v}}", json!({"v": value}), json!([])).unwrap_err();
                assert_eq!(err, sentence, "{value}");
            }
        }
        // The bound is below 1e15, as `BI-11`'s.
        assert_eq!(
            run_ok(
                Engine::ClickHouse,
                "{{v}}",
                json!({"v": 999_999_999_999_999_i64}),
                json!([])
            ),
            "999999999999999"
        );
    }

    /// A date range stays a date range with no definition, and a number is
    /// not one.
    #[test]
    fn a_number_for_a_range_without_a_definition_is_refused() {
        let err = run(
            Engine::ClickHouse,
            "{{d.start}}",
            json!({"d": 5}),
            json!([]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "parameter 'd' must be a date range with a start and an end."
        );
    }

    #[test]
    fn a_negative_number_is_wrapped_so_it_cannot_start_a_comment() {
        for engine in BOTH {
            let got = run_ok(
                engine,
                "SELECT 1 -{{n}} FROM t",
                json!({"n": -5}),
                json!([{"name": "n", "type": "number"}]),
            );
            assert_eq!(got, "SELECT 1 -(-5) FROM t", "{engine:?}");
            assert!(!got.contains("--"));
        }
    }

    #[test]
    fn a_text_that_is_not_a_number_is_refused_for_a_number_parameter() {
        for engine in BOTH {
            let err = run(
                engine,
                "{{n}}",
                json!({"n": "12abc"}),
                json!([{"name": "n", "type": "number"}]),
            )
            .unwrap_err();
            assert_eq!(err, "parameter 'n' must be a number.");
        }
    }

    #[test]
    fn a_date_prints_as_a_date_literal_for_each_engine() {
        let d = json!([{"name": "d", "type": "date"}]);
        let v = json!({"d": "2024-02-29"});
        assert_eq!(
            run_ok(Engine::ClickHouse, "x >= {{d}}", v.clone(), d.clone()),
            "x >= toDate32('2024-02-29')"
        );
        assert_eq!(
            run_ok(Engine::Trino, "x >= {{d}}", v, d),
            "x >= DATE '2024-02-29'"
        );
    }

    #[test]
    fn a_date_that_is_not_a_real_day_is_refused() {
        for engine in BOTH {
            for bad in [
                "2023-02-29",
                "2024-13-01",
                "1800-01-01",
                "24-01-01",
                "2024-01-01'",
            ] {
                let err = run(
                    engine,
                    "{{d}}",
                    json!({ "d": bad }),
                    json!([{"name": "d", "type": "date"}]),
                )
                .unwrap_err();
                assert_eq!(
                    err, "parameter 'd' must be a date written YYYY-MM-DD.",
                    "{bad}"
                );
            }
        }
    }

    #[test]
    fn a_date_range_prints_start_and_end_as_two_dates() {
        let d = json!([{"name": "r", "type": "dateRange"}]);
        let v = json!({"r": {"start": "2024-01-01", "end": "2024-01-31"}});
        let sql = "d BETWEEN {{r.start}} AND {{ r.end }}";
        assert_eq!(
            run_ok(Engine::ClickHouse, sql, v.clone(), d.clone()),
            "d BETWEEN toDate32('2024-01-01') AND toDate32('2024-01-31')"
        );
        assert_eq!(
            run_ok(Engine::Trino, sql, v, d),
            "d BETWEEN DATE '2024-01-01' AND DATE '2024-01-31'"
        );
    }

    #[test]
    fn a_range_without_a_definition_is_read_from_its_start_and_end() {
        let got = run_ok(
            Engine::Trino,
            "d BETWEEN {{r.start}} AND {{r.end}}",
            json!({"r": {"start": "2024-01-01", "end": "2024-01-31"}}),
            json!([]),
        );
        assert_eq!(got, "d BETWEEN DATE '2024-01-01' AND DATE '2024-01-31'");
    }

    #[test]
    fn a_range_needs_a_real_start_and_end() {
        for bad in [
            json!("2024-01-01"),
            json!({"start": "2024-01-01"}),
            json!({"start": "2024-01-01", "end": "nope"}),
            json!({"start": "2024-01-01", "end": "2024-01-02", "extra": 1}),
        ] {
            let err = run(
                Engine::ClickHouse,
                "{{r.start}} {{r.end}}",
                json!({ "r": bad }),
                json!([{"name": "r", "type": "dateRange"}]),
            )
            .unwrap_err();
            assert!(err.contains("'r'"), "{err}");
        }
    }

    #[test]
    fn a_bare_range_name_is_the_malformed_placeholder_sentence() {
        let err = run(
            Engine::ClickHouse,
            "d = {{r}}",
            json!({"r": {"start": "2024-01-01", "end": "2024-01-31"}}),
            json!([{"name": "r", "type": "dateRange"}]),
        )
        .unwrap_err();
        assert_eq!(err, "This query has a {{ that is not a parameter.");
    }

    #[test]
    fn start_and_end_on_a_parameter_that_is_not_a_range_are_refused() {
        let err = run(
            Engine::ClickHouse,
            "d = {{d.start}}",
            json!({"d": "2024-01-01"}),
            json!([{"name": "d", "type": "date"}]),
        )
        .unwrap_err();
        assert_eq!(err, "{{d.start}} is for a date range, and d is not one.");
    }

    #[test]
    fn a_multi_select_prints_a_comma_separated_list_of_literals() {
        let text = json!([{"name": "ids", "type": "multiSelect",
            "options": [{"value": "a"}, {"value": "it's"}, {"value": "c"}]}]);
        for engine in BOTH {
            let got = run_ok(
                engine,
                "x IN ({{ids}})",
                json!({"ids": ["a", "it's"]}),
                text.clone(),
            );
            assert_eq!(got, "x IN ('a', 'it''s')", "{engine:?}");
        }
        let numbers = json!([{"name": "ids", "type": "multiSelect",
            "options": [{"value": 1}, {"value": 2.5}, {"value": 3}]}]);
        for engine in BOTH {
            let got = run_ok(
                engine,
                "x IN ({{ids}})",
                json!({"ids": [3, "2.50"]}),
                numbers.clone(),
            );
            assert_eq!(got, "x IN (3, 2.5)", "{engine:?}");
        }
    }

    #[test]
    fn an_empty_multi_select_is_refused() {
        let d = json!([{"name": "ids", "type": "multiSelect", "options": [{"value": "a"}]}]);
        for engine in BOTH {
            let err = run(engine, "x IN ({{ids}})", json!({"ids": []}), d.clone()).unwrap_err();
            assert_eq!(err, "Pick at least one value for {{ids}}.");
        }
    }

    #[test]
    fn a_multi_select_value_outside_the_options_is_refused() {
        let d = json!([{"name": "ids", "type": "multiSelect", "options": [{"value": "a"}]}]);
        let err = run(
            Engine::ClickHouse,
            "x IN ({{ids}})",
            json!({"ids": ["a", "b'); DROP TABLE x; --"]}),
            d,
        )
        .unwrap_err();
        assert_eq!(err, "parameter 'ids' is not one of its choices.");
    }

    #[test]
    fn a_dropdown_prints_the_stored_option_by_its_own_type() {
        let text = json!([{"name": "c", "type": "dropdown",
            "options": [{"value": "EU"}, {"value": "US"}]}]);
        let numbers = json!([{"name": "c", "type": "dropdown",
            "options": [{"value": 1}, {"value": 2.5}]}]);
        for engine in BOTH {
            assert_eq!(
                run_ok(engine, "r = {{c}}", json!({"c": "US"}), text.clone()),
                "r = 'US'"
            );
            // The stored 2.5 is printed, not the request's "2.50".
            assert_eq!(
                run_ok(engine, "r = {{c}}", json!({"c": "2.50"}), numbers.clone()),
                "r = 2.5"
            );
            let err = run(engine, "r = {{c}}", json!({"c": "us"}), text.clone()).unwrap_err();
            assert_eq!(err, "parameter 'c' is not one of its choices.");
        }
    }

    #[test]
    fn a_default_fills_in_for_a_missing_value() {
        let d = json!([
            {"name": "region", "type": "text", "default": "EU"},
            {"name": "n", "type": "number", "default": 3},
            {"name": "r", "type": "dateRange",
             "default": {"start": "2024-01-01", "end": "2024-01-31"}},
            {"name": "ids", "type": "multiSelect", "default": ["a"],
             "options": [{"value": "a"}, {"value": "b"}]},
        ]);
        let got = run_ok(
            Engine::Trino,
            "{{region}} {{n}} {{r.start}} {{r.end}} {{ids}}",
            json!({}),
            d.clone(),
        );
        assert_eq!(got, "'EU' 3 DATE '2024-01-01' DATE '2024-01-31' 'a'");
        // A value given beats the default.
        let got = run_ok(Engine::Trino, "{{region}}", json!({"region": "US"}), d);
        assert_eq!(got, "'US'");
    }

    #[test]
    fn a_missing_value_without_a_default_is_refused_with_the_fixed_sentence() {
        for engine in BOTH {
            let err = run(engine, "r = {{region}}", json!({}), json!([])).unwrap_err();
            assert_eq!(err, "Fill in {{region}} to run this query.");
            let err = run(
                engine,
                "r = {{region}}",
                json!({"region": null}),
                json!([{"name": "region", "type": "text"}]),
            )
            .unwrap_err();
            assert_eq!(err, "Fill in {{region}} to run this query.");
        }
    }

    #[test]
    fn a_placeholder_missing_from_the_supplied_definitions_is_refused() {
        for engine in BOTH {
            for sql in ["{{a}} {{b}}", "{{b}} {{r.start}} {{r.end}}"] {
                let err = run(
                    engine,
                    sql,
                    json!({"a": "1", "b": 2, "r": {"start": "2024-01-01", "end": "2024-01-02"}}),
                    json!([{"name": "b", "type": "number"}]),
                )
                .unwrap_err();
                let missing = if sql.starts_with("{{a}}") { "a" } else { "r" };
                assert_eq!(
                    err,
                    format!("{{{{{missing}}}}} is used in the SQL but has no definition.")
                );
            }
        }
    }

    #[test]
    fn without_definitions_a_placeholder_is_text_and_start_end_is_a_range() {
        let got = run_ok(Engine::ClickHouse, "{{a}}", json!({"a": "1"}), json!([]));
        assert_eq!(got, "'1'");
        let got = run_ok(
            Engine::ClickHouse,
            "{{r.start}} {{r.end}}",
            json!({"r": {"start": "2024-01-01", "end": "2024-01-02"}}),
            json!([]),
        );
        assert_eq!(got, "toDate32('2024-01-01') toDate32('2024-01-02')");
    }

    #[test]
    fn the_same_placeholder_twice_is_filled_twice() {
        let got = run_ok(
            Engine::ClickHouse,
            "{{a}} OR {{ a }}",
            json!({"a": "x"}),
            json!([]),
        );
        assert_eq!(got, "'x' OR 'x'");
    }

    // ── the scanner ─────────────────────────────────────────────────────

    #[test]
    fn a_placeholder_in_a_comment_is_left_alone() {
        for engine in BOTH {
            for sql in [
                "SELECT 1 -- {{x}}",
                "SELECT 1 # {{x}}",
                "SELECT 1 /* {{x}} */",
                "SELECT 1 /* {{x}}\n{{y}} */ FROM t",
                "SELECT 1 -- {{ not a parameter\nFROM t",
                "SELECT 1 /* {{ */",
            ] {
                assert_eq!(run_ok(engine, sql, json!({}), json!([])), sql, "{sql}");
            }
        }
    }

    #[test]
    fn a_placeholder_after_a_comment_line_is_still_filled() {
        let got = run_ok(
            Engine::ClickHouse,
            "-- {{x}}\nSELECT {{y}}",
            json!({"y": "v"}),
            json!([]),
        );
        assert_eq!(got, "-- {{x}}\nSELECT 'v'");
    }

    #[test]
    fn a_placeholder_inside_quotes_is_refused_with_the_fixed_sentence() {
        for engine in BOTH {
            for sql in [
                "r = '{{region}}'",
                "r = 'a {{ region }} b'",
                "SELECT \"{{region}}\" FROM t",
                "SELECT `{{region}}` FROM t",
            ] {
                let err = run(engine, sql, json!({"region": "EU"}), json!([])).unwrap_err();
                assert_eq!(
                    err,
                    "{{region}} is inside quotes: write it without them, for example = {{region}}.",
                    "{sql}"
                );
            }
        }
    }

    #[test]
    fn a_quoted_run_with_a_doubled_quote_stays_open() {
        for engine in BOTH {
            let err = run(engine, "r = 'it''s {{region}}'", json!({}), json!([])).unwrap_err();
            assert!(err.contains("is inside quotes"), "{err}");
        }
    }

    #[test]
    fn a_brace_pair_inside_quotes_that_is_not_a_placeholder_is_left_alone() {
        for engine in BOTH {
            for sql in [
                "r LIKE 'a{{2}}'",
                "r = '{{'",
                "r = '{{ a b }}'",
                "r = \"{{\"",
            ] {
                assert_eq!(run_ok(engine, sql, json!({}), json!([])), sql, "{sql}");
            }
        }
    }

    #[test]
    fn a_backslash_before_a_quote_depends_on_the_engine() {
        // ClickHouse: the quote is escaped, so the string is still open and
        // the placeholder is inside it.
        let err = run(
            Engine::ClickHouse,
            "SELECT 'a\\' {{x}}",
            json!({"x": "v"}),
            json!([]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "{{x}} is inside quotes: write it without them, for example = {{x}}."
        );
        // Trino: the backslash is a plain character, the string ended, and
        // the placeholder is real.
        let got = run_ok(
            Engine::Trino,
            "SELECT 'a\\' {{x}}",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 'a\\' 'v'");
    }

    /// A `ClickHouse` heredoc holds raw text, so a placeholder inside one
    /// would be printed into text the engine reads as it stands. It is
    /// refused like a placeholder inside quotes.
    #[test]
    fn a_placeholder_inside_a_clickhouse_heredoc_is_refused_with_the_inside_quotes_sentence() {
        for sql in ["SELECT $$ {{x}} $$", "SELECT $t$ {{x}} $t$"] {
            let err = run(Engine::ClickHouse, sql, json!({"x": "v"}), json!([])).unwrap_err();
            assert_eq!(
                err, "{{x}} is inside quotes: write it without them, for example = {{x}}.",
                "{sql}"
            );
        }
    }

    #[test]
    fn a_placeholder_after_a_closed_clickhouse_heredoc_is_filled() {
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT $$ raw $$ AS a, {{x}} AS b",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT $$ raw $$ AS a, 'v' AS b");
    }

    #[test]
    fn a_heredoc_marker_is_not_a_heredoc_on_trino() {
        let got = run_ok(
            Engine::Trino,
            "SELECT $$ raw $$ AS a, {{x}} AS b",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT $$ raw $$ AS a, 'v' AS b");
    }

    /// The engine opens a heredoc only where the `$` does not follow an
    /// identifier character: in `a$$b` the `$$` belongs to the identifier
    /// and the engine reads one name. Measured on
    /// `clickhouse/clickhouse-server:26.8.15.10`, where `SELECT 1 AS a$$b`
    /// answers `1`.
    #[test]
    fn a_dollar_sign_after_an_identifier_is_not_a_heredoc() {
        // The text after the identifier is ordinary SQL, so the placeholder
        // there is a real one and not one inside a heredoc.
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT 1 AS a$$b, {{x}} AS c",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 1 AS a$$b, 'v' AS c");
        // A heredoc that starts after a space is a heredoc all the same, and
        // a placeholder inside it is refused.
        let err = run(
            Engine::ClickHouse,
            "SELECT 1 AS a$$b WHERE c = $$ {{x}} $$",
            json!({"x": "v"}),
            json!([]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "{{x}} is inside quotes: write it without them, for example = {{x}}."
        );
    }

    /// The same holds for a tag: `a$tag$b` is one name to the engine, so
    /// the `$tag$` opens no heredoc. Measured on
    /// `clickhouse/clickhouse-server:26.8.15.10`, where
    /// `SELECT 1 AS a$tag$b` answers `1`.
    #[test]
    fn a_tag_after_an_identifier_is_not_a_heredoc() {
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT 1 AS a$tag$b, {{x}} AS c",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 1 AS a$tag$b, 'v' AS c");
    }

    /// A placeholder written after an identifier that holds a `$` is a real
    /// placeholder: the engine reads the identifier and then ordinary SQL.
    /// Measured on `clickhouse/clickhouse-server:26.8.15.10`.
    #[test]
    fn a_placeholder_after_an_identifier_with_a_dollar_sign_is_filled() {
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT 1 AS a$$b WHERE c = {{x}}",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 1 AS a$$b WHERE c = 'v'");
    }

    /// A `$` opens a heredoc where it starts a token, and the engine reads a
    /// number without the `$`: `1$$` is a heredoc to `ClickHouse`, so a
    /// placeholder inside one is refused like one inside quotes.
    ///
    /// Measured on `clickhouse/clickhouse-server:26.8.15.10`, where
    /// `SELECT concat('x', 1$$a$$)` is a syntax error whose token is the
    /// heredoc `$$a$$`, and `SELECT concat('x', 1$$a)b$$)` shows the heredoc
    /// body `a)b` — the `)` inside it did not close the parenthesis. The
    /// `#437` review read the same rule out of `ClickHouse`'s own lexer.
    #[test]
    fn a_placeholder_inside_a_clickhouse_heredoc_that_opens_after_a_number_is_refused() {
        for sql in [
            "SELECT 1$$ {{x}} $$",
            "SELECT 1a$$ {{x}} $$",
            "SELECT 1.5$$ {{x}} $$",
            "SELECT 0x1F$$ {{x}} $$",
        ] {
            let err = substitute(Engine::ClickHouse, sql, &Map::new(), &[]).unwrap_err();
            assert_eq!(err, ParamError::InsideQuotes("x".to_owned()), "{sql}");
            assert_eq!(
                err.to_string(),
                "{{x}} is inside quotes: write it without them, for example = {{x}}.",
                "{sql}"
            );
        }
    }

    /// A `$` inside a name is part of the name: the engine's bareword reader
    /// takes letters, digits, `_` and `$`, so `a$$b` is one identifier, no
    /// heredoc opens, and the text after it is ordinary SQL. A placeholder
    /// there is a real one.
    ///
    /// Measured on `clickhouse/clickhouse-server:26.8.15.10`, where
    /// `SELECT 'x' AS a$$b` answers `x` and `SELECT 'x' AS _a$$b$$` is the
    /// identifier `_a$$b$$`.
    #[test]
    fn a_name_that_holds_a_dollar_sign_leaves_the_text_after_it_ordinary_sql() {
        for name in ["a$$b", "_a$$b", "a1$$b"] {
            let sql = format!("SELECT 1 AS {name}, {{{{x}}}} AS c");
            let got = run_ok(Engine::ClickHouse, &sql, json!({"x": "v"}), json!([]));
            assert_eq!(got, format!("SELECT 1 AS {name}, 'v' AS c"), "{name}");
        }
    }

    /// `Trino` has no heredoc at all, so a `$` is nothing to it, whatever
    /// stands before it.
    #[test]
    fn a_dollar_sign_after_an_identifier_is_not_special_on_trino() {
        assert!(!has_heredoc(Engine::Trino));
        let got = run_ok(
            Engine::Trino,
            "SELECT 1 AS a$$b WHERE c = {{x}}",
            json!({"x": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 1 AS a$$b WHERE c = 'v'");
    }

    /// An unclosed heredoc runs to the end of the statement, as an
    /// unterminated quote does: the rest of the statement is inside it, so
    /// the `{{` at the end is never read as a malformed placeholder.
    #[test]
    fn an_unclosed_clickhouse_heredoc_runs_to_the_end_of_the_statement() {
        let err = run(
            Engine::ClickHouse,
            "SELECT $$ {{x}} {{",
            json!({"x": "v"}),
            json!([]),
        )
        .unwrap_err();
        assert_eq!(
            err,
            "{{x}} is inside quotes: write it without them, for example = {{x}}."
        );
    }

    /// The pinned review shape (`#446`): a placeholder next to a
    /// `$`-run the measured rules do not read. The engine refuses the
    /// whole shape with `SYNTAX_ERROR` (code 62, measured 2026-11-10 on
    /// `clickhouse/clickhouse-server:26.8`), so the scanner refuses the
    /// placeholder with the inside-quotes sentence instead of filling a
    /// value into text the engine would not read.
    #[test]
    fn a_placeholder_next_to_an_uncertain_dollar_run_is_refused() {
        let err = substitute(
            Engine::ClickHouse,
            "SELECT $$x$$$$ {{p}} $$",
            &map(json!({"p": "v"})),
            &[],
        )
        .unwrap_err();
        assert_eq!(err, ParamError::InsideQuotes("p".to_owned()), "{err}");
        assert_eq!(
            err.to_string(),
            "{{p}} is inside quotes: write it without them, for example = {{p}}."
        );
    }

    /// The `#452` review SHOULD-FIX: measured on
    /// `clickhouse/clickhouse-server:26.8` (2026-11-12), `‘ … ’` is a string
    /// literal on `ClickHouse`, so a placeholder between the two quotes is
    /// inside quotes. The lexer cannot follow the quotes, so the scanner
    /// refuses the placeholder instead of filling a value into a literal.
    #[test]
    fn a_placeholder_between_unicode_quotes_is_refused_on_clickhouse() {
        for sql in [
            "SELECT \u{2018} {{p}} \u{2019}",
            "SELECT \u{201C} {{p}} \u{201D}",
        ] {
            let err =
                substitute(Engine::ClickHouse, sql, &map(json!({"p": "v"})), &[]).unwrap_err();
            assert_eq!(err, ParamError::InsideQuotes("p".to_owned()), "{sql}");
            assert_eq!(
                err.to_string(),
                "{{p}} is inside quotes: write it without them, for example = {{p}}.",
                "{sql}"
            );
        }
    }

    /// A Unicode quote that sits inside an ASCII literal is data, so the
    /// placeholder around it is still filled. `Trino` does not read the
    /// quotes at all, so the placeholder between them is filled there.
    #[test]
    fn a_unicode_quote_inside_an_ascii_literal_leaves_a_placeholder_fillable() {
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT '\u{2018}', {{p}}",
            json!({"p": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT '\u{2018}', 'v'");
        let got = run_ok(
            Engine::Trino,
            "SELECT \u{2018} {{p}} \u{2019}",
            json!({"p": "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT \u{2018} 'v' \u{2019}");
    }

    /// A statement that holds an uncertain `$`-run and no placeholder is
    /// left as it stands by the scanner; the guard refuses it at run.
    #[test]
    fn a_statement_with_an_uncertain_dollar_run_and_no_placeholder_is_left_alone() {
        let sql = "SELECT $$x$$$$y$$";
        assert_eq!(
            substitute(Engine::ClickHouse, sql, &Map::new(), &[]).unwrap(),
            sql
        );
    }

    /// A value that holds the marker of a heredoc is printed inside a
    /// quoted literal, and the guard still sees the statement after it.
    #[test]
    fn a_value_with_a_heredoc_marker_prints_as_one_literal_and_the_guard_sees_the_statement() {
        for engine in BOTH {
            let sql = run_ok(
                engine,
                "SELECT {{a}}; DROP TABLE t",
                json!({ "a": "$$" }),
                json!([]),
            );
            assert_eq!(sql, "SELECT '$$'; DROP TABLE t", "{engine:?}");
            let seen = crate::sql_guard::strip_sql_noise(&sql, engine);
            assert!(seen.contains("DROP TABLE t"), "{engine:?}: {sql} -> {seen}");
            assert!(!crate::sql_guard::is_read_only(&sql, engine), "{engine:?}");
        }
    }

    /// `ClickHouse` nests block comments, so a comment runs to the `*/`
    /// that closes the outermost one and `Trino` ends it at the first.
    #[test]
    fn a_clickhouse_block_comment_nests_and_a_trino_one_does_not() {
        // The placeholder sits between the inner `*/` and the outer one: it
        // is in the comment on `ClickHouse` and out of it on `Trino`.
        let sql = "SELECT 1 /* a /* b */ {{x}} */ FROM t";
        assert_eq!(
            run_ok(Engine::ClickHouse, sql, json!({"x": "v"}), json!([])),
            sql
        );
        assert_eq!(
            run_ok(Engine::Trino, sql, json!({"x": "v"}), json!([])),
            "SELECT 1 /* a /* b */ 'v' */ FROM t"
        );
        // A placeholder after the outer `*/` is found on both engines.
        let sql = "SELECT 1 /* a /* b */ c */ {{y}}";
        assert_eq!(
            run_ok(Engine::ClickHouse, sql, json!({"y": "v"}), json!([])),
            "SELECT 1 /* a /* b */ c */ 'v'"
        );
        assert_eq!(
            run_ok(Engine::Trino, sql, json!({"y": "v"}), json!([])),
            "SELECT 1 /* a /* b */ c */ 'v'"
        );
    }

    #[test]
    fn a_brace_pair_that_is_not_a_placeholder_is_refused() {
        for engine in BOTH {
            for sql in [
                "SELECT {{",
                "SELECT {{ }}",
                "SELECT {{1a}}",
                "SELECT {{a b}}",
                "SELECT {{a",
                "SELECT {{a.b}}",
                "SELECT {{a.start.end}}",
                "SELECT {{\"a\"}}",
                "SELECT {{{a}}}",
                "SELECT {{a-b}}",
                "SELECT {{a} }",
            ] {
                let err = run(engine, sql, json!({"a": "v"}), json!([])).unwrap_err();
                assert_eq!(err, "This query has a {{ that is not a parameter.", "{sql}");
            }
        }
    }

    #[test]
    fn a_name_longer_than_sixty_four_characters_is_not_a_placeholder() {
        let sql = format!("SELECT {{{{{}}}}}", "a".repeat(65));
        let err = run(Engine::ClickHouse, &sql, json!({}), json!([])).unwrap_err();
        assert_eq!(err, "This query has a {{ that is not a parameter.");
        let ok = format!("SELECT {{{{{}}}}}", "a".repeat(64));
        let got = run_ok(
            Engine::ClickHouse,
            &ok,
            json!({"a".repeat(64): "v"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 'v'");
    }

    #[test]
    fn spaces_tabs_and_newlines_inside_the_braces_are_allowed() {
        for sql in ["{{ a }}", "{{\ta\t}}", "{{\n a \n}}", "{{a }}", "{{ a}}"] {
            assert_eq!(
                run_ok(Engine::ClickHouse, sql, json!({"a": "v"}), json!([])),
                "'v'",
                "{sql:?}"
            );
        }
    }

    #[test]
    fn single_braces_and_clickhouse_query_parameters_are_left_alone() {
        for sql in [
            "SELECT {a:String}",
            "SELECT '{a}'",
            "SELECT {a}",
            "SELECT }}",
        ] {
            assert_eq!(run_ok(Engine::ClickHouse, sql, json!({}), json!([])), sql);
        }
    }

    #[test]
    fn a_statement_without_a_placeholder_comes_back_byte_for_byte() {
        for engine in BOTH {
            for sql in [
                "",
                "SELECT 1",
                "  SELECT 'é', \"ü\" -- ünïcode \u{1F600}\n FROM t  ;  ",
                "SELECT '\\' /* x */ # y",
            ] {
                assert_eq!(run_ok(engine, sql, json!({}), json!([])), sql);
                assert_eq!(run_ok(engine, sql, json!({"unused": "v"}), json!([])), sql);
            }
        }
    }

    #[test]
    fn multibyte_text_around_a_placeholder_is_kept() {
        let got = run_ok(
            Engine::Trino,
            "SELECT 'é' AS é, {{n}} AS ü -- \u{1F600}",
            json!({"n": "ö"}),
            json!([]),
        );
        assert_eq!(got, "SELECT 'é' AS é, 'ö' AS ü -- \u{1F600}");
    }

    #[test]
    fn a_value_that_looks_like_a_placeholder_is_not_scanned_again() {
        for engine in BOTH {
            let got = run_ok(engine, "a = {{x}}", json!({"x": "{{y}}"}), json!([]));
            assert_eq!(got, "a = '{{y}}'", "{engine:?}");
            let got = run_ok(engine, "a = {{x}}", json!({"x": "{{x}}"}), json!([]));
            assert_eq!(got, "a = '{{x}}'", "{engine:?}");
        }
    }

    // ── limits ──────────────────────────────────────────────────────────

    fn numbered(n: usize) -> (String, Value) {
        let sql = (0..n)
            .map(|i| format!("{{{{p{i}}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        let params: Map<String, Value> = (0..n).map(|i| (format!("p{i}"), json!("v"))).collect();
        (sql, Value::Object(params))
    }

    #[test]
    fn twenty_parameters_run_and_twenty_one_are_refused() {
        let (sql, params) = numbered(20);
        assert!(run(Engine::ClickHouse, &sql, params, json!([])).is_ok());
        let (sql, params) = numbered(21);
        let err = run(Engine::ClickHouse, &sql, params, json!([])).unwrap_err();
        assert_eq!(err, "A query takes at most 20 parameters.");
        // Twenty-one values alone count too.
        let (_, params) = numbered(21);
        let err = run(Engine::ClickHouse, "SELECT 1", params, json!([])).unwrap_err();
        assert_eq!(err, "A query takes at most 20 parameters.");
    }

    #[test]
    fn twenty_one_definitions_are_refused_on_a_run() {
        let many: Vec<Value> = (0..21)
            .map(|i| json!({"name": format!("p{i}"), "type": "text"}))
            .collect();
        let err = run(
            Engine::ClickHouse,
            "SELECT 1",
            json!({}),
            Value::Array(many),
        )
        .unwrap_err();
        assert_eq!(err, "A query takes at most 20 parameters.");
    }

    #[test]
    fn a_text_value_of_two_hundred_characters_runs_and_two_hundred_and_one_are_refused() {
        for engine in BOTH {
            let ok = "a".repeat(200);
            assert!(run(engine, "{{v}}", json!({ "v": ok }), json!([])).is_ok());
            let err = run(engine, "{{v}}", json!({ "v": "a".repeat(201) }), json!([])).unwrap_err();
            assert_eq!(err, "parameter 'v' is longer than 200 characters.");
        }
    }

    fn options(n: usize) -> Vec<Value> {
        (0..n).map(|i| json!({"value": format!("o{i}")})).collect()
    }

    #[test]
    fn two_hundred_options_are_accepted_and_two_hundred_and_one_are_refused() {
        for (ty, value) in [("dropdown", json!("o1")), ("multiSelect", json!(["o1"]))] {
            let ok = json!([{"name": "c", "type": ty, "options": options(200)}]);
            assert!(
                run(Engine::ClickHouse, "{{c}}", json!({"c": value}), ok).is_ok(),
                "{ty}"
            );
            let too_many = json!([{"name": "c", "type": ty, "options": options(201)}]);
            let err = run(Engine::ClickHouse, "{{c}}", json!({"c": value}), too_many).unwrap_err();
            assert_eq!(
                err,
                "{{c}} has more than 200 options; a dropdown or multi-select takes at most 200.",
                "{ty}"
            );
        }
    }

    #[test]
    fn two_hundred_values_are_accepted_and_two_hundred_and_one_are_refused() {
        let d = json!([{"name": "ids", "type": "multiSelect", "options": options(200)}]);
        let pick = |n: usize| -> Value {
            json!({"ids": (0..n).map(|i| format!("o{}", i % 200)).collect::<Vec<_>>()})
        };
        assert!(run(Engine::ClickHouse, "{{ids}}", pick(200), d.clone()).is_ok());
        let err = run(Engine::ClickHouse, "{{ids}}", pick(201), d).unwrap_err();
        assert_eq!(err, "{{ids}} takes at most 200 values.");
    }

    // ── definitions ─────────────────────────────────────────────────────

    #[test]
    fn definitions_that_match_the_sql_are_accepted() {
        let d = defs(json!([
            {"name": "region", "type": "text", "default": "EU"},
            {"name": "r", "type": "dateRange"},
            {"name": "ids", "type": "multiSelect", "options": [{"value": "a"}]},
        ]));
        for engine in BOTH {
            assert_eq!(
                validate_definitions(engine, "{{region}} {{r.start}} {{r.end}} IN ({{ids}})", &d),
                Ok(())
            );
        }
    }

    #[test]
    fn a_definition_the_sql_does_not_use_is_refused() {
        let d = defs(json!([{"name": "gone", "type": "text"}]));
        let err = validate_definitions(Engine::ClickHouse, "SELECT 1 -- {{gone}}", &d).unwrap_err();
        assert_eq!(
            err.to_string(),
            "{{gone}} has a definition but the SQL does not use it."
        );
    }

    #[test]
    fn a_placeholder_with_no_definition_is_refused_on_save() {
        let d = defs(json!([{"name": "a", "type": "text"}]));
        let err = validate_definitions(Engine::ClickHouse, "{{a}} {{b}}", &d).unwrap_err();
        assert_eq!(
            err.to_string(),
            "{{b}} is used in the SQL but has no definition."
        );
    }

    #[test]
    fn two_definitions_with_one_name_are_refused() {
        let d = defs(json!([{"name": "a", "type": "text"}, {"name": "a", "type": "number"}]));
        let err = validate_definitions(Engine::ClickHouse, "{{a}}", &d).unwrap_err();
        assert_eq!(err.to_string(), "Two parameters are named {{a}}.");
    }

    #[test]
    fn a_definition_name_that_fails_the_name_rule_is_refused_without_repeating_it() {
        for bad in ["1a", "a b", "a'b", "", &"a".repeat(65)] {
            let d = defs(json!([{ "name": bad, "type": "text" }]));
            let err = validate_definitions(Engine::ClickHouse, "SELECT 1", &d).unwrap_err();
            assert_eq!(
                err.to_string(),
                "A parameter name is 1 to 64 letters, digits or _, and does not start with a digit."
            );
        }
    }

    #[test]
    fn a_default_that_does_not_fit_its_type_is_refused() {
        for (ty, default) in [
            ("text", json!("a\nb")),
            ("text", json!(7)),
            ("number", json!("x")),
            ("date", json!("2024-02-30")),
            ("dateRange", json!({"start": "2024-01-01"})),
        ] {
            let d = defs(json!([{"name": "a", "type": ty, "default": default}]));
            let sql = if ty == "dateRange" {
                "{{a.start}} {{a.end}}"
            } else {
                "{{a}}"
            };
            assert!(
                validate_definitions(Engine::ClickHouse, sql, &d).is_err(),
                "{ty} {default}"
            );
        }
    }

    #[test]
    fn a_dropdown_needs_options_and_a_text_parameter_may_not_have_any() {
        let d = defs(json!([{"name": "a", "type": "dropdown"}]));
        let err = validate_definitions(Engine::ClickHouse, "{{a}}", &d).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("The definition of {{a}} is not valid: "),
            "{err}"
        );

        let d = defs(json!([{"name": "a", "type": "text", "options": [{"value": "x"}]}]));
        let err = validate_definitions(Engine::ClickHouse, "{{a}}", &d).unwrap_err();
        assert_eq!(
            err.to_string(),
            "The definition of {{a}} is not valid: only a dropdown or a multi-select has options."
        );
    }

    #[test]
    fn a_dropdown_default_must_be_one_of_its_options() {
        let d = defs(json!([{"name": "a", "type": "dropdown", "default": "zz",
            "options": [{"value": "x"}]}]));
        assert!(validate_definitions(Engine::ClickHouse, "{{a}}", &d).is_err());
        let d = defs(json!([{"name": "a", "type": "dropdown", "default": "x",
            "options": [{"value": "x"}]}]));
        assert_eq!(
            validate_definitions(Engine::ClickHouse, "{{a}}", &d),
            Ok(())
        );
    }

    #[test]
    fn the_scanner_refuses_on_save_too() {
        let d = defs(json!([{"name": "a", "type": "text"}]));
        let err = validate_definitions(Engine::ClickHouse, "'{{a}}'", &d).unwrap_err();
        assert!(err.to_string().contains("is inside quotes"), "{err}");
    }

    #[test]
    fn a_definition_set_serialises_with_the_wire_names() {
        let d = defs(json!([{"name": "r", "type": "dateRange"},
            {"name": "m", "type": "multiSelect", "default": ["a"],
             "options": [{"value": "a", "label": "A"}]}]));
        assert_eq!(
            serde_json::to_value(&d).unwrap(),
            json!([{"name": "r", "type": "dateRange"},
                {"name": "m", "type": "multiSelect", "default": ["a"],
                 "options": [{"value": "a", "label": "A"}]}])
        );
        assert!(
            serde_json::from_value::<Vec<QueryParamDef>>(
                json!([{"name": "r", "type": "text", "surprise": 1}])
            )
            .is_err()
        );
    }

    #[test]
    fn a_value_for_a_name_the_sql_does_not_use_is_ignored() {
        let got = run_ok(
            Engine::ClickHouse,
            "SELECT {{a}}",
            json!({"a": "1", "zzz": {"deep": [1]}}),
            json!([]),
        );
        assert_eq!(got, "SELECT '1'");
    }

    #[test]
    fn the_effective_values_report_a_range_as_start_and_end_and_a_list_as_an_array() {
        let d = defs(json!([
            {"name": "period", "type": "dateRange"},
            {"name": "regions", "type": "multiSelect",
             "options": [{"value": "EU"}, {"value": "US"}, {"value": "APAC"}]}
        ]));
        let (_, values) = substitute_with_values(
            Engine::ClickHouse,
            "d BETWEEN {{period.start}} AND {{period.end}} AND r IN ({{regions}})",
            &map(json!({
                "period": {"start": "2026-01-01", "end": "2026-01-31"},
                "regions": ["EU", "US"]
            })),
            &d,
        )
        .unwrap();
        assert_eq!(
            values["period"],
            json!({"start": "2026-01-01", "end": "2026-01-31"})
        );
        assert_eq!(values["regions"], json!(["EU", "US"]));
    }
}
