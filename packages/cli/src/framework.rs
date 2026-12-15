//! Framework detection and reporter configuration.
//!
//! Detects test frameworks by scanning for config files, checks if a reporter
//! is already configured, and provides copy-paste setup instructions.

use std::path::{Path, PathBuf};

use colored::Colorize;

const GAFFER_JUNIT_PATH: &str = ".gaffer/reports/junit.xml";
const GAFFER_VITEST_JSON_PATH: &str = ".gaffer/reports/vitest-results.json";
const GAFFER_PLAYWRIGHT_JSON_PATH: &str = ".gaffer/reports/playwright-results.json";

#[derive(Debug, Clone, PartialEq)]
pub enum Framework {
    Vitest(PathBuf),
    Playwright(PathBuf),
    Pytest(PytestConfig),
    Jest(PathBuf),
    Go,
    Rspec,
    DotNet(PathBuf),
    CargoTest,
    PHPUnit(PathBuf),
    Mocha(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PytestConfig {
    PyprojectToml(PathBuf),
    PytestIni(PathBuf),
    SetupCfg(PathBuf),
}

impl PytestConfig {
    pub fn path(&self) -> &Path {
        match self {
            PytestConfig::PyprojectToml(p) => p,
            PytestConfig::PytestIni(p) => p,
            PytestConfig::SetupCfg(p) => p,
        }
    }
}

impl std::fmt::Display for Framework {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Framework::Vitest(p) => write!(f, "vitest ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Playwright(p) => write!(f, "playwright ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Pytest(cfg) => write!(f, "pytest ({})", cfg.path().file_name().unwrap_or_default().to_string_lossy()),
            Framework::Jest(p) => write!(f, "jest ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Go => write!(f, "go test"),
            Framework::Rspec => write!(f, "rspec"),
            Framework::DotNet(p) => write!(f, "dotnet test ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::CargoTest => write!(f, "cargo test"),
            Framework::PHPUnit(p) => write!(f, "phpunit ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Mocha(p) => write!(f, "mocha ({})", p.file_name().unwrap_or_default().to_string_lossy()),
        }
    }
}

#[derive(Debug)]
pub enum PatchResult {
    /// A supported reporter is already configured — no changes needed.
    AlreadyConfigured { file: PathBuf, format: &'static str },
    /// Print instructions for the user to configure manually.
    Instructions(String),
}

/// Detect all test frameworks in the project directory.
/// One detection rule: the marker filenames to look for, and the constructor that
/// turns the matched path into a `Framework`.
type FrameworkCheck = (&'static [&'static str], Box<dyn Fn(PathBuf) -> Framework>);

pub fn detect_frameworks(project_root: &Path) -> Vec<Framework> {
    let mut frameworks = Vec::new();

    let checks: Vec<FrameworkCheck> = vec![
        // Vitest
        (
            &["vitest.config.ts", "vitest.config.js", "vitest.config.mts", "vitest.config.mjs"],
            Box::new(Framework::Vitest),
        ),
        // Playwright
        (
            &["playwright.config.ts", "playwright.config.js"],
            Box::new(Framework::Playwright),
        ),
        // Jest
        (
            &["jest.config.ts", "jest.config.js", "jest.config.mjs", "jest.config.cjs"],
            Box::new(Framework::Jest),
        ),
    ];

    for (filenames, constructor) in &checks {
        for filename in *filenames {
            let path = project_root.join(filename);
            if path.exists() {
                frameworks.push(constructor(path));
                break; // Only first matching extension per framework
            }
        }
    }

    // pytest — check pyproject.toml for [tool.pytest], then pytest.ini, then setup.cfg
    let pyproject = project_root.join("pyproject.toml");
    if pyproject.exists() {
        match std::fs::read_to_string(&pyproject) {
            Ok(content) => {
                if content.contains("[tool.pytest") {
                    frameworks.push(Framework::Pytest(PytestConfig::PyprojectToml(pyproject)));
                }
            }
            Err(e) => {
                eprintln!("  {} Could not read {}: {}", "Warning:".yellow().bold(), pyproject.display(), e);
            }
        }
    } else {
        let pytest_ini = project_root.join("pytest.ini");
        if pytest_ini.exists() {
            frameworks.push(Framework::Pytest(PytestConfig::PytestIni(pytest_ini)));
        } else {
            let setup_cfg = project_root.join("setup.cfg");
            if setup_cfg.exists() {
                match std::fs::read_to_string(&setup_cfg) {
                    Ok(content) => {
                        if content.contains("[tool:pytest]") {
                            frameworks.push(Framework::Pytest(PytestConfig::SetupCfg(setup_cfg)));
                        }
                    }
                    Err(e) => {
                        eprintln!("  {} Could not read {}: {}", "Warning:".yellow().bold(), setup_cfg.display(), e);
                    }
                }
            }
        }
    }

    // Go
    let go_mod = project_root.join("go.mod");
    if go_mod.exists() {
        frameworks.push(Framework::Go);
    }

    // RSpec
    let rspec = project_root.join(".rspec");
    let gemfile = project_root.join("Gemfile");
    if rspec.exists() {
        frameworks.push(Framework::Rspec);
    } else if gemfile.exists() {
        match std::fs::read_to_string(&gemfile) {
            Ok(content) => {
                if content.contains("rspec") {
                    frameworks.push(Framework::Rspec);
                }
            }
            Err(e) => {
                eprintln!("  {} Could not read {}: {}", "Warning:".yellow().bold(), gemfile.display(), e);
            }
        }
    }

    // .NET — look for *.csproj containing Microsoft.NET.Test.Sdk
    if let Ok(entries) = std::fs::read_dir(project_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("csproj") {
                if let Ok(content) = std::fs::read_to_string(&path) {
                    if content.contains("Microsoft.NET.Test.Sdk") {
                        frameworks.push(Framework::DotNet(path));
                        break;
                    }
                }
            }
        }
    }

    // Cargo test — Cargo.toml + tests/ directory
    let cargo_toml = project_root.join("Cargo.toml");
    let tests_dir = project_root.join("tests");
    if cargo_toml.exists() && tests_dir.is_dir() {
        frameworks.push(Framework::CargoTest);
    }

    // PHPUnit
    for filename in &["phpunit.xml", "phpunit.xml.dist"] {
        let path = project_root.join(filename);
        if path.exists() {
            frameworks.push(Framework::PHPUnit(path));
            break;
        }
    }

    // Mocha
    for filename in &[".mocharc.yml", ".mocharc.yaml", ".mocharc.js", ".mocharc.cjs", ".mocharc.json"] {
        let path = project_root.join(filename);
        if path.exists() {
            frameworks.push(Framework::Mocha(path));
            break;
        }
    }
    // Also check package.json scripts for mocha
    if !frameworks.iter().any(|f| matches!(f, Framework::Mocha(_))) {
        let pkg_json = project_root.join("package.json");
        if pkg_json.exists() {
            if let Ok(content) = std::fs::read_to_string(&pkg_json) {
                if content.contains("\"mocha\"") || content.contains("\"mocha ") {
                    frameworks.push(Framework::Mocha(pkg_json));
                }
            }
        }
    }

    frameworks
}

/// Check if a framework already has a reporter configured, or provide
/// setup instructions for the user to add one manually.
pub fn check_reporter(framework: &Framework) -> PatchResult {
    match framework {
        Framework::Vitest(config_path) => check_or_instruct_js(config_path, vitest_instructions),
        Framework::Playwright(config_path) => check_or_instruct_js(config_path, playwright_instructions),
        Framework::Pytest(pytest_config) => check_or_instruct_pytest(pytest_config),
        Framework::Jest(config_path) => PatchResult::Instructions(jest_instructions(config_path)),
        Framework::Go => PatchResult::Instructions(go_instructions()),
        Framework::Rspec => PatchResult::Instructions(rspec_instructions()),
        Framework::DotNet(_) => PatchResult::Instructions(dotnet_instructions()),
        Framework::CargoTest => PatchResult::Instructions(cargo_test_instructions()),
        Framework::PHPUnit(config_path) => PatchResult::Instructions(phpunit_instructions(config_path)),
        Framework::Mocha(_) => PatchResult::Instructions(mocha_instructions()),
    }
}

/// The CI job for one framework: setup steps (YAML, indented as job steps), the
/// test command, and the report it writes. The report path is the one this
/// module's reporter instructions configure; where a CLI flag can write it, the
/// command passes the flag too, so CI gets the report without that config change.
pub struct CiJob {
    pub setup: String,
    pub test_command: String,
    pub report_path: &'static str,
}

/// What the repo holds that changes the CI job: the Node lockfile, whether
/// nextest has a `ci` profile that writes JUnit, and whether the bundle has
/// rspec_junit_formatter.
#[derive(Debug, Clone, PartialEq)]
pub struct CiContext {
    pub node: NodeInstall,
    pub nextest_junit: bool,
    pub rspec_junit: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NodeInstall {
    pub manager: PackageManager,
    /// The lockfile sits at the repo root, above the project, so install runs there.
    pub at_repo_root: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PackageManager {
    /// `pinned`: the repo-root package.json names a pnpm `packageManager`, which
    /// pnpm/action-setup@v4 reads; without it the action needs a version.
    Pnpm { pinned: bool },
    Yarn,
    Npm,
    Unlocked,
}

impl CiContext {
    pub fn detect(project_root: &Path, repo_root: &Path) -> Self {
        let read = |p: PathBuf| std::fs::read_to_string(p).unwrap_or_default();
        let node = [(project_root, false), (repo_root, true)]
            .into_iter()
            .find_map(|(dir, at_repo_root)| {
                let manager = if dir.join("pnpm-lock.yaml").exists() {
                    let root_pkg = read(repo_root.join("package.json"));
                    PackageManager::Pnpm { pinned: root_pkg.contains("\"packageManager\"") && root_pkg.contains("pnpm@") }
                } else if dir.join("yarn.lock").exists() {
                    PackageManager::Yarn
                } else if dir.join("package-lock.json").exists() {
                    PackageManager::Npm
                } else {
                    return None;
                };
                Some(NodeInstall { manager, at_repo_root })
            })
            .unwrap_or(NodeInstall { manager: PackageManager::Unlocked, at_repo_root: false });
        let nextest_junit = [project_root, repo_root]
            .iter()
            .any(|dir| read(dir.join(".config/nextest.toml")).contains("[profile.ci.junit]"));
        let rspec_junit = [project_root, repo_root]
            .iter()
            .any(|dir| ["Gemfile", "Gemfile.lock"].iter().any(|f| read(dir.join(f)).contains("rspec_junit_formatter")));
        CiContext { node, nextest_junit, rspec_junit }
    }
}

/// Setup steps for a Node job, and the prefix that runs a package binary.
fn node_setup(node: &NodeInstall) -> (String, &'static str) {
    let (action, install, run) = match node.manager {
        PackageManager::Pnpm { pinned: true } => ("      - uses: pnpm/action-setup@v4\n\n", "pnpm install --frozen-lockfile", "pnpm exec"),
        PackageManager::Pnpm { pinned: false } => (
            "      - uses: pnpm/action-setup@v4\n        with:\n          version: latest\n\n",
            "pnpm install --frozen-lockfile",
            "pnpm exec",
        ),
        PackageManager::Yarn => ("", "yarn install --frozen-lockfile", "yarn"),
        PackageManager::Npm => ("", "npm ci", "npx"),
        PackageManager::Unlocked => ("", "npm install", "npx"),
    };
    let dir = if node.at_repo_root { "        working-directory: .\n" } else { "" };
    (
        format!("{action}      - uses: actions/setup-node@v4\n        with:\n          node-version: lts/*\n\n      - run: {install}\n{dir}\n"),
        run,
    )
}

const PYTHON_SETUP: &str = "      - uses: actions/setup-python@v5\n        with:\n          python-version: '3.x'\n\n      - run: pip install pytest\n\n";
const GO_SETUP: &str = "      - uses: actions/setup-go@v5\n        with:\n          go-version: stable\n\n";

/// `None` when CI can't produce a report without setup init can't see: cargo
/// without a nextest `ci` profile, rspec without rspec_junit_formatter.
pub fn ci_job(framework: &Framework, ctx: &CiContext) -> Option<CiJob> {
    let mut job = ci_job_for(framework, ctx)?;
    // `.gaffer/` is gitignored, so a fresh checkout lacks the folder and not every reporter creates it.
    if job.report_path.starts_with(".gaffer/") {
        job.test_command = format!("mkdir -p .gaffer/reports && {}", job.test_command);
    }
    Some(job)
}

fn ci_job_for(framework: &Framework, ctx: &CiContext) -> Option<CiJob> {
    let job = |setup: &str, test_command: String, report_path| Some(CiJob { setup: setup.to_string(), test_command, report_path });
    let junit = GAFFER_JUNIT_PATH;
    let (node, run) = node_setup(&ctx.node);
    match framework {
        Framework::Vitest(_) => job(
            &node,
            format!("{run} vitest run --reporter=json --outputFile={GAFFER_VITEST_JSON_PATH}"),
            GAFFER_VITEST_JSON_PATH,
        ),
        Framework::Playwright(_) => job(
            &node,
            format!(
                "{run} playwright install --with-deps && PLAYWRIGHT_JSON_OUTPUT_NAME={GAFFER_PLAYWRIGHT_JSON_PATH} {run} playwright test --reporter=json"
            ),
            GAFFER_PLAYWRIGHT_JSON_PATH,
        ),
        Framework::Jest(_) => job(&node, format!("{run} jest --json --outputFile=jest-results.json"), "jest-results.json"),
        Framework::Mocha(_) => job(
            &node,
            format!("{run} mocha --reporter mocha-junit-reporter --reporter-options mochaFile={junit}"),
            junit,
        ),
        Framework::Pytest(_) => job(PYTHON_SETUP, format!("pytest --junitxml={junit}"), junit),
        Framework::Go => job(
            GO_SETUP,
            format!("go install gotest.tools/gotestsum@latest && gotestsum --junitfile {junit} -- ./..."),
            junit,
        ),
        Framework::Rspec if ctx.rspec_junit => job(
            "",
            format!("bundle install && bundle exec rspec --format progress --format RspecJunitFormatter --out {junit}"),
            junit,
        ),
        Framework::Rspec => None,
        Framework::DotNet(_) => job("", format!("dotnet test --logger \"junit;LogFilePath={junit}\""), junit),
        // The cargo2junit route needs nightly; nextest writes JUnit on stable once `.config/nextest.toml` asks.
        Framework::CargoTest if ctx.nextest_junit => job(
            "",
            "cargo install cargo-nextest --locked && cargo nextest run --profile ci".into(),
            "target/nextest/ci/junit.xml",
        ),
        Framework::CargoTest => None,
        Framework::PHPUnit(_) => job("", format!("composer install && vendor/bin/phpunit --log-junit {junit}"), junit),
    }
}

// --- Shared helpers ---

/// Check if a JS/TS config file already has a supported reporter configured.
/// Returns the format name (e.g. "JUnit", "CTRF") if found, or None.
fn detect_js_reporter(content: &str) -> Option<&'static str> {
    if content.contains("'junit'") || content.contains("\"junit\"") {
        return Some("JUnit");
    }
    if content.contains("ctrf") {
        return Some("CTRF");
    }
    if (content.contains("'json'") || content.contains("\"json\"")) && content.contains(".gaffer/") {
        return Some("JSON");
    }
    None
}

// --- JS/TS frameworks (Vitest, Playwright) ---

/// Check if a JS/TS config already has a reporter; if not, return instructions.
fn check_or_instruct_js(config_path: &Path, instructions_fn: fn(&Path) -> String) -> PatchResult {
    match std::fs::read_to_string(config_path) {
        Ok(content) => {
            if let Some(format) = detect_js_reporter(&content) {
                return PatchResult::AlreadyConfigured {
                    file: config_path.to_path_buf(),
                    format,
                };
            }
        }
        Err(e) => {
            eprintln!(
                "  {} Could not read {}: {}",
                "Warning:".yellow().bold(),
                config_path.display(),
                e
            );
        }
    }

    PatchResult::Instructions(instructions_fn(config_path))
}

fn vitest_instructions(config_path: &Path) -> String {
    let filename = config_path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "Vitest — add a JSON reporter to {filename}:\n\n\
         {sp}reporters: ['default', 'json'],\n\
         {sp}outputFile: {{\n\
         {sp}{sp}json: '{path}',\n\
         {sp}}},\n",
        sp = "  ",
        path = GAFFER_VITEST_JSON_PATH
    )
}

fn playwright_instructions(config_path: &Path) -> String {
    let filename = config_path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "Playwright — add a JSON reporter to {filename}:\n\n\
         {sp}reporter: [\n\
         {sp}{sp}['html'],\n\
         {sp}{sp}['json', {{ outputFile: '{path}' }}],\n\
         {sp}],\n",
        sp = "  ",
        path = GAFFER_PLAYWRIGHT_JSON_PATH
    )
}

// --- Pytest ---

/// Check if pytest already has --junitxml configured; if not, show instructions.
fn check_or_instruct_pytest(config: &PytestConfig) -> PatchResult {
    match std::fs::read_to_string(config.path()) {
        Ok(content) => {
            if content.contains("--junitxml") {
                return PatchResult::AlreadyConfigured {
                    file: config.path().to_path_buf(),
                    format: "JUnit",
                };
            }
        }
        Err(e) => {
            eprintln!(
                "  {} Could not read {}: {}",
                "Warning:".yellow().bold(),
                config.path().display(),
                e
            );
        }
    }

    PatchResult::Instructions(pytest_instructions(config))
}

fn pytest_instructions(config: &PytestConfig) -> String {
    let filename = config.path().file_name().unwrap_or_default().to_string_lossy();
    match config {
        PytestConfig::PyprojectToml(_) => format!(
            "Pytest — add JUnit output to {filename}:\n\n\
             {sp}[tool.pytest.ini_options]\n\
             {sp}addopts = \"--junitxml={path}\"\n",
            sp = "  ",
            path = GAFFER_JUNIT_PATH
        ),
        _ => format!(
            "Pytest — add JUnit output to {filename}:\n\n\
             {sp}[pytest]\n\
             {sp}addopts = --junitxml={path}\n",
            sp = "  ",
            path = GAFFER_JUNIT_PATH
        ),
    }
}

// --- Instruction-only frameworks ---

fn jest_instructions(config_path: &Path) -> String {
    let filename = config_path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "Jest needs a report file for structured output.\n\n\
         Option 1 — built-in JSON reporter (no install):\n\
         {sp}gaffer test -- npx jest --json --outputFile=jest-results.json\n\n\
         Option 2 — JUnit:\n\
         {sp}1. Install: pnpm add -D jest-junit\n\
         {sp}2. Add to {filename} (or package.json):\n\n\
         {sp}{sp}reporters: ['default', ['jest-junit', {{\n\
         {sp}{sp}{sp}outputDirectory: '.gaffer/reports',\n\
         {sp}{sp}{sp}outputName: 'junit.xml',\n\
         {sp}{sp}}}]],\n\n\
         Option 3 — CTRF:\n\
         {sp}1. Install: pnpm add -D jest-ctrf-json-reporter\n\
         {sp}2. Add to {filename} (or package.json):\n\n\
         {sp}{sp}reporters: ['default', ['jest-ctrf-json-reporter', {{\n\
         {sp}{sp}{sp}outputDir: '.gaffer/reports',\n\
         {sp}{sp}}}]],\n",
        sp = "  ",
    )
}

fn go_instructions() -> String {
    format!(
        "Go test requires gotestsum for structured output.\n\n\
         Option 1 — JUnit:\n\
         {sp}1. Install: go install gotest.tools/gotestsum@latest\n\
         {sp}2. Run: gotestsum --junitfile {path} -- ./...\n\n\
         Option 2 — CTRF:\n\
         {sp}1. Install: go install github.com/ctrf-io/go-ctrf-json-reporter@latest\n\
         {sp}2. Run: go test -json ./... | go-ctrf-json-reporter -output .gaffer/reports/ctrf-report.json\n\n\
         Or wrap with gaffer:\n\
         {sp}gaffer test -- gotestsum --junitfile {path} -- ./...\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

fn rspec_instructions() -> String {
    format!(
        "RSpec requires a reporter gem for structured output.\n\n\
         Option 1 — JUnit:\n\
         {sp}1. Install: gem install rspec_junit_formatter\n\
         {sp}2. Add to .rspec:\n\
         {sp}{sp}--format RspecJunitFormatter\n\
         {sp}{sp}--out {path}\n\n\
         {sp}Or keep default output too:\n\
         {sp}{sp}--format documentation\n\
         {sp}{sp}--format RspecJunitFormatter\n\
         {sp}{sp}--out {path}\n\n\
         Option 2 — CTRF:\n\
         {sp}1. Install: gem install rspec-ctrf-json-formatter\n\
         {sp}2. Add to .rspec:\n\
         {sp}{sp}--format CtrfJsonFormatter\n\
         {sp}{sp}--out .gaffer/reports/ctrf-report.json\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

fn dotnet_instructions() -> String {
    format!(
        ".NET — use the built-in JUnit logger:\n\n\
         {sp}dotnet test --logger \"junit;LogFilePath={path}\"\n\n\
         Or wrap with gaffer:\n\
         {sp}gaffer test -- dotnet test --logger \"junit;LogFilePath={path}\"\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

/// True when `argv` runs cargo's built-in test runner (`cargo test`, `cargo +nightly test`,
/// `/usr/bin/cargo --locked test`), which writes no report file gaffer can read (GAF-929).
pub fn is_cargo_test(argv: &[String]) -> bool {
    let Some((program, rest)) = argv.split_first() else { return false };
    if Path::new(program).file_stem().is_none_or(|s| s != "cargo") {
        return false;
    }
    let mut args = rest.iter().skip_while(|a| a.starts_with('+'));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--color" | "--config" | "-Z" | "-C" => {
                args.next();
            }
            a if a.starts_with('-') => {}
            a => return a == "test" || a == "t",
        }
    }
    false
}

fn cargo_test_instructions() -> String {
    format!(
        "Cargo test — use nextest or cargo2junit for structured output:\n\n\
         Option 1 — nextest (built-in JUnit):\n\
         {sp}1. Install: cargo install cargo-nextest\n\
         {sp}2. Run: cargo nextest run --profile ci\n\
         {sp}   (configure JUnit output in .config/nextest.toml)\n\n\
         Option 2 — JUnit via cargo2junit (needs a nightly toolchain):\n\
         {sp}1. Install: cargo install cargo2junit\n\
         {sp}2. Run: cargo test -- -Z unstable-options --format json | cargo2junit > {path}\n\n\
         Or wrap with gaffer:\n\
         {sp}gaffer test -- cargo nextest run --profile ci\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

fn phpunit_instructions(config_path: &Path) -> String {
    let filename = config_path.file_name().unwrap_or_default().to_string_lossy();
    format!(
        "PHPUnit — add JUnit logging to {filename}:\n\n\
         {sp}<logging>\n\
         {sp}  <junit outputFile=\"{path}\"/>\n\
         {sp}</logging>\n\n\
         Or via CLI flag:\n\
         {sp}phpunit --log-junit {path}\n\n\
         Or wrap with gaffer:\n\
         {sp}gaffer test -- phpunit --log-junit {path}\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

fn mocha_instructions() -> String {
    format!(
        "Mocha — use a reporter package for structured output:\n\n\
         Option 1 — JUnit:\n\
         {sp}1. Install: npm install -D mocha-junit-reporter\n\
         {sp}2. Run: mocha --reporter mocha-junit-reporter --reporter-options mochaFile={path}\n\n\
         Option 2 — CTRF:\n\
         {sp}1. Install: npm install -D mocha-ctrf-json-reporter\n\
         {sp}2. Run: mocha --reporter mocha-ctrf-json-reporter\n\n\
         Or wrap with gaffer:\n\
         {sp}gaffer test -- mocha --reporter mocha-junit-reporter --reporter-options mochaFile={path}\n",
        path = GAFFER_JUNIT_PATH,
        sp = "   ",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn is_cargo_test_matches_only_cargos_built_in_runner() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        for yes in ["cargo test", "cargo +nightly test", "/path/to/cargo test -p x", "cargo --locked --color always test", "cargo t"] {
            assert!(is_cargo_test(&argv(yes)), "{yes}");
        }
        for no in ["cargo nextest run", "cargo llvm-cov nextest", "cargo build", "pnpm test", "cargo", ""] {
            assert!(!is_cargo_test(&argv(no)), "{no}");
        }
    }

    #[test]
    fn detect_vitest() {
        let dir = temp_dir();
        fs::write(dir.path().join("vitest.config.ts"), "export default {}").unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 1);
        assert!(matches!(fws[0], Framework::Vitest(_)));
    }

    #[test]
    fn detect_playwright() {
        let dir = temp_dir();
        fs::write(dir.path().join("playwright.config.ts"), "export default {}").unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 1);
        assert!(matches!(fws[0], Framework::Playwright(_)));
    }

    #[test]
    fn detect_pytest_pyproject() {
        let dir = temp_dir();
        fs::write(
            dir.path().join("pyproject.toml"),
            "[tool.pytest.ini_options]\naddopts = \"-v\"",
        )
        .unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 1);
        assert!(matches!(fws[0], Framework::Pytest(PytestConfig::PyprojectToml(_))));
    }

    #[test]
    fn detect_go() {
        let dir = temp_dir();
        fs::write(dir.path().join("go.mod"), "module example.com/foo").unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 1);
        assert!(matches!(fws[0], Framework::Go));
    }

    #[test]
    fn detect_none() {
        let dir = temp_dir();
        assert!(detect_frameworks(dir.path()).is_empty());
    }

    #[test]
    fn detects_vitest_and_playwright() {
        let dir = temp_dir();
        fs::write(dir.path().join("vitest.config.ts"), "").unwrap();
        fs::write(dir.path().join("playwright.config.ts"), "").unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 2);
        assert!(matches!(fws[0], Framework::Vitest(_)));
        assert!(matches!(fws[1], Framework::Playwright(_)));
    }

    #[test]
    fn detects_vitest_and_jest_separately() {
        let dir = temp_dir();
        fs::write(dir.path().join("vitest.config.ts"), "").unwrap();
        fs::write(dir.path().join("jest.config.js"), "").unwrap();
        let fws = detect_frameworks(dir.path());
        assert_eq!(fws.len(), 2);
        assert!(matches!(fws[0], Framework::Vitest(_)));
        assert!(matches!(fws[1], Framework::Jest(_)));
    }

    #[test]
    fn vitest_returns_instructions() {
        let dir = temp_dir();
        let config = dir.path().join("vitest.config.ts");
        fs::write(
            &config,
            "import { defineConfig } from 'vitest/config'\n\nexport default defineConfig({\n  test: {\n    globals: true,\n  },\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Vitest(config.clone()));
        match result {
            PatchResult::Instructions(msg) => {
                assert!(msg.contains("vitest-results.json"));
                assert!(msg.contains("'json'"));
            }
            other => panic!("Expected Instructions, got {:?}", other),
        }
    }

    #[test]
    fn vitest_already_configured_junit() {
        let dir = temp_dir();
        let config = dir.path().join("vitest.config.ts");
        fs::write(
            &config,
            "export default defineConfig({\n  reporters: ['default', 'junit'],\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Vitest(config.clone()));
        assert!(matches!(result, PatchResult::AlreadyConfigured { .. }));
    }

    #[test]
    fn vitest_already_configured_json() {
        let dir = temp_dir();
        let config = dir.path().join("vitest.config.ts");
        fs::write(
            &config,
            "export default defineConfig({\n  reporters: ['default', 'json'],\n  outputFile: {\n    json: '.gaffer/reports/vitest-results.json',\n  },\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Vitest(config.clone()));
        match result {
            PatchResult::AlreadyConfigured { format, .. } => assert_eq!(format, "JSON"),
            other => panic!("Expected AlreadyConfigured, got {:?}", other),
        }
    }

    #[test]
    fn playwright_returns_instructions() {
        let dir = temp_dir();
        let config = dir.path().join("playwright.config.ts");
        fs::write(
            &config,
            "import { defineConfig } from '@playwright/test'\n\nexport default defineConfig({\n  testDir: './e2e',\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Playwright(config.clone()));
        match result {
            PatchResult::Instructions(msg) => {
                assert!(msg.contains("playwright-results.json"));
                assert!(msg.contains("'json'"));
            }
            other => panic!("Expected Instructions, got {:?}", other),
        }
    }

    #[test]
    fn playwright_already_configured_json() {
        let dir = temp_dir();
        let config = dir.path().join("playwright.config.ts");
        fs::write(
            &config,
            "import { defineConfig } from '@playwright/test'\n\nexport default defineConfig({\n  reporter: [['html'], ['json', { outputFile: '.gaffer/reports/playwright-results.json' }]],\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Playwright(config.clone()));
        match result {
            PatchResult::AlreadyConfigured { format, .. } => assert_eq!(format, "JSON"),
            other => panic!("Expected AlreadyConfigured, got {:?}", other),
        }
    }

    #[test]
    fn pytest_returns_instructions() {
        let dir = temp_dir();
        let config = dir.path().join("pyproject.toml");
        fs::write(
            &config,
            "[tool.pytest.ini_options]\naddopts = \"-v\"\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Pytest(PytestConfig::PyprojectToml(config.clone())));
        match result {
            PatchResult::Instructions(msg) => {
                assert!(msg.contains("--junitxml"));
                assert!(msg.contains("pyproject.toml"));
            }
            other => panic!("Expected Instructions, got {:?}", other),
        }
    }

    #[test]
    fn pytest_already_configured() {
        let dir = temp_dir();
        let config = dir.path().join("pyproject.toml");
        fs::write(
            &config,
            "[tool.pytest.ini_options]\naddopts = \"--junitxml=results.xml\"\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Pytest(PytestConfig::PyprojectToml(config.clone())));
        assert!(matches!(result, PatchResult::AlreadyConfigured { .. }));
    }

    #[test]
    fn jest_returns_instructions() {
        let dir = temp_dir();
        let config = dir.path().join("jest.config.js");
        fs::write(&config, "module.exports = {}").unwrap();
        let result = check_reporter(&Framework::Jest(config));
        let PatchResult::Instructions(text) = result else { panic!("expected instructions") };
        let json = text.find("--json --outputFile").expect("names the built-in JSON reporter");
        assert!(json < text.find("jest-junit").unwrap(), "JSON reporter comes first");
    }

    #[test]
    fn go_returns_instructions() {
        let result = check_reporter(&Framework::Go);
        assert!(matches!(result, PatchResult::Instructions(_)));
    }

    #[test]
    fn vitest_ctrf_already_configured() {
        let dir = temp_dir();
        let config = dir.path().join("vitest.config.ts");
        fs::write(
            &config,
            "import { defineConfig } from 'vitest/config'\n\nexport default defineConfig({\n  reporters: ['default', 'vitest-ctrf-json-reporter'],\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Vitest(config.clone()));
        match result {
            PatchResult::AlreadyConfigured { format, .. } => assert_eq!(format, "CTRF"),
            other => panic!("Expected AlreadyConfigured, got {:?}", other),
        }
    }

    #[test]
    fn playwright_ctrf_already_configured() {
        let dir = temp_dir();
        let config = dir.path().join("playwright.config.ts");
        fs::write(
            &config,
            "import { defineConfig } from '@playwright/test'\n\nexport default defineConfig({\n  reporter: [['html'], ['playwright-ctrf-json-reporter']],\n})\n",
        )
        .unwrap();
        let result = check_reporter(&Framework::Playwright(config.clone()));
        match result {
            PatchResult::AlreadyConfigured { format, .. } => assert_eq!(format, "CTRF"),
            other => panic!("Expected AlreadyConfigured, got {:?}", other),
        }
    }
}
