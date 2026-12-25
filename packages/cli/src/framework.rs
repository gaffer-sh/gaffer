//! Framework detection and reporter configuration.
//!
//! Detects test frameworks by scanning for config files, checks if a reporter
//! is already configured, and provides copy-paste setup instructions.

use std::path::{Path, PathBuf};

use colored::Colorize;

const GAFFER_JUNIT_PATH: &str = ".gaffer/reports/junit.xml";
const GAFFER_VITEST_JSON_PATH: &str = ".gaffer/reports/vitest-results.json";
const GAFFER_PLAYWRIGHT_JSON_PATH: &str = ".gaffer/reports/playwright-results.json";
const GAFFER_JEST_JSON_PATH: &str = ".gaffer/reports/jest-results.json";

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
    /// A `pom.xml`. Java files are not in the import graph, so a Java change runs everything.
    Maven,
    /// The `build.gradle` or `build.gradle.kts`; runs everything, as Maven does.
    Gradle(PathBuf),
}

#[derive(Debug, Clone, PartialEq)]
pub enum PytestConfig {
    PyprojectToml(PathBuf),
    PytestIni(PathBuf),
    SetupCfg(PathBuf),
    /// No pytest config section: the Python manifest that names pytest or sits beside test files.
    Manifest(PathBuf),
}

impl PytestConfig {
    pub fn path(&self) -> &Path {
        match self {
            PytestConfig::PyprojectToml(p) => p,
            PytestConfig::PytestIni(p) => p,
            PytestConfig::SetupCfg(p) => p,
            PytestConfig::Manifest(p) => p,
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
            // No project file name, so `gaffer init` names a solution's test projects as one runner.
            Framework::DotNet(_) => write!(f, "dotnet test"),
            Framework::CargoTest => write!(f, "cargo test"),
            Framework::PHPUnit(p) => write!(f, "phpunit ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Mocha(p) => write!(f, "mocha ({})", p.file_name().unwrap_or_default().to_string_lossy()),
            Framework::Maven => write!(f, "maven (pom.xml)"),
            Framework::Gradle(p) => write!(f, "gradle ({})", p.file_name().unwrap_or_default().to_string_lossy()),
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

    if !frameworks.iter().any(|f| matches!(f, Framework::Vitest(_))) && in_package_json(project_root, "vitest") {
        frameworks.insert(0, Framework::Vitest(project_root.join("package.json")));
    }
    if !frameworks.iter().any(|f| matches!(f, Framework::Jest(_))) && in_package_json(project_root, "jest") {
        frameworks.push(Framework::Jest(project_root.join("package.json")));
    }

    if let Some(config) = detect_pytest(project_root) {
        frameworks.push(Framework::Pytest(config));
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

    // Cargo test — a crate (a Cargo.toml with a `[package]` table), with or without tests/
    let cargo_toml = std::fs::read_to_string(project_root.join("Cargo.toml")).unwrap_or_default();
    if cargo_toml.lines().any(|l| l.trim() == "[package]") {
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

    if project_root.join("pom.xml").exists() {
        frameworks.push(Framework::Maven);
    }
    if let Some(build) = ["build.gradle", "build.gradle.kts"].iter().map(|f| project_root.join(f)).find(|p| p.exists()) {
        frameworks.push(Framework::Gradle(build));
    }

    frameworks
}

/// The file's text; empty when it is missing, with a warning when it exists but can't be read.
fn read_or_warn(path: &Path) -> String {
    match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            eprintln!("  {} Could not read {}: {}", "Warning:".yellow().bold(), path.display(), e);
            String::new()
        }
    }
}

/// `package.json` has a `runner` key (Jest's config) or lists `runner` in its dependencies. A
/// workspace root does not count: its runner dependency is usually hoisted for the packages below.
fn in_package_json(dir: &Path, runner: &str) -> bool {
    let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&read_or_warn(&dir.join("package.json"))) else {
        return false;
    };
    if pkg.get("workspaces").is_some() || dir.join("pnpm-workspace.yaml").exists() {
        return false;
    }
    pkg.get(runner).is_some()
        || ["dependencies", "devDependencies"].iter().any(|deps| pkg.get(deps).and_then(|d| d.get(runner)).is_some())
}

/// pytest's config section (pyproject.toml, then pytest.ini, then setup.cfg); else a Python
/// manifest that names pytest, or one beside `test_*.py` / `*_test.py` files in `dir` or `dir/tests`.
fn detect_pytest(dir: &Path) -> Option<PytestConfig> {
    let pyproject = dir.join("pyproject.toml");
    let pyproject_text = read_or_warn(&pyproject);
    if pyproject_text.contains("[tool.pytest") {
        return Some(PytestConfig::PyprojectToml(pyproject));
    }
    let pytest_ini = dir.join("pytest.ini");
    if pytest_ini.exists() {
        return Some(PytestConfig::PytestIni(pytest_ini));
    }
    let setup_cfg = dir.join("setup.cfg");
    if read_or_warn(&setup_cfg).contains("[tool:pytest]") {
        return Some(PytestConfig::SetupCfg(setup_cfg));
    }
    let mut requirements: Vec<PathBuf> = list_dir(dir)
        .into_iter()
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("requirements") && n.ends_with(".txt")))
        .collect();
    requirements.sort();
    if let Some(req) = requirements.iter().find(|r| read_or_warn(r).contains("pytest")) {
        return Some(PytestConfig::Manifest(req.clone()));
    }
    if pyproject_text.contains("pytest") {
        return Some(PytestConfig::Manifest(pyproject));
    }
    let manifest = [pyproject, setup_cfg, dir.join("setup.py")]
        .into_iter()
        .chain(requirements)
        .find(|p| p.is_file())?;
    let is_test = |p: &PathBuf| {
        p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".py") && (n.starts_with("test_") || n.ends_with("_test.py")))
    };
    [dir.to_path_buf(), dir.join("tests")]
        .iter()
        .any(|d| list_dir(d).iter().any(is_test))
        .then_some(PytestConfig::Manifest(manifest))
}

