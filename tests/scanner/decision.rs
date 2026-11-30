//! Presence-filter integration tests exercising the real scanner and repository.
use super::*;
use fauna_scan::configuration::{Config, DecisionConfig};
use fauna_scan::decision::{DecisionClient, DecisionRecord};
use std::time::Duration;

fn filter(server: &MockServer, threshold: f64, model: &str) -> Arc<DecisionClient> {
    Arc::new(
        DecisionClient::from_config(&DecisionConfig {
            enabled: true,
            endpoint: Url::parse(&format!("{}/v1/systemone", server.uri())).unwrap(),
            model: model.to_owned(),
            threshold,
            ..Default::default()
        })
        .unwrap(),
    )
}

async fn decision_response(server: &MockServer, probability: f64) {
    Mock::given(method("POST"))
        .and(path("/v1/systemone"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"answers":{"wildlife":{"noul":probability}}})),
        )
        .mount(server)
        .await;
}

async fn vision_response(server: &MockServer, status: u16) {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(status).set_body_string(valid_openai_response()))
        .mount(server)
        .await;
}

async fn classification_count(pool: &SqlitePool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM classifications")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn boundaries_persist_decisions_without_inventing_negative_classifications() {
    for (probability, threshold) in [
        (0.0, 0.6),
        (0.59, 0.6),
        (0.6, 0.6),
        (0.60001, 0.6),
        (1.0, 0.6),
        (0.8, 0.8),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        decision_response(&server, probability).await;
        vision_response(&server, 200).await;
        let (db_path, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
        let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
        scanner.decision = Some(filter(&server, threshold, "local-presence"));
        let report = scanner.clone().execute_one_pass().await.unwrap();
        let rejected = probability <= threshold;
        assert_eq!(report.decision_rejected, u64::from(rejected));
        assert_eq!(report.completed, u64::from(!rejected));
        assert_eq!(classification_count(&pool).await, i64::from(!rejected));
        let image = ops.get_image(ImageId::new(1)).await.unwrap();
        assert_eq!(image.processing_status, ProcessingStatus::Done);
        assert_eq!(image.decision_rejected, rejected);
        let decision = image.decision.unwrap();
        assert_eq!(decision.probability, probability);
        assert_eq!(decision.threshold, threshold);
        assert_eq!(decision.model, "local-presence");
        assert_eq!(decision.rejected, rejected);
        assert_eq!(decision.processing_generation, image.processing_generation);
        assert!(decision.request_started_at <= decision.request_completed_at);
        let detail = ops
            .web_image_detail(ImageId::new(1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(detail.decision, Some(decision.clone()));
        assert_eq!(detail.decision_rejected, rejected);
        assert_eq!(detail.classifications.len(), usize::from(!rejected));
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), if rejected { 1 } else { 2 });
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["model"], "local-presence");
        assert_eq!(body["questions"]["wildlife"]["type"], "noul");
        assert_eq!(
            body["questions"]["wildlife"]["instructions"],
            decision.prompt
        );
        use base64::Engine;
        assert_eq!(
            body["images"][0],
            format!(
                "data:image/jpeg;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(minimal_jpeg())
            )
        );
        if !rejected {
            let result = ops
                .get_classification(ImageId::new(1), "test-model", "wildlife-v1")
                .await
                .unwrap();
            assert!(result.contains_wildlife);
            assert_eq!(result.summary.as_deref(), Some("A small squirrel."));
        }
        assert_eq!(
            ops.operational_summary()
                .await
                .unwrap()
                .classifications_completed,
            i64::from(!rejected)
        );
        // A fresh process must not silently re-claim a completed rejection.
        let reopened = SqliteDataStore::connect(&db_path, 2).await.unwrap();
        assert_eq!(
            reopened
                .ops()
                .get_image(ImageId::new(1))
                .await
                .unwrap()
                .decision,
            Some(decision)
        );
        assert_eq!(scanner.clone().execute_one_pass().await.unwrap().claimed, 0);
        let cutoff = Timestamp::new(Utc::now() + chrono::Duration::days(100));
        let candidates = ops
            .garbage_collection_candidates(&cutoff, None, 10)
            .await
            .unwrap();
        // Rejections only count for file retention; the accepted case is wildlife-positive.
        assert_eq!(candidates.len(), usize::from(rejected));
        assert!(image.local_path.unwrap().exists());
    }
}

