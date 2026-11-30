//! Shared retention contract tests for SQLite and PostgreSQL.
use std::path::Path;
use std::time::Duration;

use fauna_scan::database::repository::{DatabaseOps, GarbageCollectionCandidate};
use fauna_scan::decision::DecisionRecord;
use fauna_scan::domain::{DownloadStatus, ImageId, ProcessingStatus, Timestamp};
use fauna_scan::garbage_collector::{CollectorHook, collect_non_wildlife_images};
use fauna_scan::service_lifecycle::ShutdownToken;

const RETENTION: Duration = Duration::from_secs(4 * 86_400);
pub const OLD: &str = "2026-01-01T00:00:00.000000000Z";
const CUTOFF: &str = "2026-01-05T00:00:00.000000000Z";

pub fn now() -> Timestamp {
    "2026-01-09T00:00:00.000000000Z".parse().unwrap()
}

pub fn decision() -> DecisionRecord {
    DecisionRecord {
        probability: 0.2,
        threshold: 0.6,
        model: "presence-test".into(),
        prompt: "Is wildlife present?".into(),
        rejected: true,
        processing_generation: 1,
        request_started_at: now(),
        request_completed_at: now(),
    }
}

// Seed with the given capture time, status, rejection, and optional wildlife classification.
pub async fn check_retention(
    ops: &DatabaseOps,
    output: &Path,
    mut seed: impl AsyncFnMut(&Path, &str, &str, bool, Option<bool>) -> ImageId,
) -> [ImageId; 2] {
    let output = output.canonicalize().unwrap();
    let cutoff: Timestamp = CUTOFF.parse().unwrap();
    let cases = [
        // File, minutes from cutoff, processing status, rejected, contains wildlife.
        ("old-reject.jpg", -8, "done", true, None),
        ("old-negative.jpg", -7, "done", false, Some(false)),
        ("at-cutoff.jpg", 0, "done", true, None),
        ("recent.jpg", 1, "done", true, None),
        ("positive-reject.jpg", -6, "done", true, Some(true)),
        ("shared.jpg", -5, "done", true, None),
        ("shared.jpg", -4, "done", false, Some(true)),
        ("shared-alias.jpg", -3, "done", true, None),
        ("not-done.jpg", -2, "new", true, None),
        ("unclassified.jpg", -1, "done", false, None),
    ];
    let mut ids = Vec::new();
    for (name, minutes, status, rejected, wildlife) in cases {
        let capture = Timestamp::new(*cutoff.as_datetime() + chrono::Duration::minutes(minutes));
        let capture = fauna_scan::database::format_timestamp(&capture);
        let path = output.join(if cfg!(not(unix)) && name == "shared-alias.jpg" {
            "shared.jpg"
        } else {
            name
        });
        if name == "shared-alias.jpg" {
            #[cfg(unix)]
            std::os::unix::fs::symlink(output.join("shared.jpg"), &path).unwrap();
        } else {
            std::fs::write(&path, b"image").unwrap();
        }
        ids.push((
            seed(&path, &capture, status, rejected, wildlife).await,
            path,
        ));
    }

    // Check both pages, including rejected candidates sharing a positive file:
    // those are skipped by the transactional path check, not by eligibility alone.
    let first_page = ops
        .garbage_collection_candidates(&cutoff, None, 1)
        .await
        .unwrap();
    assert_eq!(first_page.len(), 1);
    assert_eq!(first_page[0].image_id, ids[0].0);
    let next_page = ops
        .garbage_collection_candidates(&cutoff, Some(ids[0].0), 20)
        .await
        .unwrap();
    assert_eq!(
        next_page.iter().map(|c| c.image_id).collect::<Vec<_>>(),
        [ids[1].0, ids[5].0, ids[7].0],
    );

    let report =
        collect_non_wildlife_images(ops, &output, RETENTION, &now(), &ShutdownToken::new(), None)
            .await
            .unwrap();
    assert_eq!(report.files_removed, 2);
    assert_eq!(report.missing_files_reconciled, 0);
    assert_eq!(report.filesystem_failures, 0);
    for (i, (id, path)) in ids.iter().enumerate() {
        let img = ops.get_image(*id).await.unwrap();
        assert_eq!(path.exists(), i >= 2, "{path:?}");
        assert_eq!(img.local_path.as_ref(), (i >= 2).then_some(path));
        assert_eq!(img.download_status, DownloadStatus::Downloaded);
    }

    let id = ids[0].0;
    let reject = ops.get_image(id).await.unwrap();
    assert_eq!(reject.processing_status, ProcessingStatus::Done);
    assert_eq!(reject.decision, Some(decision()));
    assert!(reject.decision_rejected);
    let detail = ops.web_image_detail(id).await.unwrap().unwrap();
    assert_eq!(detail.decision, Some(decision()));
    assert!(detail.decision_rejected);
    assert!(detail.classifications.is_empty());
    assert!(detail.content_url.is_none());
    assert_eq!(
        ops.requeue_decision_rejected(Some(id), &now())
            .await
            .unwrap(),
        0
    );
    let lease = Timestamp::new(*now().as_datetime() + chrono::Duration::minutes(5));
    assert!(
        ops.claim_next_download(&now(), &lease)
            .await
            .unwrap()
            .is_none()
    );
    let negative = ops.web_image_detail(ids[1].0).await.unwrap().unwrap();
    assert!(!negative.decision_rejected);
    assert_eq!(negative.classifications.len(), 1);
    assert!(!negative.classifications[0].contains_wildlife);

    // Exercise the standalone path-clearing update on an already missing reject.
    let missing_path = output.join("missing-reject.jpg");
    let missing_id = seed(&missing_path, OLD, "done", true, None).await;
    let missing_candidate = GarbageCollectionCandidate {
        image_id: missing_id,
        local_path: missing_path,
    };
    ops.mark_local_file_garbage_collected(&missing_candidate, &cutoff, &now())
        .await
        .unwrap();
    assert!(
        ops.get_image(missing_id)
            .await
            .unwrap()
            .local_path
            .is_none()
    );
    [id, ids[1].0]
}

pub async fn check_requeue_wins(ops: &DatabaseOps, id: ImageId, path: &Path) {
    let hook = CollectorHook::new();
    hook.enable_candidate_barrier();
    let collector_ops = ops.clone();
    let collector_hook = hook.clone();
    let output = path.parent().unwrap().to_path_buf();
    let collector = tokio::spawn(async move {
        collect_non_wildlife_images(
            &collector_ops,
            &output,
            RETENTION,
            &now(),
            &ShutdownToken::new(),
            Some(&collector_hook),
        )
        .await
        .unwrap()
    });

    // GC has selected the row but has not entered its final transaction.
    tokio::time::timeout(Duration::from_secs(5), hook.wait_for_candidate())
        .await
        .unwrap();
    assert_eq!(
        ops.requeue_decision_rejected(Some(id), &now())
            .await
            .unwrap(),
        1
    );
    hook.release_candidate();
    hook.release(); // Let the collector finish its batch as well.
    let report = collector.await.unwrap();
    assert_eq!(report.files_removed, 0);
    assert!(path.exists());
    let img = ops.get_image(id).await.unwrap();
    assert_eq!(img.local_path.as_deref(), Some(path));
    assert_eq!(img.processing_status, ProcessingStatus::New);
    assert!(!img.decision_rejected);
    assert_eq!(img.decision, Some(decision()));
}
