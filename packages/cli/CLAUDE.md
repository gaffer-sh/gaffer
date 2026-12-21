# Gaffer CLI — Working Instructions

Rust binary crate. Source in `src/`. Built artifact at `target/release/gaffer`.

The root `CLAUDE.md` already requires invoking the `rust` skill before editing any `.rs` file under this package — that still applies.

## Build

```sh
cargo build --release --manifest-path packages/cli/Cargo.toml
```

`cargo run` from the repo root works too:

```sh
cargo run --release --manifest-path packages/cli/Cargo.toml -- affected-tests --files <paths>
```

## Dogfooding — required workflow when changing affected-tests

Unit tests in `packages/gaffer-core/src/affected.rs` cover invariants on synthetic fixture trees. They do **not** validate qualitative behavior on real repos. When iterating on `affected-tests` you must also run the built binary against the gaffer monorepo itself and inspect the output.

### 1. Build before testing

```sh
cargo build --release --manifest-path packages/cli/Cargo.toml
```

### 2. Run against this repo

```sh
# A few representative scenarios — pick whichever maps to the change you're testing
./target/release/gaffer affected-tests --files packages/gaffer-core/src/affected.rs --format json
./target/release/gaffer affected-tests --files packages/gaffer-parsers/src/junit.rs --format json
./target/release/gaffer affected-tests --files packages/cli/src/commands/affected_tests.rs --format json

# Or pull from a real diff:
git diff --name-only HEAD~1 \
  | xargs -I{} ./target/release/gaffer affected-tests --files {} --format json
```

### 3. Diff heuristic vs graph strategies

The graph layer is on by default; `--no-graph` turns it off at runtime (no cargo feature flag). Capture before/after on the same input:

```sh
# Heuristic only (baseline)
./target/release/gaffer affected-tests --files <files> --format json --no-graph > /tmp/baseline.json

# With the graph layer on
./target/release/gaffer affected-tests --files <files> --format json > /tmp/with-graph.json

diff /tmp/baseline.json /tmp/with-graph.json
```

Baseline outputs for representative scenarios are tracked alongside the integration tests that exercise this monorepo's actual layout. Update them deliberately, with reasoning, when behavior changes.

#### Graph cache

There is none: every call walks the project and builds the import graph in memory (GAF-1064 measured about 0.3s on this repo and under 2s on a 10,000-file tree). `--no-cache` is still accepted and does nothing, so older scripts keep working. A `.gaffer/graph.db` left by an older CLI is never read and can be deleted.

### 4. Verify the suggested commands actually select something real

```sh
./target/release/gaffer test --affected --files <files> --dry-run
./target/release/gaffer test --affected --files <files> -- <full suite command>
```

The first prints the selection and runs nothing. The second runs it: one command per package, in that package's directory. `affected-tests --print-cmd` prints the same commands as one shell string (`(cd <cwd> && <cmd>) && (…)`) for reading or `eval`; it cannot be passed as arguments to `gaffer test`. If the framework can't find the spec, the affected-tests output is wrong regardless of what unit tests say.

### 5. Report binary size on size-affecting changes

When adding parsers or other large deps, capture:

```sh
ls -la target/release/gaffer
```

…before and after, and include both numbers in the PR description.

## Release

CLI is released independently via `cargo-release`. See `docs/releases.md` and `scripts/sync-cli-repo.sh` (the public mirror at `gaffer-sh/gaffer`).

## Skill sync

When changing CLI behavior, `.claude/rules/cli-skill.md` lists which skill files in `.claude/skills/gaffer-cli/` need updating to match.
