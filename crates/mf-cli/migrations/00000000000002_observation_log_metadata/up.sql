ALTER TABLE observation_logs ADD COLUMN scope TEXT;
ALTER TABLE observation_logs ADD COLUMN event_name TEXT;

CREATE INDEX idx_obs_logs_scope_event ON observation_logs(run_id, scope, event_name, time_unix_ns, id);
CREATE INDEX idx_obs_logs_span ON observation_logs(run_id, span_id, time_unix_ns, id);
CREATE INDEX idx_obs_spans_parent ON observation_spans(run_id, parent_span_id, start_time_unix_ns, id);
