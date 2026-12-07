//! A port of the ActiveSupport inflections the REST API uses to read entity paths.
//!
//! The reference server accepts loose entity names in REST paths (`assets`,
//! `HumanUsers`, `event_log_entrys`) by comparing
//! `camelize(singularize(underscore(path)))` with each type's
//! `camelize(underscore(Type))`. This module ports the three Ruby methods with
//! ActiveSupport's default English rules (no acronyms) so fake-sg accepts and
//! rejects exactly the same names. Output links never use it: they read the
//! clone's stored plural through `schema::Entity` accessors instead.

/// Port `ActiveSupport::Inflector#underscore` with no acronyms defined.
///
/// Words without capitals, dashes, or `::` are returned unchanged, as in Ruby.
/// Otherwise `::` becomes `/`, an underscore separates a capital from a
/// following capitalized word and a lowercase letter or digit from a following
/// capital, dashes become underscores, and the result is lowercased.
pub(super) fn underscore(word: &str) -> String {
    if !word.contains(|c: char| c.is_ascii_uppercase() || c == '-') && !word.contains("::") {
        return word.to_owned();
    }
    let chars: Vec<char> = word.replace("::", "/").chars().collect();
    let mut result = String::with_capacity(chars.len() + 4);
    for (index, &current) in chars.iter().enumerate() {
        result.push(current);
        let next = chars.get(index + 1).copied();
        let after = chars.get(index + 2).copied();
        let before_capitalized_word = current.is_ascii_uppercase()
            && next.is_some_and(|c| c.is_ascii_uppercase())
            && after.is_some_and(|c| c.is_ascii_lowercase());
        let before_capital = (current.is_ascii_lowercase() || current.is_ascii_digit())
            && next.is_some_and(|c| c.is_ascii_uppercase());
        if before_capitalized_word || before_capital {
            result.push('_');
        }
    }
    result.replace('-', "_").to_lowercase()
}

/// Port `ActiveSupport::Inflector#camelize` with an uppercase first letter.
///
/// The leading run of lowercase letters and digits is capitalized, then each
/// `_` or `/` and the alphanumeric run after it become that run capitalized
/// (the `/` is kept and finally becomes `::`). An underscore before a digit
/// run therefore disappears: `custom_entity_10` becomes `CustomEntity10`.
pub(super) fn camelize(term: &str) -> String {
    let leading = term
        .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit()))
        .unwrap_or(term.len());
    let string = format!("{}{}", capitalize(&term[..leading]), &term[leading..]);
    let mut result = String::with_capacity(string.len());
    let mut rest = string.as_str();
    while let Some(position) = rest.find(['_', '/']) {
        result.push_str(&rest[..position]);
        if rest.as_bytes()[position] == b'/' {
            result.push('/');
        }
        let after = &rest[position + 1..];
        let run = after
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(after.len());
        result.push_str(&capitalize(&after[..run]));
        rest = &after[run..];
    }
    result.push_str(rest);
    result.replace('/', "::")
}

/// Port Ruby's `String#capitalize`: uppercase the first character, lowercase the rest.
fn capitalize(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    }
}

/// ActiveSupport's default uncountable English words.
const UNCOUNTABLES: [&str; 10] = [
    "equipment",
    "information",
    "rice",
    "money",
    "species",
    "series",
    "fish",
    "sheep",
    "jeans",
    "police",
];

/// Port `ActiveSupport::Inflector#singularize` with the default English rules.
///
/// Uncountable words are returned unchanged. Otherwise the singular rules are
/// tried newest first, as ActiveSupport stores them, and the first one that
/// matches is applied once. Matching ignores ASCII case; captured text keeps
/// its case and replacement text is lowercase, as in the Ruby rules.
pub(super) fn singularize(word: &str) -> String {
    if word.is_empty() || is_uncountable(word) {
        return word.to_owned();
    }
    let lower = word.to_ascii_lowercase();
    for rule in SINGULAR_RULES {
        if let Some(result) = rule.apply(word, &lower) {
            return result;
        }
    }
    word.to_owned()
}