fn list_dir(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|entries| entries.flatten().map(|e| e.path()).collect()).unwrap_or_default()
}

/// The runners of `root`, or when it has none, of every folder the graph walk visits
/// below it (as `run_all_commands` in affected-tests does). Each runner once, with the
/// folders it was found in relative to `root`, sorted; no folders means `root` itself.
pub fn detect_runners(root: &Path) -> Vec<(Framework, Vec<String>)> {
    let here = detect_frameworks(root);
    if !here.is_empty() {
        return here.into_iter().map(|r| (r, Vec::new())).collect();
    }
    let mut dirs: Vec<PathBuf> = gaffer_core::graph::walk_dirs(root).collect();
    dirs.sort();
    let rel = |dir: &Path| dir.strip_prefix(root).unwrap_or(dir).to_string_lossy().replace('\\', "/");
    let mut found: Vec<(Framework, Vec<String>)> = Vec::new();
    for dir in dirs {
        for runner in detect_frameworks(&dir) {
            // A workspace member runs from its workspace root, so a workspace is one folder.
            let folder = if runner == Framework::CargoTest { rel(&cargo_workspace_root(&dir)) } else { rel(&dir) };
            match found.iter_mut().find(|(r, _)| r.to_string() == runner.to_string()) {
                Some((_, folders)) if folders.contains(&folder) => {}
                Some((_, folders)) => folders.push(folder),
                None => found.push((runner, vec![folder])),
            }
        }
    }
    for (_, folders) in &mut found {
        match folders.iter().position(String::is_empty) {
            Some(_) if folders.len() == 1 => folders.clear(),
            Some(i) => folders[i] = ".".to_string(),
            None => {}
        }
    }
    found
}

/// `vitest (vitest.config.ts) in apps/web, packages/shared`, or the runner alone at the root.
pub fn runner_label(runner: &Framework, folders: &[String]) -> String {
    if folders.is_empty() {
        runner.to_string()
    } else {
        format!("{runner} in {}", folders.join(", "))
    }
}

/// The package directory (relative to `project_root`) whose runner runs `test_file`, and
/// that runner. Walks up from the file's directory to the root; the first directory with a
/// detected framework that runs the file's language wins. Where it has several, a file with an `e2e` path segment goes to
/// Playwright when present, any other file to the first one.
pub fn runner_for(project_root: &Path, test_file: &Path) -> Option<(PathBuf, Framework)> {
    if test_file.is_absolute() {
        return None;
    }
    let is_e2e = test_file.components().any(|c| c.as_os_str() == "e2e");
    let ext = test_file.extension().and_then(|e| e.to_str()).unwrap_or("");
    let dir = test_file.parent().unwrap_or(Path::new(""));
    dir.ancestors().find_map(|d| {
        let mut fws = detect_frameworks(&project_root.join(d));
        fws.retain(|f| runs_extension(f, ext));
        let playwright = fws.iter().position(|f| matches!(f, Framework::Playwright(_)));
        let pick = if is_e2e { playwright.unwrap_or(0) } else { 0 };
        (!fws.is_empty()).then(|| (d.to_path_buf(), fws.swap_remove(pick)))
    })
}

/// False when `fw` cannot run a test file with extension `ext`, so a crate with a package.json
/// sends its `.rs` tests to cargo and its `.test.js` files to Vitest.
fn runs_extension(fw: &Framework, ext: &str) -> bool {
    const JS: &[&str] = &["js", "jsx", "ts", "tsx", "mjs", "cjs", "mts", "cts", "vue"];
    match fw {
        Framework::Vitest(_) | Framework::Jest(_) | Framework::Playwright(_) | Framework::Mocha(_) => JS.contains(&ext),
        Framework::CargoTest => ext == "rs",
        Framework::Go => ext == "go",
        Framework::Pytest(_) => ext == "py",
        Framework::Maven | Framework::Gradle(_) => ["java", "kt", "groovy", "scala"].contains(&ext),
        _ => true,
    }
}

