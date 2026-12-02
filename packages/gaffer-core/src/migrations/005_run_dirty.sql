-- Migration 005: Record whether the working tree had uncommitted changes when a run started.
--
-- Local flaky detection only trusts a pass and a fail on the same commit with a clean
-- tree. NULL means unknown (rows from before this migration, or no git): never counted.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_runs ADD COLUMN dirty INTEGER;

INSERT OR IGNORE INTO schema_version (version) VALUES (5);
