-- Migration 010: Keep the monorepo package folder `gaffer test` prefixed onto a test's file path and name (GAF-1079).
--
-- Sync strips it again, so the cloud keys the test as before. NULL for tests of the root's own package and for rows written before this migration.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_executions ADD COLUMN package TEXT;

INSERT OR IGNORE INTO schema_version (version) VALUES (10);