/// Match Ruby's `/\b#{word}\Z/i` uncountable check, where `_` is a word character.
fn is_uncountable(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    UNCOUNTABLES.iter().any(|uncountable| {
        lower.strip_suffix(uncountable).is_some_and(|before| {
            !before
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    })
}

/// One ActiveSupport singular rule, written without a regular expression engine.
enum Rule {
    /// `/(stem)tail$/i` for any listed stem and tail: keep the stem and append `replacement`.
    Suffix {
        stems: &'static [&'static str],
        tails: &'static [&'static str],
        replacement: &'static str,
    },
    /// `/^(stem)tail$/i` matching the whole word: keep the stem and append `replacement`.
    Whole {
        stems: &'static [&'static str],
        tails: &'static [&'static str],
        replacement: &'static str,
    },
    /// `/([^excluded])tail$/i`: keep the one preceding character and append `replacement`.
    AfterNot {
        excluded: &'static str,
        tail: &'static str,
        replacement: &'static str,
    },
    /// `/^(ox)en/i`, the only rule not anchored at the end: drop `en` after a leading `ox`.
    OxenPrefix,
}

impl Rule {
    /// Apply the rule to `word` (matched through its lowercase copy), or return `None`.
    fn apply(&self, word: &str, lower: &str) -> Option<String> {
        match self {
            Self::Suffix {
                stems,
                tails,
                replacement,
            } => {
                // The leftmost regex match is the longest matching suffix.
                let (start, stem) = stems
                    .iter()
                    .flat_map(|stem| tails.iter().map(move |tail| (*stem, *tail)))
                    .filter_map(|(stem, tail)| {
                        let suffix = format!("{stem}{tail}");
                        lower
                            .ends_with(&suffix)
                            .then(|| (lower.len() - suffix.len(), stem.len()))
                    })
                    .min_by_key(|(start, _)| *start)?;
                Some(format!("{}{replacement}", &word[..start + stem]))
            }
            Self::Whole {
                stems,
                tails,
                replacement,
            } => stems.iter().find_map(|stem| {
                let tail = lower.strip_prefix(stem)?;
                tails
                    .contains(&tail)
                    .then(|| format!("{}{replacement}", &word[..stem.len()]))
            }),
            Self::AfterNot {
                excluded,
                tail,
                replacement,
            } => {
                let before = lower.strip_suffix(tail)?;
                let kept = before.chars().next_back()?;
                (!excluded.contains(kept))
                    .then(|| format!("{}{replacement}", &word[..before.len()]))
            }
            Self::OxenPrefix => lower
                .starts_with("oxen")
                .then(|| format!("{}{}", &word[..2], &word[4..])),
        }
    }
}

/// Shorthand for an end-anchored rule with one stem group and literal tails.
const fn suffix(
    stems: &'static [&'static str],
    tails: &'static [&'static str],
    replacement: &'static str,
) -> Rule {
    Rule::Suffix {
        stems,
        tails,
        replacement,
    }
}

