use super::*;
use std::path::Path;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

async fn set_file(pool: &PgPool, id: i64, path: &Path, rejected: bool) {
    let identity = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    sqlx::query("UPDATE images SET local_path = $1, local_file_identity = $2, decision_rejected = $3, decision_json = $4 WHERE id = $5")
        .bind(path.to_str().unwrap())
        .bind(identity.to_str().unwrap())
        .bind(i64::from(rejected))
        .bind(rejected.then(|| serde_json::to_string(&rejected_gc::decision()).unwrap()))
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

fn test_url(schema: &str) -> Secret {
    Secret::new(schema_url(
        &std::env::var("FAUNA_SCAN_TEST_POSTGRES_URL").unwrap(),
        schema,
    ))
}

#[tokio::test]
#[ignore = "requires FAUNA_SCAN_TEST_POSTGRES_URL"]
async fn postgres_rejected_file_retention() {
    let (pool, schema) = setup_test_schema("rejected_file_retention", 4).await;
    let store = PostgresDataStore::connect(&test_url(&schema), 4)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let camera = insert_camera(&pool, 1, "103").await;
    let [reject, negative] = rejected_gc::check_retention(
        &store.ops(),
        dir.path(),
        async |path, capture, status, rejected, wildlife| {
            let id = insert_image(&pool, camera, "103", capture, "downloaded", status).await;
            set_file(&pool, id, path, rejected).await;
            if let Some(wildlife) = wildlife {
                insert_classification_with_flags(
                    &pool, id, "vision", "v1", capture, wildlife, wildlife,
                )
                .await;
            }
            ImageId::new(id)
        },
    )
    .await;
    let retained_identities: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM images WHERE id IN ($1, $2) AND local_file_identity IS NOT NULL",
    )
    .bind(reject.get())
    .bind(negative.get())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retained_identities, 0);
    drop_schema(&pool, &schema).await;
}

async fn seed_reject(pool: &PgPool, path: &Path) -> ImageId {
    let camera = insert_camera(pool, 1, "103").await;
    let id = insert_image(pool, camera, "103", rejected_gc::OLD, "downloaded", "done").await;
    std::fs::write(path, b"image").unwrap();
    set_file(pool, id, path, true).await;
    ImageId::new(id)
}

#[tokio::test]
#[ignore = "requires FAUNA_SCAN_TEST_POSTGRES_URL"]
async fn postgres_requeue_wins_before_unlink() {
    let (pool, schema) = setup_test_schema("requeue_wins_before_unlink", 4).await;
    let store = PostgresDataStore::connect(&test_url(&schema), 4)
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reject.jpg");
    let id = seed_reject(&pool, &path).await;
    rejected_gc::check_requeue_wins(&store.ops(), id, &path).await;
    drop_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires FAUNA_SCAN_TEST_POSTGRES_URL"]
async fn postgres_gc_claim_blocks_requeue_through_unlink() {
    let (pool, schema) = setup_test_schema("gc_claim_blocks_requeue", 4).await;
    let store = PostgresDataStore::connect(&test_url(&schema), 4)
        .await
        .unwrap();
    let requeue_store = PostgresDataStore::connect(&test_url(&schema), 1)
        .await
        .unwrap();
    let requeue_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(requeue_store.pool())
        .await
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reject.jpg");
    let id = seed_reject(&pool, &path).await;
    let now = rejected_gc::now();
    let candidate = GarbageCollectionCandidate {
        image_id: id,
        local_path: path.clone(),
    };
    let (checked, ready) = oneshot::channel();
    let (release, proceed) = oneshot::channel();
    let ops = store.ops();
    let gc_ops = ops.clone();
    let output = dir.path().to_path_buf();
    let gc = tokio::spawn(async move {
        let unlink_path = candidate.local_path.clone();
        gc_ops
            .with_gc_candidate(
                &candidate,
                &now,
                Some(&candidate.local_path),
                Box::new(move || {
                    Box::pin(async move {
                        // We are past the final eligibility check, but have not unlinked yet.
                        checked.send(()).unwrap();
                        proceed.await.unwrap();
                        fauna_scan::filesystem::remove_managed_image_file(&output, &unlink_path)
                            .await?;
                        Ok(GcOutcome::Removed)
                    })
                }),
            )
            .await
    });
    timeout(Duration::from_secs(5), ready)
        .await
        .unwrap()
        .unwrap();

    let requeue_ops = requeue_store.ops();
    let requeue = requeue_ops.requeue_decision_rejected(None, &now);
    tokio::pin!(requeue);
    let wait_until_blocked = async {
        loop {
            let blocked: bool = sqlx::query_scalar("SELECT cardinality(pg_blocking_pids($1)) > 0")
                .bind(requeue_pid)
                .fetch_one(&pool)
                .await
                .unwrap();
            if blocked {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        result = &mut requeue => panic!("requeue finished before GC could unlink: {result:?}"),
        result = timeout(Duration::from_secs(5), wait_until_blocked) => result.expect("requeue must wait for GC"),
    }
    assert!(path.exists());
    release.send(()).unwrap();
    assert_eq!(gc.await.unwrap().unwrap(), GcOutcome::Removed);
    assert_eq!(requeue.await.unwrap(), 0);
    assert!(!path.exists());
    let image = ops.get_image(id).await.unwrap();
    assert!(image.local_path.is_none());
    assert!(image.decision_rejected);
    assert_eq!(image.processing_status, ProcessingStatus::Done);
    drop_schema(&pool, &schema).await;
}
