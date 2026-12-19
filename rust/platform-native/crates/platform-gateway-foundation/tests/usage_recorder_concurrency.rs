use ai_platform_gateway_foundation::{
    pricing_receipt::build_pricing_snapshot,
    usage_recorder::{
        AccountingStage, PersistedUsage, RecorderConfig, StageStatus, UsageEventPublisher,
        UsageFuture, UsagePersistence, UsageRecord, UsageRecorder, UsageRecorderError,
        UsageSnapshotResolver,
    },
};
use serde_json::Value;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Barrier, Notify, Semaphore};

fn sample_snapshot(input_price: &str, output_price: &str) -> Value {
    build_pricing_snapshot(
        "tenant-1",
        "openai",
        "gpt-4o",
        input_price,
        output_price,
        "tenant_model",
    )
    .unwrap()
    .to_value()
}

fn sample_record(request_id: &str, input_tokens: i64, status: &str) -> UsageRecord {
    let mut record = UsageRecord::new("tenant-1", "user-1", "gpt-4o", chrono::Utc::now());
    record.provider = "openai".into();
    record.request_id = request_id.into();
    record.service_id = "svc-1".into();
    record.request_type = "chat".into();
    record.status = status.into();
    record.input_tokens = input_tokens;
    record.output_tokens = 0;
    record
}

struct BarrierDelayedResolver {
    barrier: Arc<Barrier>,
    delay: Duration,
    snapshot: Value,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl UsageSnapshotResolver for BarrierDelayedResolver {
    fn resolve<'a>(&'a self, _: &'a UsageRecord) -> UsageFuture<'a, Value> {
        Box::pin(async move {
            let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(current, Ordering::SeqCst);
            self.barrier.wait().await;
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(self.snapshot.clone())
        })
    }
}

#[tokio::test]
async fn concurrent_record_with_resolver_distinct_identities_run_in_parallel() {
    const N: usize = 6;
    let delay = Duration::from_millis(50);
    let resolver = Arc::new(BarrierDelayedResolver {
        barrier: Arc::new(Barrier::new(N)),
        delay,
        snapshot: sample_snapshot("0.001", "0.002"),
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    });
    let recorder = Arc::new(UsageRecorder::new(
        None,
        RecorderConfig {
            buffer_size: 100,
            ..Default::default()
        },
    ));

    let started = Instant::now();
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let recorder = recorder.clone();
        let resolver = resolver.clone();
        handles.push(tokio::spawn(async move {
            recorder
                .record_with_resolver(
                    sample_record(&format!("req-{i}"), 1000, "success"),
                    resolver,
                )
                .await
        }));
    }

    for handle in handles {
        let result = tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("concurrent record_with_resolver stalled behind lock")
            .unwrap();
        assert!(result.unwrap().is_none());
    }

    let elapsed = started.elapsed();
    assert_eq!(resolver.max_in_flight.load(Ordering::SeqCst), N);
    assert!(
        elapsed < delay * (N as u32),
        "expected parallel resolution in near-constant time, took {elapsed:?}"
    );
    assert_eq!(recorder.buffered_len().await, N);
}

struct GatedPersistence {
    upsert_entered: Notify,
    upsert_gate: Semaphore,
    post_write_entered: Notify,
    post_write_gate: Semaphore,
    gate_first_only: bool,
    upsert_calls: AtomicUsize,
    post_write_calls: AtomicUsize,
    persisted: Mutex<Vec<UsageRecord>>,
}

impl GatedPersistence {
    fn new(gate_first_only: bool) -> Arc<Self> {
        Arc::new(Self {
            upsert_entered: Notify::new(),
            upsert_gate: Semaphore::new(0),
            post_write_entered: Notify::new(),
            post_write_gate: Semaphore::new(0),
            gate_first_only,
            upsert_calls: AtomicUsize::new(0),
            post_write_calls: AtomicUsize::new(0),
            persisted: Mutex::new(Vec::new()),
        })
    }
}