/// ActiveSupport's singular rules in the order it tries them (last defined first).
///
/// Irregular pairs (`person`/`people`, `man`/`men`, `child`/`children`,
/// `sex`/`sexes`, `move`/`moves`, `zombie`/`zombies`) each add two rules that
/// keep the first letter and rewrite the rest.
const SINGULAR_RULES: &[Rule] = &[
    suffix(&["z"], &["ombies"], "ombie"),
    suffix(&["z"], &["ombie"], "ombie"),
    suffix(&["m"], &["oves"], "ove"),
    suffix(&["m"], &["ove"], "ove"),
    suffix(&["s"], &["exes"], "ex"),
    suffix(&["s"], &["ex"], "ex"),
    suffix(&["c"], &["hildren"], "hild"),
    suffix(&["c"], &["hild"], "hild"),
    suffix(&["m"], &["en"], "an"),
    suffix(&["m"], &["an"], "an"),
    suffix(&["p"], &["eople"], "erson"),
    suffix(&["p"], &["erson"], "erson"),
    suffix(&["database"], &["s"], ""),
    suffix(&["quiz"], &["zes"], ""),
    suffix(&["matr"], &["ices"], "ix"),
    suffix(&["vert", "ind"], &["ices"], "ex"),
    Rule::OxenPrefix,
    suffix(&["alias", "status"], &["es", ""], ""),
    suffix(&["octop", "vir"], &["us", "i"], "us"),
    Rule::Whole {
        stems: &["a"],
        tails: &["xis", "xes"],
        replacement: "xis",
    },
    suffix(&["cris", "test"], &["is", "es"], "is"),
    suffix(&["shoe"], &["s"], ""),
    suffix(&["o"], &["es"], ""),
    suffix(&["bus"], &["es", ""], ""),
    Rule::Whole {
        stems: &["m", "l"],
        tails: &["ice"],
        replacement: "ouse",
    },
    suffix(&["x", "ch", "ss", "sh"], &["es"], ""),
    suffix(&["m"], &["ovies"], "ovie"),
    suffix(&["s"], &["eries"], "eries"),
    // `/([^aeiouy]|qu)ies$/i`: a `u` after `q` also keeps its prefix.
    suffix(&["qu"], &["ies"], "y"),
    Rule::AfterNot {
        excluded: "aeiouy",
        tail: "ies",
        replacement: "y",
    },
    suffix(&["l", "r"], &["ves"], "f"),
    suffix(&["tive"], &["s"], ""),
    suffix(&["hive"], &["s"], ""),
    Rule::AfterNot {
        excluded: "f",
        tail: "ves",
        replacement: "fe",
    },
    Rule::Whole {
        stems: &["analy"],
        tails: &["sis", "ses"],
        replacement: "sis",
    },
    suffix(
        &[
            "analy", "ba", "diagno", "parenthe", "progno", "synop", "the",
        ],
        &["sis", "ses"],
        "sis",
    ),
    suffix(&["t", "i"], &["a"], "um"),
    suffix(&["n"], &["ews"], "ews"),
    suffix(&["ss"], &[""], ""),
    suffix(&[""], &["s"], ""),
];

/// Return whether a path segment can name an entity type at all.
///
/// The reference routes entity names made only of ASCII letters, digits, and
/// underscores. Other segments, such as spaced or dashed names, never reach
/// entity lookup and get the generic unknown-route response.
pub(super) fn is_entity_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// Resolve a REST entity path segment to the entity type it names, if any.
///
/// Only types that `GET /schema` lists are routable: those with official
/// metadata whose `use_<plural>` site preference is not turned off. A segment
/// names a type when `camelize(singularize(underscore(segment)))` equals the
/// type's `camelize(underscore(Type))`, which is how the reference accepts
/// `assets`, `HumanUsers`, and `event_log_entrys` alike.
pub(super) fn resolve_entity_type<'a>(
    schema: &'a crate::schema::Schema,
    preferences: &crate::preferences::SitePreferences,
    segment: &str,
) -> Option<&'a str> {
    if !is_entity_segment(segment) {
        return None;
    }
    let wanted = camelize(&singularize(&underscore(segment)));
    schema
        .entities
        .iter()
        .filter(|(name, entity)| {
            entity.official_schema.is_some() && preferences.is_entity_enabled(name)
        })
        .map(|(name, _)| name.as_str())
        .find(|name| camelize(&underscore(name)) == wanted)
}

#[cfg(test)]
mod tests {
    //! Check the port against ActiveSupport's documented results.

    use serde_json::json;

    use super::*;
    use crate::{
        preferences::SitePreferences,
        schema::{Entity, Schema},
    };

