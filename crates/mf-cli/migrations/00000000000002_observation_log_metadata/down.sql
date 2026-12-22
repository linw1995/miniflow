DROP INDEX IF EXISTS idx_obs_spans_parent;
DROP INDEX IF EXISTS idx_obs_logs_span;
DROP INDEX IF EXISTS idx_obs_logs_scope_event;

ALTER TABLE observation_logs DROP COLUMN event_name;
ALTER TABLE observation_logs DROP COLUMN scope;
