use ai_platform_gateway_foundation::{
    catalog_http::ReqwestCatalogHttp,
    model_catalog_sync::{
        CatalogHttp, CatalogHttpError, CatalogModels, CatalogRequest, CatalogUpsert,
        CatalogUpsertFuture,
    },
    provider_admin_api::{
        NativeProviderAdminCatalog, ProviderAdminApi, ProviderAdminAuthFuture,
        ProviderAdminCancellation, ProviderAdminChange, ProviderAdminEffects, ProviderAdminFuture,
        ProviderAdminIdentityResolver, ProviderAdminRequestContext, ProviderAdminUser,
        ProviderBodySchema, project_provider, router, validate_provider_body,
    },
    provider_http_policy::{
        OutboundUrlError, pinned_client_builder, resolve_outbound_target,
        validate_provider_base_url,
    },
    provider_probe_http::ReqwestProviderHttp,
    provider_service::{
        Bind, GoogleCredentialState, ProbeRequest, ProviderCipher, ProviderClock, ProviderDatabase,
        ProviderEnvironment, ProviderGoogleAuth, ProviderHttp, ProviderRow, ProviderService,
        ServiceError, ServiceFuture,
    },
    provider_templates::CatalogModelKwargs,
};
use ai_platform_service_primitives::dns_policy::{
    ConnectorDnsFuture, ConnectorDnsResolver, ConnectorHttpError,
};
use axum::{
    body::{Body, to_bytes},
    http::{HeaderMap, Method, Request, StatusCode},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::net::TcpListener;
use tower::ServiceExt;

struct MockDnsResolver {
    result: Result<Vec<IpAddr>, ConnectorHttpError>,
    calls: AtomicUsize,
}

impl MockDnsResolver {
    fn ok(ips: Vec<IpAddr>) -> Arc<Self> {
        Arc::new(Self {
            result: Ok(ips),
            calls: AtomicUsize::new(0),
        })
    }

    fn err(err: ConnectorHttpError) -> Arc<Self> {
        Arc::new(Self {
            result: Err(err),
            calls: AtomicUsize::new(0),
        })
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ConnectorDnsResolver for MockDnsResolver {
    fn resolve<'a>(&'a self, _hostname: &'a str, _port: u16) -> ConnectorDnsFuture<'a> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let result = self.result.clone();
        Box::pin(async move { result })
    }
}

#[test]
fn validate_provider_base_url_rejects_private_ips_userinfo_and_bad_schemes() {
    for valid in [
        "https://api.openai.com",
        "https://dashscope.aliyuncs.com/compatible-mode",
        "http://example.com:8080/v1",
        "https://93.184.216.34/v1",
    ] {
        assert!(
            validate_provider_base_url(valid).is_ok(),
            "expected valid URL: {valid}"
        );
    }

    for blocked in [
        "http://127.0.0.1:8080",
        "http://127.0.0.1",
        "http://[::1]:8080",
        "http://169.254.169.254/latest/meta-data",
        "http://10.0.0.1/v1",
        "http://172.16.0.1/v1",
        "http://192.168.1.1/v1",
        "http://100.64.0.1/v1",
        "http://[::ffff:127.0.0.1]:8080",
        "http://2130706433/v1",
    ] {
        assert_eq!(
            validate_provider_base_url(blocked),
            Err(OutboundUrlError::BlockedAddress),
            "expected BlockedAddress for {blocked}"
        );
    }

    for userinfo in [
        "https://user:secret@api.openai.com/v1",
        "https://user@api.openai.com/v1",
        "https://@api.openai.com/v1",
    ] {
        assert_eq!(
            validate_provider_base_url(userinfo),
            Err(OutboundUrlError::UserinfoNotAllowed),
            "expected UserinfoNotAllowed for {userinfo}"
        );
    }

    for invalid in [
        "ftp://api.openai.com/v1",
        "file:///etc/passwd",
        "javascript:alert(1)",
        "not-a-url",
        "http://",
    ] {
        assert_eq!(
            validate_provider_base_url(invalid),
            Err(OutboundUrlError::InvalidUrl),
            "expected InvalidUrl for {invalid}"
        );
    }
}

#[test]
fn validate_provider_body_rejects_non_public_base_url_across_all_write_schemas() {
    let schemas_and_bodies = [
        (
            ProviderBodySchema::Create,
            json!({
                "provider_id": "custom-1",
                "display_name": "Custom",
                "base_url": "http://127.0.0.1:8080"
            }),
        ),
        (
            ProviderBodySchema::Update,
            json!({
                "base_url": "http://169.254.169.254/latest/meta-data"
            }),
        ),
        (
            ProviderBodySchema::FromTemplate,
            json!({
                "template_id": "custom-openai-compatible",
                "provider_id": "custom-1",
                "display_name": "Custom",
                "base_url": "http://10.0.0.5:8000"
            }),
        ),
    ];

    for (schema, body) in schemas_and_bodies {
        let err = validate_provider_body(schema, &body)
            .err()
            .expect("expected 422 validation error");
        assert_eq!(err.status(), Some(422));
    }

    // Userinfo credentials must never be echoed back in 422 response bodies.
    let err = validate_provider_body(
        ProviderBodySchema::Update,
        &json!({"base_url": "https://alice:super-secret-password@api.openai.com/v1"}),
    )
    .err()
    .expect("expected 422 for userinfo");
    assert_eq!(err.status(), Some(422));
    let response_text = err.response_body(None).unwrap().to_string();
    assert!(!response_text.contains("super-secret-password"));

    // Public HTTPS URL, null, and empty string remain accepted by schema validation.
    assert!(
        validate_provider_body(
            ProviderBodySchema::Create,
            &json!({
                "provider_id": "openai-public",
                "display_name": "OpenAI Public",
                "base_url": "https://api.openai.com/v1"
            }),
        )
        .is_ok()
    );
    assert!(
        validate_provider_body(
            ProviderBodySchema::Update,
            &json!({"base_url": Value::Null}),
        )
        .is_ok()
    );
    assert!(
        validate_provider_body(
            ProviderBodySchema::FromTemplate,
            &json!({"template_id": "dashscope-cn", "base_url": ""}),
        )
        .is_ok()
    );

    // Read projection of a legacy stored row with a loopback base_url must not fail with 500.
    let projected = project_provider(&json!({
        "provider_id": "legacy-local",
        "tenant_id": "default",
        "display_name": "Legacy",
        "api_type": "openai",
        "base_url": "http://127.0.0.1:1/v1",
        "metadata": {},
        "is_enabled": true,
        "has_api_key": false,
        "allow_environment_credentials": false,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z"
    }));
    assert!(projected.is_ok());
}

#[tokio::test]
async fn resolve_outbound_target_fails_closed_on_mixed_answers_and_pins_public_addr() {
    let mixed = MockDnsResolver::ok(vec![
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
    ]);
    let err = resolve_outbound_target("https://mixed.example.com/v1/models", mixed.as_ref())
        .await
        .unwrap_err();
    assert_eq!(err, OutboundUrlError::BlockedAddress);
    assert_eq!(mixed.call_count(), 1);

    let empty = MockDnsResolver::ok(vec![]);
    assert_eq!(
        resolve_outbound_target("https://empty.example.com/v1/models", empty.as_ref())
            .await
            .unwrap_err(),
        OutboundUrlError::DnsUnavailable
    );

    let failing = MockDnsResolver::err(ConnectorHttpError::RejectedDestination);
    assert_eq!(
        resolve_outbound_target("https://fail.example.com/v1/models", failing.as_ref())
            .await
            .unwrap_err(),
        OutboundUrlError::DnsUnavailable
    );

    let public_v6 = IpAddr::V6(
        "2606:2800:220:1:248:1893:25c8:1946"
            .parse::<Ipv6Addr>()
            .unwrap(),
    );
    let public_v4 = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
    let resolver = MockDnsResolver::ok(vec![public_v6, public_v4]);
    let target =
        resolve_outbound_target("https://api.example.com:8443/v1/models", resolver.as_ref())
            .await
            .expect("public addresses should resolve and pin");
    assert_eq!(target.host, "api.example.com");
    assert_eq!(target.port, 8443);
    // Smallest IpAddr (IPv4 before IPv6) is deterministically pinned.
    assert_eq!(target.pinned_addrs, vec![SocketAddr::new(public_v4, 8443)]);
    assert_eq!(resolver.call_count(), 1);
    assert!(
        pinned_client_builder(&target, Duration::from_secs(5))
            .build()
            .is_ok()
    );
}

#[tokio::test]
async fn provider_and_catalog_transports_block_non_public_dns_answers_before_connect() {
    let blocked_ips: &[IpAddr] = &[
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)),
        IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1)),
        IpAddr::V6("::ffff:127.0.0.1".parse::<Ipv6Addr>().unwrap()),
    ];

    for &ip in blocked_ips {
        let resolver = MockDnsResolver::ok(vec![ip]);
        let probe_http = ReqwestProviderHttp::with_dns_resolver(resolver.clone());
        let probe_err = probe_http
            .send(ProbeRequest {
                method: "GET",
                url: "http://evil.example.test:8080/v1/models".into(),
                headers: vec![("Authorization".into(), "Bearer secret-key".into())],
                body: None,
                timeout_seconds: 5,
            })
            .await
            .err()
            .expect("probe should fail closed");
        assert_eq!(probe_err, ServiceError::Connect, "probe should block {ip}");

        let catalog_http = ReqwestCatalogHttp::with_dns_resolver(resolver.clone());
        let catalog_err = catalog_http
            .get(CatalogRequest {
                method: "GET",
                url: "http://evil.example.test:8080/v1/models".into(),
                params: vec![],
                headers: vec![("Authorization".into(), "Bearer secret-key".into())],
                timeout_seconds: 5,
            })
            .await
            .err()
            .expect("catalog should fail closed");
        assert_eq!(
            catalog_err,
            CatalogHttpError::Transport,
            "catalog should block {ip}"
        );
        assert_eq!(resolver.call_count(), 2);
    }

    // Mixed public + private DNS answers must fail closed on both transports.
    let mixed = MockDnsResolver::ok(vec![
        IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
    ]);
    assert_eq!(
        ReqwestProviderHttp::with_dns_resolver(mixed.clone())
            .send(ProbeRequest {
                method: "GET",
                url: "https://rebind.example.test/v1/models".into(),
                headers: vec![],
                body: None,
                timeout_seconds: 5,
            })
            .await
            .err()
            .expect("probe should reject mixed DNS"),
        ServiceError::Connect
    );
    assert_eq!(
        ReqwestCatalogHttp::with_dns_resolver(mixed)
            .get(CatalogRequest {
                method: "GET",
                url: "https://rebind.example.test/v1/models".into(),
                params: vec![],
                headers: vec![],
                timeout_seconds: 5,
            })
            .await
            .err()
            .expect("catalog should reject mixed DNS"),
        CatalogHttpError::Transport
    );
}

