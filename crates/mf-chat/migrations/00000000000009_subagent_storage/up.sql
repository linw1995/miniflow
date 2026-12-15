ALTER TABLE sessions ADD COLUMN root_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE;
ALTER TABLE sessions ADD COLUMN root_turn_id TEXT REFERENCES turns(id) ON DELETE CASCADE;
ALTER TABLE sessions ADD COLUMN parent_session_id TEXT REFERENCES sessions(id) ON DELETE CASCADE;
ALTER TABLE sessions ADD COLUMN call_path_key TEXT;
ALTER TABLE sessions ADD COLUMN duration_ms BIGINT CHECK (duration_ms IS NULL OR duration_ms >= 0);

CREATE UNIQUE INDEX sessions_subagent_path
    ON sessions(root_turn_id, call_path_key)
    WHERE root_turn_id IS NOT NULL;
CREATE INDEX sessions_root_turn_order
    ON sessions(root_turn_id, created_at, id)
    WHERE root_turn_id IS NOT NULL;
CREATE INDEX sessions_parent_order
    ON sessions(parent_session_id, created_at, id)
    WHERE parent_session_id IS NOT NULL;

DROP VIEW usage_facts;
CREATE VIEW usage_facts AS
SELECT c.id || ':' || u.key AS id,
       COALESCE(s.root_session_id, c.session_id) AS session_id,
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
FROM model_calls c
JOIN sessions s ON s.id = c.session_id
JOIN json_each(c.usages) u
WHERE c.usages IS NOT NULL
UNION ALL
SELECT c.id,
       COALESCE(s.root_session_id, c.session_id) AS session_id,
       c.purpose, c.profile, c.model, c.state, c.started_at,
       c.input_tokens, c.output_tokens, c.total_tokens,
       NULL AS elapsed_us, NULL AS first_token_us
FROM model_calls c
JOIN sessions s ON s.id = c.session_id
WHERE c.usages IS NULL AND c.model IS NOT NULL;
