//! Which commands verify a change, and running them.
//!
//! The model never chooses a command. They come from configuration or from detecting the
//! project's own conventions (Cargo, npm scripts, Go, pytest, Gradle, Maven, Make), and every run
//! still passes `RunContext`'s command policy.

use ronin_core::Result;
use ronin_core::context::RunContext;
use ronin_core::traits::scm::Worktree;
use ronin_core::traits::workspace::CommandSpec;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Output kept per failed check for the model's feedback and the test report.
const FEEDBACK_BYTES: usize = 6_000;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectCommands {
    /// Fast check after each plan step (compile, typecheck). Falls back to `test`.
    pub check: Vec<CommandSpec>,
    /// Unit tests (the default test command).
    pub test: Vec<CommandSpec>,
    /// Integration tests, run with the full verification after `test`. Never detected.
    pub integration: Vec<CommandSpec>,
    /// Smoke tests (a quick end-to-end pass: start the service, hit a health route), run with
    /// the full verification after `integration`. Never detected.
    pub smoke: Vec<CommandSpec>,
    /// Run with the full verification, after tests.
    pub lint: Vec<CommandSpec>,
    /// Tester only, after verification: a coverage report attached to the run. Never detected
    /// (coverage tools are opt-in installs); configure it, e.g. `cargo llvm-cov --summary-only`.
    pub coverage: Vec<CommandSpec>,
}

impl ProjectCommands {
    pub fn is_empty(&self) -> bool {
        self.check.is_empty() && self.test.is_empty()
    }

    /// The smallest relevant check after each step.
    pub fn step_check(&self) -> Vec<CommandSpec> {
        if self.check.is_empty() {
            self.test.clone()
        } else {
            self.check.clone()
        }
    }

    /// Everything, for the baseline and the final verification.
    pub fn full(&self) -> Vec<CommandSpec> {
        self.check
            .iter()
            .chain(&self.test)
            .chain(&self.integration)
            .chain(&self.smoke)
            .chain(&self.lint)
            .cloned()
            .collect()
    }

    /// The stage a command belongs to, as reports name it: `check`, `unit`, `integration`,
    /// `smoke`, `lint` or `coverage` (empty when it is none of them).
    pub fn stage_of(&self, command: &str) -> &'static str {
        let stages: [(&[CommandSpec], &'static str); 6] = [
            (&self.check, "check"),
            (&self.test, "unit"),
            (&self.integration, "integration"),
            (&self.smoke, "smoke"),
            (&self.lint, "lint"),
            (&self.coverage, "coverage"),
        ];
        stages
            .iter()
            .find(|(specs, _)| specs.iter().any(|s| s.to_string() == command))
            .map_or("", |(_, stage)| stage)
    }

    /// Names each run's stage.
    pub fn label(&self, runs: &mut [CheckRun]) {
        for run in runs {
            run.stage = self.stage_of(&run.command).to_string();
        }
    }
}

fn spec(line: &str) -> CommandSpec {
    CommandSpec::parse(line).expect("non-empty command line")
}

/// `npm` is `npm.cmd` on Windows, and std does not run batch files by bare name.
fn npm() -> &'static str {
    if cfg!(windows) { "npm.cmd" } else { "npm" }
}

