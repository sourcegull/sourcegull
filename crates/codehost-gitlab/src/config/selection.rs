//! Edits of a GitLab connection's project, group and exclusion lists.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json, value::RawValue};
use sourcegull_config::{ConfigError, strip_jsonc};

use super::{DEFAULT_PROJECT_QUERY, Exclude, ProjectRef, issue, validate_connection};

fn invalid(message: &str) -> ConfigError {
    ConfigError::Invalid(vec![issue("/repositories", message)])
}

impl ProjectRef {
    fn parse(repo: &str) -> Result<Self, ConfigError> {
        static PATH: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^[\w.-]+(/[\w.-]+)+$").expect("project path regex"));
        let repo = repo.trim();
        if repo.bytes().all(|b| b.is_ascii_digit()) {
            repo.parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .map(|id| Self::Id { id })
                .ok_or_else(|| invalid("Expected a positive numeric GitLab project ID."))
        } else if PATH.is_match(repo) && !repo.split('/').any(|p| matches!(p, "." | "..")) {
            Ok(Self::Name {
                name: repo.to_owned(),
            })
        } else {
            Err(invalid(
                "Expected a GitLab project path (group/project) or numeric ID.",
            ))
        }
    }

    fn key(&self) -> String {
        match self {
            Self::Name { name } => name.to_ascii_lowercase(),
            Self::Id { id } => id.to_string(),
        }
    }
}

/// Adds or removes GitLab project paths and numeric IDs. Selectors match literally
/// (paths case-insensitively), without resolving aliases over the network. A query
/// may select a project again, so a removal also excludes it on such connections.
pub fn edit_projects(
    text: &str,
    repositories: &[String],
    add: bool,
) -> Result<(String, Vec<String>), ConfigError> {
    let mut config = validate_connection(text)?.config;
    let mut missing = HashSet::new();
    let mut requested = Vec::new();
    for repo in repositories {
        let project = ProjectRef::parse(repo)?;
        if missing.insert(project.key()) {
            requested.push(project);
        }
    }
    let names: Vec<_> = requested
        .iter()
        .filter_map(|p| match p {
            ProjectRef::Name { name } => Some(name.as_str()),
            ProjectRef::Id { .. } => None,
        })
        .collect();
    let has_ids = names.len() < requested.len();
    let query = config
        .project_query
        .iter()
        .any(|q| q != DEFAULT_PROJECT_QUERY);
    let mut warnings = Vec::new();
    let mut changes = Vec::new();
    if add {
        let mut uncertain = false;
        for (index, ex) in config.exclude.iter_mut().enumerate() {
            if let Some(pattern) = &ex.pattern {
                let regex =
                    Regex::new(pattern).map_err(|_| invalid("Invalid exclusion pattern."))?;
                if names.iter().any(|name| regex.is_match(name)) {
                    return Err(invalid(
                        "A requested project matches an exclusion pattern. Edit the connection's exclusions first.",
                    ));
                }
            }
            // Fields of a compound exclusion match independently.
            let by_name = ex
                .name
                .as_ref()
                .is_some_and(|s| missing.contains(&s.to_ascii_lowercase()));
            let by_id = ex.id.is_some_and(|id| missing.contains(&id.to_string()));
            if by_name {
                ex.name = None;
            }
            if by_id {
                ex.id = None;
            }
            if by_name || by_id {
                changes.push((index, (*ex != Exclude::default()).then(|| json!(ex))));
            }
            uncertain |= ex.empty_repos == Some(true)
                || (!names.is_empty() && ex.id.is_some())
                || (has_ids && (ex.pattern.is_some() || ex.name.is_some()));
        }
        if uncertain {
            warnings.push("Other exclusions may still filter requested projects. Check the connection's exclusions after sync.".into());
        }
        for project in &config.projects {
            missing.remove(&project.key());
        }
    } else {
        let mut uncertain = false;
        for (index, project) in config.projects.iter().enumerate() {
            if missing.contains(&project.key()) {
                changes.push((index, None));
            } else {
                uncertain |= match project {
                    ProjectRef::Name { .. } => has_ids,
                    ProjectRef::Id { .. } => !names.is_empty(),
                };
            }
        }
        if !query && uncertain {
            warnings.push(
                "Projects selected by both path and ID must be removed by both selectors.".into(),
            );
        }
        for ex in &config.exclude {
            if let Some(name) = &ex.name {
                missing.remove(&name.to_ascii_lowercase());
            }
            if let Some(id) = ex.id {
                missing.remove(&id.to_string());
            }
        }
    }
    requested.retain(|p| (add || query) && missing.contains(&p.key()));
    if changes.is_empty() && requested.is_empty() {
        return Ok((text.to_owned(), warnings));
    }
    let (subtract, insert) = if add {
        ("exclude", "projects")
    } else {
        ("projects", "exclude")
    };
    Ok((
        splice(text, subtract, changes, insert, &requested)?,
        warnings,
    ))
}

