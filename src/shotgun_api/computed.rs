//! On-read evaluation for Shotgun computed fields (`summary`, `calculated`, and `pivot_column`).
//!
//! Computed fields are metadata-only in cloned SQLite databases and are never
//! materialized as stored columns. Instead, `read` evaluates them dynamically
//! against the current database state so mutations to underlying records are
//! immediately reflected.

use std::collections::BTreeSet;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};
use rusqlite::{Connection, OptionalExtension, params_from_iter, types::Value as SqlValue};
use serde_json::{Map, Value, json};

use crate::schema::{self, CalculatedMetadata, Entity, FieldType, Schema, SummaryMetadata};

use super::read::{
    ReadResult, SqlExpr, archived_project_predicate, compile_filter_value, decode_scalar_value,
    fault, scalar_column,
};

/// Default workday length in hours when the site has no `hours_per_day`,
/// matching the value a new Shotgun site starts with.
pub(super) const DEFAULT_HOURS_PER_DAY: f64 = 8.0;

/// Number of workdays in a standard Shotgun work week for `TO_WEEKS`.
const DAYS_PER_WORK_WEEK: f64 = 5.0;

/// Round a floating-point value to six decimal places to match Shotgun's numeric output.
fn round_six_decimals(value: f64) -> f64 {
    let rounded = (value * 1_000_000.0).round() / 1_000_000.0;
    if rounded == 0.0 { 0.0 } else { rounded }
}

/// Read the site's configured `hours_per_day` preference, falling back to `8.0`.
fn site_hours_per_day(transaction: &Connection) -> ReadResult<f64> {
    let has_table: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='_fake_sg_site_preferences')",
        [],
        |row| row.get(0),
    )?;
    if !has_table {
        return Ok(DEFAULT_HOURS_PER_DAY);
    }
    let hours: Option<f64> = transaction
        .query_row(
            "SELECT value FROM _fake_sg_site_preferences WHERE name = 'hours_per_day'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(hours
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(DEFAULT_HOURS_PER_DAY))
}

