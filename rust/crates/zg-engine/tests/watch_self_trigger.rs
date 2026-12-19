#[allow(dead_code)]
mod support;

/// End-to-end contract pin for jordigilh/zvec-grep#157: a watch session must
/// never manufacture dirty batches from the workspace's own index storage, and
/// genuine source changes must keep flowing.
///
/// Evidence note: the `FSEvents` initial-state artifact reproduced
/// deterministically in a standalone notify harness (fresh directories,
/// stream created microseconds after churn), but does NOT reach a real
/// `watch_workspace` session started after a completed index on this machine —
/// assertion (i) therefore pins the contract rather than failing pre-fix. The
/// unit tests in `zg-host-native` carry the RED evidence for the artifact and
/// owned-path suppression. Ubuntu CI runs inotify, which honors
/// non-recursive watches and never delivers the artifact.
///
/// Every declaration below the gate is used only by the macOS module; keeping
/// imports inside it avoids unused warnings under the Linux quality gate.
#[cfg(target_os = "macos")]
mod macos {
    use std::{fs, net::SocketAddr, path::Path, time::Duration};

    use super::support::{EmbeddingServer, index_options, info_options};
    use tempfile::tempdir;
    use zg_engine::{
        ZvecGrep,
        api::index::{
            IndexOptions,
            options::{Device, EmbeddingModelSpec},
        },
    };
    use zg_host_native::{TaskControl, WorkspaceChange, WorkspaceWatchSessionPort};

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn explicit_options(root: &Path, address: SocketAddr) -> IndexOptions {
        IndexOptions {
            name: Some(format!("watch-self-trigger-{}", uuid::Uuid::new_v4())),
            embedding: Some(EmbeddingModelSpec {
                reference: "qwen/text-embedding-v4".into(),
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: Device::Cpu,
            }),
            api_key: Some("local-test-key".into()),
            endpoint: Some(format!("http://{address}/embeddings")),
            ..index_options(root)
        }
    }

    fn bounded_control(wait: Duration) -> TaskControl {
        TaskControl {
            deadline: Some(std::time::Instant::now() + wait),
            ..TaskControl::default()
        }
    }

    async fn assert_no_batch(
        session: &std::sync::Arc<dyn WorkspaceWatchSessionPort>,
        window: Duration,
        context: &str,
    ) -> TestResult {
        session.flush_pending().await?;
        let outcome =
            tokio::time::timeout(window, session.next_changes(&bounded_control(window))).await;
        let leaked = outcome.ok().and_then(std::result::Result::ok);
        assert!(
            leaked.is_none(),
            "{context} must not deliver a watcher batch: {leaked:?}"
        );
        Ok(())
    }

    async fn next_batch(
        session: &std::sync::Arc<dyn WorkspaceWatchSessionPort>,
        context: &str,
    ) -> TestResult<WorkspaceChange> {
        session.flush_pending().await?;
        let batch = session
            .next_changes(&bounded_control(Duration::from_secs(6)))
            .await?;
        assert!(
            !batch.changes.is_empty(),
            "{context} must deliver a watcher batch"
        );
        Ok(batch.changes[0].clone())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn watch_session_ignores_index_storage_and_stream_start_artifacts() -> TestResult {
        let temporary = tempdir()?;
        let root = temporary.path();
        let server = EmbeddingServer::start()?;
        let options = explicit_options(root, server.address);
        fs::write(root.join("note.txt"), "Orchard documentation.")?;
        let engine = ZvecGrep::new();
        engine.index(options.clone()).await?;
        let info = engine.info(info_options(root)).await?;
        assert!(info.indexed, "workspace must be indexed before watching");

        let session = engine
            .watch_workspace(root, &TaskControl::default())
            .await?;

        // (i) The stream-start artifact burst must not manufacture a batch.
        assert_no_batch(&session, Duration::from_secs(6), "stream-start artifact").await?;

        // (ii) Index-storage churn (generation rotation, manifest tmp+rename)
        // must not produce a batch.
        let home = root.join(".zvec-grep");
        let manifest = fs::read(home.join("manifest.json"))?;
        let generations = home.join("generations");
        fs::create_dir_all(generations.join("spike"))?;
        for _round in 0..3 {
            fs::write(generations.join("spike/part.bin"), vec![0u8; 1024])?;
            fs::write(home.join("manifest.json.tmp"), &manifest)?;
            fs::rename(home.join("manifest.json.tmp"), home.join("manifest.json"))?;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = fs::remove_file(generations.join("spike/part.bin"));
        }
        assert_no_batch(&session, Duration::from_secs(3), "index-storage churn").await?;

        // (iii) Control: genuine source changes are still delivered.
        fs::write(root.join("extra.txt"), "genuine change")?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let change = next_batch(&session, "genuine creation").await?;
        assert_eq!(change, WorkspaceChange::Upsert("extra.txt".into()));
        fs::remove_file(root.join("extra.txt"))?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let change = next_batch(&session, "genuine deletion").await?;
        assert!(
            matches!(
                &change,
                &WorkspaceChange::Delete(_) | &WorkspaceChange::DeletePrefix(_)
            ),
            "genuine deletion must be delivered: {change:?}"
        );

        // (iv) Contract pin: a write directly under the index home stays
        // invisible. Interior `.zvec-grep` churn never reaches the watcher on
        // any backend (file-level event paths are filtered before
        // normalization), and the owned-path filter would drop it regardless.
        fs::write(home.join("spike-direct.bin"), b"owned")?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_no_batch(&session, Duration::from_secs(2), "owned direct write").await?;

        session.close().await?;
        let _ = engine.drop_index(info_options(root)).await;
        engine.close();
        Ok(())
    }
}

// The macOS module above carries the live regression. This guard keeps the
// compile-time contract explicit on other targets without an empty test file.
#[cfg(not(target_os = "macos"))]
#[test]
fn watch_self_trigger_regression_is_macos_only() {
    // FSEvents-specific; see the module docs for the inotify rationale.
}
