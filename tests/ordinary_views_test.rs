use std::{path::Path, sync::Arc};

use axum::{body::{to_bytes, Body}, http::{Request, StatusCode}, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use stormstar::{api::{self, AppState}, config::Config, content::{download, lifecycle, serve}, db::{self, models::*}};
use tower::ServiceExt;

struct Server {
    app: Router,
    db: Arc<native_db::Database<'static>>,
    config: Config,
    org: Organization,
    product: Product,
    rpm: Repository,
    deb: Repository,
    cv: ContentView,
    envs: Vec<LifecycleEnvironment>,
    _dir: tempfile::TempDir,
}

impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { data_dir: dir.path().to_str().unwrap().into(), ..Config::default() };
        config.ensure_dirs().unwrap();
        let db = Arc::new(db::open_db(&format!("{}/db/stormstar.db", config.data_dir)).unwrap());
        let org = Organization::new("Acme", "acme");
        let product = Product::new(&org.id, "Software", "software");
        let mut rpm = Repository::new(&product.id, "rpm", "https://user:insert_password@upstream.example/repo");
        rpm.username = Some("user".into());
        rpm.password = Some("insert_password".into());
        rpm.ssl_client_key = Some("/example/client.key".into());
        let deb = Repository::new_deb(&product.id, "deb", "https://upstream.example/deb", "stable", "main", "amd64");
        let mut cv = ContentView::new(&org.id, "ordinary");
        cv.repo_ids = vec![rpm.id.clone(), deb.id.clone()];
        let rw = db.rw_transaction().unwrap();
        rw.insert(org.clone()).unwrap();
        rw.insert(product.clone()).unwrap();
        rw.insert(rpm.clone()).unwrap();
        rw.insert(deb.clone()).unwrap();
        rw.insert(cv.clone()).unwrap();
        rw.commit().unwrap();
        let envs = lifecycle::create_default_chain(&db, &org.id).unwrap();
        let progress = download::new_progress_map();
        let config_arc = Arc::new(config.clone());
        let app = api::router(AppState { db: db.clone(), config: config_arc.clone(), progress: progress.clone() })
            .merge(serve::routes().with_state(serve::ContentState { db: db.clone(), config: config_arc, progress }));
        Self { app, db, config, org, product, rpm, deb, cv, envs, _dir: dir }
    }

    async fn request(&self, method: &str, path: &str, body: Value) -> (StatusCode, Vec<u8>) {
        let response = self.app.clone().oneshot(Request::builder().method(method).uri(path)
            .header("content-type", "application/json").body(Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, bytes.to_vec())
    }

    async fn get(&self, path: &str) -> (StatusCode, Vec<u8>) {
        self.request("GET", path, Value::Null).await
    }

    async fn publish(&self) -> Value {
        let (status, body) = self.request("POST", &format!("/api/v1/content_views/{}/publish", self.cv.id), Value::Null).await;
        assert_eq!(status, StatusCode::CREATED, "{}", String::from_utf8_lossy(&body));
        serde_json::from_slice(&body).unwrap()
    }

    async fn promote(&self, version: u32, env: usize) {
        let (status, body) = self.request("POST", &format!("/api/v1/content_views/{}/promote", self.cv.id),
            json!({"version": version, "env_id": self.envs[env].id})).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    }

    fn package(&self, repo: &Repository, name: &str, bytes: &[u8]) {
        let is_deb = repo.content_type == "deb";
        let mut pkg = Package {
            id: uuid::Uuid::new_v4().to_string(), repo_id: repo.id.clone(), name: name.into(),
            epoch: "0".into(), version: "1.0".into(), release: "1".into(),
            arch: if is_deb { "amd64".into() } else { "x86_64".into() },
            summary: name.into(), sha256: hex::encode(Sha256::digest(bytes)), size: bytes.len() as u64,
            location_href: String::new(), downloaded: true, local_path: String::new(),
            download_size: bytes.len() as u64, created_at: chrono::Utc::now().to_rfc3339(),
        };
        pkg.local_path = if is_deb { download::deb_local_path(&pkg) } else { download::rpm_local_path(&pkg) };
        if is_deb { pkg.location_href = pkg.local_path.clone(); }
        let path = Path::new(&self.config.data_dir).join("repos").join(&repo.id).join(&pkg.local_path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
        let rw = self.db.rw_transaction().unwrap();
        rw.insert(pkg).unwrap();
        rw.commit().unwrap();
    }

    fn path(&self, env: &str, repo: &str, rest: &str, deb: bool) -> String {
        let prefix = if deb { "deb" } else { "repos" };
        format!("/pulp/{prefix}/{}/{env}/{}/custom/{}/{repo}/{rest}", self.org.label, self.cv.label, self.product.label)
    }
}

#[tokio::test]
async fn published_versions_are_immutable_and_environment_scoped() {
    let s = Server::start();
    s.package(&s.rpm, "oldrpm", b"rpm-one");
    s.package(&s.deb, "olddeb", b"deb-one");
    let v1 = s.publish().await;
    assert_eq!(v1["package_count"], 2);
    let old_path = Path::new(&s.config.data_dir).join("repos").join(&s.rpm.id).join("Packages/o/oldrpm-1.0-1.x86_64.rpm");
    std::fs::write(&old_path, b"changed").unwrap();
    assert_eq!(s.get(&s.path("library", "rpm", "Packages/o/oldrpm-1.0-1.x86_64.rpm", false)).await.1, b"rpm-one");
    std::fs::write(&old_path, b"rpm-one").unwrap();
    s.promote(1, 1).await;
    s.promote(1, 2).await;
    s.promote(1, 3).await;
    s.package(&s.rpm, "newrpm", b"rpm-two");
    s.package(&s.deb, "newdeb", b"deb-two");
    let v2 = s.publish().await;
    assert_eq!(v2["package_count"], 4);
    for env in ["development", "testing", "production"] {
        let (status, metadata) = s.get(&s.path(env, "rpm", "repodata/primary.xml.gz", false)).await;
        assert_eq!(status, StatusCode::OK);
        let text = stormstar::content::repodata::decompress_gz(&metadata).unwrap();
        assert!(text.contains("oldrpm"));
        assert!(!text.contains("newrpm"));
        let (status, packages) = s.get(&s.path(env, "deb", "dists/stable/main/binary-amd64/Packages", true)).await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(packages).unwrap();
        assert!(text.contains("olddeb"));
        assert!(!text.contains("newdeb"));
        assert_eq!(s.get(&s.path(env, "rpm", "Packages/n/newrpm-1.0-1.x86_64.rpm", false)).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(s.get(&s.path("library", "rpm", "Packages/n/newrpm-1.0-1.x86_64.rpm", false)).await.1, b"rpm-two");
    s.promote(2, 1).await;
    assert_eq!(s.get(&s.path("testing", "rpm", "Packages/n/newrpm-1.0-1.x86_64.rpm", false)).await.0, StatusCode::NOT_FOUND);
    s.promote(2, 2).await;
    assert_eq!(s.get(&s.path("testing", "deb", "pool/main/n/newdeb/newdeb_1.0_amd64.deb", true)).await.1, b"deb-two");
    assert_eq!(s.get(&s.path("production", "deb", "pool/main/n/newdeb/newdeb_1.0_amd64.deb", true)).await.0, StatusCode::NOT_FOUND);
    s.promote(2, 3).await;
    assert_eq!(s.get(&s.path("production", "rpm", "Packages/n/newrpm-1.0-1.x86_64.rpm", false)).await.1, b"rpm-two");
    assert_eq!(s.get(&s.path("wrong", "rpm", "repodata/repomd.xml", false)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.get(&s.path("production", "rpm", "../repodata/repomd.xml", false)).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn repo_metadata_excludes_stored_upstream_credentials() {
    let s = Server::start();
    for path in ["/api/v1/repos".to_string(), format!("/api/v1/repos/{}", s.rpm.id)] {
        let (status, body) = s.get(&path).await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(body).unwrap();
        assert!(!text.contains("insert_password"));
        assert!(!text.contains("client.key"));
        assert!(!text.contains("username"));
        assert!(!text.contains("password"));
        assert!(!text.contains("ssl_client_key"));
        let data: Value = serde_json::from_str(&text).unwrap();
        let repo = if let Some(items) = data.as_array() {
            items.iter().find(|item| item["id"] == s.rpm.id).unwrap()
        } else { &data };
        assert_eq!(repo["has_upstream_credentials"], true);
        assert_eq!(repo["url"], "https://upstream.example/repo");
    }
    let r = s.db.r_transaction().unwrap();
    let stored: Repository = r.get().primary(s.rpm.id.clone()).unwrap().unwrap();
    assert_eq!(stored.password.as_deref(), Some("insert_password"));
}
