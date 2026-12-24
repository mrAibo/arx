//! Whole-folder S3 copy against disposable MinIO (skipped without it).

mod s3_acceptance;

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use arx::transfer::executor::{TransferExecutionError, execute_transfer};
use arx::transfer::{S3TransferSpec, TransferIntent, TransferMethod, TransferPlan};
use arx::transfer_queue::PauseGate;
use arx::vfs::s3::{S3ObjectRef, S3PrefixRef};
use arx::vfs::{EntryKind, Location, ProviderRegistry, RemoteDeleteTarget};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

async fn run(
    registry: &ProviderRegistry,
    local: &Path,
    spec: S3TransferSpec,
    cancel_at: Option<u64>,
) -> (Result<usize, TransferExecutionError>, Vec<u64>) {
    transfer(registry, local, spec, TransferIntent::Copy, cancel_at).await
}

async fn transfer(
    registry: &ProviderRegistry,
    local: &Path,
    spec: S3TransferSpec,
    intent: TransferIntent,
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
        intent,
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

#[tokio::test]
async fn moves_remove_the_source_and_delete_takes_every_page() {
    let Some(registry) = s3_acceptance::maybe_skip_minio() else {
        return;
    };
    let base = format!("move-{}/", s3_acceptance::run_id());
    let root = s3_acceptance::bucket_root("minio", "arxtest");
    let prefix = |name: &str| S3PrefixRef {
        target: "minio".into(),
        bucket: "arxtest".into(),
        prefix: format!("{base}{name}"),
    };
    let object = |name: &str| S3ObjectRef {
        target: "minio".into(),
        bucket: "arxtest".into(),
        key: format!("{base}{name}"),
    };
    let list = async |name: &str| {
        let target = RemoteDeleteTarget {
            name: name.into(),
            kind: EntryKind::Directory,
            path: format!("{base}{name}"),
        };
        registry.list_s3_folders_at(&root, &[target]).await.unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let mv = async |spec| {
        transfer(&registry, dir.path(), spec, TransferIntent::Move, None)
            .await
            .0
    };

    let local = dir.path().join("src");
    fs::create_dir_all(local.join("sub/empty")).unwrap();
    for n in 0..3 {
        fs::write(local.join(format!("sub/{n}")), "x").unwrap();
    }
    fs::write(dir.path().join("one"), "one").unwrap();
    let up = S3TransferSpec::UploadTree {
        local_source: local.clone(),
        destination: prefix("tree/"),
    };
    assert_eq!(mv(up).await.unwrap(), 3);
    assert!(!local.exists());
    assert_eq!(list("tree/").await.len(), 4);

    // `one` must not take `one-more` with it.
    for name in ["one", "one-more"] {
        let source = dir.path().join(name);
        fs::write(&source, name).unwrap();
        let up = S3TransferSpec::UploadOne {
            local_source: source.clone(),
            destination: object(name),
        };
        mv(up).await.unwrap();
        assert!(!source.exists());
    }
    let down = S3TransferSpec::DownloadOne {
        source: object("one"),
        local_destination: dir.path().join("one"),
    };
    mv(down).await.unwrap();
    assert_eq!(fs::read(dir.path().join("one")).unwrap(), b"one");
    let left: Vec<_> = list("one").await.into_iter().map(|o| o.key).collect();
    assert_eq!(left, [format!("{base}one-more")]);

    // A refused move keeps the source.
    fs::create_dir(dir.path().join("taken")).unwrap();
    let down = |to: &str| S3TransferSpec::DownloadTree {
        source: prefix("tree/"),
        local_destination: dir.path().join(to),
    };
    assert!(mv(down("taken")).await.is_err());
    assert_eq!(list("tree/").await.len(), 4);

    mv(down("back")).await.unwrap();
    assert!(list("tree/").await.is_empty());
    assert!(dir.path().join("back/sub/empty").is_dir());
    assert_eq!(
        fs::read_dir(dir.path().join("back/sub")).unwrap().count(),
        4
    );

    // More than one page of keys, and more than one delete request.
    let page = Location::S3 {
        target: "minio".into(),
        bucket: Some("arxtest".into()),
        prefix: base.trim_end_matches('/').into(),
    };
    let mut tasks = tokio::task::JoinSet::new();
    for n in 0..1001 {
        let (registry, page) = (registry.clone(), page.clone());
        tasks.spawn(async move {
            registry
                .create_s3_prefix_marker_at(&page, &format!("m{n}"))
                .await
        });
    }
    while let Some(created) = tasks.join_next().await {
        created.unwrap().unwrap();
    }
    let keys: Vec<_> = list("").await.into_iter().map(|o| o.key).collect();
    assert_eq!(keys.len(), 1002);
    for batch in keys.chunks(1000) {
        assert_eq!(registry.delete_s3_keys_at(&root, batch).await.unwrap(), 0);
    }
    assert!(list("").await.is_empty());
}

/// Forwards to MinIO until `budget` bytes went through in either direction,
/// then cuts every connection until the budget is raised again.
struct Cable {
    budget: AtomicI64,
}

impl Cable {
    fn plug(&self, bytes: i64) -> i64 {
        self.budget.swap(bytes, Ordering::SeqCst)
    }

    async fn pump(
        &self,
        mut from: impl tokio::io::AsyncRead + Unpin,
        mut to: impl tokio::io::AsyncWrite + Unpin,
    ) {
        let mut buf = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            if self.budget.fetch_sub(n as i64, Ordering::SeqCst) < n as i64
                || to.write_all(&buf[..n]).await.is_err()
            {
                return;
            }
        }
    }

    async fn lay() -> (Arc<Self>, ProviderRegistry) {
        let upstream = std::env::var("AWS_ENDPOINT_URL").unwrap();
        let upstream = upstream.trim_start_matches("http://").to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let cable = Arc::new(Self {
            budget: AtomicI64::new(0),
        });
        let this = cable.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let (this, upstream) = (this.clone(), upstream.clone());
                tokio::spawn(async move {
                    let server = TcpStream::connect(upstream).await.unwrap();
                    let (cr, cw) = client.into_split();
                    let (sr, sw) = server.into_split();
                    // Either side ending drops both, like a pulled cable.
                    tokio::select! {
                        () = this.pump(cr, sw) => {}
                        () = this.pump(sr, cw) => {}
                    }
                });
            }
        });
        let registry = ProviderRegistry::new();
        registry.register_s3_targets(&[arx::config::S3TargetConfig {
            id: "minio".into(),
            name: "cable".into(),
            bucket: Some("arxtest".into()),
            region: Some("us-east-1".into()),
            profile: None,
            endpoint_url: Some(format!("http://127.0.0.1:{port}")),
            force_path_style: true,
        }]);
        (cable, registry)
    }
}