/// Omitted options preserve an existing group's settings.
#[derive(Default, Debug, Clone, Copy)]
pub struct GroupOptions {
    pub include_subgroups: Option<bool>,
    pub include_archived: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct GroupSelection {
    pub group: String,
    pub include_subgroups: bool,
    pub include_archived: bool,
}

#[derive(Default, Debug)]
pub struct Exclusions {
    pub repositories: Vec<String>,
    pub patterns: Vec<String>,
    pub empty_repos: bool,
}

#[derive(Default, Debug)]
pub struct RepositorySelection {
    pub repositories: Vec<String>,
    pub groups: Vec<GroupSelection>,
    pub exclusions: Exclusions,
    pub other_queries: Vec<String>,
}

fn group_path(input: &str) -> Result<String, ConfigError> {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\w.][\w.-]*(/[\w.][\w.-]*)*$").expect("group path regex"));
    let input = input.trim();
    if input.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(id @ 1..) = input.parse::<i64>() {
            return Ok(id.to_string());
        }
    } else if PATH.is_match(input) && !input.split('/').any(|p| matches!(p, "." | "..")) {
        return Ok(input.to_owned());
    }
    Err(ConfigError::Invalid(vec![issue(
        "/groups",
        "Expected a GitLab group path or positive numeric ID.",
    )]))
}

enum GroupQuery {
    Standard(GroupSelection),
    Custom(String),
}

// Only take ownership of queries whose filters can be represented without loss.
fn group_query(query: &str) -> Option<GroupQuery> {
    let (path, params) = query.split_once('?').unwrap_or((query, ""));
    let segment = path
        .trim_end_matches('/')
        .strip_prefix("groups/")?
        .strip_suffix("/projects")?;
    if segment.contains(['/', '&', '=', '+']) {
        return None;
    }
    let decoded = url::form_urlencoded::parse(segment.as_bytes()).next()?.0;
    if decoded.trim() != decoded {
        return None;
    }
    let group = group_path(&decoded).ok()?;
    let mut options = GroupOptions::default();
    for (key, value) in url::form_urlencoded::parse(params.as_bytes()) {
        match (key.as_ref(), value.as_ref()) {
            ("include_subgroups", "true" | "false") if options.include_subgroups.is_none() => {
                options.include_subgroups = Some(value == "true")
            }
            ("archived", "no" | "false") if options.include_archived.is_none() => {
                options.include_archived = Some(false)
            }
            _ => return Some(GroupQuery::Custom(group)),
        }
    }
    Some(GroupQuery::Standard(GroupSelection {
        group,
        include_subgroups: options.include_subgroups.unwrap_or(false),
        include_archived: options.include_archived.unwrap_or(true),
    }))
}

impl GroupSelection {
    fn query(&self) -> String {
        let path: String = url::form_urlencoded::byte_serialize(self.group.as_bytes()).collect();
        let archived = if self.include_archived {
            ""
        } else {
            "&archived=no"
        };
        format!(
            "groups/{path}/projects?include_subgroups={}{archived}",
            self.include_subgroups
        )
    }
}

/// Read only project discovery settings, without connection credentials.
pub fn repository_selection(text: &str) -> Result<RepositorySelection, ConfigError> {
    let config = validate_connection(text)?.config;
    let mut selection = RepositorySelection::default();
    for project in config.projects {
        selection.repositories.push(match project {
            ProjectRef::Name { name } => name,
            ProjectRef::Id { id } => id.to_string(),
        });
    }
    for query in config.project_query {
        if let Some(GroupQuery::Standard(group)) = group_query(&query) {
            selection.groups.push(group);
        } else if query != DEFAULT_PROJECT_QUERY {
            selection.other_queries.push(query);
        }
    }
    let exclusions = &mut selection.exclusions;
    for ex in config.exclude {
        exclusions.repositories.extend(ex.name);
        exclusions
            .repositories
            .extend(ex.id.map(|id| id.to_string()));
        exclusions.patterns.extend(ex.pattern);
        exclusions.empty_repos |= ex.empty_repos == Some(true);
    }
    Ok(selection)
}

