use super::*;
use crate::price_book::service::Publication;
use crate::price_book::{Component, EffectiveRange, PriceEntry, PriceKey, Unit, token_snapshot};
use std::time::Instant;
#[path = "usage_batch_test_db.rs"]
mod fixture;
use fixture::with_test_db;

fn make_v2_snapshot(tenant: &str, provider: &str, model: &str) -> Value {
    let publication = Publication {
        tenant: tenant.into(),
        book_version: "v1".into(),
        provider: provider.into(),
        model: model.into(),
        model_version: "rev-1".into(),
        currency: "USD".into(),
        entries: [Component::Input, Component::Output]
            .into_iter()
            .map(|component| PriceEntry {
                key: PriceKey {
                    book_version: "v1".into(),
                    provider: provider.into(),
                    model: model.into(),
                    model_version: "rev-1".into(),
                    component,
                    currency: "USD".into(),
                },
                tenant: Some(tenant.into()),
                effective: EffectiveRange {
                    from_ms: 0,
                    to_ms: None,
                },
                unit: Unit::Tokens,
                units_per_rate: 1000,
                rate_nanos: 1_000_000,
            })
            .collect(),
        discounts: vec![],
    };
    let book = publication.validate(tenant, false).unwrap();
    let key = |component| PriceKey {
        book_version: "v1".into(),
        provider: provider.into(),
        model: model.into(),
        model_version: "rev-1".into(),
        component,
        currency: "USD".into(),
    };
    let input = book.resolve(tenant, &key(Component::Input), 1).unwrap();
    let output = book.resolve(tenant, &key(Component::Output), 1).unwrap();
    token_snapshot(&input, &output).unwrap()
}

fn make_v2_record(
    tenant: &str,
    user: &str,
    request_id: &str,
    input_tokens: i64,
    output_tokens: i64,
    snapshot: &Value,
) -> UsageRecord {
    let ts = DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut record = UsageRecord::new(tenant, user, "gpt-bench", ts);
    record.provider = "openai".into();
    record.request_id = request_id.into();
    record.service_id = "svc-a".into();
    record.request_type = "chat".into();
    record.status = "success".into();
    record.input_tokens = input_tokens;
    record.output_tokens = output_tokens;
    prepare_with_snapshot(&mut record, snapshot).unwrap();
    let mut accounting = record.clone();
    bind_observation(&mut accounting, &record);
    accounting
}

fn make_v1_record(tenant: &str, user: &str, request_id: &str, tokens: i64) -> UsageRecord {
    let ts = DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut record = UsageRecord::new(tenant, user, "gpt-legacy", ts);
    record.provider = "openai".into();
    record.request_id = request_id.into();
    record.service_id = "svc-a".into();
    record.request_type = "chat".into();
    record.status = "success".into();
    record.input_tokens = tokens;
    record.input_cost_cents = 10_000;
    let mut accounting = record.clone();
    bind_observation(&mut accounting, &record);
    accounting
}