/// Replace Shotgun's `parent_entity_token` placeholder with the concrete owner entity reference.
pub(super) fn substitute_parent_entity_token(
    value: &Value,
    owner_type: &str,
    owner_id: i64,
) -> Value {
    match value {
        Value::Object(map) => {
            if map.get("valid").and_then(Value::as_str) == Some("parent_entity_token") {
                return json!({
                    "type": owner_type,
                    "id": owner_id,
                });
            }
            let mut out = Map::with_capacity(map.len());
            for (key, item) in map {
                out.insert(
                    key.clone(),
                    substitute_parent_entity_token(item, owner_type, owner_id),
                );
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_parent_entity_token(item, owner_type, owner_id))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Evaluate a `summary` field (for example, `Shot.open_notes_count`) for one record.
///
/// The summary query is compiled with the same filter engine used by `find`,
/// excluding retired target records, draft Notes, and (unless requested) records
/// in archived projects.
#[allow(
    clippy::too_many_arguments,
    reason = "Summary evaluation needs schema, transaction, owner identity, metadata, clock, and visibility flags"
)]
pub(super) fn evaluate_summary(
    schema: &Schema,
    transaction: &Connection,
    owner_type: &str,
    owner_id: i64,
    summary: &SummaryMetadata,
    clock: &str,
    has_retired_table: bool,
    include_archived_projects: bool,
) -> ReadResult<Value> {
    let Some(mode) = summary.summary_default()? else {
        return Ok(Value::Null);
    };
    if mode == "none" {
        return Ok(Value::Null);
    }
    let Some(query) = summary.query()? else {
        return Ok(Value::Null);
    };
    let Some(target_name) = query.get("entity_type").and_then(Value::as_str) else {
        return Ok(Value::Null);
    };
    let Some(target_entity) = schema.entities.get(target_name) else {
        return Ok(Value::Null);
    };
    let Some(raw_filters) = query.get("filters") else {
        return Ok(Value::Null);
    };

    let substituted = substitute_parent_entity_token(raw_filters, owner_type, owner_id);
    let filter_expr = compile_filter_value(
        schema,
        target_name,
        target_entity,
        &substituted,
        clock,
        has_retired_table,
    )?;

    let retirement = if has_retired_table {
        let mut expr = SqlExpr::raw(
            "NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = ",
        );
        expr.push_param(SqlValue::Text(target_name.to_owned()));
        expr.push_sql(" AND r.entity_id = t.id)");
        expr
    } else {
        SqlExpr::raw("1")
    };
    let archived = archived_project_predicate(
        schema,
        target_name,
        target_entity,
        include_archived_projects,
    )?;

    let mut predicate = SqlExpr::raw("(");
    predicate.push_expr(filter_expr);
    predicate.push_sql(") AND (");
    predicate.push_expr(retirement);
    predicate.push_sql(") AND (");
    predicate.push_expr(archived);
    predicate.push_sql(")");

    if target_name == "Note"
        && let Some(column) = target_entity
            .fields
            .get("publish_status")
            .and_then(|field| field.storage.scalar_column())
    {
        predicate.push_sql(&format!(" AND t.{} IS NOT 'draft'", schema::quote(column)));
    }

    let table = schema::quote(target_name);
    match mode {
        "record_count" => {
            let mut sql = SqlExpr::raw(format!("SELECT COUNT(*) FROM {table} t WHERE "));
            sql.push_expr(predicate);
            let count: i64 =
                transaction.query_row(&sql.sql, params_from_iter(&sql.params), |row| row.get(0))?;
            Ok(json!(count))
        }
        "count" | "sum" | "avg" | "min" | "earliest" | "max" | "latest" => {
            let Some(summary_field) = summary.summary_field()? else {
                return Ok(Value::Null);
            };
            let column = schema::quote(scalar_column(target_entity, summary_field)?);
            let agg = match mode {
                "count" => "COUNT",
                "sum" => "SUM",
                "avg" => "AVG",
                "min" | "earliest" => "MIN",
                "max" | "latest" => "MAX",
                _ => unreachable!(),
            };
            let mut sql = SqlExpr::raw(format!("SELECT {agg}(t.{column}) FROM {table} t WHERE "));
            sql.push_expr(predicate);
            let raw: SqlValue =
                transaction.query_row(&sql.sql, params_from_iter(&sql.params), |row| row.get(0))?;
            match mode {
                "count" => match raw {
                    SqlValue::Integer(count) => Ok(json!(count)),
                    _ => Ok(json!(0)),
                },
                "sum" => match raw {
                    SqlValue::Null => Ok(Value::Null),
                    SqlValue::Integer(value) => Ok(json!(value)),
                    SqlValue::Real(value) if value.is_finite() => {
                        Ok(json!(round_six_decimals(value)))
                    }
                    _ => Ok(Value::Null),
                },
                "avg" => match raw {
                    SqlValue::Null => Ok(Value::Null),
                    SqlValue::Integer(value) => Ok(json!(value as f64)),
                    SqlValue::Real(value) if value.is_finite() => {
                        Ok(json!(round_six_decimals(value)))
                    }
                    _ => Ok(Value::Null),
                },
                "min" | "earliest" | "max" | "latest" => {
                    let data_type = if summary_field == "id" {
                        None
                    } else {
                        target_entity
                            .fields
                            .get(summary_field)
                            .map(|field| &field.data_type)
                    };
                    let prefs = crate::preferences::SitePreferences::load(transaction)?;
                    decode_scalar_value(schema, transaction, summary_field, data_type, raw, &prefs)
                }
                _ => unreachable!(),
            }
        }
        _ => Ok(Value::Null),
    }
}

/// Evaluate a `calculated` field (for example, `Task.workload`) for one record.
///
/// Formulas are parsed and evaluated dynamically against the record's current
/// field values. Invalid formulas, type mismatches, or division by zero return
/// `Value::Null`, matching Shotgun's API behavior.
#[allow(
    clippy::too_many_arguments,
    reason = "Calculated field evaluation needs schema, transaction, record identity, metadata, clock, and visibility flags"
)]
pub(super) fn evaluate_calculated(
    schema: &Schema,
    transaction: &Connection,
    entity_name: &str,
    entity: &Entity,
    record_id: i64,
    field_name: &str,
    calculated: &CalculatedMetadata,
    clock: &str,
    has_retired_table: bool,
    include_archived_projects: bool,
) -> ReadResult<Value> {
    let mut visiting = BTreeSet::new();
    visiting.insert(field_name.to_owned());
    let hours_per_day = site_hours_per_day(transaction)?;
    let mut context = CalcContext {
        schema,
        transaction,
        entity_name,
        entity,
        record_id,
        clock,
        hours_per_day,
        has_retired_table,
        include_archived_projects,
        visiting,
    };
    let Some(formula) = calculated.function()? else {
        return Ok(Value::Null);
    };
    let value = match parse_formula(formula) {
        Some(expr) => context.eval(&expr)?,
        None => CalcValue::Null(NullKind::Any),
    };
    Ok(value.into_json())
}

/// Type hint attached to a `Null` value so typed operations behave like Shotgun.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NullKind {
    Any,
    Number,
    Duration,
    Text,
    Bool,
    Date,
    DateTime,
}

/// Strongly-typed runtime value used by Shotgun's calculated-field evaluator.
#[derive(Clone, Debug, PartialEq)]
enum CalcValue {
    /// A database `NULL` value that retains its column type for arithmetic coercion.
    Null(NullKind),
    /// An undefined/error value (such as division by zero) that propagates as `None`.
    Undefined,
    Number(f64),
    Duration(i64),
    Text(String),
    Bool(bool),
    Date(NaiveDate),
    DateTime(NaiveDateTime),
}

impl CalcValue {
    /// Convert a calculated result into the JSON value returned by Shotgun's API.
    fn into_json(self) -> Value {
        match self {
            Self::Null(_) | Self::Undefined => Value::Null,
            Self::Duration(minutes) => json!(minutes),
            Self::Number(value) if value.is_finite() => json!(round_six_decimals(value)),
            Self::Number(_) => Value::Null,
            Self::Text(value) => Value::String(value),
            Self::Bool(value) => Value::Bool(value),
            Self::Date(date) => Value::String(date.format("%Y-%m-%d").to_string()),
            Self::DateTime(dt) => Value::String(dt.format("%Y-%m-%d %H:%M:%S UTC").to_string()),
        }
    }