/// Add or update groups, or remove their discovery queries when options are absent.
pub fn edit_groups(
    text: &str,
    groups: &[String],
    options: Option<GroupOptions>,
) -> Result<(String, Vec<String>), ConfigError> {
    let queries = validate_connection(text)?.config.project_query;
    let mut requested = HashSet::new();
    let mut ordered = Vec::new();
    for group in groups {
        let group = group_path(group)?;
        if requested.insert(group.to_ascii_lowercase()) {
            ordered.push(group);
        }
    }
    let mut changes = Vec::new();
    let mut found = HashSet::new();
    let mut skip_archived = false;
    let mut include_archived = false;
    for (index, query) in queries.iter().enumerate() {
        let existing = match group_query(query) {
            Some(GroupQuery::Standard(group)) => group,
            Some(GroupQuery::Custom(group)) if requested.contains(&group.to_ascii_lowercase()) => {
                return Err(ConfigError::Invalid(vec![issue(
                    format!("/projectQuery/{index}"),
                    "This group has custom filters. Edit its query in the connection configuration.",
                )]));
            }
            _ => continue,
        };
        skip_archived |= !existing.include_archived;
        include_archived |= existing.include_archived;
        let key = existing.group.to_ascii_lowercase();
        if !requested.contains(&key) {
            continue;
        }
        found.insert(key);
        if let Some(opts) = options {
            let updated = GroupSelection {
                group: existing.group.clone(),
                include_subgroups: opts.include_subgroups.unwrap_or(existing.include_subgroups),
                include_archived: opts.include_archived.unwrap_or(existing.include_archived),
            };
            if updated != existing {
                changes.push((index, Some(json!(updated.query()))));
            }
        } else {
            changes.push((index, None));
        }
    }
    let mut additions = Vec::new();
    if let Some(opts) = options {
        for group in ordered {
            if !found.contains(&group.to_ascii_lowercase()) {
                additions.push(
                    GroupSelection {
                        group,
                        include_subgroups: opts.include_subgroups.unwrap_or(true),
                        include_archived: opts
                            .include_archived
                            .unwrap_or(!skip_archived || include_archived),
                    }
                    .query(),
                );
            }
        }
    } else if changes.len() == queries.len() && !changes.is_empty() {
        // projectQuery has a minimum length of one.
        changes[0].1 = Some(json!(DEFAULT_PROJECT_QUERY));
    }
    if additions.is_empty() && changes.is_empty() {
        return Ok((text.to_owned(), vec![]));
    }
    let edited = splice(text, "projectQuery", changes, "projectQuery", &additions)?;
    Ok((edited, vec![]))
}

/// Edit individual exclusion criteria without changing explicit projects or queries.
pub fn edit_exclusions(
    text: &str,
    input: &Exclusions,
    add: bool,
) -> Result<(String, Vec<String>), ConfigError> {
    let mut exclusions = validate_connection(text)?.config.exclude;
    let mut keys = HashSet::new();
    let mut projects = Vec::new();
    for item in &input.repositories {
        let project = ProjectRef::parse(item)?;
        if keys.insert(project.key()) {
            projects.push(project);
        }
    }
    let mut patterns: HashSet<_> = input.patterns.iter().map(String::as_str).collect();
    if add && patterns.contains("") {
        return Err(ConfigError::Invalid(vec![issue(
            "/patterns",
            "Expected a non-empty exclusion pattern.",
        )]));
    }
    let mut empty = input.empty_repos;
    let mut changes = Vec::new();
    for (index, ex) in exclusions.iter_mut().enumerate() {
        if add {
            if let Some(name) = &ex.name {
                keys.remove(&name.to_ascii_lowercase());
            }
            if let Some(id) = ex.id {
                keys.remove(&id.to_string());
            }
            if let Some(pattern) = &ex.pattern {
                patterns.remove(pattern.as_str());
            }
            empty &= ex.empty_repos != Some(true);
        } else {
            let before = ex.clone();
            ex.name
                .take_if(|name| keys.contains(&name.to_ascii_lowercase()));
            ex.id.take_if(|id| keys.contains(&id.to_string()));
            ex.pattern.take_if(|p| patterns.contains(p.as_str()));
            if empty {
                ex.empty_repos.take_if(|v| *v);
            }
            if *ex != before {
                changes.push((index, (*ex != Exclude::default()).then(|| json!(ex))));
            }
        }
    }
    let mut additions = Vec::new();
    if add {
        additions.extend(
            projects
                .iter()
                .filter(|p| keys.contains(&p.key()))
                .map(|p| json!(p)),
        );
        for pattern in &input.patterns {
            if patterns.remove(pattern.as_str()) {
                additions.push(json!({"pattern":pattern}));
            }
        }
        if empty {
            additions.push(json!({"emptyRepos":true}));
        }
    }
    if additions.is_empty() && changes.is_empty() {
        return Ok((text.to_owned(), vec![]));
    }
    Ok((
        splice(text, "exclude", changes, "exclude", &additions)?,
        vec![],
    ))
}

