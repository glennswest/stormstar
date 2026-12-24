//! A mirror of a small signed distribution: its base offline, the rest on
//! demand, and what is refused.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use futures::StreamExt;
use sha2::{Digest, Sha256};
use stormstar::config::{Config, MirrorConfig, MirrorRepo};
use stormstar::content::mirror::Mirrors;
use stormstar::content::signing::ChannelKey;
use stormstar::content::snapshot::{self, Member};
use stormstar::content::repodata;
use tower::ServiceExt;
use tower_http::services::ServeDir;

const COMPS: &str = r#"<comps>
  <group><id>core</id><name>Core</name><packagelist>
    <packagereq type="mandatory">base</packagereq>
    <packagereq type="optional">extra</packagereq>
  </packagelist></group>
  <environment><id>minimal</id><name>Minimal</name><grouplist><groupid>core</groupid></grouplist></environment>
</comps>"#;

fn sha(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// The distribution, as directories a web server serves.
struct Upstream {
    dir: tempfile::TempDir,
    key: ChannelKey,
    other_key: ChannelKey,
    server: Option<tokio::task::JoinHandle<()>>,
    port: u16,
    /// Every answer but a repomd.xml breaks off after this many bytes.
    cut: Arc<std::sync::atomic::AtomicUsize>,
    /// Path and `Range` of every request.
    log: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

impl Upstream {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let key = |name: &str| ChannelKey::load_or_generate(&dir.path().join(name), name, 2048).unwrap();
        let (key, other_key) = (key("fedora.asc"), key("other.asc"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // The first request for each package fails, as one in some hundred does.
        let asked = Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
        let flaky = axum::middleware::from_fn(move |request: Request<Body>, next: axum::middleware::Next| {
            let path = request.uri().path().to_string();
            let fails = path.ends_with(".rpm") && asked.lock().unwrap().insert(path);
            async move {
                if fails {
                    axum::response::IntoResponse::into_response(StatusCode::SERVICE_UNAVAILABLE)
                } else {
                    next.run(request).await
                }
            }
        });
        let cut = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (limit, requests) = (cut.clone(), log.clone());
        let breaks = axum::middleware::from_fn(move |request: Request<Body>, next: axum::middleware::Next| {
            let path = request.uri().path().to_string();
            let range = request.headers().get("range").map(|r| r.to_str().unwrap().to_string()).unwrap_or_default();
            let limit = limit.load(std::sync::atomic::Ordering::Relaxed);
            requests.lock().unwrap().push((path.clone(), range));
            async move {
                let (head, body) = next.run(request).await.into_parts();
                let mut data = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                if path.ends_with("repomd.xml") || data.len() <= limit {
                    return axum::response::Response::from_parts(head, Body::from(data));
                }
                data.truncate(limit);
                let broken = futures::stream::once(async move { Ok(data) }).chain(futures::stream::once(async {
                    // What was sent before has to be on its way.
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Err(std::io::Error::other("the connection broke"))
                }));
                axum::response::Response::from_parts(head, Body::from_stream(broken))
            }
        });
        let app = Router::new().fallback_service(ServeDir::new(dir.path().join("www"))).layer(flaky).layer(breaks);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { dir, key, other_key, server: Some(server), port, cut, log }
    }

    fn stop(&mut self) {
        self.server.take().unwrap().abort();
    }

    fn root(&self, repo: &str) -> PathBuf {
        self.dir.path().join("www").join(repo).join("x86_64")
    }

    /// Publish a repository of (name, version, requires), with zstd metadata
    /// as Fedora's is.
    fn publish(&self, repo: &str, packages: &[(&str, &str, &[&str])], signer: &ChannelKey) {
        let work = tempfile::tempdir().unwrap();
        let mut members = Vec::new();
        for (name, version, requires) in packages {
            let mut builder = rpm::PackageBuilder::new(name, version, "MIT", "noarch", "Demo").release("1");
            for r in *requires {
                builder = builder.requires(rpm::Dependency::any(*r));
            }
            let mut package = builder.build().unwrap();
            signer.sign_rpm(&mut package).unwrap();
            let source = work.path().join(format!("{name}-{version}.rpm"));
            package.write_file(&source).unwrap();
            let data = std::fs::read(&source).unwrap();
            members.push(Member {
                source,
                href: format!("Packages/{name}-{version}-1.noarch.rpm"),
                sha256: sha(&data),
                size: data.len() as u64,
                file_time: 0,
            });
        }
        let root = self.root(repo);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.parent().unwrap()).unwrap();
        snapshot::build(&root, &members, Some(COMPS), &self.key, 1).unwrap();
        // As Fedora: zstd, and no signature over the metadata.
        std::fs::remove_file(root.join("repodata/repomd.xml.asc")).unwrap();
        let path = root.join("repodata/repomd.xml");
        let mut repomd = std::fs::read_to_string(&path).unwrap();
        for entry in repodata::parse_repomd(&repomd).unwrap() {
            let Some(stem) = entry.location.strip_suffix(".gz") else { continue };
            let old = std::fs::read(root.join(&entry.location)).unwrap();
            let new = zstd::encode_all(repodata::decompress_gz(&old).unwrap().as_bytes(), 3).unwrap();
            let stem = stem.replace(&sha(&old), &sha(&new));
            std::fs::write(root.join(format!("{stem}.zst")), &new).unwrap();
            std::fs::remove_file(root.join(&entry.location)).unwrap();
            repomd = repomd
                .replace(&entry.location, &format!("{stem}.zst"))
                .replace(&sha(&old), &sha(&new))
                .replace(&format!("<size>{}</size>", old.len()), &format!("<size>{}</size>", new.len()));
        }
        std::fs::write(path, repomd).unwrap();
    }

    fn config(&self, data: &Path) -> Config {
        let repo = |name: &str| MirrorRepo {
            name: name.into(),
            url: format!("http://127.0.0.1:{}/{name}/$basearch/", self.port),
            more_urls: Vec::new(),
        };
        Config {
            data_dir: data.to_str().unwrap().into(),
            mirrors: vec![MirrorConfig {
                name: "demo".into(),
                arches: vec!["x86_64".into()],
                gpg_key: self.key.public_armored().into(),
                groups: vec!["minimal".into(), "absent".into()],
                packages: vec!["tool".into()],
                sync_hours: 6,
                max_gib: None,
                repos: vec![repo("release"), repo("updates")],
            }],
            ..Config::default()
        }
    }
}

async fn get(app: &Router, path: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::get(path).header("host", "star.example:8585").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    (status, axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap().to_vec())
}

fn open(config: &Config) -> (Router, Arc<Mirrors>) {
    stormstar::server::open(config.clone()).unwrap()
}

async fn sync(mirrors: &Mirrors) -> anyhow::Result<bool> {
    mirrors.get("demo").unwrap().sync("x86_64").await
}

/// Files under the data directory's mirror, packages and metadata.
fn held(data: &Path) -> usize {
    std::fs::read_dir(data.join("mirrors/demo/packages")).unwrap().map(|d| std::fs::read_dir(d.unwrap().path()).unwrap().count()).sum()
}

const RELEASE: [(&str, &str, &[&str]); 6] = [
    ("base", "1.0", &["mail"]),
    ("mail", "1.0", &[]),
    ("tool", "1.0", &["library"]),
    ("library", "1.0", &[]),
    ("extra", "1.0", &[]),
    ("rare", "1.0", &[]),
];

#[tokio::test]
async fn the_base_is_complete_and_the_rest_comes_on_demand() {
    let mut up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[("base", "1.1", &["mail"])], &up.key);
    let data = tempfile::tempdir().unwrap();
    let config = up.config(data.path());
    let (app, mirrors) = open(&config);

    let repomd = "/mirrors/demo/release/x86_64/repodata/repomd.xml";
    assert_eq!(get(&app, repomd).await.0, StatusCode::SERVICE_UNAVAILABLE);
    assert!(sync(&mirrors).await.unwrap());
    assert!(!sync(&mirrors).await.unwrap(), "nothing changed upstream");

    let (_, view) = get(&app, "/api/v1/mirrors").await;
    let view: serde_json::Value = serde_json::from_slice(&view).unwrap();
    let base = &view[0]["arches"][0]["base"];
    assert_eq!((&base["packages"], &base["unknown"]), (&serde_json::json!(5), &serde_json::json!(["@absent"])), "{view}");
    assert_eq!(held(data.path()), 5, "base twice, mail, tool and library");

    // The metadata is upstream's, byte for byte, every file of it.
    let (_, served) = get(&app, repomd).await;
    assert_eq!(served, std::fs::read(up.root("release").join("repodata/repomd.xml")).unwrap());
    for entry in repodata::parse_repomd(std::str::from_utf8(&served).unwrap()).unwrap() {
        let (status, file) = get(&app, &format!("/mirrors/demo/release/x86_64/{}", entry.location)).await;
        assert_eq!((status, sha(&file)), (StatusCode::OK, entry.checksum.unwrap()), "{}", entry.location);
    }

    let package = |repo: &str, file: &str| format!("/mirrors/demo/{repo}/x86_64/Packages/{file}-1.noarch.rpm");
    let (status, extra) = get(&app, &package("release", "extra-1.0")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&extra));
    assert_eq!(extra, std::fs::read(up.root("release").join("Packages/extra-1.0-1.noarch.rpm")).unwrap());
    assert_eq!(held(data.path()), 6);

    // Without upstream, and after a restart.
    up.stop();
    drop((app, mirrors));
    let (app, mirrors) = open(&config);
    assert!(sync(&mirrors).await.is_err());
    assert_eq!(get(&app, repomd).await.0, StatusCode::OK);
    for (repo, file) in [
        ("release", "base-1.0"), ("updates", "base-1.1"), ("release", "mail-1.0"),
        ("release", "tool-1.0"), ("release", "library-1.0"), ("release", "extra-1.0"),
    ] {
        assert_eq!(get(&app, &package(repo, file)).await.0, StatusCode::OK, "{file}");
    }
    let (status, answer) = get(&app, &package("release", "rare-1.0")).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{}", String::from_utf8_lossy(&answer));
    for path in ["Packages/none.rpm", "repodata/none.xml", "repodata/../../../state.json", "repodata/%2e%2e/x"] {
        assert_eq!(get(&app, &format!("/mirrors/demo/release/x86_64/{path}")).await.0, StatusCode::NOT_FOUND, "{path}");
    }

    let (_, repo) = get(&app, "/mirrors/demo.repo").await;
    let repo = String::from_utf8(repo).unwrap();
    assert!(repo.starts_with("[release]\n") && repo.contains("\n[updates]\n"), "{repo}");
    assert!(repo.contains("baseurl=http://star.example:8585/mirrors/demo/updates/$basearch/\n"), "{repo}");
    assert!(repo.contains("gpgcheck=1\n"), "{repo}");
    let (_, key) = get(&app, "/mirrors/demo/RPM-GPG-KEY-demo").await;
    assert_eq!(key, up.key.public_armored().as_bytes());
}