    /// Return whether this value is `Null`, `Undefined`, or an empty string for `IS_EMPTY`.
    fn is_empty(&self) -> bool {
        match self {
            Self::Null(_) | Self::Undefined => true,
            Self::Text(text) => text.is_empty(),
            _ => false,
        }
    }

    /// Coerce a numeric value or numeric/untyped null to `f64` for arithmetic.
    fn as_number_or_zero(&self) -> Option<f64> {
        match self {
            Self::Number(value) => Some(*value),
            Self::Null(NullKind::Number | NullKind::Any) => Some(0.0),
            _ => None,
        }
    }

    /// Coerce a duration value or duration/untyped null to minutes for duration arithmetic.
    fn as_duration_or_zero(&self) -> Option<i64> {
        match self {
            Self::Duration(minutes) => Some(*minutes),
            Self::Null(NullKind::Duration) => Some(0),
            _ => None,
        }
    }

    /// Return true when this value has duration type (even if null).
    fn is_duration_typed(&self) -> bool {
        matches!(self, Self::Duration(_) | Self::Null(NullKind::Duration))
    }

    /// Return true when this value has numeric type (or untyped null).
    fn is_number_typed(&self) -> bool {
        matches!(
            self,
            Self::Number(_) | Self::Null(NullKind::Number | NullKind::Any)
        )
    }
}

/// Tokens produced by lexing a Shotgun calculated-field formula.
#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    String(String),
    Field(String),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    LParen,
    RParen,
    Comma,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Lex a Shotgun calculated-field formula into tokens.
fn tokenize(input: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = bytes[i] as char;
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            '-' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            '*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '/' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1;
            }
            '=' => {
                // Shotgun uses `=`, not `==`.
                if bytes.get(i + 1) == Some(&b'=') {
                    return None;
                }
                tokens.push(Token::Eq);
                i += 1;
            }
            '<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token::Le);
                    i += 2;
                } else if bytes.get(i + 1) == Some(&b'>') {
                    tokens.push(Token::Ne);
                    i += 2;
                } else {
                    tokens.push(Token::Lt);
                    i += 1;
                }
            }
            '>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token::Ge);
                    i += 2;
                } else {
                    tokens.push(Token::Gt);
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                let mut text = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let rest = &input[i..];
                    let c = rest.chars().next()?;
                    i += c.len_utf8();
                    if c == '\\' {
                        let next_rest = &input[i..];
                        let escaped = next_rest.chars().next()?;
                        i += escaped.len_utf8();
                        match escaped {
                            'n' => text.push('\n'),
                            'r' => text.push('\r'),
                            't' => text.push('\t'),
                            '"' => text.push('"'),
                            '\\' => text.push('\\'),
                            other => text.push(other),
                        }
                    } else if c == '"' {
                        closed = true;
                        break;
                    } else {
                        text.push(c);
                    }
                }
                if !closed {
                    return None;
                }
                tokens.push(Token::String(text));
            }
            '{' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'}' {
                    i += 1;
                }
                if i >= bytes.len() {
                    return None;
                }
                let name = input[start..i].trim();
                if name.is_empty() {
                    return None;
                }
                tokens.push(Token::Field(name.to_owned()));
                i += 1;
            }
            '0'..='9' | '.' => {
                let start = i;
                let mut saw_dot = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    if b.is_ascii_digit() {
                        i += 1;
                    } else if b == b'.' && !saw_dot {
                        saw_dot = true;
                        i += 1;
                    } else {
                        break;
                    }
                }
                let number: f64 = input[start..i].parse().ok()?;
                tokens.push(Token::Number(number));
            }
            'a'..='z' | 'A'..='Z' | '_' => {
                let start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                tokens.push(Token::Ident(input[start..i].to_owned()));
            }
            _ => return None,
        }
    }
    Some(tokens)
}

/// Binary operators supported by Shotgun calculated formulas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

/// Parsed expression tree for a Shotgun calculated-field formula.
#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Number(f64),
    String(String),
    Bool(bool),
    Field(String),
    Neg(Box<Expr>),
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
    },
}