/// Replace or remove entries in one array and append to the same or another array.
/// RawValue slices borrow from the stripped document. Its byte offsets also
/// address the original JSONC, including comments and trailing commas.
fn splice<T: serde::Serialize>(
    text: &str,
    subtract: &str,
    changes: Vec<(usize, Option<Value>)>,
    insert: &str,
    additions: &[T],
) -> Result<String, ConfigError> {
    let stripped = strip_jsonc(text)?;
    let fields: HashMap<String, &RawValue> = serde_json::from_str(&stripped)
        .map_err(|_| invalid("Expected a GitLab configuration object."))?;
    let array = |key: &str| -> Result<Vec<&RawValue>, ConfigError> {
        serde_json::from_str(fields.get(key).map_or("[]", |v| v.get()))
            .map_err(|_| invalid("Expected a project selection array."))
    };
    let offset = |raw: &RawValue| raw.get().as_ptr().addr() - stripped.as_ptr().addr();
    let end = |raw: &RawValue| offset(raw) + raw.get().len();
    let mut edits = Vec::new();
    let entries = array(subtract)?;
    for (index, replacement) in changes {
        let raw = entries[index];
        let range = offset(raw)..end(raw);
        if let Some(item) = replacement {
            edits.push((range, item.to_string()));
        } else {
            edits.push((range, String::new()));
            // The final comma of an array is blanked by strip_jsonc. Scan the
            // gap separately so a removed sole entry cannot leave "[,]".
            let until = entries
                .get(index + 1)
                .map_or_else(|| end(fields[subtract]) - 1, |next| offset(next));
            if let Some(i) = strip_jsonc(&text[end(raw)..until])?.find(',') {
                let comma = end(raw) + i;
                edits.push((comma..comma + 1, String::new()));
            }
        }
    }
    if !additions.is_empty() {
        let extra = json!(additions).to_string();
        let (at, replacement) = if let Some(list) = fields.get(insert) {
            let last = array(insert)?.last().map(|v| end(v));
            let at = last.unwrap_or(offset(list) + 1);
            let comma = if last.is_some() { ", " } else { "" };
            (at, format!("{comma}{}", &extra[1..extra.len() - 1]))
        } else {
            let at = stripped.find('{').expect("validated object") + 1;
            (at, format!("\n  \"{insert}\": {extra},"))
        };
        // Removals already follow document order. Insert the one addition in order too.
        let index = edits.partition_point(|(range, _)| range.start < at);
        edits.insert(index, (at..at, replacement));
    }
    let mut result = String::new();
    let mut cursor = 0;
    for (range, replacement) in edits {
        result.push_str(&text[cursor..range.start]);
        result.push_str(&replacement);
        cursor = range.end;
    }
    result.push_str(&text[cursor..]);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sourcegull_config::parse_jsonc;

    fn edit(text: &str, projects: &[&str], add: bool) -> String {
        let projects = projects.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        let edited = edit_projects(text, &projects, add).unwrap().0;
        validate_connection(&edited).unwrap();
        assert_eq!(edit_projects(&edited, &projects, add).unwrap().0, edited);
        edited
    }

    #[test]
    fn group_edits_round_trip_form_settings_and_preserve_custom_queries() {
        let text = r#"{
            "url":"https://gitlab.example.com","token":"t",
            "projects":[{"id":42}], "exclude":[{"pattern":"^skip/"}],
            "projectQuery":[
                "groups/team%2Fapi/projects?include_subgroups=true&archived=no",
                /* keep π */ "groups/other/projects?with_shared=false",
                "projects?membership=true",
            ],
        }"#;
        let groups = ["Team/api".into(), "002".into(), "2".into(), "a/b".into()];
        let defaults = Some(GroupOptions::default());
        let added = edit_groups(text, &groups, defaults).unwrap().0;
        assert!(added.contains("/* keep π */"));
        assert!(added.contains("groups/a%2Fb/projects?include_subgroups=true&archived=no"));
        assert_eq!(edit_groups(&added, &groups, defaults).unwrap().0, added);
        let selection = repository_selection(&added).unwrap();
        assert_eq!(selection.groups.len(), 3);
        assert!(
            selection
                .groups
                .iter()
                .all(|g| g.include_subgroups && !g.include_archived)
        );
        assert_eq!(
            selection.other_queries,
            [
                "groups/other/projects?with_shared=false",
                "projects?membership=true"
            ]
        );
        assert!(edit_groups(&added, &["other".into()], defaults).is_err());
        assert!(edit_groups(&added, &["other".into()], None).is_err());
        let opts = Some(GroupOptions {
            include_subgroups: Some(false),
            include_archived: Some(true),
        });
        let changed = edit_groups(&added, &groups[..1], opts).unwrap().0;
        let selection = repository_selection(&changed).unwrap();
        assert!(!selection.groups[0].include_subgroups);
        assert!(selection.groups[0].include_archived);
        assert!(!selection.groups[1].include_archived);
        let removed = edit_groups(&changed, &groups, None).unwrap().0;
        assert_eq!(edit_groups(&removed, &groups, None).unwrap().0, removed);
        let after = repository_selection(&removed).unwrap();
        assert!(after.groups.is_empty());
        assert_eq!(after.other_queries, selection.other_queries);
        assert_eq!(after.repositories, ["42"]);
        assert_eq!(after.exclusions.patterns, ["^skip/"]);
    }

    #[test]
    fn removing_last_group_keeps_discovery_disabled() {
        let text = r#"{"url":"https://gitlab.example.com","token":"t"}"#;
        for bad in [
            "",
            "0",
            "-1",
            "9223372036854775808",
            "a//b",
            "a/..",
            "./a",
            "/a",
            "a?b",
            "a%2Fb",
            "https://host/a",
        ] {
            assert!(
                edit_groups(
                    text,
                    &["good".into(), bad.into()],
                    Some(GroupOptions::default())
                )
                .is_err(),
                "{bad}"
            );
        }
        let groups = ["acme".into(), "42".into()];
        let added = edit_groups(text, &groups, Some(GroupOptions::default()))
            .unwrap()
            .0;
        assert!(added.contains("groups/acme/projects?include_subgroups=true"));
        let removed = edit_groups(&added, &groups, None).unwrap().0;
        assert_eq!(
            validate_connection(&removed).unwrap().config.project_query,
            ["none"]
        );
        let direct = added.replace("?include_subgroups=true", "");
        assert!(!repository_selection(&direct).unwrap().groups[0].include_subgroups);
        assert_eq!(edit_groups(&direct, &groups, None).unwrap().0, removed);
    }

    #[test]
    fn exclusions_are_independent_even_inside_compound_entries() {
        let text = r#"{"url":"https://gitlab.example.com","token":"t",
            "projects":[{"id":1}],
            "exclude":[{"id":1,"name":"web/api","pattern":"^skip/","emptyRepos":true},]}"#;
        let criteria = Exclusions {
            repositories: vec!["WEB/API".into(), "2".into(), "2".into()],
            patterns: vec!["^docs/".into(), "^docs/".into()],
            empty_repos: true,
        };
        let added = edit_exclusions(text, &criteria, true).unwrap().0;
        assert_eq!(edit_exclusions(&added, &criteria, true).unwrap().0, added);
        assert_eq!(
            parse_jsonc(&added).unwrap()["exclude"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let removed = edit_exclusions(&added, &criteria, false).unwrap().0;
        assert_eq!(
            edit_exclusions(&removed, &criteria, false).unwrap().0,
            removed
        );
        let config = parse_jsonc(&removed).unwrap();
        assert_eq!(config["exclude"], json!([{"id":1,"pattern":"^skip/"}]));
        assert_eq!(config["projects"], json!([{"id":1}]));
    }

    #[test]
    fn explicit_projects_are_idempotent_and_preserve_unrelated_jsonc() {
        let text = r#"// π
        {
            "url": "https://gitlab.example.com",
            "token": "token,[]",
            // "projects": [{"name": "not/selected"}],
            "webhooks": [ {"secret":"secret"} ],
        }"#;
        let added = edit(
            text,
            &["team/Api", "TEAM/api", "group/sub/project", "01", "1"],
            true,
        );
        assert!(added.ends_with(&text[text.find('{').unwrap() + 1..]));
        assert_eq!(
            parse_jsonc(&added).unwrap()["projects"],
            json!([
                {"name":"team/Api"}, {"name":"group/sub/project"}, {"id":1}
            ])
        );
        let removed = edit(&added, &["team/api", "1"], false);
        let value = parse_jsonc(&removed).unwrap();
        assert_eq!(value["projects"], json!([{"name":"group/sub/project"}]));
        assert!(value.get("exclude").is_none());
    }

    #[test]
    fn query_excludes_unpinned_projects_and_add_clears_exact_exclusions() {
        let text = r#"{
            "url": "https://gitlab.example.com", "token": "t",
            "projectQuery": ["none", "groups/team/projects"],
            "exclude": [{"id":42, "name":"unrelated/project", "pattern":"^skip/"},],
            "projects": [
                 {"id":42}, // omitted, with a comma in the comment
                 {"name":"team/api"} /* keep , [π] */ ,
                 {"id":43} /* trailing */ ,
            ],
        }"#;
        let removed = edit(text, &["42", "TEAM/API", "43", "team/other"], false);
        assert!(removed.contains("/* keep , [π] */"));
        let value = parse_jsonc(&removed).unwrap();
        assert_eq!(value["projects"], json!([]));
        assert_eq!(
            value["exclude"],
            json!([
                {"id":42,"name":"unrelated/project","pattern":"^skip/"},
                {"name":"TEAM/API"},{"id":43},{"name":"team/other"}
            ])
        );
        let added = edit(&removed, &["42", "team/api", "team/other"], true);
        let value = parse_jsonc(&added).unwrap();
        assert_eq!(
            value["exclude"],
            json!([
                {"name":"unrelated/project","pattern":"^skip/"},{"id":43}
            ])
        );
        assert_eq!(
            value["projects"],
            json!([{"id":42},{"name":"team/api"},{"name":"team/other"}])
        );
    }

    #[test]
    fn bulk_removal_handles_adjacent_entries_and_trailing_commas() {
        for projects in [
            r#"[{"id":1}, {"id":2}, {"id":3}]"#,
            r#"[{"id":1}, /* π */ {"id":2}, {"id":3},]"#,
        ] {
            let text = format!(
                r#"{{"url":"https://gitlab.example.com","token":"t","projects":{projects}}}"#
            );
            for mask in 0..8 {
                let (remove, keep): (Vec<_>, Vec<_>) = ["1", "2", "3"]
                    .into_iter()
                    .partition(|id| mask & (1 << (id.parse::<i32>().unwrap() - 1)) != 0);
                let edited = edit(&text, &remove, false);
                let kept: Vec<_> = validate_connection(&edited)
                    .unwrap()
                    .config
                    .projects
                    .iter()
                    .map(ProjectRef::key)
                    .collect();
                assert_eq!(kept, keep);
            }
        }
        let text = r#"{"url":"https://gitlab.example.com","token":"t","projects":[{"id":4},],"projectQuery":["projects"]}"#;
        let removed = edit(text, &["4"], false);
        let value = parse_jsonc(&removed).unwrap();
        assert_eq!(value["exclude"], json!([{"id":4}]));
        assert_eq!(value["projects"], json!([]));
    }

    #[test]
    fn invalid_selectors_and_pattern_conflicts_reject_the_whole_batch() {
        let text = r#"{"url":"https://gitlab.example.com","token":"t","exclude":[{"pattern":"^skip/"},{"emptyRepos":true}]}"#;
        for bad in [
            "",
            " ",
            "0",
            "-1",
            "9223372036854775808",
            "name",
            "a//b",
            "a/../b",
            "/a/b",
            "skip/one",
        ] {
            assert!(
                edit_projects(text, &["good/project".into(), bad.into()], true).is_err(),
                "{bad}"
            );
        }
        let (added, warnings) = edit_projects(text, &["123".into()], true).unwrap();
        assert!(!warnings.is_empty());
        assert_eq!(
            parse_jsonc(&added).unwrap()["exclude"],
            parse_jsonc(text).unwrap()["exclude"]
        );
    }
}
