//! Private storage for user-authored text extracted from authenticated requests.
//!
//! This store is intentionally separate from general usage history. It keeps
//! only recognized user text fields and exposes them through an admin-only,
//! API-key-ID-filtered endpoint.

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

const PROMPT_DB_FILE: &str = "gateway-user-prompt-history.sqlite3";
const PROMPT_DB_DIR: &str = "user-prompt-history";
const MAX_STORED_TEXT_BYTES: usize = 64 * 1024;
const DEFAULT_QUERY_LIMIT: usize = 20;
const MAX_QUERY_LIMIT: usize = 50;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UserPromptHistoryEntry {
    pub request_id: String,
    pub recorded_at: String,
    pub api_key_id: String,
    pub request_path: String,
    pub model: Option<String>,
    pub user_texts: Vec<String>,
    pub truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct UserPromptContextEntry {
    pub request_id: String,
    pub provider: String,
    pub account_key: String,
    pub model: Option<String>,
    pub successful_attempt_recorded: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct StoredUserPromptContext {
    pub provider: String,
    pub account_key: String,
    pub model: Option<String>,
    pub successful_attempt_recorded: Option<bool>,
}

#[derive(Debug, Serialize)]
pub(crate) struct StoredUserPromptHistoryEntry {
    pub id: i64,
    pub request_id: String,
    pub recorded_at: String,
    pub api_key_id: String,
    pub request_path: String,
    pub model: Option<String>,
    pub user_texts: Vec<String>,
    pub truncated: bool,
    pub latest_user_turn_only: bool,
    pub contexts: Vec<StoredUserPromptContext>,
}

#[derive(Default, Deserialize)]
pub(crate) struct UserPromptHistoryQuery {
    pub api_key_id: Option<String>,
    pub api_key_ids: Option<String>,
    pub providers: Option<String>,
    pub account_options: Option<String>,
    pub model_options: Option<String>,
    pub start_at: Option<String>,
    pub end_at: Option<String>,
    pub limit: Option<usize>,
    pub before_id: Option<i64>,
}

#[derive(Default)]
pub(crate) struct UserPromptHistoryFilters {
    pub api_key_ids: Vec<String>,
    pub providers: Vec<String>,
    pub account_options: Vec<crate::usage_store::ContextPair>,
    pub model_options: Vec<crate::usage_store::ContextPair>,
    pub start_at: Option<String>,
    pub end_at: Option<String>,
}

pub(crate) struct UserPromptHistoryPage {
    pub prompts: Vec<StoredUserPromptHistoryEntry>,
    pub has_more: bool,
}

pub(crate) fn initialize(cfg: &crate::Config) -> Result<(), String> {
    open_connection(cfg).map(|_| ())
}

/// Extracts text only from known user-input positions in supported protocols.
/// It deliberately does not walk arbitrary JSON: system/developer messages,
/// tool calls/results, schemas, media, and provider metadata stay out.
pub(crate) fn extract_user_texts(value: &Value) -> (Vec<String>, bool) {
    let request = value
        .get("request")
        .filter(|request| {
            request.get("contents").is_some()
                || request.get("messages").is_some()
                || request.get("input").is_some()
        })
        .unwrap_or(value);
    let mut texts = UserTextCollector::default();

    if let Some(messages) = request.get("messages").and_then(Value::as_array) {
        extract_messages(messages, &mut texts);
        return texts.finish();
    }

    if let Some(input) = request.get("input") {
        match input {
            Value::String(text) => texts.push(text),
            Value::Array(items) => extract_responses_input(items, &mut texts),
            Value::Object(object) => {
                if let Some(messages) = object.get("messages").and_then(Value::as_array) {
                    extract_messages(messages, &mut texts);
                } else if let Some(contents) = object.get("contents").and_then(Value::as_array) {
                    extract_google_contents(contents, &mut texts);
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) => {}
        }
        return texts.finish();
    }

    if let Some(contents) = request.get("contents").and_then(Value::as_array) {
        extract_google_contents(contents, &mut texts);
        return texts.finish();
    }

    // Some generation APIs define a top-level `prompt` as caller input. Do not
    // recurse into nested prompt keys or stringify non-text token arrays.
    if let Some(prompt) = request.get("prompt") {
        match prompt {
            Value::String(text) => texts.push(text),
            // Some text-generation APIs accept arrays of strings or token IDs.
            // Preserve only actual strings; do not stringify IDs.
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str() {
                        texts.push(text);
                    }
                }
            }
            _ => {}
        }
    }
    texts.finish()
}

#[derive(Default)]
struct UserTextCollector {
    texts: Vec<String>,
    stored_bytes: usize,
    truncated: bool,
}

impl UserTextCollector {
    /// Keep a bounded copy while parsing so large request strings are not
    /// duplicated in full just to be truncated before persistence.
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if self.truncated {
            return;
        }
        let remaining = MAX_STORED_TEXT_BYTES.saturating_sub(self.stored_bytes);
        let mut end = remaining.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end > 0 {
            self.texts.push(text[..end].to_string());
            self.stored_bytes += end;
        }
        if end < text.len() {
            self.truncated = true;
        }
    }

    fn reset(&mut self) {
        self.texts.clear();
        self.stored_bytes = 0;
        self.truncated = false;
    }

    fn finish(self) -> (Vec<String>, bool) {
        (self.texts, self.truncated)
    }
}

