//! Keep Shotgun's Shot "smart" cut fields consistent after writes.
//!
//! A Shot has head, cut, and tail ranges, each with raw `in`, `out`, and
//! `duration` fields. Writing a raw field stores just that value. Writing a
//! `smart_*` field moves the related values the way the source does: changing
//! an in-point or duration moves the range's out-point and shifts later ranges
//! while keeping their durations, changing an out-point recomputes the range's
//! duration, and the previous range ends one frame before a new in-point.
//! `smart_*` fields always read the same as their raw fields. Writing `None` to
//! a smart field writes `0`. The working duration and two summary strings are
//! derived from the result. These rules were fitted to recorded source writes.

use rusqlite::{Transaction, types::Value as SqlValue};
use serde_json::Value;

use super::read::ReadError;
use crate::schema::{self, Entity};

/// The ordered head, cut, and tail ranges.
const SEGMENTS: [&str; 3] = ["head", "cut", "tail"];
/// The parts of each range in storage order.
const PARTS: [&str; 3] = ["in", "out", "duration"];

/// Raw values of every range: `[segment][part]`.
type State = [[Option<i64>; 3]; 3];

/// Check whether a field name is one of the raw or smart cut fields.
pub(super) fn is_cut_field(name: &str) -> bool {
    parse(name.strip_prefix("smart_").unwrap_or(name)).is_some()
}

/// Check whether a field is a smart cut field whose writes are propagated here.
pub(super) fn is_smart_field(name: &str) -> bool {
    name.strip_prefix("smart_").and_then(parse).is_some()
}

/// Split a raw field name such as `cut_in` into range and part indexes.
fn parse(name: &str) -> Option<(usize, usize)> {
    let (segment, part) = name.split_once('_')?;
    Some((
        SEGMENTS.iter().position(|item| *item == segment)?,
        PARTS.iter().position(|item| *item == part)?,
    ))
}

/// Return the stored column of a Shot field, if the schema has it.
fn column<'a>(entity: &'a Entity, name: &str) -> Option<&'a str> {
    entity
        .fields
        .get(name)
        .and_then(|field| field.storage.scalar_column())
}

