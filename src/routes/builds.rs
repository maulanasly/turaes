//! Which build store an app follows (see `follow.rs`).
//!
//! Operators only: the control plane itself calls the URL, and one read token
//! opens the builds of every app in a store.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};

use turaes_core::{Error, Result};

use crate::audit;
use crate::authz::{self, CurrentUser, Role};
use crate::follow::{self, Source};
use crate::routes::apps::fetch_org_app;
use crate::state::AppState;

pub(crate) fn require_operator(user: &CurrentUser) -> Result<()> {
    if user.is_operator() {
        return Ok(());
    }
    Err(Error::Forbidden(
        "following a build store is restricted to platform operators".into(),
    ))
}

/// `GET /api/v1/orgs/{org}/build-stores`: URLs of the stores in use.
pub async fn stores(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path(org): Path<String>,
) -> Result<Json<serde_json::Value>> {
    authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let stores = follow::stores(&state.pool).await?;
    Ok(Json(serde_json::json!({ "stores": stores })))
}

/// `PUT /api/v1/orgs/{org}/apps/{id}/builds`
pub async fn put(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
    Json(source): Json<Source>,
) -> Result<Json<serde_json::Value>> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    let app = fetch_org_app(&state.pool, &org_id, &id).await?;
    follow::set(&state, &app, &source).await?;
    let builds = follow::status(&state.pool, &app.id).await?;
    let url = builds.as_ref().map(|b| b.url.as_str());
    record(
        &state,
        &org_id,
        &user,
        &id,
        serde_json::json!({ "url": url }),
    )
    .await?;
    Ok(Json(serde_json::json!({ "builds": builds })))
}

/// `DELETE /api/v1/orgs/{org}/apps/{id}/builds`
pub async fn delete(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Path((org, id)): Path<(String, String)>,
) -> Result<StatusCode> {
    let org_id = authz::authorize_org(&state, &user, &org, Role::Admin).await?;
    require_operator(&user)?;
    fetch_org_app(&state.pool, &org_id, &id).await?;
    follow::unset(&state, &id).await?;
    record(
        &state,
        &org_id,
        &user,
        &id,
        serde_json::json!({ "off": true }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn record(
    state: &AppState,
    org_id: &str,
    user: &CurrentUser,
    app_id: &str,
    meta: serde_json::Value,
) -> Result<()> {
    audit::record(
        state,
        Some(org_id),
        Some(user),
        Some(app_id),
        "app.follow",
        Some("application"),
        Some(app_id),
        Some(&meta.to_string()),
    )
    .await
}