/// Recursive-descent parser for Shotgun calculated-field formulas.
struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    /// Peek at the next unconsumed token.
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    /// Consume and return the next token.
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos).cloned();
        if token.is_some() {
            self.pos += 1;
        }
        token
    }

    /// Parse a comparison expression (`=`, `<>`, `<`, `<=`, `>`, `>=`).
    fn parse_comparison(&mut self) -> Option<Expr> {
        let mut left = self.parse_additive()?;
        while let Some(op) = match self.peek() {
            Some(Token::Eq) => Some(BinOp::Eq),
            Some(Token::Ne) => Some(BinOp::Ne),
            Some(Token::Lt) => Some(BinOp::Lt),
            Some(Token::Le) => Some(BinOp::Le),
            Some(Token::Gt) => Some(BinOp::Gt),
            Some(Token::Ge) => Some(BinOp::Ge),
            _ => None,
        } {
            self.next();
            let right = self.parse_additive()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }

    /// Parse an additive expression (`+`, `-`).
    fn parse_additive(&mut self) -> Option<Expr> {
        let mut left = self.parse_multiplicative()?;
        while let Some(op) = match self.peek() {
            Some(Token::Plus) => Some(BinOp::Add),
            Some(Token::Minus) => Some(BinOp::Sub),
            _ => None,
        } {
            self.next();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }

    /// Parse a multiplicative expression (`*`, `/`).
    fn parse_multiplicative(&mut self) -> Option<Expr> {
        let mut left = self.parse_unary()?;
        while let Some(op) = match self.peek() {
            Some(Token::Star) => Some(BinOp::Mul),
            Some(Token::Slash) => Some(BinOp::Div),
            _ => None,
        } {
            self.next();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Some(left)
    }

    /// Parse a unary prefix expression (`-expr`, `+expr`).
    fn parse_unary(&mut self) -> Option<Expr> {
        match self.peek() {
            Some(Token::Minus) => {
                self.next();
                Some(Expr::Neg(Box::new(self.parse_unary()?)))
            }
            Some(Token::Plus) => {
                self.next();
                self.parse_unary()
            }
            _ => self.parse_primary(),
        }
    }

    /// Parse a primary literal, field reference, function call, or parenthesized group.
    fn parse_primary(&mut self) -> Option<Expr> {
        match self.next()? {
            Token::Number(value) => Some(Expr::Number(value)),
            Token::String(value) => Some(Expr::String(value)),
            Token::Field(name) => Some(Expr::Field(name)),
            Token::Ident(ident) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.next();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Token::RParen)) {
                        loop {
                            args.push(self.parse_comparison()?);
                            if matches!(self.peek(), Some(Token::Comma)) {
                                self.next();
                            } else {
                                break;
                            }
                        }
                    }
                    if !matches!(self.next(), Some(Token::RParen)) {
                        return None;
                    }
                    Some(Expr::Call {
                        name: ident.to_ascii_uppercase(),
                        args,
                    })
                } else if ident.eq_ignore_ascii_case("true") {
                    Some(Expr::Bool(true))
                } else if ident.eq_ignore_ascii_case("false") {
                    Some(Expr::Bool(false))
                } else {
                    None
                }
            }
            Token::LParen => {
                let expr = self.parse_comparison()?;
                if !matches!(self.next(), Some(Token::RParen)) {
                    return None;
                }
                Some(expr)
            }
            _ => None,
        }
    }
}

/// Parse a formula string into an AST, returning `None` if the syntax is invalid.
fn parse_formula(input: &str) -> Option<Expr> {
    let tokens = tokenize(input)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = Parser { tokens, pos: 0 };
    let expr = parser.parse_comparison()?;
    if parser.pos != parser.tokens.len() {
        return None;
    }
    Some(expr)
}

/// Execution context for evaluating a calculated-field expression on one record.
struct CalcContext<'a> {
    schema: &'a Schema,
    transaction: &'a Connection,
    entity_name: &'a str,
    entity: &'a Entity,
    record_id: i64,
    clock: &'a str,
    hours_per_day: f64,
    has_retired_table: bool,
    include_archived_projects: bool,
    visiting: BTreeSet<String>,
}

impl<'a> CalcContext<'a> {
    /// Load one referenced field from the current record as a typed `CalcValue`.
    fn load_field(&mut self, name: &str) -> ReadResult<CalcValue> {
        if name.contains('.') {
            return Ok(CalcValue::Null(NullKind::Any));
        }
        if name == "id" {
            return Ok(CalcValue::Number(self.record_id as f64));
        }
        let Some(target_field) = self.entity.fields.get(name) else {
            return Ok(CalcValue::Null(NullKind::Any));
        };
        match &target_field.data_type {
            FieldType::Calculated(metadata) => {
                if !self.visiting.insert(name.to_owned()) {
                    return Ok(CalcValue::Null(NullKind::Any));
                }
                let result = match metadata.function()? {
                    Some(formula) => match parse_formula(formula) {
                        Some(expr) => self.eval(&expr)?,
                        None => CalcValue::Null(NullKind::Any),
                    },
                    None => CalcValue::Null(NullKind::Any),
                };
                self.visiting.remove(name);
                Ok(result)
            }
            FieldType::Summary(metadata) => {
                let value = evaluate_summary(
                    self.schema,
                    self.transaction,
                    self.entity_name,
                    self.record_id,
                    metadata,
                    self.clock,
                    self.has_retired_table,
                    self.include_archived_projects,
                )?;
                Ok(json_to_calc_value(value, &target_field.data_type))
            }
            FieldType::PivotColumn(_) => Ok(CalcValue::Null(NullKind::Any)),
            _ => {
                let Some(column) = target_field.storage.scalar_column() else {
                    return Ok(CalcValue::Null(NullKind::Any));
                };
                let sql = format!(
                    "SELECT {} FROM {} WHERE id = ?1",
                    schema::quote(column),
                    schema::quote(self.entity_name)
                );
                let raw: Option<SqlValue> = self
                    .transaction
                    .query_row(&sql, [self.record_id], |row| row.get(0))
                    .optional()?;
                let raw = raw.unwrap_or(SqlValue::Null);
                Ok(sql_to_calc_value(raw, &target_field.data_type))
            }
        }
    }

