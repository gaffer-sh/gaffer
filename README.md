# Gaffer CLI

Test analytics and intelligence for your CI pipeline. Run tests, detect flaky tests, track health trends, and sync results to [gaffer.sh](https://gaffer.sh).

## Install

Homebrew (macOS, Linux):

```sh
brew install gaffer-sh/tap/gaffer
```

Or via the install script (macOS, Linux):

```sh
curl -fsSL https://app.gaffer.sh/install.sh | sh
```

## Quick Start

```sh
# Set up authentication and configure your project
gaffer init

# Run tests with analytics
gaffer test -- npm test

# Or point at existing report files
gaffer test --report results.xml -- npm test
```

## Commands

### `gaffer test -- <command>`

Wraps your test command and analyzes the results. Discovers report files (JUnit XML, Jest/Vitest JSON, Playwright JSON, CTRF, TRX) and coverage files (LCOV, Cobertura, JaCoCo, Clover), then provides:

- Pass/fail/skip/flaky counts
- Failure clustering (groups related failures by root cause)
- Health score trending
- Coverage summary
- Automatic sync to [gaffer.sh](https://gaffer.sh) dashboard

**Flags:**

| Flag | Description |
|------|-------------|
| `--report <path>` | Explicit report file path (repeatable) |
| `--format json` | JSON output to stdout (default: human-readable stderr) |
| `--show-errors` | Show full error messages and context for failed tests |
| `--compare <branch>` | Compare against the latest run on a branch (e.g. `--compare=main`) |
| `--fail-on <mode>` | Override exit code by failure classification (`new` exits 0 when only pre-existing or flaky failures exist) |
| `--affected` | Run only the tests the changed files affect (changed against the default branch, or given with `--files`). The trailing `-- <cmd>` is the command that runs everything |
| `--files <paths>` | Changed source files. Only meaningful with `--affected` (repeatable) |
| `--no-graph` | With `--affected`, disable the import-graph strategy |
| `--on-empty <auto\|skip\|fail>` | With `--affected`, exit-code policy when there is nothing to run. `auto` (default) and `skip` exit 0; `fail` exits 1 |
| `--token <token>` | Auth token (overrides `GAFFER_TOKEN` env var and config) |

**Run only affected tests:**

```sh
# Map changed source files to affected tests and run them in one invocation
gaffer test --affected --files src/auth.ts src/api.ts
```

### `gaffer query <subcommand>`

Query local test intelligence from the run store: `gaffer/data.db` in the repository's git folder, or `.gaffer/data.db` outside git. Returns JSON by default, or human-readable output with `--pretty`.

| Subcommand | Description |
|------------|-------------|
| `health` | Health score and trend |
| `flaky` | Flaky tests ranked by composite score |
| `slowest` | Top N slowest tests (`--limit`, default 10) |
| `runs` | Recent test runs with counts (`--limit`, default 20) |
| `history <test>` | Pass/fail history for a specific test (`--limit`, default 50) |
| `failures <pattern>` | Search failures by error/name pattern (`--limit`, default 50) |

### `gaffer affected-tests`

Map changed source files to relevant test specs. Returns affected test files and a suggested run command. Runs three strategies by default: naming convention, directory proximity, and static import-graph reverse-reachability.

```sh
gaffer affected-tests --files src/auth.ts src/api.ts
```

| Flag | Description |
|------|-------------|
| `--files <paths>` | Changed source files (repeatable). Default: the files changed against the default branch |
| `--format <human\|json>` | Output format (default: `json`) |
| `--pretty` | Human-readable output. Equivalent to `--format human` |
| `--no-graph` | Disable the import-graph strategy; use naming + proximity only |
| `--print-cmd` | Print only the commands to stdout, as one shell string; exit 1 if there are none |

The JSON output includes a `signals` object listing which detection sources were attempted and which were unavailable, so callers can distinguish "no affected tests" from "ran in degraded mode."

### `gaffer init`

Interactive setup: detects your test framework, walks you through reporter configuration, and authenticates via browser.

### `gaffer sync`

Force-syncs any pending uploads that haven't been sent yet (e.g., if a previous run was interrupted).

## Configuration

`gaffer init` creates `gaffer.toml` in your project root, for you to commit:

```toml
[test]
report_patterns = [
    "**/.gaffer/reports/**/*.xml",
    "**/junit*.xml",
    # ...the default patterns
]
```

The token is not in it. `gaffer login`, or connecting during `gaffer init` at the repository root, links the repository to a project once and saves the token in the repository's git folder, which git never commits. Every subfolder and worktree uses it. `api_url` is added under `[project]` only when you pass `--api-url`.

Settings resolve in this order, per field:

1. CLI flags (`--token`, `--api-url`, `--report`)
2. Environment variables: `GAFFER_PROJECT_TOKEN` (older names `GAFFER_UPLOAD_TOKEN` and `GAFFER_TOKEN` still work) and `GAFFER_API_URL`
3. Project config files
4. The repository's link, saved by `gaffer login`
5. Global config at `$XDG_CONFIG_HOME/gaffer/config.toml` or `~/.config/gaffer/config.toml` (API URL only; a token there never uploads)
6. Defaults

A saved token goes only to the `api_url` in its own file, or to the default server when that file has none. Only `--api-url`, `GAFFER_API_URL` or a `--config` file can override that.

On GitHub Actions with no token configured, the CLI exchanges the runner's OIDC token instead (needs `permissions: id-token: write`).

To find the project config, gaffer walks up from the current directory like git, to the first directory with a `.gaffer/config.toml` or `gaffer.toml`. When it has both, `.gaffer/config.toml` wins for the settings it holds. That directory becomes the project root, so each package in a monorepo can have its own config. `--config <path>` skips the walk.

## Supported Formats

### Test Reports
- JUnit XML
- Jest / Vitest JSON
- Playwright JSON
- CTRF JSON
- TRX (.NET)

### Coverage Reports
- LCOV
- Cobertura XML
- JaCoCo XML
- Clover XML

## Building from Source

```sh
git clone https://github.com/gaffer-sh/gaffer.git
cd gaffer
cargo build --release -p gaffer
```

The binary is at `target/release/gaffer`.

## License

MIT
