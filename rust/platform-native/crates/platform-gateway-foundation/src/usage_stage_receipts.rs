//! Existing-table accounting receipts. A receipt commits in the same transaction as its
//! mutation, so an acknowledged receipt is authoritative for replay suppression.
//! This is not a durable intake outbox and never resolves an uncertain raw commit.
use super::*;
use ai_platform_service_primitives::data_connection::append_store;
use sha2::{Digest, Sha256};
const OBSERVATION: &str = "_native_accounting_observation";
const V2_CUMULATIVE: &str = "_price_book_v2_cumulative";
fn digest(record: &UsageRecord) -> String {
    let value = json!([
        record.tenant_id,
        record.user_id,
        record.request_id,
        record.service_id,
        record.request_type,
        record.model,
        record.provider,
        record.timestamp,
        record.input_tokens,
        record.output_tokens,
        record.input_cost_cents,
        record.output_cost_cents,
        record.status
    ]);
    format!("{:x}", Sha256::digest(value.to_string().as_bytes()))
}
pub(super) fn bind_observation(accounting: &mut UsageRecord, original: &UsageRecord) {
    if original
        .metadata
        .get("pricing_snapshot")
        .and_then(|v| v.get("price_book_schema"))
        .is_some()
    {
        let mut cumulative = original.clone();
        let snapshot = original
            .metadata
            .get("pricing_snapshot")
            .cloned()
            .unwrap_or(Value::Null);
        cumulative.metadata = Map::from_iter([("pricing_snapshot".into(), snapshot)]);
        if let Some(units) = original.metadata.get(crate::request_meter::METADATA_KEY) {
            cumulative
                .metadata
                .insert(crate::request_meter::METADATA_KEY.into(), units.clone());
        }
        if let Some(cache) = original.metadata.get("provider_cache_usage") {
            cumulative
                .metadata
                .insert("provider_cache_usage".into(), cache.clone());
        }
        if let Some(cost) = original.metadata.get("request_cost_nanos") {
            cumulative
                .metadata
                .insert("request_cost_nanos".into(), cost.clone());
        }
        cumulative.trace_steps.clear();
        accounting.metadata.insert(
            V2_CUMULATIVE.into(),
            serde_json::to_value(cumulative).expect("usage record serializes"),
        );
    }
    // Always overwrite caller metadata at the trusted recorder boundary.
    accounting
        .metadata
        .insert(OBSERVATION.into(), json!(digest(original)));
}
/// Stable identifier for this exact cumulative observation and accounting stage.
/// Request identity is mandatory: anonymous unkeyed records cannot be safely replayed.
pub fn receipt_id(
    stage: AccountingStage,
    record: &UsageRecord,
) -> Result<String, UsageRecorderError> {
    if record.identity().is_none() {
        return Err(UsageRecorderError::InvalidAccountingDelta);
    }
    let observation = record
        .metadata
        .get(OBSERVATION)
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_owned)
        .unwrap_or_else(|| digest(record));
    // Include the actual delta too: the observation binds its origin while this
    // digest prevents accidental reuse for a different mutation projection.
    let value = json!([
        stage.name(),
        observation,
        record.tenant_id,
        record.user_id,
        record.request_id,
        record.service_id,
        record.request_type,
        record.input_tokens,
        record.output_tokens,
        record.input_cost_cents,
        record.output_cost_cents,
        record.metadata.get("_accounting_request_delta"),
        record.metadata.get("_accounting_success_delta"),
        record.metadata.get("_accounting_error_delta")
    ]);
    Ok(format!(
        "usage-stage:{}:{:x}",
        stage.name(),
        Sha256::digest(value.to_string().as_bytes())
    ))
}
const CHECKPOINT_FAMILY: &str = "gateway.price_book_v2_accounting_checkpoints";
const BILLING_EVENTS_FAMILY: &str = "gateway.billing_events";
const BATCH_INSERT_CHUNK_SIZE: usize = 2000;

