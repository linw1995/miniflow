// @generated from the bundled SQLite migration.

diesel::table! {
    observation_runs (run_id) {
        run_id -> Text,
        target_kind -> Text,
        target_id -> Text,
        flow -> Nullable<Text>,
        workflow_id -> Text,
        description_json -> Text,
        state -> Text,
        started_at_ms -> BigInt,
        finished_at_ms -> Nullable<BigInt>,
        elapsed_ms -> BigInt,
        exit_code -> Nullable<Integer>,
        signal -> Nullable<Integer>,
        inputs_json -> Text,
        stdout -> Text,
        stderr -> Text,
        error -> Nullable<Text>,
        capture_error -> Nullable<Text>,
        truncated -> Bool,
        last_obs_seq -> BigInt,
    }
}

diesel::table! {
    observation_frames (run_id, obs_seq) {
        run_id -> Text,
        obs_seq -> BigInt,
        kind -> Text,
        payload -> Binary,
        recorded_at_ms -> BigInt,
    }
}

diesel::table! {
    observation_spans (id) {
        id -> BigInt,
        run_id -> Text,
        obs_seq -> BigInt,
        trace_id -> Text,
        span_id -> Text,
        parent_span_id -> Nullable<Text>,
        name -> Text,
        kind -> Integer,
        start_time_unix_ns -> BigInt,
        end_time_unix_ns -> BigInt,
        duration_ns -> BigInt,
        status_code -> Integer,
        status_message -> Nullable<Text>,
        attributes_json -> Text,
    }
}

diesel::table! {
    observation_logs (id) {
        id -> BigInt,
        run_id -> Text,
        obs_seq -> BigInt,
        trace_id -> Nullable<Text>,
        span_id -> Nullable<Text>,
        time_unix_ns -> BigInt,
        severity_number -> Integer,
        severity_text -> Nullable<Text>,
        body_json -> Nullable<Text>,
        attributes_json -> Text,
    }
}

diesel::joinable!(observation_frames -> observation_runs (run_id));
diesel::joinable!(observation_spans -> observation_runs (run_id));
diesel::joinable!(observation_logs -> observation_runs (run_id));

diesel::allow_tables_to_appear_in_same_query!(
    observation_runs,
    observation_frames,
    observation_spans,
    observation_logs,
);