impl UsagePersistence for GatedPersistence {
    fn upsert_raw<'a>(
        &'a self,
        records: &'a [UsageRecord],
    ) -> UsageFuture<'a, Vec<PersistedUsage>> {
        Box::pin(async move {
            let call = self.upsert_calls.fetch_add(1, Ordering::SeqCst);
            if !self.gate_first_only || call == 0 {
                self.upsert_entered.notify_one();
                self.upsert_gate.acquire().await.unwrap().forget();
            }
            self.persisted.lock().unwrap().extend_from_slice(records);
            Ok(records
                .iter()
                .map(|r| PersistedUsage {
                    inserted: call == 0,
                    tenant_id: r.tenant_id.clone(),
                    request_id_key: r.request_id.clone(),
                    service_id_key: r.service_id.clone(),
                    request_type_key: r.request_type.clone(),
                })
                .collect())
        })
    }

    fn post_write<'a>(
        &'a self,
        stage: AccountingStage,
        _: &'a [UsageRecord],
    ) -> UsageFuture<'a, StageStatus> {
        Box::pin(async move {
            if stage == AccountingStage::QuotaCounters {
                let call = self.post_write_calls.fetch_add(1, Ordering::SeqCst);
                if !self.gate_first_only || call == 0 {
                    self.post_write_entered.notify_one();
                    self.post_write_gate.acquire().await.unwrap().forget();
                }
            }
            Ok(StageStatus::Applied)
        })
    }

    fn reconcile<'a>(
        &'a self,
        _: AccountingStage,
        _: &'a [UsageRecord],
        _: &'a UsageRecorderError,
    ) -> UsageFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn concurrent_record_priced_and_snapshot_do_not_stall_during_flush() {
    let persistence = GatedPersistence::new(true);
    let recorder = Arc::new(UsageRecorder::new(
        Some(persistence.clone()),
        RecorderConfig {
            buffer_size: 100,
            ..Default::default()
        },
    ));
    let snapshot = sample_snapshot("0.001", "0.002");

    recorder
        .record_priced(sample_record("req-initial", 1000, "success"))
        .await;

    let flush_task = tokio::spawn({
        let recorder = recorder.clone();
        async move { recorder.flush().await }
    });
    persistence.upsert_entered.notified().await;

    // While upsert_raw is blocked, record_priced and record_with_snapshot must not stall.
    let priced_res = tokio::time::timeout(
        Duration::from_millis(100),
        recorder.record_priced(sample_record("req-during-upsert-1", 1000, "success")),
    )
    .await
    .expect("record_priced stalled during upsert_raw");
    assert!(priced_res.is_none());

    let snap_res = tokio::time::timeout(
        Duration::from_millis(100),
        recorder.record_with_snapshot(
            sample_record("req-during-upsert-2", 1000, "success"),
            &snapshot,
        ),
    )
    .await
    .expect("record_with_snapshot stalled during upsert_raw")
    .unwrap();
    assert!(snap_res.is_none());

    // Release upsert_raw and wait for post_write to block.
    persistence.upsert_gate.add_permits(1);
    persistence.post_write_entered.notified().await;

    let priced_during_post = tokio::time::timeout(
        Duration::from_millis(100),
        recorder.record_priced(sample_record("req-during-post-write", 1000, "success")),
    )
    .await
    .expect("record_priced stalled during post_write");
    assert!(priced_during_post.is_none());

    // Release post_write and finish first flush.
    persistence.post_write_gate.add_permits(1);
    let first_report = flush_task.await.unwrap();
    assert_eq!(first_report.accepted, 1);

    // Second flush persists the 3 records enqueued while the first flush was active.
    let second_report = recorder.flush().await;
    assert_eq!(second_report.attempted, 3);
    assert_eq!(persistence.persisted.lock().unwrap().len(), 4);
}

struct BarrierPublisher {
    barrier: Option<Arc<Barrier>>,
    delay: Duration,
    fail: AtomicBool,
    calls: AtomicUsize,
    in_flight: AtomicUsize,
    max_in_flight: AtomicUsize,
}

impl UsageEventPublisher for BarrierPublisher {
    fn publish<'a>(&'a self, _: &'a UsageRecord) -> UsageFuture<'a, ()> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let current = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_in_flight.fetch_max(current, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            tokio::time::sleep(self.delay).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.fail.load(Ordering::SeqCst) {
                Err(UsageRecorderError::Collaborator("bus down".into()))
            } else {
                Ok(())
            }
        })
    }
}

