//! Tells a build store which repository may upload an app (the store's side is
//! in `builds.rs`).

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use turaes_core::db::Pool;
use turaes_core::{Error, Result};

use crate::builds::{Allowed, Source};
use crate::state::AppState;

const TIMEOUT: Duration = Duration::from_secs(15);

/// An opened admin key for one store.
#[derive(Debug, Clone)]
pub struct Admin {
    url: String,
    token: String,
}

fn refuse(field: &str, detail: impl Into<String>) -> Error {
    Error::FieldValidation {
        field: field.into(),
        detail: detail.into(),
    }
}

impl Admin {
    /// The saved key of a store, if there is one.
    pub async fn saved(state: &AppState, url: &str) -> Result<Option<Self>> {
        let sealed: Option<String> =
            sqlx::query_scalar("SELECT admin_token_enc FROM build_stores WHERE url = ?")
                .bind(url)
                .fetch_optional(&state.pool)
                .await?;
        sealed
            .map(|s| {
                Ok(Self {
                    url: url.to_string(),
                    token: state.secrets.open(&s)?,
                })
            })
            .transpose()
    }

    pub fn new(url: &str, token: &str) -> Self {
        Self {
            url: url.to_string(),
            token: token.trim().to_string(),
        }
    }

    pub async fn save(&self, state: &AppState) -> Result<()> {
        sqlx::query(
            "INSERT INTO build_stores (url, admin_token_enc) VALUES (?, ?) \
             ON CONFLICT(url) DO UPDATE SET admin_token_enc = excluded.admin_token_enc",
        )
        .bind(&self.url)
        .bind(state.secrets.seal(&self.token)?)
        .execute(&state.pool)
        .await?;
        Ok(())
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&Source>,
    ) -> Result<serde_json::Value> {
        let http = reqwest::Client::builder()
            .timeout(TIMEOUT)
            // The key is for this host only.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| Error::Internal(format!("http client: {e}")))?;
        let mut request = http
            .request(method, format!("{}/admin/sources{path}", self.url))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(body);
        }
        let unreachable =
            |e: reqwest::Error| refuse("builds_url", format!("the store did not answer: {e}"));
        let resp = request.send().await.map_err(unreachable)?;
        let status = resp.status();
        let answer: serde_json::Value = resp.json().await.unwrap_or_default();
        if status.is_success() {
            return Ok(answer);
        }
        let detail = answer["detail"].as_str().unwrap_or("no reason given");
        Err(match status {
            StatusCode::UNAUTHORIZED => refuse(
                "builds_admin_token",
                "the store does not accept this admin key",
            ),
            StatusCode::NOT_FOUND => refuse(
                "builds_url",
                "this store cannot be managed from here; update it and set TURAES_BUILDS_ADMIN_TOKEN_SHA256 there",
            ),
            _ => refuse("builds_repo", format!("refused by the store: {detail}")),
        })
    }

    pub async fn list(&self) -> Result<BTreeMap<String, Allowed>> {
        let answer = self.call(Method::GET, "", None).await?;
        serde_json::from_value(answer["sources"].clone())
            .map_err(|e| Error::Internal(format!("build store: {e}")))
    }

    /// Returns whether the app's stored builds were dropped, because another
    /// workflow numbers its builds from the start.
    pub async fn allow(&self, app: &str, source: &Source) -> Result<bool> {
        let answer = self
            .call(Method::PUT, &format!("/{app}"), Some(source))
            .await?;
        Ok(answer["reset"].as_bool().unwrap_or_default())
    }

    pub async fn forbid(&self, app: &str) -> Result<()> {
        self.call(Method::DELETE, &format!("/{app}"), None).await?;
        Ok(())
    }
}

/// Stop uploads for an app that no longer takes builds. Best effort: the app is
/// already gone or unfollowed. Returns what is left to do by hand.
pub async fn forbid(state: &AppState, url: &str, app: &str) -> Option<String> {
    let result = match Admin::saved(state, url).await {
        Ok(Some(admin)) => admin.forbid(app).await,
        Ok(None) => return None,
        Err(e) => Err(e),
    };
    let error = result.err()?;
    tracing::warn!(app, url, error = %error, "the build store still accepts uploads");
    Some(format!(
        "The build store still accepts uploads for '{app}': {error}"
    ))
}

/// Stores whose admin key is saved.
pub async fn managed(pool: &Pool) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT url FROM build_stores ORDER BY url")
            .fetch_all(pool)
            .await?,
    )
}