/// Check if a framework already has a reporter configured, or provide
/// setup instructions for the user to add one manually.
pub fn check_reporter(framework: &Framework) -> PatchResult {
    match framework {
        Framework::Vitest(path) if path.ends_with("package.json") => PatchResult::Instructions(vitest_without_config_instructions()),
        Framework::Vitest(config_path) => check_or_instruct_js(config_path, vitest_instructions),
        Framework::Playwright(config_path) => check_or_instruct_js(config_path, playwright_instructions),
        Framework::Pytest(pytest_config) => check_or_instruct_pytest(pytest_config),
        Framework::Jest(config_path) => check_or_instruct_jest(config_path),
        Framework::Go => PatchResult::Instructions(go_instructions()),
        Framework::Rspec => PatchResult::Instructions(rspec_instructions()),
        Framework::DotNet(_) => PatchResult::Instructions(dotnet_instructions()),
        Framework::CargoTest => PatchResult::Instructions(cargo_test_steps(false, Some(""), "ci")),
        Framework::PHPUnit(config_path) => PatchResult::Instructions(phpunit_instructions(config_path)),
        Framework::Mocha(config_path) => PatchResult::Instructions(mocha_instructions(config_path)),
        Framework::Maven => PatchResult::Instructions(maven_instructions()),
        Framework::Gradle(build) => PatchResult::Instructions(gradle_instructions(build)),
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
        Framework::Jest(_) => job(&node, format!("{run} jest --json --outputFile={GAFFER_JEST_JSON_PATH}"), GAFFER_JEST_JSON_PATH),
        Framework::Mocha(_) => job(
            &node,
            format!("{run} mocha --reporter mocha-junit-reporter --reporter-options mochaFile={junit}"),
            junit,
        ),
        Framework::Pytest(_) => job(PYTHON_SETUP, format!("pytest --junitxml={junit}"), junit),
        Framework::Go => job(
            GO_SETUP,
            format!("go install gotest.tools/gotestsum@latest && gotestsum --junitfile {junit} -- -count=1 ./..."),
            junit,
        ),
        Framework::Rspec if ctx.rspec_junit => job(
            "",
            format!("bundle install && bundle exec rspec --format progress --format RspecJunitFormatter --out {junit}"),
            junit,
        ),
        Framework::Rspec => None,
        // The SDK ships a TRX logger and no JUnit one.
        Framework::DotNet(_) => job("", "dotnet test --logger trx --results-directory .gaffer/reports".into(), ".gaffer/reports/"),
        // The cargo2junit route needs nightly; nextest writes JUnit on stable once `.config/nextest.toml` asks.
        Framework::CargoTest if ctx.nextest_junit => job(
            "",
            "cargo install cargo-nextest --locked && cargo nextest run --profile ci".into(),
            "target/nextest/ci/junit.xml",
        ),
        Framework::CargoTest => None,
        Framework::PHPUnit(_) => job("", format!("composer install && vendor/bin/phpunit --log-junit {junit}"), junit),
        // Surefire writes one report per test class, not the one report path a job names.
        Framework::Maven | Framework::Gradle(_) => None,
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
        "Vitest — add a JSON reporter inside `test` in {filename}:\n\n\
         {sp}test: {{\n\
         {sp}{sp}reporters: ['default', 'json'],\n\
         {sp}{sp}outputFile: {{\n\
         {sp}{sp}{sp}json: '{path}',\n\
         {sp}{sp}}},\n\
         {sp}}},\n",
        sp = "  ",
        path = GAFFER_VITEST_JSON_PATH
    )
}

fn vitest_without_config_instructions() -> String {
    format!(
        "Vitest — no vitest.config.* here; create vitest.config.ts with a JSON reporter:\n\n\
         {sp}import {{ defineConfig }} from 'vitest/config'\n\n\
         {sp}export default defineConfig({{\n\
         {sp}{sp}test: {{\n\
         {sp}{sp}{sp}reporters: ['default', 'json'],\n\
         {sp}{sp}{sp}outputFile: {{ json: '{path}' }},\n\
         {sp}{sp}}},\n\
         {sp}}})\n",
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
        PytestConfig::Manifest(_) => format!(
            "Pytest — write JUnit output with a flag:\n\n\
             {sp}gaffer test -- pytest --junitxml={path}\n",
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

/// The dev-dependency install command for the lockfile nearest above `config_path`: pnpm without one.
fn add_dev(config_path: &Path) -> &'static str {
    let locks = [("package-lock.json", "npm install -D"), ("yarn.lock", "yarn add -D"), ("pnpm-lock.yaml", "pnpm add -D"), ("bun.lock", "bun add -d"), ("bun.lockb", "bun add -d")];
    config_path
        .ancestors()
        .skip(1)
        .find_map(|dir| locks.iter().find(|(lock, _)| dir.join(lock).exists()).map(|(_, add)| *add))
        .unwrap_or("pnpm add -D")
}

/// Check if Jest already runs jest-junit; if not, show instructions. In package.json only the
/// `"jest"` key counts: jest-junit in `devDependencies` is installed, not configured.
fn check_or_instruct_jest(config_path: &Path) -> PatchResult {
    let content = std::fs::read_to_string(config_path).unwrap_or_default();
    let config = if config_path.ends_with("package.json") {
        serde_json::from_str::<serde_json::Value>(&content).map(|pkg| pkg["jest"].to_string()).unwrap_or_default()
    } else {
        content
    };
    if config.contains("jest-junit") {
        return PatchResult::AlreadyConfigured { file: config_path.to_path_buf(), format: "JUnit" };
    }
    PatchResult::Instructions(jest_instructions(config_path))
}

/// The reporter options are plain JSON so the same lines fit `jest.config.*` and package.json's
/// `"jest"` key. jest-junit's default names are Jest's own full names, which the JSON report
/// gives too, so switching between the two keeps each test's history.
fn jest_instructions(config_path: &Path) -> String {
    let filename = config_path.file_name().unwrap_or_default().to_string_lossy();
    let target = if filename == "package.json" { "the \"jest\" key in package.json".to_string() } else { filename.to_string() };
    let add = add_dev(config_path);
    format!(
        "Jest needs a report file for structured output.\n\n\
         Option 1 — built-in JSON reporter (no install, no config):\n\
         {sp}gaffer test -- npx jest --json --outputFile={GAFFER_JEST_JSON_PATH}\n\n\
         Option 2 — JUnit:\n\
         {sp}1. Install: {add} jest-junit\n\
         {sp}2. Add to {target}:\n\n\
         {sp}{sp}\"reporters\": [\"default\", [\"jest-junit\", {{\"outputDirectory\": \".gaffer/reports\", \"outputName\": \"junit.xml\", \"addFileAttribute\": \"true\"}}]]\n\n\
         Option 3 — CTRF:\n\
         {sp}1. Install: {add} jest-ctrf-json-reporter\n\
         {sp}2. Add to {target}:\n\n\
         {sp}{sp}\"reporters\": [\"default\", [\"jest-ctrf-json-reporter\", {{\"outputDir\": \".gaffer/reports\"}}]]\n",
        sp = "  ",
    )
}

fn go_instructions() -> String {
    format!(
        "Go test — gotestsum writes the JUnit report gaffer reads:\n\n\
         {sp}1. Install: go install gotest.tools/gotestsum@latest\n\
         {sp}   gotestsum's latest release needs a recent Go (1.24+). On an older Go, pin a release:\n\
         {sp}   go install gotest.tools/gotestsum@v1.12.3\n\
         {sp}2. Run: gaffer test -- gotestsum --junitfile {path} -- -count=1 ./...\n",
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
    ".NET — the SDK's built-in TRX logger writes TestResults/*.trx, which gaffer reads:\n\n   \
     gaffer test -- dotnet test --logger trx\n"
        .to_string()
}

/// True when `argv` runs cargo's built-in test runner (`cargo test`, `cargo +nightly test`,
/// `/usr/bin/cargo --locked test`), which writes no report file gaffer can read (GAF-929).
pub fn is_cargo_test(argv: &[String]) -> bool {
    matches!(cargo_subcommand(argv), Some("test" | "t"))
}

/// The cargo subcommand `argv` runs (`test` in `cargo +nightly --locked test`); None when it is not cargo.
pub fn cargo_subcommand(argv: &[String]) -> Option<&str> {
    let (program, rest) = argv.split_first()?;
    if Path::new(program).file_stem().is_none_or(|s| s != "cargo") {
        return None;
    }
    let mut args = rest.iter().skip_while(|a| a.starts_with('+'));
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--color" | "--config" | "-Z" | "-C" => {
                args.next();
            }
            a if a.starts_with('-') => {}
            a => return Some(a),
        }
    }
    None
}

