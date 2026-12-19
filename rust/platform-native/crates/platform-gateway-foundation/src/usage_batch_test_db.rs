use futures_util::FutureExt;
use sqlx::{PgPool, postgres::{PgConnectOptions, PgPoolOptions}};
use std::{future::Future, panic::AssertUnwindSafe};

// The code under test addresses fixed gateway/partition_ops names, so a
// replacement search_path alone would not isolate a test. Never reuse the
// supplied maintenance DB itself; it may contain real schemas and data.
fn disposable_admin_options(url: &str) -> Result<PgConnectOptions, &'static str> {
    let url = reqwest::Url::parse(url).map_err(|_| "invalid fixture database URL")?;
    if !matches!(url.scheme(), "postgres" | "postgresql")
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("fixture requires a numeric loopback PostgreSQL URL without options");
    }
    let host = url.host_str().unwrap().trim_matches(['[', ']']);
    // Use known endpoint components to reject URL options that can override the
    // host or socket, and ignore any ambient PGHOST/PGHOSTADDR selection.
    let mut options: PgConnectOptions = url
        .as_str()
        .parse()
        .map_err(|_| "invalid fixture database URL")?;
    options = options.host(host).database("postgres");
    Ok(options)
}

pub(super) async fn with_test_db<F, Fut>(run: F)
where
    F: FnOnce(PgPool) -> Fut,
    Fut: Future<Output = ()>,
{
    assert_eq!(
        std::env::var("AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE").as_deref(),
        Ok("1"),
        "explicit disposable PostgreSQL opt-in required"
    );
    let url = std::env::var("AI_GATEWAY_USAGE_BATCH_TEST_ADMIN_URL")
        .expect("AI_GATEWAY_USAGE_BATCH_TEST_ADMIN_URL must select a disposable loopback cluster");
    let options = disposable_admin_options(&url).expect("invalid fixture database configuration");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(options.clone())
        .await
        .expect("connect to fixture PostgreSQL");
    let name = format!("af_usage_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE DATABASE {name} TEMPLATE template0"))
        .execute(&admin)
        .await
        .expect("create a fresh usage test database");

    let outcome = AssertUnwindSafe(async {
        let pool = PgPoolOptions::new()
            .max_connections(8)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SET search_path = gateway, public")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_with(options.database(&name))
            .await
            .expect("connect to the new usage test database");
        sqlx::query("CREATE SCHEMA gateway")
            .execute(&pool)
            .await
            .unwrap();
        super::setup_test_schema(&pool).await;
        run(pool.clone()).await;
        pool.close().await;
    })
    .catch_unwind()
    .await;

    // Only the UUID name generated above is ever passed to DROP, on a
    // maintenance connection separate from the fixture DB. Force disconnects
    // only from that new DB if an assertion unwound with a pooled connection.
    let cleanup = sqlx::query(&format!("DROP DATABASE {name} WITH (FORCE)"))
        .execute(&admin)
        .await;
    admin.close().await;
    if let Err(failure) = outcome {
        if cleanup.is_err() {
            eprintln!("could not clean up disposable usage fixture {name}");
        }
        std::panic::resume_unwind(failure);
    }
    cleanup.expect("drop the disposable usage test database");
}

#[test]
fn fixture_refuses_remote_and_overridden_database_endpoints() {
    for bad in [
        "postgresql://db.example.org/postgres",
        "postgresql://localhost/postgres",
        "postgresql:///postgres",
        "postgresql://127.0.0.1/postgres?host=db.example.org",
        "postgresql://127.0.0.1/postgres?hostaddr=192.0.2.1",
        "postgresql://127.0.0.1/postgres?host=%2Ftmp",
        "postgresql://127.0.0.1/postgres#anything",
    ] {
        assert!(disposable_admin_options(bad).is_err(), "{bad}");
    }
    assert!(disposable_admin_options("postgresql://127.0.0.1:15432/postgres").is_ok());
    assert!(disposable_admin_options("postgresql://[::1]:15432/postgres").is_ok());
}
