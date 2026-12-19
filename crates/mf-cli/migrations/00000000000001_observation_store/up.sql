CREATE TABLE observation_runs (
    run_id TEXT NOT NULL PRIMARY KEY,
    target_kind TEXT NOT NULL CHECK (target_kind IN ('run', 'session')),
    target_id TEXT NOT NULL,
    flow TEXT,
    workflow_id TEXT NOT NULL,
    description_json TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('running', 'succeeded', 'failed', 'cancelled')),
    started_at_ms BIGINT NOT NULL,
    finished_at_ms BIGINT,
    elapsed_ms BIGINT NOT NULL DEFAULT 0 CHECK (elapsed_ms >= 0),
    exit_code INTEGER,
    signal INTEGER,
    inputs_json TEXT NOT NULL DEFAULT '[]',
    stdout TEXT NOT NULL DEFAULT '',
    stderr TEXT NOT NULL DEFAULT '',
    error TEXT,
    capture_error TEXT,
    truncated BOOLEAN NOT NULL DEFAULT 0 CHECK (truncated IN (0, 1)),
    last_obs_seq BIGINT NOT NULL DEFAULT 0 CHECK (last_obs_seq >= 0)
);

CREATE INDEX idx_obs_runs_started ON observation_runs(started_at_ms DESC, run_id ASC);
CREATE INDEX idx_obs_runs_flow ON observation_runs(flow, started_at_ms DESC, run_id ASC);
CREATE INDEX idx_obs_runs_target ON observation_runs(target_kind, target_id, started_at_ms DESC);

CREATE TABLE observation_frames (
    run_id TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq BIGINT NOT NULL CHECK (obs_seq >= 0),
    kind TEXT NOT NULL CHECK (kind IN ('logs', 'traces')),
    payload BLOB NOT NULL,
    recorded_at_ms BIGINT NOT NULL,
    PRIMARY KEY (run_id, obs_seq)
);

CREATE TABLE observation_spans (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    run_id TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq BIGINT NOT NULL CHECK (obs_seq >= 0),
    trace_id TEXT NOT NULL,
    span_id TEXT NOT NULL,
    parent_span_id TEXT,
    name TEXT NOT NULL,
    kind INTEGER NOT NULL,
    start_time_unix_ns BIGINT NOT NULL,
    end_time_unix_ns BIGINT NOT NULL,
    duration_ns BIGINT NOT NULL,
    status_code INTEGER NOT NULL,
    status_message TEXT,
    attributes_json TEXT NOT NULL
);

CREATE INDEX idx_obs_spans_run ON observation_spans(run_id, start_time_unix_ns, id);
CREATE INDEX idx_obs_spans_trace ON observation_spans(trace_id);
CREATE INDEX idx_obs_spans_name ON observation_spans(run_id, name, start_time_unix_ns, id);

CREATE TABLE observation_logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL,
    run_id TEXT NOT NULL REFERENCES observation_runs(run_id) ON DELETE CASCADE,
    obs_seq BIGINT NOT NULL CHECK (obs_seq >= 0),
    trace_id TEXT,
    span_id TEXT,
    time_unix_ns BIGINT NOT NULL,
    severity_number INTEGER NOT NULL,
    severity_text TEXT,
    body_json TEXT,
    attributes_json TEXT NOT NULL
);

CREATE INDEX idx_obs_logs_run ON observation_logs(run_id, time_unix_ns, id);
CREATE INDEX idx_obs_logs_trace ON observation_logs(trace_id);