/// True when `argv` runs `go test` (`go test ./...`, `/usr/local/go/bin/go test -v`), which writes no report file.
pub fn is_go_test(argv: &[String]) -> bool {
    let Some((program, rest)) = argv.split_first() else { return false };
    // `go -C <dir> test`: -C takes a value, which is not the subcommand.
    let rest = if rest.first().is_some_and(|a| a == "-C") { rest.get(2..).unwrap_or_default() } else { rest };
    Path::new(program).file_stem().is_some_and(|s| s == "go") && rest.iter().find(|a| !a.starts_with('-')).is_some_and(|a| a == "test")
}

/// True when `argv` runs pytest (`pytest`, `py.test`, `python -m pytest`, `uv run pytest`) without
/// `--junitxml`, the flag that makes it write a report.
pub fn is_pytest_without_junitxml(argv: &[String]) -> bool {
    let runs_pytest = argv.iter().any(|a| Path::new(a).file_name().is_some_and(|n| n == "pytest" || n == "py.test"));
    runs_pytest && !argv.iter().any(|a| a.starts_with("--junitxml") || a.starts_with("--junit-xml"))
}

/// The runner `argv` runs when it writes no report file as given: `pytest` without `--junitxml`,
/// or `dotnet` for `dotnet test` without a TRX logger.
pub fn runner_without_report(argv: &[String]) -> Option<&'static str> {
    if is_pytest_without_junitxml(argv) {
        return Some("pytest");
    }
    let dotnet_test = argv.first().is_some_and(|a| Path::new(a).file_name().is_some_and(|n| n == "dotnet")) && argv.get(1).is_some_and(|a| a == "test");
    let trx = argv.windows(2).any(|w| matches!(w[0].as_str(), "--logger" | "-l") && w[1].starts_with("trx"))
        || argv.iter().any(|a| a.starts_with("--logger:trx") || a.starts_with("--logger=trx"));
    (dotnet_test && !trx).then_some("dotnet")
}

/// The nextest profile that writes JUnit (`[profile.<name>.junit]` with a `path`) in the
/// nearest `.config/nextest.toml` at or above the crate in `dir` and no higher than its
/// workspace root (see [`cargo_workspace_root`]): `ci` when it has one, else the first by name.
pub fn nextest_junit_profile(dir: &Path) -> Option<String> {
    let root = cargo_workspace_root(dir);
    let file = dir
        .ancestors()
        .take_while(|d| d.starts_with(&root))
        .map(|d| d.join(".config/nextest.toml"))
        .find(|f| f.is_file())?;
    let config: toml::Table = std::fs::read_to_string(file).ok()?.parse().ok()?;
    let profiles = config.get("profile")?.as_table()?;
    let writes_junit = |name: &str| {
        profiles.get(name).and_then(|p| p.get("junit")).and_then(|j| j.get("path")).is_some_and(toml::Value::is_str)
    };
    if writes_junit("ci") {
        return Some("ci".to_string());
    }
    profiles.keys().find(|name| writes_junit(name)).cloned()
}