/// Detects the project's commands from its top-level files. `None` if nothing is recognised.
pub async fn detect(
    ctx: &mut RunContext,
    worktree: &Worktree,
    files: &[String],
) -> Result<Option<(ProjectCommands, String)>> {
    let has = |name: &str| files.iter().any(|f| f == name);
    let any_prefix = |prefix: &str| files.iter().any(|f| f.starts_with(prefix));

    if has("Cargo.toml") {
        return Ok(Some((
            ProjectCommands {
                check: vec![spec("cargo check --all-targets --quiet")],
                test: vec![spec("cargo test --quiet")],
                ..Default::default()
            },
            "Cargo.toml".into(),
        )));
    }
    if has("package.json") {
        let scripts: Value = ctx
            .read_file(worktree, "package.json")
            .await?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|json| json.get("scripts").cloned())
            .unwrap_or(Value::Null);
        let script = |name: &str| scripts.get(name).and_then(Value::as_str).map(str::to_string);
        // `npm init` writes a test script that always fails.
        let test = script("test").filter(|s| !s.contains("no test specified"));
        if let Some(_test) = test {
            let mut commands = ProjectCommands {
                test: vec![CommandSpec::new(npm(), ["test", "--silent"])],
                ..Default::default()
            };
            if script("typecheck").is_some() {
                commands
                    .check
                    .push(CommandSpec::new(npm(), ["run", "typecheck", "--silent"]));
            }
            if script("lint").is_some() {
                commands.lint.push(CommandSpec::new(npm(), ["run", "lint", "--silent"]));
            }
            return Ok(Some((commands, "package.json scripts".into())));
        }
    }
    if has("go.mod") {
        return Ok(Some((
            ProjectCommands {
                check: vec![spec("go build ./...")],
                test: vec![spec("go test ./...")],
                lint: vec![spec("go vet ./...")],
                ..Default::default()
            },
            "go.mod".into(),
        )));
    }
    let python = ["pyproject.toml", "setup.py", "setup.cfg", "pytest.ini", "tox.ini"]
        .iter()
        .any(|f| has(f));
    if python && (any_prefix("tests/") || any_prefix("test/") || files.iter().any(|f| f.contains("test_"))) {
        return Ok(Some((
            ProjectCommands {
                test: vec![spec("python -m pytest -q")],
                ..Default::default()
            },
            "Python project with tests".into(),
        )));
    }
    if has("gradlew") || has("gradlew.bat") {
        let gradle = if cfg!(windows) { "gradlew.bat" } else { "./gradlew" };
        return Ok(Some((
            ProjectCommands {
                test: vec![CommandSpec::new(gradle, ["test", "-q"])],
                ..Default::default()
            },
            "Gradle wrapper".into(),
        )));
    }
    if has("pom.xml") {
        return Ok(Some((
            ProjectCommands {
                test: vec![spec("mvn -q test")],
                ..Default::default()
            },
            "pom.xml".into(),
        )));
    }
    if has("Makefile")
        && let Some(text) = ctx.read_file(worktree, "Makefile").await?
        && text.lines().any(|l| l.starts_with("test:"))
    {
        return Ok(Some((
            ProjectCommands {
                test: vec![spec("make test")],
                ..Default::default()
            },
            "Makefile test target".into(),
        )));
    }
    Ok(None)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub command: String,
    pub passed: bool,
    /// A few lines for reports.
    pub summary: String,
    /// The output tail, for the model's feedback and the test report.
    pub output: String,
    pub duration_ms: u64,
    /// `unit`, `integration`, `smoke`… (see `ProjectCommands::stage_of`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stage: String,
    /// Test counts read from the output, when the runner prints a summary Ronin knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestCounts>,
}

impl CheckRun {
    /// `unit · cargo test`, or the bare command when it has no stage.
    pub fn label(&self) -> String {
        if self.stage.is_empty() {
            self.command.clone()
        } else {
            format!("{} · {}", self.stage, self.command)
        }
    }

    /// `pass, 42 passed, 1 skipped` / `FAIL, 1 failed of 43`.
    pub fn verdict(&self) -> String {
        let head = if self.passed { "pass" } else { "FAIL" };
        match &self.tests {
            Some(t) => format!("{head}, {t}"),
            None => head.to_string(),
        }
    }
}

/// What a test runner reported.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestCounts {
    pub passed: u64,
    pub failed: u64,
    pub skipped: u64,
}

impl std::fmt::Display for TestCounts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} passed", self.passed)?;
        if self.failed > 0 {
            write!(f, ", {} failed", self.failed)?;
        }
        if self.skipped > 0 {
            write!(f, ", {} skipped", self.skipped)?;
        }
        Ok(())
    }
}

/// Reads the summary line(s) of common test runners: cargo (every `test result:` line, summed),
/// pytest, Jest/Vitest, Mocha, Maven/Surefire, `dotnet test` and `go test -v`. `None` when no
/// summary is recognised.
pub fn parse_test_counts(output: &str) -> Option<TestCounts> {
    use std::sync::LazyLock;
    static CARGO: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored").expect("valid regex")
    });
    static COUNT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b(\d+) (passed|passing|failed|failing|skipped|ignored|pending|todo)\b")
            .expect("valid regex")
    });
    static MAVEN: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"Tests run: (\d+), Failures: (\d+), Errors: (\d+), Skipped: (\d+)").expect("valid regex")
    });
    static DOTNET: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"Failed:\s+(\d+), Passed:\s+(\d+), Skipped:\s+(\d+)").expect("valid regex")
    });

    let n = |s: &str| s.parse::<u64>().unwrap_or(0);
    let mut cargo: Option<TestCounts> = None;
    for c in CARGO.captures_iter(output) {
        let t = cargo.get_or_insert_with(TestCounts::default);
        t.passed += n(&c[1]);
        t.failed += n(&c[2]);
        t.skipped += n(&c[3]);
    }
    if cargo.is_some() {
        return cargo;
    }
    if let Some(c) = DOTNET.captures_iter(output).last() {
        return Some(TestCounts {
            passed: n(&c[2]),
            failed: n(&c[1]),
            skipped: n(&c[3]),
        });
    }
    // Surefire prints one line per class, then the totals last.
    if let Some(c) = MAVEN.captures_iter(output).last() {
        let (run, failures, errors, skipped) = (n(&c[1]), n(&c[2]), n(&c[3]), n(&c[4]));
        return Some(TestCounts {
            passed: run.saturating_sub(failures + errors + skipped),
            failed: failures + errors,
            skipped,
        });
    }
    // pytest / Jest / Vitest / Mocha: the last line that reports passes or failures.
    if let Some(line) = output.lines().rev().find(|l| {
        COUNT
            .captures_iter(l)
            .any(|c| matches!(&c[2].to_lowercase()[..], "passed" | "passing" | "failed" | "failing"))
    }) {
        let mut t = TestCounts::default();
        for c in COUNT.captures_iter(line) {
            match &c[2].to_lowercase()[..] {
                "passed" | "passing" => t.passed += n(&c[1]),
                "failed" | "failing" => t.failed += n(&c[1]),
                _ => t.skipped += n(&c[1]),
            }
        }
        return Some(t);
    }
    // `go test -v`: one line per test.
    let (pass, fail) = output.lines().fold((0, 0), |(p, f), l| {
        let l = l.trim_start();
        (
            p + u64::from(l.starts_with("--- PASS")),
            f + u64::from(l.starts_with("--- FAIL")),
        )
    });
    (pass + fail > 0).then_some(TestCounts {
        passed: pass,
        failed: fail,
        skipped: 0,
    })
}