    /// Evaluate a parsed expression AST to a typed `CalcValue`.
    fn eval(&mut self, expr: &Expr) -> ReadResult<CalcValue> {
        match expr {
            Expr::Number(value) => Ok(CalcValue::Number(*value)),
            Expr::String(value) => Ok(CalcValue::Text(value.clone())),
            Expr::Bool(value) => Ok(CalcValue::Bool(*value)),
            Expr::Field(name) => self.load_field(name),
            Expr::Neg(inner) => match self.eval(inner)? {
                CalcValue::Number(value) => Ok(CalcValue::Number(-value)),
                CalcValue::Null(NullKind::Number | NullKind::Any) => Ok(CalcValue::Number(0.0)),
                _ => Ok(CalcValue::Null(NullKind::Any)),
            },
            Expr::Binary { op, left, right } => {
                let left = self.eval(left)?;
                let right = self.eval(right)?;
                Ok(eval_binary(*op, left, right))
            }
            Expr::Call { name, args } => self.eval_call(name, args),
        }
    }

    /// Evaluate a built-in Shotgun calculated-field function call.
    fn eval_call(&mut self, name: &str, args: &[Expr]) -> ReadResult<CalcValue> {
        let mins_per_day = self.hours_per_day * 60.0;
        match name {
            "IF" => {
                let [cond, then_expr, else_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Any));
                };
                match self.eval(cond)? {
                    CalcValue::Bool(true) => self.eval(then_expr),
                    CalcValue::Bool(false) | CalcValue::Null(_) => self.eval(else_expr),
                    _ => Ok(CalcValue::Null(NullKind::Any)),
                }
            }
            "AND" => {
                if args.is_empty() {
                    return Ok(CalcValue::Null(NullKind::Bool));
                }
                for arg in args {
                    match self.eval(arg)? {
                        CalcValue::Bool(true) => {}
                        CalcValue::Bool(false) | CalcValue::Null(_) => {
                            return Ok(CalcValue::Bool(false));
                        }
                        _ => return Ok(CalcValue::Null(NullKind::Bool)),
                    }
                }
                Ok(CalcValue::Bool(true))
            }
            "OR" => {
                if args.is_empty() {
                    return Ok(CalcValue::Null(NullKind::Bool));
                }
                for arg in args {
                    match self.eval(arg)? {
                        CalcValue::Bool(true) => return Ok(CalcValue::Bool(true)),
                        CalcValue::Bool(false) | CalcValue::Null(_) => {}
                        _ => return Ok(CalcValue::Null(NullKind::Bool)),
                    }
                }
                Ok(CalcValue::Bool(false))
            }
            "NOT" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Bool));
                };
                match self.eval(arg)? {
                    CalcValue::Bool(value) => Ok(CalcValue::Bool(!value)),
                    CalcValue::Null(_) => Ok(CalcValue::Bool(true)),
                    _ => Ok(CalcValue::Null(NullKind::Bool)),
                }
            }
            "IS_EMPTY" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Bool));
                };
                Ok(CalcValue::Bool(self.eval(arg)?.is_empty()))
            }
            "TO_WEEKS" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Duration(mins) => Ok(CalcValue::Number(
                        mins as f64 / (mins_per_day * DAYS_PER_WORK_WEEK),
                    )),
                    CalcValue::Null(NullKind::Duration | NullKind::Any) => {
                        Ok(CalcValue::Null(NullKind::Number))
                    }
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "TO_DAYS" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Duration(mins) => Ok(CalcValue::Number(mins as f64 / mins_per_day)),
                    CalcValue::Null(NullKind::Duration | NullKind::Any) => {
                        Ok(CalcValue::Null(NullKind::Number))
                    }
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "TO_HOURS" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Duration(mins) => Ok(CalcValue::Number(mins as f64 / 60.0)),
                    CalcValue::Null(NullKind::Duration | NullKind::Any) => {
                        Ok(CalcValue::Null(NullKind::Number))
                    }
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "TO_MINUTES" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Duration(mins) => Ok(CalcValue::Number(mins as f64)),
                    CalcValue::Null(NullKind::Duration | NullKind::Any) => {
                        Ok(CalcValue::Null(NullKind::Number))
                    }
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "TO_SECONDS" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Duration(mins) => Ok(CalcValue::Number(mins as f64 * 60.0)),
                    CalcValue::Null(NullKind::Duration | NullKind::Any) => {
                        Ok(CalcValue::Null(NullKind::Number))
                    }
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "TO_DURATION" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Duration));
                };
                match self.eval(arg)?.as_number_or_zero() {
                    Some(days) => Ok(CalcValue::Duration((days * mins_per_day).round() as i64)),
                    None => Ok(CalcValue::Null(NullKind::Duration)),
                }
            }
            "CEILING" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)?.as_number_or_zero() {
                    Some(value) => Ok(CalcValue::Number(value.ceil())),
                    None => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "FLOOR" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)?.as_number_or_zero() {
                    Some(value) => Ok(CalcValue::Number(value.floor())),
                    None => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "MOD" => {
                let [left, right] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                let (Some(a), Some(b)) = (
                    self.eval(left)?.as_number_or_zero(),
                    self.eval(right)?.as_number_or_zero(),
                ) else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                if b == 0.0 {
                    Ok(CalcValue::Undefined)
                } else {
                    Ok(CalcValue::Number(a % b))
                }
            }
            "FIXED" => {
                let [num_expr, dec_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let (Some(value), Some(decimals)) = (
                    self.eval(num_expr)?.as_number_or_zero(),
                    self.eval(dec_expr)?.as_number_or_zero(),
                ) else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let precision = decimals.trunc().max(0.0) as usize;
                Ok(CalcValue::Text(format_fixed(value, precision)))
            }
            "CONCAT" => {
                if args.is_empty() {
                    return Ok(CalcValue::Null(NullKind::Text));
                }
                let mut out = String::new();
                for arg in args {
                    match self.eval(arg)? {
                        CalcValue::Text(text) => out.push_str(&text),
                        CalcValue::Null(NullKind::Text | NullKind::Any) => {}
                        _ => return Ok(CalcValue::Null(NullKind::Text)),
                    }
                }
                Ok(CalcValue::Text(out))
            }
            "UPPER" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                match self.eval(arg)? {
                    CalcValue::Text(text) => Ok(CalcValue::Text(text.to_uppercase())),
                    _ => Ok(CalcValue::Null(NullKind::Text)),
                }
            }
            "LOWER" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                match self.eval(arg)? {
                    CalcValue::Text(text) => Ok(CalcValue::Text(text.to_lowercase())),
                    _ => Ok(CalcValue::Null(NullKind::Text)),
                }
            }
            "LEN" => {
                let [arg] = args else {
                    return Ok(CalcValue::Null(NullKind::Number));
                };
                match self.eval(arg)? {
                    CalcValue::Text(text) => Ok(CalcValue::Number(text.chars().count() as f64)),
                    CalcValue::Null(NullKind::Text | NullKind::Any) => Ok(CalcValue::Number(0.0)),
                    _ => Ok(CalcValue::Null(NullKind::Number)),
                }
            }
            "LEFT" => {
                let [text_expr, count_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let CalcValue::Text(text) = self.eval(text_expr)? else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let Some(count) = self.eval(count_expr)?.as_number_or_zero() else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let take = count.trunc().max(0.0) as usize;
                Ok(CalcValue::Text(text.chars().take(take).collect()))
            }
            "RIGHT" => {
                let [text_expr, count_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let CalcValue::Text(text) = self.eval(text_expr)? else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let Some(count) = self.eval(count_expr)?.as_number_or_zero() else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let take = count.trunc().max(0.0) as usize;
                let chars: Vec<char> = text.chars().collect();
                let start = chars.len().saturating_sub(take);
                Ok(CalcValue::Text(chars[start..].iter().collect()))
            }
            "MID" => {
                let [text_expr, start_expr, len_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let CalcValue::Text(text) = self.eval(text_expr)? else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let (Some(start), Some(len)) = (
                    self.eval(start_expr)?.as_number_or_zero(),
                    self.eval(len_expr)?.as_number_or_zero(),
                ) else {
                    return Ok(CalcValue::Null(NullKind::Text));
                };
                let start_idx = (start.trunc() as isize - 1).max(0) as usize;
                let take = len.trunc().max(0.0) as usize;
                Ok(CalcValue::Text(
                    text.chars().skip(start_idx).take(take).collect(),
                ))
            }
            "TODAY" => {
                if !args.is_empty() {
                    return Ok(CalcValue::Null(NullKind::Date));
                }
                let date = parse_clock_datetime(self.clock)
                    .map(|dt| dt.date())
                    .ok_or_else(|| fault("Invalid database clock"))?;
                Ok(CalcValue::Date(date))
            }
            "NOW" => {
                if !args.is_empty() {
                    return Ok(CalcValue::Null(NullKind::DateTime));
                }
                let dt = parse_clock_datetime(self.clock)
                    .ok_or_else(|| fault("Invalid database clock"))?;
                Ok(CalcValue::DateTime(dt))
            }
            "NETWORKDAYS" => {
                let [start_expr, end_expr] = args else {
                    return Ok(CalcValue::Null(NullKind::Duration));
                };
                let (CalcValue::Date(start), CalcValue::Date(end)) =
                    (self.eval(start_expr)?, self.eval(end_expr)?)
                else {
                    return Ok(CalcValue::Duration(0));
                };
                let days = count_weekdays(start, end);
                Ok(CalcValue::Duration(
                    (days as f64 * mins_per_day).round() as i64
                ))
            }
            _ => Ok(CalcValue::Undefined),
        }
    }
}

