-- Migration 009: Mark runs made with `gaffer test --affected` (GAF-1080).
--
-- They run a subset of the suite, so the health trend leaves them out of its history.
-- One statement per line: the Rust migration runner executes them individually.
ALTER TABLE test_runs ADD COLUMN affected INTEGER NOT NULL DEFAULT 0;

INSERT OR IGNORE INTO schema_version (version) VALUES (9);
