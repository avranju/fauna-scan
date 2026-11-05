use super::*;
use fauna_scan::database::models::ClassificationInput;
use fauna_scan::decision::DecisionRecord;

#[tokio::test]
#[ignore = "requires FAUNA_SCAN_TEST_POSTGRES_URL"]
async fn postgres_decision_persistence_reprocessing_and_generation_guards() {
    let (pool, schema) = setup_test_schema("decision_filter", 4).await;
    let base_url = std::env::var("FAUNA_SCAN_TEST_POSTGRES_URL").unwrap();
    let store = PostgresDataStore::connect(&Secret::new(schema_url(&base_url, &schema)), 4)
        .await
        .unwrap();
    let ops = store.ops();
    let camera = insert_camera(&pool, 1, "103").await;
    let image_id = insert_image(
        &pool,
        camera,
        "103",
        "2026-01-01T00:00:00Z",
        "downloaded",
        "new",
    )
    .await;
    sqlx::query("UPDATE images SET local_path = '/retained/image.jpg' WHERE id = $1")
        .bind(image_id)
        .execute(&pool)
        .await
        .unwrap();
    let id = ImageId::new(image_id);
    let now = Timestamp::new(Utc::now());
    let lease = Timestamp::new(Utc::now() + chrono::Duration::minutes(5));
    let claim = ops
        .claim_next_processing(&now, &lease)
        .await
        .unwrap()
        .unwrap();
    let rejected = DecisionRecord {
        probability: 0.6,
        threshold: 0.6,
        model: "first-presence-model".into(),
        prompt: "Actual fauna?".into(),
        rejected: true,
        processing_generation: claim.generation,
        request_started_at: now,
        request_completed_at: now,
    };
    let mut wrong = rejected.clone();
    wrong.processing_generation += 1;
    assert!(ops.record_decision(id, &wrong).await.is_err());
    ops.record_decision(id, &rejected).await.unwrap();
    assert!(ops.record_decision(id, &rejected).await.is_err());
    let image = ops.get_image(id).await.unwrap();
    assert_eq!(image.decision, Some(rejected.clone()));
    assert!(image.decision_rejected);
    assert_eq!(image.processing_status, ProcessingStatus::Done);
    let detail = ops.web_image_detail(id).await.unwrap().unwrap();
    assert_eq!(detail.decision, Some(rejected.clone()));
    assert!(detail.decision_rejected);
    assert!(detail.classifications.is_empty());
    assert_eq!(
        ops.operational_summary()
            .await
            .unwrap()
            .classifications_completed,
        0
    );
    let cutoff = Timestamp::new(Utc::now() + chrono::Duration::days(1));
    assert!(
        ops.garbage_collection_candidates(&cutoff, None, 10)
            .await
            .unwrap()
            .is_empty()
    );
    // Concurrent administrative requeues must not reset an image twice.
    let (a, b) = tokio::join!(
        ops.requeue_decision_rejected(Some(id), &now),
        ops.requeue_decision_rejected(None, &now)
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    let queued = ops.get_image(id).await.unwrap();
    assert_eq!(queued.decision, Some(rejected));
    assert!(!queued.decision_rejected);
    assert_eq!(queued.processing_attempts, 0);
    let claim = ops
        .claim_next_processing(&now, &lease)
        .await
        .unwrap()
        .unwrap();
    let accepted = DecisionRecord {
        probability: 0.6,
        threshold: 0.5,
        model: "second-presence-model".into(),
        prompt: "Actual fauna?".into(),
        rejected: false,
        processing_generation: claim.generation,
        request_started_at: now,
        request_completed_at: now,
    };
    ops.record_decision(id, &accepted).await.unwrap();
    assert_eq!(
        ops.get_image(id).await.unwrap().processing_status,
        ProcessingStatus::Processing
    );
    ops.complete_classification(
        id,
        &ClassificationInput {
            model: "vision-model".into(),
            prompt_version: "v1".into(),
            contains_wildlife: true,
            is_interesting: true,
            summary: Some("An animal".into()),
            species_json: None,
            bounding_boxes_json: None,
            confidence: Some(0.9),
            classification_json: None,
            raw_response: None,
            request_started_at: now,
            request_completed_at: now,
        },
        claim.generation,
        &now,
    )
    .await
    .unwrap();
    let image = ops.get_image(id).await.unwrap();
    assert_eq!(image.decision, Some(accepted));
    assert!(!image.decision_rejected);
    assert_eq!(image.processing_status, ProcessingStatus::Done);
    assert!(
        ops.get_classification(id, "vision-model", "v1")
            .await
            .unwrap()
            .contains_wildlife
    );
    assert_eq!(
        ops.operational_summary()
            .await
            .unwrap()
            .classifications_completed,
        1
    );
    assert_eq!(ops.requeue_decision_rejected(None, &now).await.unwrap(), 0);
    drop_schema(&pool, &schema).await;
}

#[tokio::test]
#[ignore = "requires FAUNA_SCAN_TEST_POSTGRES_URL"]
async fn sqlite_to_postgres_transfer_preserves_decision_and_rejected_state() {
    let (pool, schema) = setup_test_schema("decision_transfer", 2).await;
    let base_url = std::env::var("FAUNA_SCAN_TEST_POSTGRES_URL").unwrap();
    let url = schema_url(&base_url, &schema);
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source.db");
    let sqlite = fauna_scan::database::sqlite::SqliteDataStore::connect(&source, 2)
        .await
        .unwrap();
    let now = Timestamp::new(Utc::now());
    sqlx::query("INSERT INTO cameras (id,channel_number,primary_track_id,picture_track_id,first_seen_at,last_seen_at,created_at,updated_at) VALUES (1,1,'101','103',?1,?1,?1,?1)")
        .bind(now.to_string()).execute(sqlite.pool()).await.unwrap();
    sqlx::query("INSERT INTO images (id,image_key,camera_id,track_id,capture_start_at,playback_uri,canonical_playback_uri,download_status,local_path,discovered_at,created_at,updated_at) VALUES (1,'transfer',1,'103',?1,'http://nvr/image','http://nvr/image','downloaded','/retained/image.jpg',?1,?1,?1)")
        .bind(now.to_string()).execute(sqlite.pool()).await.unwrap();
    let lease = Timestamp::new(Utc::now() + chrono::Duration::minutes(5));
    let claim = sqlite
        .ops()
        .claim_next_processing(&now, &lease)
        .await
        .unwrap()
        .unwrap();
    let decision = DecisionRecord {
        probability: 0.3,
        threshold: 0.6,
        model: "local-model".into(),
        prompt: "Actual fauna?".into(),
        rejected: true,
        processing_generation: claim.generation,
        request_started_at: now,
        request_completed_at: now,
    };
    sqlite
        .ops()
        .record_decision(ImageId::new(1), &decision)
        .await
        .unwrap();
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_sqlite-to-pg"))
        .args(["--sqlite-path", source.to_str().unwrap(), "--pg-url", &url])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let postgres = PostgresDataStore::connect(&Secret::new(url), 2)
        .await
        .unwrap();
    let image = postgres.ops().get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(image.decision, Some(decision));
    assert!(image.decision_rejected);
    assert_eq!(image.processing_status, ProcessingStatus::Done);
    assert_eq!(
        postgres
            .ops()
            .requeue_decision_rejected(None, &now)
            .await
            .unwrap(),
        1
    );
    drop_schema(&pool, &schema).await;
}