pub(crate) fn append_batch(
    cfg: &crate::Config,
    entries: &[UserPromptHistoryEntry],
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut connection = open_connection(cfg)?;
    let transaction = connection
        .transaction()
        .map_err(|err| format!("failed to start user-prompt transaction: {err}"))?;
    {
        let mut statement = transaction
            .prepare_cached(
                "INSERT OR IGNORE INTO user_prompt_history (
                    request_id, recorded_at, api_key_id, request_path, model,
                    user_texts, truncated, latest_user_turn_only
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1)",
            )
            .map_err(|err| err.to_string())?;
        for entry in entries {
            let user_texts = serde_json::to_string(&entry.user_texts)
                .map_err(|err| format!("failed to encode user prompt text: {err}"))?;
            statement
                .execute(params![
                    entry.request_id,
                    entry.recorded_at,
                    entry.api_key_id,
                    entry.request_path,
                    entry.model,
                    user_texts,
                    entry.truncated,
                ])
                .map_err(|err| format!("failed to append user-prompt history: {err}"))?;
        }
    }
    transaction
        .commit()
        .map_err(|err| format!("failed to commit user-prompt history: {err}"))?;
    ensure_private_sqlite_files(cfg)
}

pub(crate) fn load(
    cfg: &crate::Config,
    filters: &UserPromptHistoryFilters,
    limit: Option<usize>,
    before_id: Option<i64>,
) -> Result<UserPromptHistoryPage, String> {
    let limit = limit
        .unwrap_or(DEFAULT_QUERY_LIMIT)
        .clamp(1, MAX_QUERY_LIMIT);
    if before_id.is_some_and(|id| id <= 0) {
        return Err("before_id must be a positive prompt record ID".to_string());
    }
    let connection = open_connection(cfg)?;
    let mut clauses = vec!["p.id < ?".to_string()];
    let mut values = vec![rusqlite::types::Value::Integer(
        before_id.unwrap_or(i64::MAX),
    )];
    if !filters.api_key_ids.is_empty() {
        clauses.push(format!(
            "p.api_key_id IN ({})",
            vec!["?"; filters.api_key_ids.len()].join(",")
        ));
        values.extend(
            filters
                .api_key_ids
                .iter()
                .cloned()
                .map(rusqlite::types::Value::Text),
        );
    }
    let mut context_clauses = Vec::new();
    let mut context_values = Vec::new();
    if !filters.providers.is_empty() {
        context_clauses.push(format!(
            "c.provider IN ({})",
            vec!["?"; filters.providers.len()].join(",")
        ));
        context_values.extend(
            filters
                .providers
                .iter()
                .cloned()
                .map(rusqlite::types::Value::Text),
        );
    }
    append_context_pair_filter(
        &mut context_clauses,
        &mut context_values,
        "account_key",
        &filters.account_options,
    );
    append_context_pair_filter(
        &mut context_clauses,
        &mut context_values,
        "model",
        &filters.model_options,
    );
    if !context_clauses.is_empty() {
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM user_prompt_contexts c
             WHERE c.request_id = p.request_id
               AND c.successful_attempt_recorded = 1
               AND {})",
            context_clauses.join(" AND ")
        ));
        values.extend(context_values);
    }
    if let Some(start_at) = filters.start_at.as_deref() {
        clauses.push("julianday(p.recorded_at) >= julianday(?)".to_string());
        values.push(rusqlite::types::Value::Text(start_at.to_string()));
    }
    if let Some(end_at) = filters.end_at.as_deref() {
        clauses.push("julianday(p.recorded_at) <= julianday(?)".to_string());
        values.push(rusqlite::types::Value::Text(end_at.to_string()));
    }
    let limit_index = values.len() + 1;
    values.push(rusqlite::types::Value::Integer(limit as i64 + 1));
    let sql = format!(
        "SELECT p.id, p.request_id, p.recorded_at, p.api_key_id, p.request_path, p.model,
                p.user_texts, p.truncated, p.latest_user_turn_only
         FROM user_prompt_history p
         WHERE {}
         ORDER BY p.id DESC
         LIMIT ?{}",
        clauses.join(" AND "),
        limit_index
    );
    let mut statement = connection.prepare(&sql).map_err(|err| err.to_string())?;
    let before_id = before_id.unwrap_or(i64::MAX);
    values[0] = rusqlite::types::Value::Integer(before_id);
    let rows = statement
        .query_map(rusqlite::params_from_iter(values.iter()), |row| {
            let encoded_texts: String = row.get(6)?;
            let user_texts = serde_json::from_str(&encoded_texts).map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(
                    6,
                    rusqlite::types::Type::Text,
                    Box::new(err),
                )
            })?;
            Ok(StoredUserPromptHistoryEntry {
                id: row.get(0)?,
                request_id: row.get(1)?,
                recorded_at: row.get(2)?,
                api_key_id: row.get(3)?,
                request_path: row.get(4)?,
                model: row.get(5)?,
                user_texts,
                truncated: row.get(7)?,
                latest_user_turn_only: row.get(8)?,
                contexts: Vec::new(),
            })
        })
        .map_err(|err| err.to_string())?;
    let mut prompts = rows
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("failed to read user-prompt history: {err}"))?;
    let has_more = prompts.len() > limit;
    prompts.truncate(limit);
    let mut context_statement = connection
        .prepare(
            "SELECT provider, account_key, model, successful_attempt_recorded
             FROM user_prompt_contexts
             WHERE request_id = ?1 ORDER BY provider, account_key, model",
        )
        .map_err(|err| err.to_string())?;
    for prompt in &mut prompts {
        prompt.contexts = context_statement
            .query_map([&prompt.request_id], |row| {
                Ok(StoredUserPromptContext {
                    provider: row.get(0)?,
                    account_key: row.get(1)?,
                    model: row.get(2)?,
                    successful_attempt_recorded: row
                        .get::<_, Option<i64>>(3)?
                        .map(|value| value != 0),
                })
            })
            .map_err(|err| err.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| format!("failed to read user-prompt route context: {err}"))?;
    }
    Ok(UserPromptHistoryPage { prompts, has_more })
}