const CHECKPOINT_INSERT: &str = "INSERT INTO gateway.price_book_v2_accounting_checkpoints(tenant_id,request_id,service_id,request_type,stage,observation) ";
const CHECKPOINT_CONFLICT: &str = " ON CONFLICT(tenant_id,request_id,service_id,request_type,stage) DO UPDATE SET observation=EXCLUDED.observation,updated_at=CURRENT_TIMESTAMP";

const BILLING_EVENT_INSERT: &str = "INSERT INTO billing_events(event_id,request_id,service_id,user_id,tenant_id,input_tokens,output_tokens,total_tokens,model,assistant_id,status,cost_amount,cost_currency,metadata,event_time) ";
const BILLING_EVENT_CONFLICT: &str = " ON CONFLICT(event_id) DO NOTHING RETURNING event_id";

type CheckpointKey = (String, String, String);

#[derive(FromRow)]
struct InsertedEventId {
    event_id: String,
}

fn checkpoint_upsert_query<'a>(
    tenant_id: &'a str,
    stage: AccountingStage,
    rows: &'a [(CheckpointKey, Value)],
) -> QueryBuilder<'a, Postgres> {
    let mut query = QueryBuilder::<Postgres>::new(CHECKPOINT_INSERT);
    query.push_values(
        rows,
        |mut row, ((request_id, service_id, request_type), observation)| {
            row.push_bind(tenant_id)
                .push_bind(request_id)
                .push_bind(service_id)
                .push_bind(request_type)
                .push_bind(stage.name())
                .push_bind(observation);
        },
    );
    query.push(CHECKPOINT_CONFLICT);
    query
}

fn billing_event_insert_query<'a>(
    stage: AccountingStage,
    rows: &'a [(&'a UsageRecord, String)],
) -> QueryBuilder<'a, Postgres> {
    let mut query = QueryBuilder::<Postgres>::new(BILLING_EVENT_INSERT);
    query.push_values(rows, |mut row, (record, event_id)| {
        row.push_bind(event_id)
            .push_bind(&record.request_id)
            .push_bind(if record.service_id.is_empty() {
                "unattributed_service"
            } else {
                &record.service_id
            })
            .push_bind(&record.user_id)
            .push_bind(&record.tenant_id)
            .push("0")
            .push("0")
            .push("0")
            .push_bind(&record.model)
            .push_bind(&record.assistant_id)
            .push("'accounting_applied'")
            .push("NULL")
            .push("'USD'")
            .push_bind(json!({
                "event": "usage_accounting_stage_receipt_v1",
                "stage": stage.name(),
                "observation": record.metadata.get(OBSERVATION),
            }))
            .push_bind(record.timestamp);
    });
    query.push(BILLING_EVENT_CONFLICT);
    query
}

