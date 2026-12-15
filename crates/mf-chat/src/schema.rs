// @generated from the bundled SQLite migration.

diesel::table! {
    sessions (id) {
        id -> Text,
        title -> Text,
        title_source -> Text,
        title_revision -> BigInt,
        profile -> Text,
        system -> Nullable<Text>,
        archived -> Bool,
        next_sequence -> BigInt,
        created_at -> BigInt,
        updated_at -> BigInt,
        context_revision -> BigInt,
    }
}

diesel::table! {
    turns (id) {
        id -> Text,
        session_id -> Text,
        retry_of -> Nullable<Text>,
        sequence -> BigInt,
        state -> Text,
        created_at -> BigInt,
        finished_at -> Nullable<BigInt>,
        error -> Nullable<Text>,
        context_revision -> BigInt,
        result_alternatives -> Nullable<Text>,
    }
}

diesel::table! {
    messages (id) {
        id -> Text,
        session_id -> Text,
        turn_id -> Text,
        sequence -> BigInt,
        payload -> Text,
        created_at -> BigInt,
    }
}

diesel::table! {
    model_calls (id) {
        id -> Text,
        session_id -> Text,
        turn_id -> Nullable<Text>,
        purpose -> Text,
        profile -> Text,
        model -> Nullable<Text>,
        state -> Text,
        title_revision -> Nullable<BigInt>,
        started_at -> Nullable<BigInt>,
        finished_at -> Nullable<BigInt>,
        input_tokens -> Nullable<BigInt>,
        output_tokens -> Nullable<BigInt>,
        total_tokens -> Nullable<BigInt>,
        finish_reason -> Nullable<Text>,
        error -> Nullable<Text>,
        result_text -> Nullable<Text>,
        disposition -> Nullable<Text>,
        usages -> Nullable<Text>,
        metadata -> Nullable<Text>,
        result_title -> Nullable<Text>,
        terminal_result -> Nullable<Text>,
    }
}

diesel::table! {
    context_revisions (session_id, revision) {
        session_id -> Text,
        revision -> BigInt,
        parent_revision -> Nullable<BigInt>,
        turn_id -> Nullable<Text>,
        operation -> Text,
        snapshot -> Nullable<Text>,
    }
}

diesel::table! {
    agent_runs (id) {
        id -> Text,
        session_id -> Text,
        turn_id -> Text,
        parent_run_id -> Nullable<Text>,
        parent_model_call_id -> Text,
        parent_tool_call_id -> Text,
        call_path_key -> Text,
        agent_name -> Text,
        model -> Nullable<Text>,
        depth -> BigInt,
        state -> Text,
        started_at -> BigInt,
        finished_at -> Nullable<BigInt>,
        duration_ms -> Nullable<BigInt>,
        error -> Nullable<Text>,
    }
}

diesel::table! {
    agent_run_messages (id) {
        id -> Text,
        run_id -> Text,
        sequence -> BigInt,
        payload -> Text,
        created_at -> BigInt,
    }
}

diesel::table! {
    agent_run_usages (id) {
        id -> Text,
        session_id -> Text,
        turn_id -> Text,
        run_id -> Text,
        call_id -> Text,
        purpose -> Text,
        profile -> Text,
        model -> Text,
        state -> Text,
        started_at -> Nullable<BigInt>,
        input_tokens -> Nullable<BigInt>,
        output_tokens -> Nullable<BigInt>,
        total_tokens -> Nullable<BigInt>,
        elapsed_us -> Nullable<BigInt>,
        first_token_us -> Nullable<BigInt>,
        error -> Nullable<Text>,
        payload -> Text,
    }
}

diesel::table! {
    agent_run_drafts (id) {
        id -> BigInt,
        run_id -> Text,
        model_call_id -> Text,
        part -> Text,
        tool_id -> Nullable<Text>,
        name -> Nullable<Text>,
        value -> Text,
    }
}

diesel::joinable!(turns -> sessions (session_id));
diesel::joinable!(messages -> sessions (session_id));
diesel::joinable!(messages -> turns (turn_id));
diesel::joinable!(model_calls -> sessions (session_id));
diesel::joinable!(model_calls -> turns (turn_id));
diesel::joinable!(agent_runs -> sessions (session_id));
diesel::joinable!(agent_runs -> turns (turn_id));
diesel::joinable!(agent_run_messages -> agent_runs (run_id));
diesel::joinable!(agent_run_usages -> sessions (session_id));
diesel::joinable!(agent_run_usages -> turns (turn_id));
diesel::joinable!(agent_run_usages -> agent_runs (run_id));
diesel::joinable!(agent_run_drafts -> agent_runs (run_id));
diesel::allow_tables_to_appear_in_same_query!(
    sessions,
    turns,
    messages,
    model_calls,
    context_revisions,
    agent_runs,
    agent_run_messages,
    agent_run_usages,
    agent_run_drafts
);

diesel::table! {
    usage_facts (id) {
        id -> Text,
        session_id -> Text,
        purpose -> Text,
        profile -> Text,
        model -> Text,
        state -> Text,
        started_at -> Nullable<BigInt>,
        input_tokens -> Nullable<BigInt>,
        output_tokens -> Nullable<BigInt>,
        total_tokens -> Nullable<BigInt>,
        elapsed_us -> Nullable<BigInt>,
        first_token_us -> Nullable<BigInt>,
    }
}