fn append_context_pair_filter(
    clauses: &mut Vec<String>,
    values: &mut Vec<rusqlite::types::Value>,
    column: &str,
    selected: &[crate::usage_store::ContextPair],
) {
    if selected.is_empty() {
        return;
    }
    clauses.push(format!(
        "({})",
        vec![format!("(c.provider = ? AND c.{column} = ?)"); selected.len()].join(" OR ")
    ));
    for pair in selected {
        values.push(rusqlite::types::Value::Text(pair.provider.clone()));
        values.push(rusqlite::types::Value::Text(pair.value.clone()));
    }
}

pub(crate) fn append_context_batch(
    cfg: &crate::Config,
    entries: &[UserPromptContextEntry],
) -> Result<(), String> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut connection = open_connection(cfg)?;
    let transaction = connection
        .transaction()
        .map_err(|err| format!("failed to start user-prompt context transaction: {err}"))?;
    {
        let mut statement = transaction
            .prepare_cached(
                "INSERT INTO user_prompt_contexts (
                    request_id, provider, account_key, model,
                    successful_attempt_recorded
                ) VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT(request_id, provider, account_key, model) DO UPDATE SET
                    successful_attempt_recorded = CASE
                        WHEN excluded.successful_attempt_recorded = 1 THEN 1
                        WHEN user_prompt_contexts.successful_attempt_recorded IS NULL THEN NULL
                        ELSE user_prompt_contexts.successful_attempt_recorded
                    END",
            )
            .map_err(|err| err.to_string())?;
        for entry in entries {
            statement
                .execute(params![
                    entry.request_id,
                    entry.provider,
                    entry.account_key,
                    entry.model.as_deref().unwrap_or_default(),
                    entry.successful_attempt_recorded,
                ])
                .map_err(|err| format!("failed to append user-prompt route context: {err}"))?;
        }
    }
    transaction
        .commit()
        .map_err(|err| format!("failed to commit user-prompt context transaction: {err}"))?;
    ensure_private_sqlite_files(cfg)
}

pub(crate) fn prune(
    cfg: &crate::Config,
    retention_days: u64,
    max_entries: usize,
) -> Result<(), String> {
    if retention_days == 0 && max_entries == 0 {
        return Ok(());
    }
    let mut connection = open_connection(cfg)?;
    let transaction = connection
        .transaction()
        .map_err(|err| format!("failed to start user-prompt prune: {err}"))?;
    if retention_days > 0 {
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(retention_days as i64))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        transaction
            .execute(
                "DELETE FROM user_prompt_history WHERE recorded_at < ?1",
                params![cutoff],
            )
            .map_err(|err| err.to_string())?;
    }
    if max_entries > 0 {
        transaction
            .execute(
                "DELETE FROM user_prompt_history
                 WHERE id IN (
                    SELECT id FROM user_prompt_history ORDER BY id DESC LIMIT -1 OFFSET ?1
                 )",
                params![max_entries as i64],
            )
            .map_err(|err| err.to_string())?;
    }
    transaction
        .execute(
            "DELETE FROM user_prompt_contexts
             WHERE request_id NOT IN (SELECT request_id FROM user_prompt_history)",
            [],
        )
        .map_err(|err| err.to_string())?;
    transaction
        .commit()
        .map_err(|err| format!("failed to commit user-prompt prune: {err}"))?;
    ensure_private_sqlite_files(cfg)
}