#[tokio::test]
async fn a_change_upstream_is_followed_and_what_is_held_stays() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[("base", "1.1", &["mail"]), ("rare", "1.1", &[])], &up.key);
    let data = tempfile::tempdir().unwrap();
    let (app, mirrors) = open(&up.config(data.path()));
    sync(&mirrors).await.unwrap();
    let updates = "/mirrors/demo/updates/x86_64";
    let (_, old) = get(&app, &format!("{updates}/repodata/repomd.xml")).await;
    let old_primary = repodata::parse_repomd(std::str::from_utf8(&old).unwrap()).unwrap()[0].location.clone();

    // base 1.2 now needs a package that is new to the base.
    up.publish("updates", &[("base", "1.2", &["rare"])], &up.key);
    assert!(sync(&mirrors).await.unwrap());
    let (_, new) = get(&app, &format!("{updates}/repodata/repomd.xml")).await;
    assert_ne!(old, new);
    assert_eq!(get(&app, &format!("{updates}/{old_primary}")).await.0, StatusCode::OK, "for a dnf that read the old one");
    let mut up = up;
    up.stop();
    for (path, status) in [
        ("updates/x86_64/Packages/base-1.2-1.noarch.rpm", StatusCode::OK),
        ("release/x86_64/Packages/rare-1.0-1.noarch.rpm", StatusCode::OK),
        ("updates/x86_64/Packages/base-1.1-1.noarch.rpm", StatusCode::OK),
        ("updates/x86_64/Packages/rare-1.1-1.noarch.rpm", StatusCode::BAD_GATEWAY),
    ] {
        assert_eq!(get(&app, &format!("/mirrors/demo/{path}")).await.0, status, "{path}");
    }
}