/// Evaluate a binary operator with Shotgun's strong type rules and null coercions.
fn eval_binary(op: BinOp, left: CalcValue, right: CalcValue) -> CalcValue {
    match op {
        BinOp::Add => {
            if left.is_duration_typed() && right.is_duration_typed() {
                let (Some(a), Some(b)) = (left.as_duration_or_zero(), right.as_duration_or_zero())
                else {
                    return CalcValue::Null(NullKind::Duration);
                };
                return CalcValue::Duration(a.saturating_add(b));
            }
            if let (CalcValue::Date(date), Some(days)) = (&left, right.as_number_or_zero()) {
                return date
                    .checked_add_signed(Duration::days(days.trunc() as i64))
                    .map_or(CalcValue::Null(NullKind::Date), CalcValue::Date);
            }
            if left.is_number_typed() && right.is_number_typed() {
                let (Some(a), Some(b)) = (left.as_number_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Null(NullKind::Number);
                };
                return CalcValue::Number(a + b);
            }
            CalcValue::Null(NullKind::Any)
        }
        BinOp::Sub => {
            if left.is_duration_typed() && right.is_duration_typed() {
                let (Some(a), Some(b)) = (left.as_duration_or_zero(), right.as_duration_or_zero())
                else {
                    return CalcValue::Null(NullKind::Duration);
                };
                return CalcValue::Duration(a.saturating_sub(b));
            }
            if let (CalcValue::Date(end), CalcValue::Date(start)) = (&left, &right) {
                return CalcValue::Number((*end - *start).num_days() as f64);
            }
            if let (CalcValue::Date(date), Some(days)) = (&left, right.as_number_or_zero()) {
                return date
                    .checked_sub_signed(Duration::days(days.trunc() as i64))
                    .map_or(CalcValue::Null(NullKind::Date), CalcValue::Date);
            }
            if left.is_number_typed() && right.is_number_typed() {
                let (Some(a), Some(b)) = (left.as_number_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Null(NullKind::Number);
                };
                return CalcValue::Number(a - b);
            }
            CalcValue::Null(NullKind::Any)
        }
        BinOp::Mul => {
            if left.is_duration_typed() && right.is_number_typed() {
                let (Some(d), Some(n)) = (left.as_duration_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Null(NullKind::Duration);
                };
                return CalcValue::Duration((d as f64 * n).trunc() as i64);
            }
            if left.is_number_typed() && right.is_duration_typed() {
                let (Some(n), Some(d)) = (left.as_number_or_zero(), right.as_duration_or_zero())
                else {
                    return CalcValue::Null(NullKind::Duration);
                };
                return CalcValue::Duration((n * d as f64).trunc() as i64);
            }
            if left.is_number_typed() && right.is_number_typed() {
                let (Some(a), Some(b)) = (left.as_number_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Null(NullKind::Number);
                };
                return CalcValue::Number(a * b);
            }
            CalcValue::Null(NullKind::Any)
        }
        BinOp::Div => {
            if left.is_duration_typed() && right.is_number_typed() {
                let (Some(d), Some(n)) = (left.as_duration_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Undefined;
                };
                if n == 0.0 {
                    return CalcValue::Undefined;
                }
                return CalcValue::Duration((d as f64 / n).trunc() as i64);
            }
            if left.is_number_typed() && right.is_number_typed() {
                let (Some(a), Some(b)) = (left.as_number_or_zero(), right.as_number_or_zero())
                else {
                    return CalcValue::Undefined;
                };
                if b == 0.0 {
                    return CalcValue::Undefined;
                }
                return CalcValue::Number(a / b);
            }
            CalcValue::Undefined
        }
        BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            eval_comparison(op, left, right)
        }
    }
}

