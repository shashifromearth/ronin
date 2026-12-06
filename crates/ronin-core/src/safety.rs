//! Path heuristics behind the escalation rules: which changes a human must see before Ronin
//! commits, and which files a mode may touch at all. Deliberately conservative: a false alarm
//! costs one approval, a miss costs a bad commit in a sensitive area.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::mode::Capability;

str_enum! {
    pub enum SensitiveArea {
        Auth => "auth",
        Payments => "payments",
        Migrations => "migrations",
        CiSecrets => "ci_secrets",
        PublicApi => "public_api",
    }
}

/// A change spanning more modules than this cannot be reviewed in 90 seconds.
pub const MAX_MODULES: usize = 3;

const AUTH: &[&str] = &[
    "auth",
    "authn",
    "authz",
    "authentication",
    "authorization",
    "login",
    "logout",
    "oauth",
    "oauth2",
    "oidc",
    "saml",
    "sso",
    "jwt",
    "rbac",
    "acl",
    "permission",
    "permissions",
    "password",
    "passwords",
    "credential",
    "credentials",
    "session",
    "sessions",
];
const PAYMENTS: &[&str] = &[
    "payment",
    "payments",
    "billing",
    "invoice",
    "invoices",
    "stripe",
    "checkout",
    "charge",
    "charges",
    "refund",
    "refunds",
    "subscription",
    "subscriptions",
];
const MIGRATIONS: &[&str] = &["migration", "migrations", "migrate", "alembic", "flyway", "liquibase"];
const SECRETS: &[&str] = &["secret", "secrets"];
const PUBLIC_API: &[&str] = &["openapi", "swagger"];
const MODULE_CONTAINERS: &[&str] = &[
    "src", "crates", "packages", "apps", "libs", "lib", "services", "modules", "internal", "pkg", "cmd",
];