#[tokio::test]
async fn what_fedora_did_not_sign_is_refused() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[("extra", "1.1", &[])], &up.other_key);
    let data = tempfile::tempdir().unwrap();
    let (app, mirrors) = open(&up.config(data.path()));
    sync(&mirrors).await.unwrap();
    let before = held(data.path());

    // On demand: another key, though the metadata names just these bytes.
    let (status, answer) = get(&app, "/mirrors/demo/updates/x86_64/Packages/extra-1.1-1.noarch.rpm").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert!(String::from_utf8_lossy(&answer).contains("signature"), "{}", String::from_utf8_lossy(&answer));
    // And other bytes than the metadata's.
    let rare = up.root("release").join("Packages/rare-1.0-1.noarch.rpm");
    let mut changed = std::fs::read(&rare).unwrap();
    *changed.last_mut().unwrap() ^= 1;
    std::fs::remove_file(&rare).unwrap();
    std::fs::write(&rare, changed).unwrap();
    assert_eq!(get(&app, "/mirrors/demo/release/x86_64/Packages/rare-1.0-1.noarch.rpm").await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(held(data.path()), before, "nothing of them is kept");

    // In the base: what is served stays as it was.
    let repomd = "/mirrors/demo/updates/x86_64/repodata/repomd.xml";
    let served = get(&app, repomd).await;
    up.publish("updates", &[("base", "6.6", &[])], &up.other_key);
    let error = format!("{:#}", sync(&mirrors).await.unwrap_err());
    assert!(error.contains("base-6.6"), "{error}");
    assert_eq!(get(&app, repomd).await, served);
    let (_, view) = get(&app, "/api/v1/mirrors").await;
    assert!(String::from_utf8_lossy(&view).contains("base-6.6"), "the state says why");
}