    /// Build a schema whose listed types have official metadata, plus one internal type.
    fn schema(names: &[&str]) -> Schema {
        let mut schema = Schema::default();
        for name in names {
            schema.entities.insert(
                (*name).to_owned(),
                Entity {
                    official_schema: Some(json!({"name": {"value": name}})),
                    ..Entity::default()
                },
            );
        }
        schema
            .entities
            .insert("AppWelcome".to_owned(), Entity::default());
        schema
    }

    /// Resolve loose names to listed types and reject internal or malformed names.
    #[test]
    fn entity_paths_resolve_to_listed_types() {
        let schema = schema(&["Asset", "HumanUser"]);
        let preferences = SitePreferences::default();
        for (segment, expected) in [
            ("assets", Some("Asset")),
            ("Asset", Some("Asset")),
            ("humanUsers", Some("HumanUser")),
            ("humanuser", None),
            ("human-users", None),
            ("AppWelcome", None),
            ("app_welcomes", None),
            ("", None),
        ] {
            assert_eq!(
                resolve_entity_type(&schema, &preferences, segment),
                expected,
                "{segment}"
            );
        }
    }

    /// Accept and reject exactly the entity paths the reference did (plan §2.5).
    #[test]
    fn reference_path_matrix() {
        let schema = schema(&[
            "Asset",
            "HumanUser",
            "EventLogEntry",
            "Software",
            "Status",
            "Reply",
            "Version_sg_deliveries_Connection",
            "CustomNonProjectEntity01",
            "CustomEntity10",
            "WorkDayRule",
        ]);
        let preferences = SitePreferences::default();
        for (segment, expected) in [
            ("assets", "Asset"),
            ("Assets", "Asset"),
            ("asset", "Asset"),
            ("Asset", "Asset"),
            ("human_users", "HumanUser"),
            ("HumanUsers", "HumanUser"),
            ("humanUsers", "HumanUser"),
            ("HUMAN_USERS", "HumanUser"),
            ("Human_User", "HumanUser"),
            ("human_user", "HumanUser"),
            ("event_log_entries", "EventLogEntry"),
            ("EventLogEntries", "EventLogEntry"),
            ("EVENT_LOG_ENTRIES", "EventLogEntry"),
            ("event_log_entry", "EventLogEntry"),
            ("event_log_entrys", "EventLogEntry"),
            ("event_log_entry_s", "EventLogEntry"),
            ("softwares", "Software"),
            ("statuses", "Status"),
            ("status", "Status"),
            ("Replies", "Reply"),
            (
                "version_sg_deliveries_connections",
                "Version_sg_deliveries_Connection",
            ),
            (
                "Version_sg_deliveries_Connection",
                "Version_sg_deliveries_Connection",
            ),
            ("custom_non_project_entity01s", "CustomNonProjectEntity01"),
            ("custom_non_project_entity_01s", "CustomNonProjectEntity01"),
            ("custom_non_project_entity_01", "CustomNonProjectEntity01"),
            ("CustomNonProjectEntity01s", "CustomNonProjectEntity01"),
            ("customNonProjectEntity01", "CustomNonProjectEntity01"),
            ("CUSTOM_NON_PROJECT_ENTITY01S", "CustomNonProjectEntity01"),
            ("custom_entity10s", "CustomEntity10"),
            ("custom_entity_10s", "CustomEntity10"),
            ("custom_entity_10", "CustomEntity10"),
            ("CustomEntity10s", "CustomEntity10"),
        ] {
            assert_eq!(
                resolve_entity_type(&schema, &preferences, segment),
                Some(expected),
                "{segment}"
            );
        }
        for segment in [
            "humanuser",
            "Human-Users",
            "human-users",
            "human users",
            "event_log_entries_",
            "entrys",
            "statuss",
            "human_userses",
            "workdayrule",
            "custom_non_project_entities01",
            "customentity10",
            "nonsense",
        ] {
            assert_eq!(
                resolve_entity_type(&schema, &preferences, segment),
                None,
                "{segment}"
            );
        }
    }