#[tokio::test]
async fn failures_are_retryable_not_rejections_and_never_call_vision() {
    let responses = vec![
        ResponseTemplate::new(500),
        ResponseTemplate::new(401),
        ResponseTemplate::new(429),
        ResponseTemplate::new(302).insert_header("Location", "/chat/completions"),
        ResponseTemplate::new(200).set_body_string("not JSON"),
        ResponseTemplate::new(200).set_body_string(r#"{"answers":{"wildlife":{"noul":null}}}"#),
        ResponseTemplate::new(200).set_body_string(r#"{"answers":{"wildlife":{"noul":"0.2"}}}"#),
        ResponseTemplate::new(200).set_body_string(r#"{"answers":{"wildlife":{"noul":1.1}}}"#),
        ResponseTemplate::new(200).set_body_string(r#"{"answers":{"wildlife":{"noul":-0.1}}}"#),
        ResponseTemplate::new(200).set_body_string("x".repeat(65537)),
    ];
    for response in responses {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(response)
            .mount(&server)
            .await;
        let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
        let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
        scanner.decision = Some(filter(&server, 0.6, "local-presence"));
        let report = scanner.clone().execute_one_pass().await.unwrap();
        assert_eq!(report.retry_scheduled, 1);
        assert_eq!(report.decision_rejected, 0);
        let image = ops.get_image(ImageId::new(1)).await.unwrap();
        assert_eq!(image.processing_status, ProcessingStatus::RetryWait);
        assert!(image.decision.is_none());
        assert!(!image.decision_rejected);
        assert!(image.processing_last_error.unwrap().contains("decision"));
        assert!(image.processing_next_attempt_at.is_some());
        assert!(image.local_path.unwrap().exists());
        assert_eq!(classification_count(&pool).await, 0);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn connection_failure_and_timeout_preserve_image_for_retry() {
    for timeout in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let endpoint = if timeout {
            Mock::given(method("POST"))
                .and(path("/v1/systemone"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
                .mount(&server)
                .await;
            format!("{}/v1/systemone", server.uri())
        } else {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            drop(listener);
            format!("http://{address}/v1/systemone")
        };
        let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
        let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 2).await;
        scanner.decision = Some(Arc::new(
            DecisionClient::new(
                Url::parse(&endpoint).unwrap(),
                "local".into(),
                Duration::from_millis(100),
            )
            .unwrap(),
        ));
        let report = scanner.clone().execute_one_pass().await.unwrap();
        assert_eq!(report.retry_scheduled, 1);
        let image = ops.get_image(ImageId::new(1)).await.unwrap();
        assert_eq!(image.processing_status, ProcessingStatus::RetryWait);
        assert!(image.decision.is_none());
        assert!(!image.decision_rejected);
        assert!(image.local_path.unwrap().exists());
        assert_eq!(classification_count(&pool).await, 0);
    }
}

#[tokio::test]
async fn exhausted_decision_retries_fail_without_deleting_or_rejecting_image() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
    let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 1).await;
    scanner.decision = Some(filter(&server, 0.6, "local"));
    assert_eq!(scanner.clone().execute_one_pass().await.unwrap().failed, 1);
    let image = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(image.processing_status, ProcessingStatus::Failed);
    assert!(image.decision.is_none());
    assert!(!image.decision_rejected);
    assert!(image.local_path.unwrap().exists());
    assert_eq!(classification_count(&pool).await, 0);
}

#[tokio::test]
async fn accepted_decision_survives_vision_failure_and_retry() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    decision_response(&server, 0.9).await;
    vision_response(&server, 500).await;
    let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
    let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
    scanner.decision = Some(filter(&server, 0.6, "local"));
    assert_eq!(
        scanner
            .clone()
            .execute_one_pass()
            .await
            .unwrap()
            .retry_scheduled,
        1
    );
    let first = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(first.processing_status, ProcessingStatus::RetryWait);
    assert_eq!(first.decision.as_ref().unwrap().probability, 0.9);
    assert_eq!(classification_count(&pool).await, 0);
    sqlx::query("UPDATE images SET processing_next_attempt_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    server.reset().await;
    // A later failure to invoke the filter must not erase its earlier result.
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    assert_eq!(
        scanner
            .clone()
            .execute_one_pass()
            .await
            .unwrap()
            .retry_scheduled,
        1
    );
    assert_eq!(
        ops.get_image(ImageId::new(1)).await.unwrap().decision,
        first.decision
    );
    sqlx::query("UPDATE images SET processing_next_attempt_at = NULL")
        .execute(&pool)
        .await
        .unwrap();
    server.reset().await;
    decision_response(&server, 0.9).await;
    vision_response(&server, 200).await;
    assert_eq!(
        scanner.clone().execute_one_pass().await.unwrap().completed,
        1
    );
    let final_image = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(final_image.decision.unwrap().probability, 0.9);
    assert_eq!(classification_count(&pool).await, 1);
}

#[tokio::test]
async fn reprocessing_rejected_image_uses_new_model_threshold_and_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    decision_response(&server, 0.5).await;
    vision_response(&server, 200).await;
    let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
    let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
    scanner.decision = Some(filter(&server, 0.6, "first-model"));
    assert_eq!(
        scanner
            .clone()
            .execute_one_pass()
            .await
            .unwrap()
            .decision_rejected,
        1
    );
    let first = ops.get_image(ImageId::new(1)).await.unwrap();
    let now = Timestamp::new(Utc::now());
    assert_eq!(
        ops.requeue_decision_rejected(Some(ImageId::new(999)), &now)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        ops.requeue_decision_rejected(Some(ImageId::new(1)), &now)
            .await
            .unwrap(),
        1
    );
    assert_eq!(ops.requeue_decision_rejected(None, &now).await.unwrap(), 0);
    let queued = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(queued.processing_status, ProcessingStatus::New);
    assert_eq!(queued.processing_attempts, 0);
    assert_eq!(queued.decision, first.decision);
    assert!(!queued.decision_rejected);
    assert!(queued.processing_generation > first.processing_generation);
    let config = DecisionConfig {
        enabled: true,
        endpoint: Url::parse(&format!("{}/v1/systemone", server.uri())).unwrap(),
        model: "second-model".into(),
        threshold: 0.4,
        prompt: "Is an actual animal visible?".into(),
        ..Default::default()
    };
    scanner.decision = Some(Arc::new(DecisionClient::from_config(&config).unwrap()));
    assert_eq!(
        scanner.clone().execute_one_pass().await.unwrap().completed,
        1
    );
    let second = ops.get_image(ImageId::new(1)).await.unwrap();
    assert!(!second.decision_rejected);
    let decision = second.decision.unwrap();
    assert_eq!(decision.model, "second-model");
    assert_eq!(decision.threshold, 0.4);
    assert_eq!(decision.prompt, "Is an actual animal visible?");
    assert_eq!(classification_count(&pool).await, 1);
    assert_eq!(ops.requeue_decision_rejected(None, &now).await.unwrap(), 0);
}

#[tokio::test]
async fn disabled_configuration_restores_vision_only_pipeline_and_retains_prior_decision() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    decision_response(&server, 0.1).await;
    vision_response(&server, 200).await;
    let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
    let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
    scanner.decision = Some(filter(&server, 0.6, "local"));
    assert_eq!(
        scanner
            .clone()
            .execute_one_pass()
            .await
            .unwrap()
            .decision_rejected,
        1
    );
    let original = ops.get_image(ImageId::new(1)).await.unwrap().decision;
    ops.requeue_decision_rejected(None, &Timestamp::new(Utc::now()))
        .await
        .unwrap();
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
[general]
output_directory = {:?}
[database]
path = {:?}
[nvr]
host = "nvr.example"
port = 80
username = "user"
password = "test"
start_at = "2026-01-01T00:00:00Z"
[[classifier.endpoints]]
base_url = {:?}
model = "test-model"
[classifier.decision]
enabled = false
endpoint = "http://127.0.0.1:1/v1/systemone"
model = "unused"
"#,
            output.to_str().unwrap(),
            dir.path().join("unused.db").to_str().unwrap(),
            server.uri()
        ),
    )
    .unwrap();
    let config = Config::load(Some(&config_path)).unwrap();
    scanner.options = ScannerOptions::from_config(&config).unwrap();
    scanner.decision = DecisionClient::from_optional_config(config.classifier.decision.as_ref())
        .unwrap()
        .map(Arc::new);
    assert!(scanner.decision.is_none());
    assert_eq!(
        scanner.clone().execute_one_pass().await.unwrap().completed,
        1
    );
    let image = ops.get_image(ImageId::new(1)).await.unwrap();
    assert!(!image.decision_rejected);
    assert_eq!(image.decision, original);
    assert_eq!(classification_count(&pool).await, 1);
    assert_eq!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/v1/systemone")
            .count(),
        1
    );
}