pub(super) async fn claim_in_transaction(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    stage: AccountingStage,
    records: &[UsageRecord],
) -> UsageFutureResult<Vec<UsageRecord>> {
    if records.is_empty() {
        return Ok(vec![]);
    }
    let mut v2_records = Vec::new();
    let mut v1_records = Vec::new();
    let mut accepted_indexed: Vec<(usize, UsageRecord)> = Vec::new();

    for (idx, record) in records.iter().enumerate() {
        if record.metadata.contains_key(V2_CUMULATIVE) {
            // The v2 checkpoint, written under the request/stage lock, is
            // the replay authority and what reservation settlement reads. The
            // canonical Gateway role cannot read the legacy billing ledger, so a
            // second legacy receipt would fail closed and strand the hold.
            v2_records.push((idx, record));
        } else if record.identity().is_none() {
            // Preserve ordinary source accounting for unkeyed records. There is
            // no stable replay authority for these records, so no replay is offered.
            accepted_indexed.push((idx, record.clone()));
        } else {
            v1_records.push((idx, record));
        }
    }

    if !v2_records.is_empty() {
        claim_v2_cumulative_batch(tx, stage, &v2_records, &mut accepted_indexed).await?;
    }
    if !v1_records.is_empty() {
        claim_v1_legacy_batch(tx, stage, &v1_records, &mut accepted_indexed).await?;
    }

    accepted_indexed.sort_by_key(|(idx, _)| *idx);
    Ok(accepted_indexed.into_iter().map(|(_, r)| r).collect())
}
type UsageFutureResult<T> = Result<T, UsageRecorderError>;
pub(crate) fn v2_cumulative_delta(
    current: &UsageRecord,
    previous: Option<&UsageRecord>,
) -> UsageFutureResult<Option<UsageRecord>> {
    let snapshot = current
        .metadata
        .get("pricing_snapshot")
        .ok_or(UsageRecorderError::InvalidAccountingDelta)?;
    if snapshot.get("price_book_schema").is_none() {
        return Err(UsageRecorderError::InvalidAccountingDelta);
    }
    crate::price_book::service::validate_bound_snapshot(current, snapshot)?;
    let mut verified = current.clone();
    prepare_with_snapshot(&mut verified, snapshot)?;
    if verified.input_cost_cents != current.input_cost_cents
        || verified.output_cost_cents != current.output_cost_cents
    {
        return Err(UsageRecorderError::InvalidAccountingDelta);
    }
    if let Some(previous) = previous {
        if previous.request_identity() != current.request_identity()
            || previous.provider != current.provider
            || previous.model != current.model
            || previous.user_id != current.user_id
            || previous.metadata.get("pricing_snapshot") != Some(snapshot)
        {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        if crate::request_meter::request_count(current)?.is_some()
            && crate::request_meter::request_count(current)?
                != crate::request_meter::request_count(previous)?
        {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        accounting_adjustment(current, previous)
    } else {
        let mut delta = current.clone();
        bind_observation(&mut delta, current);
        Ok(Some(delta))
    }
}
async fn claim_v2_cumulative_batch(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    stage: AccountingStage,
    records: &[(usize, &UsageRecord)],
    accepted: &mut Vec<(usize, UsageRecord)>,
) -> UsageFutureResult<()> {
    let mut lock_keys = std::collections::BTreeSet::<String>::new();
    let mut by_tenant: BTreeMap<String, Vec<(usize, UsageRecord)>> = BTreeMap::new();

    for &(idx, record) in records {
        let current: UsageRecord = serde_json::from_value(
            record
                .metadata
                .get(V2_CUMULATIVE)
                .cloned()
                .ok_or(UsageRecorderError::InvalidAccountingDelta)?,
        )
        .map_err(|_| UsageRecorderError::InvalidAccountingDelta)?;
        if current.identity().is_none() || current.request_identity() != record.request_identity() {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        let lock = serde_json::to_string(&(current.request_identity(), stage.name()))
            .map_err(|_| UsageRecorderError::InvalidAccountingDelta)?;
        lock_keys.insert(lock);
        by_tenant
            .entry(current.tenant_id.clone())
            .or_default()
            .push((idx, current));
    }

    let sorted_locks: Vec<String> = lock_keys.into_iter().collect();
    sqlx::query(
        "WITH ordered_locks AS MATERIALIZED (
            SELECT DISTINCT hashtextextended(lock_key, 0) AS k
            FROM UNNEST($1::text[]) AS t(lock_key)
            ORDER BY 1
        )
        SELECT pg_advisory_xact_lock(k) FROM ordered_locks",
    )
    .bind(&sorted_locks)
    .execute(&mut **tx)
    .await?;

    for (tenant_id, group) in by_tenant {
        append_store::bind_tenant(&mut **tx, CHECKPOINT_FAMILY, &tenant_id).await?;

        let unique_keys: std::collections::BTreeSet<(&str, &str, &str)> = group
            .iter()
            .map(|(_, r)| {
                (
                    r.request_id.as_str(),
                    r.service_id.as_str(),
                    r.request_type.as_str(),
                )
            })
            .collect();
        let mut request_ids = Vec::with_capacity(unique_keys.len());
        let mut service_ids = Vec::with_capacity(unique_keys.len());
        let mut request_types = Vec::with_capacity(unique_keys.len());
        for (req_id, svc_id, req_type) in unique_keys {
            request_ids.push(req_id);
            service_ids.push(svc_id);
            request_types.push(req_type);
        }

        let existing_rows: Vec<(String, String, String, Value)> = sqlx::query_as(
            "SELECT c.request_id, c.service_id, c.request_type, c.observation
             FROM gateway.price_book_v2_accounting_checkpoints c
             JOIN UNNEST($2::text[], $3::text[], $4::text[]) AS k(request_id, service_id, request_type)
               ON c.request_id = k.request_id
              AND c.service_id = k.service_id
              AND c.request_type = k.request_type
             WHERE c.tenant_id = $1
               AND c.stage = $5
             ORDER BY c.tenant_id, c.request_id, c.service_id, c.request_type, c.stage
             FOR UPDATE OF c",
        )
        .bind(&tenant_id)
        .bind(&request_ids)
        .bind(&service_ids)
        .bind(&request_types)
        .bind(stage.name())
        .fetch_all(&mut **tx)
        .await?;

        let mut checkpoints: HashMap<CheckpointKey, UsageRecord> =
            HashMap::with_capacity(existing_rows.len());
        for (req_id, svc_id, req_type, raw_obs) in existing_rows {
            let parsed: UsageRecord = serde_json::from_value(raw_obs)
                .map_err(|_| UsageRecorderError::InvalidAccountingDelta)?;
            checkpoints.insert((req_id, svc_id, req_type), parsed);
        }

        let mut upserts: BTreeMap<CheckpointKey, UsageRecord> = BTreeMap::new();
        for (idx, current) in group {
            let key = (
                current.request_id.clone(),
                current.service_id.clone(),
                current.request_type.clone(),
            );
            let previous = checkpoints.get(&key);
            if let Some(delta) = v2_cumulative_delta(&current, previous)? {
                accepted.push((idx, delta));
            }
            let mut merged = previous.cloned().unwrap_or_else(|| current.clone());
            merge_idempotent_record(&mut merged, &current);
            checkpoints.insert(key.clone(), merged.clone());
            upserts.insert(key, merged);
        }

        let serialized_rows: Vec<(CheckpointKey, Value)> = upserts
            .into_iter()
            .map(|(key, merged)| {
                serde_json::to_value(merged)
                    .map(|obs| (key, obs))
                    .map_err(|_| UsageRecorderError::InvalidAccountingDelta)
            })
            .collect::<UsageFutureResult<_>>()?;

        for chunk in serialized_rows.chunks(BATCH_INSERT_CHUNK_SIZE) {
            let mut query = checkpoint_upsert_query(&tenant_id, stage, chunk);
            append_store::execute(&mut **tx, CHECKPOINT_FAMILY, query.build()).await?;
        }
    }
    Ok(())
}

async fn claim_v1_legacy_batch(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    stage: AccountingStage,
    records: &[(usize, &UsageRecord)],
    accepted: &mut Vec<(usize, UsageRecord)>,
) -> UsageFutureResult<()> {
    let mut by_tenant: BTreeMap<&str, Vec<(usize, &UsageRecord, String)>> = BTreeMap::new();
    for &(idx, record) in records {
        let event_id = receipt_id(stage, record)?;
        by_tenant
            .entry(record.tenant_id.as_str())
            .or_default()
            .push((idx, record, event_id));
    }

    for (tenant_id, group) in by_tenant {
        append_store::bind_tenant(&mut **tx, BILLING_EVENTS_FAMILY, tenant_id).await?;

        let mut seen_insert = HashSet::with_capacity(group.len());
        let mut insert_rows: Vec<(&UsageRecord, String)> = Vec::with_capacity(group.len());
        for &(_, record, ref event_id) in &group {
            if seen_insert.insert(event_id.as_str()) {
                insert_rows.push((record, event_id.clone()));
            }
        }

        let mut inserted_ids = HashSet::with_capacity(insert_rows.len());
        for chunk in insert_rows.chunks(BATCH_INSERT_CHUNK_SIZE) {
            let mut query = billing_event_insert_query(stage, chunk);
            let rows: Vec<InsertedEventId> =
                append_store::fetch_all(&mut **tx, BILLING_EVENTS_FAMILY, query.build()).await?;
            for row in rows {
                inserted_ids.insert(row.event_id);
            }
        }

        let mut claimed_in_batch = HashSet::with_capacity(inserted_ids.len());
        let mut colliding_events = Vec::new();
        let mut colliding_requests = Vec::new();
        let mut colliding_users = Vec::new();
        for (idx, record, event_id) in group {
            if inserted_ids.contains(&event_id) && claimed_in_batch.insert(event_id.clone()) {
                accepted.push((idx, record.clone()));
            } else {
                colliding_events.push(event_id);
                colliding_requests.push(record.request_id.as_str());
                colliding_users.push(record.user_id.as_str());
            }
        }

        if !colliding_events.is_empty() {
            // Do not treat an unrelated or malformed colliding event as proof.
            let all_valid: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (
                    SELECT 1
                    FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(event_id, request_id, user_id)
                    WHERE NOT EXISTS (
                        SELECT 1
                        FROM billing_events b
                        WHERE b.event_id = u.event_id
                          AND b.request_id = u.request_id
                          AND b.tenant_id = $4
                          AND b.user_id = u.user_id
                          AND b.status = 'accounting_applied'
                          AND b.metadata->>'event' = 'usage_accounting_stage_receipt_v1'
                          AND b.metadata->>'stage' = $5
                    )
                )",
            )
            .bind(&colliding_events)
            .bind(&colliding_requests)
            .bind(&colliding_users)
            .bind(tenant_id)
            .bind(stage.name())
            .fetch_one(&mut **tx)
            .await?;
            if !all_valid {
                return Err(UsageRecorderError::InvalidAccountingDelta);
            }
        }
    }
    Ok(())
}

pub async fn apply_in_transaction(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    stage: AccountingStage,
    records: &[UsageRecord],
) -> UsageFutureResult<()> {
    apply_observed_in_transaction(tx, stage, records)
        .await
        .map(|_| ())
}

/// Returns only newly claimed accounting deltas. The caller must commit before
/// emitting any observation; a replay or uncertain commit is never a new charge.
pub async fn apply_observed_in_transaction(
    tx: &mut sqlx::Transaction<'_, Postgres>,
    stage: AccountingStage,
    records: &[UsageRecord],
) -> UsageFutureResult<Vec<UsageRecord>> {
    if stage == AccountingStage::RequestTraces {
        return Err(UsageRecorderError::InvalidAccountingDelta);
    }
    let accepted = claim_in_transaction(tx, stage, records).await?;
    match stage {
        AccountingStage::QuotaCounters => {
            let adjustments = quota_adjustments(&accepted)?;
            if !adjustments.is_empty() {
                let mut tenants = Vec::with_capacity(adjustments.len());
                let mut users = Vec::with_capacity(adjustments.len());
                let mut tokens = Vec::with_capacity(adjustments.len());
                let mut cost_cents = Vec::with_capacity(adjustments.len());
                let mut requests = Vec::with_capacity(adjustments.len());
                for ((tenant, user), totals) in adjustments {
                    tenants.push(tenant);
                    users.push(user);
                    tokens.push(totals.tokens);
                    cost_cents.push(totals.cost_cents);
                    requests.push(totals.requests);
                }
                sqlx::query(
                    "WITH ordered_adjustments AS MATERIALIZED (
                        SELECT tenant_id, user_id, tokens, cost_cents, requests
                        FROM UNNEST($1::text[], $2::text[], $3::bigint[], $4::bigint[], $5::bigint[])
                            AS t(tenant_id, user_id, tokens, cost_cents, requests)
                        ORDER BY tenant_id, user_id
                    )
                    UPDATE user_quotas AS uq
                    SET current_daily_tokens = uq.current_daily_tokens + adj.tokens,
                        current_monthly_tokens = uq.current_monthly_tokens + adj.tokens,
                        current_monthly_cost_cents = uq.current_monthly_cost_cents + adj.cost_cents,
                        current_daily_requests = uq.current_daily_requests + adj.requests,
                        updated_at = CURRENT_TIMESTAMP
                    FROM ordered_adjustments AS adj
                    WHERE uq.tenant_id = adj.tenant_id
                      AND uq.user_id = adj.user_id",
                )
                .bind(&tenants)
                .bind(&users)
                .bind(&tokens)
                .bind(&cost_cents)
                .bind(&requests)
                .execute(&mut **tx)
                .await?;
            }
        }
        AccountingStage::DailyAggregates | AccountingStage::HourlyAggregates => {
            let records: Vec<_> = accepted
                .iter()
                .map(UsageRecord::accounting_record)
                .collect::<Result<_, _>>()?;
            let granularity = if stage == AccountingStage::DailyAggregates {
                Granularity::Day
            } else {
                Granularity::Hour
            };
            apply_usage_aggregates_for_granularity(tx, &records, granularity).await?;
        }
        AccountingStage::RequestTraces => unreachable!(),
    }
    Ok(accepted)
}
/// Failure identity is deterministic even for an unkeyed, manual-only receipt.
pub fn failure_id(stage: AccountingStage, record: &UsageRecord) -> String {
    format!(
        "usage-failed:{:x}",
        Sha256::digest(
            receipt_id(stage, record)
                .unwrap_or_else(|_| format!("{}:{}", stage.name(), digest(record)))
                .as_bytes()
        )
    )
}
/// Persist only a bounded error classification, never driver messages or credentials.
/// Unknown commits and non-transactional trace writes remain manual reconciliation.
pub fn failure_payload(
    stage: AccountingStage,
    record: &UsageRecord,
    error: &UsageRecorderError,
) -> UsageFutureResult<Value> {
    let unknown_commit = matches!(error, UsageRecorderError::CommitUncertain(_));
    Ok(
        json!({"event":"usage_accounting_reconciliation_required","version":1,"stage":stage.name(),"error_type":error.kind(),"commit_unknown":unknown_commit,"replay_safe":!unknown_commit && stage != AccountingStage::RequestTraces && record.identity().is_some(),"record":record}),
    )
}

