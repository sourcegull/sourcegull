//! Edits of a GitLab connection's explicit project and exclusion lists.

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

/// Replace or remove individual entries in one array and append to the other.
/// RawValue slices borrow from the stripped document. Its byte offsets also
/// address the original JSONC, including comments and trailing commas.
fn splice(
    text: &str,
    subtract: &str,
    changes: Vec<(usize, Option<Value>)>,
    insert: &str,
    additions: &[ProjectRef],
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