/// Evaluate a comparison operator between two values of compatible types.
fn eval_comparison(op: BinOp, left: CalcValue, right: CalcValue) -> CalcValue {
    let ordering = match (&left, &right) {
        (CalcValue::Number(a), CalcValue::Number(b)) => a.partial_cmp(b),
        (CalcValue::Duration(a), CalcValue::Duration(b)) => Some(a.cmp(b)),
        (CalcValue::Text(a), CalcValue::Text(b)) => Some(a.cmp(b)),
        (CalcValue::Bool(a), CalcValue::Bool(b)) => Some(a.cmp(b)),
        (CalcValue::Date(a), CalcValue::Date(b)) => Some(a.cmp(b)),
        (CalcValue::DateTime(a), CalcValue::DateTime(b)) => Some(a.cmp(b)),
        _ => {
            if matches!(op, BinOp::Eq | BinOp::Ne) {
                let both_null =
                    matches!(left, CalcValue::Null(_)) && matches!(right, CalcValue::Null(_));
                return CalcValue::Bool(if op == BinOp::Eq {
                    both_null
                } else {
                    !both_null
                });
            }
            return CalcValue::Null(NullKind::Bool);
        }
    };
    let Some(ord) = ordering else {
        return CalcValue::Null(NullKind::Bool);
    };
    let matched = match op {
        BinOp::Eq => ord.is_eq(),
        BinOp::Ne => ord.is_ne(),
        BinOp::Lt => ord.is_lt(),
        BinOp::Le => ord.is_le(),
        BinOp::Gt => ord.is_gt(),
        BinOp::Ge => ord.is_ge(),
        _ => unreachable!(),
    };
    CalcValue::Bool(matched)
}

/// Convert a SQLite column value and its schema `FieldType` into a typed `CalcValue`.
fn sql_to_calc_value(value: SqlValue, data_type: &FieldType) -> CalcValue {
    match (data_type, value) {
        (FieldType::Duration(_), SqlValue::Null) => CalcValue::Null(NullKind::Duration),
        (FieldType::Duration(_), SqlValue::Integer(mins)) => CalcValue::Duration(mins),
        (
            FieldType::Number(_)
            | FieldType::Float(_)
            | FieldType::Currency(_)
            | FieldType::Percent(_),
            SqlValue::Null,
        ) => CalcValue::Null(NullKind::Number),
        (
            FieldType::Number(_)
            | FieldType::Float(_)
            | FieldType::Currency(_)
            | FieldType::Percent(_),
            SqlValue::Integer(n),
        ) => CalcValue::Number(n as f64),
        (
            FieldType::Number(_)
            | FieldType::Float(_)
            | FieldType::Currency(_)
            | FieldType::Percent(_),
            SqlValue::Real(r),
        ) => CalcValue::Number(r),
        (FieldType::Checkbox(_), SqlValue::Null) => CalcValue::Null(NullKind::Bool),
        (FieldType::Checkbox(_), SqlValue::Integer(n)) => CalcValue::Bool(n != 0),
        (FieldType::Text(_), SqlValue::Null) => CalcValue::Null(NullKind::Text),
        (FieldType::Text(_), SqlValue::Text(text)) => CalcValue::Text(text),
        (FieldType::Date(_), SqlValue::Null) => CalcValue::Null(NullKind::Date),
        (FieldType::Date(_), SqlValue::Text(text)) => NaiveDate::parse_from_str(&text, "%Y-%m-%d")
            .map_or(CalcValue::Null(NullKind::Date), CalcValue::Date),
        (FieldType::DateTime(_), SqlValue::Null) => CalcValue::Null(NullKind::DateTime),
        (FieldType::DateTime(_), SqlValue::Text(text)) => {
            parse_datetime(&text).map_or(CalcValue::Null(NullKind::DateTime), CalcValue::DateTime)
        }
        _ => CalcValue::Null(NullKind::Any),
    }
}

