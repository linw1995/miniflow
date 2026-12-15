CREATE TABLE agent_runs (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_id TEXT NOT NULL,
    parent_run_id TEXT REFERENCES agent_runs(id) ON DELETE CASCADE,
    parent_model_call_id TEXT NOT NULL,
    parent_tool_call_id TEXT NOT NULL,
    call_path_key TEXT NOT NULL,
    agent_name TEXT NOT NULL,
    model TEXT,
    depth BIGINT NOT NULL CHECK (depth >= 1),
    state TEXT NOT NULL CHECK (state IN ('running', 'succeeded', 'failed', 'cancelled', 'interrupted')),
    started_at BIGINT NOT NULL,
    finished_at BIGINT,
    duration_ms BIGINT CHECK (duration_ms IS NULL OR duration_ms >= 0),
    error TEXT,
    FOREIGN KEY (turn_id, session_id) REFERENCES turns(id, session_id) ON DELETE CASCADE,
    UNIQUE (turn_id, call_path_key)
);

CREATE INDEX agent_runs_turn_order ON agent_runs(turn_id, started_at, id);
CREATE INDEX agent_runs_parent_order ON agent_runs(parent_run_id, started_at, id);

CREATE TABLE agent_run_messages (
    id TEXT NOT NULL PRIMARY KEY,
    run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    sequence BIGINT NOT NULL CHECK (sequence >= 0),
    payload TEXT NOT NULL CHECK (json_valid(payload) AND json_type(payload) = 'object'),
    created_at BIGINT NOT NULL,
    UNIQUE (run_id, sequence)
);

CREATE INDEX agent_run_messages_order ON agent_run_messages(run_id, sequence);

CREATE TABLE agent_run_usages (
    id TEXT NOT NULL PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_id TEXT NOT NULL,
    run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    purpose TEXT NOT NULL DEFAULT 'subagent',
    profile TEXT NOT NULL,
    model TEXT NOT NULL,
    state TEXT NOT NULL CHECK (state IN ('succeeded', 'failed')),
    started_at BIGINT,
    input_tokens BIGINT,
    output_tokens BIGINT,
    total_tokens BIGINT,
    elapsed_us BIGINT,
    first_token_us BIGINT,
    error TEXT,
    payload TEXT NOT NULL CHECK (json_valid(payload) AND json_type(payload) = 'object'),
    FOREIGN KEY (turn_id, session_id) REFERENCES turns(id, session_id) ON DELETE CASCADE,
    UNIQUE (run_id, call_id)
);

CREATE INDEX agent_run_usages_turn ON agent_run_usages(turn_id, run_id);

CREATE TABLE agent_run_drafts (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id TEXT NOT NULL REFERENCES agent_runs(id) ON DELETE CASCADE,
    model_call_id TEXT NOT NULL,
    part TEXT NOT NULL,
    tool_id TEXT,
    name TEXT,
    value TEXT NOT NULL,
    UNIQUE (run_id, model_call_id, part)
);

DROP VIEW usage_facts;
CREATE VIEW usage_facts AS
SELECT c.id || ':' || u.key AS id, c.session_id,
       COALESCE(json_extract(u.value, '$.attribution.purpose'), c.purpose) AS purpose,
       COALESCE(json_extract(u.value, '$.attribution.profile'), c.profile) AS profile,
       json_extract(u.value, '$.model') AS model,
       CASE WHEN json_extract(u.value, '$.error') IS NULL THEN 'succeeded' ELSE 'failed' END AS state,
       COALESCE(json_extract(u.value, '$.started_at'), c.started_at) AS started_at,
       json_extract(u.value, '$.usage.input_tokens') AS input_tokens,
       json_extract(u.value, '$.usage.output_tokens') AS output_tokens,
       json_extract(u.value, '$.usage.total_tokens') AS total_tokens,
       json_extract(u.value, '$.timing.elapsed_us') AS elapsed_us,
       json_extract(u.value, '$.timing.first_token_us') AS first_token_us
FROM model_calls c, json_each(c.usages) u
WHERE c.usages IS NOT NULL
UNION ALL
SELECT id, session_id, purpose, profile, model, state, started_at,
       input_tokens, output_tokens, total_tokens, NULL AS elapsed_us, NULL AS first_token_us
FROM model_calls WHERE usages IS NULL AND model IS NOT NULL
UNION ALL
SELECT id, session_id, purpose, profile, model, state, started_at,
       input_tokens, output_tokens, total_tokens, elapsed_us, first_token_us
FROM agent_run_usages;