#[tokio::test]
async fn unused_vision_quota_is_released_for_rejections_and_decision_failures() {
    for failure in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        if failure {
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;
        } else {
            decision_response(&server, 0.1).await;
        }
        let (_, ops, pool, output) = setup_downloaded_images(&dir, 2, &minimal_jpeg()).await;
        let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
        scanner.decision = Some(filter(&server, 0.6, "local"));
        scanner.rate_limits = vec![Some(ClassifierRateLimitConfig {
            quota_group: "decision-test".into(),
            requests_per_minute: 1,
            requests_per_day: 1,
            tokens_per_minute: 2000,
            tokens_per_day: 2000,
            estimated_input_tokens_per_request: 1,
            max_images_per_request: 1,
        })];
        let report =
            tokio::time::timeout(Duration::from_secs(5), scanner.clone().execute_one_pass())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(report.claimed, 2);
        assert_eq!(report.decision_rejected, if failure { 0 } else { 2 });
        assert_eq!(report.retry_scheduled, if failure { 2 } else { 0 });
        let events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM classifier_rate_limit_events")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(events, 0);
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(requests), 0) FROM classifier_rate_limit_daily_usage",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(used, 0);
    }
}

#[tokio::test]
async fn decision_stage_renews_lease_and_rejects_stale_ownership() {
    for lose_ownership in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/systemone"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"answers":{"wildlife":{"noul":0.1}}}))
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        let (_, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
        let mut scanner = build_scanner(ops.clone(), pool.clone(), &server, &output, 3).await;
        scanner.options.processing_lease_duration = Duration::from_millis(100);
        scanner.decision = Some(filter(&server, 0.6, "local"));
        let task = tokio::spawn(async move { scanner.clone().execute_one_pass().await });
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        if lose_ownership {
            sqlx::query("UPDATE images SET processing_generation = processing_generation + 1")
                .execute(&pool)
                .await
                .unwrap();
            assert!(task.await.unwrap().is_err());
            assert!(
                ops.get_image(ImageId::new(1))
                    .await
                    .unwrap()
                    .decision
                    .is_none()
            );
        } else {
            tokio::time::sleep(Duration::from_millis(180)).await;
            assert_eq!(
                ops.recover_expired_leases(&Timestamp::new(Utc::now()))
                    .await
                    .unwrap()
                    .processing,
                0
            );
            assert_eq!(task.await.unwrap().unwrap().decision_rejected, 1);
        }
        assert_eq!(classification_count(&pool).await, 0);
    }
}

