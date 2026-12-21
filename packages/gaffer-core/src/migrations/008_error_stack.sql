-- Migration 008: Keep the body of a failed test's error, the stack or details under its one-line message (GAF-1076).
--
-- NULL when the report gives no more than the message, and for rows written before this migration.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_executions ADD COLUMN error_stack TEXT;

INSERT OR IGNORE INTO schema_version (version) VALUES (8);