#[test]
fn multi_row_checkpoint_and_billing_event_queries_parse_and_rewrite_in_append_store() {
    let checkpoint_rows = vec![
        (
            ("req-1".into(), "svc-a".into(), "chat".into()),
            json!({"tenant_id": "tenant-a", "request_id": "req-1"}),
        ),
        (
            ("req-2".into(), "svc-a".into(), "chat".into()),
            json!({"tenant_id": "tenant-a", "request_id": "req-2"}),
        ),
    ];
    let checkpoint_qb =
        checkpoint_upsert_query("tenant-a", AccountingStage::QuotaCounters, &checkpoint_rows);
    let checkpoint_sql = checkpoint_qb.sql();
    let parsed_cp = append_store::parse_statement(CHECKPOINT_FAMILY, checkpoint_sql).unwrap();
    assert_eq!(parsed_cp.rows.len(), 2);
    assert_eq!(
        parsed_cp.tail,
        "ON CONFLICT(tenant_id,request_id,service_id,request_type,stage) DO UPDATE SET observation=EXCLUDED.observation,updated_at=CURRENT_TIMESTAMP"
    );
    let rewritten_cp = parsed_cp
        .rewrite(&json!({
            "tenant_id": "text",
            "request_id": "text",
            "service_id": "text",
            "request_type": "text",
            "stage": "text",
            "observation": "jsonb"
        }))
        .unwrap();
    assert!(
        rewritten_cp
            .contains("partition_ops.write_json('gateway.price_book_v2_accounting_checkpoints'")
    );

    let r1 = make_v1_record("tenant-a", "user-1", "req-1", 100);
    let r2 = make_v1_record("tenant-a", "user-2", "req-2", 200);
    let v1_rows = vec![
        (
            &r1,
            receipt_id(AccountingStage::QuotaCounters, &r1).unwrap(),
        ),
        (
            &r2,
            receipt_id(AccountingStage::QuotaCounters, &r2).unwrap(),
        ),
    ];
    let billing_qb = billing_event_insert_query(AccountingStage::QuotaCounters, &v1_rows);
    let billing_sql = billing_qb.sql();
    let parsed_be = append_store::parse_statement(BILLING_EVENTS_FAMILY, billing_sql).unwrap();
    assert_eq!(parsed_be.rows.len(), 2);
    assert_eq!(
        parsed_be.tail,
        "ON CONFLICT(event_id) DO NOTHING RETURNING event_id"
    );
    let rewritten_be = parsed_be
        .rewrite(&json!({
            "event_id": "character varying(255)",
            "request_id": "character varying(255)",
            "service_id": "character varying(255)",
            "user_id": "character varying(255)",
            "tenant_id": "character varying(255)",
            "input_tokens": "integer",
            "output_tokens": "integer",
            "total_tokens": "integer",
            "model": "character varying(255)",
            "assistant_id": "character varying(255)",
            "status": "character varying(50)",
            "cost_amount": "numeric(12,6)",
            "cost_currency": "character varying(10)",
            "metadata": "jsonb",
            "event_time": "timestamp with time zone"
        }))
        .unwrap();
    assert!(rewritten_be.contains("partition_ops.write_json('gateway.billing_events'"));
}

async fn setup_test_schema(pool: &PgPool) {
    sqlx::query(
        "CREATE TABLE gateway.price_book_v2_accounting_checkpoints (
            tenant_id text NOT NULL,
            request_id text NOT NULL,
            service_id text NOT NULL,
            request_type text NOT NULL,
            stage text NOT NULL,
            observation jsonb NOT NULL,
            updated_at timestamptz NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (tenant_id, request_id, service_id, request_type, stage)
        )",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE gateway.billing_events (
            id bigserial PRIMARY KEY,
            event_id varchar(255) NOT NULL UNIQUE,
            request_id varchar(255) NOT NULL,
            service_id varchar(255) NOT NULL,
            user_id varchar(255),
            tenant_id varchar(255),
            input_tokens integer NOT NULL DEFAULT 0,
            output_tokens integer NOT NULL DEFAULT 0,
            total_tokens integer NOT NULL DEFAULT 0,
            model varchar(255),
            assistant_id varchar(255),
            status varchar(50) NOT NULL DEFAULT 'completed',
            cost_amount numeric(12,6),
            cost_currency varchar(10) DEFAULT 'USD',
            metadata jsonb NOT NULL DEFAULT '{}'::jsonb,
            event_time timestamptz NOT NULL DEFAULT now(),
            created_at timestamptz NOT NULL DEFAULT now()
        )",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE gateway.user_quotas (
            id uuid DEFAULT gen_random_uuid() PRIMARY KEY,
            tenant_id varchar(64) NOT NULL,
            user_id varchar(64) NOT NULL,
            current_daily_tokens bigint DEFAULT 0,
            current_monthly_tokens bigint DEFAULT 0,
            current_monthly_cost_cents bigint DEFAULT 0,
            current_daily_requests integer DEFAULT 0,
            updated_at timestamptz DEFAULT now(),
            UNIQUE (tenant_id, user_id)
        )",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE gateway.usage_daily_aggregates (
            id bigserial PRIMARY KEY,
            tenant_id varchar(64) NOT NULL,
            user_id varchar(64),
            model varchar(255),
            assistant_id varchar(255),
            service_id varchar(255),
            date date NOT NULL,
            request_count bigint DEFAULT 0,
            success_count bigint DEFAULT 0,
            error_count bigint DEFAULT 0,
            total_input_tokens bigint DEFAULT 0,
            total_output_tokens bigint DEFAULT 0,
            total_cost_cents bigint DEFAULT 0,
            avg_latency_ms integer DEFAULT 0,
            avg_first_token_ms integer DEFAULT 0,
            updated_at timestamptz DEFAULT now()
        )",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TABLE gateway.usage_hourly_aggregates (
            id bigserial PRIMARY KEY,
            tenant_id varchar(64) NOT NULL,
            user_id varchar(64),
            model varchar(255),
            assistant_id varchar(255),
            service_id varchar(255),
            bucket_start timestamptz NOT NULL,
            date date NOT NULL,
            request_count bigint DEFAULT 0,
            success_count bigint DEFAULT 0,
            error_count bigint DEFAULT 0,
            total_input_tokens bigint DEFAULT 0,
            total_output_tokens bigint DEFAULT 0,
            total_cost_cents bigint DEFAULT 0,
            avg_latency_ms integer DEFAULT 0,
            avg_first_token_ms integer DEFAULT 0,
            updated_at timestamptz DEFAULT now()
        )",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn enable_pg_stat_statements(pool: &PgPool) {
    sqlx::query("CREATE EXTENSION pg_stat_statements WITH SCHEMA public")
        .execute(pool)
        .await
        .expect("benchmark requires pg_stat_statements in shared_preload_libraries");
}

