//! Append-only 2-file packfile adapter (`blobs.data` + `blobs.index`) for
//! [`super`] pipeline driver blobs.
//!
//! Replaces up to ~77,500 individual `VICBLOB1` files per scope directory with
//! two crash-safe append-only files while preserving seamless read fallback to
//! existing per-file legacy `VICBLOB1` entries.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use larp_pipeline::{
    PackfileOptions, PackfileStore, ReadOutcome, WriterHook, packfile_cache_enabled,
};

const PACK_NAME: &str = "blobs";
const SCOPE_DOMAIN: &[u8] = b"larp-gpu-blobs-pack-v1\0";

/// Returns whether `LARP_PACKFILE_CACHE` is enabled (default ON).
pub(super) fn enabled() -> bool {
    packfile_cache_enabled()
}

fn scope_digest(dir: &Path) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(SCOPE_DOMAIN);
    if let Some(leaf) = dir.file_name() {
        h.update(leaf.as_encoded_bytes());
    }
    *h.finalize().as_bytes()
}

fn key_for_name(name: &str) -> [u8; 32] {
    *blake3::hash(name.as_bytes()).as_bytes()
}

fn writer_policy() -> WriterHook {
    let current_bulk = Mutex::new(None);
    WriterHook(Arc::new(move || {
        super::super::make::sync_worker_priority(
            super::super::make::bulk_building(),
            &mut current_bulk.lock().unwrap_or_else(|e| e.into_inner()),
        );
    }))
}

/// Packfile-backed driver blob store inside a single blob scope directory.
pub(super) struct BlobsPack {
    store: PackfileStore,
}

impl BlobsPack {
    fn options(max_queue_bytes: u64) -> PackfileOptions {
        PackfileOptions {
            max_queue_bytes,
            writer_thread_name: Some("larp-blob-pack".to_owned()),
            before_batch: Some(writer_policy()),
            ..PackfileOptions::default()
        }
    }

