//! Channels over HTTP: upload, sign, publish, promote, export, and the guard.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use stormstar::auth::new_token;
use stormstar::config::{ChannelConfig, Config, Right, TokenConfig};
use stormstar::content::{repodata, signing};
use tower::ServiceExt;

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

struct Server {
    app: Router,
    config: Config,
    uploader: String,
    promoter: String,
    kernel_uploader: String,
    _dir: tempfile::TempDir,
}

impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (uploader, upload_hash) = new_token();
        let (promoter, promote_hash) = new_token();
        let (kernel_uploader, kernel_hash) = new_token();
        let token = |name: &str, sha256, right| TokenConfig {
            name: name.into(),
            sha256,
            can: vec![right],
            channels: vec![],
            source_repos: vec![],
        };
        let config = Config {
            data_dir: dir.path().to_str().unwrap().into(),
            max_upload_mib: 1,
            channels: vec![
                channel("storm-rust", &["x86_64", "aarch64"], &["library", "test", "prod"]),
                channel("stormkernel", &["x86_64"], &["dev", "stable"]),
            ],
            tokens: vec![
                token("ci", upload_hash, Right::Upload),
                token("release", promote_hash, Right::Promote),
                TokenConfig {
                    channels: vec!["stormkernel".into()],
                    source_repos: vec!["glennswest/stormkernel*".into()],
                    ..token("stormkernel", kernel_hash, Right::Upload)
                },
            ],
            ..Config::default()
        };
        let app = stormstar::server::app(config.clone()).unwrap();
        Self { app, config, uploader, promoter, kernel_uploader, _dir: dir }
    }

    async fn send(&self, request: Request<Body>) -> (StatusCode, Vec<u8>) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    async fn get(&self, path: &str) -> (StatusCode, Vec<u8>) {
        self.send(Request::get(path).header("host", "star.example:8585").body(Body::empty()).unwrap()).await
    }

    async fn ok(&self, path: &str) -> Vec<u8> {
        let (status, body) = self.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {}", String::from_utf8_lossy(&body));
        body
    }

    async fn json(&self, path: &str) -> Value {
        serde_json::from_slice(&self.ok(path).await).unwrap()
    }

    async fn upload_as(&self, token: &str, rpm: &[u8], sha256: &str, commit: &str) -> (StatusCode, Value) {
        let query = format!("sha256={sha256}&source_repo=glennswest/demo&source_commit={commit}&build_id=b1");
        self.post(token, &format!("storm-rust/packages?{query}"), rpm.to_vec()).await
    }

    /// A kernel package, from the project's own token.
    async fn upload_kernel(&self, rpm: &[u8], source_repo: &str) -> (StatusCode, Value) {
        let query = format!("sha256={}&source_repo={source_repo}&source_commit={COMMIT}", sha(rpm));
        self.post(&self.kernel_uploader, &format!("stormkernel/packages?{query}"), rpm.to_vec()).await
    }

    async fn post(&self, token: &str, path: &str, body: Vec<u8>) -> (StatusCode, Value) {
        let request = Request::post(format!("/api/v1/channels/{path}"))
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let (status, body) = self.send(request).await;
        (status, serde_json::from_slice(&body).unwrap())
    }

    async fn upload(&self, rpm: &[u8]) -> (StatusCode, Value) {
        self.upload_as(&self.uploader, rpm, &sha(rpm), COMMIT).await
    }

    async fn promote_as(&self, token: &str, body: Value) -> (StatusCode, Value) {
        self.post(token, "storm-rust/promote", body.to_string().into_bytes()).await
    }

    async fn promote(&self, body: Value) -> (StatusCode, Value) {
        self.promote_as(&self.promoter, body).await
    }

    /// The repository an environment serves, its signature and checksums checked.
    async fn repository(&self, env: &str, arch: &str) -> Vec<repodata::PrimaryPackage> {
        self.repository_of("storm-rust", env, arch).await
    }

    async fn repository_of(&self, channel: &str, env: &str, arch: &str) -> Vec<repodata::PrimaryPackage> {
        let root = format!("/channels/{channel}/{env}/{arch}");
        let repomd = self.ok(&format!("{root}/repodata/repomd.xml")).await;
        let signature = self.ok(&format!("{root}/repodata/repomd.xml.asc")).await;
        let key = self.ok(&format!("/channels/{channel}/RPM-GPG-KEY-{channel}")).await;
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        signing::verify_detached(&text(&key), &text(&signature), &repomd).unwrap();
        let mut changed = repomd.clone();
        changed.push(b' ');
        assert!(signing::verify_detached(&text(&key), &text(&signature), &changed).is_err());

        let entries = repodata::parse_repomd(&text(&repomd)).unwrap();
        assert_eq!(entries.iter().map(|e| e.data_type.as_str()).collect::<Vec<_>>(), ["primary", "filelists", "other"]);
        let mut primary = Vec::new();
        for entry in &entries {
            let data = self.ok(&format!("{root}/{}", entry.location)).await;
            assert!(entry.location.contains(&sha(&data)), "{} is named by its checksum", entry.location);
            if entry.data_type == "primary" {
                primary = repodata::parse_primary(&repodata::decompress_gz(&data).unwrap()).unwrap();
            }
        }
        primary
    }
}

