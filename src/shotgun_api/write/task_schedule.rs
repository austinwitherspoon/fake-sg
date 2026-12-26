//! Apply the parts of a Task write that move Tasks, in Shotgun's order.
//!
//! An update handles `pinned` and the Task's links as it reaches them, and the
//! schedule fields last. Unpinning a Task or changing its upstream Tasks puts it
//! where its dependencies place it, changing its downstream Tasks moves those,
//! and new assignees lay it out again in their calendars. The writer calls
//! [`LinkMoves`], [`follow_pin`], and [`follow_assignees`] for these steps.
//!
//! Creating a Task differs. [`TaskWrite`] keeps the new Task as a
//! [`Draft`], which it saves when the request links upstream Tasks and again at
//! the end. What the request lists after those links is only logged by the later
//! save, as a change from the defaults. REST sets the schedule fields where the
//! request lists them, and JSON-RPC sets them last.

use std::collections::HashMap;

use rusqlite::Transaction;
use serde_json::Value;

use super::ValueRules;
use crate::schema::Schema;
use crate::shotgun_api::dependency;
use crate::shotgun_api::event_log::{self, EventSnapshot, HeldEvent};
use crate::shotgun_api::read::ReadError;
use crate::shotgun_api::schedule::{self, Applied, Draft, Place, Plan, rename_fault};

/// The schedule part of one Task write in progress.
pub(super) struct TaskWrite<'a, 'b> {
    place: Place<'a, 'b>,
    fields: &'a [Value],
    /// The Task being created, unless this is an update.
    draft: Option<Draft<'a, 'b>>,
    /// Whether a new Task's schedule fields are set one by one, in the request's order.
    in_order: bool,
    /// Whether a new Task was saved before the end of the request.
    saved: bool,
    changed: bool,
}

/// Count a create's fields up to the upstream links that first save the Task.
pub(super) fn fields_before_links(fields: &[Value]) -> usize {
    fields
        .iter()
        .position(|entry| {
            entry.get("field_name").and_then(Value::as_str) == Some("upstream_tasks")
                && entry
                    .get("value")
                    .and_then(Value::as_array)
                    .is_some_and(|links| !links.is_empty())
        })
        .unwrap_or(fields.len())
}

impl<'a, 'b> TaskWrite<'a, 'b> {
    /// Prepare to write a Task's `fields`.
    pub(super) fn new(
        place: Place<'a, 'b>,
        fields: &'a [Value],
        creating: bool,
        rules: ValueRules,
    ) -> Result<Self, ReadError> {
        let in_order = rules != ValueRules::Rpc;
        if creating && in_order {
            schedule::check_milestone(place.transaction, fields)?;
        }
        Ok(Self {
            place,
            fields,
            draft: if creating { Draft::load(place)? } else { None },
            in_order,
            saved: false,
            changed: false,
        })
    }

    /// Note that an earlier step of the write moved this Task.
    pub(super) fn mark_changed(&mut self, changed: bool) {
        self.changed |= changed;
    }

    /// Whether a new Task was already saved, so that new assignees lay it out again.
    ///
    /// They work on a fresh copy, and what the request still sets doesn't see that.
    pub(super) fn is_saved(&self) -> bool {
        self.saved
    }

    /// Set a new Task's `pinned` or, if it is time, one of its schedule fields.
    pub(super) fn set_field(&mut self, field: &'a str, value: &'a Value) -> Result<(), ReadError> {
        match &mut self.draft {
            Some(draft) if field == "pinned" => draft.set_pinned(value.as_bool(), field),
            Some(draft) if self.in_order => draft.set(
                &[(schedule::edit_name(self.fields, field), value)],
                Some(field),
            ),
            _ => Ok(()),
        }
    }

    /// Place and save a new Task for each upstream Task it was just linked to.
    ///
    /// `connections` are the events of those links, and `earlier` tracks the
    /// fields that the request lists before them.
    pub(super) fn save_links(
        &mut self,
        links: usize,
        connections: Vec<HeldEvent>,
        mut earlier: Option<EventSnapshot>,
    ) -> Result<(), ReadError> {
        let mut connections = connections.into_iter();
        for _ in 0..links {
            let connection = connections.by_ref().take(1).collect();
            event_log::log_held(self.place.schema, self.place.transaction, connection)?;
            if let Some(draft) = &mut self.draft {
                draft
                    .place()
                    .map_err(|error| rename_fault(error, "Task.upstream_tasks"))?;
            }
            self.save(earlier.take())?;
        }
        Ok(())
    }

