//! Per-application environment variables (values sealed at rest, never returned).

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use turaes_core::{Error, Result};

use crate::audit;
use crate::authz::{self, CurrentUser, Role};
use crate::routes::apps::fetch_org_app;
use crate::state::AppState;

/// Body for setting a variable.
#[derive(Debug, Deserialize)]
pub struct PutEnv {
    /// The value (encrypted before storage).
    pub value: String,
}

pub(crate) fn validate_key(key: &str) -> Result<()> {
    let valid = !key.is_empty()
        && key.len() <= 128
        && key
            .chars()
            .enumerate()
            .all(|(i, c)| c.is_ascii_alphabetic() || c == '_' || (i > 0 && c.is_ascii_digit()));
    if valid {
        Ok(())
    } else {
        Err(Error::BadRequest(
            "key must match [A-Za-z_][A-Za-z0-9_]*".into(),
        ))
    }
}

/// Check the variables of a new app. Errors name the variable, never its value.
pub(crate) fn check_all(env: &BTreeMap<String, String>) -> Result<()> {
    for (key, value) in env {
        validate_key(key)
            .and_then(|()| turaes_core::unitsafe::check_env_value("value", value))
            .map_err(|e| Error::FieldValidation {
                field: "env".into(),
                detail: format!("'{key}': {e}"),
            })?;
    }
    Ok(())
}

/// `GET /api/v1/orgs/{org}/apps/{id}/env` — list keys only (values are never returned).
pub async fn list(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Query(q): Query<super::LimitQuery>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, created_at FROM env_vars WHERE application_id = ? ORDER BY key ASC LIMIT ?",
    )
    .bind(&id)
    .bind(super::LimitQuery::effective(q.limit))
    .fetch_all(&state.pool)
    .await?;
    let keys: Vec<serde_json::Value> = rows
        .into_iter()
        .map(|(key, created_at)| serde_json::json!({ "key": key, "created_at": created_at }))
        .collect();
    Ok(Json(serde_json::json!({ "env": keys })))
}

/// `PUT /api/v1/orgs/{org}/apps/{id}/env/{key}` — create (`201`) or replace
/// (`204`) a variable.
pub async fn put(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id, key)): Path<(String, String, String)>,
    Json(body): Json<PutEnv>,
) -> Result<Response> {
    validate_key(&key)?;
    turaes_core::unitsafe::check_env_value("value", &body.value)?;
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    // A proc app runs as the control-plane user, so env (LD_PRELOAD, PATH)
    // is code execution as root.
    crate::exec_policy::require_runtime_allowed(&user, &app.runtime)?;
    let sealed = state.secrets.seal(&body.value)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM env_vars WHERE application_id = ? AND key = ?)",
    )
    .bind(&id)
    .bind(&key)
    .fetch_one(&state.pool)
    .await?;
    sqlx::query(
        "INSERT INTO env_vars (id, application_id, key, value_enc) VALUES (?, ?, ?, ?) \
         ON CONFLICT(application_id, key) DO UPDATE SET value_enc = excluded.value_enc",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(&id)
    .bind(&key)
    .bind(&sealed)
    .execute(&state.pool)
    .await?;
    // The value is never recorded — only the key.
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&id),
        "env.set",
        Some("env_var"),
        None,
        Some(&serde_json::json!({"key": key}).to_string()),
    )
    .await?;
    if exists {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        Ok((StatusCode::CREATED, Json(serde_json::json!({ "key": key }))).into_response())
    }
}

/// `DELETE /api/v1/orgs/{org}/apps/{id}/env/{key}`
pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id, key)): Path<(String, String, String)>,
) -> Result<StatusCode> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Developer).await?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    crate::exec_policy::require_runtime_allowed(&user, &app.runtime)?;
    let affected = sqlx::query("DELETE FROM env_vars WHERE application_id = ? AND key = ?")
        .bind(&id)
        .bind(&key)
        .execute(&state.pool)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(Error::NotFound(format!("env var {key}")));
    }
    audit::record(
        &state,
        Some(&org_id),
        Some(&user),
        Some(&id),
        "env.unset",
        Some("env_var"),
        None,
        Some(&serde_json::json!({"key": key}).to_string()),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}