// --- In-process provider_admin_api::router canary verification ---

struct InMemoryProviderDb {
    rows: Mutex<HashMap<(String, String), ProviderRow>>,
}

impl InMemoryProviderDb {
    fn new() -> Self {
        Self {
            rows: Mutex::new(HashMap::new()),
        }
    }

    fn insert_raw(&self, tenant: &str, provider_id: &str, base_url: &str) {
        let now = "2026-01-01T00:00:00Z";
        let mut row = Map::new();
        row.insert("provider_id".into(), json!(provider_id));
        row.insert("tenant_id".into(), json!(tenant));
        row.insert("display_name".into(), json!("Loopback Probe Check"));
        row.insert("api_type".into(), json!("openai"));
        row.insert("base_url".into(), json!(base_url));
        row.insert("api_key_encrypted".into(), json!("enc:test-api-key"));
        row.insert("metadata".into(), json!({}));
        row.insert("is_enabled".into(), json!(true));
        row.insert("created_at".into(), json!(now));
        row.insert("updated_at".into(), json!(now));
        self.rows
            .lock()
            .unwrap()
            .insert((tenant.into(), provider_id.into()), row);
    }
}

impl ProviderDatabase for InMemoryProviderDb {
    fn fetch<'a>(&'a self, sql: &'a str, params: Vec<Bind>) -> ServiceFuture<'a, Vec<ProviderRow>> {
        let result = {
            let rows = self.rows.lock().unwrap();
            let text = |idx: usize| match params.get(idx) {
                Some(Bind::Text(s)) => s.clone(),
                _ => String::new(),
            };
            if sql.contains("WHERE tenant_id = $1 AND provider_id = $2") {
                let key = (text(0), text(1));
                rows.get(&key).cloned().into_iter().collect()
            } else {
                let tenant = text(0);
                rows.iter()
                    .filter(|((t, _), _)| t == &tenant)
                    .map(|(_, row)| row.clone())
                    .collect()
            }
        };
        Box::pin(async move { Ok(result) })
    }