/// Merge only quarantine flags. The first receipt remains the payload authority;
/// uncertainty is sticky and a prohibited replay can never become permitted.
/// Missing or malformed flags fail closed rather than restoring replay authority.
pub(super) fn merge_failure_quarantine(
    stored: &Value,
    incoming: &Value,
) -> UsageFutureResult<Value> {
    if !stored.is_object()
        || !incoming.is_object()
        || stored["event"] != "usage_accounting_reconciliation_required"
        || incoming["event"] != stored["event"]
        || stored["version"] != 1
        || incoming["version"] != stored["version"]
        || incoming["stage"] != stored["stage"]
    {
        return Err(UsageRecorderError::InvalidAccountingDelta);
    }
    let unknown = stored["commit_unknown"] != false || incoming["commit_unknown"] != false;
    let safe = !unknown && stored["replay_safe"] == true && incoming["replay_safe"] == true;
    let mut result = stored.clone();
    result["commit_unknown"] = json!(unknown);
    result["replay_safe"] = json!(safe);
    Ok(result)
}

impl PgUsagePersistence {
    /// Trusted reconciliation operation scoped to the caller's verified tenant.
    /// The failed receipt, authoritative applied receipt, mutation and replay mark
    /// share one transaction. There is no automatic retry on commit uncertainty.
    pub async fn replay_accounting_failure(
        &self,
        event_id: &str,
        expected_tenant: &str,
    ) -> UsageFutureResult<StageStatus> {
        if expected_tenant.is_empty() || !event_id.starts_with("usage-failed:") {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        let mut tx = self.pool.begin().await?;
        let row: Option<(String,Value)> = sqlx::query_as("SELECT status,metadata FROM billing_events WHERE event_id=$1 AND tenant_id=$2 FOR UPDATE")
            .bind(event_id).bind(expected_tenant).fetch_optional(&mut *tx).await?;
        let Some((status, payload)) = row else {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        };
        if status == "reconciliation_replayed" {
            return Ok(StageStatus::Skipped);
        }
        if status != "reconciliation_required"
            || payload["event"] != "usage_accounting_reconciliation_required"
            || payload["version"] != 1
            || payload["replay_safe"] != true
            || payload["commit_unknown"] != false
        {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        let stage = match payload["stage"].as_str() {
            Some("quota_counters") => AccountingStage::QuotaCounters,
            Some("daily_aggregates") => AccountingStage::DailyAggregates,
            Some("hourly_aggregates") => AccountingStage::HourlyAggregates,
            _ => return Err(UsageRecorderError::InvalidAccountingDelta),
        };
        let record: UsageRecord = serde_json::from_value(payload["record"].clone())
            .map_err(|_| UsageRecorderError::InvalidAccountingDelta)?;
        if record.tenant_id != expected_tenant
            || record.identity().is_none()
            || failure_id(stage, &record) != event_id
        {
            return Err(UsageRecorderError::InvalidAccountingDelta);
        }
        apply_in_transaction(&mut tx, stage, &[record]).await?;
        sqlx::query("UPDATE billing_events SET status='reconciliation_replayed',metadata=metadata||jsonb_build_object('replayed_at',CURRENT_TIMESTAMP) WHERE event_id=$1 AND tenant_id=$2")
            .bind(event_id).bind(expected_tenant).execute(&mut *tx).await?;
        tx.commit()
            .await
            .map_err(UsageRecorderError::CommitUncertain)?;
        Ok(StageStatus::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record() -> UsageRecord {
        let mut r = UsageRecord::new(
            "tenant-a",
            "user-a",
            "model-a",
            DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
        );
        r.request_id = "request-a".into();
        r.service_id = "service-a".into();
        r.input_tokens = 10;
        r
    }
    #[test]
    fn exact_observation_stage_and_tenant_are_bound_to_receipt() {
        let r = record();
        let stage = AccountingStage::QuotaCounters;
        assert_eq!(
            receipt_id(stage, &r).unwrap(),
            receipt_id(stage, &r.clone()).unwrap()
        );
        assert_ne!(
            receipt_id(stage, &r).unwrap(),
            receipt_id(AccountingStage::DailyAggregates, &r).unwrap()
        );
        let mut other = r.clone();
        other.tenant_id = "tenant-b".into();
        assert_ne!(
            receipt_id(stage, &r).unwrap(),
            receipt_id(stage, &other).unwrap()
        );
        let restored: UsageRecord =
            serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(r, restored);
    }
    #[test]
    fn equal_deltas_from_distinct_cumulative_observations_do_not_collide() {
        let first = record();
        let mut second = first.clone();
        second.input_tokens += 1;
        let mut a = first.clone();
        let mut b = second.clone();
        a.metadata
            .insert(OBSERVATION.into(), json!("attacker-selected"));
        bind_observation(&mut a, &first);
        bind_observation(&mut b, &second);
        a.input_tokens = 1;
        b.input_tokens = 1;
        assert_ne!(
            receipt_id(AccountingStage::QuotaCounters, &a).unwrap(),
            receipt_id(AccountingStage::QuotaCounters, &b).unwrap()
        );
        assert_eq!(a.metadata[OBSERVATION], digest(&first));
    }
    #[test]
    fn uncertain_trace_and_unkeyed_failures_are_manual_and_errors_are_sanitized() {
        let r = record();
        let stage = AccountingStage::QuotaCounters;
        let failure = UsageRecorderError::Collaborator("private-backend-credential".into());
        let safe = failure_payload(stage, &r, &failure).unwrap();
        assert_eq!(safe["replay_safe"], true);
        assert!(!safe.to_string().contains("private-backend-credential"));
        let uncertain = failure_payload(
            stage,
            &r,
            &UsageRecorderError::CommitUncertain(sqlx::Error::PoolClosed),
        )
        .unwrap();
        assert_eq!(uncertain["commit_unknown"], true);
        assert_eq!(uncertain["replay_safe"], false);
        assert_eq!(
            failure_payload(AccountingStage::RequestTraces, &r, &failure).unwrap()["replay_safe"],
            false
        );
        let mut unkeyed = r.clone();
        unkeyed.request_id.clear();
        assert_eq!(
            failure_payload(stage, &unkeyed, &failure).unwrap()["replay_safe"],
            false
        );
        assert_eq!(failure_id(stage, &r), failure_id(stage, &r));
    }
}

#[cfg(test)]
mod quarantine_conflict_tests {
    use super::*;
    fn payload(unknown: bool, safe: bool) -> Value {
        json!({"event":"usage_accounting_reconciliation_required","version":1,"stage":"quota_counters","commit_unknown":unknown,"replay_safe":safe,"record":{"tenant_id":"tenant-a","request_id":"same-observation"},"error_type":"original-classification"})
    }
    #[test]
    fn safe_then_uncertain_then_safe_never_restores_replay_authority() {
        let safe = payload(false, true);
        let uncertain = payload(true, false);
        // Old SQL retained `safe` verbatim on conflict, so the persisted authority
        // stayed replay_safe=true. Exercise the actual production merge instead.
        let merged = merge_failure_quarantine(&safe, &uncertain).unwrap();
        assert_eq!(merged["commit_unknown"], true);
        assert_eq!(merged["replay_safe"], false);
        assert_eq!(merge_failure_quarantine(&merged, &safe).unwrap(), merged);
        assert_eq!(merged["record"], safe["record"]);
        assert_eq!(merged["error_type"], safe["error_type"]);
    }
    #[test]
    fn merge_is_monotonic_idempotent_and_order_independent_for_all_flag_pairs() {
        for old_unknown in [false, true] {
            for old_safe in [false, true] {
                for new_unknown in [false, true] {
                    for new_safe in [false, true] {
                        let old = payload(old_unknown, old_safe);
                        let new = payload(new_unknown, new_safe);
                        let actual = merge_failure_quarantine(&old, &new).unwrap();
                        assert_eq!(actual["commit_unknown"], old_unknown || new_unknown);
                        assert_eq!(
                            actual["replay_safe"],
                            !old_unknown && !new_unknown && old_safe && new_safe
                        );
                        assert_eq!(actual, merge_failure_quarantine(&new, &old).unwrap());
                        assert_eq!(actual, merge_failure_quarantine(&actual, &new).unwrap());
                    }
                }
            }
        }
    }
    #[test]
    fn malformed_flags_fail_closed_and_unrelated_receipts_are_rejected() {
        let safe = payload(false, true);
        for bad in [Value::Null, json!("false"), json!(0)] {
            let mut unknown = safe.clone();
            unknown["commit_unknown"] = bad.clone();
            let merged = merge_failure_quarantine(&safe, &unknown).unwrap();
            assert_eq!(merged["commit_unknown"], true);
            assert_eq!(merged["replay_safe"], false);
            let mut unsafe_payload = safe.clone();
            unsafe_payload["replay_safe"] = bad;
            assert_eq!(
                merge_failure_quarantine(&safe, &unsafe_payload).unwrap()["replay_safe"],
                false
            );
        }
        let mut wrong = safe.clone();
        wrong["stage"] = json!("hourly_aggregates");
        assert!(merge_failure_quarantine(&safe, &wrong).is_err());
        assert!(merge_failure_quarantine(&Value::Null, &safe).is_err());
    }
}

#[cfg(test)]
#[path = "usage_stage_receipts_tests.rs"]
mod batch_tests;
