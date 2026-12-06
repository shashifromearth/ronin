//! [`RepoMapping`] resolution for trackers other than Jira, which has its own resolver for
//! custom fields and components. Each tracker decides what its "components" and "projects" are.

use std::collections::BTreeMap;

use ronin_core::repo::RepoRef;
use ronin_core::{Result, RoninError};

use crate::jira::RepoMapping;

/// What a tracker knows about an item, in the order the mapping is checked.
#[derive(Default)]
pub(crate) struct Hints<'a> {
    pub field: Option<&'a str>,
    pub labels: &'a [String],
    /// Most specific first: for an area path `A\B\C` that is `A\B\C`, `A\B`, `A`.
    pub components: Vec<String>,
    pub project: Option<&'a str>,
}

pub(crate) struct Repos {
    field: Option<String>,
    label_prefix: Option<String>,
    components: BTreeMap<String, RepoRef>,
    projects: BTreeMap<String, RepoRef>,
    default: Option<RepoRef>,
}

impl Repos {
    /// Fails on any unparseable repository, so a typo in `config.toml` stops startup instead of
    /// silently routing work nowhere.
    pub fn new(provider: &str, mapping: &RepoMapping) -> Result<Self> {
        let parse = |value: &str, origin: &str| {
            value
                .parse::<RepoRef>()
                .map_err(|e| RoninError::Config(format!("{provider} repos.{origin}: {e}")))
        };
        let map = |entries: &BTreeMap<String, String>, origin: &str| {
            entries
                .iter()
                .map(|(k, v)| Ok((k.trim().to_lowercase(), parse(v, &format!("{origin}.{k}"))?)))
                .collect::<Result<BTreeMap<_, _>>>()
        };
        Ok(Self {
            field: mapping.field.clone().filter(|f| !f.trim().is_empty()),
            label_prefix: mapping.label_prefix.clone().filter(|p| !p.is_empty()),
            components: map(&mapping.components, "components")?,
            projects: map(&mapping.projects, "projects")?,
            default: mapping.default.as_deref().map(|d| parse(d, "default")).transpose()?,
        })
    }

    pub fn field(&self) -> Option<&str> {
        self.field.as_deref()
    }

    pub fn resolve(&self, key: &str, hints: &Hints<'_>) -> Option<RepoRef> {
        let parsed = |value: &str, origin: &str| match value.trim().parse::<RepoRef>() {
            Ok(repo) => Some(repo),
            Err(e) => {
                tracing::warn!(task = key, origin, "ignoring repository hint: {e}");
                None
            }
        };
        if let Some(repo) = hints
            .field
            .filter(|v| !v.trim().is_empty())
            .and_then(|v| parsed(v, "field"))
        {
            return Some(repo);
        }
        if let Some(prefix) = &self.label_prefix
            && let Some(repo) = hints
                .labels
                .iter()
                .filter_map(|l| l.strip_prefix(prefix.as_str()))
                .find_map(|v| parsed(v, "label"))
        {
            return Some(repo);
        }
        if let Some(repo) = hints
            .components
            .iter()
            .find_map(|c| self.components.get(&c.trim().to_lowercase()))
        {
            return Some(repo.clone());
        }
        hints
            .project
            .and_then(|p| self.projects.get(&p.trim().to_lowercase()))
            .or(self.default.as_ref())
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ronin_core::repo::ScmKind;

    #[test]
    fn checks_field_labels_components_project_default() {
        let mut mapping = RepoMapping {
            default: Some("acme/default".into()),
            ..Default::default()
        };
        mapping
            .components
            .insert("Platform\\Billing".into(), "acme/billing".into());
        mapping.projects.insert("Fabrikam".into(), "gitlab:acme/fab".into());
        let repos = Repos::new("test", &mapping).unwrap();
        let labels = vec!["repo:acme/labelled".to_string()];

        let pick = |hints: Hints<'_>| repos.resolve("1", &hints).map(|r| r.slug());
        assert_eq!(
            pick(Hints {
                field: Some("acme/field"),
                labels: &labels,
                ..Default::default()
            })
            .as_deref(),
            Some("acme/field")
        );
        assert_eq!(
            pick(Hints {
                labels: &labels,
                ..Default::default()
            })
            .as_deref(),
            Some("acme/labelled")
        );
        assert_eq!(
            pick(Hints {
                components: vec!["platform\\billing\\api".into(), "platform\\billing".into()],
                project: Some("FABRIKAM"),
                ..Default::default()
            })
            .as_deref(),
            Some("acme/billing")
        );
        let project = repos
            .resolve(
                "1",
                &Hints {
                    project: Some("fabrikam"),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(project.provider, ScmKind::GitLab);
        assert_eq!(pick(Hints::default()).as_deref(), Some("acme/default"));
    }

    #[test]
    fn bad_mappings_fail_with_their_origin() {
        let mut mapping = RepoMapping::default();
        mapping.projects.insert("X".into(), "nope".into());
        let Err(RoninError::Config(message)) = Repos::new("linear", &mapping) else {
            panic!("expected a config error");
        };
        assert!(message.contains("linear repos.projects.X"), "{message}");
    }
}