    /// Save a new Task, log what changed since its last save, and move its followers.
    fn save(&mut self, snapshot: Option<EventSnapshot>) -> Result<(), ReadError> {
        let Place {
            schema,
            entity,
            transaction,
            id,
        } = self.place;
        let (steps, rest) = match &mut self.draft {
            Some(draft) => draft.save()?,
            None => Default::default(),
        };
        if let Some(mut snapshot) = snapshot {
            for (field, events) in steps {
                snapshot.add_moves(field, events);
            }
            event_log::emit_after(schema, transaction, entity, "Task", id, snapshot, true)?;
        }
        event_log::log_held(schema, transaction, rest)?;
        self.saved = true;
        match &mut self.draft {
            Some(draft) => draft.move_followers(),
            None => Ok(()),
        }
    }

    /// Finish a new Task. `snapshot` tracks the fields that aren't logged yet.
    pub(super) fn finish_create(
        mut self,
        snapshot: Option<EventSnapshot>,
    ) -> Result<(), ReadError> {
        if let Some(draft) = self.draft.as_mut().filter(|_| !self.in_order) {
            draft.set(&schedule::edits(self.fields), None)?;
        }
        let linked = self.saved;
        self.save(snapshot)?;
        if linked {
            log_template(self.place.schema, self.place.transaction, self.place.id)?;
        }
        Ok(())
    }

    /// Finish an update with its schedule fields.
    pub(super) fn finish(self) -> Result<Applied, ReadError> {
        let mut applied = schedule::apply(self.place, self.fields)?;
        applied.changed |= self.changed;
        Ok(applied)
    }
}

/// The Tasks to move while one of a Task's link fields is written.
///
/// Shotgun reads the downstream Tasks it unlinks before it starts, and those it
/// links before the first of them. One that an earlier link already moved is
/// worked out from its old schedule again.
pub(super) struct LinkMoves<'a, 'b> {
    schema: &'a Schema,
    transaction: &'a Transaction<'b>,
    /// The field being written, which any fault names.
    field: &'a str,
    /// The Task being written.
    owner: i64,
    creating: bool,
    downstream: HashMap<i64, Plan>,
}