#[tokio::test]
async fn repository_guards_decision_writes_and_requeue_excludes_missing_paths() {
    let dir = tempfile::tempdir().unwrap();
    let (_, ops, pool, _) = setup_downloaded_images(&dir, 2, &minimal_jpeg()).await;
    let now = Timestamp::new(Utc::now());
    let lease = Timestamp::new(Utc::now() + chrono::Duration::minutes(5));
    let claim = ops
        .claim_next_processing(&now, &lease)
        .await
        .unwrap()
        .unwrap();
    let record = DecisionRecord {
        probability: 0.2,
        threshold: 0.6,
        model: "local".into(),
        prompt: "Actual fauna?".into(),
        rejected: true,
        processing_generation: claim.generation,
        request_started_at: now,
        request_completed_at: now,
    };
    let mut invalid = record.clone();
    invalid.rejected = false;
    assert!(ops.record_decision(claim.image_id, &invalid).await.is_err());
    invalid = record.clone();
    invalid.processing_generation += 1;
    assert!(ops.record_decision(claim.image_id, &invalid).await.is_err());
    ops.record_decision(claim.image_id, &record).await.unwrap();
    assert!(ops.record_decision(claim.image_id, &record).await.is_err());
    sqlx::query("UPDATE images SET local_path = NULL WHERE id = ?")
        .bind(claim.image_id.get())
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(ops.requeue_decision_rejected(None, &now).await.unwrap(), 0);
    assert_eq!(classification_count(&pool).await, 0);
    // An old response timestamp must not allow a write after the lease expires.
    let second = ops
        .claim_next_processing(&now, &lease)
        .await
        .unwrap()
        .unwrap();
    sqlx::query("UPDATE images SET processing_lease_until = ? WHERE id = ?")
        .bind(now.to_string())
        .bind(second.image_id.get())
        .execute(&pool)
        .await
        .unwrap();
    let mut old_response = record;
    old_response.processing_generation = second.generation;
    old_response.request_started_at = Timestamp::new(Utc::now() - chrono::Duration::minutes(2));
    old_response.request_completed_at = old_response.request_started_at;
    assert!(
        ops.record_decision(second.image_id, &old_response)
            .await
            .is_err()
    );
    assert!(
        ops.get_image(second.image_id)
            .await
            .unwrap()
            .decision
            .is_none()
    );
}

