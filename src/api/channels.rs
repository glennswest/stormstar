//! Channels: the authenticated upload and promotion API, the export for the
//! public upstream, and the repositories dnf reads.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tower_http::services::ServeFile;

use super::AppError;
use crate::auth::Tokens;
use crate::config::{Config, Right};
use crate::content::apt_channel::{AptChannels, AptPromotion, AptView, DebRecord};
use crate::content::channel::{ChannelView, Channels, Error, Grouped, Incoming, PackageView, Promoted, UploadMeta, Uploaded};

#[derive(Clone)]
pub struct ChannelState {
    pub channels: Arc<Channels>,
    pub apt: Arc<AptChannels>,
    pub tokens: Arc<Tokens>,
    pub config: Arc<Config>,
}

pub fn routes() -> Router<ChannelState> {
    Router::new()
        .route("/api/v1/channels", get(list))
        .route("/api/v1/channels/{name}", get(show))
        .route("/api/v1/channels/{name}/packages", post(upload))
        .route("/api/v1/channels/{name}/deb/packages", post(upload_deb))
        .route("/api/v1/channels/{name}/builds", post(upload_build))
        .route("/api/v1/channels/{name}/deb/builds", post(upload_deb_build))
        .route("/api/v1/channels/{name}/groups", post(upload_groups))
        .route("/api/v1/channels/{name}/deb/packages/{env}/{arch}", get(deb_packages))
        .route("/api/v1/channels/{name}/deb", get(deb_views))
        .route("/api/v1/channels/{name}/deb/promote", post(promote_deb))
        .route("/api/v1/channels/{name}/deb/export/{env}/{arch}", get(export_deb))
        .route("/api/v1/channels/{name}/packages/{env}/{arch}", get(packages))
        .route("/api/v1/channels/{name}/promote", post(promote))
        .route("/api/v1/channels/{name}/export/{env}/{arch}", get(export))
        .route("/channels/{name}/{env}", get(channel_file))
        .route("/channels/{name}/{env}/{arch}/{*path}", get(repository))
        .route("/apt/channels/{name}/KEY.gpg", get(apt_key))
        .route("/apt/channels/{name}/{env}/{arch}/{*path}", get(apt_repository))
}

impl From<Error> for AppError {
    fn from(e: Error) -> Self {
        match e {
            Error::NotFound(m) => AppError::not_found(m),
            Error::Invalid(m) => AppError::bad_request(m),
            Error::Conflict(m) => AppError::conflict(m),
            Error::Internal(e) => {
                tracing::error!("channel: {e:#}");
                AppError::internal("internal error: see the server's log")
            }
        }
    }
}

/// Channel operations read and write files and the database: off the async
/// threads.
async fn blocking<T: Send + 'static>(
    channels: &Arc<Channels>,
    work: impl FnOnce(&Channels) -> Result<T, Error> + Send + 'static,
) -> Result<T, AppError> {
    let channels = channels.clone();
    tokio::task::spawn_blocking(move || work(&channels))
        .await
        .map_err(|e| AppError::internal(e.to_string()))?
        .map_err(AppError::from)
}

async fn apt_blocking<T: Send + 'static>(
    apt: &Arc<AptChannels>,
    work: impl FnOnce(&AptChannels) -> Result<T, Error> + Send + 'static,
) -> Result<T, AppError> {
    let apt = apt.clone();
    tokio::task::spawn_blocking(move || work(&apt))
        .await
        .map_err(|e| AppError::internal(e.to_string()))?
        .map_err(AppError::from)
}

async fn list(State(s): State<ChannelState>) -> Result<Json<Vec<ChannelView>>, AppError> {
    Ok(Json(blocking(&s.channels, |c| c.list()).await?))
}

async fn show(State(s): State<ChannelState>, Path(name): Path<String>) -> Result<Json<ChannelView>, AppError> {
    Ok(Json(blocking(&s.channels, move |c| c.show(&name)).await?))
}

async fn packages(
    State(s): State<ChannelState>,
    Path((name, env, arch)): Path<(String, String, String)>,
) -> Result<Json<Vec<PackageView>>, AppError> {
    Ok(Json(blocking(&s.channels, move |c| c.contents(&name, &env, &arch)).await?))
}

async fn deb_views(State(s): State<ChannelState>, Path(name): Path<String>) -> Result<Json<Vec<AptView>>, AppError> {
    Ok(Json(apt_blocking(&s.apt, move |a| a.views(&name)).await?))
}

