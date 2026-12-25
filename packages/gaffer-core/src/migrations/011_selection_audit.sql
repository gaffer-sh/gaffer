-- Migration 011: Keep what `--affected` would have selected for a full run, and the failed tests it would have skipped (GAF-1057).
--
-- JSON of `types::SelectionAudit`. NULL for a run with no audit and for rows written before this migration.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_runs ADD COLUMN selection_audit TEXT;

INSERT OR IGNORE INTO schema_version (version) VALUES (11);