const MB: usize = 1024 * 1024;
const PLENTY: i64 = 1 << 40;

fn noise(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| (i.wrapping_mul(31) >> 3) as u8 ^ seed)
        .collect()
}

fn assert_can_continue(result: Result<usize, TransferExecutionError>) {
    let error = result.unwrap_err().to_string();
    assert!(error.contains("start the same copy again"), "{error}");
}

fn hidden(dir: &Path) -> usize {
    let names = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name());
    names
        .filter(|n| n.to_string_lossy().starts_with('.'))
        .count()
}

#[tokio::test]
async fn broken_folder_copies_continue() {
    if s3_acceptance::maybe_skip_minio().is_none() {
        return;
    }
    let (cable, registry) = Cable::lay().await;
    let prefix = S3PrefixRef {
        target: "minio".into(),
        bucket: "arxtest".into(),
        prefix: format!("resume-{}/", s3_acceptance::run_id()),
    };
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("src");
    fs::create_dir_all(local.join("sub")).unwrap();
    for n in 0..8u8 {
        fs::write(local.join(format!("sub/{n}")), noise(n, 3 * MB)).unwrap();
    }
    let up = S3TransferSpec::UploadTree {
        local_source: local.clone(),
        destination: prefix.clone(),
    };
    cable.plug(20 * MB as i64);
    assert_can_continue(run(&registry, dir.path(), up.clone(), None).await.0);

    // Meanwhile one file changes and one disappears.
    fs::write(local.join("sub/0"), noise(99, 3 * MB)).unwrap();
    fs::remove_file(local.join("sub/1")).unwrap();
    cable.plug(PLENTY);
    assert_eq!(
        run(&registry, dir.path(), up.clone(), None)
            .await
            .0
            .unwrap(),
        7
    );
    // Finished: from now on this is an existing folder like any other.
    let again = run(&registry, dir.path(), up, None).await.0;
    assert!(again.unwrap_err().to_string().contains("already exists"));

    let down = |to: &str| S3TransferSpec::DownloadTree {
        source: prefix.clone(),
        local_destination: dir.path().join(to),
    };
    cable.plug(14 * MB as i64);
    assert_can_continue(run(&registry, dir.path(), down("back"), None).await.0);
    assert!(!dir.path().join("back").exists());
    assert_eq!(hidden(dir.path()), 1);
    cable.plug(PLENTY);
    let (result, progress) = run(&registry, dir.path(), down("back"), None).await;
    assert_eq!(result.unwrap(), 7);
    assert_eq!(progress.last(), Some(&(21 * MB as u64)));
    assert!(progress.is_sorted());
    let used = PLENTY - cable.plug(PLENTY);
    assert!(used < 14 * MB as i64, "only the rest was sent: {used}");
    assert_eq!(hidden(dir.path()), 0);
    assert_eq!(
        fs::read_dir(dir.path().join("back/sub")).unwrap().count(),
        7
    );
    for n in [0, 2, 3, 4, 5, 6, 7] {
        let name = format!("sub/{n}");
        assert!(
            fs::read(local.join(&name)).unwrap()
                == fs::read(dir.path().join("back").join(name)).unwrap()
        );
    }

    // Cancelling the second try also removes what the first one left.
    cable.plug(14 * MB as i64);
    assert_can_continue(run(&registry, dir.path(), down("stop"), None).await.0);
    cable.plug(PLENTY);
    let result = run(&registry, dir.path(), down("stop"), Some(1)).await.0;
    assert!(matches!(
        result.unwrap_err(),
        TransferExecutionError::Cancelled { .. }
    ));
    assert_eq!(hidden(dir.path()), 0);
}