/// Runs `commands` in order and stops at the first failure.
pub async fn run_checks(ctx: &mut RunContext, worktree: &Worktree, commands: &[CommandSpec]) -> Result<Vec<CheckRun>> {
    let mut runs = Vec::new();
    for command in commands {
        let out = ctx.run_command(worktree, command).await?;
        let passed = out.success();
        let mut output = format!("{}\n{}", out.stderr, out.stdout);
        if output.len() > FEEDBACK_BYTES {
            output = ronin_core::workspace::tail(&output, FEEDBACK_BYTES);
        }
        let tests = parse_test_counts(&format!("{}\n{}", out.stdout, out.stderr));
        runs.push(CheckRun {
            command: command.to_string(),
            passed,
            summary: match (passed, tests) {
                (true, Some(t)) => t.to_string(),
                (true, None) => "ok".into(),
                (false, _) => out.summary(6),
            },
            output,
            duration_ms: out.duration_ms,
            stage: String::new(),
            tests,
        });
        if !passed {
            break;
        }
    }
    Ok(runs)
}

pub fn all_passed(runs: &[CheckRun]) -> bool {
    runs.iter().all(|r| r.passed)
}

pub fn first_failure(runs: &[CheckRun]) -> Option<&CheckRun> {
    runs.iter().find(|r| !r.passed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_check_falls_back_to_tests() {
        let c = ProjectCommands {
            test: vec![spec("make test")],
            ..Default::default()
        };
        assert_eq!(c.step_check(), vec![spec("make test")]);
        let c = ProjectCommands {
            check: vec![spec("cargo check")],
            test: vec![spec("cargo test")],
            integration: vec![spec("cargo test --test api")],
            smoke: vec![spec("make smoke")],
            lint: vec![spec("cargo clippy")],
            coverage: vec![spec("cargo llvm-cov")],
        };
        assert_eq!(
            c.full().iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "cargo check",
                "cargo test",
                "cargo test --test api",
                "make smoke",
                "cargo clippy"
            ]
        );
        assert_eq!(c.stage_of("cargo test"), "unit");
        assert_eq!(c.stage_of("cargo test --test api"), "integration");
        assert_eq!(c.stage_of("make smoke"), "smoke");
        assert_eq!(c.stage_of("cargo llvm-cov"), "coverage");
        assert_eq!(c.stage_of("rm -rf /"), "");
    }

    fn counts(passed: u64, failed: u64, skipped: u64) -> Option<TestCounts> {
        Some(TestCounts {
            passed,
            failed,
            skipped,
        })
    }

    #[test]
    fn test_counts_from_common_runners() {
        let cargo = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 1 ignored; 0 measured\n\
                     running 2 tests\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured";
        assert_eq!(parse_test_counts(cargo), counts(4, 1, 1));
        assert_eq!(
            parse_test_counts("===== 12 passed, 1 failed, 2 skipped in 0.31s ====="),
            counts(12, 1, 2)
        );
        assert_eq!(
            parse_test_counts("Test Suites: 2 passed, 2 total\nTests:       1 failed, 9 passed, 10 total"),
            counts(9, 1, 0)
        );
        assert_eq!(parse_test_counts("  7 passing (40ms)\n  1 pending"), counts(7, 0, 0));
        assert_eq!(
            parse_test_counts(
                "Tests run: 3, Failures: 0, Errors: 0, Skipped: 0, Time elapsed: 0.1 s - in A\n\
                 Tests run: 10, Failures: 1, Errors: 1, Skipped: 2"
            ),
            counts(6, 2, 2)
        );
        assert_eq!(
            parse_test_counts("Passed!  - Failed:     0, Passed:    12, Skipped:     1, Total:    13"),
            counts(12, 0, 1)
        );
        assert_eq!(
            parse_test_counts("=== RUN   TestA\n--- PASS: TestA (0.00s)\n--- FAIL: TestB (0.00s)"),
            counts(1, 1, 0)
        );
        assert_eq!(parse_test_counts("Finished dev profile"), None);
    }
}
