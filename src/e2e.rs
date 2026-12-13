//! End-to-end: a gateway assembled as `main` assembles it, with a fake Nostr
//! and a fake Blossom server standing in for the network. A manifest goes in
//! one end; a served site and the API describing it come out the other.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use futures_util::future::BoxFuture;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::analytics::tracker::EVENT_PATH;
use crate::analytics::{Analytics, AnalyticsConfig};
use crate::app::App;
use crate::errors::{Errors, ErrorsConfig};
use crate::auth::sign_nip98;
use crate::blobs::BlobStore;
use crate::db::Db;
use crate::deploy::{Deployer, DeployerDeps, Deployments};
use crate::link_previews::relays::EventSource;
use crate::link_previews::{LinkPreviews, LinkPreviewsConfig};
use crate::log::{LogLevel, Logger};
use crate::nostr::pool::Filter;
use crate::nostr::service::NostrSource;
use crate::nostr::Event;
use crate::nsite_address::NsiteAddress;
use crate::serve::{ServeCache, SiteServer, SiteServerDeps};
use crate::settings::Settings;

const ADMIN: &str = "0000000000000000000000000000000000000000000000000000000000000007";
const AUTHOR: &str = "0000000000000000000000000000000000000000000000000000000000000009";

/// Relays that hold exactly the manifests a test gives them.
struct FakeNostr {
    manifests: Mutex<Vec<Event>>,
    server: String,
}

impl NostrSource for FakeNostr {
    fn relays(&self) -> Vec<String> {
        vec!["wss://relay.invalid".into()]
    }

    fn fetch_manifest<'a>(&'a self, address: &'a NsiteAddress, _: &'a CancellationToken) -> BoxFuture<'a, Option<Event>> {
        Box::pin(async move {
            self.manifests
                .lock()
                .iter()
                .filter(|e| crate::manifest::manifest_address(e) == *address)
                .max_by_key(|e| e.created_at)
                .cloned()
        })
    }

    fn fetch_manifests<'a>(&'a self, sites: &'a [NsiteAddress], cancel: &'a CancellationToken) -> BoxFuture<'a, Vec<Event>> {
        Box::pin(async move {
            let mut found = Vec::new();
            for site in sites {
                found.extend(self.fetch_manifest(site, cancel).await);
            }
            found
        })
    }

    fn authors_relays<'a>(&'a self, _: &'a [String], _: &'a CancellationToken) -> BoxFuture<'a, HashMap<String, Vec<String>>> {
        Box::pin(async { HashMap::new() })
    }

    fn blob_sources<'a>(&'a self, _: &'a Event, _: &'a [String], _: &'a CancellationToken) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move { vec![self.server.clone()] })
    }

    fn subscribe(&self, _: Vec<Filter>, _: &[String], cancel: CancellationToken) -> mpsc::Receiver<Event> {
        let (tx, rx) = mpsc::channel(1);
        tokio::spawn(async move {
            cancel.cancelled().await;
            drop(tx);
        });
        rx
    }

    fn clear_caches(&self) {}
}

/// Relays for link previews, holding exactly the events a test gives them —
/// or, while `hang` is set, never answering at all.
#[derive(Default)]
struct FakeEvents {
    events: Mutex<Vec<Event>>,
    hang: std::sync::atomic::AtomicBool,
}

impl EventSource for FakeEvents {
    fn query(&self, filters: Vec<Filter>, _: Vec<String>) -> BoxFuture<'_, Vec<Event>> {
        Box::pin(async move {
            if self.hang.load(std::sync::atomic::Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.events.lock().iter().filter(|e| filters.iter().any(|f| f.matches(e))).cloned().collect()
        })
    }
}