#[tokio::test]
async fn concurrent_publish_runs_in_parallel_and_latches_permanently_on_error() {
    const N: usize = 6;
    let delay = Duration::from_millis(50);
    let publisher = Arc::new(BarrierPublisher {
        barrier: Some(Arc::new(Barrier::new(N))),
        delay,
        fail: AtomicBool::new(false),
        calls: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    });
    let recorder = Arc::new(
        UsageRecorder::new(
            None,
            RecorderConfig {
                buffer_size: 100,
                ..Default::default()
            },
        )
        .with_publisher(publisher.clone()),
    );

    let started = Instant::now();
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let recorder = recorder.clone();
        handles.push(tokio::spawn(async move {
            recorder
                .record_priced(sample_record(&format!("pub-{i}"), 100, "success"))
                .await
        }));
    }
    for handle in handles {
        tokio::time::timeout(Duration::from_secs(2), handle)
            .await
            .expect("concurrent publish stalled behind mutex")
            .unwrap();
    }
    let elapsed = started.elapsed();
    assert_eq!(publisher.max_in_flight.load(Ordering::SeqCst), N);
    assert!(
        elapsed < delay * (N as u32),
        "expected parallel publishes in near-constant time, took {elapsed:?}"
    );

    // Verify permanent failure latch with a non-barrier publisher.
    let latch_publisher = Arc::new(BarrierPublisher {
        barrier: None,
        delay: Duration::ZERO,
        fail: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
        in_flight: AtomicUsize::new(0),
        max_in_flight: AtomicUsize::new(0),
    });
    let latch_recorder = UsageRecorder::new(
        None,
        RecorderConfig {
            buffer_size: 100,
            ..Default::default()
        },
    )
    .with_publisher(latch_publisher.clone());

    latch_recorder
        .record_priced(sample_record("fail-1", 100, "success"))
        .await;
    assert_eq!(latch_publisher.calls.load(Ordering::SeqCst), 1);

    latch_publisher.fail.store(false, Ordering::SeqCst);
    latch_recorder
        .record_priced(sample_record("after-latch", 100, "success"))
        .await;
    assert_eq!(
        latch_publisher.calls.load(Ordering::SeqCst),
        1,
        "publish_failed must remain permanently latched after first error"
    );
}

struct RacingSameIdentityResolver {
    barrier: Arc<Barrier>,
    second_gate: Arc<Notify>,
    first_snapshot: Value,
    second_snapshot: Value,
}

impl UsageSnapshotResolver for RacingSameIdentityResolver {
    fn resolve<'a>(&'a self, record: &'a UsageRecord) -> UsageFuture<'a, Value> {
        let is_first = record.input_tokens == 1000;
        Box::pin(async move {
            self.barrier.wait().await;
            if is_first {
                Ok(self.first_snapshot.clone())
            } else {
                self.second_gate.notified().await;
                Ok(self.second_snapshot.clone())
            }
        })
    }
}

struct CapturingPublisher {
    published: Mutex<Vec<UsageRecord>>,
}

impl UsageEventPublisher for CapturingPublisher {
    fn publish<'a>(&'a self, record: &'a UsageRecord) -> UsageFuture<'a, ()> {
        Box::pin(async move {
            self.published.lock().unwrap().push(record.clone());
            Ok(())
        })
    }
}

#[tokio::test]
async fn concurrent_record_with_resolver_same_identity_freezes_first_receipt() {
    let first_snapshot = sample_snapshot("0.001", "0.002");
    let second_snapshot = sample_snapshot("0.009", "0.018");
    let second_gate = Arc::new(Notify::new());
    let resolver = Arc::new(RacingSameIdentityResolver {
        barrier: Arc::new(Barrier::new(2)),
        second_gate: second_gate.clone(),
        first_snapshot: first_snapshot.clone(),
        second_snapshot,
    });
    let publisher = Arc::new(CapturingPublisher {
        published: Mutex::new(Vec::new()),
    });
    let persistence = GatedPersistence::new(false);
    persistence.upsert_gate.add_permits(10);
    persistence.post_write_gate.add_permits(10);

    let recorder = Arc::new(
        UsageRecorder::new(
            Some(persistence.clone()),
            RecorderConfig {
                buffer_size: 100,
                ..Default::default()
            },
        )
        .with_publisher(publisher.clone()),
    );

    let first_task = tokio::spawn({
        let recorder = recorder.clone();
        let resolver = resolver.clone();
        async move {
            recorder
                .record_with_resolver(sample_record("same-req", 1000, "pending"), resolver)
                .await
        }
    });
    let second_task = tokio::spawn({
        let recorder = recorder.clone();
        let resolver = resolver.clone();
        async move {
            recorder
                .record_with_resolver(sample_record("same-req", 2000, "success"), resolver)
                .await
        }
    });

    // First task finishes and freezes first_snapshot in buffer; then release second task.
    first_task.await.unwrap().unwrap();
    second_gate.notify_one();
    second_task.await.unwrap().unwrap();

    // Both published observations must carry the first frozen snapshot.
    let published = publisher.published.lock().unwrap().clone();
    assert_eq!(published.len(), 2);
    for rec in &published {
        assert_eq!(rec.metadata["pricing_snapshot"], first_snapshot);
    }
    let second_pub = published.iter().find(|r| r.input_tokens == 2000).unwrap();
    // 2000 tokens * $0.001/1K = $0.002 = 0.2 cents = 2000 microcents (not 18000 from $0.009).
    assert_eq!(second_pub.input_cost_cents, 2000);

    recorder.flush().await;
    let persisted = persistence.persisted.lock().unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].metadata["pricing_snapshot"], first_snapshot);
    assert_eq!(persisted[0].input_cost_cents, 2000);
}