    fn fetchrow<'a>(
        &'a self,
        sql: &'a str,
        params: Vec<Bind>,
    ) -> ServiceFuture<'a, Option<ProviderRow>> {
        Box::pin(async move { Ok(self.fetch(sql, params).await?.into_iter().next()) })
    }

    fn execute<'a>(&'a self, _sql: &'a str, _params: Vec<Bind>) -> ServiceFuture<'a, String> {
        Box::pin(async move { Ok("DELETE 1".into()) })
    }
}

struct PlainTestCipher;
impl ProviderCipher for PlainTestCipher {
    fn encrypt(&self, plaintext: &str, _key: &str) -> Result<String, ServiceError> {
        Ok(format!("enc:{plaintext}"))
    }
    fn decrypt(&self, ciphertext: &str, _key: &str) -> Result<String, ServiceError> {
        ciphertext
            .strip_prefix("enc:")
            .map(str::to_owned)
            .ok_or(ServiceError::Cipher)
    }
}

struct NoopGoogleAuth;
impl ProviderGoogleAuth for NoopGoogleAuth {
    fn acquire<'a>(
        &'a self,
        _account: Option<Value>,
        _scopes: &'a [&'a str],
    ) -> ServiceFuture<'a, GoogleCredentialState> {
        Box::pin(async move { Err(ServiceError::GoogleAuth) })
    }
    fn refresh<'a>(&'a self, _credentials: GoogleCredentialState) -> ServiceFuture<'a, String> {
        Box::pin(async move { Err(ServiceError::GoogleAuth) })
    }
}