/// Read the raw cut values before a write so field order can be replayed exactly.
pub(super) fn snapshot(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<State>, ReadError> {
    let mut state = [[None; 3]; 3];
    for (segment, name) in SEGMENTS.iter().enumerate() {
        for (part, suffix) in PARTS.iter().enumerate() {
            let Some(column) = column(entity, &format!("{name}_{suffix}")) else {
                return Ok(None);
            };
            state[segment][part] = transaction.query_row(
                &format!(
                    "SELECT {} FROM \"Shot\" WHERE id = ?1",
                    schema::quote(column)
                ),
                [id],
                |row| row.get::<_, Option<i64>>(0),
            )?;
        }
    }
    Ok(Some(state))
}

/// Replay the written cut fields in request order and store every derived value.
pub(super) fn apply(
    entity: &Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut state: State,
) -> Result<(), ReadError> {
    for entry in fields {
        let Some(name) = entry.get("field_name").and_then(Value::as_str) else {
            continue;
        };
        let value = entry.get("value").and_then(Value::as_i64);
        if let Some(smart) = name.strip_prefix("smart_")
            && let Some((segment, part)) = parse(smart)
        {
            let value = value.unwrap_or(0);
            match part {
                0 => set_in(&mut state, segment, value),
                1 => set_out(&mut state, segment, value),
                _ => set_duration(&mut state, segment, value),
            }
        } else if let Some((segment, part)) = parse(name) {
            state[segment][part] = value;
        }
    }
    let mut assignments = Vec::new();
    let mut values = Vec::new();
    for (segment, name) in SEGMENTS.iter().enumerate() {
        for (part, suffix) in PARTS.iter().enumerate() {
            let value = state[segment][part].map_or(SqlValue::Null, SqlValue::Integer);
            for field in [format!("{name}_{suffix}"), format!("smart_{name}_{suffix}")] {
                if let Some(column) = column(entity, &field) {
                    assignments.push(format!("{} = ?", schema::quote(column)));
                    values.push(value.clone());
                }
            }
        }
    }
    let (working, cut_summary, duration_summary) = derived(&state);
    for (field, value) in [
        (
            "smart_working_duration",
            working.map_or(SqlValue::Null, SqlValue::Integer),
        ),
        ("smart_cut_summary_display", SqlValue::Text(cut_summary)),
        (
            "smart_duration_summary_display",
            SqlValue::Text(duration_summary),
        ),
    ] {
        if let Some(column) = column(entity, field) {
            assignments.push(format!("{} = ?", schema::quote(column)));
            values.push(value);
        }
    }
    values.push(SqlValue::Integer(id));
    transaction.execute(
        &format!(
            "UPDATE \"Shot\" SET {} WHERE id = ?",
            assignments.join(", ")
        ),
        rusqlite::params_from_iter(values),
    )?;
    Ok(())
}

/// Set a range's in-point, end the previous range just before it, and move the range.
fn set_in(state: &mut State, segment: usize, value: i64) {
    state[segment][0] = Some(value);
    if segment > 0 {
        end_previous(state, segment - 1, value - 1);
    }
    if let Some(duration) = state[segment][2] {
        state[segment][1] = Some(value + duration - 1);
        shift_following(state, segment);
    }
}

/// End an earlier range at a new out-point without moving anything before it.
fn end_previous(state: &mut State, segment: usize, value: i64) {
    state[segment][1] = Some(value);
    if let Some(start) = state[segment][0] {
        state[segment][2] = Some(value - start + 1);
    } else if let Some(duration) = state[segment][2] {
        state[segment][0] = Some(value - duration + 1);
    }
}

/// Set a range's out-point, keep its in-point or duration consistent, and move later ranges.
fn set_out(state: &mut State, segment: usize, value: i64) {
    end_previous(state, segment, value);
    shift_following(state, segment);
}

/// Set a range's duration and, when it has an in-point, move its out-point and later ranges.
fn set_duration(state: &mut State, segment: usize, value: i64) {
    state[segment][2] = Some(value);
    if let Some(start) = state[segment][0] {
        state[segment][1] = Some(start + value - 1);
        shift_following(state, segment);
    }
}

/// Start each later range one frame after the previous range, keeping its duration.
fn shift_following(state: &mut State, segment: usize) {
    for following in segment + 1..SEGMENTS.len() {
        let Some(previous_out) = state[following - 1][1] else {
            return;
        };
        state[following][0] = Some(previous_out + 1);
        let Some(duration) = state[following][2] else {
            return;
        };
        state[following][1] = Some(previous_out + duration);
    }
}

/// Compute the working duration and the cut and duration summary strings.
fn derived(state: &State) -> (Option<i64>, String, String) {
    let working = state
        .iter()
        .flatten()
        .all(Option::is_some)
        .then(|| {
            state[2][1]
                .zip(state[0][0])
                .map(|(end, start)| end - start + 1)
        })
        .flatten();
    if state[1][0].is_none() && state[1][1].is_none() {
        return (working, String::new(), String::new());
    }
    let text = |value: Option<i64>| value.map_or_else(String::new, |value| value.to_string());
    let unknown =
        |value: Option<i64>| value.map_or_else(|| "?".to_owned(), |value| value.to_string());
    (
        working,
        format!(
            "{} <b>[{}-{}]</b> {}",
            text(state[0][0]),
            unknown(state[1][0]),
            unknown(state[1][1]),
            text(state[2][1])
        ),
        format!(
            "({})<b>({})</b>({}) = {}",
            unknown(state[0][2]),
            unknown(state[1][2]),
            unknown(state[2][2]),
            text(working)
        ),
    )
}

#[cfg(test)]
mod tests {
    //! Check recorded source transitions for the smart cut rules.

    use super::*;

    /// Replay a series of smart writes from an empty Shot.
    fn replay(writes: &[(&str, Option<i64>)]) -> State {
        let mut state = [[None; 3]; 3];
        for (name, value) in writes {
            let (segment, part) = parse(name.strip_prefix("smart_").unwrap()).unwrap();
            let value = value.unwrap_or(0);
            match part {
                0 => set_in(&mut state, segment, value),
                1 => set_out(&mut state, segment, value),
                _ => set_duration(&mut state, segment, value),
            }
        }
        state
    }

    /// Match a recorded source create with several smart fields.
    #[test]
    fn create_with_smart_fields() {
        let state = replay(&[
            ("smart_cut_in", Some(10)),
            ("smart_cut_out", Some(20)),
            ("smart_head_in", Some(5)),
            ("smart_tail_out", Some(30)),
        ]);
        assert_eq!(
            state,
            [
                [Some(5), Some(9), None],
                [Some(10), Some(20), Some(11)],
                [Some(21), Some(30), Some(10)]
            ]
        );
        let (working, cut, duration) = derived(&state);
        assert_eq!(working, None);
        assert_eq!(cut, "5 <b>[10-20]</b> 30");
        assert_eq!(duration, "(?)<b>(11)</b>(10) = ");
    }

    /// Shift later ranges when a head duration changes, as recorded from the source.
    #[test]
    fn head_duration_shifts_later_ranges() {
        let mut state = [
            [Some(995), Some(-1), None],
            [Some(0), Some(49), Some(50)],
            [Some(50), Some(1105), Some(1056)],
        ];
        set_duration(&mut state, 0, 3);
        assert_eq!(
            state,
            [
                [Some(995), Some(997), Some(3)],
                [Some(998), Some(1047), Some(50)],
                [Some(1048), Some(2103), Some(1056)]
            ]
        );
        assert_eq!(derived(&state).0, Some(1109));
    }
}