/// A Blossom server on loopback, holding the given blobs.
async fn blossom(blobs: HashMap<String, Vec<u8>>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let blobs = Arc::new(blobs);
    let router = axum::Router::new().route(
        "/{sha}",
        axum::routing::get(move |axum::extract::Path(sha): axum::extract::Path<String>| {
            let blobs = blobs.clone();
            async move {
                match blobs.get(&sha) {
                    Some(bytes) => (StatusCode::OK, bytes.clone()),
                    None => (StatusCode::NOT_FOUND, Vec::new()),
                }
            }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    format!("http://{address}/")
}

struct Gateway {
    app: Arc<App>,
    db: Db,
    deployer: Deployer,
    analytics: Arc<Analytics>,
    errors: Arc<Errors>,
    link_previews: Arc<LinkPreviews>,
    events: Arc<FakeEvents>,
    _dir: tempfile::TempDir,
}

impl Gateway {
    /// Stop every runtime the gateway started. A test that ends without this
    /// leaves them running into a deleted directory, failing and restarting
    /// for as long as the test binary lives, which on a busy runner is enough
    /// to slow every test after it.
    async fn stop(&self) {
        self.deployer.stop().await;
        self.analytics.stop().await;
        self.errors.stop().await;
        self.link_previews.stop().await;
    }

    async fn request(&self, method: &str, host: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> (StatusCode, http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(path).header("host", host);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        let request = builder.body(body.map_or(Body::empty(), |b| Body::from(b.to_string()))).unwrap();
        let response = self.app.handle(request, crate::app::Via::Proxy([127, 0, 0, 1].into())).await;
        let (parts, body) = response.into_parts();
        (parts.status, parts.headers, body.collect().await.unwrap().to_bytes().to_vec())
    }

    /// A signed API call as the admin.
    async fn api(&self, method: &str, path: &str, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
        self.api_as(ADMIN, method, path, body).await
    }

    /// A signed API call as whoever holds `secret`.
    async fn api_as(&self, secret: &str, method: &str, path: &str, body: Option<serde_json::Value>) -> (StatusCode, serde_json::Value) {
        let raw = body.map(|b| b.to_string());
        let auth = sign_nip98(secret, method, &format!("https://panel.example.com{path}"), raw.as_deref().map(str::as_bytes), crate::util::now());
        let (status, _, bytes) = self.request(method, "panel.example.com", path, &[("authorization", &auth)], raw.as_deref()).await;
        (status, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }
}

async fn gateway(nostr: Arc<FakeNostr>) -> Gateway {
    let dir = tempfile::tempdir().unwrap();
    let log = Logger::new(LogLevel::Error);
    let db = Db::open(&dir.path().join("npanel.sqlite3"), None).unwrap();
    let settings = Settings::load(&db, None).unwrap();
    let blobs = BlobStore::allowing_private(&dir.path().join("blobs"));
    let serve_cache = Arc::new(ServeCache::new(db.clone()));
    let last_prune = crate::prune::LastPrune::default();

    let cache = serve_cache.clone();
    let deployer = Deployer::new(DeployerDeps {
        db: db.clone(),
        blobs: blobs.clone(),
        nostr,
        settings: settings.clone(),
        log,
        serving_changed: Arc::new(move || cache.clear()),
        retry_backoff: Some(Duration::from_millis(10)),
        last_prune: last_prune.clone(),
    });

    let analytics = Arc::new(Analytics::start(
        db.clone(),
        settings.clone(),
        log,
        AnalyticsConfig { data_dir: dir.path().to_path_buf(), download_geo: false },
    ));
    let errors = Arc::new(Errors::start(db.clone(), blobs.clone(), settings.clone(), log, ErrorsConfig { data_dir: dir.path().to_path_buf() }));
    let events = Arc::new(FakeEvents::default());
    let link_previews = Arc::new(LinkPreviews::start(
        settings.clone(),
        log,
        LinkPreviewsConfig { data_dir: dir.path().to_path_buf(), source: Some(events.clone()) },
    ));
    let scripts = Arc::new(crate::link_previews::script::Scripts::new(db.clone(), blobs.clone()));
    let site_csp = Arc::new(crate::site_csp::SiteCsp::new(db.clone(), blobs.clone(), log));
    let site = Arc::new(SiteServer::new(SiteServerDeps {
        db: db.clone(),
        blobs: blobs.clone(),
        site_csp: site_csp.clone(),
        serve_cache: serve_cache.clone(),
        analytics: analytics.clone(),
        errors: errors.clone(),
        link_previews: link_previews.clone(),
        scripts: scripts.clone(),
        log,
    }));
    let deployments: Arc<dyn Deployments> = Arc::new(deployer.clone());
    let tor = Arc::new(crate::tor::TorService::start(crate::tor::TorDeps {
        db: db.clone(),
        settings: settings.clone(),
        log,
        data_dir: dir.path().to_path_buf(),
        site: site.clone(),
        serve_cache: serve_cache.clone(),
        deployments: deployments.clone(),
    }));

    db.with(|conn| {
        conn.execute("INSERT INTO users (pubkey, role, added_by, created_at) VALUES (?, 'admin', NULL, 1)", [crate::nostr::event::public_key(ADMIN)])?;
        Ok(())
    })
    .unwrap();

    let tunnels = Arc::new(crate::tunnel::gateway::Tunnels::new(db.clone(), log).unwrap());
    let api = crate::api::router(Arc::new(crate::api::ApiDeps {
        db: db.clone(),
        settings: settings.clone(),
        deployments,
        analytics: analytics.clone(),
        errors: errors.clone(),
        dns: crate::dns::DnsTargets::new("panel.example.com".into(), settings.clone(), log),
        log,
        tor,
        tls: None,
        site_csp,
        previews: Arc::new(crate::site_preview::SitePreviews::new(blobs.clone())),
        link_previews: link_previews.clone(),
        scripts,
        serve_cache,
        last_prune,
        tunnels: tunnels.clone(),
        site_lookup: crate::site_location::SiteLookup::allowing_private(),
        dashboard_host: "panel.example.com".into(),
    }));
    let app = Arc::new(App {
        dashboard_host: "panel.example.com".into(),
        site,
        tunnels,
        dashboard: crate::dashboard::Dashboard::new(crate::dashboard::Source::disk(vec![dir.path().join("no-dashboard")]), "panel.example.com", log),
        api,
    });

    deployer.start().await;
    Gateway { app, db, deployer, analytics, errors, link_previews, events, _dir: dir }
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Wait for a condition the deploy runtime will bring about. Long enough for
/// a preview script's first process, which in a debug build on a system with
/// thousands of fonts takes seconds to read them.
async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..1200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what} never happened");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_published_site_is_deployed_built_and_served() {
    let page = format!(
        "<!doctype html><html><head><title>Docs</title><meta property=\"og:description\" content=\"About things.\"></head><body>{}</body></html>",
        "hello ".repeat(200)
    );
    let script = "console.log('hi');\n".repeat(100);
    let files: HashMap<String, Vec<u8>> =
        [(sha(page.as_bytes()), page.clone().into_bytes()), (sha(script.as_bytes()), script.clone().into_bytes())].into();
    let server = blossom(files).await;

    let manifest = Event::sign(
        AUTHOR,
        crate::util::now() - 60,
        15128,
        vec![
            vec!["path".into(), "/index.html".into(), sha(page.as_bytes())],
            vec!["path".into(), "/app.js".into(), sha(script.as_bytes())],
        ],
        "",
    );
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);

    // Before the host exists, the name is unknown.
    let (status, ..) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unauthenticated API calls are refused; the admin's are not.
    let (status, ..) = gw.request("GET", "panel.example.com", "/api/me", &[], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "Docs.Example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["host"]["hostname"], "docs.example.com");

    // A name that's taken is a conflict, whether added or renamed onto, and
    // a malformed body is the caller's mistake. The other host names a site
    // nobody published: one that built before it was deleted would leave its
    // generated files behind for pruning, and the storage figures below
    // would depend on which won the race.
    let (status, body) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "docs.example.com", "address": npub }))).await;
    assert_eq!((status, body["error"].as_str()), (StatusCode::CONFLICT, Some("docs.example.com is already configured.")));
    let unpublished = crate::nostr::nip19::npub_encode(&crate::nostr::event::public_key(ADMIN));
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "other.example.com", "address": unpublished }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, body) = gw.api("PATCH", "/api/hosts/other.example.com", Some(serde_json::json!({ "hostname": "DOCS.example.com" }))).await;
    assert_eq!((status, body["error"].as_str()), (StatusCode::CONFLICT, Some("docs.example.com is already configured.")));
    let (status, _) = gw.api("PATCH", "/api/hosts/other.example.com", Some(serde_json::json!({ "spa": "yes" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // The list comes whole, or a page at a time, searched by name.
    let names = |body: &serde_json::Value| body["hosts"].as_array().unwrap().iter().map(|h| h["hostname"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let (_, body) = gw.api("GET", "/api/hosts", None).await;
    assert_eq!((names(&body), body["total"].as_i64()), (vec!["docs.example.com".into(), "other.example.com".into()], Some(2)));
    let (_, body) = gw.api("GET", "/api/hosts?limit=1&offset=1", None).await;
    assert_eq!((names(&body), body["total"].as_i64()), (vec!["other.example.com".into()], Some(2)));
    let (_, body) = gw.api("GET", "/api/hosts?limit=10&q=%20OTHER%20", None).await;
    assert_eq!((names(&body), body["total"].as_i64()), (vec!["other.example.com".into()], Some(1)));
    let (_, body) = gw.api("GET", "/api/hosts?limit=10&q=%25", None).await;
    assert_eq!(body["total"].as_i64(), Some(0), "a % is looked for, not a wildcard");

    // A signed write works once. One that was refused can be sent again, since
    // it changed nothing.
    let signed = |body: &str| {
        let url = "https://panel.example.com/api/hosts/other.example.com";
        sign_nip98(ADMIN, "PATCH", url, Some(body.as_bytes()), crate::util::now())
    };
    let (refused, applied) = (signed(r#"{ "spa": "yes" }"#), signed(r#"{ "spa": true }"#));
    for expected in [StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST] {
        let (status, ..) = gw.request("PATCH", "panel.example.com", "/api/hosts/other.example.com", &[("authorization", &refused)], Some(r#"{ "spa": "yes" }"#)).await;
        assert_eq!(status, expected);
    }
    for expected in [StatusCode::OK, StatusCode::UNAUTHORIZED] {
        let (status, ..) = gw.request("PATCH", "panel.example.com", "/api/hosts/other.example.com", &[("authorization", &applied)], Some(r#"{ "spa": true }"#)).await;
        assert_eq!(status, expected, "the same signed write a second time is a replay");
    }

    let (status, _) = gw.api("DELETE", "/api/hosts/other.example.com", None).await;
    assert_eq!(status, StatusCode::OK);

    // The new host fetches the manifest, downloads, and builds.
    eventually("the site going live", async || gw.request("GET", "docs.example.com", "/", &[], None).await.0 == StatusCode::OK).await;

    let (status, headers, body) = gw.request("GET", "docs.example.com", "/", &[("accept-encoding", "gzip, br")], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-encoding"], "br");
    assert_eq!(headers["etag"], format!("\"{}-br\"", sha(page.as_bytes())));
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["cache-control"], "public, no-cache");
    assert_eq!(headers["vary"], "accept-encoding");
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(headers["link"], "<https://docs.example.com/>; rel=\"canonical\"");
    // The author lists no relays, so the gateway's are named.
    let naddr = crate::nsite_address::encode_naddr(&NsiteAddress { pubkey: manifest.pubkey.clone(), kind: 15128, identifier: String::new() }, &["wss://relay.invalid".into()]);
    assert_eq!(headers["nsite-location"], format!("nsite://{naddr}/"));
    // Which the dashboard can paste back to name the same site.
    let (status, found) = gw.api("GET", &format!("/api/address?address=nsite://{naddr}/"), None).await;
    assert_eq!(status, StatusCode::OK, "{found}");
    assert_eq!((found["address"]["pubkey"].as_str(), found["address"]["kind"].as_i64()), (Some(manifest.pubkey.as_str()), Some(15128)));
    assert_eq!(gw.api("GET", "/api/address?address=hello", None).await.0, StatusCode::BAD_REQUEST);
    assert!(!headers.contains_key("x-nsite-addr"));
    assert_eq!(headers["content-security-policy"], crate::site_csp::GATEWAY_CSP);
    let mut decoded = Vec::new();
    brotli::BrotliDecompress(&mut body.as_slice(), &mut decoded).unwrap();
    assert_eq!(decoded, page.as_bytes());

    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, ..) = gw.request("GET", "docs.example.com", "/", &[("accept-encoding", "br"), ("if-none-match", &etag)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    let (status, headers, body) = gw.request("GET", "docs.example.com", "/app.js?v=1", &[("range", "bytes=0-6")], None).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(headers["content-range"], format!("bytes 0-6/{}", script.len()));
    assert_eq!(headers["nsite-location"], format!("nsite://{naddr}/app.js?v=1"));
    assert_eq!(body, b"console");

    // Generated for the host, since the site published neither.
    let (_, _, robots) = gw.request("GET", "docs.example.com", "/robots.txt", &[], None).await;
    assert_eq!(String::from_utf8(robots).unwrap(), "User-agent: *\nAllow: /\n\nSitemap: https://docs.example.com/sitemap.xml\n");
    let (_, _, sitemap) = gw.request("GET", "docs.example.com", "/sitemap.xml", &[], None).await;
    assert!(String::from_utf8(sitemap).unwrap().contains("<loc>https://docs.example.com/</loc>"));

    let (status, ..) = gw.request("POST", "docs.example.com", "/", &[], Some("x")).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    let (status, headers, _) = gw.request("GET", "www.example.com", "/x?y=1", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "www of a subdomain is not redirected");
    assert!(headers.get("location").is_none());

    // The API describes what is served, preview included.
    let (status, body) = gw.api("GET", "/api/hosts/docs.example.com", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["host"]["active"]["event_id"], manifest.id);
    assert_eq!(body["host"]["active"]["status"], "ready");
    assert_eq!(body["host"]["preview"]["title"], "Docs");
    assert_eq!(body["host"]["preview"]["description"], "About things.");
    assert_eq!(body["host"]["csp_source"], "gateway");

    let (_, files) = gw.api("GET", "/api/hosts/docs.example.com/files", None).await;
    let sources: Vec<(String, String)> = files["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap().to_string(), f["source"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(
        sources,
        [("/app.js".into(), "site".into()), ("/index.html".into(), "site".into()), ("/robots.txt".into(), "generated".into()), ("/sitemap.xml".into(), "generated".into())]
    );

    // A version's size is its files'; what the site stores counts the
    // generated files and compressed copies too.
    let (_, versions) = gw.api("GET", "/api/hosts/docs.example.com/versions", None).await;
    assert_eq!(versions["versions"][0]["size"], page.len() + script.len());
    assert_eq!(versions["storage"]["versions"], 1);
    assert_eq!(versions["storage"]["blobs"], 4);
    assert!(versions["storage"]["bytes"].as_u64().unwrap() > (page.len() + script.len()) as u64);
    let (status, storage) = gw.api("GET", "/api/storage", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(storage, serde_json::json!({ "unreferenced": { "blobs": 0, "bytes": 0 }, "last_prune": null }));

    // NIP-05 names answer at once, and are the gateway's rather than the site's.
    let (status, _) = gw.api("PUT", "/api/hosts/docs.example.com/nip05/Bob", Some(serde_json::json!({ "pubkey": npub, "relays": ["wss://R.example.com/"] }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let (_, headers, body) = gw.request("GET", "docs.example.com", "/.well-known/nostr.json?name=bob", &[], None).await;
    assert_eq!(headers["cache-control"], "public, max-age=60");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        serde_json::json!({ "names": { "bob": manifest.pubkey }, "relays": { manifest.pubkey.clone(): ["wss://r.example.com"] } })
    );

    // Variables reach every page as window.ENV, from a script loaded before
    // anything the site wrote.
    let (status, body) = gw.api("PUT", "/api/hosts/docs.example.com/env/API_URL", Some(serde_json::json!({ "value": "https://api.example.com" }))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["variables"][0]["value"], "https://api.example.com");
    let (status, body) = gw.api("PUT", "/api/hosts/docs.example.com/env/2FAST", Some(serde_json::json!({ "value": "" }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    eventually("the variables going live", async || gw.request("GET", "docs.example.com", "/_npanel/env.js", &[], None).await.0 == StatusCode::OK).await;
    let (_, headers, script) = gw.request("GET", "docs.example.com", "/_npanel/env.js?v=anything", &[], None).await;
    assert_eq!(headers["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(headers["cache-control"], "public, max-age=0, stale-while-revalidate=31536000");
    let script = String::from_utf8(script).unwrap();
    assert!(script.contains("\nself.ENV = {\"API_URL\":\"https://api.example.com\"};\n"), "{script}");
    let (_, _, served) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    let tag = format!(r#"<script src="{}"></script>"#, crate::inject::versioned_src(crate::site_env::ENV_PATH, script.as_bytes()));
    assert_eq!(String::from_utf8(served).unwrap(), page.replacen("<head>", &format!("<head>{tag}"), 1));

    // Removing the last one puts the pages back as published.
    let (status, body) = gw.api("DELETE", "/api/hosts/docs.example.com/env/API_URL", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["variables"], serde_json::json!([]));
    eventually("the variables going away", async || gw.request("GET", "docs.example.com", "/_npanel/env.js", &[], None).await.0 == StatusCode::NOT_FOUND).await;
    let (_, _, served) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    assert_eq!(served, page.as_bytes());

    // A counting site's events arrive on its own origin, on the same listener
    // that serves it, and reach the analytics runtime.
    let (status, _) = gw.api("PATCH", "/api/hosts/docs.example.com", Some(serde_json::json!({ "analytics": true }))).await;
    assert_eq!(status, StatusCode::OK);
    let event = r#"{"n":"pageview","u":"https://docs.example.com/","d":"docs.example.com"}"#;
    eventually("the analytics runtime answering", async || {
        gw.request("POST", "docs.example.com", EVENT_PATH, &[], Some(event)).await.0 == StatusCode::ACCEPTED
    })
    .await;
    let (status, headers, _) = gw.request("OPTIONS", "docs.example.com", EVENT_PATH, &[("access-control-request-method", "POST")], None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(headers["access-control-allow-headers"], "content-type");
    let (status, visitors) = gw.api("GET", "/api/hosts/docs.example.com/stats/current-visitors", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(visitors, 1);

    // Disabling the host takes it off the air.
    let (status, _) = gw.api("PATCH", "/api/hosts/docs.example.com", Some(serde_json::json!({ "enabled": false }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, ..) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Every change was audited.
    let (_, audit) = gw.api("GET", "/api/audit-log", None).await;
    let actions: Vec<&str> = audit["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert_eq!(actions, ["host.update", "host.update", "env.delete", "env.set", "nip05.set", "host.delete", "host.update", "host.create", "host.create"]);

    gw.stop().await;
    drop(gw.db);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_blob_fails_the_deploy_and_says_why() {
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, vec![vec!["path".into(), "/index.html".into(), "e".repeat(64)]], "");
    let server = blossom(HashMap::new()).await;
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let (status, _) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "deploy_attempts": 1 }))).await;
    assert_eq!(status, StatusCode::OK);

    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "broken.example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CREATED);

    eventually("the deploy failing", async || {
        gw.api("GET", "/api/hosts/broken.example.com", None).await.1["host"]["latest"]["status"] == "failed"
    })
    .await;

    // Nothing ready means nothing to serve, and a 503 rather than a broken page.
    let (status, headers, _) = gw.request("GET", "broken.example.com", "/", &[], None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers["retry-after"], "30");

    // The resync at startup and the one adding the host asks for can overlap,
    // so the first run's verdict can land while the second is still logging.
    // Every run ends with one, so the log settles on it.
    let mut log = serde_json::Value::Null;
    eventually("the deploy log ending in its verdict", async || {
        log = gw.api("GET", &format!("/api/hosts/broken.example.com/versions/{}/log", manifest.id), None).await.1;
        log["entries"].as_array().and_then(|entries| entries.last()).is_some_and(|last| last["msg"] == "deploy_failed")
    })
    .await;
    let messages: Vec<&str> = log["entries"].as_array().unwrap().iter().map(|e| e["msg"].as_str().unwrap()).collect();
    assert!(messages.contains(&"blob_download_failed"), "{messages:?}");
    assert!(messages.contains(&"blob_unavailable"), "{messages:?}");
    assert_eq!(log["entries"][messages.iter().position(|m| *m == "blob_download_failed").unwrap()]["fields"]["status"], 404);

    gw.stop().await;
}

/// What the dashboard published as an nsite does: talks to the API from an
/// origin that isn't the dashboard's, signing for the API's own URL.
#[tokio::test(flavor = "multi_thread")]
async fn a_dashboard_on_another_origin_can_use_the_api() {
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![]), server: blossom(HashMap::new()).await });
    let gw = gateway(nostr).await;
    let origin = ("origin", "https://npanel.nsite.example");

    let (status, headers, body) = gw.request("GET", "panel.example.com", "/api/instance", &[origin], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["version"], env!("CARGO_PKG_VERSION"));

    let preflight = [origin, ("access-control-request-method", "GET"), ("access-control-request-headers", "authorization")];
    let (status, headers, _) = gw.request("OPTIONS", "panel.example.com", "/api/me", &preflight, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(headers["access-control-allow-origin"], "*");
    assert_eq!(headers["access-control-allow-headers"], "authorization");

    let auth = sign_nip98(ADMIN, "GET", "https://panel.example.com/api/me", None, crate::util::now());
    let (status, headers, _) = gw.request("GET", "panel.example.com", "/api/me", &[origin, ("authorization", &auth)], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["access-control-allow-origin"], "*");

    gw.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_deploy_is_retried_with_backoff_then_left_to_the_next_sync() {
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, vec![vec!["path".into(), "/index.html".into(), "f".repeat(64)]], "");
    let server = blossom(HashMap::new()).await;
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;

    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "flaky.example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CREATED);

    // Three attempts by default, the last of which gives up for now.
    eventually("the attempts running out", async || {
        gw.api("GET", "/api/hosts/flaky.example.com", None).await.1["host"]["latest"]["error"]
            .as_str()
            .is_some_and(|error| error.contains("Attempt 3 of 3. A later sync will try again."))
    })
    .await;

    // A resync that finds the version unfinished starts a fresh run of
    // attempts, and the one at startup can overlap the one adding the host
    // asks for, so how many runs there were is a matter of timing. Each run is
    // retried with backoff, and the last one gives up — once any run still
    // going has given up too.
    let mut log = serde_json::Value::Null;
    eventually("the deploy log ending in its verdict", async || {
        log = gw.api("GET", &format!("/api/hosts/flaky.example.com/versions/{}/log", manifest.id), None).await.1;
        log["entries"].as_array().and_then(|entries| entries.last()).is_some_and(|last| last["msg"] == "deploy_failed")
    })
    .await;
    let messages: Vec<&str> = log["entries"].as_array().unwrap().iter().map(|e| e["msg"].as_str().unwrap()).collect();
    assert!(messages.iter().filter(|m| **m == "deploy_retrying").count() >= 2, "{messages:?}");

    gw.stop().await;
}

/// Onion traffic never touches a socket: Tor hands npanel a stream, which is
/// served as the onion it arrived at and as nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_is_served_at_its_onion_and_only_there() {
    let page = "<!doctype html><html><head><title>Onion</title></head><body>hi</body></html>";
    let server = blossom([(sha(page.as_bytes()), page.as_bytes().to_vec())].into()).await;
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, vec![vec!["path".into(), "/index.html".into(), sha(page.as_bytes())]], "");
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "docs.example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CREATED);
    eventually("the site going live", async || gw.request("GET", "docs.example.com", "/", &[], None).await.0 == StatusCode::OK).await;

    // What the Tor runtime does when it mints an address.
    let key = crate::tor::OnionKey::generate();
    let (address, secret) = (key.address.clone(), key.secret_key.clone());
    let id: i64 = gw
        .db
        .with(move |conn| {
            let id = conn.query_row("SELECT id FROM hosts WHERE hostname = 'docs.example.com'", [], |r| r.get(0))?;
            conn.execute("INSERT INTO onion_services (host_id, address, secret_key, created_at) VALUES (?, ?, ?, 1)", rusqlite::params![id, address, secret])?;
            Ok(id)
        })
        .unwrap();
    gw.deployer.rebuild(vec![id]);

    let over_tor = async |arrived_at: &str, host: &str| -> String {
        let (mut client, stream) = tokio::io::duplex(64 * 1024);
        let connections = crate::server::Connections::new();
        tokio::spawn(crate::server::http1(
            connections.watcher(),
            stream,
            crate::tor::onion_handler(gw.app.site.clone(), arrived_at.to_string(), Logger::new(LogLevel::Error)),
        ));
        let request = format!("GET / HTTP/1.1\r\nhost: {host}\r\nconnection: close\r\n\r\n");
        tokio::io::AsyncWriteExt::write_all(&mut client, request.as_bytes()).await.unwrap();
        let mut response = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut client, &mut response).await.unwrap();
        response
    };

    eventually("the onion being served", async || over_tor(&key.address, &key.address).await.starts_with("HTTP/1.1 200")).await;
    let response = over_tor(&key.address, &format!("{}:80", key.address)).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with(page), "{response}");
    assert!(response.to_lowercase().contains("content-type: text/html"), "{response}");

    // A visitor writes the Host header, but can't make it name anything else.
    for host in ["panel.example.com", "docs.example.com", &crate::tor::OnionKey::generate().address] {
        let response = over_tor(&key.address, host).await;
        assert!(response.starts_with("HTTP/1.1 404"), "{host}: {response}");
    }

    gw.stop().await;
}

/// A site with link previews on that publishes a preview script gets
/// previews of its own design, with images it draws, from exactly the events
/// it asks for; everyone else, and every page it has nothing for, gets the
/// page as published.
#[tokio::test(flavor = "multi_thread")]
async fn a_sites_script_draws_its_previews() {
    let page = r#"<!doctype html><html><head><title>Ditto — Social</title><meta property="og:title" content="Ditto"></head><body><div id="root"></div></body></html>"#;
    let author = crate::nostr::event::public_key(AUTHOR);
    let npub = crate::nostr::nip19::npub_encode(&author);
    let routes = r#"["/:id(n(?:pub|ote)1[02-9ac-hj-np-z]+){/}?"]"#;
    let script = format!(
        r##"const background = (theme) => theme?.tags.find(([n, , role]) => n === "c" && role === "background")?.[1] ?? "#14161f";

export default {{
  routes: {routes},
  async preview(request, {{ nostr }}) {{
    if (new URL(request.url).pathname !== "/{npub}") return null;
    const [profile] = await nostr.query([{{ kinds: [0], authors: ["{author}"], limit: 1 }}]);
    if (!profile) return null;
    const [theme] = await nostr.query([{{ kinds: [16767], authors: ["{author}"], limit: 1 }}]);
    const name = JSON.parse(profile.content).name;
    const title = theme?.tags.find(([n]) => n === "title")?.[1] ?? "none";
    return {{
      title: `${{name}} on Ditto`,
      description: `Theme: ${{title}}`,
      body: `<article><p onclick="steal()">${{name}}</p></article>`,
      type: "profile",
      jsonLd: {{ "@type": "ProfilePage", name: `</script>${{name}}` }},
      image: draw(theme),
    }};
  }},
}};

async function draw(theme) {{
  const canvas = new OffscreenCanvas(1200, 630);
  const ctx = canvas.getContext("2d");
  ctx.fillStyle = background(theme);
  ctx.fillRect(0, 0, 1200, 630);
  return canvas.convertToBlob({{ type: "image/jpeg" }});
}}
"##
    );
    let files = [("/index.html", page.as_bytes().to_vec()), ("/.well-known/npanel/preview.js", script.clone().into_bytes())];
    let server = blossom(files.iter().map(|(_, bytes)| (sha(bytes), bytes.clone())).collect()).await;
    let tags = files.iter().map(|(path, bytes)| vec!["path".into(), path.to_string(), sha(bytes)]).collect();
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, tags, "");
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let host = serde_json::json!({ "hostname": "social.example.com", "address": npub, "spa": true, "link_previews": true });
    let (status, body) = gw.api("POST", "/api/hosts", Some(host)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["host"]["link_previews"], true);
    eventually("the site going live", async || gw.request("GET", "social.example.com", "/", &[], None).await.0 == StatusCode::OK).await;

    // The script is a file like any other, for anyone to read.
    let (status, _, body) = gw.request("GET", "social.example.com", "/.well-known/npanel/preview.js", &[], None).await;
    assert_eq!((status, body), (StatusCode::OK, script.into_bytes()));

    // The deploy log says the script loads.
    let log_path = format!("/api/hosts/social.example.com/versions/{}/log", manifest.id);
    eventually("the script being checked", async || {
        let (_, log) = gw.api("GET", &log_path, None).await;
        log["entries"].as_array().is_some_and(|entries| entries.iter().any(|e| e["msg"] == "preview_script_found"))
    })
    .await;
    // Until its runtime is up, every page goes out as published, crawler or not.
    eventually("link previews starting", async || gw.api("GET", "/api/link-previews", None).await.0 == StatusCode::OK).await;

    let theme = Event::sign(
        AUTHOR,
        crate::util::now() - 30,
        16767,
        vec![vec!["title".into(), "Midnight".into()], vec!["c".into(), "#000000".into(), "background".into()]],
        "",
    );
    let profile = Event::sign(AUTHOR, crate::util::now() - 30, 0, vec![], r#"{"name":"Author"}"#);
    gw.events.events.lock().extend([theme, profile]);
    let bot = ("user-agent", "Mozilla/5.0 (compatible; Googlebot/2.1; +http://www.google.com/bot.html)");
    let browser = ("user-agent", "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0");
    let varies = |headers: &http::HeaderMap| headers.get_all("vary").iter().any(|v| v == "user-agent");
    let path = format!("/{npub}");

    // A browser gets the app, told that crawlers get something else.
    let (status, headers, body) = gw.request("GET", "social.example.com", &path, &[browser], None).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, page.as_bytes()));
    assert!(varies(&headers));

    let (status, headers, body) = gw.request("GET", "social.example.com", &path, &[bot], None).await;
    let body = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::OK);
    assert!(varies(&headers));
    assert_eq!(headers["content-type"], "text/html; charset=utf-8");
    assert_eq!(headers["content-security-policy"], crate::site_csp::GATEWAY_CSP);
    if !body.contains("<title>Author on Ditto</title>") {
        // Which way the page came to be sent as published.
        let (_, previews) = gw.api("GET", "/api/link-previews", None).await;
        panic!("No preview: {previews}\n{body}");
    }
    assert!(body.contains(r#"<meta property="og:type" content="profile">"#), "{body}");
    assert!(body.contains(r#"<meta property="og:description" content="Theme: Midnight">"#), "{body}");
    assert!(body.contains(r#"<meta name="twitter:card" content="summary_large_image">"#), "{body}");
    assert!(body.contains(&format!(r#"<link rel="canonical" href="https://social.example.com{path}">"#)), "{body}");
    assert!(!body.contains(r#"<meta property="og:title" content="Ditto">"#), "{body}");
    // What the script writes is cleaned of anything that runs, and can't
    // close the element it's in.
    assert!(body.contains("<article><p>Author</p></article>") && !body.contains("steal()"), "{body}");
    assert!(body.contains("\\u003c/script\\u003eAuthor"), "{body}");
    let image = body.split(r#"<meta property="og:image" content=""#).nth(1).unwrap().split('"').next().unwrap();
    let image_path = image.strip_prefix("https://social.example.com").unwrap().to_string();
    assert!(image_path.starts_with(&format!("/_npanel/preview/{npub}?v=")), "{image}");

    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, ..) = gw.request("GET", "social.example.com", &path, &[bot, ("if-none-match", &etag)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);

    // The image is for anyone, and lasts as long as its version does.
    let (status, headers, jpeg) = gw.request("GET", "social.example.com", &image_path, &[], None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/jpeg");
    assert_eq!(headers["cache-control"], "public, max-age=604800, immutable");
    assert_eq!(imagesize::blob_size(&jpeg).unwrap(), imagesize::ImageSize { width: 1200, height: 630 });
    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, ..) = gw.request("GET", "social.example.com", &image_path, &[("if-none-match", &etag)], None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    // Asked for at no version, it's the current one, for now.
    let (status, headers, _) = gw.request("GET", "social.example.com", &format!("/_npanel/preview/{npub}"), &[bot], None).await;
    assert_eq!((status, headers["cache-control"].to_str().unwrap()), (StatusCode::OK, "public, max-age=300"));

    // A page the script's routes don't name is the page as published, for
    // anyone, and has no image.
    let (_, headers, body) = gw.request("GET", "social.example.com", "/about", &[bot], None).await;
    assert_eq!(body, page.as_bytes());
    assert!(!varies(&headers));
    assert_eq!(gw.request("GET", "social.example.com", "/_npanel/preview/about", &[], None).await.0, StatusCode::NOT_FOUND);

    // So is a page the script has nothing for, and it has no image.
    let note = format!("/{}", crate::nostr::nip19::note_encode(&"c".repeat(64)));
    let (status, headers, body) = gw.request("GET", "social.example.com", &note, &[bot], None).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, page.as_bytes()));
    assert!(varies(&headers));
    assert_eq!(gw.request("GET", "social.example.com", &format!("/_npanel/preview{note}"), &[], None).await.0, StatusCode::NOT_FOUND);

    let (status, previews) = gw.api("GET", "/api/link-previews", None).await;
    assert_eq!(status, StatusCode::OK, "{previews}");
    assert_eq!((previews["found"].as_i64(), previews["empty"].as_i64()), (Some(1), Some(1)), "{previews}");
    assert!(previews["bytes"].as_u64().unwrap() > 0);
    assert!(previews["stats"]["hits"].as_u64().unwrap() >= 1, "{previews}");

    // An admin can run a page's script again, by its URL.
    let renamed = Event::sign(AUTHOR, crate::util::now() - 20, 0, vec![], r#"{"name":"Renamed"}"#);
    gw.events.events.lock().push(renamed);
    let refresh = |url: &str| serde_json::json!({ "url": url });
    let (status, refreshed) = gw.api("POST", "/api/link-previews/refresh", Some(refresh(&format!("https://social.example.com{path}/")))).await;
    assert_eq!(status, StatusCode::OK, "{refreshed}");
    assert_eq!(refreshed["url"], format!("https://social.example.com{path}"));
    assert_eq!(refreshed["preview"]["title"], "Renamed on Ditto");
    let (_, _, body) = gw.request("GET", "social.example.com", &path, &[bot], None).await;
    assert!(String::from_utf8(body).unwrap().contains("<title>Renamed on Ditto</title>"));
    let (status, refreshed) = gw.api("POST", "/api/link-previews/refresh", Some(refresh(&format!("https://social.example.com{note}")))).await;
    assert_eq!((status, refreshed["preview"].is_null()), (StatusCode::OK, true), "{refreshed}");
    for (url, error) in [
        ("nonsense", "Paste the URL"),
        ("https://social.example.com/about", "routes"),
        (&format!("https://elsewhere.example.com{path}"), "No site"),
    ] {
        let (status, refused) = gw.api("POST", "/api/link-previews/refresh", Some(refresh(url))).await;
        assert!(status.is_client_error() && refused["error"].as_str().unwrap().contains(error), "{url}: {refused}");
    }

    let (status, cleared) = gw.api("DELETE", "/api/link-previews", None).await;
    assert_eq!((status, cleared["cleared"].as_u64()), (StatusCode::OK, Some(2)), "{cleared}");
    let (_, previews) = gw.api("GET", "/api/link-previews", None).await;
    assert_eq!((previews["found"].as_i64(), previews["empty"].as_i64()), (Some(0), Some(0)), "{previews}");

    // Relays that never answer cost a crawler a short wait and the page as
    // published, and a run past the limit costs it no wait at all.
    let (status, _) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "link_preview_concurrency": 1 }))).await;
    assert_eq!(status, StatusCode::OK);
    gw.events.hang.store(true, std::sync::atomic::Ordering::SeqCst);
    let (status, _, body) = gw.request("GET", "social.example.com", &path, &[bot], None).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, page.as_bytes()));
    let started = std::time::Instant::now();
    let other = format!("/{}", crate::nostr::nip19::note_encode(&"d".repeat(64)));
    let (status, _, body) = gw.request("GET", "social.example.com", &other, &[bot], None).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, page.as_bytes()));
    assert!(started.elapsed() < Duration::from_secs(1));
    let (_, previews) = gw.api("GET", "/api/link-previews", None).await;
    assert_eq!((previews["stats"]["timeouts"].as_u64(), previews["stats"]["busy"].as_u64()), (Some(1), Some(1)), "{previews}");
    gw.events.hang.store(false, std::sync::atomic::Ordering::SeqCst);

    // A site with previews off is the page as published, crawler or not, and
    // has no images.
    let (status, _) = gw.api("PATCH", "/api/hosts/social.example.com", Some(serde_json::json!({ "link_previews": false }))).await;
    assert_eq!(status, StatusCode::OK);
    let (_, headers, body) = gw.request("GET", "social.example.com", &path, &[bot], None).await;
    assert_eq!(body, page.as_bytes());
    assert!(!varies(&headers));
    assert_eq!(gw.request("GET", "social.example.com", &image_path, &[], None).await.0, StatusCode::NOT_FOUND);

    let (_, audit) = gw.api("GET", "/api/audit-log", None).await;
    let actions: Vec<&str> = audit["entries"].as_array().unwrap().iter().map(|e| e["action"].as_str().unwrap()).collect();
    assert!(actions.contains(&"link_preview.refresh") && actions.contains(&"link_preview.clear"), "{actions:?}");

    gw.stop().await;
}

/// A site's script isn't run, not even to check it, until staff turn link
/// previews on: it is the author's code.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_is_left_alone_with_previews_off() {
    let page = r#"<!doctype html><html><head><title>Docs</title></head><body></body></html>"#;
    let script = "export default { preview() { return null; } };";
    let files = [("/index.html", page.as_bytes().to_vec()), ("/.well-known/npanel/preview.js", script.as_bytes().to_vec())];
    let server = blossom(files.iter().map(|(_, bytes)| (sha(bytes), bytes.clone())).collect()).await;
    let tags = files.iter().map(|(path, bytes)| vec!["path".into(), path.to_string(), sha(bytes)]).collect();
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, tags, "");
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let host = serde_json::json!({ "hostname": "docs.example.com", "address": npub });
    assert_eq!(gw.api("POST", "/api/hosts", Some(host)).await.0, StatusCode::CREATED);

    let log_path = format!("/api/hosts/docs.example.com/versions/{}/log", manifest.id);
    let said = async |msg: &str| {
        let (_, log) = gw.api("GET", &log_path, None).await;
        log["entries"].as_array().is_some_and(|entries| entries.iter().any(|e| e["msg"] == msg))
    };
    eventually("the script being noticed", async || said("preview_script_unused").await).await;
    assert!(!said("preview_script_found").await);

    gw.stop().await;
}

/// A site without a script gets no previews, link previews on or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_site_without_a_script_has_no_previews() {
    let page = r#"<!doctype html><html><head><title>Docs</title></head><body></body></html>"#;
    let server = blossom([(sha(page.as_bytes()), page.as_bytes().to_vec())].into()).await;
    let manifest = Event::sign(AUTHOR, crate::util::now() - 60, 15128, vec![vec!["path".into(), "/index.html".into(), sha(page.as_bytes())]], "");
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let host = serde_json::json!({ "hostname": "docs.example.com", "address": npub, "spa": true, "link_previews": true });
    assert_eq!(gw.api("POST", "/api/hosts", Some(host)).await.0, StatusCode::CREATED);
    eventually("the site going live", async || gw.request("GET", "docs.example.com", "/", &[], None).await.0 == StatusCode::OK).await;

    let bot = ("user-agent", "Twitterbot/1.0");
    let (status, headers, body) = gw.request("GET", "docs.example.com", &format!("/{npub}"), &[bot], None).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, page.as_bytes()));
    assert!(!headers.get_all("vary").iter().any(|v| v == "user-agent"));
    eventually("link previews starting", async || gw.api("GET", "/api/link-previews", None).await.0 == StatusCode::OK).await;
    let (_, previews) = gw.api("GET", "/api/link-previews", None).await;
    assert_eq!(previews["stats"]["lookups"], 0, "{previews}");
    let (status, refused) = gw.api("POST", "/api/link-previews/refresh", Some(serde_json::json!({ "url": format!("https://docs.example.com/{npub}") }))).await;
    assert!(status.is_client_error() && refused["error"].as_str().unwrap().contains("preview.js"), "{refused}");

    gw.stop().await;
}

/// A reporting site's pages load the reporter, and what they throw reaches
/// the dashboard as an issue, mapped through the site's own source map.
#[tokio::test(flavor = "multi_thread")]
async fn a_reporting_site_reports_its_errors() {
    use crate::errors::reporter::{reporter_script, REPORTER_PATH, REPORT_PATH};
    use crate::errors::symbolicate::tests::{map, MINIFIED};

    let page = r#"<!doctype html><html><head><title>Docs</title><script src="/assets/app.js"></script></head><body></body></html>"#;
    let map = map();
    let blobs: HashMap<String, Vec<u8>> = [page.as_bytes(), MINIFIED.as_bytes(), map.as_bytes()].iter().map(|b| (sha(b), b.to_vec())).collect();
    let server = blossom(blobs).await;
    let manifest = Event::sign(
        AUTHOR,
        crate::util::now() - 60,
        15128,
        vec![
            vec!["path".into(), "/index.html".into(), sha(page.as_bytes())],
            vec!["path".into(), "/assets/app.js".into(), sha(MINIFIED.as_bytes())],
            vec!["path".into(), "/assets/app.js.map".into(), sha(map.as_bytes())],
        ],
        "",
    );
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let host = serde_json::json!({ "hostname": "docs.example.com", "address": npub, "errors": true });
    let (status, body) = gw.api("POST", "/api/hosts", Some(host)).await;
    assert_eq!((status, body["host"]["errors"].as_bool()), (StatusCode::CREATED, Some(true)));

    // The reporter loads first thing, before the site's own script.
    eventually("the reporter going live", async || gw.request("GET", "docs.example.com", REPORTER_PATH, &[], None).await.0 == StatusCode::OK).await;
    let (_, _, served) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    let src = crate::inject::versioned_src(REPORTER_PATH, reporter_script(&manifest.id).as_bytes());
    assert_eq!(String::from_utf8(served).unwrap(), page.replacen("<head>", &format!(r#"<head><script src="{src}"></script>"#), 1));

    // What the reporter sends for `r.user.name` throwing in the minified file.
    let event = serde_json::json!({
        "event_id": "a".repeat(32),
        "release": manifest.id,
        "request": { "url": "https://docs.example.com/" },
        "exception": { "values": [{
            "type": "TypeError",
            "value": "Cannot read properties of undefined (reading 'name')",
            "stacktrace": { "frames": [
                { "abs_path": "https://docs.example.com/assets/app.js", "lineno": 1, "colno": 34 },
                { "abs_path": "https://docs.example.com/assets/app.js", "function": "n", "lineno": 1, "colno": 22 },
            ] },
        }] },
    });
    let envelope = format!("{{}}\n{{\"type\":\"event\"}}\n{event}\n");
    eventually("the errors runtime answering", async || {
        gw.request("POST", "docs.example.com", REPORT_PATH, &[("user-agent", "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0")], Some(&envelope)).await.0
            == StatusCode::OK
    })
    .await;
    // A site that keeps no reports reads none, and says it took them.
    let (status, _, body) = gw.request("POST", "nobody.example.com", REPORT_PATH, &[], Some("not an envelope")).await;
    assert_eq!((status, body.as_slice()), (StatusCode::OK, &b"{}"[..]));
    // A Sentry SDK's DSN path reaches the same place.
    let (status, ..) = gw.request("POST", "docs.example.com", "/_npanel/api/1/envelope/", &[], Some(&envelope)).await;
    assert_eq!(status, StatusCode::OK);

    let (status, list) = gw.api("GET", "/api/hosts/docs.example.com/issues", None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let issue = &list["issues"][0];
    assert_eq!(issue["title"], "TypeError: Cannot read properties of undefined (reading 'name')");
    assert_eq!(issue["culprit"], "render (src/App.js)");
    assert_eq!((issue["events"].as_i64(), issue["visitors"].as_i64()), (Some(2), Some(2)));
    let id = issue["id"].as_i64().unwrap();

    let (_, one) = gw.api("GET", &format!("/api/hosts/docs.example.com/issues/{id}"), None).await;
    let latest = one["issue"]["latest_event"].as_i64().unwrap();
    let (status, event) = gw.api("GET", &format!("/api/hosts/docs.example.com/issues/{id}/events/{latest}"), None).await;
    assert_eq!(status, StatusCode::OK, "{event}");
    assert_eq!(event["event"]["report"]["exceptions"][0]["frames"][1]["mapped"]["lineno"], 2);

    let (status, resolved) = gw.api("PATCH", &format!("/api/hosts/docs.example.com/issues/{id}"), Some(serde_json::json!({ "status": "resolved" }))).await;
    assert_eq!((status, resolved["issue"]["status"].as_str()), (StatusCode::OK, Some("resolved")));
    let (_, summary) = gw.api("GET", "/api/errors/summary", None).await;
    assert_eq!(summary["docs.example.com"], serde_json::json!({ "unresolved": 0, "events_24h": 2 }));

    gw.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_counted_on_the_server_loads_no_tracker() {
    use crate::analytics::tracker::TRACKER_PATH;

    let page = "<!doctype html><html><head><title>Private</title></head><body>hi</body></html>";
    let script = "console.log('hi');";
    let server = blossom([page.as_bytes(), script.as_bytes()].iter().map(|b| (sha(b), b.to_vec())).collect()).await;
    let manifest = Event::sign(
        AUTHOR,
        crate::util::now() - 60,
        15128,
        vec![vec!["path".into(), "/index.html".into(), sha(page.as_bytes())], vec!["path".into(), "/app.js".into(), sha(script.as_bytes())]],
        "",
    );
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(vec![manifest.clone()]), server });
    let gw = gateway(nostr).await;
    let npub = crate::nostr::nip19::npub_encode(&manifest.pubkey);
    let host = serde_json::json!({ "hostname": "docs.example.com", "address": npub, "analytics": true, "analytics_script": false });
    let (status, body) = gw.api("POST", "/api/hosts", Some(host)).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!((body["host"]["analytics"].as_bool(), body["host"]["analytics_script"].as_bool()), (Some(true), Some(false)));

    // Pages go out as published, with nothing added.
    eventually("the site going live", async || gw.request("GET", "docs.example.com", "/", &[], None).await.0 == StatusCode::OK).await;
    let (_, _, served) = gw.request("GET", "docs.example.com", "/", &[], None).await;
    assert_eq!(served, page.as_bytes());
    assert_eq!(gw.request("GET", "docs.example.com", TRACKER_PATH, &[], None).await.0, StatusCode::NOT_FOUND);

    let firefox = "Mozilla/5.0 (X11; Linux x86_64; rv:130.0) Gecko/20100101 Firefox/130.0";
    let navigate = [("user-agent", firefox), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")];
    fn with<'a>(base: &[(&'a str, &'a str)], extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
        base.iter().chain(extra).copied().collect()
    }
    let pageviews = async || {
        let query = serde_json::json!({ "date_range": "day", "metrics": ["pageviews", "visitors"] });
        let (status, body) = gw.api("POST", "/api/hosts/docs.example.com/stats/query", Some(query)).await;
        (status == StatusCode::OK).then(|| body["results"][0]["metrics"].clone())
    };

    // None of these is someone opening a page: no navigation headers, a
    // prefetch, a frame, an asset, a HEAD, a bot.
    gw.request("GET", "docs.example.com", "/", &[("user-agent", firefox)], None).await;
    gw.request("GET", "docs.example.com", "/", &with(&navigate, &[("sec-purpose", "prefetch")]), None).await;
    gw.request("GET", "docs.example.com", "/", &[("user-agent", firefox), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "iframe")], None).await;
    gw.request("GET", "docs.example.com", "/app.js", &navigate, None).await;
    gw.request("HEAD", "docs.example.com", "/", &navigate, None).await;
    gw.request("GET", "docs.example.com", "/", &[("user-agent", "Googlebot/2.1"), ("sec-fetch-mode", "navigate"), ("sec-fetch-dest", "document")], None).await;
    // Nor is a tracker's event believed, on a site with no tracker.
    let event = r#"{"n":"pageview","u":"https://docs.example.com/","d":"docs.example.com"}"#;
    eventually("the analytics runtime answering", async || {
        let (status, headers, _) = gw.request("POST", "docs.example.com", EVENT_PATH, &[], Some(event)).await;
        status == StatusCode::ACCEPTED && headers["x-plausible-dropped"] == "1"
    })
    .await;

    // A page opened counts, and so does one revalidated.
    let (status, headers, _) = gw.request("GET", "docs.example.com", "/?utm_source=newsletter", &with(&navigate, &[("referer", "https://news.example.org/")]), None).await;
    assert_eq!(status, StatusCode::OK);
    let etag = headers["etag"].to_str().unwrap().to_string();
    let (status, ..) = gw.request("GET", "docs.example.com", "/", &with(&navigate, &[("if-none-match", &etag)]), None).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    eventually("both page loads counted", async || pageviews().await == Some(serde_json::json!([2, 1]))).await;

    // Turning the script back on puts the tracker in, and stops counting here.
    let (status, _) = gw.api("PATCH", "/api/hosts/docs.example.com", Some(serde_json::json!({ "analytics_script": true }))).await;
    assert_eq!(status, StatusCode::OK);
    eventually("the tracker going live", async || gw.request("GET", "docs.example.com", TRACKER_PATH, &[], None).await.0 == StatusCode::OK).await;
    gw.request("GET", "docs.example.com", "/", &navigate, None).await;
    let (status, headers, _) = gw.request("POST", "docs.example.com", EVENT_PATH, &[("user-agent", firefox)], Some(event)).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(headers.get("x-plausible-dropped").is_none());
    eventually("the tracker's pageview counted", async || pageviews().await == Some(serde_json::json!([3, 1]))).await;

    gw.stop().await;
}

/// The key of the agent in the tunnel test.
const SECRET_B: &str = "000000000000000000000000000000000000000000000000000000000000000b";

/// The size of the origin's `/big` download: more than a tunnel connection
/// would hold for a handful of visitors who stop reading it.
const BIG: usize = 64 * 1024 * 1024;

/// An origin on loopback for a tunnel to reach: `/hello` says what it was
/// sent, `/echo` sends its body back, `/big` sends `BIG` bytes, and `/ws`
/// echoes WebSocket messages.
async fn origin() -> std::net::SocketAddr {
    use futures_util::{SinkExt, StreamExt};
    use hyper_util::rt::TokioIo;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let service = hyper::service::service_fn(|mut request: Request<hyper::body::Incoming>| async move {
                let header = |name: &str| request.headers().get(name).and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
                let response = match request.uri().path() {
                    "/hello" => {
                        let said = format!("{} {} {} {}", header("host"), header("x-forwarded-host"), header("x-forwarded-proto"), request.method());
                        http::Response::new(Body::from(said))
                    }
                    "/address" => {
                        let names = ["x-forwarded-for", "x-real-ip", "forwarded", "true-client-ip", "cf-connecting-ip"];
                        http::Response::new(Body::from(names.map(header).join(" ")))
                    }
                    "/echo" => http::Response::new(Body::from(request.into_body().collect().await.unwrap().to_bytes())),
                    "/big" => {
                        let chunk = bytes::Bytes::from(vec![7u8; 64 * 1024]);
                        let chunks = futures_util::stream::iter((0..BIG / chunk.len()).map(move |_| Ok::<_, std::convert::Infallible>(chunk.clone())));
                        http::Response::new(Body::from_stream(chunks))
                    }
                    "/ws" => {
                        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(header("sec-websocket-key").as_bytes());
                        let upgrade = hyper::upgrade::on(&mut request);
                        tokio::spawn(async move {
                            let io = TokioIo::new(upgrade.await.unwrap());
                            let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(io, tokio_tungstenite::tungstenite::protocol::Role::Server, None).await;
                            while let Some(Ok(message)) = ws.next().await {
                                if message.is_text() {
                                    ws.send(message).await.unwrap();
                                }
                            }
                        });
                        http::Response::builder()
                            .status(StatusCode::SWITCHING_PROTOCOLS)
                            .header("connection", "upgrade")
                            .header("upgrade", "websocket")
                            .header("sec-websocket-accept", accept)
                            .body(Body::empty())
                            .unwrap()
                    }
                    _ => http::Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap(),
                };
                Ok::<_, std::convert::Infallible>(response)
            });
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service).with_upgrades());
        }
    });
    address
}

/// A gateway listening on loopback, an origin, and an agent for it holding
/// `connections` connections, not yet authorized.
struct Tunneled {
    gw: Gateway,
    /// Where the gateway listens, for visitors and the agent alike.
    address: std::net::SocketAddr,
    origin: std::net::SocketAddr,
    agent: Arc<crate::tunnel::agent::Agent>,
    shutdown: CancellationToken,
}

async fn tunneled(connections: usize) -> Tunneled {
    use crate::tunnel::agent::{Agent, Config};

    // The gateway, the agent and the origin share this process, where
    // `npanel serve` and `npanel tunnel` would each raise their own limit:
    // hundreds of WebSockets through all three are more descriptors than a
    // soft limit of 1024.
    crate::util::raise_open_file_limit().unwrap();
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(Vec::new()), server: String::new() });
    let gw = gateway(nostr).await;
    let listener = crate::server::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let address = listener.local_addr().unwrap();
    let shutdown = CancellationToken::new();
    let app = gw.app.clone();
    tokio::spawn(crate::server::serve(
        listener,
        move |request, remote| {
            let app = app.clone();
            async move { app.handle(request, crate::app::Via::Proxy(remote.ip())).await }
        },
        shutdown.clone(),
        Logger::new(LogLevel::Error),
    ));

    let origin = origin().await;
    let agent = Arc::new(
        Agent::new(Config {
            server: url::Url::parse(&format!("http://panel.example.com:{}", address.port())).unwrap(),
            secret: SECRET_B.into(),
            target: origin.to_string().parse().unwrap(),
            name: "laptop".into(),
            connections,
            resolve: Some(address),
            report: Arc::new(|_| {}),
        })
        .await
        .unwrap(),
    );
    Tunneled { gw, address, origin, agent, shutdown }
}

/// An agent authorized from the dashboard serves its hostname — requests,
/// bodies and WebSockets — until it is turned off or revoked, and never on a
/// name a site has.
#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_carries_requests_and_websockets_to_its_agent() {
    use futures_util::{SinkExt, StreamExt};

    let Tunneled { gw, address, origin, agent, shutdown } = tunneled(crate::tunnel::agent::DEFAULT_CONNECTIONS).await;
    let npub = crate::nostr::nip19::npub_encode(&crate::nostr::event::public_key(AUTHOR));
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "docs.example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CREATED);

    // The agent asks, and an admin finds it waiting under its code.
    let authorizing = tokio::spawn({
        let agent = agent.clone();
        async move { agent.authorize().await }
    });
    let mut code = String::new();
    eventually("the agent asking", async || {
        let (_, body) = gw.api("GET", "/api/tunnels", None).await;
        code = body["requests"][0]["code"].as_str().unwrap_or_default().to_string();
        !code.is_empty()
    })
    .await;
    let (status, body) = gw.api("GET", &format!("/api/tunnels/requests/{}", code.to_lowercase().replace('-', "")), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["request"]["name"], "laptop");
    assert_eq!(body["request"]["target"], format!("http://{origin}"));

    // Not on a site's name, nor the dashboard's.
    let approve = async |hostname: &str| gw.api("POST", &format!("/api/tunnels/requests/{code}"), Some(serde_json::json!({ "hostname": hostname }))).await;
    let (status, body) = approve("docs.example.com").await;
    assert_eq!((status, body["error"].as_str()), (StatusCode::CONFLICT, Some("docs.example.com is already configured.")));
    assert_eq!(approve("panel.example.com").await.0, StatusCode::CONFLICT);
    let (status, body) = approve("Dev.Example.com").await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(authorizing.await.unwrap().unwrap(), "dev.example.com");
    // Nor can a site take a tunnel's.
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "dev.example.com", "address": npub }))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = gw.api("PATCH", "/api/hosts/docs.example.com", Some(serde_json::json!({ "hostname": "dev.example.com" }))).await;
    assert_eq!(status, StatusCode::CONFLICT);

    let visitor = reqwest::Client::builder().no_proxy().resolve("dev.example.com", address).build().unwrap();
    let url = |path: &str| format!("http://dev.example.com:{}{path}", address.port());
    assert_eq!(visitor.get(url("/hello")).send().await.unwrap().status(), StatusCode::BAD_GATEWAY);

    let connected = async |count: usize| {
        let (_, body) = gw.api("GET", "/api/tunnels", None).await;
        body["tunnels"][0]["connections"].as_array().map(Vec::len) == Some(count)
    };
    // The server's limit holds an agent to fewer connections than it asks
    // for, and raising it lets the rest in.
    let limit = async |max: i64| gw.api("PUT", "/api/settings", Some(serde_json::json!({ "tunnel_max_connections": max }))).await.0;
    assert_eq!(limit(1).await, StatusCode::OK);
    let running = tokio::spawn(agent.clone().run());
    eventually("the agent connecting", async || connected(1).await).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(connected(1).await);
    assert_eq!(limit(100).await, StatusCode::OK);
    eventually("the agent's other connection", async || connected(2).await).await;

    let (status, body) = gw.api("GET", "/api/tunnels/dev.example.com", None).await;
    assert_eq!((status, body["tunnel"]["name"].as_str()), (StatusCode::OK, Some("laptop")));
    assert_eq!(body["tunnel"]["connections"].as_array().map(Vec::len), Some(2));
    assert_eq!(gw.api("GET", "/api/tunnels/nope.example.com", None).await.0, StatusCode::NOT_FOUND);

    let response = visitor.get(url("/hello")).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.text().await.unwrap(), "dev.example.com dev.example.com https GET");

    // The origin is told one address, the one npanel believes — here the
    // proxy's word, since this is a request through one — and nothing a
    // visitor wrote in a header of their own.
    let forged = [("x-real-ip", "127.0.0.1"), ("forwarded", "for=127.0.0.1"), ("true-client-ip", "127.0.0.1"), ("cf-connecting-ip", "127.0.0.1")];
    let mut request = visitor.get(url("/address")).header("x-forwarded-for", "198.51.100.7, 10.0.0.1");
    for (name, value) in forged {
        request = request.header(name, value);
    }
    assert_eq!(request.send().await.unwrap().text().await.unwrap(), "198.51.100.7 198.51.100.7 - - -");
    let mut request = visitor.get(url("/address"));
    for (name, value) in forged {
        request = request.header(name, value);
    }
    assert_eq!(request.send().await.unwrap().text().await.unwrap(), "- - - - -");

    // What the origin did wrong is the agent's to hear, not a visitor's.
    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    match tokio_tungstenite::client_async("ws://dev.example.com/hello", stream).await {
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            let body = String::from_utf8(response.into_body().unwrap_or_default()).unwrap();
            assert!(!body.contains(&origin.port().to_string()), "{body}");
        }
        other => panic!("a WebSocket the origin didn't accept: {other:?}"),
    }

    // A signature lets one connection in, and a copy of it none.
    let signed = crate::auth::sign_nip98(SECRET_B, "GET", "https://panel.example.com/api/tunnel/connect", None, crate::util::now());
    let (status, _, body) = gw.request("GET", "panel.example.com", "/api/tunnel/connect", &[("authorization", &signed)], None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{}", String::from_utf8_lossy(&body));
    let (status, _, body) = gw.request("GET", "panel.example.com", "/api/tunnel/connect", &[("authorization", &signed)], None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", String::from_utf8_lossy(&body));

    let large: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| (i % 253) as u8).collect();
    let response = visitor.post(url("/echo")).body(large.clone()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.bytes().await.unwrap() == large);

    let stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async("ws://dev.example.com/ws", stream).await.unwrap();
    for text in ["ping", "pong"] {
        ws.send(tokio_tungstenite::tungstenite::Message::text(text)).await.unwrap();
        assert_eq!(ws.next().await.unwrap().unwrap().into_text().unwrap().as_str(), text);
    }

    // Turned off, the name is nobody's and the connections are dropped.
    let (status, _) = gw.api("PATCH", "/api/tunnels/dev.example.com", Some(serde_json::json!({ "enabled": false }))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(visitor.get(url("/hello")).send().await.unwrap().status(), StatusCode::NOT_FOUND);
    assert!(connected(0).await);
    running.abort();

    // Revoked, the agent hears it has nowhere to go, and stops.
    let (status, _) = gw.api("PATCH", "/api/tunnels/dev.example.com", Some(serde_json::json!({ "enabled": true }))).await;
    assert_eq!(status, StatusCode::OK);
    let running = tokio::spawn(agent.clone().run());
    eventually("the agent connecting again", async || connected(2).await).await;
    let (status, _) = gw.api("DELETE", "/api/tunnels/dev.example.com", None).await;
    assert_eq!(status, StatusCode::OK);
    let stopped = tokio::time::timeout(Duration::from_secs(20), running).await.expect("the agent stopping").unwrap();
    assert!(stopped.unwrap_err().to_string().contains("removed"));

    shutdown.cancel();
    gw.stop().await;
}

/// Open WebSockets each hold a stream for as long as they're open, and a
/// tunnel holds many more of them than hyper's default of 200 per connection:
/// here, three hundred on one, with requests still answered beside them.
/// Visitors who stop reading a download, as a video player does once it has
/// buffered ahead, hold up only their own streams: a connection with a dozen
/// of them still answers everyone else straight away.
#[tokio::test(flavor = "multi_thread")]
async fn stalled_downloads_hold_up_no_one_else_on_a_tunnel_connection() {
    use tokio::io::AsyncWriteExt;

    let Tunneled { gw, address, agent, shutdown, .. } = tunneled(1).await;
    let authorizing = tokio::spawn({
        let agent = agent.clone();
        async move { agent.authorize().await }
    });
    let mut code = String::new();
    eventually("the agent asking", async || {
        let (_, body) = gw.api("GET", "/api/tunnels", None).await;
        code = body["requests"][0]["code"].as_str().unwrap_or_default().to_string();
        !code.is_empty()
    })
    .await;
    let (status, _) = gw.api("POST", &format!("/api/tunnels/requests/{code}"), Some(serde_json::json!({ "hostname": "dev.example.com" }))).await;
    assert_eq!(status, StatusCode::CREATED);
    authorizing.await.unwrap().unwrap();
    let running = tokio::spawn(agent.clone().run());
    eventually("the agent connecting", async || {
        let (_, body) = gw.api("GET", "/api/tunnels/dev.example.com", None).await;
        body["tunnel"]["connections"].as_array().map(Vec::len) == Some(1)
    })
    .await;

    // Small receive buffers, so what each stalled visitor leaves unread backs
    // up into the tunnel rather than into the kernel.
    let mut stalled = Vec::new();
    for _ in 0..12 {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let mut stream = socket.connect(address).await.unwrap();
        stream.write_all(b"GET /big HTTP/1.1\r\nHost: dev.example.com\r\n\r\n").await.unwrap();
        stalled.push(stream);
    }
    // Long enough for the downloads to fill whatever room they are given.
    tokio::time::sleep(Duration::from_secs(2)).await;

    let visitor = reqwest::Client::builder().no_proxy().resolve("dev.example.com", address).build().unwrap();
    let hello = visitor.get(format!("http://dev.example.com:{}/hello", address.port())).send();
    let response = tokio::time::timeout(Duration::from_secs(10), hello).await.expect("an answer while other downloads are stalled").unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let big = visitor.get(format!("http://dev.example.com:{}/big", address.port())).send();
    let body = tokio::time::timeout(Duration::from_secs(30), async { big.await.unwrap().bytes().await.unwrap() }).await.expect("a whole download while others are stalled");
    assert_eq!(body.len(), BIG);

    drop(stalled);
    running.abort();
    shutdown.cancel();
    gw.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tunnel_holds_hundreds_of_websockets_on_one_connection() {
    use futures_util::{SinkExt, StreamExt};

    let Tunneled { gw, address, agent, shutdown, .. } = tunneled(1).await;
    let authorizing = tokio::spawn({
        let agent = agent.clone();
        async move { agent.authorize().await }
    });
    let mut code = String::new();
    eventually("the agent asking", async || {
        let (_, body) = gw.api("GET", "/api/tunnels", None).await;
        code = body["requests"][0]["code"].as_str().unwrap_or_default().to_string();
        !code.is_empty()
    })
    .await;
    let (status, _) = gw.api("POST", &format!("/api/tunnels/requests/{code}"), Some(serde_json::json!({ "hostname": "dev.example.com" }))).await;
    assert_eq!(status, StatusCode::CREATED);
    authorizing.await.unwrap().unwrap();
    let running = tokio::spawn(agent.clone().run());
    eventually("the agent connecting", async || {
        let (_, body) = gw.api("GET", "/api/tunnels/dev.example.com", None).await;
        body["tunnel"]["connections"].as_array().map(Vec::len) == Some(1)
    })
    .await;

    let mut sockets = Vec::new();
    for _ in 0..300 {
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let (ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::client_async("ws://dev.example.com/ws", stream))
            .await
            .expect("a WebSocket opening in time")
            .unwrap();
        sockets.push(ws);
    }
    for (i, ws) in sockets.iter_mut().enumerate() {
        ws.send(tokio_tungstenite::tungstenite::Message::text(i.to_string())).await.unwrap();
    }
    for (i, ws) in sockets.iter_mut().enumerate() {
        assert_eq!(ws.next().await.unwrap().unwrap().into_text().unwrap().as_str(), i.to_string());
    }
    let visitor = reqwest::Client::builder().no_proxy().resolve("dev.example.com", address).build().unwrap();
    let response = visitor.get(format!("http://dev.example.com:{}/hello", address.port())).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    running.abort();
    shutdown.cancel();
    gw.stop().await;
}

/// shakespeare-deploy's public gateway, as a stranger meets it.
#[tokio::test(flavor = "multi_thread")]
async fn a_gateway_open_to_the_public() {
    const STRANGER: &str = "000000000000000000000000000000000000000000000000000000000000000b";
    const NEIGHBOUR: &str = "000000000000000000000000000000000000000000000000000000000000000c";
    let nostr = Arc::new(FakeNostr { manifests: Mutex::new(Vec::new()), server: blossom(HashMap::new()).await });
    let gw = gateway(nostr).await;
    let stranger = crate::nostr::event::public_key(STRANGER);
    let npub = |secret: &str| crate::nostr::nip19::npub_encode(&crate::nostr::event::public_key(secret));
    let site = |name: &str| serde_json::json!({ "hostname": name, "address": npub(STRANGER) });

    // Closed by default: a signature is not an account.
    let (status, _) = gw.api_as(STRANGER, "GET", "/api/me", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "public_registration": true }))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "not without domains to share: empty means any domain at all");
    assert!(body["error"].as_str().unwrap().contains("Allowed domains"));
    let (status, _) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "allowed_host_suffixes": ["shakespeare.wtf", "example.com"], "public_registration": true }))).await;
    assert_eq!(status, StatusCode::OK);

    // Open: the first signed request enrols them.
    let (status, me) = gw.api_as(STRANGER, "GET", "/api/me", None).await;
    assert_eq!((status, me["role"].as_str()), (StatusCode::OK, Some("public")));

    // One label under a shared domain, and nothing reserved.
    let (status, body) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(site("MySite.shakespeare.wtf"))).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    for (name, error) in [
        ("a.b.shakespeare.wtf", "one level deep"),
        ("www.shakespeare.wtf", "reserved"),
        ("shakespeare.wtf", "Choose a name under"),
        ("elsewhere.org", "outside the domains"),
    ] {
        let (status, body) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(site(name))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
        assert!(body["error"].as_str().unwrap().contains(error), "{name}: {body}");
    }
    let (status, _) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(serde_json::json!({ "hostname": "x.shakespeare.wtf", "address": npub(STRANGER), "analytics": true }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "analytics are the operator's to spend");
    let (status, _) = gw.api_as(STRANGER, "PATCH", "/api/hosts/mysite.shakespeare.wtf", Some(serde_json::json!({ "link_previews": true }))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, body) = gw.api_as(STRANGER, "PATCH", "/api/hosts/mysite.shakespeare.wtf", Some(serde_json::json!({ "spa": true, "hostname": "renamed.shakespeare.wtf" }))).await;
    assert_eq!((status, body["host"]["hostname"].as_str()), (StatusCode::OK, Some("renamed.shakespeare.wtf")));

    // Everything that isn't holding a site is closed to them, whether or
    // not its handler asks who is calling.
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "staff.example.com", "address": npub(ADMIN) }))).await;
    assert_eq!(status, StatusCode::CREATED);
    for (method, path) in [
        ("GET", "/api/dns"),
        ("GET", "/api/users"),
        ("GET", "/api/settings"),
        ("GET", "/api/status"),
        ("GET", "/api/storage"),
        ("GET", "/api/audit-log"),
        ("GET", "/api/tunnels"),
        ("GET", "/api/stats/sparklines"),
        ("GET", "/api/errors/summary"),
        ("GET", "/api/link-previews"),
        ("PUT", "/api/hosts/renamed.shakespeare.wtf/nip05/alice"),
        ("PUT", "/api/hosts/renamed.shakespeare.wtf/env/API_URL"),
        ("GET", "/api/hosts/renamed.shakespeare.wtf/env"),
        ("GET", "/api/hosts/renamed.shakespeare.wtf/grants"),
        ("GET", "/api/hosts/renamed.shakespeare.wtf/issues"),
        ("GET", "/api/hosts/renamed.shakespeare.wtf/stats/current-visitors"),
        ("GET", "/api/hosts/staff.example.com"),
    ] {
        let (status, _) = gw.api_as(STRANGER, method, path, Some(serde_json::json!({}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // Whether a name is free, for anyone; and whose, for whoever signs.
    let available = async |name: &str, secret: Option<&str>| {
        let path = format!("/api/hosts/{name}/available");
        let auth = secret.map(|secret| sign_nip98(secret, "GET", &format!("https://panel.example.com{path}"), None, crate::util::now()));
        let headers: Vec<(&str, &str)> = auth.iter().map(|a| ("authorization", a.as_str())).collect();
        let (_, _, body) = gw.request("GET", "panel.example.com", &path, &headers, None).await;
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    };
    assert_eq!(available("free.shakespeare.wtf", None).await["available"], true);
    assert_eq!(available("renamed.shakespeare.wtf", None).await["reason"], "taken");
    assert_eq!(available("renamed.shakespeare.wtf", Some(STRANGER)).await["reason"], "mine");
    assert_eq!(available("renamed.shakespeare.wtf", Some(NEIGHBOUR)).await["reason"], "taken");
    assert_eq!(available("www.shakespeare.wtf", None).await["reason"], "invalid");

    // A name carried over from the service this gateway replaced, served out
    // of the archive's key until its owner takes it back.
    let (status, _) = gw.api("POST", "/api/hosts", Some(serde_json::json!({ "hostname": "old.shakespeare.wtf", "address": npub(ADMIN) }))).await;
    assert_eq!(status, StatusCode::CREATED);
    gw.db
        .with(|conn| {
            conn.execute("INSERT INTO legacy_claims (hostname, owner_pubkey, source, created_at) VALUES ('old.shakespeare.wtf', ?, 'picohost', 1)", [&stranger])?;
            conn.execute("INSERT INTO legacy_claims (hostname, owner_pubkey, source, created_at) VALUES ('lost.shakespeare.wtf', ?, 'picohost', 1)", [&stranger])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(available("old.shakespeare.wtf", Some(STRANGER)).await["reason"], "waiting");
    assert_eq!(available("old.shakespeare.wtf", Some(NEIGHBOUR)).await["reason"], "taken");
    let (status, body) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(site("lost.shakespeare.wtf"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("held for you"));
    let (status, body) = gw.api_as(NEIGHBOUR, "POST", "/api/hosts", Some(site("lost.shakespeare.wtf"))).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body["error"].as_str().unwrap().contains("whoever published it before"));

    let (_, summary) = gw.api_as(STRANGER, "GET", "/api/claims?summary=1", None).await;
    assert_eq!((summary["waiting"].as_i64(), summary["taken"].as_i64()), (Some(2), Some(0)));
    let (_, list) = gw.api_as(STRANGER, "GET", "/api/claims", None).await;
    let claims = list["claims"].as_array().unwrap();
    assert_eq!(claims.iter().map(|c| c["hostname"].as_str().unwrap()).collect::<Vec<_>>(), ["lost.shakespeare.wtf", "old.shakespeare.wtf"]);
    assert_eq!((claims[0]["live"].as_bool(), claims[1]["live"].as_bool(), claims[1]["mine"].as_bool()), (Some(false), Some(true), Some(false)));
    let (_, theirs) = gw.api_as(NEIGHBOUR, "GET", "/api/claims", None).await;
    assert_eq!(theirs["claims"].as_array().map(Vec::len), Some(0), "only ever the caller's own");

    let claim = serde_json::json!({ "address": npub(STRANGER) });
    let (status, _) = gw.api_as(NEIGHBOUR, "POST", "/api/claims/old.shakespeare.wtf", Some(claim.clone())).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "somebody else's is answered as if there were none");
    let (status, body) = gw.api_as(STRANGER, "POST", "/api/claims/old.shakespeare.wtf", Some(claim.clone())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["host"]["address"], format!("15128:{stranger}:"));
    let (status, _) = gw.api_as(STRANGER, "PATCH", "/api/hosts/old.shakespeare.wtf", Some(serde_json::json!({ "spa": true }))).await;
    assert_eq!(status, StatusCode::OK, "claiming a name grants it");
    let (_, summary) = gw.api_as(STRANGER, "GET", "/api/claims?summary=1", None).await;
    assert_eq!((summary["waiting"].as_i64(), summary["taken"].as_i64()), (Some(1), Some(1)));

    let (status, _) = gw.api_as(STRANGER, "DELETE", "/api/claims/lost.shakespeare.wtf", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(available("lost.shakespeare.wtf", None).await["available"], true, "given up, it's anybody's");

    // A quota, which claimed names don't count against.
    let (status, _) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "public_host_quota": 1 }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(site("another.shakespeare.wtf"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().unwrap().contains("which is the limit"));
    let (status, _) = gw.api_as(STRANGER, "DELETE", "/api/hosts/renamed.shakespeare.wtf", None).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = gw.api_as(STRANGER, "POST", "/api/hosts", Some(site("another.shakespeare.wtf"))).await;
    assert_eq!(status, StatusCode::CREATED, "deleting one frees its place");

    // Closing registration again closes it to newcomers only.
    let (status, _) = gw.api("PUT", "/api/settings", Some(serde_json::json!({ "public_registration": false }))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = gw.api_as("000000000000000000000000000000000000000000000000000000000000000d", "GET", "/api/me", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = gw.api_as(STRANGER, "GET", "/api/me", None).await;
    assert_eq!(status, StatusCode::OK);

    gw.stop().await;
}