struct EmptyEnv;
impl ProviderEnvironment for EmptyEnv {
    fn get(&self, _name: &str) -> Option<String> {
        None
    }
}

struct FixedClock;
impl ProviderClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }
}

struct NoopCatalogModels;
impl CatalogModels for NoopCatalogModels {
    fn upsert_model_from_catalog<'a>(
        &'a self,
        _tenant: &'a str,
        provider: &'a str,
        kwargs: CatalogModelKwargs,
    ) -> CatalogUpsertFuture<'a> {
        Box::pin(async move {
            let model = json!({
                "model_id": kwargs.model_id,
                "provider_id": provider,
                "display_name": kwargs.display_name,
                "is_enabled": true
            })
            .as_object()
            .unwrap()
            .clone();
            Ok(CatalogUpsert {
                status: "created".into(),
                model,
                capability_changed: false,
            })
        })
    }
}

struct AdminIdentity;
impl ProviderAdminIdentityResolver for AdminIdentity {
    fn resolve<'a>(
        &'a self,
        _headers: &'a HeaderMap,
        _path: &'a str,
    ) -> ProviderAdminAuthFuture<'a> {
        Box::pin(async move {
            Ok(ProviderAdminUser::from_resolved_identity(
                "admin-user".into(),
                "tenant-a".into(),
                vec!["admin".into()],
                true,
            ))
        })
    }
}

struct NoopEffects;
impl ProviderAdminEffects for NoopEffects {
    fn invalidate(&self, _tenant: &str, _provider: &str) {}
    fn begin_probe(&self, _tenant: &str, _provider: &str) -> Option<String> {
        None
    }
    fn record_probe(
        &self,
        _tenant: &str,
        _provider: &str,
        _result: &Value,
        _probe_id: Option<&str>,
    ) {
    }
    fn audit<'a>(
        &'a self,
        _context: &'a ProviderAdminRequestContext,
        _user: &'a ProviderAdminUser,
        _change: ProviderAdminChange,
    ) -> ProviderAdminFuture<'a, ()> {
        Box::pin(async move { Ok(()) })
    }
    fn publish<'a>(
        &'a self,
        _context: &'a ProviderAdminRequestContext,
        _tenant: &'a str,
        _model: &'a str,
        _provider: &'a str,
    ) -> ProviderAdminFuture<'a, ()> {
        Box::pin(async move { Ok(()) })
    }
}