#[tokio::test]
async fn a_full_mirror_says_so_and_a_plain_url_is_refused() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[], &up.key);
    let data = tempfile::tempdir().unwrap();
    let mut config = up.config(data.path());
    config.mirrors[0].max_gib = Some(0);
    let (app, mirrors) = open(&config);
    sync(&mirrors).await.unwrap();
    let get_package = |name: &str| format!("/mirrors/demo/release/x86_64/Packages/{name}-1.0-1.noarch.rpm");
    assert_eq!(get(&app, &get_package("tool")).await.0, StatusCode::OK, "the base is held whatever the limit");
    assert_eq!(get(&app, &get_package("rare")).await.0, StatusCode::INSUFFICIENT_STORAGE);

    drop((app, mirrors));
    config.mirrors[0].repos[0].url = "http://mirror.example/release/".into();
    let error = format!("{:#}", stormstar::server::open(config).err().unwrap());
    assert!(error.contains("not https"), "{error}");
}

#[tokio::test]
async fn a_broken_download_goes_on_where_it_broke() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[], &up.key);
    up.cut.store(200, std::sync::atomic::Ordering::Relaxed);
    let data = tempfile::tempdir().unwrap();
    let (app, mirrors) = open(&up.config(data.path()));
    sync(&mirrors).await.unwrap();
    let path = "release/x86_64/Packages/rare-1.0-1.noarch.rpm";
    let (status, rare) = get(&app, &format!("/mirrors/demo/{path}")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&rare));
    assert_eq!(rare, std::fs::read(up.root("release").join("Packages/rare-1.0-1.noarch.rpm")).unwrap());

    // The first request is refused as busy, the second is from the beginning.
    let log = up.log.lock().unwrap();
    let ranges: Vec<&str> = log.iter().filter(|(p, _)| p.ends_with(path)).map(|(_, r)| r.as_str()).collect();
    assert_eq!(ranges.len(), 1 + rare.len().div_ceil(200), "{ranges:?}");
    assert!(ranges.len() > 5, "more parts than tries without progress: {ranges:?}");
    assert_eq!(ranges[..4], ["", "", "bytes=200-", "bytes=400-"]);
}