async fn count_pg_statements(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(SUM(calls), 0)::bigint
         FROM public.pg_stat_statements
         WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database())
           AND query NOT LIKE '%pg_stat_statements%'
           AND query NOT LIKE 'BEGIN%'
           AND query NOT LIKE 'COMMIT%'",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE=1 and a disposable loopback admin URL"]
async fn live_pg_benchmark_100_v2_records() {
    with_test_db(live_pg_benchmark_100_v2_records_case).await;
}

async fn live_pg_benchmark_100_v2_records_case(pool: PgPool) {
    enable_pg_stat_statements(&pool).await;
    let tenant = "bench-tenant";
    let snapshot = make_v2_snapshot(tenant, "openai", "gpt-bench");
    for u in 0..20 {
        sqlx::query("INSERT INTO gateway.user_quotas(tenant_id, user_id) VALUES ($1, $2)")
            .bind(tenant)
            .bind(format!("user-{u:02}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    let records: Vec<UsageRecord> = (0..100)
        .map(|i| {
            make_v2_record(
                tenant,
                &format!("user-{:02}", i % 20),
                &format!("req-{i:04}"),
                1000,
                500,
                &snapshot,
            )
        })
        .collect();

    let persistence = PgUsagePersistence::new(pool.clone());
    let start = Instant::now();
    let mut stage_stats = Vec::new();
    for stage in [
        AccountingStage::QuotaCounters,
        AccountingStage::DailyAggregates,
        AccountingStage::HourlyAggregates,
    ] {
        let before = count_pg_statements(&pool).await;
        let stage_start = Instant::now();
        persistence.post_write(stage, &records).await.unwrap();
        let elapsed = stage_start.elapsed();
        let calls = count_pg_statements(&pool).await - before;
        stage_stats.push((stage.name(), calls, elapsed));
    }
    let total_elapsed = start.elapsed();
    let total_calls: i64 = stage_stats.iter().map(|(_, c, _)| *c).sum();
    eprintln!("=== 100-record v2 single-tenant flush benchmark ===");
    for (name, calls, elapsed) in &stage_stats {
        eprintln!("  stage={name:<18} sql_calls={calls:<5} elapsed={elapsed:?}");
    }
    eprintln!("  TOTAL                  sql_calls={total_calls:<5} elapsed={total_elapsed:?}");

    let checkpoint_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM gateway.price_book_v2_accounting_checkpoints")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(checkpoint_count, 300);

    let (total_tokens, total_requests): (i64, i64) = sqlx::query_as(
        "SELECT SUM(current_daily_tokens)::bigint, SUM(current_daily_requests)::bigint FROM gateway.user_quotas WHERE tenant_id = $1",
    )
    .bind(tenant)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(total_tokens, 100 * 1500);
    assert_eq!(total_requests, 100);
}

#[tokio::test]
#[ignore = "requires AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE=1 and a disposable loopback admin URL"]
async fn live_pg_regression_query_count_bounded_per_tenant() {
    with_test_db(live_pg_regression_query_count_bounded_per_tenant_case).await;
}

async fn live_pg_regression_query_count_bounded_per_tenant_case(pool: PgPool) {
    enable_pg_stat_statements(&pool).await;
    let tenant = "reg-tenant";
    let snapshot = make_v2_snapshot(tenant, "openai", "gpt-bench");
    for u in 0..50 {
        sqlx::query("INSERT INTO gateway.user_quotas(tenant_id, user_id) VALUES ($1, $2)")
            .bind(tenant)
            .bind(format!("user-{u:02}"))
            .execute(&pool)
            .await
            .unwrap();
    }

    let persistence = PgUsagePersistence::new(pool.clone());

    let small_batch: Vec<UsageRecord> = (0..10)
        .map(|i| {
            make_v2_record(
                tenant,
                &format!("user-{:02}", i % 10),
                &format!("small-{i:04}"),
                1000,
                0,
                &snapshot,
            )
        })
        .collect();
    let before = count_pg_statements(&pool).await;
    persistence
        .post_write(AccountingStage::QuotaCounters, &small_batch)
        .await
        .unwrap();
    let small_calls = count_pg_statements(&pool).await - before;

    let large_batch: Vec<UsageRecord> = (0..100)
        .map(|i| {
            make_v2_record(
                tenant,
                &format!("user-{:02}", i % 50),
                &format!("large-{i:04}"),
                1000,
                0,
                &snapshot,
            )
        })
        .collect();
    let before = count_pg_statements(&pool).await;
    persistence
        .post_write(AccountingStage::QuotaCounters, &large_batch)
        .await
        .unwrap();
    let large_calls = count_pg_statements(&pool).await - before;

    // 10x more records and 5x more users must execute the exact same O(1) number of SQL queries.
    assert_eq!(
        small_calls, large_calls,
        "QuotaCounters SQL query count must stay O(1) per tenant (small={small_calls}, large={large_calls})"
    );
    assert!(
        large_calls <= 10,
        "Expected <= 10 SQL calls for single-tenant QuotaCounters, got {large_calls}"
    );
}

#[tokio::test]
#[ignore = "requires AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE=1 and a disposable loopback admin URL"]
async fn live_pg_duplicate_identities_in_batch_and_concurrent_transactions() {
    with_test_db(live_pg_duplicate_identities_in_batch_and_concurrent_transactions_case).await;
}

async fn live_pg_duplicate_identities_in_batch_and_concurrent_transactions_case(pool: PgPool) {
    let tenant = "dup-tenant";
    let snapshot = make_v2_snapshot(tenant, "openai", "gpt-bench");
    sqlx::query("INSERT INTO gateway.user_quotas(tenant_id, user_id) VALUES ($1, $2)")
        .bind(tenant)
        .bind("user-1")
        .execute(&pool)
        .await
        .unwrap();

    // Same request progresses 1000 -> 2500 -> 2500 (replay) within one batch.
    let batch = vec![
        make_v2_record(tenant, "user-1", "req-dup", 1000, 0, &snapshot),
        make_v2_record(tenant, "user-1", "req-dup", 2500, 0, &snapshot),
        make_v2_record(tenant, "user-1", "req-dup", 2500, 0, &snapshot),
    ];
    let mut tx = pool.begin().await.unwrap();
    let accepted = apply_observed_in_transaction(&mut tx, AccountingStage::QuotaCounters, &batch)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(accepted.len(), 2);
    assert_eq!(accepted[0].input_tokens, 1000);
    assert_eq!(accepted[1].input_tokens, 1500);

    let (tokens, requests): (i64, i32) = sqlx::query_as(
        "SELECT current_daily_tokens, current_daily_requests FROM gateway.user_quotas WHERE tenant_id=$1 AND user_id=$2",
    )
    .bind(tenant)
    .bind("user-1")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(tokens, 2500);
    assert_eq!(requests, 1);

    // Concurrent overlapping batches in opposite key order must not deadlock and must settle exact deltas.
    let forward: Vec<UsageRecord> = (0..10)
        .map(|i| {
            make_v2_record(
                tenant,
                "user-1",
                &format!("conc-{i:02}"),
                1000,
                0,
                &snapshot,
            )
        })
        .collect();
    let reverse: Vec<UsageRecord> = (0..10)
        .rev()
        .map(|i| {
            make_v2_record(
                tenant,
                "user-1",
                &format!("conc-{i:02}"),
                2000,
                0,
                &snapshot,
            )
        })
        .collect();
    let p1 = PgUsagePersistence::new(pool.clone());
    let p2 = PgUsagePersistence::new(pool.clone());
    let (r1, r2) = tokio::join!(
        p1.post_write(AccountingStage::QuotaCounters, &forward),
        p2.post_write(AccountingStage::QuotaCounters, &reverse),
    );
    r1.unwrap();
    r2.unwrap();

    let (final_tokens, final_requests): (i64, i32) = sqlx::query_as(
        "SELECT current_daily_tokens, current_daily_requests FROM gateway.user_quotas WHERE tenant_id=$1 AND user_id=$2",
    )
    .bind(tenant)
    .bind("user-1")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(final_tokens, 2500 + 10 * 2000);
    assert_eq!(final_requests, 1 + 10);
}

#[tokio::test]
#[ignore = "requires AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE=1 and a disposable loopback admin URL"]
async fn live_pg_legacy_v1_and_unkeyed_batch_with_collision_validation() {
    with_test_db(live_pg_legacy_v1_and_unkeyed_batch_with_collision_validation_case).await;
}

async fn live_pg_legacy_v1_and_unkeyed_batch_with_collision_validation_case(pool: PgPool) {
    sqlx::query(
        "INSERT INTO gateway.user_quotas(tenant_id, user_id) VALUES ('t1','u1'),('t2','u2')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let v1_a = make_v1_record("t1", "u1", "v1-req-1", 100);
    let v1_b = make_v1_record("t2", "u2", "v1-req-2", 200);
    let mut unkeyed = make_v1_record("t1", "u1", "", 50);
    unkeyed.request_id.clear();

    // First batch with duplicate v1_a + v1_b + unkeyed.
    let batch = vec![v1_a.clone(), v1_a.clone(), unkeyed.clone(), v1_b.clone()];
    let mut tx = pool.begin().await.unwrap();
    let accepted = apply_observed_in_transaction(&mut tx, AccountingStage::QuotaCounters, &batch)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(accepted.len(), 3);
    assert_eq!(accepted[0].request_id, "v1-req-1");
    assert_eq!(accepted[1].request_id, "");
    assert_eq!(accepted[2].request_id, "v1-req-2");

    // Replay of v1_a and v1_b should claim 0 records and succeed.
    let mut tx = pool.begin().await.unwrap();
    let replay = apply_observed_in_transaction(
        &mut tx,
        AccountingStage::QuotaCounters,
        &[v1_a.clone(), v1_b.clone()],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(replay.is_empty());

    // Malformed colliding billing_events row must fail closed with InvalidAccountingDelta.
    let bad_record = make_v1_record("t1", "u1", "v1-bad", 300);
    let bad_event = receipt_id(AccountingStage::QuotaCounters, &bad_record).unwrap();
    sqlx::query(
        "INSERT INTO gateway.billing_events(event_id,request_id,service_id,user_id,tenant_id,status,metadata)
         VALUES ($1,$2,'svc-a','u1','t1','wrong_status','{}'::jsonb)",
    )
    .bind(&bad_event)
    .bind("v1-bad")
    .execute(&pool)
    .await
    .unwrap();

    let mut tx = pool.begin().await.unwrap();
    let err = apply_observed_in_transaction(&mut tx, AccountingStage::QuotaCounters, &[bad_record])
        .await
        .unwrap_err();
    assert!(matches!(err, UsageRecorderError::InvalidAccountingDelta));
}

#[tokio::test]
#[ignore = "requires AI_GATEWAY_USAGE_BATCH_TEST_DISPOSABLE=1 and a disposable loopback admin URL"]
async fn live_pg_multi_tenant_append_store_enabled_path_enforces_tenant_binding() {
    with_test_db(live_pg_multi_tenant_append_store_enabled_path_enforces_tenant_binding_case).await;
}

async fn live_pg_multi_tenant_append_store_enabled_path_enforces_tenant_binding_case(pool: PgPool) {
    // Install minimal partition_ops adapter functions that enforce current_setting('app.tenant_id', true)
    // matches every row's tenant_id inside write_json, proving per-tenant bind_tenant scoping.
    sqlx::query("CREATE SCHEMA partition_ops")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE FUNCTION partition_ops.family_enabled(p_family text) RETURNS boolean LANGUAGE sql AS $$
            SELECT p_family IN ('gateway.price_book_v2_accounting_checkpoints', 'gateway.billing_events');
        $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE FUNCTION partition_ops.column_types(p_family text) RETURNS jsonb LANGUAGE sql AS $$
            SELECT jsonb_object_agg(column_name, format_type(a.atttypid, a.atttypmod))
            FROM information_schema.columns c
            JOIN pg_class cls ON cls.relname = c.table_name
            JOIN pg_namespace ns ON ns.oid = cls.relnamespace AND ns.nspname = c.table_schema
            JOIN pg_attribute a ON a.attrelid = cls.oid AND a.attname = c.column_name
            WHERE c.table_schema || '.' || c.table_name = p_family;
        $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE FUNCTION partition_ops.require_payload(p_result jsonb) RETURNS jsonb LANGUAGE sql AS $$
            SELECT p_result->'row';
        $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE FUNCTION partition_ops.write_json(
            p_family text, p_row jsonb, p_mode text, p_conflict text, p_tail text, p_params jsonb
        ) RETURNS jsonb LANGUAGE plpgsql AS $$
        DECLARE
            bound text := current_setting('app.tenant_id', true);
            out_row jsonb;
        BEGIN
            IF bound IS DISTINCT FROM (p_row->>'tenant_id') THEN
                RAISE EXCEPTION 'tenant binding mismatch: bound=% row=%', bound, p_row->>'tenant_id';
            END IF;
            IF p_family = 'gateway.price_book_v2_accounting_checkpoints' THEN
                INSERT INTO gateway.price_book_v2_accounting_checkpoints(tenant_id,request_id,service_id,request_type,stage,observation)
                VALUES (p_row->>'tenant_id', p_row->>'request_id', p_row->>'service_id', p_row->>'request_type', p_row->>'stage', p_row->'observation')
                ON CONFLICT(tenant_id,request_id,service_id,request_type,stage)
                DO UPDATE SET observation=EXCLUDED.observation, updated_at=CURRENT_TIMESTAMP
                RETURNING to_jsonb(gateway.price_book_v2_accounting_checkpoints.*) INTO out_row;
                RETURN jsonb_build_object('row', out_row, 'inserted', true);
            ELSIF p_family = 'gateway.billing_events' THEN
                INSERT INTO gateway.billing_events(event_id,request_id,service_id,user_id,tenant_id,input_tokens,output_tokens,total_tokens,model,assistant_id,status,cost_amount,cost_currency,metadata,event_time)
                VALUES (
                    p_row->>'event_id', p_row->>'request_id', p_row->>'service_id', p_row->>'user_id', p_row->>'tenant_id',
                    (p_row->>'input_tokens')::int, (p_row->>'output_tokens')::int, (p_row->>'total_tokens')::int,
                    p_row->>'model', p_row->>'assistant_id', p_row->>'status',
                    (p_row->>'cost_amount')::numeric, p_row->>'cost_currency', p_row->'metadata', (p_row->>'event_time')::timestamptz
                )
                ON CONFLICT(event_id) DO NOTHING
                RETURNING to_jsonb(gateway.billing_events.*) INTO out_row;
                RETURN jsonb_build_object('row', COALESCE(out_row, 'null'::jsonb), 'inserted', out_row IS NOT NULL);
            END IF;
            RAISE EXCEPTION 'unexpected family %', p_family;
        END;
        $$",
    )
    .execute(&pool)
    .await
    .unwrap();

    for t in ["tenant-a", "tenant-b", "tenant-c"] {
        sqlx::query("INSERT INTO gateway.user_quotas(tenant_id, user_id) VALUES ($1, 'u1')")
            .bind(t)
            .execute(&pool)
            .await
            .unwrap();
    }
    let snap_a = make_v2_snapshot("tenant-a", "openai", "gpt-bench");
    let snap_b = make_v2_snapshot("tenant-b", "openai", "gpt-bench");
    let snap_c = make_v2_snapshot("tenant-c", "openai", "gpt-bench");

    // Deliberately interleave tenants and mix v2 + v1 records.
    let batch = vec![
        make_v2_record("tenant-c", "u1", "req-c1", 1000, 0, &snap_c),
        make_v2_record("tenant-a", "u1", "req-a1", 1000, 0, &snap_a),
        make_v1_record("tenant-b", "u1", "v1-b1", 500),
        make_v2_record("tenant-b", "u1", "req-b1", 1000, 0, &snap_b),
        make_v2_record("tenant-a", "u1", "req-a2", 2000, 0, &snap_a),
        make_v1_record("tenant-c", "u1", "v1-c1", 700),
    ];

    let persistence = PgUsagePersistence::new(pool.clone());
    persistence
        .post_write(AccountingStage::QuotaCounters, &batch)
        .await
        .unwrap();

    let rows: Vec<(String, i64, i32)> = sqlx::query_as(
        "SELECT tenant_id, current_daily_tokens, current_daily_requests FROM gateway.user_quotas ORDER BY tenant_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("tenant-a".into(), 3000, 2),
            ("tenant-b".into(), 1500, 2),
            ("tenant-c".into(), 1700, 2),
        ]
    );
}