struct NoopCancel;
impl ProviderAdminCancellation for NoopCancel {
    fn cancelled<'a>(&'a self) -> Pin<Box<dyn std::future::Future<Output = Response> + Send + 'a>> {
        Box::pin(async move { StatusCode::REQUEST_TIMEOUT.into_response() })
    }
}

#[tokio::test]
async fn provider_admin_router_blocks_loopback_canary_on_write_test_and_sync() {
    // Spawn a local 127.0.0.1:0 HTTP canary server that counts incoming hits.
    let canary_hits = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let canary_port = listener.local_addr().unwrap().port();
    let hits_clone = canary_hits.clone();
    let canary_task = tokio::spawn(async move {
        let app = axum::Router::new().fallback(move || {
            let hits = hits_clone.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({
                    "data": [{"id": "loopback-canary-model"}]
                }))
            }
        });
        axum::serve(listener, app).await.ok();
    });

    let canary_url = format!("http://127.0.0.1:{canary_port}");
    let db = Arc::new(InMemoryProviderDb::new());
    // Pre-seed a stored provider pointing at the loopback canary to verify transport-level defense too.
    db.insert_raw("tenant-a", "loopback-probe-check", &canary_url);

    struct SharedDb(Arc<InMemoryProviderDb>);
    impl ProviderDatabase for SharedDb {
        fn fetch<'a>(
            &'a self,
            sql: &'a str,
            params: Vec<Bind>,
        ) -> ServiceFuture<'a, Vec<ProviderRow>> {
            self.0.fetch(sql, params)
        }
        fn fetchrow<'a>(
            &'a self,
            sql: &'a str,
            params: Vec<Bind>,
        ) -> ServiceFuture<'a, Option<ProviderRow>> {
            self.0.fetchrow(sql, params)
        }
        fn execute<'a>(&'a self, sql: &'a str, params: Vec<Bind>) -> ServiceFuture<'a, String> {
            self.0.execute(sql, params)
        }
    }

    let providers = Arc::new(ProviderService::new(
        SharedDb(db),
        PlainTestCipher,
        ReqwestProviderHttp::new(),
        NoopGoogleAuth,
        EmptyEnv,
        FixedClock,
        "test-encryption-key".into(),
    ));
    let catalog = Arc::new(NativeProviderAdminCatalog::new(
        providers.clone(),
        Arc::new(NoopCatalogModels),
        Arc::new(ReqwestCatalogHttp::new()),
    ));
    let api = Arc::new(ProviderAdminApi::new(
        Some(providers),
        Some(catalog),
        Arc::new(NoopEffects),
    ));
    let app = router(Arc::new(AdminIdentity), api, Arc::new(NoopCancel));

    // 1. Write endpoints must reject loopback literal base_url with HTTP 422.
    for (method, uri, body) in [
        (
            Method::POST,
            "/api/v1/providers",
            json!({
                "provider_id": "loopback-create",
                "display_name": "Loopback Create",
                "base_url": canary_url
            }),
        ),
        (
            Method::PUT,
            "/api/v1/providers/loopback-probe-check",
            json!({
                "base_url": canary_url
            }),
        ),
        (
            Method::POST,
            "/api/v1/providers/from-template",
            json!({
                "template_id": "custom-openai-compatible",
                "provider_id": "loopback-template",
                "display_name": "Loopback Template",
                "base_url": canary_url
            }),
        ),
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY, "uri={uri}");
    }

    // 2. POST /api/v1/providers/loopback-probe-check/test -> canary_hits == 0
    let test_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/providers/loopback-probe-check/test")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_body: Value =
        serde_json::from_slice(&to_bytes(test_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(test_body["success"], json!(false));
    assert_eq!(canary_hits.load(Ordering::SeqCst), 0);

    // 3. POST /api/v1/providers/loopback-probe-check/models/sync -> canary_hits == 0
    let sync_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/v1/providers/loopback-probe-check/models/sync")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(sync_resp.status(), StatusCode::OK);
    let sync_body: Value =
        serde_json::from_slice(&to_bytes(sync_resp.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert!(!sync_body.to_string().contains("loopback-canary-model"));
    assert_eq!(canary_hits.load(Ordering::SeqCst), 0);

    canary_task.abort();
}
