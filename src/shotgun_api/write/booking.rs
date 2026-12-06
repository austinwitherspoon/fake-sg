//! Validate and synchronize Booking and Contract writes: date ranges, overlaps, and the
//! user-project links they imply.

use rusqlite::{OptionalExtension, Transaction};
use serde_json::{Value, json};

use super::fault;
use super::links::update_multi;
use crate::shotgun_api::read::ReadError;
use crate::{
    preferences::SitePreferences,
    schema::{self, Schema},
};

/// Read a `Booking` record's `(HumanUser id, Project id)` pair if both are set.
pub(super) fn booking_user_project(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<Option<(i64, i64)>, ReadError> {
    let Some((user_type_col, user_id_col)) = entity
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let Some((proj_type_col, proj_id_col)) = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
    else {
        return Ok(None);
    };
    let pair: Option<(i64, i64)> = transaction
        .query_row(
            &format!(
                "SELECT {}, {}, {}, {} FROM \"Booking\" WHERE id = ?1",
                schema::quote(user_type_col),
                schema::quote(user_id_col),
                schema::quote(proj_type_col),
                schema::quote(proj_id_col),
            ),
            [id],
            |row| {
                let ut: Option<String> = row.get(0)?;
                let uid: Option<i64> = row.get(1)?;
                let pt: Option<String> = row.get(2)?;
                let pid: Option<i64> = row.get(3)?;
                Ok(match (ut.as_deref(), uid, pt.as_deref(), pid) {
                    (Some("HumanUser"), Some(uid), Some("Project"), Some(pid)) => Some((uid, pid)),
                    _ => None,
                })
            },
        )
        .optional()?
        .flatten();
    Ok(pair)
}

/// Synchronize `HumanUser.projects` when a `Booking` is created or its user/project
/// changes while `bookings_link_people_to_projects` is enabled.
pub(super) fn sync_booking_user_project(
    schema: &Schema,
    transaction: &Transaction<'_>,
    old_pair: Option<(i64, i64)>,
    new_pair: Option<(i64, i64)>,
) -> Result<(), ReadError> {
    let Some(human_user) = schema.entities.get("HumanUser") else {
        return Ok(());
    };
    let Some(projects_field) = human_user.fields.get("projects") else {
        return Ok(());
    };
    if crate::shotgun_api::read::multi_route(schema, "HumanUser", "projects", projects_field)
        .is_err()
    {
        return Ok(());
    }
    let default_prefs = SitePreferences::default();
    if let Some((user_id, project_id)) = new_pair {
        let entry = json!({
            "field_name": "projects",
            "value": [{"type": "Project", "id": project_id}],
            "multi_entity_update_mode": "add",
        });
        let _ = update_multi(
            schema,
            transaction,
            "HumanUser",
            user_id,
            projects_field,
            &entry,
            "update",
            &default_prefs,
            None,
            None,
        )?;
    }
    if let Some((old_user_id, old_project_id)) = old_pair
        && old_pair != new_pair
        && let Some(booking_entity) = schema.entities.get("Booking")
        && let Some((_, user_id_col)) = booking_entity
            .fields
            .get("user")
            .and_then(|field| field.storage.entity_columns())
        && let Some((_, proj_id_col)) = booking_entity
            .fields
            .get("project")
            .and_then(|field| field.storage.entity_columns())
    {
        let other_bookings: bool = transaction.query_row(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"Booking\" b WHERE b.{} = ?1 AND b.{} = ?2 \
                 AND NOT EXISTS(SELECT 1 FROM _fake_sg_retired_entities r WHERE r.entity_type = 'Booking' AND r.entity_id = b.id))",
                schema::quote(user_id_col),
                schema::quote(proj_id_col),
            ),
            (old_user_id, old_project_id),
            |row| row.get(0),
        )?;
        if !other_bookings {
            let entry = json!({
                "field_name": "projects",
                "value": [{"type": "Project", "id": old_project_id}],
                "multi_entity_update_mode": "remove",
            });
            let _ = update_multi(
                schema,
                transaction,
                "HumanUser",
                old_user_id,
                projects_field,
                &entry,
                "update",
                &default_prefs,
                None,
                None,
            )?;
        }
    }
    Ok(())
}

