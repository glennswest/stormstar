//! Mirrors over HTTP: their state, and the repositories dnf reads.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use tower_http::services::ServeFile;

use super::channels::base_url;
use super::AppError;
use crate::config::Config;
use crate::content::mirror::{Error, MirrorView, Mirrors};

#[derive(Clone)]
pub struct MirrorState {
    pub mirrors: Arc<Mirrors>,
    pub config: Arc<Config>,
}

pub fn routes() -> Router<MirrorState> {
    Router::new()
        .route("/api/v1/mirrors", get(list))
        .route("/mirrors/{file}", get(repo_file))
        .route("/mirrors/{name}/{file}", get(key))
        .route("/mirrors/{name}/{repo}/{arch}/{*path}", get(repository))
}

impl From<Error> for AppError {
    fn from(e: Error) -> Self {
        let (status, message) = match e {
            Error::NotFound(m) => (StatusCode::NOT_FOUND, m),
            Error::NotReady(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            Error::Upstream(m) => (StatusCode::BAD_GATEWAY, m),
            Error::Full(m) => (StatusCode::INSUFFICIENT_STORAGE, m),
            Error::Internal(e) => {
                tracing::error!("mirror: {e:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error: see the server's log".into())
            }
        };
        AppError { status, message }
    }
}

async fn list(State(s): State<MirrorState>) -> Json<Vec<MirrorView>> {
    Json(s.mirrors.views())
}

fn text(text: String) -> Response {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

/// `/mirrors/<name>.repo`
async fn repo_file(
    State(s): State<MirrorState>,
    Path(file): Path<String>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let name = file.strip_suffix(".repo").ok_or_else(|| AppError::not_found(format!("no such file: {file}")))?;
    Ok(text(s.mirrors.get(name)?.repo_file(&base_url(&s.config, &headers)?)))
}

/// `/mirrors/<name>/RPM-GPG-KEY-<name>`
async fn key(State(s): State<MirrorState>, Path((name, file)): Path<(String, String)>) -> Result<Response, AppError> {
    let mirror = s.mirrors.get(&name)?;
    if file.strip_prefix("RPM-GPG-KEY-") != Some(name.as_str()) {
        return Err(AppError::not_found(format!("no such file: {file}")));
    }
    Ok(text(mirror.public_key().to_string()))
}

async fn repository(
    State(s): State<MirrorState>,
    Path((name, repo, arch, path)): Path<(String, String, String, String)>,
    request: Request,
) -> Result<Response, AppError> {
    let file = s.mirrors.get(&name)?.resolve(&repo, &arch, &path).await?;
    let mut response =
        ServeFile::new(file).try_call(request).await.map_err(|e| AppError::internal(e.to_string()))?.map(Body::new);
    // Metadata files carry their checksum in their names; a package can be
    // signed again under its name.
    let caching = if path.starts_with("repodata/") && path != "repodata/repomd.xml" {
        "public, max-age=86400, immutable"
    } else {
        "no-cache"
    };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(caching));
    Ok(response)
}
