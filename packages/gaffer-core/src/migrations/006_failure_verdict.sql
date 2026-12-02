-- Migration 006: Keep the label `gaffer test` showed for each failure, so `gaffer query failures` can show it.
--
-- JSON of `types::Verdict` (label, source, failing_since, computed_at). NULL for
-- passing tests and for rows written before this migration.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_executions ADD COLUMN verdict TEXT;

INSERT OR IGNORE INTO schema_version (version) VALUES (6);