/// Read Booking date columns and their current values for ordered update handling.
pub(super) fn booking_date_values(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(Option<String>, Option<String>), ReadError> {
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    Ok(transaction.query_row(
        &format!(
            "SELECT {}, {} FROM {} WHERE id = ?1",
            column("start_date")?,
            column("end_date")?,
            schema::quote("Booking")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Apply Booking date changes in input order, adjusting the opposite bound when needed.
pub(super) fn apply_booking_date_updates(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    mut dates: (Option<String>, Option<String>),
) -> Result<bool, ReadError> {
    for entry in fields {
        let name = entry.get("field_name").and_then(Value::as_str);
        if !matches!(name, Some("start_date" | "end_date")) {
            continue;
        }
        let date = entry
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Booking date update is invalid"))?
            .to_owned();
        if name == Some("start_date") {
            if dates.1.as_ref().is_some_and(|end| date > *end) {
                dates.1 = Some(date.clone());
            }
            dates.0 = Some(date);
        } else {
            if dates.0.as_ref().is_some_and(|start| date < *start) {
                dates.0 = Some(date.clone());
            }
            dates.1 = Some(date);
        }
    }
    let column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    let start = column("start_date")?;
    let end = column("end_date")?;
    Ok(transaction.execute(
        &format!(
            "UPDATE {} SET {start} = ?1, {end} = ?2 WHERE id = ?3 AND ({start} IS NOT ?1 OR {end} IS NOT ?2)",
            schema::quote("Booking")
        ),
        rusqlite::params![dates.0, dates.1, id],
    )? != 0)
}

/// Validate a new Booking's vacation/project combination and inclusive date range.
pub(super) fn validate_booking_create(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let scalar_column = |name: &str| {
        entity
            .fields
            .get(name)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Booking {name} storage is unavailable")))
    };
    let project_id_column = entity
        .fields
        .get("project")
        .and_then(|field| field.storage.entity_columns())
        .map(|(_, id_column)| schema::quote(id_column))
        .ok_or_else(|| fault("Booking project storage is unavailable"))?;
    let (project_id, vacation, start, end): (Option<i64>, bool, Option<String>, Option<String>) =
        transaction.query_row(
            &format!(
                "SELECT {}, {}, {}, {} FROM {} WHERE id = ?1",
                project_id_column,
                scalar_column("vacation")?,
                scalar_column("start_date")?,
                scalar_column("end_date")?,
                schema::quote("Booking")
            ),
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    if vacation && project_id.is_some() {
        return Err(fault(
            "API create() Invalid booking: a vacation booking may not have a project",
        ));
    }
    if !vacation && project_id.is_none() {
        return Err(fault(
            "API create() Invalid booking: a non-vacation booking must have a project",
        ));
    }
    let message = match (start, end) {
        (None, _) => Some("start_date is required"),
        (_, None) => Some("end_date is required"),
        (Some(start), Some(end)) if start > end => Some("start_date must be before end_date"),
        _ => None,
    };
    if let Some(message) = message {
        return Err(crate::shotgun_api::fault::crud_failure_with_uuid(
            "create",
            6,
            format!("Create failed for [Booking]: Invalid properties for new Booking: {message}."),
        ));
    }
    Ok(())
}

/// Stored values needed to validate a Contract's owner and date range.
#[derive(PartialEq, Eq)]
pub(super) struct ContractValues {
    owner: Option<(String, i64)>,
    start: Option<String>,
    end: Option<String>,
}

/// Read the underlying Contract values, including links hidden by retirement.
pub(super) fn contract_values(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<ContractValues, ReadError> {
    let (type_column, id_column) = entity
        .fields
        .get("user")
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("Contract user storage is unavailable"))?;
    let column = |field: &str| {
        entity
            .fields
            .get(field)
            .and_then(|field| field.storage.scalar_column())
            .map(schema::quote)
            .ok_or_else(|| fault(format!("Contract {field} storage is unavailable")))
    };
    let (kind, owner_id, start, end): (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    ) = transaction.query_row(
        &format!(
            "SELECT {}, {}, {}, {} FROM {} WHERE id = ?1",
            schema::quote(type_column),
            schema::quote(id_column),
            column("start_date")?,
            column("end_date")?,
            schema::quote("Contract")
        ),
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )?;
    let owner = match (kind, owner_id) {
        (Some(kind), Some(id)) => Some((kind, id)),
        (None, None) => None,
        _ => return Err(fault("Contract user reference is incomplete")),
    };
    Ok(ContractValues { owner, start, end })
}

/// Check the source's inclusive date ranges and active-user overlap constraints.
fn contract_validation_error(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    values: &ContractValues,
) -> Result<Option<&'static str>, ReadError> {
    if values.owner.is_some() && values.start.is_none() && values.end.is_none() {
        return Ok(Some(
            "Either a Start Date or End Date is required in order to create a contract.",
        ));
    }
    if values
        .start
        .as_ref()
        .zip(values.end.as_ref())
        .is_some_and(|(start, end)| start > end)
    {
        return Ok(Some("Start date must be before End date."));
    }
    let Some((kind, owner_id)) = &values.owner else {
        return Ok(None);
    };
    let (type_column, id_column) = entity.fields["user"]
        .storage
        .entity_columns()
        .ok_or_else(|| fault("Contract user storage is unavailable"))?;
    let start_column = entity.fields["start_date"]
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Contract start_date storage is unavailable"))?;
    let end_column = entity.fields["end_date"]
        .storage
        .scalar_column()
        .ok_or_else(|| fault("Contract end_date storage is unavailable"))?;
    let overlap: bool = transaction.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {} c
             WHERE c.id != ?1 AND c.{} = ?2 AND c.{} = ?3
             AND (?4 IS NULL OR c.{} IS NULL OR c.{} <= ?4)
             AND (?5 IS NULL OR c.{} IS NULL OR c.{} >= ?5)
             AND NOT EXISTS (SELECT 1 FROM _fake_sg_retired_entities r
                 WHERE r.entity_type = 'Contract' AND r.entity_id = c.id))",
            schema::quote("Contract"),
            schema::quote(type_column),
            schema::quote(id_column),
            schema::quote(start_column),
            schema::quote(start_column),
            schema::quote(end_column),
            schema::quote(end_column),
        ),
        rusqlite::params![id, kind, owner_id, values.end, values.start],
        |row| row.get(0),
    )?;
    Ok(overlap.then_some("User has another contract with overlapping dates."))
}

/// Validate a Contract write atomically and return the source-style fault.
pub(super) fn validate_contract_write(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    before: &ContractValues,
    creating: bool,
) -> Result<(), ReadError> {
    let after = contract_values(entity, transaction, id)?;
    let Some(message) = contract_validation_error(entity, transaction, id, &after)? else {
        return Ok(());
    };
    if creating {
        return Err(crate::shotgun_api::fault::crud_failure_with_uuid(
            "create",
            6,
            format!("Create failed for [Contract]: Validation failed: {message}"),
        ));
    }
    let field = fields
        .iter()
        .rev()
        .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
        .find(|name| match *name {
            "user" => before.owner != after.owner,
            "start_date" => before.start != after.start,
            "end_date" => before.end != after.end,
            _ => false,
        })
        .or_else(|| {
            fields
                .last()
                .and_then(|entry| entry.get("field_name"))
                .and_then(Value::as_str)
        })
        .ok_or_else(|| fault("Contract validation failed without an updated field"))?;
    Err(crate::shotgun_api::fault::crud_failure(
        "update",
        5,
        format!("Update failed for [Contract.{field}]: {message}"),
    ))
}

/// Match the source's Contract revival checks before restoring dependent records.
pub(super) fn validate_contract_revival(
    entity: &schema::Entity,
    transaction: &Transaction<'_>,
    id: i64,
) -> Result<(), ReadError> {
    let values = contract_values(entity, transaction, id)?;
    let message = if let Some((kind, owner_id)) = &values.owner {
        let retired: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM _fake_sg_retired_entities WHERE entity_type = ?1 AND entity_id = ?2)",
            (kind, owner_id),
            |row| row.get(0),
        )?;
        if !retired {
            if let Some(message) = contract_validation_error(entity, transaction, id, &values)? {
                message
            } else {
                return Ok(());
            }
        } else {
            "Revive the user from the trash prior to reviving the contract."
        }
    } else {
        "undefined method 'retired?' for nil"
    };
    Err(fault(format!(
        "API revive() CRUD ERROR #10: Revive failed for [Contract with id={id}]: {message}"
    )))
}