fn extract_messages(messages: &[Value], output: &mut UserTextCollector) {
    let mut latest_turn_is_user = false;
    for message in messages {
        let role = message.get("role").and_then(Value::as_str);
        // A few supported adapters default an omitted message role to user.
        if role.is_none_or(|role| role.trim().eq_ignore_ascii_case("user")) {
            output.reset();
            extract_text_content(message.get("content"), false, output);
            latest_turn_is_user = true;
        } else if role.is_some_and(|role| {
            !matches!(
                role.trim().to_ascii_lowercase().as_str(),
                "system" | "developer"
            )
        }) {
            // A transcript that ends with an assistant or tool message is a
            // continuation request, not a newly submitted user prompt.
            latest_turn_is_user = false;
        }
    }
    if !latest_turn_is_user {
        output.reset();
    }
}

fn extract_responses_input(items: &[Value], output: &mut UserTextCollector) {
    let mut latest_turn_is_user = false;
    for item in items {
        if let Some(text) = item.as_str() {
            if !latest_turn_is_user {
                output.reset();
            }
            output.push(text);
            latest_turn_is_user = true;
            continue;
        }
        let Some(object) = item.as_object() else {
            continue;
        };
        let item_type = object
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if item_type == "input_text" {
            if !latest_turn_is_user {
                output.reset();
            }
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                output.push(text);
            }
            latest_turn_is_user = true;
            continue;
        }
        // In the recognized Responses input shape, adapters default a
        // message without a role to user. Explicit non-user roles stay out.
        let role = object.get("role").and_then(Value::as_str);
        let is_user = role.is_none_or(|role| role.trim().eq_ignore_ascii_case("user"));
        if is_user && (item_type.is_empty() || item_type == "message") {
            output.reset();
            extract_text_content(object.get("content"), false, output);
            latest_turn_is_user = true;
        } else if role.is_some_and(|role| {
            !matches!(
                role.trim().to_ascii_lowercase().as_str(),
                "system" | "developer"
            )
        }) || matches!(
            item_type.as_str(),
            "function_call"
                | "function_call_output"
                | "tool_call"
                | "tool_result"
                | "reasoning"
                | "compaction"
        ) {
            latest_turn_is_user = false;
        }
    }
    if !latest_turn_is_user {
        output.reset();
    }
}

fn extract_google_contents(contents: &[Value], output: &mut UserTextCollector) {
    let mut latest_turn_is_user = false;
    for content in contents {
        let Some(object) = content.as_object() else {
            continue;
        };
        let role = object.get("role").and_then(Value::as_str);
        // The native Google protocol treats an omitted role as user input.
        if role.is_none_or(|role| role.trim().eq_ignore_ascii_case("user")) {
            output.reset();
            let parts = object.get("parts").or_else(|| object.get("content"));
            extract_text_content(parts, true, output);
            latest_turn_is_user = true;
        } else {
            latest_turn_is_user = false;
        }
    }
    if !latest_turn_is_user {
        output.reset();
    }
}

