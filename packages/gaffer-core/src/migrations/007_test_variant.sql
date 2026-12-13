-- Migration 007: Keep the Playwright project of each test, sent as `variant` on upload (GAF-800).
--
-- NULL for other formats, for Playwright tests with no project, and for rows written before this migration.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_executions ADD COLUMN variant TEXT;

INSERT OR IGNORE INTO schema_version (version) VALUES (7);