#[cfg(test)]
mod tests {
    //! Check Booking validation retains both transports' fault details.

    use super::*;

    /// Validate Contract date errors through both write paths.
    #[test]
    fn contract_date_faults_are_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute_batch("CREATE TABLE Contract (id INTEGER, user_type TEXT, user_id INTEGER, start_date TEXT, end_date TEXT); INSERT INTO Contract VALUES (1, NULL, NULL, '2026-03-01', '2026-02-01');").unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        for (name, storage) in [
            (
                "user",
                schema::FieldStorage::EntityRef {
                    type_column: "user_type".into(),
                    id_column: "user_id".into(),
                },
            ),
            (
                "start_date",
                schema::FieldStorage::Scalar("start_date".into()),
            ),
            ("end_date", schema::FieldStorage::Scalar("end_date".into())),
        ] {
            entity.fields.insert(
                name.into(),
                schema::Field {
                    display_column_id: None,
                    data_type: schema::FieldType::new("text", schema::Metadata::default()).unwrap(),
                    display_name: None,
                    description: None,
                    storage,
                },
            );
        }
        let before = ContractValues {
            owner: None,
            start: Some("2026-01-01".into()),
            end: Some("2026-02-01".into()),
        };
        let fields = [serde_json::json!({"field_name": "start_date", "value": "2026-03-01"})];
        for (creating, prefix, title) in [
            (
                true,
                "API create() CRUD ERROR #6: ",
                "Create failed for [Contract]: Validation failed: Start date must be before End date.",
            ),
            (
                false,
                "API update() CRUD ERROR #5: ",
                "Update failed for [Contract.start_date]: Start date must be before End date.",
            ),
        ] {
            let Err(ReadError::Structured(fault)) =
                validate_contract_write(&entity, &transaction, 1, &fields, &before, creating)
            else {
                panic!("expected structured Contract fault");
            };
            assert_eq!(fault.summary.as_deref(), Some(title));
            assert_eq!(fault.message, format!("{prefix}{title}"));
            assert!(matches!(
                (creating, fault.kind),
                (true, crate::shotgun_api::fault::FaultKind::CrudWithUuid)
                    | (false, crate::shotgun_api::fault::FaultKind::Crud)
            ));
        }
    }

    /// Validate a missing Booking start date through the actual create check.
    #[test]
    fn booking_create_date_fault_is_structured() {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE Booking (id INTEGER PRIMARY KEY, project_id INTEGER, vacation INTEGER, start_date TEXT, end_date TEXT);
                 INSERT INTO Booking VALUES (1, 1, 0, NULL, '2026-01-02');",
            )
            .unwrap();
        let transaction = connection.transaction().unwrap();
        let mut entity = schema::Entity::default();
        for (name, storage) in [
            (
                "project",
                schema::FieldStorage::EntityRef {
                    type_column: "project_type".into(),
                    id_column: "project_id".into(),
                },
            ),
            ("vacation", schema::FieldStorage::Scalar("vacation".into())),
            (
                "start_date",
                schema::FieldStorage::Scalar("start_date".into()),
            ),
            ("end_date", schema::FieldStorage::Scalar("end_date".into())),
        ] {
            entity.fields.insert(
                name.into(),
                schema::Field {
                    display_column_id: None,
                    data_type: schema::FieldType::new("text", schema::Metadata::default()).unwrap(),
                    display_name: None,
                    description: None,
                    storage,
                },
            );
        }
        let Err(ReadError::Structured(fault)) = validate_booking_create(&entity, &transaction, 1)
        else {
            panic!("expected structured Booking fault");
        };
        let title = "Create failed for [Booking]: Invalid properties for new Booking: start_date is required.";
        assert_eq!(fault.summary.as_deref(), Some(title));
        assert_eq!(
            fault.message,
            format!("API create() CRUD ERROR #6: {title}")
        );
        assert!(matches!(
            fault.kind,
            crate::shotgun_api::fault::FaultKind::CrudWithUuid
        ));
    }
}