#[tokio::test]
async fn metadata_that_arrived_is_kept_for_the_next_sync() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[], &up.key);
    let repomd = std::fs::read(up.root("release").join("repodata/repomd.xml")).unwrap();
    let files = repodata::parse_repomd(std::str::from_utf8(&repomd).unwrap()).unwrap();
    assert!(files.len() > 2);
    let last = up.root("release").join(&files.last().unwrap().location);
    let away = up.dir.path().join("away");
    std::fs::rename(&last, &away).unwrap();
    let data = tempfile::tempdir().unwrap();
    let (app, mirrors) = open(&up.config(data.path()));
    assert!(sync(&mirrors).await.is_err());

    // One that was damaged since is fetched again, whole.
    let partial = data.path().join(format!("mirrors/demo/x86_64/release/{}.part", sha(&repomd)));
    let damaged = partial.join(&files[1].location);
    let mut bytes = std::fs::read(&damaged).unwrap();
    bytes[0] ^= 1;
    std::fs::write(&damaged, bytes).unwrap();
    std::fs::rename(&away, &last).unwrap();
    sync(&mirrors).await.unwrap();
    let count = |location: &str| up.log.lock().unwrap().iter().filter(|(p, _)| p.ends_with(&format!("release/x86_64/{location}"))).count();
    assert_eq!(count(&files[0].location), 1, "it was here");
    assert_eq!(count(&files[1].location), 3, "once, from its end, and again");
    for file in &files {
        let (status, served) = get(&app, &format!("/mirrors/demo/release/x86_64/{}", file.location)).await;
        assert_eq!((status, &sha(&served)), (StatusCode::OK, file.checksum.as_ref().unwrap()), "{}", file.location);
    }
    assert!(!partial.exists());
}

#[tokio::test]
async fn another_source_is_asked_and_never_goes_back() {
    let up = Upstream::start().await;
    up.publish("release", &RELEASE, &up.key);
    up.publish("updates", &[], &up.key);
    let data = tempfile::tempdir().unwrap();
    let mut config = up.config(data.path());
    for repo in &mut config.mirrors[0].repos {
        repo.more_urls = vec![std::mem::replace(&mut repo.url, format!("http://127.0.0.1:{}/absent/", up.port))];
    }
    let (app, mirrors) = open(&config);
    assert!(sync(&mirrors).await.unwrap());
    let path = "/mirrors/demo/release/x86_64/Packages/rare-1.0-1.noarch.rpm";
    assert_eq!(get(&app, path).await.0, StatusCode::OK);

    let file = up.root("release").join("repodata/repomd.xml");
    let repomd = std::fs::read_to_string(&file).unwrap();
    assert!(repomd.contains("<revision>1</revision>"), "{repomd}");
    std::fs::write(&file, repomd.replace("<revision>1<", "<revision>0<")).unwrap();
    let error = format!("{:#}", sync(&mirrors).await.unwrap_err());
    assert!(error.contains("older"), "{error}");
    std::fs::write(&file, repomd.replace("<revision>1<", "<revision>2<")).unwrap();
    assert!(sync(&mirrors).await.unwrap());

    config.mirrors[0].repos[0].more_urls = vec!["http://mirror.example/release/".into()];
    drop((app, mirrors));
    assert!(stormstar::server::open(config).is_err(), "a second source without https");
}