fn extract_text_content(
    content: Option<&Value>,
    allow_untyped_text: bool,
    output: &mut UserTextCollector,
) {
    let Some(content) = content else {
        return;
    };
    match content {
        Value::String(text) => output.push(text),
        Value::Array(parts) => {
            for part in parts {
                if let Some(text) = part.as_str() {
                    output.push(text);
                    continue;
                }
                let Some(object) = part.as_object() else {
                    continue;
                };
                if [
                    "tool_result",
                    "tool_use",
                    "function_call",
                    "function_response",
                    "functionCall",
                    "functionResponse",
                ]
                .iter()
                .any(|key| object.contains_key(*key))
                {
                    continue;
                }
                let item_type = object
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if matches!(
                    item_type.as_str(),
                    "tool_result"
                        | "tool_use"
                        | "function_call"
                        | "function_call_output"
                        | "function_response"
                        | "reasoning"
                        | "compaction"
                ) {
                    continue;
                }
                let is_text_type = matches!(item_type.as_str(), "text" | "input_text");
                if is_text_type || (item_type.is_empty() && allow_untyped_text) {
                    if let Some(text) = object.get("text").and_then(Value::as_str) {
                        output.push(text);
                    }
                }
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => {}
    }
}

fn open_connection(cfg: &crate::Config) -> Result<Connection, String> {
    let path = prompt_db_path(cfg);
    if let Some(parent) = path.parent() {
        ensure_private_prompt_directory(parent)?;
    }
    ensure_private_database_file(&path)?;
    let mut connection = Connection::open(&path)
        .map_err(|err| format!("failed to open private user-prompt database: {err}"))?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|err| err.to_string())?;
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(|err| format!("failed to configure private prompt history WAL: {err}"))?;
    if !journal_mode.eq_ignore_ascii_case("wal") {
        return Err(format!(
            "private prompt history requires SQLite WAL mode (got {journal_mode})"
        ));
    }
    connection
        .execute_batch(
            "PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS user_prompt_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                request_id TEXT NOT NULL UNIQUE,
                recorded_at TEXT NOT NULL,
                api_key_id TEXT NOT NULL,
                request_path TEXT NOT NULL,
                model TEXT,
                user_texts TEXT NOT NULL,
                truncated INTEGER NOT NULL,
                latest_user_turn_only INTEGER NOT NULL DEFAULT 0
                    CHECK(latest_user_turn_only IN (0, 1))
             );
             CREATE INDEX IF NOT EXISTS idx_user_prompt_history_key_id
                ON user_prompt_history(api_key_id, id DESC);
             CREATE INDEX IF NOT EXISTS idx_user_prompt_history_recorded_at
                ON user_prompt_history(recorded_at);
             CREATE TABLE IF NOT EXISTS user_prompt_contexts (
                request_id TEXT NOT NULL,
                provider TEXT NOT NULL,
                account_key TEXT NOT NULL,
                model TEXT NOT NULL DEFAULT '',
                successful_attempt_recorded INTEGER
                    CHECK(successful_attempt_recorded IS NULL OR successful_attempt_recorded IN (0, 1)),
                UNIQUE(request_id, provider, account_key, model)
             );
             CREATE INDEX IF NOT EXISTS idx_user_prompt_contexts_provider_account_model
                ON user_prompt_contexts(provider, account_key, model, request_id);",
        )
        .map_err(|err| err.to_string())?;
    ensure_context_outcome_column(&mut connection)?;
    ensure_latest_user_turn_column(&mut connection)?;
    ensure_private_sqlite_files(cfg)?;
    Ok(connection)
}

fn ensure_context_outcome_column(connection: &mut Connection) -> Result<(), String> {
    if context_outcome_column_exists(connection)? {
        return Ok(());
    }

    // Take a write lock and check again so simultaneous connections cannot
    // race while upgrading an existing prompt-history database.
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| format!("failed to start prompt-context schema migration: {err}"))?;
    if !context_outcome_column_exists(&transaction)? {
        transaction
            .execute_batch(
                "ALTER TABLE user_prompt_contexts
                 ADD COLUMN successful_attempt_recorded INTEGER
                 CHECK(successful_attempt_recorded IS NULL OR successful_attempt_recorded IN (0, 1))",
            )
            .map_err(|err| format!("failed to add prompt-context outcome column: {err}"))?;
    }
    transaction
        .commit()
        .map_err(|err| format!("failed to commit prompt-context schema migration: {err}"))
}

fn context_outcome_column_exists(connection: &Connection) -> Result<bool, String> {
    let mut statement = connection
        .prepare("PRAGMA table_info(user_prompt_contexts)")
        .map_err(|err| err.to_string())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| err.to_string())?;
    for column in columns {
        if column.map_err(|err| err.to_string())? == "successful_attempt_recorded" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn ensure_latest_user_turn_column(connection: &mut Connection) -> Result<(), String> {
    if latest_user_turn_column_exists(connection)? {
        return Ok(());
    }

    // Existing prompt records flattened every user turn into one list. Mark
    // those rows as legacy instead of presenting them as exact current turns.
    // The immediate transaction prevents concurrent starts racing this DDL.
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|err| format!("failed to start prompt-turn schema migration: {err}"))?;
    if !latest_user_turn_column_exists(&transaction)? {
        transaction
            .execute_batch(
                "ALTER TABLE user_prompt_history
                 ADD COLUMN latest_user_turn_only INTEGER NOT NULL DEFAULT 0
                 CHECK(latest_user_turn_only IN (0, 1))",
            )
            .map_err(|err| format!("failed to add latest-user-turn marker: {err}"))?;
    }
    transaction
        .commit()
        .map_err(|err| format!("failed to commit prompt-turn schema migration: {err}"))
}

