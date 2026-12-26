//! Resolve cloned permission rules for the authenticated (or, by default, claimed) caller.

use rusqlite::{Connection, OptionalExtension, types::Value as SqlValue};
use serde_json::Value;

use super::read::{
    ReadResult, SqlExpr, compile_filter_value, connection_visibility, fault, multi_route,
    route_source,
};
use crate::{permissions, schema};

/// Tell whether the database has cloned permission data to enforce.
fn has_permission_data(database: &Connection) -> ReadResult<bool> {
    Ok(permissions::has_data(database)?)
}

/// Tell whether the request's caller was taken on trust and matched no user record.
fn unchecked_caller(database: &Connection) -> ReadResult<bool> {
    Ok(database.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_temp_master          WHERE type = 'table' AND name = '_fake_sg_unchecked_caller')",
        [],
        |row| row.get(0),
    )?)
}

/// One caller's cloned rule set, shared by human and script permission checks.
pub(super) struct ReadPermissions {
    role: Value,
    actor_type: String,
    actor_id: i64,
    /// Entity types turned off by `use_<entity>s` site preferences.
    disabled_entities: Vec<String>,
}

/// Read the role ID linked from a caller's `permission_rule_set` field.
///
/// Fails when the caller type has no role field or the caller has no role.
pub(super) fn assigned_role(
    schema: &schema::Schema,
    database: &Connection,
    kind: &str,
    id: i64,
) -> ReadResult<i64> {
    let (type_column, id_column) = schema
        .entities
        .get(kind)
        .and_then(|entity| entity.fields.get("permission_rule_set"))
        .and_then(|field| field.storage.entity_columns())
        .ok_or_else(|| fault("Cannot evaluate permissions: caller role field is unavailable"))?;
    let sql = format!(
        "SELECT {}, {} FROM {} WHERE id = ?1",
        schema::quote(type_column),
        schema::quote(id_column),
        schema::quote(kind)
    );
    let (role_type, role_id): (Option<String>, Option<i64>) =
        database.query_row(&sql, [id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    match (role_type.as_deref(), role_id) {
        (Some("PermissionRuleSet"), Some(id)) => Ok(id),
        _ => Err(fault(
            "Cannot evaluate permissions: caller has no valid role",
        )),
    }
}

impl ReadPermissions {
    /// Resolve the caller's role when permission metadata is present.
    ///
    /// Returns `None`, allowing everything, when there is no permission data
    /// or when authentication is off and the claimed caller has no record
    /// (`temp._fake_sg_unchecked_caller`, set by `write::initialize_actor`).
    /// Any other missing caller is a fault rather than an unrestricted role.
    pub(super) fn load(schema: &schema::Schema, database: &Connection) -> ReadResult<Option<Self>> {
        if !has_permission_data(database)? {
            return Ok(None);
        }
        let actor: Option<(String, i64)> = database
            .query_row(
                "SELECT entity_type, entity_id FROM temp._fake_sg_actor",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if actor.is_none() && unchecked_caller(database)? {
            return Ok(None);
        }
        let (kind, id) = actor.ok_or_else(|| {
            fault("Cannot evaluate permissions: caller is not present in the cloned database")
        })?;
        Self::for_actor(schema, database, &kind, id)
    }

    /// Resolve a known user's role when permission metadata is present.
    ///
    /// `kind` is `HumanUser` or `ApiUser`, and `id` the user's record ID.
    pub(super) fn for_actor(
        schema: &schema::Schema,
        database: &Connection,
        kind: &str,
        id: i64,
    ) -> ReadResult<Option<Self>> {
        if !has_permission_data(database)? {
            return Ok(None);
        }
        let kind = kind.to_owned();
        let role_id = assigned_role(schema, database, &kind, id)?;
        let role_kind: Option<String> = database
            .query_row(
                "SELECT entity_type FROM _fake_sg_permission_roles WHERE set_id = ?1",
                [role_id],
                |row| row.get(0),
            )
            .optional()?;
        if role_kind.as_deref() != Some(kind.as_str()) {
            return Err(fault(
                "Cannot evaluate permissions: caller role was not cloned",
            ));
        }
        let role = permissions::load_role(database, role_id)?
            .ok_or_else(|| fault("Cannot evaluate permissions: caller role was not cloned"))?;
        let preferences = crate::preferences::SitePreferences::load(database)?;
        let disabled_entities = schema
            .entities
            .keys()
            .filter(|name| !preferences.is_entity_enabled(name))
            .cloned()
            .collect();
        Ok(Some(Self {
            role,
            actor_type: kind,
            actor_id: id,
            disabled_entities,
        }))
    }

    /// Find a matching rule, preferring entity- and field-specific entries.
    ///
    /// Among equally specific rules the first in the role's stored order wins,
    /// which puts denials before allows, as the source does.
    fn rule(&self, kind: &str, entity: &str, field: Option<&str>) -> ReadResult<Option<&Value>> {
        let groups = self
            .role
            .get("rule_groups")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid rule groups"))?;
        let Some(group) = groups
            .iter()
            .find(|group| group.get("rule_type").and_then(Value::as_str) == Some(kind))
        else {
            return Ok(None);
        };
        let rules = group
            .get("rules")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid rules"))?;
        let mut selected: Option<(u8, &Value)> = None;
        for rule in rules {
            let entity_param = rule.get("parameter_1").unwrap_or(&Value::Null);
            let field_param = rule.get("parameter_2").unwrap_or(&Value::Null);
            if !entity_param.is_null() && entity_param.as_str() != Some(entity) {
                continue;
            }
            if field.is_some() && !field_param.is_null() && field_param.as_str() != field {
                continue;
            }
            let rank = u8::from(!entity_param.is_null()) * 2
                + u8::from(field.is_some() && !field_param.is_null());
            if selected.is_none_or(|(best, _)| rank > best) {
                selected = Some((rank, rule));
            }
        }
        Ok(selected.map(|(_, rule)| rule))
    }

    /// Find a field rule matching the target value, preferring more specific parameters.
    ///
    /// Ties go to the first rule in stored order, a denial before an allow:
    /// the source refused an update when a role had both for the same field.
    fn update_rule(
        &self,
        kind: &str,
        entity: &str,
        field: &str,
        value: &Value,
    ) -> ReadResult<Option<&Value>> {
        let groups = self
            .role
            .get("rule_groups")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid rule groups"))?;
        let Some(group) = groups
            .iter()
            .find(|group| group.get("rule_type").and_then(Value::as_str) == Some(kind))
        else {
            return Ok(None);
        };
        let rules = group
            .get("rules")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid rules"))?;
        let mut selected: Option<(u8, &Value)> = None;
        for rule in rules {
            let entity_param = rule.get("parameter_1").unwrap_or(&Value::Null);
            let field_param = rule.get("parameter_2").unwrap_or(&Value::Null);
            let value_param = rule.get("parameter_3").unwrap_or(&Value::Null);
            if (!entity_param.is_null() && entity_param.as_str() != Some(entity))
                || (!field_param.is_null() && field_param.as_str() != Some(field))
                || (!value_param.is_null() && value_param != value)
            {
                continue;
            }
            let rank = u8::from(!entity_param.is_null()) * 4
                + u8::from(!field_param.is_null()) * 2
                + u8::from(!value_param.is_null());
            if selected.is_none_or(|(best, _)| rank > best) {
                selected = Some((rank, rule));
            }
        }
        Ok(selected.map(|(_, rule)| rule))
    }

    /// Tell whether the role has an allowing global rule, such as `sudo` or `set_permissions`.
    ///
    /// A role without a rule of that type is refused.
    pub(super) fn allows(&self, rule_type: &str) -> ReadResult<bool> {
        Ok(self
            .rule(rule_type, "", None)?
            .and_then(|rule| rule.get("allow"))
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    /// Return the caller's stored role with its rules.
    pub(super) fn role(&self) -> &Value {
        &self.role
    }

    /// Tell whether the role may act as another user through `sudo_as_login`.
    ///
    /// Roles without an allowing `sudo` rule can't; on the source server only
    /// the admin and API admin roles have one by default.
    pub(super) fn allows_sudo(&self) -> ReadResult<bool> {
        self.allows("sudo")
    }

    /// Tell whether the role's most specific rule of a type without field
    /// parameters allows an entity, such as `create_entity` on `DisplayColumn`.
    ///
    /// An entity rule beats a wildcard one; a role without either is refused.
    pub(super) fn entity_allows(&self, kind: &str, entity: &str) -> ReadResult<bool> {
        let Some(group) = self
            .role
            .get("rule_groups")
            .and_then(Value::as_array)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid rule groups"))?
            .iter()
            .find(|group| group.get("rule_type").and_then(Value::as_str) == Some(kind))
        else {
            return Ok(false);
        };
        let mut wildcard = None;
        for rule in group
            .get("rules")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let parameter = |index: u8| {
                rule.get(format!("parameter_{index}"))
                    .unwrap_or(&Value::Null)
            };
            if !parameter(2).is_null() || !parameter(3).is_null() {
                continue;
            }
            let allow = rule.get("allow").and_then(Value::as_bool) == Some(true);
            match parameter(1).as_str() {
                Some(name) if name == entity => return Ok(allow),
                None if wildcard.is_none() => wildcard = Some(allow),
                _ => {}
            }
        }
        Ok(wildcard.unwrap_or(false))
    }

    /// Tell whether the role lets its users update a field at all.
    ///
    /// Schema reads report this, combined with whether the field can be edited
    /// by anyone, as the field's `editable` property; see
    /// [`permissions::field_updatable`] for the rules. `field` supplies the
    /// JavaScript metadata that marks fields every user may update.
    pub(super) fn field_editable(
        &self,
        entity: &str,
        name: &str,
        field: Option<&schema::Field>,
    ) -> bool {
        let fundamental =
            schema::fundamentally_writable(field.and_then(schema::Field::javascript_schema));
        permissions::field_updatable(&self.role, entity, name, fundamental)
    }

    /// Check the entity visibility rule and return its denial, if any.
    pub(super) fn entity_rule(&self, entity: &str) -> ReadResult<Option<&Value>> {
        let rule = self.rule("see_entity", entity, None)?.ok_or_else(|| {
            fault("Cannot evaluate permissions: entity visibility rule is missing")
        })?;
        match rule.get("allow").and_then(Value::as_bool) {
            Some(true) => Ok(None),
            Some(false) => Ok(Some(rule)),
            None => Err(fault(
                "Cannot evaluate permissions: invalid entity visibility rule",
            )),
        }
    }

    /// Check the observed visibility and create-entity rules for a direct create request.
    ///
    /// `toolkit_event` marks an `EventLogEntry` whose `event_type` starts with
    /// `Toolkit_`. The source lets an allowing `create_toolkit_events` rule
    /// create those even when `create_entity` denies EventLogEntry; other
    /// events, and Toolkit events without that rule, follow `create_entity`.
    pub(super) fn check_create(&self, entity: &str, toolkit_event: bool) -> ReadResult<()> {
        if let Some(rule) = self.entity_rule(entity)? {
            return Err(super::fault::crud_failure(
                "create",
                9,
                format!(
                    "Entity of type {entity} can not be accessed by this user. {}",
                    self.rule_description("see_entity", rule)?
                ),
            ));
        }
        if toolkit_event && self.allows("create_toolkit_events")? {
            return Ok(());
        }
        let Some(rule) = self.rule("create_entity", entity, None)? else {
            return Err(super::fault::crud_failure(
                "create",
                7,
                format!("Entity of type {entity} cannot be created by this user."),
            ));
        };
        match rule.get("allow").and_then(Value::as_bool) {
            Some(true) => Ok(()),
            Some(false) => Err(super::fault::crud_failure(
                "create",
                7,
                format!(
                    "Entity of type {entity} cannot be created by this user. {}",
                    self.rule_description("create_entity", rule)?
                ),
            )),
            None => Err(fault("Cannot evaluate permissions: invalid create rule")),
        }
    }

    /// Validate a create request's Project against its existence and caller visibility.
    pub(super) fn check_create_project(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        id: i64,
    ) -> ReadResult<()> {
        let exists: bool = database.query_row(
            "SELECT EXISTS(SELECT 1 FROM \"Project\" WHERE id = ?1)",
            [id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(super::fault::crud_failure(
                "create",
                3,
                format!("Invalid project: project [{id}] does not exist."),
            ));
        }
        super::read::register_read_functions(database)?;
        let has_retired_table = super::read::has_retired_table(database)?;
        let clock: String = database.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
        if !self.record_visible(schema, database, "Project", id, &clock, has_retired_table)? {
            return Err(super::fault::crud_failure(
                "create",
                13,
                format!("Invalid project: project [{id}] can not be accessed by this user."),
            ));
        }
        Ok(())
    }

    /// Check visibility and unconditional field rules before applying a direct update.
    pub(super) fn check_update(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        entity: &str,
        id: i64,
        fields: &[Value],
    ) -> ReadResult<()> {
        if let Some(rule) = self.entity_rule(entity)? {
            return Err(super::fault::crud_failure(
                "update",
                12,
                format!(
                    "Entity of type {entity} can not be accessed by this user. {}",
                    self.rule_description("see_entity", rule)?
                ),
            ));
        }
        super::read::register_read_functions(database)?;
        let has_retired_table = super::read::has_retired_table(database)?;
        let clock: String = database.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
        if !self.record_visible(schema, database, entity, id, &clock, has_retired_table)? {
            return Err(super::fault::crud_failure(
                "update",
                18,
                "Entity can not be accessed by this user.".to_owned(),
            ));
        }
        for entry in fields {
            let field = entry
                .get("field_name")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Mutation field name must be a string"))?;
            let value = entry
                .get("value")
                .ok_or_else(|| fault("Mutation field value is missing"))?;
            if !self.field_visible(entity, field)? {
                return Err(super::fault::crud_failure(
                    "update",
                    2,
                    format!(
                        "Invalid field name: field [{entity}.{field}] does not exist or user does not have access permission."
                    ),
                ));
            }
            let rule = self.update_rule("update_field", entity, field, value)?;
            match rule
                .and_then(|rule| rule.get("allow"))
                .and_then(Value::as_bool)
            {
                Some(true) => {}
                Some(false) => {
                    let description = self.update_rule_description(
                        "DENY update_field",
                        rule.expect("matched a rule"),
                    )?;
                    return Err(super::fault::crud_failure(
                        "update",
                        4,
                        format!(
                            "The field is not editable for this user: [{entity}.{field}]. {description}"
                        ),
                    ));
                }
                None if rule.is_none() => {
                    return Err(super::fault::crud_failure(
                        "update",
                        4,
                        format!("The field is not editable for this user: [{entity}.{field}]."),
                    ));
                }
                None => return Err(fault("Cannot evaluate permissions: invalid update rule")),
            }
        }
        Ok(())
    }

    /// Determine whether a field has an applicable conditional update rule.
    pub(super) fn has_update_condition(&self, entity: &str, entry: &Value) -> ReadResult<bool> {
        let field = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        Ok(self
            .update_rule("update_field_condition", entity, field, value)?
            .is_some())
    }

    /// Evaluate one conditional field rule against the record before that field is applied.
    pub(super) fn check_update_condition(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        entity: &str,
        id: i64,
        entry: &Value,
    ) -> ReadResult<()> {
        let has_retired_table = super::read::has_retired_table(database)?;
        let clock: String = database.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
        let entity_schema = schema
            .entities
            .get(entity)
            .ok_or_else(|| fault("Cannot evaluate permissions: entity schema is missing"))?;
        let field = entry
            .get("field_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Mutation field name must be a string"))?;
        let value = entry
            .get("value")
            .ok_or_else(|| fault("Mutation field value is missing"))?;
        let Some(rule) = self.update_rule("update_field_condition", entity, field, value)? else {
            return Ok(());
        };
        if rule.get("allow").and_then(Value::as_bool) != Some(false) {
            return Err(fault(
                "Cannot evaluate permissions: unsupported conditional update rule",
            ));
        }
        let raw = rule
            .get("retrieve_value")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Cannot evaluate permissions: missing update condition"))?;
        let mut filter: Value = serde_json::from_str(raw)
            .map_err(|_| fault("Cannot evaluate permissions: invalid update condition"))?;
        self.resolve_tokens(&mut filter)?;
        expand_id_of_entity(entity, &mut filter);
        let condition = compile_filter_value(
            schema,
            entity,
            entity_schema,
            &filter,
            &clock,
            has_retired_table,
        )?;
        if !Self::record_matches(database, entity, id, condition)? {
            let description = self.update_rule_description("update_field_condition", rule)?;
            return Err(super::fault::crud_failure(
                "update",
                4,
                format!(
                    "The field is not editable for this user: [{entity}.{field}]. {description}.  RULE: {raw}"
                ),
            ));
        }
        Ok(())
    }

    /// Check direct retirement or revival against the caller's visibility and retirement rules.
    pub(super) fn check_retire(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        entity: &str,
        id: i64,
        method: &str,
    ) -> ReadResult<()> {
        let verb = if method == "delete" {
            "deleted"
        } else {
            "revived"
        };
        if let Some(rule) = self.entity_rule(entity)? {
            return Err(super::fault::crud_failure(
                method,
                7,
                format!(
                    "Entity of type {entity} can not be accessed by this user. {}",
                    self.rule_description("see_entity", rule)?
                ),
            ));
        }
        super::read::register_read_functions(database)?;
        let has_retired_table = super::read::has_retired_table(database)?;
        let clock: String = database.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
        if !self.record_visible(schema, database, entity, id, &clock, has_retired_table)? {
            let code = if method == "delete" { 181 } else { 1801 };
            return Err(super::fault::crud_failure(
                method,
                code,
                "Entity can not be accessed by this user.".to_owned(),
            ));
        }
        let rule = self.rule("retire_entity", entity, None)?;
        match rule
            .and_then(|rule| rule.get("allow"))
            .and_then(Value::as_bool)
        {
            Some(true) => {}
            Some(false) => {
                let description =
                    self.rule_description("retire_entity", rule.expect("matched a rule"))?;
                return Err(super::fault::crud_failure(
                    method,
                    4,
                    format!(
                        "Entity of type {entity} can not be {verb} by this user. {description}"
                    ),
                ));
            }
            None if rule.is_none() => {
                return Err(super::fault::crud_failure(
                    method,
                    4,
                    format!("Entity of type {entity} can not be {verb} by this user."),
                ));
            }
            None => {
                return Err(fault(
                    "Cannot evaluate permissions: invalid retirement rule",
                ));
            }
        }
        if let Some(rule) = self.rule("retire_entity_condition", entity, None)? {
            if rule.get("allow").and_then(Value::as_bool) != Some(false) {
                return Err(fault(
                    "Cannot evaluate permissions: unsupported conditional retirement rule",
                ));
            }
            let raw = rule
                .get("retrieve_value")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    fault("Cannot evaluate permissions: missing retirement condition")
                })?;
            let mut filter: Value = serde_json::from_str(raw)
                .map_err(|_| fault("Cannot evaluate permissions: invalid retirement condition"))?;
            self.resolve_tokens(&mut filter)?;
            let entity_schema = schema
                .entities
                .get(entity)
                .ok_or_else(|| fault("Cannot evaluate permissions: entity schema is missing"))?;
            let condition = compile_filter_value(
                schema,
                entity,
                entity_schema,
                &filter,
                &clock,
                has_retired_table,
            )?;
            if !Self::record_matches(database, entity, id, condition)? {
                let role = self
                    .role
                    .get("display_name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| fault("Cannot evaluate permissions: role name is missing"))?;
                let rule_id = rule
                    .get("id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| fault("Cannot evaluate permissions: rule ID is missing"))?;
                let parameter = rule
                    .get("parameter_1")
                    .and_then(Value::as_str)
                    .unwrap_or("nil");
                let detail = format!(
                    "Entity {entity} {id} can not be {verb} by this user. Rule: {role} -- PermissionRule {rule_id}: retire_entity_condition FOR entity_type => {parameter}.  RULE: {raw}"
                );
                return Err(super::read::ReadError::Structured(Box::new(
                    super::fault::Fault {
                        code: 104,
                        omit_rpc_code: false,
                        message: format!("API {method}() CRUD ERROR #4.1: {detail}"),
                        summary: Some(detail),
                        field: None,
                        detail: None,
                        kind: super::fault::FaultKind::Crud,
                    },
                )));
            }
        }
        Ok(())
    }

    /// Compile record and project visibility without applying caller field rules.
    pub(super) fn condition(
        &self,
        schema: &schema::Schema,
        entity: &str,
        clock: &str,
        has_retired_table: bool,
    ) -> ReadResult<Option<SqlExpr>> {
        let conditional = if let Some(rule) = self.rule("see_entity_condition", entity, None)? {
            if rule.get("allow").and_then(Value::as_bool) != Some(false) {
                return Err(fault(
                    "Cannot evaluate permissions: unsupported conditional rule",
                ));
            }
            let raw = rule
                .get("retrieve_value")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    fault("Cannot evaluate permissions: missing visibility condition")
                })?;
            let mut filter: Value = serde_json::from_str(raw)
                .map_err(|_| fault("Cannot evaluate permissions: invalid visibility condition"))?;
            self.resolve_tokens(&mut filter)?;
            expand_id_of_entity(entity, &mut filter);
            if entity == "Page" {
                self.expand_page_visibility(schema, &mut filter)?;
            }
            let entity_schema = schema
                .entities
                .get(entity)
                .ok_or_else(|| fault("Cannot evaluate permissions: entity schema is missing"))?;
            Some(compile_filter_value(
                schema,
                entity,
                entity_schema,
                &filter,
                clock,
                has_retired_table,
            )?)
        } else {
            None
        };
        let project = self.project_condition(schema, entity, has_retired_table)?;
        Ok(match (conditional, project) {
            (Some(condition), Some(project)) => {
                let mut both = SqlExpr::raw("(");
                both.push_expr(condition);
                both.push_sql(") AND (");
                both.push_expr(project);
                both.push_sql(")");
                Some(both)
            }
            (condition, project) => condition.or(project),
        })
    }

    /// Read a global project rule, treating an absent rule as disabled.
    fn project_rule_enabled(&self, kind: &str) -> ReadResult<bool> {
        match self.rule(kind, "", None)? {
            None => Ok(false),
            Some(rule) => rule
                .get("allow")
                .and_then(Value::as_bool)
                .ok_or_else(|| fault("Cannot evaluate permissions: invalid project rule")),
        }
    }

    /// Restrict project-bearing types to the caller's assigned projects.
    pub(super) fn project_condition(
        &self,
        schema: &schema::Schema,
        entity: &str,
        has_retired_table: bool,
    ) -> ReadResult<Option<SqlExpr>> {
        if !self.project_rule_enabled("see_assigned_projects_only")? {
            return Ok(None);
        }
        let entity_schema = schema
            .entities
            .get(entity)
            .ok_or_else(|| fault("Cannot evaluate permissions: entity schema is missing"))?;
        let project_field = entity_schema.fields.get("project");
        let projectless_visible = match entity {
            "Project"
            | "Asset"
            | "Shot"
            | "Version"
            | "Sequence"
            | "Playlist"
            | "PublishedFile"
            | "ProjectUserConnection" => false,
            "Task" => self.project_rule_enabled("see_tasks_with_no_project")?,
            "Note" => false, // The enabled source rule still hid observed projectless Notes.
            "Attachment" | "EventLogEntry" | "Booking" | "WorkDayRule" | "Page" => true,
            _ if project_field.is_none()
                && entity_schema
                    .javascript_schema
                    .as_ref()
                    .and_then(|metadata| metadata.get("has_projects"))
                    .and_then(Value::as_bool)
                    != Some(true) =>
            {
                return Ok(None);
            }
            _ if project_field.is_some() => false,
            _ => {
                return Err(fault(format!(
                    "Cannot evaluate permissions: project restrictions for {entity} are not implemented"
                )));
            }
        };
        let actor_projects = schema
            .entities
            .get(&self.actor_type)
            .and_then(|actor| actor.fields.get("projects"))
            .ok_or_else(|| {
                fault("Cannot evaluate permissions: caller projects field is unavailable")
            })?;
        let route = multi_route(schema, &self.actor_type, "projects", actor_projects)?;
        let (project_type, project_id) = if entity == "Project" {
            (None, "t.id".to_owned())
        } else {
            let (kind, id) = project_field
                .and_then(|field| field.storage.entity_columns())
                .ok_or_else(|| {
                    fault("Cannot evaluate permissions: project field is unavailable")
                })?;
            (
                Some(format!("t.{}", schema::quote(kind))),
                format!("t.{}", schema::quote(id)),
            )
        };
        let mut membership = SqlExpr::raw(format!(
            "EXISTS (SELECT 1 FROM {} c WHERE c.{} = ",
            route_source(&route),
            schema::quote(route.source_type)
        ));
        membership.push_param(SqlValue::Text(self.actor_type.clone()));
        membership.push_sql(&format!(" AND c.{} = ", schema::quote(route.source_id)));
        membership.push_param(SqlValue::Integer(self.actor_id));
        membership.push_sql(&format!(
            " AND c.{} = 'Project' AND c.{} = {project_id}",
            schema::quote(route.target_type),
            schema::quote(route.target_id)
        ));
        if has_retired_table {
            membership.push_sql(&connection_visibility(&route, "c"));
        }
        membership.push_sql(")");
        if let Some(project_type) = project_type {
            let mut scoped = SqlExpr::raw("(");
            if projectless_visible {
                scoped.push_sql(&format!(
                    "({project_type} IS NULL AND {project_id} IS NULL) OR "
                ));
            }
            scoped.push_sql(&format!("({project_type} = 'Project' AND "));
            scoped.push_expr(membership);
            scoped.push_sql("))");
            Ok(Some(scoped))
        } else {
            Ok(Some(membership))
        }
    }

    /// Resolve verified caller tokens in a conditional filter.
    fn resolve_tokens(&self, value: &mut Value) -> ReadResult<()> {
        match value {
            Value::Object(object) => {
                if let Some(token) = object.get("valid").and_then(Value::as_str)
                    && token.starts_with("logged_in_user_token")
                {
                    match token {
                        "logged_in_user_token" => {
                            *value =
                                serde_json::json!({"type": self.actor_type, "id": self.actor_id});
                            return Ok(());
                        }
                        "logged_in_user_token.id" if object.contains_key("path") => {
                            if let Some(Value::Array(values)) = object.get_mut("values")
                                && values.len() == 1
                                && values[0].as_i64() == Some(0)
                            {
                                values[0] = Value::from(self.actor_id);
                            }
                        }
                        field_token
                            if field_token
                                .strip_prefix("logged_in_user_token.")
                                .is_some_and(|field| !field.is_empty())
                                && !object.contains_key("path") =>
                        {
                            return Ok(());
                        }
                        _ => {
                            return Err(fault(
                                "Cannot evaluate permissions: current-user field token is not implemented",
                            ));
                        }
                    }
                }
                for child in object.values_mut() {
                    self.resolve_tokens(child)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    self.resolve_tokens(child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Replace Page conditions on the computed `current_user_can_see` field
    /// with stored-field filters for the caller's role.
    ///
    /// Every non-admin source role hides Pages with `current_user_can_see is
    /// true`. Compared with the reference, a Page was hidden when it was an
    /// `admin` page and the role lacked `admin_ui_access`, or when its
    /// `entity_type` was hidden from the role or turned off by a `use_<entity>s`
    /// preference; project scoping applies
    /// separately. Some admin layout pages a manager role could not see remain
    /// unexplained.
    fn expand_page_visibility(&self, schema: &schema::Schema, value: &mut Value) -> ReadResult<()> {
        match value {
            Value::Object(object)
                if object.get("path").and_then(Value::as_str) == Some("current_user_can_see") =>
            {
                if object.get("relation").and_then(Value::as_str) != Some("is")
                    || object.get("values") != Some(&serde_json::json!([true]))
                {
                    return Err(fault(
                        "Cannot evaluate permissions: unsupported current_user_can_see condition",
                    ));
                }
                let visible: Vec<Value> = schema
                    .entities
                    .keys()
                    .filter(|name| {
                        !self.disabled_entities.contains(name)
                            && matches!(self.entity_rule(name), Ok(None))
                    })
                    .map(|name| Value::from(name.as_str()))
                    .collect();
                let mut conditions = vec![serde_json::json!({
                    "logical_operator": "or",
                    "conditions": [
                        {"path": "entity_type", "relation": "is", "values": [null]},
                        {"path": "entity_type", "relation": "in", "values": visible},
                    ],
                })];
                if !self.allows("admin_ui_access")? {
                    conditions.push(
                        serde_json::json!({"path": "admin", "relation": "is_not", "values": [true]}),
                    );
                }
                *value = serde_json::json!({"logical_operator": "and", "conditions": conditions});
            }
            Value::Object(object) => {
                for child in object.values_mut() {
                    self.expand_page_visibility(schema, child)?;
                }
            }
            Value::Array(values) => {
                for child in values {
                    self.expand_page_visibility(schema, child)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Tell whether the caller can see one record: its entity type and any
    /// record condition, evaluated on `database` at the current time.
    pub(super) fn can_view(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        entity: &str,
        id: i64,
    ) -> ReadResult<bool> {
        super::read::register_read_functions(database)?;
        let has_retired_table = super::read::has_retired_table(database)?;
        let clock: String = database.query_row("SELECT datetime('now')", [], |row| row.get(0))?;
        self.record_visible(schema, database, entity, id, &clock, has_retired_table)
    }

    /// Check a linked record against type and conditional visibility rules.
    pub(super) fn record_visible(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        entity: &str,
        id: i64,
        clock: &str,
        has_retired_table: bool,
    ) -> ReadResult<bool> {
        if self.entity_rule(entity)?.is_some() {
            return Ok(false);
        }
        let Some(condition) = self.condition(schema, entity, clock, has_retired_table)? else {
            return Ok(true);
        };
        Self::record_matches(database, entity, id, condition)
    }

    /// Evaluate a compiled condition against one record on the current transaction.
    fn record_matches(
        database: &Connection,
        entity: &str,
        id: i64,
        condition: SqlExpr,
    ) -> ReadResult<bool> {
        let mut query = SqlExpr::raw(format!(
            "SELECT EXISTS(SELECT 1 FROM {} t WHERE t.id = ? AND (",
            schema::quote(entity)
        ));
        query.params.push(SqlValue::Integer(id));
        query.push_expr(condition);
        query.push_sql("))");
        Ok(database.query_row(
            &query.sql,
            rusqlite::params_from_iter(&query.params),
            |row| row.get(0),
        )?)
    }

    /// Remove hidden target records from a multi-entity value.
    pub(super) fn filter_links(
        &self,
        schema: &schema::Schema,
        database: &Connection,
        value: &mut Value,
        clock: &str,
        has_retired_table: bool,
    ) -> ReadResult<()> {
        let Some(items) = value.as_array_mut() else {
            return Ok(());
        };
        let mut visible = Vec::with_capacity(items.len());
        for item in std::mem::take(items) {
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .ok_or_else(|| fault("Cannot evaluate permissions: invalid linked entity type"))?;
            let id = item
                .get("id")
                .and_then(Value::as_i64)
                .ok_or_else(|| fault("Cannot evaluate permissions: invalid linked entity ID"))?;
            if self.record_visible(schema, database, kind, id, clock, has_retired_table)? {
                visible.push(item);
            }
        }
        *items = visible;
        Ok(())
    }

    /// Check whether a field may be returned or used in a filter.
    pub(super) fn field_visible(&self, entity: &str, field: &str) -> ReadResult<bool> {
        if field == "id" {
            return Ok(true);
        }
        let rule = self
            .rule("see_field", entity, Some(field))?
            .ok_or_else(|| {
                fault("Cannot evaluate permissions: field visibility rule is missing")
            })?;
        rule.get("allow")
            .and_then(Value::as_bool)
            .ok_or_else(|| fault("Cannot evaluate permissions: invalid field visibility rule"))
    }

    /// Check every field in a returned or filtered dotted path.
    pub(super) fn path_visible(&self, entity: &str, path: &str) -> ReadResult<bool> {
        let parts: Vec<&str> = path.split('.').collect();
        let mut owner = entity;
        for (index, field) in parts.iter().enumerate().step_by(2) {
            if !self.field_visible(owner, field)? {
                return Ok(false);
            }
            if let Some(target) = parts.get(index + 1) {
                owner = target;
            }
        }
        Ok(true)
    }

    /// Format the source server's direct entity-read denial.
    pub(super) fn entity_fault(
        &self,
        entity: &str,
        rule: &Value,
    ) -> ReadResult<super::read::ReadError> {
        Ok(super::fault::crud_failure(
            "read",
            1,
            format!(
                "Entity of type {entity} can not be accessed by this user. {}",
                self.rule_description("see_entity", rule)?
            ),
        ))
    }

    /// Format the entity visibility denial returned by a summary request.
    pub(super) fn summary_entity_fault(
        &self,
        entity: &str,
        rule: &Value,
    ) -> ReadResult<super::read::ReadError> {
        let message = format!(
            "Entity of type {entity} can not be accessed by this user. {}",
            self.rule_description("see_entity", rule)?
        );
        Ok(super::read::ReadError::Structured(Box::new(
            super::fault::Fault {
                code: 104,
                omit_rpc_code: false,
                message: message.clone(),
                summary: Some(message),
                field: None,
                detail: None,
                kind: super::fault::FaultKind::Crud,
            },
        )))
    }

    /// Format the matching entity rule included in an access-denial fault.
    fn rule_description(&self, kind: &str, rule: &Value) -> ReadResult<String> {
        let role = self
            .role
            .get("display_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Cannot evaluate permissions: role name is missing"))?;
        let id = rule
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| fault("Cannot evaluate permissions: rule ID is missing"))?;
        let parameter = rule
            .get("parameter_1")
            .and_then(Value::as_str)
            .unwrap_or("nil");
        Ok(format!(
            "Rule: {role} -- PermissionRule {id}: DENY {kind} FOR entity_type => {parameter}"
        ))
    }

    /// Format the parameterized field rule used in update-denial faults.
    fn update_rule_description(&self, kind: &str, rule: &Value) -> ReadResult<String> {
        let role = self
            .role
            .get("display_name")
            .and_then(Value::as_str)
            .ok_or_else(|| fault("Cannot evaluate permissions: role name is missing"))?;
        let id = rule
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| fault("Cannot evaluate permissions: rule ID is missing"))?;
        let parameter = |key| rule.get(key).and_then(Value::as_str).unwrap_or("");
        Ok(format!(
            "Rule: {role} -- PermissionRule {id}: {kind} FOR entity_type => {}, field_name => {}, field_value => {}",
            parameter("parameter_1"),
            parameter("parameter_2"),
            parameter("parameter_3")
        ))
    }
}

/// Rewrite `id_of_entity` conditions, which only stored rules may use, as ID filters.
///
/// The stock roles use it to let people edit only their own HumanUser record.
/// A link to another type, such as a script caller, matches no record.
fn expand_id_of_entity(entity: &str, value: &mut Value) {
    match value {
        Value::Object(object)
            if object.get("relation").and_then(Value::as_str) == Some("id_of_entity") =>
        {
            let mut ids: Vec<Value> = object
                .get("values")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|link| link.get("type").and_then(Value::as_str) == Some(entity))
                .filter_map(|link| link.get("id").cloned())
                .collect();
            if ids.is_empty() {
                ids.push(Value::from(0));
            }
            object.insert("relation".to_owned(), Value::from("in"));
            object.insert("values".to_owned(), Value::Array(ids));
        }
        Value::Object(object) => object
            .values_mut()
            .for_each(|child| expand_id_of_entity(entity, child)),
        Value::Array(values) => values
            .iter_mut()
            .for_each(|child| expand_id_of_entity(entity, child)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    //! Check rule precedence and condition rewriting against reference observations.

    use serde_json::{Value, json};

    use super::ReadPermissions;
    use crate::schema::{Entity, Schema};

    /// Build a caller whose role has these `(rule_type, rules)` groups, in stored order.
    fn caller(groups: Value) -> ReadPermissions {
        let groups = groups
            .as_object()
            .expect("groups are an object")
            .iter()
            .map(|(rule_type, rules)| json!({"rule_type": rule_type, "rules": rules}))
            .collect::<Vec<_>>();
        ReadPermissions {
            role: json!({"set_id": 1, "code": "role", "display_name": "Role", "rule_groups": groups}),
            actor_type: "HumanUser".to_owned(),
            actor_id: 42,
            disabled_entities: vec!["Shot".to_owned()],
        }
    }

    /// Read a selected rule's ID.
    fn id(rule: Option<&Value>) -> Option<i64> {
        rule.and_then(|rule| rule.get("id")).and_then(Value::as_i64)
    }

    /// A claimed caller with no user record gets full permissions only when
    /// authentication is off; with it on, the missing caller still faults.
    #[test]
    fn unknown_caller_is_unrestricted_only_without_authentication() {
        use crate::shotgun_api::{identity::Claim, write::initialize_actor};

        let database = rusqlite::Connection::open_in_memory().unwrap();
        database
            .execute_batch(
                "CREATE TABLE _fake_sg_permission_roles (set_id INTEGER, entity_type TEXT);",
            )
            .unwrap();
        let schema = Schema::default();
        for claim in [Claim::human("nobody"), Claim::script("nobody")] {
            let unchecked = claim.clone().checked_if(false);
            initialize_actor(&schema, &database, Some(&unchecked)).unwrap();
            assert!(ReadPermissions::load(&schema, &database).unwrap().is_none());
            database
                .execute_batch(
                    "DROP TABLE temp._fake_sg_actor; DROP TABLE temp._fake_sg_unchecked_caller;",
                )
                .unwrap();

            let checked = claim.checked_if(true);
            initialize_actor(&schema, &database, Some(&checked)).unwrap();
            let Err(error) = ReadPermissions::load(&schema, &database) else {
                panic!("a checked caller without a record must not be unrestricted");
            };
            assert!(format!("{error:?}").contains("caller is not present"));
            database
                .execute_batch("DROP TABLE temp._fake_sg_actor;")
                .unwrap();
        }
    }

    /// Entity rules beat wildcards, field rules beat entity rules, and the
    /// first of equally specific rules (a denial, in stored order) wins.
    #[test]
    fn rules_follow_specificity_then_stored_order() {
        let permissions = caller(json!({
            "see_entity": [
                {"id": 1, "allow": false, "parameter_1": "Asset"},
                {"id": 2, "allow": true, "parameter_1": "Asset"},
                {"id": 3, "allow": true, "parameter_1": null},
            ],
            "see_field": [
                {"id": 4, "allow": false, "parameter_1": "Asset", "parameter_2": "code"},
                {"id": 5, "allow": true, "parameter_1": "Asset", "parameter_2": null},
                {"id": 6, "allow": true, "parameter_1": null, "parameter_2": "code"},
            ],
        }));
        assert_eq!(
            id(permissions.rule("see_entity", "Asset", None).unwrap()),
            Some(1)
        );
        assert_eq!(
            id(permissions.rule("see_entity", "Shot", None).unwrap()),
            Some(3)
        );
        assert_eq!(
            id(permissions
                .rule("see_field", "Asset", Some("code"))
                .unwrap()),
            Some(4)
        );
        assert_eq!(
            id(permissions
                .rule("see_field", "Asset", Some("name"))
                .unwrap()),
            Some(5)
        );
        assert_eq!(
            id(permissions.rule("see_field", "Shot", Some("code")).unwrap()),
            Some(6)
        );
        assert!(
            permissions
                .rule("create_entity", "Asset", None)
                .unwrap()
                .is_none()
        );
    }

    /// Value rules beat field rules, which beat entity rules; ties keep the first.
    #[test]
    fn update_rules_prefer_values_then_fields() {
        let permissions = caller(json!({
            "update_field": [
                {"id": 1, "allow": false, "parameter_1": "Asset", "parameter_2": "sg_status_list",
                 "parameter_3": "fin"},
                {"id": 2, "allow": false, "parameter_1": "Asset", "parameter_2": "code",
                 "parameter_3": null},
                {"id": 3, "allow": true, "parameter_1": "Asset", "parameter_2": "code",
                 "parameter_3": null},
                {"id": 4, "allow": true, "parameter_1": "Asset", "parameter_2": null,
                 "parameter_3": null},
            ],
        }));
        let rule = |field, value: Value| {
            id(permissions
                .update_rule("update_field", "Asset", field, &value)
                .unwrap())
        };
        assert_eq!(rule("sg_status_list", json!("fin")), Some(1));
        assert_eq!(rule("sg_status_list", json!("ip")), Some(4));
        assert_eq!(rule("code", json!("x")), Some(2));
    }

    /// Generic entity checks ignore field-specific rules and refuse without a rule.
    #[test]
    fn entity_allows_uses_rules_without_fields() {
        let permissions = caller(json!({
            "update_field": [
                {"id": 1, "allow": true, "parameter_1": "DisplayColumn", "parameter_2": "name",
                 "parameter_3": null},
                {"id": 2, "allow": false, "parameter_1": "DisplayColumn", "parameter_2": null,
                 "parameter_3": null},
                {"id": 3, "allow": true, "parameter_1": null, "parameter_2": null,
                 "parameter_3": null},
            ],
        }));
        assert!(
            !permissions
                .entity_allows("update_field", "DisplayColumn")
                .unwrap()
        );
        assert!(permissions.entity_allows("update_field", "Asset").unwrap());
        assert!(!permissions.entity_allows("create_entity", "Asset").unwrap());
    }

    /// Current-user tokens resolve as observed: plain tokens become the caller's
    /// link, `.id` replaces only a sole zero, and field tokens in values stay literal.
    #[test]
    fn tokens_resolve_like_the_source() {
        let permissions = caller(json!({}));
        let mut filter = json!({"logical_operator": "and", "conditions": [
            {"path": "created_by", "relation": "is",
             "values": [{"type": "HumanUser", "id": 0, "valid": "logged_in_user_token"}]},
            {"path": "sg_number", "relation": "is", "values": [0],
             "valid": "logged_in_user_token.id"},
            {"path": "sg_number", "relation": "in", "values": [0, 0],
             "valid": "logged_in_user_token.id"},
            {"path": "sg_link", "relation": "is",
             "values": [{"type": "HumanUser", "id": 7, "valid": "logged_in_user_token.department"}]},
        ]});
        permissions.resolve_tokens(&mut filter).unwrap();
        let conditions = &filter["conditions"];
        assert_eq!(
            conditions[0]["values"],
            json!([{"type": "HumanUser", "id": 42}])
        );
        assert_eq!(conditions[1]["values"], json!([42]));
        assert_eq!(conditions[2]["values"], json!([0, 0]));
        assert_eq!(conditions[3]["values"][0]["id"], json!(7));
        let mut unknown = json!({"path": "x", "relation": "is", "values": [1],
                                 "valid": "logged_in_user_token.department"});
        assert!(permissions.resolve_tokens(&mut unknown).is_err());
    }

    /// The Page `current_user_can_see` condition becomes stored-field filters.
    #[test]
    fn page_visibility_expands_to_admin_and_entity_filters() {
        let permissions = caller(json!({
            "see_entity": [
                {"id": 1, "allow": true, "parameter_1": null},
                {"id": 2, "allow": false, "parameter_1": "Task"},
            ],
        }));
        let mut schema = Schema::default();
        for name in ["Asset", "Shot", "Task"] {
            schema.entities.insert(name.to_owned(), Entity::default());
        }
        let mut filter =
            json!({"path": "current_user_can_see", "relation": "is", "values": [true]});
        permissions
            .expand_page_visibility(&schema, &mut filter)
            .unwrap();
        assert_eq!(
            filter,
            json!({"logical_operator": "and", "conditions": [
                {"logical_operator": "or", "conditions": [
                    {"path": "entity_type", "relation": "is", "values": [null]},
                    {"path": "entity_type", "relation": "in", "values": ["Asset"]},
                ]},
                {"path": "admin", "relation": "is_not", "values": [true]},
            ]})
        );
        let mut negated =
            json!({"path": "current_user_can_see", "relation": "is", "values": [false]});
        assert!(
            permissions
                .expand_page_visibility(&schema, &mut negated)
                .is_err()
        );
    }

    /// Match only links of the filtered type, and nothing for any other caller.
    #[test]
    fn id_of_entity_matches_only_its_own_type() {
        for (kind, ids) in [("HumanUser", json!([7])), ("ApiUser", json!([0]))] {
            let mut filter = json!({"logical_operator": "and", "conditions": [
                {"path": "id", "relation": "id_of_entity", "values": [{"type": kind, "id": 7}]},
            ]});
            super::expand_id_of_entity("HumanUser", &mut filter);
            assert_eq!(
                filter["conditions"][0],
                json!({"path": "id", "relation": "in", "values": ids})
            );
        }
    }
}