#[tokio::test]
async fn cli_scan_builds_filter_from_configuration_and_honors_disabled_mode() {
    for enabled in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        decision_response(&server, 0.7).await;
        vision_response(&server, 200).await;
        let (db, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
        let config = dir.path().join("scan.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[general]
output_directory = {:?}
[database]
path = {:?}
[nvr]
host = "nvr.invalid"
port = 80
username = "u"
password = "test"
start_at = "2026-01-01T00:00:00Z"
[[classifier.endpoints]]
base_url = {:?}
endpoint = "/chat/completions"
model = "test-model"
[classifier.decision]
enabled = {enabled}
endpoint = "{}/v1/systemone"
model = "configured-local-model"
threshold = 0.8
prompt = "Is an actual animal visible in this photograph?"
"#,
                output.to_str().unwrap(),
                db.to_str().unwrap(),
                server.uri(),
                server.uri()
            ),
        )
        .unwrap();
        let result = tokio::task::spawn_blocking(move || {
            std::process::Command::new(env!("CARGO_BIN_EXE_fauna-scan"))
                .arg("--config")
                .arg(config)
                .args(["scan", "--once"])
                .output()
                .unwrap()
        })
        .await
        .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let image = ops.get_image(ImageId::new(1)).await.unwrap();
        assert_eq!(image.decision_rejected, enabled);
        assert_eq!(classification_count(&pool).await, i64::from(!enabled));
        if enabled {
            let decision = image.decision.unwrap();
            assert_eq!(decision.model, "configured-local-model");
            assert_eq!(decision.threshold, 0.8);
            assert_eq!(
                decision.prompt,
                "Is an actual animal visible in this photograph?"
            );
            assert_eq!(
                server.received_requests().await.unwrap()[0].url.path(),
                "/v1/systemone"
            );
        } else {
            assert!(image.decision.is_none());
            assert_eq!(
                server.received_requests().await.unwrap()[0].url.path(),
                "/chat/completions"
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn cli_requeues_only_rejected_images_without_contacting_models() {
    let dir = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    decision_response(&server, 0.1).await;
    let (db, ops, pool, output) = setup_downloaded_images(&dir, 1, &minimal_jpeg()).await;
    let mut scanner = build_scanner(ops.clone(), pool, &server, &output, 3).await;
    scanner.decision = Some(filter(&server, 0.6, "local"));
    assert_eq!(
        scanner.execute_one_pass().await.unwrap().decision_rejected,
        1
    );
    let config = dir.path().join("cli.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[general]
output_directory = {:?}
[database]
path = {:?}
[nvr]
host = "nvr.invalid"
port = 80
username = "u"
password = "test"
start_at = "2026-01-01T00:00:00Z"
"#,
            output.to_str().unwrap(),
            db.to_str().unwrap()
        ),
    )
    .unwrap();
    for expected in ["Requeued 1", "Requeued 0"] {
        assert_cmd::Command::cargo_bin("fauna-scan")
            .unwrap()
            .arg("--config")
            .arg(&config)
            .args(["reprocess-rejected", "--image-id", "1"])
            .assert()
            .success()
            .stdout(predicates::str::contains(expected));
    }
    let image = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(image.processing_status, ProcessingStatus::New);
    assert!(image.decision.is_some());
    assert!(!image.decision_rejected);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn migration_preserves_pre_filter_records() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("old.db");
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true),
        )
        .await
        .unwrap();
    let mut old = sqlx::migrate!("./migrations");
    old.migrations = std::borrow::Cow::Owned(
        old.migrations
            .iter()
            .filter(|m| m.version < 12)
            .cloned()
            .collect(),
    );
    old.run(&pool).await.unwrap();
    sqlx::query("INSERT INTO cameras (id, channel_number, primary_track_id, picture_track_id, first_seen_at, last_seen_at, created_at, updated_at) VALUES (1,1,'101','103','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO images (id,image_key,camera_id,track_id,capture_start_at,playback_uri,canonical_playback_uri,processing_status,discovered_at,created_at,updated_at) VALUES (1,'historical',1,'103','2026-01-01T00:00:00Z','http://nvr/image','http://nvr/image','done','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')").execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO classifications (image_id,model,prompt_version,contains_wildlife,is_interesting,request_started_at,request_completed_at,created_at) VALUES (1,'historical','v1',0,0,'2026-01-01T00:00:00Z','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z')").execute(&pool).await.unwrap();
    pool.close().await;
    let store = SqliteDataStore::connect(&db_path, 2).await.unwrap();
    let ops = store.ops();
    let image = ops.get_image(ImageId::new(1)).await.unwrap();
    assert_eq!(image.processing_status, ProcessingStatus::Done);
    assert!(image.decision.is_none());
    assert!(!image.decision_rejected);
    assert!(
        !ops.get_classification(ImageId::new(1), "historical", "v1")
            .await
            .unwrap()
            .contains_wildlife
    );
    assert_eq!(
        ops.requeue_decision_rejected(None, &Timestamp::new(Utc::now()))
            .await
            .unwrap(),
        0
    );
}