fn latest_user_turn_column_exists(connection: &Connection) -> Result<bool, String> {
    let mut statement = connection
        .prepare("PRAGMA table_info(user_prompt_history)")
        .map_err(|err| err.to_string())?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|err| err.to_string())?;
    for column in columns {
        if column.map_err(|err| err.to_string())? == "latest_user_turn_only" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn prompt_db_path(cfg: &crate::Config) -> PathBuf {
    cfg.auth_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
        .join(PROMPT_DB_DIR)
        .join(PROMPT_DB_FILE)
}

fn ensure_private_prompt_directory(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_dir() => {
            return Err(format!(
                "user-prompt history path is not a directory: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to inspect user-prompt history directory: {err}"
            ));
        }
    }
    std::fs::create_dir_all(path)
        .map_err(|err| format!("failed to create user-prompt history directory: {err}"))?;
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|err| format!("failed to inspect user-prompt history directory: {err}"))?;
    if !metadata.file_type().is_dir() {
        return Err(format!(
            "user-prompt history path is not a directory: {}",
            path.display()
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("failed to protect user-prompt history directory: {err}"))?;
    }
    Ok(())
}

fn ensure_private_database_file(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.file_type().is_file() => {
            return Err(format!(
                "user-prompt database path is not a regular file: {}",
                path.display()
            ));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to inspect user-prompt database path: {err}"
            ));
        }
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(path)
        .map_err(|err| format!("failed to create private user-prompt database file: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("failed to protect user-prompt database file: {err}"))?;
    }
    Ok(())
}