fn channel(name: &str, arches: &[&str], streams: &[&str]) -> ChannelConfig {
    let owned = |list: &[&str]| list.iter().map(|s| s.to_string()).collect();
    ChannelConfig {
        name: name.into(),
        arches: owned(arches),
        streams: owned(streams),
        signing_key_file: None,
        key_bits: 2048,
    }
}

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

fn rpm(name: &str, version: &str, arch: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    std::fs::write(&file, format!("{name} {version}\n")).unwrap();
    let package = rpm::PackageBuilder::new(name, version, "MIT", arch, "Demo & <test>")
        .release("1")
        .with_file(&file, rpm::FileOptions::new(format!("/usr/bin/{name}")))
        .unwrap()
        .requires(rpm::Dependency::greater_eq("glibc", "2.30"))
        .build()
        .unwrap();
    let mut out = Vec::new();
    package.write(&mut out).unwrap();
    out
}

#[tokio::test]
async fn health_answers() {
    let s = Server::start();
    for path in ["/healthz", "/health", "/api/v1/health"] {
        assert_eq!(s.json(path).await["version"], env!("CARGO_PKG_VERSION"), "{path}");
    }
}

#[tokio::test]
async fn an_empty_channel_is_a_valid_signed_repository() {
    let s = Server::start();
    assert!(s.repository("library", "x86_64").await.is_empty());
    assert!(s.repository("library", "aarch64").await.is_empty());
    assert_eq!(s.get("/channels/storm-rust/prod/x86_64/repodata/repomd.xml").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_upload_is_signed_recorded_and_published() {
    let s = Server::start();
    let sent = rpm("demo", "1.0", "x86_64");
    let (status, answer) = s.upload(&sent).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["package"]["source_commit"], COMMIT);
    assert_eq!(answer["package"]["upload_sha256"], sha(&sent));
    assert_eq!(answer["library"], json!({ "x86_64": 2 }));

    let primary = s.repository("library", "x86_64").await;
    assert_eq!(primary.len(), 1);
    assert_eq!(primary[0].summary, "Demo & <test>");
    assert!(s.repository("library", "aarch64").await.is_empty());

    let served = s.ok(&format!("/channels/storm-rust/library/x86_64/{}", primary[0].location_href)).await;
    assert_eq!(sha(&served), primary[0].sha256);
    assert_eq!(answer["package"]["sha256"], primary[0].sha256.as_str());
    assert_ne!(served, sent);
    let key = s.ok("/channels/storm-rust/RPM-GPG-KEY-storm-rust").await;
    let served = rpm::Package::parse(&mut served.as_slice()).unwrap();
    served
        .verify_signature(rpm::signature::pgp::Verifier::load_from_asc_bytes(&key).unwrap())
        .unwrap();

    // Again: nothing changes. Other bytes or another commit: refused.
    let (status, again) = s.upload(&sent).await;
    assert_eq!((status, &again["created"]), (StatusCode::OK, &json!(false)));
    assert_eq!(again["library"], json!({ "x86_64": 2 }));
    let (status, _) = s.upload_as(&s.uploader, &sent, &sha(&sent), &COMMIT.replace('0', "f")).await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn noarch_goes_to_every_architecture() {
    let s = Server::start();
    let (status, answer) = s.upload(&rpm("ktest-host", "0.6.0", "noarch")).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    let x = s.repository("library", "x86_64").await;
    let a = s.repository("library", "aarch64").await;
    assert_eq!((x.len(), a.len()), (1, 1));
    assert_eq!(x[0].sha256, a[0].sha256);
}

#[tokio::test]
async fn uploads_are_refused() {
    let s = Server::start();
    let good = rpm("demo", "1.0", "x86_64");
    let hash = sha(&good);
    assert_eq!(s.upload_as("nobody", &good, &hash, COMMIT).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(s.upload_as(&s.promoter, &good, &hash, COMMIT).await.0, StatusCode::FORBIDDEN);
    assert_eq!(s.upload_as(&s.uploader, &good, &sha(b"other"), COMMIT).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.upload_as(&s.uploader, &good, &hash, "main").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.upload(b"not an rpm").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.upload(&rpm("demo", "1.0", "s390x")).await.0, StatusCode::BAD_REQUEST);
    let mut damaged = good.clone();
    let last = damaged.len() - 1;
    damaged[last] ^= 1;
    assert_eq!(s.upload(&damaged).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.upload(&vec![0; (1 << 20) + 1]).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(s.repository("library", "x86_64").await.is_empty());
    let left = std::fs::read_dir(format!("{}/uploads", s.config.data_dir)).unwrap().count();
    assert_eq!(left, 0, "nothing of a refused upload stays");
}

#[tokio::test]
async fn a_version_goes_library_test_prod() {
    let s = Server::start();
    s.upload(&rpm("demo", "1.0", "x86_64")).await;
    // Not before Test has had it, and not without the right.
    assert_eq!(s.promote(json!({ "to": "prod" })).await.0, StatusCode::CONFLICT);
    assert_eq!(s.promote_as(&s.uploader, json!({ "to": "test" })).await.0, StatusCode::FORBIDDEN);
    assert_eq!(s.promote(json!({ "to": "library" })).await.0, StatusCode::BAD_REQUEST);

    let (status, moved) = s.promote(json!({ "to": "test" })).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!(moved.as_array().unwrap().len(), 2);
    s.promote(json!({ "to": "prod" })).await;
    let repomd = s.ok("/channels/storm-rust/prod/x86_64/repodata/repomd.xml").await;
    assert_eq!(repomd, s.ok("/channels/storm-rust/library/x86_64/repodata/repomd.xml").await);

    // A new upload moves Library alone.
    s.upload(&rpm("demo", "2.0", "x86_64")).await;
    assert_eq!(s.repository("library", "x86_64").await.len(), 2);
    assert_eq!(s.ok("/channels/storm-rust/prod/x86_64/repodata/repomd.xml").await, repomd);
    assert_eq!(s.get("/channels/storm-rust/prod/x86_64/Packages/d/demo-2.0-1.x86_64.rpm").await.0, StatusCode::NOT_FOUND);

    // Forward, then back out: the serial only rises.
    s.promote(json!({ "to": "test" })).await;
    let (_, forward) = s.promote(json!({ "to": "prod", "arch": "x86_64" })).await;
    assert_eq!((&forward[0]["version"], &forward[0]["serial"]), (&json!(3), &json!(2)));
    let (_, back) = s.promote(json!({ "to": "prod", "arch": "x86_64", "version": 2 })).await;
    assert_eq!((&back[0]["version"], &back[0]["serial"]), (&json!(2), &json!(3)));
    assert_eq!(s.repository("prod", "x86_64").await.len(), 1);
    let (status, _) = s.promote(json!({ "to": "prod", "arch": "x86_64", "version": 9 })).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (_, same) = s.promote(json!({ "to": "prod", "arch": "x86_64", "version": 2 })).await;
    assert_eq!((&same[0]["changed"], &same[0]["serial"]), (&json!(false), &json!(3)));
}

#[tokio::test]
async fn a_build_is_in_dev_at_once_and_in_stable_when_promoted() {
    let s = Server::start();
    assert!(s.repository_of("stormkernel", "dev", "x86_64").await.is_empty());
    let first = rpm("stormkernel-module-ahci", "1.0", "x86_64");
    let (status, answer) = s.upload_kernel(&first, "glennswest/stormkernel-ahci").await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(answer["package"]["source_repo"], "glennswest/stormkernel-ahci");
    assert_eq!(answer["package"]["upload_sha256"], sha(&first));
    let dev = s.repository_of("stormkernel", "dev", "x86_64").await;
    assert_eq!(dev.len(), 1);
    assert_eq!(s.get("/channels/stormkernel/stable/x86_64/repodata/repomd.xml").await.0, StatusCode::NOT_FOUND);

    let promote = |to: &str| json!({ "to": to }).to_string().into_bytes();
    let (status, _) = s.post(&s.kernel_uploader, "stormkernel/promote", promote("stable")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, moved) = s.post(&s.promoter, "stormkernel/promote", promote("stable")).await;
    assert_eq!(status, StatusCode::OK, "{moved}");
    assert_eq!((&moved[0]["environment"], &moved[0]["version"]), (&json!("stable"), &json!(2)));
    // Its streams are its own, and so are the other channel's.
    assert_eq!(s.post(&s.promoter, "stormkernel/promote", promote("dev")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.post(&s.promoter, "stormkernel/promote", promote("prod")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.promote(json!({ "to": "stable" })).await.0, StatusCode::NOT_FOUND);

    s.upload_kernel(&rpm("stormkernel-module-ahci", "1.1", "x86_64"), "glennswest/stormkernel").await;
    assert_eq!(s.repository_of("stormkernel", "dev", "x86_64").await.len(), 2);
    assert_eq!(s.repository_of("stormkernel", "stable", "x86_64").await.len(), 1);
    assert_eq!(s.get("/api/v1/channels/stormkernel/export/dev/x86_64").await.0, StatusCode::BAD_REQUEST);
    s.ok("/api/v1/channels/stormkernel/export/stable/x86_64").await;

    let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
    let dev = text(s.ok("/channels/stormkernel/dev.repo").await);
    assert!(dev.starts_with("[stormkernel-dev]\n"), "{dev}");
    assert!(dev.contains("/channels/stormkernel/dev/$basearch/\n"), "{dev}");
    assert!(dev.contains("gpgkey=http://star.example:8585/channels/stormkernel/RPM-GPG-KEY-stormkernel\n"), "{dev}");
    let stable = text(s.ok("/channels/stormkernel/stable.repo").await);
    assert!(stable.starts_with("[stormkernel]\n"), "{stable}");
    assert_eq!(s.json("/api/v1/channels/stormkernel").await["environments"], json!(["dev", "stable"]));

    // The APT half has the same streams.
    let apt = s.json("/api/v1/channels/stormkernel/deb").await;
    assert_eq!((&apt[0]["dev"]["version"], &apt[0]["stable"]), (&json!(1), &Value::Null));
    s.post(&s.promoter, "stormkernel/deb/promote", promote("stable")).await;
    let apt = s.json("/api/v1/channels/stormkernel/deb").await;
    assert_eq!(apt[0]["stable"]["version"], 1);
    s.ok("/apt/channels/stormkernel/stable/x86_64/dists/stormkernel/Release").await;
}

#[tokio::test]
async fn a_project_token_is_held_to_its_channel_and_sources() {
    let s = Server::start();
    let package = rpm("demo", "1.0", "x86_64");
    assert_eq!(s.upload_kernel(&package, "glennswest/sqlair").await.0, StatusCode::FORBIDDEN);
    assert_eq!(s.upload_as(&s.kernel_uploader, &package, &sha(&package), COMMIT).await.0, StatusCode::FORBIDDEN);
    assert!(s.repository_of("stormkernel", "dev", "x86_64").await.is_empty());
    let deb = format!("stormkernel/deb/packages?sha256={}&source_repo=glennswest/sqlair&source_commit={COMMIT}", sha(b"x"));
    assert_eq!(s.post(&s.kernel_uploader, &deb, b"x".to_vec()).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn the_first_stream_of_a_channel_cannot_change() {
    let mut s = Server::start();
    s.app = Router::new(); // closes the database
    let mut config = s.config.clone();
    config.channels[1].streams = vec!["edge".into(), "stable".into()];
    let error = format!("{:#}", stormstar::server::app(config).unwrap_err());
    assert!(error.contains("first stream"), "{error}");
}

/// `deploy/stormstar.toml` is what the image and the forge1 pod run with.
#[test]
fn the_shipped_configuration_opens_its_channels() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config::from_file(concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/stormstar.toml")).unwrap();
    config.data_dir = dir.path().to_str().unwrap().into();
    for c in &mut config.channels {
        c.key_bits = 2048;
    }
    for name in ["stormkernel", "stormdesk", "sqlair"] {
        let c = config.channels.iter().find(|c| c.name == name).unwrap();
        assert_eq!((c.arches.clone(), c.streams.clone()), (vec!["x86_64".to_string()], vec!["dev".to_string(), "stable".to_string()]));
    }
    let _app = stormstar::server::app(config).unwrap();
}

#[tokio::test]
async fn an_export_holds_the_signed_repository_and_its_provenance() {
    let s = Server::start();
    s.upload(&rpm("demo", "1.0", "aarch64")).await;
    assert_eq!(s.get("/api/v1/channels/storm-rust/export/library/aarch64").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(s.get("/api/v1/channels/storm-rust/export/prod/aarch64").await.0, StatusCode::NOT_FOUND);
    s.promote(json!({ "to": "test" })).await;
    s.promote(json!({ "to": "prod" })).await;

    let tar = s.ok("/api/v1/channels/storm-rust/export/prod/aarch64").await;
    let mut names = Vec::new();
    let mut files = std::collections::HashMap::new();
    for entry in tar::Archive::new(tar.as_slice()).entries().unwrap() {
        let mut entry = entry.unwrap();
        let name = entry.path().unwrap().to_str().unwrap().to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut entry, &mut data).unwrap();
        names.push(name.clone());
        files.insert(name, data);
    }
    assert_eq!(names[0], "storm-rust/aarch64/export.json");
    let text = |name: &str| String::from_utf8(files[&format!("storm-rust/aarch64/{name}")].clone()).unwrap();
    let manifest = text("export.json");
    let key = text("RPM-GPG-KEY-storm-rust");
    signing::verify_detached(&key, &text("export.json.asc"), manifest.as_bytes()).unwrap();

    let manifest: Value = serde_json::from_str(&manifest).unwrap();
    assert_eq!(manifest["format"], "stormstar-export/1");
    assert_eq!(manifest["serial"], 1);
    let listed = manifest["files"].as_array().unwrap();
    assert_eq!(listed.len() + 3, names.len(), "every file but the manifest, its signature and the key");
    for file in listed {
        let data = &files[&format!("storm-rust/aarch64/{}", file["path"].as_str().unwrap())];
        assert_eq!(file["sha256"], sha(data));
        assert_eq!(file["size"], data.len());
    }
    let package = &manifest["packages"][0];
    assert_eq!(package["source_commit"], COMMIT);
    assert_eq!(package["source_repo"], "glennswest/demo");
    assert_eq!(package["path"], "Packages/d/demo-1.0-1.aarch64.rpm");
}

#[tokio::test]
async fn the_repo_file_points_at_this_server() {
    let s = Server::start();
    let repo = String::from_utf8(s.ok("/channels/storm-rust/prod.repo").await).unwrap();
    assert!(repo.starts_with("[storm-rust]\n"), "{repo}");
    assert!(repo.contains("baseurl=http://star.example:8585/channels/storm-rust/prod/$basearch/\n"), "{repo}");
    assert!(repo.contains("gpgcheck=1\nrepo_gpgcheck=1\n"), "{repo}");
    let test = String::from_utf8(s.ok("/channels/storm-rust/test.repo").await).unwrap();
    assert!(test.starts_with("[storm-rust-test]\n"), "{test}");
    assert_eq!(s.get("/channels/storm-rust/dev.repo").await.0, StatusCode::NOT_FOUND);
    let bad = Request::get("/channels/storm-rust/prod.repo").header("host", "a b").body(Body::empty()).unwrap();
    assert_eq!(s.send(bad).await.0, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn the_open_api_cannot_touch_a_channel() {
    let s = Server::start();
    s.upload(&rpm("demo", "1.0", "x86_64")).await;
    let repos = s.json("/api/v1/repos").await;
    let views = s.json("/api/v1/content_views").await;
    let envs = s.json("/api/v1/environments").await;
    let id = |list: &Value, name: &str| {
        let found = list.as_array().unwrap().iter().find(|v| v["name"] == name).unwrap();
        found["id"].as_str().unwrap().to_string()
    };
    let repo = id(&repos, "storm-rust-x86_64");
    let view = id(&views, "storm-rust-x86_64");
    let env = id(&envs, "Prod");
    for (method, path) in [
        ("DELETE", format!("/api/v1/repos/{repo}")),
        ("POST", format!("/api/v1/repos/{repo}/sync")),
        ("POST", format!("/ui/repos/{repo}/delete")),
        ("POST", format!("/api/v1/content_views/{view}/publish")),
        ("POST", format!("/api/v1/content_views/{view}/promote")),
        ("DELETE", format!("/api/v1/environments/{env}")),
    ] {
        let request = Request::builder().method(method).uri(&path).body(Body::empty()).unwrap();
        assert_eq!(s.send(request).await.0, StatusCode::FORBIDDEN, "{method} {path}");
    }
    let escaped = format!("/api/v1/repos/%{:x}{}", repo.as_bytes()[0], &repo[1..]);
    let request = Request::delete(escaped).body(Body::empty()).unwrap();
    assert_eq!(s.send(request).await.0, StatusCode::BAD_REQUEST);
    // The unsigned live view of the older routes does not show it either.
    let live = "/pulp/repos/default/library/any/custom/storm-rust/storm-rust-x86_64/repodata/repomd.xml";
    assert_eq!(s.get(live).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.repository("library", "x86_64").await.len(), 1);
}

#[tokio::test]
async fn paths_stay_inside_a_version() {
    let s = Server::start();
    for path in ["../../../keys/storm-rust.asc", "%2e%2e/%2e%2e/%2e%2e/keys/storm-rust.asc", "repodata//repomd.xml", "repodata"] {
        let (status, _) = s.get(&format!("/channels/storm-rust/library/x86_64/{path}")).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_restart_keeps_the_key_and_the_channel() {
    let mut s = Server::start();
    s.upload(&rpm("demo", "1.0", "x86_64")).await;
    let key = s.ok("/channels/storm-rust/RPM-GPG-KEY-storm-rust").await;
    let before = s.json("/api/v1/channels/storm-rust").await;
    s.app = Router::new(); // closes the database
    s.app = stormstar::server::app(s.config.clone()).unwrap();
    assert_eq!(s.ok("/channels/storm-rust/RPM-GPG-KEY-storm-rust").await, key);
    assert_eq!(s.json("/api/v1/channels/storm-rust").await, before);
    assert_eq!(s.repository("library", "x86_64").await.len(), 1);

    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(format!("{}/keys/storm-rust.asc", s.config.data_dir)).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
}