    pub(super) fn open(dir: &Path, max_queue_bytes: u64) -> Option<Arc<Self>> {
        match PackfileStore::open_with_options(
            dir,
            PACK_NAME,
            scope_digest(dir),
            Self::options(max_queue_bytes),
        ) {
            Ok(store) => {
                let st = store.open_stats();
                tracing::debug!(
                    dir = %dir.display(),
                    entries = st.live_entries,
                    data_mb = st.data_bytes >> 20,
                    rebuilt = st.rebuilt_index,
                    merged_shards = st.merged_shards,
                    "pipeline blobs: packfile opened"
                );
                Some(Arc::new(Self { store }))
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    dir = %dir.display(),
                    "pipeline blobs: packfile open failed, falling back to legacy per-file blobs"
                );
                None
            }
        }
    }

    pub(super) fn contains(&self, name: &str) -> bool {
        self.store.contains(&key_for_name(name))
    }

    pub(super) fn read(&self, name: &str) -> ReadOutcome {
        self.store.get_checked(&key_for_name(name))
    }

    pub(super) fn write(
        &self,
        name: &str,
        blob: &[u8],
        replace: bool,
        patience: Duration,
        may_wait: impl Fn() -> bool,
    ) -> bool {
        self.store
            .put_bytes_waiting(key_for_name(name), blob, replace, patience, may_wait)
    }

    pub(super) fn invalidate(&self, name: &str) {
        self.store.delete(key_for_name(name));
    }

    pub(super) fn flush(&self, timeout: Duration) -> bool {
        matches!(self.store.flush_timeout(timeout), Ok(true))
    }

    #[cfg(test)]
    pub(super) fn flush_blocking(&self) {
        self.store.flush().expect("packfile flush");
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.store.len()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use windows::Win32::Foundation::E_INVALIDARG;

    use super::super::*;
    use super::*;

    const PSO_1: &str = "0123456789abcdef0123456789abcdef";
    const PSO_2: &str = "fedcba9876543210fedcba9876543210";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target")
                .join(format!("larp-blobs-pack-{tag}-{}-{seq}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn packfile_store_writes_two_files_and_reopens_warm() {
        let dir = TempDir::new("warm");
        let blob1: Arc<[u8]> = Arc::from(&b"compiled-blob-one"[..]);
        let blob2: Arc<[u8]> = Arc::from(&b"compiled-blob-two"[..]);

        {
            let store = Store::new_with_packfile(dir.0.clone(), true);
            assert!(store.pack.is_some());
            pipeline_in(
                Some(&store),
                PSO_1,
                "compute",
                |cached| {
                    assert!(cached.is_none());
                    Ok(Arc::clone(&blob1))
                },
                |pso| Ok(Arc::clone(pso)),
            )
            .unwrap();
            pipeline_in(
                Some(&store),
                PSO_2,
                "graphics",
                |cached| {
                    assert!(cached.is_none());
                    Ok(Arc::clone(&blob2))
                },
                |pso| Ok(Arc::clone(pso)),
            )
            .unwrap();
            store.pack.as_ref().unwrap().flush_blocking();
            assert_eq!(store.pack.as_ref().unwrap().len(), 2);

            let mut names: Vec<_> = fs::read_dir(&dir.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            assert_eq!(names, vec!["blobs.data", "blobs.index", "blobs.lock"]);
        }

        let store = Store::new_with_packfile(dir.0.clone(), true);
        assert!(store.on_disk(PSO_1));
        assert!(store.on_disk(PSO_2));
        pipeline_in(
            Some(&store),
            PSO_1,
            "compute",
            |cached| {
                assert_eq!(cached, Some(&b"compiled-blob-one"[..]));
                Ok(Arc::clone(&blob1))
            },
            |pso| Ok(Arc::clone(pso)),
        )
        .unwrap();
    }

    #[test]
    fn packfile_reads_legacy_vicblob1_fallback_and_replaces_refused() {
        let dir = TempDir::new("legacy-fallback");
        let legacy_blob = b"legacy-per-file-driver-blob";
        write_legacy(&dir.0, PSO_1, legacy_blob, false);

        let store = Store::new_with_packfile(dir.0.clone(), true);
        assert!(store.on_disk(PSO_1));
        pipeline_in(
            Some(&store),
            PSO_1,
            "graphics",
            |cached| {
                assert_eq!(cached, Some(&legacy_blob[..]));
                Ok(Arc::<[u8]>::from(&legacy_blob[..]))
            },
            |pso| Ok(Arc::clone(pso)),
        )
        .unwrap();

        let fresh_blob: Arc<[u8]> = Arc::from(&b"fresh-recompiled-blob"[..]);
        let saw_refusal = std::sync::atomic::AtomicBool::new(false);
        pipeline_in(
            Some(&store),
            PSO_1,
            "graphics",
            |cached| {
                if cached == Some(&legacy_blob[..]) {
                    saw_refusal.store(true, Ordering::Relaxed);
                    return Err(E_INVALIDARG.into());
                }
                assert!(cached.is_none());
                Ok(Arc::clone(&fresh_blob))
            },
            |pso| Ok(Arc::clone(pso)),
        )
        .unwrap();
        assert!(saw_refusal.load(Ordering::Relaxed));
        store.pack.as_ref().unwrap().flush_blocking();

        let reopened = Store::new_with_packfile(dir.0.clone(), true);
        pipeline_in(
            Some(&reopened),
            PSO_1,
            "graphics",
            |cached| {
                assert_eq!(cached, Some(&b"fresh-recompiled-blob"[..]));
                Ok(Arc::clone(&fresh_blob))
            },
            |pso| Ok(Arc::clone(pso)),
        )
        .unwrap();
    }

    #[test]
    fn the_blob_pack_writer_uses_larp_blob_pack_thread_name() {
        let dir = TempDir::new("writer-policy");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut options = BlobsPack::options(1 << 20);
        let policy = options.before_batch.take().expect("the blob pack sets a writer policy");
        let probe = Arc::clone(&seen);
        options.before_batch = Some(WriterHook(Arc::new(move || {
            (policy.0)();
            let name = std::thread::current().name().map(str::to_owned);
            probe.lock().unwrap().push(name);
        })));
        let store = PackfileStore::open_with_options(&dir.0, PACK_NAME, scope_digest(&dir.0), options).unwrap();
        store.put([7; 32], b"blob".to_vec()).unwrap();
        store.flush().unwrap();
        drop(store);
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        for name in seen.iter() {
            assert_eq!(name.as_deref(), Some("larp-blob-pack"));
        }
    }
}