/// Convert a JSON value (for example from a `summary` field) into a `CalcValue`.
fn json_to_calc_value(value: Value, data_type: &FieldType) -> CalcValue {
    match value {
        Value::Null => CalcValue::Null(NullKind::Any),
        Value::Bool(flag) => CalcValue::Bool(flag),
        Value::Number(number) => {
            if matches!(data_type, FieldType::Duration(_))
                && let Some(mins) = number.as_i64()
            {
                return CalcValue::Duration(mins);
            }
            number
                .as_f64()
                .map_or(CalcValue::Null(NullKind::Number), CalcValue::Number)
        }
        Value::String(text) => CalcValue::Text(text),
        _ => CalcValue::Null(NullKind::Any),
    }
}

/// Parse SQLite's `datetime('now')` string (`YYYY-MM-DD HH:MM:SS`) into a `NaiveDateTime`.
fn parse_clock_datetime(clock: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(clock, "%Y-%m-%d %H:%M:%S").ok()
}

/// Parse stored ISO-8601 / UTC datetime strings into a `NaiveDateTime`.
fn parse_datetime(raw: &str) -> Option<NaiveDateTime> {
    let trimmed = raw
        .trim_end_matches(" UTC")
        .trim_end_matches('Z')
        .replace('T', " ");
    NaiveDateTime::parse_from_str(&trimmed, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(&trimmed, "%Y-%m-%d %H:%M:%S%.f"))
        .ok()
}

/// Format a number with thousands commas and a fixed decimal precision for `FIXED(x, decimals)`.
fn format_fixed(value: f64, precision: usize) -> String {
    let formatted = format!("{value:.precision$}");
    let (sign, rest) = match formatted.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", formatted.as_str()),
    };
    let (int_part, frac_part) = match rest.split_once('.') {
        Some((int_part, frac_part)) => (int_part, Some(frac_part)),
        None => (rest, None),
    };
    let mut with_commas = String::with_capacity(int_part.len() + int_part.len() / 3);
    for (idx, ch) in int_part.chars().enumerate() {
        if idx > 0 && (int_part.len() - idx).is_multiple_of(3) {
            with_commas.push(',');
        }
        with_commas.push(ch);
    }
    match frac_part {
        Some(frac) => format!("{sign}{with_commas}.{frac}"),
        None => format!("{sign}{with_commas}"),
    }
}

/// Count inclusive Monday–Friday weekdays between two dates (signed if `start > end`).
fn count_weekdays(start: NaiveDate, end: NaiveDate) -> i64 {
    let (from, to, sign) = if start <= end {
        (start, end, 1i64)
    } else {
        (end, start, -1i64)
    };
    let mut count = 0i64;
    let mut day = from;
    while day <= to {
        if !matches!(day.weekday(), Weekday::Sat | Weekday::Sun) {
            count += 1;
        }
        let Some(next) = day.succ_opt() else {
            break;
        };
        day = next;
    }
    count * sign
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verify formula parsing and formatting helpers against observed Shotgun results.
    #[test]
    fn fixed_formatting_adds_commas_and_rounds() {
        assert_eq!(format_fixed(1234.567, 2), "1,234.57");
        assert_eq!(format_fixed(1234.567, 0), "1,235");
        assert_eq!(format_fixed(-1234567.8, 2), "-1,234,567.80");
        assert_eq!(format_fixed(12.3456, 2), "12.35");
    }

    /// Verify weekday counting matches Shotgun's `NETWORKDAYS` inclusive range.
    #[test]
    fn weekday_counting_matches_networkdays() {
        let start = NaiveDate::from_ymd_opt(2016, 1, 3).unwrap();
        let end = NaiveDate::from_ymd_opt(2016, 1, 7).unwrap();
        assert_eq!(count_weekdays(start, end), 4);
    }

    /// Verify Shotgun's formula parser accepts `=` and `<>` and rejects `==`.
    #[test]
    fn formula_parser_respects_shotgun_operators() {
        assert!(parse_formula("to_days({workload})/ceiling(to_days({duration}))").is_some());
        assert!(parse_formula("IF(1 = 1, \"yes\", \"no\")").is_some());
        assert!(parse_formula("IF(1 <> 2, 1, 0)").is_some());
        assert!(parse_formula("IF(1 == 1, 1, 0)").is_none());
    }
}