struct CountingResolver {
    calls: AtomicUsize,
    snapshot: Value,
}

impl UsageSnapshotResolver for CountingResolver {
    fn resolve<'a>(&'a self, _: &'a UsageRecord) -> UsageFuture<'a, Value> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.snapshot.clone())
        })
    }
}

#[tokio::test]
async fn observation_arriving_mid_flush_reuses_inflight_receipt() {
    let first_snapshot = sample_snapshot("0.001", "0.002");
    let new_snapshot = sample_snapshot("0.009", "0.018");
    let persistence = GatedPersistence::new(true);
    let publisher = Arc::new(CapturingPublisher {
        published: Mutex::new(Vec::new()),
    });
    let recorder = Arc::new(
        UsageRecorder::new(
            Some(persistence.clone()),
            RecorderConfig {
                buffer_size: 100,
                ..Default::default()
            },
        )
        .with_publisher(publisher.clone()),
    );

    // Enqueue first pending observation with first_snapshot.
    recorder
        .record_with_snapshot(
            sample_record("req-inflight", 1000, "pending"),
            &first_snapshot,
        )
        .await
        .unwrap();

    // Start flush and block inside upsert_raw (buffer is drained, receipt is in_flight).
    let flush_task = tokio::spawn({
        let recorder = recorder.clone();
        async move { recorder.flush().await }
    });
    persistence.upsert_entered.notified().await;

    let resolver = Arc::new(CountingResolver {
        calls: AtomicUsize::new(0),
        snapshot: new_snapshot.clone(),
    });
    // Mid-flush observation arrives during upsert_raw: must reuse in_flight receipt without calling resolver.
    tokio::time::timeout(
        Duration::from_millis(100),
        recorder.record_with_resolver(
            sample_record("req-inflight", 2000, "success"),
            resolver.clone(),
        ),
    )
    .await
    .expect("record_with_resolver stalled during upsert_raw")
    .unwrap();
    assert_eq!(
        resolver.calls.load(Ordering::SeqCst),
        0,
        "resolver must not be called when in-flight receipt exists"
    );

    // Release upsert_raw and block inside post_write; another observation must still reuse receipt.
    persistence.upsert_gate.add_permits(1);
    persistence.post_write_entered.notified().await;

    tokio::time::timeout(
        Duration::from_millis(100),
        recorder.record_with_resolver(
            sample_record("req-inflight", 3000, "success"),
            resolver.clone(),
        ),
    )
    .await
    .expect("record_with_resolver stalled during post_write")
    .unwrap();
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 0);

    // Release post_write and finish first flush, then flush the buffered updates.
    persistence.post_write_gate.add_permits(1);
    flush_task.await.unwrap();
    recorder.flush().await;

    let published = publisher.published.lock().unwrap();
    assert_eq!(published.len(), 3);
    assert_eq!(published[1].metadata["pricing_snapshot"], first_snapshot);
    assert_eq!(published[1].input_cost_cents, 2000);
    assert_eq!(published[2].metadata["pricing_snapshot"], first_snapshot);
    assert_eq!(published[2].input_cost_cents, 3000);

    let persisted = persistence.persisted.lock().unwrap();
    assert_eq!(persisted.len(), 2);
    assert_eq!(persisted[1].metadata["pricing_snapshot"], first_snapshot);
    assert_eq!(persisted[1].input_cost_cents, 3000);
}