fn ensure_private_sqlite_files(cfg: &crate::Config) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let database = prompt_db_path(cfg);
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = database.as_os_str().to_os_string();
            path.push(suffix);
            let path = PathBuf::from(path);
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(format!(
                        "failed to inspect user-prompt database file permissions: {err}"
                    ));
                }
            };
            if !metadata.file_type().is_file() {
                return Err(format!(
                    "user-prompt database sidecar is not a regular file: {}",
                    path.display()
                ));
            }
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|err| format!("failed to protect user-prompt database sidecar: {err}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage_store::ContextPair;

    struct TestDatabase {
        cfg: crate::Config,
        root: PathBuf,
    }

    impl TestDatabase {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "io-gateway-prompt-history-tests-{}",
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let cfg = serde_json::from_value(serde_json::json!({
                "listen": "127.0.0.1:0",
                "upstream_base": "https://example.test",
                "proxy_api_key": "",
                "tokens": [],
                "auth_dir": root.to_string_lossy().to_string()
            }))
            .unwrap();
            Self { cfg, root }
        }
    }

    impl Drop for TestDatabase {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn prompt(request_id: &str) -> UserPromptHistoryEntry {
        UserPromptHistoryEntry {
            request_id: request_id.to_string(),
            recorded_at: "2026-12-17T00:00:00Z".to_string(),
            api_key_id: "key-1".to_string(),
            request_path: "/v1/responses".to_string(),
            model: Some("client-model".to_string()),
            user_texts: vec!["retry this request".to_string()],
            truncated: false,
        }
    }

    fn route_context(
        request_id: &str,
        provider: &str,
        account_key: &str,
        successful_attempt_recorded: bool,
    ) -> UserPromptContextEntry {
        UserPromptContextEntry {
            request_id: request_id.to_string(),
            provider: provider.to_string(),
            account_key: account_key.to_string(),
            model: Some("upstream-model".to_string()),
            successful_attempt_recorded,
        }
    }

    fn account_filter(provider: &str, account_key: &str) -> UserPromptHistoryFilters {
        UserPromptHistoryFilters {
            account_options: vec![ContextPair {
                provider: provider.to_string(),
                value: account_key.to_string(),
            }],
            ..UserPromptHistoryFilters::default()
        }
    }

    #[test]
    fn prompt_extraction_keeps_only_the_latest_responses_user_turn() {
        let request = serde_json::json!({
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "older prompt"}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "older answer"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        {"type": "input_text", "text": "current prompt part one"},
                        {"type": "input_text", "text": "current prompt part two"}
                    ]
                }
            ]
        });

        assert_eq!(
            extract_user_texts(&request),
            (
                vec![
                    "current prompt part one".to_string(),
                    "current prompt part two".to_string()
                ],
                false
            )
        );
    }

    #[test]
    fn prompt_extraction_skips_responses_tool_continuations_without_new_user_turn() {
        let request = serde_json::json!({
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "already submitted"}]
                },
                {
                    "type": "function_call",
                    "call_id": "call-local-test",
                    "name": "inspect"
                },
                {
                    "type": "function_call_output",
                    "call_id": "call-local-test",
                    "output": "local result"
                }
            ]
        });

        assert_eq!(extract_user_texts(&request), (Vec::new(), false));
    }

    #[test]
    fn prompt_extraction_preserves_unwrapped_responses_text_segments() {
        let request = serde_json::json!({"input": ["first segment", "second segment"]});

        assert_eq!(
            extract_user_texts(&request),
            (
                vec!["first segment".to_string(), "second segment".to_string()],
                false
            )
        );
    }

    #[test]
    fn prompt_extraction_keeps_only_the_latest_chat_user_turn() {
        let request = serde_json::json!({
            "messages": [
                {"role": "system", "content": "system instructions"},
                {"role": "user", "content": "older prompt"},
                {"role": "assistant", "content": "older answer"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "current prompt part one"},
                        {"type": "text", "text": "current prompt part two"}
                    ]
                }
            ]
        });

        assert_eq!(
            extract_user_texts(&request),
            (
                vec![
                    "current prompt part one".to_string(),
                    "current prompt part two".to_string()
                ],
                false
            )
        );
    }

    #[test]
    fn prompt_extraction_keeps_only_the_latest_google_user_turn() {
        let request = serde_json::json!({
            "contents": [
                {"role": "user", "parts": [{"text": "older prompt"}]},
                {"role": "model", "parts": [{"text": "older answer"}]},
                {"role": "user", "parts": [{"text": "current prompt"}]}
            ]
        });

        assert_eq!(
            extract_user_texts(&request),
            (vec!["current prompt".to_string()], false)
        );
    }

    #[test]
    fn prompt_extraction_truncates_only_the_latest_user_turn() {
        let older_prompt = "x".repeat(MAX_STORED_TEXT_BYTES);
        let request = serde_json::json!({
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": older_prompt}]
                },
                {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer"}]
                },
                {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "short current prompt"}]
                }
            ]
        });

        assert_eq!(
            extract_user_texts(&request),
            (vec!["short current prompt".to_string()], false)
        );
    }

    #[test]
    fn identical_prompts_in_separate_requests_remain_separate_history_entries() {
        let db = TestDatabase::new();
        let request = serde_json::json!({"input": "repeat this prompt"});
        let (user_texts, truncated) = extract_user_texts(&request);
        let mut first = prompt("same-text-request-one");
        first.user_texts = user_texts.clone();
        first.truncated = truncated;
        let mut second = prompt("same-text-request-two");
        second.user_texts = user_texts;
        second.truncated = truncated;

        append_batch(&db.cfg, &[first, second]).unwrap();
        let result = load(&db.cfg, &UserPromptHistoryFilters::default(), None, None).unwrap();

        assert_eq!(result.prompts.len(), 2);
        assert!(result
            .prompts
            .iter()
            .all(|entry| entry.user_texts == ["repeat this prompt"]));
        assert!(result
            .prompts
            .iter()
            .all(|entry| entry.latest_user_turn_only));
    }

    #[test]
    fn prompt_history_retry_filter_matches_only_successful_route() {
        let db = TestDatabase::new();
        append_batch(&db.cfg, &[prompt("failover-request")]).unwrap();
        append_context_batch(
            &db.cfg,
            &[
                route_context("failover-request", "provider-a", "account-a", false),
                route_context("failover-request", "provider-b", "account-b", true),
            ],
        )
        .unwrap();

        let failed_route = load(
            &db.cfg,
            &account_filter("provider-a", "account-a"),
            None,
            None,
        )
        .unwrap();
        assert!(failed_route.prompts.is_empty());
        let failed_provider = load(
            &db.cfg,
            &UserPromptHistoryFilters {
                providers: vec!["provider-a".to_string()],
                ..UserPromptHistoryFilters::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(failed_provider.prompts.is_empty());
        let failed_model = load(
            &db.cfg,
            &UserPromptHistoryFilters {
                model_options: vec![ContextPair {
                    provider: "provider-a".to_string(),
                    value: "upstream-model".to_string(),
                }],
                ..UserPromptHistoryFilters::default()
            },
            None,
            None,
        )
        .unwrap();
        assert!(failed_model.prompts.is_empty());

        let successful_route = load(
            &db.cfg,
            &account_filter("provider-b", "account-b"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(successful_route.prompts.len(), 1);
        let successful_provider = load(
            &db.cfg,
            &UserPromptHistoryFilters {
                providers: vec!["provider-b".to_string()],
                ..UserPromptHistoryFilters::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(successful_provider.prompts.len(), 1);
        let successful_model = load(
            &db.cfg,
            &UserPromptHistoryFilters {
                model_options: vec![ContextPair {
                    provider: "provider-b".to_string(),
                    value: "upstream-model".to_string(),
                }],
                ..UserPromptHistoryFilters::default()
            },
            None,
            None,
        )
        .unwrap();
        assert_eq!(successful_model.prompts.len(), 1);
        assert_eq!(successful_route.prompts[0].contexts.len(), 2);
        assert_eq!(
            successful_route.prompts[0].contexts[0].successful_attempt_recorded,
            Some(false)
        );
        assert_eq!(
            successful_route.prompts[0].contexts[1].successful_attempt_recorded,
            Some(true)
        );

        append_batch(&db.cfg, &[prompt("failed-only-request")]).unwrap();
        append_context_batch(
            &db.cfg,
            &[route_context(
                "failed-only-request",
                "provider-a",
                "account-a",
                false,
            )],
        )
        .unwrap();
        let failed_only_unfiltered =
            load(&db.cfg, &UserPromptHistoryFilters::default(), None, None).unwrap();
        assert!(failed_only_unfiltered
            .prompts
            .iter()
            .any(|prompt| prompt.request_id == "failed-only-request"));
        let failed_only_filtered = load(
            &db.cfg,
            &account_filter("provider-a", "account-a"),
            None,
            None,
        )
        .unwrap();
        assert!(failed_only_filtered.prompts.is_empty());

        append_batch(&db.cfg, &[prompt("reverse-failover-request")]).unwrap();
        append_context_batch(
            &db.cfg,
            &[
                route_context("reverse-failover-request", "provider-a", "account-a", true),
                route_context("reverse-failover-request", "provider-b", "account-b", false),
            ],
        )
        .unwrap();
        let reverse_success = load(
            &db.cfg,
            &account_filter("provider-a", "account-a"),
            None,
            None,
        )
        .unwrap();
        assert!(reverse_success
            .prompts
            .iter()
            .any(|prompt| prompt.request_id == "reverse-failover-request"));
        let reverse_failure = load(
            &db.cfg,
            &account_filter("provider-b", "account-b"),
            None,
            None,
        )
        .unwrap();
        assert!(reverse_failure
            .prompts
            .iter()
            .all(|prompt| prompt.request_id != "reverse-failover-request"));

        // Failed and rejected requests remain available without route filters.
        let unfiltered = load(&db.cfg, &UserPromptHistoryFilters::default(), None, None).unwrap();
        assert_eq!(unfiltered.prompts.len(), 3);
    }

    #[test]
    fn prompt_history_same_route_retry_records_success_without_duplicate_context() {
        let db = TestDatabase::new();
        append_batch(&db.cfg, &[prompt("same-route-request")]).unwrap();
        append_context_batch(
            &db.cfg,
            &[route_context(
                "same-route-request",
                "provider-a",
                "account-a",
                false,
            )],
        )
        .unwrap();
        append_context_batch(
            &db.cfg,
            &[route_context(
                "same-route-request",
                "provider-a",
                "account-a",
                false,
            )],
        )
        .unwrap();
        append_context_batch(
            &db.cfg,
            &[route_context(
                "same-route-request",
                "provider-a",
                "account-a",
                true,
            )],
        )
        .unwrap();

        let result = load(
            &db.cfg,
            &account_filter("provider-a", "account-a"),
            None,
            None,
        )
        .unwrap();
        assert_eq!(result.prompts.len(), 1);
        assert_eq!(result.prompts[0].contexts.len(), 1);
        assert_eq!(
            result.prompts[0].contexts[0].successful_attempt_recorded,
            Some(true)
        );
    }

    #[test]
    fn prompt_history_migrates_legacy_contexts_as_unknown_and_excludes_them_from_route_filters() {
        let db = TestDatabase::new();
        let path = prompt_db_path(&db.cfg);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE user_prompt_history (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    request_id TEXT NOT NULL UNIQUE,
                    recorded_at TEXT NOT NULL,
                    api_key_id TEXT NOT NULL,
                    request_path TEXT NOT NULL,
                    model TEXT,
                    user_texts TEXT NOT NULL,
                    truncated INTEGER NOT NULL
                 );
                 CREATE TABLE user_prompt_contexts (
                    request_id TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    account_key TEXT NOT NULL,
                    model TEXT NOT NULL DEFAULT '',
                    UNIQUE(request_id, provider, account_key, model)
                 );
                 INSERT INTO user_prompt_history (
                    request_id, recorded_at, api_key_id, request_path, model, user_texts, truncated
                 ) VALUES (
                    'legacy-request', '2026-12-17T00:00:00Z', 'key-1', '/v1/responses',
                    'client-model', '[\"legacy prompt\"]', 0
                 );
                 INSERT INTO user_prompt_contexts (
                    request_id, provider, account_key, model
                 ) VALUES ('legacy-request', 'provider-a', 'account-a', 'upstream-model');",
            )
            .unwrap();
        drop(connection);

        let result = load(&db.cfg, &UserPromptHistoryFilters::default(), None, None).unwrap();
        assert_eq!(result.prompts.len(), 1);
        assert!(!result.prompts[0].latest_user_turn_only);
        assert_eq!(
            result.prompts[0].contexts[0].successful_attempt_recorded,
            None
        );
        let filtered = load(
            &db.cfg,
            &account_filter("provider-a", "account-a"),
            None,
            None,
        )
        .unwrap();
        assert!(filtered.prompts.is_empty());
    }
}