#[tokio::test]
async fn broken_large_file_copies_continue() {
    if s3_acceptance::maybe_skip_minio().is_none() {
        return;
    }
    let (cable, registry) = Cable::lay().await;
    let object = S3ObjectRef {
        target: "minio".into(),
        bucket: "arxtest".into(),
        key: format!("resume-{}-big", s3_acceptance::run_id()),
    };
    let dir = tempfile::tempdir().unwrap();
    let local = dir.path().join("big");
    let bytes = noise(5, 70 * MB);
    fs::write(&local, &bytes).unwrap();
    let up = S3TransferSpec::UploadOne {
        local_source: local.clone(),
        destination: object.clone(),
    };
    cable.plug(50 * MB as i64);
    assert_can_continue(run(&registry, dir.path(), up.clone(), None).await.0);
    cable.plug(PLENTY);
    run(&registry, dir.path(), up, None).await.0.unwrap();
    let used = PLENTY - cable.plug(50 * MB as i64);
    assert!(used < 40 * MB as i64, "only the rest was sent: {used}");

    let back = dir.path().join("back");
    let down = S3TransferSpec::DownloadOne {
        source: object,
        local_destination: back.clone(),
    };
    assert_can_continue(run(&registry, dir.path(), down.clone(), None).await.0);
    assert!(!back.exists());
    cable.plug(PLENTY);
    run(&registry, dir.path(), down, None).await.0.unwrap();
    let used = PLENTY - cable.plug(PLENTY);
    assert!(used < 40 * MB as i64, "only the rest was sent: {used}");
    assert!(fs::read(&back).unwrap() == bytes);
    assert_eq!(hidden(dir.path()), 0);
}