/// Splits on punctuation and camelCase: `src/AuthService.java` → `src`, `auth`, `service`, `java`.
fn tokens(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for c in path.chars() {
        if c.is_ascii_alphanumeric() {
            if c.is_ascii_uppercase() && prev_lower && !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
            current.push(c.to_ascii_lowercase());
        } else {
            if !current.is_empty() {
                out.push(std::mem::take(&mut current));
            }
            prev_lower = false;
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn normalize(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("./").to_string()
}

pub fn areas_for(path: &str) -> Vec<SensitiveArea> {
    let norm = normalize(path).to_ascii_lowercase();
    let file = norm.rsplit('/').next().unwrap_or(&norm);
    let toks = tokens(path);
    let has = |set: &[&str]| toks.iter().any(|t| set.contains(&t.as_str()));

    let mut areas = Vec::new();
    if has(AUTH) {
        areas.push(SensitiveArea::Auth);
    }
    if has(PAYMENTS) {
        areas.push(SensitiveArea::Payments);
    }
    if has(MIGRATIONS) {
        areas.push(SensitiveArea::Migrations);
    }
    let ci = norm.starts_with(".github/workflows/")
        || norm.contains("/.github/workflows/")
        || norm.starts_with(".circleci/")
        || file == ".gitlab-ci.yml"
        || file.starts_with("azure-pipelines")
        || file == "jenkinsfile"
        || file == ".env"
        || file.starts_with(".env.")
        || has(SECRETS);
    if ci {
        areas.push(SensitiveArea::CiSecrets);
    }
    if has(PUBLIC_API) || [".proto", ".graphql", ".gql"].iter().any(|ext| file.ends_with(ext)) {
        areas.push(SensitiveArea::PublicApi);
    }
    areas
}

/// The unit "touches >3 modules" counts: `src/auth/x.rs` → `src/auth`, `crates/foo/src/lib.rs`
/// → `crates/foo`, `tests/it.rs` → `tests`, `README.md` → `<root>`.
pub fn module_of(path: &str) -> String {
    let norm = normalize(path);
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    match parts.as_slice() {
        [] | [_] => "<root>".to_string(),
        [first, second, _, ..] if MODULE_CONTAINERS.contains(&first.to_ascii_lowercase().as_str()) => {
            format!("{first}/{second}")
        }
        [first, ..] => (*first).to_string(),
    }
}

/// What a set of changed paths means for escalation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeRisk {
    pub areas: BTreeMap<SensitiveArea, Vec<String>>,
    pub modules: BTreeSet<String>,
}

impl ChangeRisk {
    pub fn assess<I, S>(paths: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut risk = Self::default();
        for path in paths {
            let path = path.as_ref();
            risk.modules.insert(module_of(path));
            for area in areas_for(path) {
                risk.areas.entry(area).or_default().push(path.to_string());
            }
        }
        risk
    }

    pub fn too_wide(&self) -> bool {
        self.modules.len() > MAX_MODULES
    }

    pub fn requires_escalation(&self) -> bool {
        !self.areas.is_empty() || self.too_wide()
    }

    pub fn reasons(&self) -> Vec<String> {
        let mut reasons: Vec<String> = self
            .areas
            .iter()
            .map(|(area, paths)| format!("touches {area}: {}", paths.join(", ")))
            .collect();
        if self.too_wide() {
            let modules: Vec<&str> = self.modules.iter().map(String::as_str).collect();
            reasons.push(format!(
                "spans {} modules (max {MAX_MODULES}): {}",
                modules.len(),
                modules.join(", ")
            ));
        }
        reasons
    }
}

str_enum! {
    /// What kind of file a path is, for the per-mode write rules.
    pub enum FileClass {
        Code => "code",
        Test => "test",
        Docs => "docs",
    }
}

impl FileClass {
    /// Unit tests inline in a source file (Rust `#[cfg(test)]`) classify as code; a Tester that
    /// needs to touch one escalates.
    pub fn of(path: &str) -> Self {
        let original = normalize(path);
        let norm = original.to_ascii_lowercase();
        let segments: Vec<&str> = norm.split('/').collect();
        let (file, dirs) = segments.split_last().map_or(("", &[][..]), |(f, d)| (*f, d));
        let original_file = original.rsplit('/').next().unwrap_or(&original);
        let original_stem = original_file.split('.').next().unwrap_or(original_file);

        let test_dir = dirs.iter().any(|d| {
            matches!(
                *d,
                "test" | "tests" | "__tests__" | "spec" | "specs" | "testdata" | "fixtures" | "e2e"
            )
        });
        let test_file = file.starts_with("test_")
            || [".test.", ".spec.", "_test.", "_spec.", "_tests."]
                .iter()
                .any(|p| file.contains(p))
            || original_stem.ends_with("Test")
            || original_stem.ends_with("Tests");
        if test_dir || test_file {
            return Self::Test;
        }

        let ext = file.rsplit_once('.').map_or("", |(_, e)| e);
        let docs_dir = dirs.iter().any(|d| matches!(*d, "docs" | "doc" | "adr" | "adrs"));
        if matches!(ext, "md" | "mdx" | "rst" | "adoc")
            || docs_dir
            || matches!(file, "license" | "notice" | "codeowners")
        {
            return Self::Docs;
        }
        Self::Code
    }

    pub fn capability(self) -> Capability {
        match self {
            Self::Code => Capability::WriteCode,
            Self::Test => Capability::WriteTests,
            Self::Docs => Capability::WriteDocs,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_sensitive_areas() {
        assert_eq!(areas_for("src/auth/login.rs"), vec![SensitiveArea::Auth]);
        assert_eq!(areas_for("app/services/AuthService.java"), vec![SensitiveArea::Auth]);
        assert_eq!(areas_for("billing/stripe_client.py"), vec![SensitiveArea::Payments]);
        assert_eq!(
            areas_for("db/migrations/0042_add_users.sql"),
            vec![SensitiveArea::Migrations]
        );
        assert_eq!(areas_for(".github/workflows/ci.yml"), vec![SensitiveArea::CiSecrets]);
        assert_eq!(areas_for("api/openapi.yaml"), vec![SensitiveArea::PublicApi]);
        assert_eq!(areas_for("proto/users.proto"), vec![SensitiveArea::PublicApi]);
    }

    #[test]
    fn ignores_lookalikes() {
        assert!(areas_for("AUTHORS.md").is_empty());
        assert!(areas_for("src/author_list.rs").is_empty());
        assert!(areas_for("src/rate_limit.rs").is_empty());
    }

    #[test]
    fn counts_modules() {
        assert_eq!(module_of("src/auth/login.rs"), "src/auth");
        assert_eq!(module_of("crates/ronin-core/src/lib.rs"), "crates/ronin-core");
        assert_eq!(module_of("src/main.rs"), "src");
        assert_eq!(module_of("README.md"), "<root>");

        let narrow = ChangeRisk::assess(["src/limits/a.rs", "src/limits/b.rs", "tests/limits.rs"]);
        assert!(!narrow.requires_escalation());
        let wide = ChangeRisk::assess(["src/a/x.rs", "src/b/x.rs", "src/c/x.rs", "src/d/x.rs"]);
        assert!(wide.too_wide() && wide.requires_escalation());
    }

    #[test]
    fn classifies_files() {
        assert_eq!(FileClass::of("tests/limits.rs"), FileClass::Test);
        assert_eq!(FileClass::of("src/limits_test.go"), FileClass::Test);
        assert_eq!(FileClass::of("web/button.spec.ts"), FileClass::Test);
        assert_eq!(FileClass::of("src/main/java/LimiterTest.java"), FileClass::Test);
        assert_eq!(FileClass::of("src/latest.rs"), FileClass::Code);
        assert_eq!(FileClass::of("docs/architecture.md"), FileClass::Docs);
        assert_eq!(FileClass::of("README.md"), FileClass::Docs);
        assert_eq!(FileClass::of("requirements.txt"), FileClass::Code);
        assert_eq!(FileClass::of("Cargo.toml"), FileClass::Code);
    }
}