async fn deb_packages(
    State(s): State<ChannelState>,
    Path((name, env, arch)): Path<(String, String, String)>,
) -> Result<Json<Vec<DebRecord>>, AppError> {
    Ok(Json(apt_blocking(&s.apt, move |a| a.packages(&name, &env, &arch)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadQuery {
    sha256: String,
    source_repo: String,
    source_commit: String,
    #[serde(default)]
    build_id: String,
}

/// The answer to an upload of one package.
#[derive(Serialize)]
struct UploadedOne<T> {
    created: bool,
    package: T,
    library: BTreeMap<String, u32>,
}

type Answer<T> = Result<(StatusCode, Json<T>), AppError>;

fn answer<T>(done: Uploaded<T>) -> Answer<Uploaded<T>> {
    Ok((if done.created { StatusCode::CREATED } else { StatusCode::OK }, Json(done)))
}

fn answer_one<T>(done: Uploaded<T>) -> Answer<UploadedOne<T>> {
    let (status, Json(Uploaded { created, packages, library })) = answer(done)?;
    let package = packages.into_iter().next().ok_or_else(|| AppError::internal("no package was published"))?;
    Ok((status, Json(UploadedOne { created, package, library })))
}

/// Admit an upload, and store its body once it is what the sender says.
async fn arrive(
    s: &ChannelState,
    right: Right,
    name: &str,
    headers: &HeaderMap,
    q: UploadQuery,
    body: Body,
) -> Result<(Incoming, UploadMeta), AppError> {
    // Before a byte of the body is read.
    let uploaded_by = s.tokens.check_source(headers, right, name, &q.source_repo)?;
    let mut incoming = Incoming {
        file: PathBuf::from(&s.config.data_dir).join("uploads").join(format!("{}.part", uuid::Uuid::new_v4())),
        sha256: String::new(),
    };
    incoming.sha256 = receive(body, &incoming.file, s.config.max_upload_mib.saturating_mul(1 << 20)).await?;
    if incoming.sha256 != q.sha256.to_ascii_lowercase() {
        return Err(AppError::bad_request(format!("the body's sha256 is {}, not the one given", incoming.sha256)));
    }
    let meta =
        UploadMeta { source_repo: q.source_repo, source_commit: q.source_commit, build_id: q.build_id, uploaded_by };
    Ok((incoming, meta))
}

async fn upload(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Answer<UploadedOne<PackageView>> {
    let (file, meta) = arrive(&s, Right::Upload, &name, &headers, q, body).await?;
    answer_one(blocking(&s.channels, move |c| c.upload(&name, &[file], &meta)).await?)
}

/// A build's packages in one tar: one new version, or no change.
async fn upload_build(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Answer<Uploaded<PackageView>> {
    let (tar, meta) = arrive(&s, Right::Upload, &name, &headers, q, body).await?;
    answer(blocking(&s.channels, move |c| c.upload(&name, &tar.unpack()?, &meta)).await?)
}

async fn upload_deb(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Answer<UploadedOne<DebRecord>> {
    let (file, meta) = arrive(&s, Right::Upload, &name, &headers, q, body).await?;
    answer_one(apt_blocking(&s.apt, move |a| a.upload(&name, &[file], &meta)).await?)
}

async fn upload_deb_build(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Answer<Uploaded<DebRecord>> {
    let (tar, meta) = arrive(&s, Right::Upload, &name, &headers, q, body).await?;
    answer(apt_blocking(&s.apt, move |a| a.upload(&name, &tar.unpack()?, &meta)).await?)
}

/// The channel's package groups: a comps file as the body.
async fn upload_groups(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Query(q): Query<UploadQuery>,
    body: Body,
) -> Answer<Grouped> {
    let (file, meta) = arrive(&s, Right::Groups, &name, &headers, q, body).await?;
    let done = blocking(&s.channels, move |c| c.set_groups(&name, &file, &meta)).await?;
    Ok((if done.created { StatusCode::CREATED } else { StatusCode::OK }, Json(done)))
}

/// Write the body to `path`; its sha256.
async fn receive(body: Body, path: &std::path::Path, limit: u64) -> Result<String, AppError> {
    let io = |e: std::io::Error| AppError::internal(format!("storing the upload: {e}"));
    let mut file = tokio::fs::File::create(path).await.map_err(io)?;
    let mut stream = body.into_data_stream();
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| AppError::bad_request(format!("reading the upload: {e}")))?;
        size += chunk.len() as u64;
        if size > limit {
            return Err(AppError::too_large(format!("an upload may be at most {limit} bytes")));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(io)?;
    }
    file.flush().await.map_err(io)?;
    Ok(hex::encode(hasher.finalize()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PromoteBody {
    to: String,
    #[serde(default)]
    arch: Option<String>,
    #[serde(default)]
    version: Option<u32>,
}

async fn promote(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PromoteBody>,
) -> Result<Json<Vec<Promoted>>, AppError> {
    let by = s.tokens.check(&headers, Right::Promote, &name)?;
    let done = blocking(&s.channels, move |c| {
        c.promote(&name, &body.to, body.arch.as_deref(), body.version, &by)
    })
    .await?;
    Ok(Json(done))
}

async fn promote_deb(
    State(s): State<ChannelState>,
    Path(name): Path<String>,
    headers: HeaderMap,
    Json(body): Json<PromoteBody>,
) -> Result<Json<BTreeMap<String, AptPromotion>>, AppError> {
    let by = s.tokens.check(&headers, Right::Promote, &name)?;
    let done = apt_blocking(&s.apt, move |a| {
        a.promote(&name, &body.to, body.arch.as_deref(), body.version, &by)
    }).await?;
    Ok(Json(done))
}

async fn export(
    State(s): State<ChannelState>,
    Path((name, env, arch)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    let export = blocking(&s.channels, move |c| c.export(&name, &env, &arch)).await?;
    let file = tokio::fs::File::from_std(export.file);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-tar")
        .header(header::CONTENT_LENGTH, export.size)
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", export.file_name))
        .header("x-stormstar-version", export.version)
        .header("x-stormstar-serial", export.serial)
        .body(Body::from_stream(ReaderStream::new(file)))
        .map_err(|e| AppError::internal(e.to_string()))
}

async fn export_deb(
    State(s): State<ChannelState>,
    Path((name, env, arch)): Path<(String, String, String)>,
) -> Result<Response, AppError> {
    let export = apt_blocking(&s.apt, move |a| a.export(&name, &env, &arch)).await?;
    let file = tokio::fs::File::from_std(export.file);
    Response::builder()
        .header(header::CONTENT_TYPE, "application/x-tar")
        .header(header::CONTENT_LENGTH, export.size)
        .header(header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", export.file_name))
        .header("x-stormstar-version", export.version)
        .header("x-stormstar-serial", export.serial)
        .body(Body::from_stream(ReaderStream::new(file)))
        .map_err(|e| AppError::internal(e.to_string()))
}

/// `/channels/<name>/<env>.repo` and `/channels/<name>/RPM-GPG-KEY-<name>`.
async fn channel_file(
    State(s): State<ChannelState>,
    Path((name, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let text = if let Some(env) = file.strip_suffix(".repo") {
        let base = base_url(&s.config, &headers)?;
        s.channels.repo_file(&name, env, &base)?
    } else if file.strip_prefix("RPM-GPG-KEY-") == Some(name.as_str()) {
        s.channels.public_key(&name)?.to_string()
    } else {
        return Err(AppError::not_found(format!("no such file: {file}")));
    };
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

pub(super) fn base_url(config: &Config, headers: &HeaderMap) -> Result<String, AppError> {
    if let Some(url) = &config.public_url {
        return Ok(url.trim_end_matches('/').to_string());
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        // It goes into a file that dnf reads as configuration.
        .filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b)))
        .ok_or_else(|| AppError::bad_request("no usable Host header, and no public_url is configured"))?;
    let only_tls = config.tls.as_ref().is_some_and(|t| t.listen.is_none());
    Ok(format!("{}://{host}", if only_tls { "https" } else { "http" }))
}

async fn repository(
    State(s): State<ChannelState>,
    Path((name, env, arch, path)): Path<(String, String, String, String)>,
    request: Request,
) -> Result<Response, AppError> {
    let immutable = !path.starts_with("repodata/repomd.xml");
    let file = blocking(&s.channels, move |c| c.resolve(&name, &env, &arch, &path)).await?;
    let mut response = ServeFile::new(file)
        .try_call(request)
        .await
        .map_err(|e| AppError::internal(e.to_string()))?
        .map(Body::new);
    // repomd.xml moves with a promotion; what it names never changes.
    let caching = if immutable { "public, max-age=86400, immutable" } else { "no-cache" };
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(caching));
    Ok(response)
}

async fn apt_key(State(s): State<ChannelState>, Path(name): Path<String>) -> Result<Response, AppError> {
    Ok(([(header::CONTENT_TYPE, "application/pgp-keys")], s.apt.public_key(&name)?.to_string()).into_response())
}

async fn apt_repository(
    State(s): State<ChannelState>,
    Path((name, env, arch, path)): Path<(String, String, String, String)>,
    request: Request,
) -> Result<Response, AppError> {
    let immutable = !path.ends_with("/Release") && !path.ends_with("/Release.gpg");
    let file = apt_blocking(&s.apt, move |a| a.resolve(&name, &env, &arch, &path)).await?;
    let mut response = ServeFile::new(file)
        .try_call(request)
        .await
        .map_err(|e| AppError::internal(e.to_string()))?
        .map(Body::new);
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(if immutable { "public, max-age=86400, immutable" } else { "no-cache" }),
    );
    Ok(response)
}