/// The root of the Cargo workspace that owns the crate in `dir`: the first folder at or above
/// it whose `Cargo.toml` has a `[workspace]`, when that folder is `dir` or its `members` match
/// `dir` and its `exclude` does not. Otherwise `dir` itself, as Cargo builds it on its own.
// shortcut: ignores `package.workspace` and path dependencies that join a workspace implicitly, read them if a real project relies on that
fn cargo_workspace_root(dir: &Path) -> PathBuf {
    let read = |d: &Path| -> Option<toml::Table> { std::fs::read_to_string(d.join("Cargo.toml")).ok()?.parse().ok() };
    let Some((root, workspace)) = dir
        .ancestors()
        .find_map(|d| Some((d, read(d)?.get("workspace")?.as_table()?.clone())))
    else {
        return dir.to_path_buf();
    };
    let rel = dir.strip_prefix(root).unwrap_or(dir);
    let listed = |key: &str| {
        workspace.get(key).and_then(toml::Value::as_array).is_some_and(|globs| {
            globs.iter().filter_map(toml::Value::as_str).any(|g| {
                glob::Pattern::new(g.trim_start_matches("./").trim_end_matches('/')).is_ok_and(|p| p.matches_path(rel))
            })
        })
    };
    if root == dir || (listed("members") && !listed("exclude")) {
        root.to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// The nextest setup for the crates in `folders` of `root` (`root` itself when none), without
/// the steps already done: installing cargo-nextest, and a JUnit profile in each workspace.
pub fn cargo_test_setup(root: &Path, folders: &[String], installed: bool) -> String {
    let folders: Vec<&str> = if folders.is_empty() { vec!["."] } else { folders.iter().map(String::as_str).collect() };
    let profiles: Vec<Option<String>> = folders.iter().map(|f| nextest_junit_profile(&root.join(f))).collect();
    let missing: Vec<&str> = folders.iter().zip(&profiles).filter(|(_, p)| p.is_none()).map(|(f, _)| *f).collect();
    let add_to = match missing.len() {
        0 => None,
        n if n == folders.len() => Some(String::new()),
        _ => Some(format!(" of {}", missing.join(", "))),
    };
    let profile = profiles.iter().flatten().next().map_or("ci", String::as_str);
    cargo_test_steps(installed, add_to.as_deref(), profile)
}

/// `add_to`: where the profile still has to be added, after "at the workspace root"; None when it is set up.
fn cargo_test_steps(installed: bool, add_to: Option<&str>, profile: &str) -> String {
    let sp = "   ";
    let mut steps: Vec<String> = Vec::new();
    if !installed {
        steps.push("Install: cargo install cargo-nextest --locked".to_string());
    }
    if let Some(add_to) = add_to {
        steps.push(format!(
            "Add to .config/nextest.toml at the workspace root{add_to}:\n\n{sp}{sp}[profile.{profile}.junit]\n{sp}{sp}path = \"junit.xml\"\n"
        ));
    }
    steps.push(format!(
        "Run: gaffer test -- cargo nextest run --profile {profile}\n{sp}   (the report lands in target/nextest/{profile}/)"
    ));
    let steps: Vec<String> = steps.iter().enumerate().map(|(i, step)| format!("{sp}{}. {step}", i + 1)).collect();
    format!("Cargo test writes no report file. cargo-nextest writes JUnit with a profile:\n\n{}\n", steps.join("\n"))
}

/// `./gradlew` beside `build` when the wrapper is there, else `gradle`.
pub fn gradle_program(build: &Path) -> &'static str {
    if build.with_file_name("gradlew").exists() { "./gradlew" } else { "gradle" }
}

fn gradle_instructions(build: &Path) -> String {
    format!(
        "Gradle — the test task already writes JUnit XML to build/test-results/test/. No setup needed:\n\n   \
         gaffer test -- {} test\n",
        gradle_program(build)
    )
}

fn maven_instructions() -> String {
    "Maven — Surefire already writes JUnit XML to target/surefire-reports/. No setup needed:\n\n   \
     gaffer test -- mvn test\n"
        .to_string()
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

fn mocha_instructions(config_path: &Path) -> String {
    let add = add_dev(config_path);
    format!(
        "Mocha — use a reporter package for structured output:\n\n\
         Option 1 — JUnit:\n\
         {sp}1. Install: {add} mocha-junit-reporter\n\
         {sp}2. Run: mocha --reporter mocha-junit-reporter --reporter-options mochaFile={path}\n\n\
         Option 2 — CTRF:\n\
         {sp}1. Install: {add} mocha-ctrf-json-reporter\n\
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
        assert_eq!(cargo_subcommand(&argv("cargo +nightly --locked nextest run")), Some("nextest"));
        assert_eq!(cargo_subcommand(&argv("pnpm nextest")), None);
    }

    /// GAF-1098 AC5: one set of steps for the workspace, without the steps already done.
    #[test]
    fn cargo_setup_groups_a_workspace_and_leaves_out_what_is_done() {
        let dir = temp_dir();
        let write = |f: &str, text: &str| {
            fs::create_dir_all(dir.path().join(f).parent().unwrap()).unwrap();
            fs::write(dir.path().join(f), text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\"core\", \"cli\"]\nexclude = [\"examples/demo\"]\n");
        write("core/Cargo.toml", "[package]\nname = \"core\"\n");
        write("cli/Cargo.toml", "[package]\nname = \"cli\"\n");
        write("examples/demo/Cargo.toml", "[package]\nname = \"demo\"\n\n[workspace]\n");
        let runners = detect_runners(dir.path());
        assert_eq!(runners, [(Framework::CargoTest, vec![".".to_string(), "examples/demo".to_string()])]);
        let folders = &runners[0].1;

        let fresh = cargo_test_setup(dir.path(), folders, false);
        assert!(fresh.contains("1. Install") && fresh.contains("2. Add to .config/nextest.toml at the workspace root:"), "{fresh}");

        write(".config/nextest.toml", "[profile.junit.junit]\npath = \"junit.xml\"\n");
        let partial = cargo_test_setup(dir.path(), folders, true);
        assert!(!partial.contains("Install"), "{partial}");
        assert!(partial.contains("1. Add to .config/nextest.toml at the workspace root of examples/demo:"), "{partial}");
        assert!(partial.contains("2. Run: gaffer test -- cargo nextest run --profile junit"), "{partial}");

        let done = cargo_test_setup(dir.path(), &[], true);
        assert!(done.contains("1. Run: gaffer test -- cargo nextest run --profile junit") && !done.contains("2."), "{done}");
    }

    #[test]
    fn is_go_test_matches_only_go_test() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        for yes in ["go test ./...", "/usr/local/go/bin/go test -v ./a", "go -C svc test ./..."] {
            assert!(is_go_test(&argv(yes)), "{yes}");
        }
        for no in ["gotestsum -- ./...", "go build ./...", "go vet", "go", "go -C test build", "cargo test", ""] {
            assert!(!is_go_test(&argv(no)), "{no}");
        }
    }

    #[test]
    fn dotnet_test_without_a_trx_logger_writes_no_report() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        assert_eq!(runner_without_report(&argv("dotnet test")), Some("dotnet"));
        assert_eq!(runner_without_report(&argv("pytest -q")), Some("pytest"));
        assert_eq!(runner_without_report(&argv("dotnet test --filter Name~trx")), Some("dotnet"));
        for no in ["dotnet test --logger trx", "dotnet test -l trx;LogFileName=a.trx", "dotnet test --logger:trx", "dotnet build", "cargo test"] {
            assert_eq!(runner_without_report(&argv(no)), None, "{no}");
        }
    }

    #[test]
    fn pytest_without_junitxml_is_a_runner_that_writes_no_report() {
        let argv = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        for yes in ["pytest", "python -m pytest -q", "uv run pytest tests", ".venv/bin/pytest", "py.test"] {
            assert!(is_pytest_without_junitxml(&argv(yes)), "{yes}");
        }
        for no in ["pytest --junitxml=r.xml", "python -m pytest --junit-xml r.xml", "npx jest", "python test_x.py", ""] {
            assert!(!is_pytest_without_junitxml(&argv(no)), "{no}");
        }
    }

    #[test]
    fn nextest_junit_profile_is_ci_else_the_first_by_name_with_a_junit_path() {
        let dir = temp_dir();
        let krate = dir.path().join("crates/a");
        std::fs::create_dir_all(&krate).unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
        assert_eq!(nextest_junit_profile(&krate), None, "no file");

        std::fs::create_dir_all(dir.path().join(".config")).unwrap();
        let profile = |toml: &str| {
            std::fs::write(dir.path().join(".config/nextest.toml"), toml).unwrap();
            nextest_junit_profile(&krate)
        };
        assert_eq!(profile("[profile.ci]\nretries = 2\n"), None, "profile without junit");
        assert_eq!(profile("[profile.ci.junit]\nstore-success-output = true\n"), None, "junit without a path");
        assert_eq!(profile("[profile.ci.junit]\npath = \"junit.xml\"\n").as_deref(), Some("ci"));
        assert_eq!(profile("[profile.zeta.junit]\npath = \"j.xml\"\n[profile.ci.junit]\npath = \"j.xml\"\n").as_deref(), Some("ci"));
        assert_eq!(
            profile("[profile.ci]\nretries = 1\n[profile.zeta]\njunit.path = \"j.xml\"\n[profile.beta.junit]\npath = \"j.xml\"\n").as_deref(),
            Some("beta")
        );
    }

    #[test]
    fn nextest_junit_profile_stops_at_the_crates_own_workspace_root() {
        let dir = temp_dir();
        let write = |rel: &str, text: &str| {
            let path = dir.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(".config/nextest.toml", "[profile.ci.junit]\npath = \"junit.xml\"\n");
        write("Cargo.toml", "[workspace]\nmembers = [\"core\", \"crates/*\"]\nexclude = [\"crates/skip\"]\n");
        for krate in ["core", "crates/a", "crates/skip", "examples/demo"] {
            write(&format!("{krate}/Cargo.toml"), "[package]\nname = \"x\"\n");
        }
        let profile = |krate: &str| nextest_junit_profile(&dir.path().join(krate));
        assert_eq!(profile("core").as_deref(), Some("ci"));
        assert_eq!(profile("crates/a").as_deref(), Some("ci"), "globbed member");
        assert_eq!(profile("examples/demo"), None, "not a member");
        assert_eq!(profile("crates/skip"), None, "excluded");
        write("examples/demo/.config/nextest.toml", "[profile.own.junit]\npath = \"j.xml\"\n");
        assert_eq!(profile("examples/demo").as_deref(), Some("own"), "its own profile");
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
    fn a_crate_is_a_cargo_runner_without_tests_dir_and_a_workspace_is_not() {
        let dir = temp_dir();
        fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"a\"]\n").unwrap();
        fs::create_dir(dir.path().join("tests")).unwrap();
        assert!(detect_frameworks(dir.path()).is_empty());
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        assert!(matches!(detect_frameworks(dir.path())[..], [Framework::CargoTest]));
    }

    #[test]
    fn runners_in_subfolders_are_named_once_with_their_folders() {
        let dir = temp_dir();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        for pkg in ["packages/shared", "apps/web", "apps/api"] {
            fs::create_dir_all(dir.path().join(pkg)).unwrap();
        }
        fs::write(dir.path().join("packages/shared/vitest.config.ts"), "").unwrap();
        fs::write(dir.path().join("apps/web/vitest.config.ts"), "").unwrap();
        fs::write(dir.path().join("apps/api/jest.config.js"), "").unwrap();
        let labels: Vec<String> = detect_runners(dir.path()).iter().map(|(r, f)| runner_label(r, f)).collect();
        assert_eq!(labels, ["jest (jest.config.js) in apps/api", "vitest (vitest.config.ts) in apps/web, packages/shared"]);
    }

    #[test]
    fn a_cargo_workspace_finds_its_crates_and_a_root_runner_stops_the_search() {
        let dir = temp_dir();
        fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = [\"crates/a\"]\n").unwrap();
        fs::create_dir_all(dir.path().join("crates/a")).unwrap();
        fs::write(dir.path().join("crates/a/Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        assert_eq!(detect_runners(dir.path()), [(Framework::CargoTest, Vec::new())], "a member runs from the workspace root");

        fs::write(dir.path().join("pom.xml"), "<project/>").unwrap();
        assert_eq!(detect_runners(dir.path()), [(Framework::Maven, Vec::new())]);
    }

    #[test]
    fn rust_go_and_maven_setup_name_a_command_that_writes_a_report() {
        let text = |r: Framework| match check_reporter(&r) {
            PatchResult::Instructions(t) => t,
            other => panic!("expected instructions, got {other:?}"),
        };
        let cargo = text(Framework::CargoTest);
        assert!(cargo.contains("[profile.ci.junit]\n      path = \"junit.xml\""), "{cargo}");
        assert!(cargo.contains("gaffer test -- cargo nextest run --profile ci"), "{cargo}");
        let go = text(Framework::Go);
        assert!(go.contains("gotest.tools/gotestsum@v1.12.3"), "{go}");
        assert!(go.contains("gaffer test -- gotestsum --junitfile .gaffer/reports/junit.xml -- -count=1 ./..."), "{go}");
        assert!(text(Framework::Maven).contains("gaffer test -- mvn test"));
        let dir = temp_dir();
        assert!(text(Framework::Gradle(dir.path().join("build.gradle"))).contains("gaffer test -- gradle test"));
        fs::write(dir.path().join("gradlew"), "").unwrap();
        assert!(text(Framework::Gradle(dir.path().join("build.gradle"))).contains("gaffer test -- ./gradlew test"));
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

    /// GAF-1102: a package that lists vitest and has no config file runs Vitest, as Jest from package.json does.
    #[test]
    fn vitest_in_package_json_is_a_runner_unless_it_is_the_workspace_root() {
        let dir = temp_dir();
        fs::write(dir.path().join("package.json"), r#"{"devDependencies":{"vitest":"^3","jest":"^29"}}"#).unwrap();
        let fws = detect_frameworks(dir.path());
        assert!(matches!(&fws[0], Framework::Vitest(p) if p.ends_with("package.json")), "{fws:?}");
        assert!(matches!(&fws[1], Framework::Jest(_)), "{fws:?}");
        match check_reporter(&fws[0]) {
            PatchResult::Instructions(msg) => assert!(msg.contains("create vitest.config.ts") && msg.contains("vitest-results.json"), "{msg}"),
            other => panic!("expected instructions, got {other:?}"),
        }
        fs::write(dir.path().join("pnpm-workspace.yaml"), "packages: ['packages/*']\n").unwrap();
        assert!(detect_frameworks(dir.path()).is_empty());
    }

    #[test]
    fn a_crate_with_vitest_in_package_json_runs_rs_tests_with_cargo_and_js_tests_with_vitest() {
        let dir = temp_dir();
        fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        fs::write(dir.path().join("package.json"), r#"{"devDependencies":{"vitest":"^3"}}"#).unwrap();
        let runner = |f: &str| runner_for(dir.path(), Path::new(f)).map(|(_, fw)| fw.to_string());
        assert_eq!(runner("tests/junit_tests.rs").as_deref(), Some("cargo test"));
        assert_eq!(runner("trace.test.js").as_deref(), Some("vitest (package.json)"));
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
                assert!(msg.contains("  test: {\n    reporters: ['default', 'json'],"), "{msg}");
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
        let json = text.find("--json --outputFile=.gaffer/reports/").expect("names the built-in JSON reporter");
        assert!(json < text.find("jest-junit").unwrap(), "JSON reporter comes first");
        assert!(text.contains("Add to jest.config.js:"), "{text}");
    }

    /// GAF-1117: jest-junit counts as configured in Jest's config, not in `devDependencies` alone.
    #[test]
    fn jest_junit_already_configured_is_ready() {
        let dir = temp_dir();
        for (file, content, ready) in [
            ("jest.config.js", "module.exports = { reporters: ['default', 'jest-junit'] }", true),
            ("package.json", r#"{"jest": {"reporters": ["default", ["jest-junit", {}]]}}"#, true),
            ("package.json", r#"{"devDependencies": {"jest-junit": "^17"}, "jest": {}}"#, false),
        ] {
            let config = dir.path().join(file);
            fs::write(&config, content).unwrap();
            let result = check_reporter(&Framework::Jest(config));
            assert_eq!(matches!(result, PatchResult::AlreadyConfigured { format: "JUnit", .. }), ready, "{content}: {result:?}");
        }
    }

    #[test]
    fn jest_in_package_json_gets_json_it_can_paste() {
        let text = jest_instructions(Path::new("proj/package.json"));
        assert!(!text.contains("(or package.json)"), "{text}");
        assert_eq!(text.matches("Add to the \"jest\" key in package.json:").count(), 2, "{text}");
        let snippets: Vec<&str> = text.lines().map(str::trim).filter(|l| l.starts_with("\"reporters\"")).collect();
        assert_eq!(snippets.len(), 2, "{text}");
        for line in snippets {
            let parsed: serde_json::Value = serde_json::from_str(&format!("{{{line}}}")).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(parsed["reporters"][0], "default");
        }
        // jest-junit's default class and title templates, which give Jest's own full names.
        assert!(!text.contains("Template"), "{text}");
    }

    #[test]
    fn jest_and_mocha_install_with_the_projects_package_manager() {
        for (lockfile, add) in [("package-lock.json", "npm install -D"), ("yarn.lock", "yarn add -D"), ("pnpm-lock.yaml", "pnpm add -D"), ("bun.lock", "bun add -d"), ("", "pnpm add -D")] {
            let dir = temp_dir();
            if !lockfile.is_empty() {
                fs::write(dir.path().join(lockfile), "").unwrap();
            }
            fs::create_dir(dir.path().join("web")).unwrap();
            let jest = jest_instructions(&dir.path().join("web/jest.config.js"));
            let mocha = mocha_instructions(&dir.path().join("web/.mocharc.yml"));
            for text in [jest, mocha] {
                assert!(text.contains(&format!("Install: {add} ")), "{lockfile}: {text}");
                assert_eq!(text.matches("Install: ").count(), text.matches(&format!("Install: {add} ")).count(), "{lockfile}: {text}");
            }
        }
    }

    #[test]
    fn dotnet_writes_trx_and_a_solutions_test_projects_are_one_runner() {
        let dir = temp_dir();
        for proj in ["tests/A.Tests", "tests/B.Tests"] {
            fs::create_dir_all(dir.path().join(proj)).unwrap();
            let name = proj.rsplit('/').next().unwrap();
            fs::write(dir.path().join(proj).join(format!("{name}.csproj")), "<PackageReference Include=\"Microsoft.NET.Test.Sdk\" />").unwrap();
        }
        let labels: Vec<String> = detect_runners(dir.path()).iter().map(|(r, f)| runner_label(r, f)).collect();
        assert_eq!(labels, ["dotnet test in tests/A.Tests, tests/B.Tests"]);
        let PatchResult::Instructions(text) = check_reporter(&Framework::DotNet(PathBuf::from("A.Tests.csproj"))) else { panic!() };
        assert!(text.contains("gaffer test -- dotnet test --logger trx\n"), "{text}");
        assert!(!text.contains("junit"), "{text}");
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

    /// GAF-1095 AC5: Jest and pytest without a config file, and Maven.
    #[test]
    fn jest_and_pytest_without_config_and_maven_are_detected() {
        let detect = |files: &[(&str, &str)]| {
            let dir = temp_dir();
            for (f, text) in files {
                let path = dir.path().join(f);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            detect_frameworks(dir.path()).iter().map(ToString::to_string).collect::<Vec<_>>()
        };
        assert_eq!(detect(&[("package.json", r#"{"devDependencies": {"jest": "^30"}}"#)]), ["jest (package.json)"]);
        assert_eq!(detect(&[("package.json", r#"{"jest": {"testEnvironment": "node"}}"#)]), ["jest (package.json)"]);
        assert!(detect(&[("package.json", r#"{"workspaces": ["a"], "devDependencies": {"jest": "^30"}}"#)]).is_empty());
        assert!(detect(&[("package.json", r#"{"devDependencies": {"jest-junit": "^17"}}"#)]).is_empty());
        assert_eq!(detect(&[("requirements-dev.txt", "pytest>=8\n")]), ["pytest (requirements-dev.txt)"]);
        assert_eq!(detect(&[("pyproject.toml", "[project]\ndependencies = [\"pytest\"]\n")]), ["pytest (pyproject.toml)"]);
        assert_eq!(detect(&[("pyproject.toml", "[project]\nname = \"a\"\n"), ("tests/test_a.py", "")]), ["pytest (pyproject.toml)"]);
        assert_eq!(detect(&[("setup.py", ""), ("a_test.py", "")]), ["pytest (setup.py)"]);
        assert!(detect(&[("pyproject.toml", "[project]\nname = \"a\"\n")]).is_empty());
        assert!(detect(&[("tests/test_a.py", "")]).is_empty());
        assert_eq!(detect(&[("pom.xml", "<project/>")]), ["maven (pom.xml)"]);
        assert_eq!(detect(&[("build.gradle.kts", "")]), ["gradle (build.gradle.kts)"]);
    }
}