    /// Treat types disabled by their `use_<plural>` preference as unroutable.
    #[test]
    fn disabled_types_are_not_routable() {
        let schema = schema(&["CustomEntity10"]);
        let preferences = |enabled: bool| {
            let mut values = serde_json::Map::new();
            values.insert("use_custom_entity10s".to_owned(), json!(enabled));
            SitePreferences::from_preferences_read_fallback(&values)
        };
        assert_eq!(
            resolve_entity_type(&schema, &preferences(true), "custom_entity10s"),
            Some("CustomEntity10")
        );
        assert_eq!(
            resolve_entity_type(&schema, &preferences(false), "custom_entity10s"),
            None
        );
    }

    /// Insert separators where Rails does and leave plain words untouched.
    #[test]
    fn underscore_matches_active_support() {
        for (word, expected) in [
            ("ActiveModel", "active_model"),
            ("ActiveModel::Errors", "active_model/errors"),
            ("HumanUsers", "human_users"),
            ("humanUsers", "human_users"),
            ("HUMAN_USERS", "human_users"),
            ("Human_User", "human_user"),
            ("Human-Users", "human_users"),
            ("HTMLTidy", "html_tidy"),
            ("CustomNonProjectEntity01s", "custom_non_project_entity01s"),
            (
                "Version_sg_deliveries_Connection",
                "version_sg_deliveries_connection",
            ),
            ("Entity01Name", "entity01_name"),
            ("already_plain", "already_plain"),
            ("", ""),
        ] {
            assert_eq!(underscore(word), expected, "{word}");
        }
    }

    /// Capitalize each segment and drop underscores, including before digits.
    #[test]
    fn camelize_matches_active_support() {
        for (term, expected) in [
            ("active_model", "ActiveModel"),
            ("active_model/errors", "ActiveModel::Errors"),
            ("custom_entity_10", "CustomEntity10"),
            ("custom_entity10", "CustomEntity10"),
            ("event_log_entry_", "EventLogEntry"),
            (
                "Version_sg_deliveries_Connection",
                "VersionSgDeliveriesConnection",
            ),
            ("HUMAN_USER", "HUMANUser"),
            ("human__user", "HumanUser"),
            ("", ""),
        ] {
            assert_eq!(camelize(term), expected, "{term}");
        }
    }

    /// Apply the first matching singular rule, irregulars, and uncountables.
    #[test]
    fn singularize_matches_active_support() {
        for (word, expected) in [
            ("assets", "asset"),
            ("statuses", "status"),
            ("status", "status"),
            ("statuss", "statuss"),
            ("replies", "reply"),
            ("Replies", "Reply"),
            ("event_log_entries", "event_log_entry"),
            ("event_log_entrys", "event_log_entry"),
            ("event_log_entry_s", "event_log_entry_"),
            ("softwares", "software"),
            ("software", "software"),
            ("mocap_passes", "mocap_pass"),
            ("deliveries", "delivery"),
            ("launches", "launch"),
            ("asset_libraries", "asset_library"),
            ("task_dependencies", "task_dependency"),
            ("human_userses", "human_userse"),
            ("custom_entities01", "custom_entities01"),
            ("people", "person"),
            ("salesmen", "salesman"),
            ("children", "child"),
            ("oxen", "ox"),
            ("axes", "axis"),
            ("mice", "mouse"),
            ("matrices", "matrix"),
            ("indices", "index"),
            ("octopi", "octopus"),
            ("quizzes", "quiz"),
            ("queries", "query"),
            ("wolves", "wolf"),
            ("knives", "knife"),
            ("analyses", "analysis"),
            ("diagnoses", "diagnosis"),
            ("data", "datum"),
            ("news", "news"),
            ("movies", "movie"),
            ("buses", "bus"),
            ("shoes", "shoe"),
            ("tomatoes", "tomato"),
            ("series", "series"),
            ("sheep", "sheep"),
            ("black_sheep", "black_sheep"),
            ("sheep_series", "sheep_series"),
            ("fishes", "fish"),
            ("", ""),
        ] {
            assert_eq!(singularize(word), expected, "{word}");
        }
    }
}
