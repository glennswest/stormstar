//! Content View CRUD + publish/promote.

use axum::{
    Router, Json,
    extract::{Path, State},
    http::StatusCode,
    routing::get,
};
use serde::Deserialize;

use super::{AppState, AppError};
use crate::db::models::{ContentView, ContentViewVersion, LifecycleEnvironment};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/content_views", get(list).post(create))
        .route("/content_views/{id}", get(show).put(update).delete(delete))
        .route("/content_views/{id}/publish", axum::routing::post(publish))
        .route("/content_views/{id}/promote", axum::routing::post(promote))
}

#[derive(Deserialize)]
struct CreateCv {
    org_id: String,
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    repo_ids: Vec<String>,
}

#[derive(Deserialize)]
struct UpdateCv {
    name: Option<String>,
    description: Option<String>,
    repo_ids: Option<Vec<String>>,
    filter_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct PromoteRequest {
    version: u32,
    env_id: String,
}

async fn list(State(state): State<AppState>) -> Result<Json<Vec<ContentView>>, AppError> {
    let r = state.db.r_transaction().map_err(|e| AppError::internal(e.to_string()))?;
    let items: Vec<ContentView> = r.scan().primary()
        .map_err(|e| AppError::internal(e.to_string()))?
        .all()
        .map_err(|e| AppError::internal(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::internal(e.to_string()))?;
    Ok(Json(items))
}

async fn show(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<ContentView>, AppError> {
    let r = state.db.r_transaction().map_err(|e| AppError::internal(e.to_string()))?;
    let item: ContentView = r.get().primary(id)
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::not_found("content view not found"))?;
    Ok(Json(item))
}

async fn create(
    State(state): State<AppState>,
    Json(body): Json<CreateCv>,
) -> Result<(StatusCode, Json<ContentView>), AppError> {
    let mut cv = ContentView::new(&body.org_id, &body.name);
    cv.description = body.description;
    cv.repo_ids = body.repo_ids;

    let rw = state.db.rw_transaction().map_err(|e| AppError::internal(e.to_string()))?;
    rw.insert(cv.clone()).map_err(|e| AppError::internal(e.to_string()))?;
    rw.commit().map_err(|e| AppError::internal(e.to_string()))?;

    Ok((StatusCode::CREATED, Json(cv)))
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<UpdateCv>,
) -> Result<Json<ContentView>, AppError> {
    let rw = state.db.rw_transaction().map_err(|e| AppError::internal(e.to_string()))?;
    let old: ContentView = rw.get().primary(id)
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::not_found("content view not found"))?;

    let mut updated = old.clone();
    if let Some(name) = body.name { updated.name = name; }
    if let Some(desc) = body.description { updated.description = desc; }
    if let Some(repos) = body.repo_ids { updated.repo_ids = repos; }
    if let Some(filters) = body.filter_ids { updated.filter_ids = filters; }

    rw.update(old, updated.clone()).map_err(|e| AppError::internal(e.to_string()))?;
    rw.commit().map_err(|e| AppError::internal(e.to_string()))?;

    Ok(Json(updated))
}

async fn delete(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, AppError> {
    let rw = state.db.rw_transaction().map_err(|e| AppError::internal(e.to_string()))?;
    let item: ContentView = rw.get().primary(id)
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::not_found("content view not found"))?;

    rw.remove(item).map_err(|e| AppError::internal(e.to_string()))?;
    rw.commit().map_err(|e| AppError::internal(e.to_string()))?;

    Ok(StatusCode::NO_CONTENT)
}

async fn publish(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<ContentViewVersion>), AppError> {
    let version = crate::content::view::publish(&state.db, &state.config.data_dir, &id)
        .map_err(|e| AppError::bad_request(e.to_string()))?;
    Ok((StatusCode::CREATED, Json(version)))
}

async fn promote(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PromoteRequest>,
) -> Result<Json<LifecycleEnvironment>, AppError> {
    let rw = state.db.rw_transaction().map_err(|e| AppError::internal(e.to_string()))?;

    // Verify CV exists and version exists
    let cv: ContentView = rw.get().primary(id.clone())
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::not_found("content view not found"))?;

    // Find the version
    let versions: Vec<ContentViewVersion> = rw.scan().primary()
        .map_err(|e| AppError::internal(e.to_string()))?
        .all()
        .map_err(|e| AppError::internal(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::internal(e.to_string()))?;

    let version = versions.iter()
        .find(|v| v.cv_id == id && v.version == body.version)
        .ok_or_else(|| AppError::not_found("content view version not found"))?;

    // Update the environment
    let old_env: LifecycleEnvironment = rw.get().primary(body.env_id)
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::not_found("environment not found"))?;

    if old_env.org_id != cv.org_id || old_env.position == 0 {
        return Err(AppError::bad_request("target must be a non-Library environment in the same organization"));
    }
    let prior_id = old_env.prior_id.as_ref().ok_or_else(|| AppError::bad_request("target has no prior environment"))?;
    let prior: LifecycleEnvironment = rw.get().primary(prior_id.clone())
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::bad_request("prior environment not found"))?;
    let prior_version: ContentViewVersion = rw.get().primary(prior.cv_version_id.ok_or_else(|| AppError::bad_request("prior environment has no version"))?)
        .map_err(|e| AppError::internal(e.to_string()))?
        .ok_or_else(|| AppError::bad_request("prior version not found"))?;
    if prior_version.cv_id != cv.id || prior_version.version < version.version {
        return Err(AppError::bad_request("version has not reached the prior environment"));
    }

    let mut updated_env = old_env.clone();
    updated_env.cv_version_id = Some(version.id.clone());

    rw.update(old_env, updated_env.clone()).map_err(|e| AppError::internal(e.to_string()))?;
    rw.commit().map_err(|e| AppError::internal(e.to_string()))?;

    Ok(Json(updated_env))
}