impl<'a, 'b> LinkMoves<'a, 'b> {
    /// Prepare to write `field` of the Task `owner`.
    pub(super) fn new(
        schema: &'a Schema,
        transaction: &'a Transaction<'b>,
        (owner, field): (i64, &'a str),
        creating: bool,
    ) -> Self {
        Self {
            schema,
            transaction,
            field,
            owner,
            creating,
            downstream: HashMap::new(),
        }
    }

    /// Read the schedules of the Tasks about to be linked or unlinked, if they are downstream.
    pub(super) fn read(&mut self, others: impl Iterator<Item = i64>) -> Result<(), ReadError> {
        if self.field != "downstream_tasks" {
            return Ok(());
        }
        let Some(entity) = self.schema.entities.get("Task") else {
            return Ok(());
        };
        for id in others {
            if let Some(plan) = Plan::load(entity, self.transaction, id)? {
                self.downstream.insert(id, plan);
            }
        }
        Ok(())
    }

    /// Move the downstream Task of the link to `other`, which was just added or removed.
    ///
    /// A new Task is placed later, by [`TaskWrite`], once the writer checked for loops.
    pub(super) fn follow(&mut self, other: i64) -> Result<(), ReadError> {
        let (task, plan) = if self.field == "downstream_tasks" {
            (other, self.downstream.remove(&other))
        } else if self.creating {
            return Ok(());
        } else {
            (self.owner, None)
        };
        if !self.creating && dependency::causes_loop(self.schema, self.transaction, task)? {
            return Err(crate::shotgun_api::fault::crud_failure(
                "update",
                5,
                format!(
                    "Update failed for [Task.{}]: {}",
                    self.field,
                    dependency::LOOP
                ),
            ));
        }
        dependency::refresh_as(self.schema, self.transaction, task, plan, None)
            .map_err(|error| rename_fault(error, &format!("Task.{}", self.field)))
    }
}

/// Move a Task after an update writes `pinned`, if any other Task places it.
pub(super) fn follow_pin(place: Place<'_, '_>) -> Result<(), ReadError> {
    if !dependency::has_upstream(place)? {
        return Ok(());
    }
    dependency::refresh(place.schema, place.transaction, place.id)
        .map_err(|error| rename_fault(error, "Task.pinned"))
}

/// Lay a Task out again for its current assignees, then move the Tasks around it.
///
/// Returns whether its own schedule changed. The Tasks that depend on it follow
/// only if that moved it.
///
/// Shotgun gives no reason when an update's new assignees leave this Task or a
/// follower with an impossible split, but does when a delete takes them off.
pub(super) fn follow_assignees(place: Place<'_, '_>, deleting: bool) -> Result<bool, ReadError> {
    let follow = || {
        let (changed, follow) = schedule::reassign(place)?;
        if follow {
            dependency::cascade(place.schema, place.transaction, place.id, None)?;
        }
        Ok(changed)
    };
    follow().map_err(|error| match error {
        ReadError::Structured(_) if !deleting => crate::shotgun_api::fault::crud_failure(
            "update",
            10,
            format!(
                "Update failed for [Task.task_assignees with id={}]",
                place.id
            ),
        ),
        error => error,
    })
}

/// Check a written `TaskDependency` for loops and move the Tasks it affects.
///
/// Every write places the downstream Task again, even one that changes nothing.
pub(super) fn apply_dependency_write(
    schema: &Schema,
    transaction: &Transaction<'_>,
    id: i64,
    fields: &[Value],
    creating: bool,
) -> Result<(), ReadError> {
    dependency::sync_task_ids(schema, transaction, id)?;
    let task = dependency::dependency_task(schema, transaction, id)?;
    let written = |wanted: &[&str]| {
        fields
            .iter()
            .filter_map(|entry| entry.get("field_name").and_then(Value::as_str))
            .find(|name| wanted.contains(name))
    };
    // A create names only the record, and an update names the field it changed.
    let refuse = |detail: &str, field: &str| {
        if creating {
            crate::shotgun_api::fault::crud_failure_with_uuid(
                "create",
                6,
                format!("Create failed for [TaskDependency]: {detail}"),
            )
        } else {
            crate::shotgun_api::fault::crud_failure(
                "update",
                5,
                format!("Update failed for [TaskDependency.{field}]: {detail}"),
            )
        }
    };
    if let Some(task) = task
        && dependency::causes_loop(schema, transaction, task)?
    {
        let field = written(&["task", "dependent_task"]).unwrap_or("dependent_task");
        return Err(refuse(dependency::LOOP, field));
    }
    let first = fields
        .iter()
        .find_map(|entry| entry.get("field_name").and_then(Value::as_str));
    if !creating && first.is_none() {
        return Ok(());
    }
    let field = written(&["task", "dependent_task", "dependency_type", "offset_days"]).or(first);
    if creating && let Some(task) = task {
        log_template(schema, transaction, task)?;
    }
    // A Task that the dependency was moved away from stays exactly as it was.
    match task {
        Some(task) => dependency::refresh(schema, transaction, task).map_err(|error| {
            match schedule::failure_detail(&error) {
                Some(detail) => refuse(&detail, field.unwrap_or_default()),
                None => error,
            }
        }),
        None => Ok(()),
    }
}

/// Log the TaskTemplate of a Task that was just given a dependency, if it has one.
///
/// Shotgun sets the template again when a Task's dependency is part of a create,
/// either of the Task or of the dependency itself.
fn log_template(schema: &Schema, transaction: &Transaction<'_>, id: i64) -> Result<(), ReadError> {
    let Some(entity) = schema.entities.get("Task") else {
        return Ok(());
    };
    let field = "task_template";
    let template = event_log::read_field_value(schema, transaction, entity, "Task", id, field)?;
    event_log::log_attribute_change(
        schema,
        transaction,
        "Task",
        id,
        field,
        Some("entity"),
        Value::Null,
        template,
        true,
    )?;
    Ok(())
}
