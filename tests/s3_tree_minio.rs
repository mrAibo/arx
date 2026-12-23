//! Whole-folder S3 copy against disposable MinIO (skipped without it).

mod s3_acceptance;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arx::transfer::executor::{TransferExecutionError, execute_transfer};
use arx::transfer::{S3TransferSpec, TransferIntent, TransferMethod, TransferPlan};
use arx::transfer_queue::PauseGate;
use arx::vfs::s3::{S3ObjectRef, S3PrefixRef};
use arx::vfs::{Location, ProviderRegistry};

async fn run(
    registry: &ProviderRegistry,
    local: &Path,
    spec: S3TransferSpec,
    cancel_at: Option<u64>,
) -> (Result<usize, TransferExecutionError>, Vec<u64>) {
    let (here, there) = (
        Location::Local(local.to_path_buf()),
        s3_acceptance::bucket_root("minio", "arxtest"),
    );
    let upload = matches!(
        spec,
        S3TransferSpec::UploadTree { .. } | S3TransferSpec::UploadOne { .. }
    );
    let (source, destination) = if upload { (here, there) } else { (there, here) };
    let plan = TransferPlan {
        source,
        destination,
        intent: TransferIntent::Copy,
        method: TransferMethod::S3,
        archive_spec: None,
        s3_spec: Some(spec),
        webdav_spec: None,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = cancel.clone();
    let mut progress = Vec::new();
    // Boxed: ten of these inline would overflow the stack of a test thread.
    let result = Box::pin(execute_transfer(
        &plan,
        &["tree".to_string()],
        registry,
        cancel,
        PauseGate::disabled(),
        |event| {
            progress.push(event.completed());
            if cancel_at.is_some_and(|at| event.completed() >= at) {
                stop.store(true, Ordering::Release);
            }
        },
    ))
    .await;
    (result.map(|outcome| outcome.completed), progress)
}

#[tokio::test]
async fn folder_round_trip_refusal_and_cleanup() {
    let Some(registry) = s3_acceptance::maybe_skip_minio() else {
        return;
    };
    let base = format!("tree-{}/", s3_acceptance::run_id());
    let prefix = |name: &str| S3PrefixRef {
        target: "minio".into(),
        bucket: "arxtest".into(),
        prefix: format!("{base}{name}/"),
    };
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("src");
    fs::create_dir_all(local.join("sub/empty")).unwrap();
    fs::write(local.join("a b.txt"), "first").unwrap();
    fs::write(local.join("sub/ü.bin"), vec![7u8; 300_000]).unwrap();
    fs::write(local.join("sub/zero"), "").unwrap();
    let upload = |name: &str| S3TransferSpec::UploadTree {
        local_source: local.clone(),
        destination: prefix(name),
    };
    let download = |name: &str, to: &str| S3TransferSpec::DownloadTree {
        source: prefix(name),
        local_destination: dir.path().join(to),
    };

    let (result, progress) = run(&registry, dir.path(), upload("one"), None).await;
    assert_eq!(result.unwrap(), 3);
    assert_eq!(progress.last(), Some(&300_005));
    assert!(progress.is_sorted());

    // A second copy into the same folder is refused and removes nothing.
    let (result, _) = run(&registry, dir.path(), upload("one"), None).await;
    assert!(result.unwrap_err().to_string().contains("already exists"));

    let (result, progress) = run(&registry, dir.path(), download("one", "back"), None).await;
    assert_eq!(result.unwrap(), 3);
    assert_eq!(progress.last(), Some(&300_005));
    assert!(progress.is_sorted());
    let back = dir.path().join("back");
    for file in ["a b.txt", "sub/ü.bin", "sub/zero"] {
        assert_eq!(
            fs::read(back.join(file)).unwrap(),
            fs::read(local.join(file)).unwrap()
        );
    }
    assert!(back.join("sub/empty").is_dir());

    let (result, _) = run(&registry, dir.path(), download("one", "back"), None).await;
    assert!(result.is_err(), "an existing folder is never replaced");

    // Cancel after the first file in each direction: nothing may be left.
    let (result, _) = run(&registry, dir.path(), upload("two"), Some(5)).await;
    let error = result.unwrap_err();
    assert!(
        matches!(error, TransferExecutionError::Cancelled { .. }),
        "{error}"
    );
    let (result, _) = run(&registry, dir.path(), download("two", "none"), None).await;
    assert!(result.unwrap_err().to_string().contains("no longer exists"));
    let (result, _) = run(&registry, dir.path(), download("one", "stop"), Some(5)).await;
    assert!(matches!(
        result.unwrap_err(),
        TransferExecutionError::Cancelled { .. }
    ));
    let mut left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    left.sort();
    assert_eq!(left, ["back", "src"]);

    // A key that would escape the folder stops the download before any write.
    let evil = S3TransferSpec::UploadOne {
        local_source: local.join("a b.txt"),
        destination: S3ObjectRef {
            target: "minio".into(),
            bucket: "arxtest".into(),
            key: format!("{base}evil//x"),
        },
    };
    // MinIO itself may refuse such a key; then there is nothing to download.
    if run(&registry, dir.path(), evil, None).await.0.is_ok() {
        let (result, _) = run(&registry, dir.path(), download("evil", "evil"), None).await;
        assert!(result.is_err());
        assert!(!dir.path().join("evil").exists());
    }
}
