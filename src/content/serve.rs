//! YUM and APT content is served only from the version promoted to the
//! requested lifecycle environment.

use std::{path::PathBuf, sync::Arc};

use axum::{body::Body, extract::{Path, State}, http::StatusCode, response::Response, routing::get, Router};
use native_db::Database;
use tokio_util::io::ReaderStream;

use crate::{config::Config, content::{download::ProgressMap, ordinary}};

#[derive(Clone)]
pub struct ContentState {
    pub db: Arc<Database<'static>>,
    pub config: Arc<Config>,
    pub progress: ProgressMap,
}

pub fn routes() -> Router<ContentState> {
    Router::new()
        .route("/pulp/repos/{org}/{env}/{cv}/custom/{product}/{repo}/repodata/repomd.xml", get(repomd))
        .route("/pulp/repos/{org}/{env}/{cv}/custom/{product}/{repo}/repodata/primary.xml.gz", get(primary))
        .route("/pulp/repos/{org}/{env}/{cv}/custom/{product}/{repo}/Packages/{letter}/{filename}", get(rpm_package))
        .route("/pulp/deb/{org}/{env}/{cv}/custom/{product}/{repo}/dists/{codename}/Release", get(deb_release))
        .route("/pulp/deb/{org}/{env}/{cv}/custom/{product}/{repo}/dists/{codename}/{component}/binary-{arch}/Packages", get(deb_packages))
        .route("/pulp/deb/{org}/{env}/{cv}/custom/{product}/{repo}/dists/{codename}/{component}/binary-{arch}/Packages.gz", get(deb_packages_gz))
        .route("/pulp/deb/{org}/{env}/{cv}/custom/{product}/{repo}/pool/{component}/{prefix}/{source}/{filename}", get(deb_pool))
}

#[derive(serde::Deserialize)]
struct BasePath {
    org: String,
    env: String,
    cv: String,
    product: String,
    repo: String,
}

#[derive(serde::Deserialize)]
struct RpmPath {
    org: String, env: String, cv: String, product: String, repo: String,
    letter: String, filename: String,
}

#[derive(serde::Deserialize)]
struct DebReleasePath {
    org: String, env: String, cv: String, product: String, repo: String,
    codename: String,
}

#[derive(serde::Deserialize)]
struct DebPackagesPath {
    org: String, env: String, cv: String, product: String, repo: String,
    codename: String, component: String, arch: String,
}

#[derive(serde::Deserialize)]
struct DebPoolPath {
    org: String, env: String, cv: String, product: String, repo: String,
    component: String, prefix: String, source: String, filename: String,
}

fn file(state: &ContentState, p: &BasePath, relative: &str) -> Result<PathBuf, (StatusCode, String)> {
    ordinary::resolve(&state.db, &state.config.data_dir, ordinary::RepoLocation {
        org: &p.org, env: &p.env, cv: &p.cv, product: &p.product, repo: &p.repo,
    }, relative)
        .map_err(|_| (StatusCode::NOT_FOUND, "published file not found".into()))
}

async fn send(state: &ContentState, p: BasePath, relative: &str, content_type: &'static str) -> Result<Response, (StatusCode, String)> {
    let path = file(state, &p, relative)?;
    let data = tokio::fs::File::open(path).await.map_err(|_| (StatusCode::NOT_FOUND, "published file not found".into()))?;
    let len = data.metadata().await.map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?.len();
    Ok(Response::builder().status(200).header("Content-Type", content_type).header("Content-Length", len.to_string()).body(Body::from_stream(ReaderStream::new(data))).unwrap())
}

async fn repomd(State(s): State<ContentState>, Path(p): Path<BasePath>) -> Result<Response, (StatusCode, String)> {
    send(&s, p, "repodata/repomd.xml", "application/xml").await
}

async fn primary(State(s): State<ContentState>, Path(p): Path<BasePath>) -> Result<Response, (StatusCode, String)> {
    send(&s, p, "repodata/primary.xml.gz", "application/gzip").await
}

async fn rpm_package(State(s): State<ContentState>, Path(p): Path<RpmPath>) -> Result<Response, (StatusCode, String)> {
    let relative = format!("Packages/{}/{}", p.letter, p.filename);
    send(&s, BasePath { org: p.org, env: p.env, cv: p.cv, product: p.product, repo: p.repo }, &relative, "application/x-rpm").await
}

async fn deb_release(State(s): State<ContentState>, Path(p): Path<DebReleasePath>) -> Result<Response, (StatusCode, String)> {
    let relative = format!("dists/{}/Release", p.codename);
    send(&s, BasePath { org: p.org, env: p.env, cv: p.cv, product: p.product, repo: p.repo }, &relative, "text/plain").await
}

async fn deb_packages(State(s): State<ContentState>, Path(p): Path<DebPackagesPath>) -> Result<Response, (StatusCode, String)> {
    let relative = format!("dists/{}/{}/binary-{}/Packages", p.codename, p.component, p.arch);
    send(&s, BasePath { org: p.org, env: p.env, cv: p.cv, product: p.product, repo: p.repo }, &relative, "text/plain").await
}

async fn deb_packages_gz(State(s): State<ContentState>, Path(p): Path<DebPackagesPath>) -> Result<Response, (StatusCode, String)> {
    let relative = format!("dists/{}/{}/binary-{}/Packages.gz", p.codename, p.component, p.arch);
    send(&s, BasePath { org: p.org, env: p.env, cv: p.cv, product: p.product, repo: p.repo }, &relative, "application/gzip").await
}

async fn deb_pool(State(s): State<ContentState>, Path(p): Path<DebPoolPath>) -> Result<Response, (StatusCode, String)> {
    let relative = format!("pool/{}/{}/{}/{}", p.component, p.prefix, p.source, p.filename);
    send(&s, BasePath { org: p.org, env: p.env, cv: p.cv, product: p.product, repo: p.repo }, &relative, "application/vnd.debian.binary-package").await
}
