use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use tokio::{fs, sync::Mutex};

use crate::{
    Settings,
    subscriptions::{Report, inspect},
};

const ARCHIVE_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    inode: u64,
}

impl FileStamp {
    async fn read(path: &Path) -> Result<Self, io::ErrorKind> {
        let metadata = fs::metadata(path).await.map_err(|error| error.kind())?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            length: metadata.len(),
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }
}

#[derive(PartialEq, Eq)]
struct Inputs {
    subscriptions: Result<FileStamp, io::ErrorKind>,
    config: Result<FileStamp, io::ErrorKind>,
}

struct Cached {
    inputs: Inputs,
    generation: u64,
    built_at: Instant,
    report: Arc<Report>,
}

pub(crate) struct CatalogCache {
    settings: Settings,
    cached: Mutex<Option<Cached>>,
    refresh: Arc<Mutex<()>>,
    generation: AtomicU64,
}

impl CatalogCache {
    pub fn new(settings: Settings) -> Arc<Self> {
        Arc::new(Self {
            settings,
            cached: Mutex::new(None),
            refresh: Arc::new(Mutex::new(())),
            generation: AtomicU64::new(0),
        })
    }

    async fn inputs(&self) -> Inputs {
        let default_config = self.settings.work_dir.join("config.yaml");
        let config = self.settings.config.as_deref().unwrap_or(&default_config);
        let (subscriptions, config) = tokio::join!(
            FileStamp::read(&self.settings.subscriptions),
            FileStamp::read(config),
        );
        Inputs {
            subscriptions,
            config,
        }
    }

    fn needs_refresh(&self, cached: &Cached) -> bool {
        cached.generation != self.generation.load(Ordering::Relaxed)
            || cached.built_at.elapsed() >= ARCHIVE_REFRESH_INTERVAL
    }

    pub async fn get(self: &Arc<Self>) -> Arc<Report> {
        let inputs = self.inputs().await;
        if let Some(cached) = self.cached.lock().await.as_ref()
            && cached.inputs == inputs
        {
            if self.needs_refresh(cached) {
                self.refresh_in_background();
            }
            return Arc::clone(&cached.report);
        }

        // YAML changes must be reflected before serving a page. Concurrent readers
        // share the same validation instead of starting multiple Python processes.
        let _refresh = self.refresh.lock().await;
        let inputs = self.inputs().await;
        if let Some(cached) = self.cached.lock().await.as_ref()
            && cached.inputs == inputs
        {
            return Arc::clone(&cached.report);
        }
        self.rebuild(inputs).await
    }

    pub fn invalidate(self: &Arc<Self>) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.refresh_in_background();
    }

    fn refresh_in_background(self: &Arc<Self>) {
        let Ok(refresh) = Arc::clone(&self.refresh).try_lock_owned() else {
            return;
        };
        let cache = Arc::clone(self);
        tokio::spawn(async move {
            let _refresh = refresh;
            let inputs = cache.inputs().await;
            cache.rebuild(inputs).await;
        });
    }

    async fn rebuild(&self, inputs: Inputs) -> Arc<Report> {
        let generation = self.generation.load(Ordering::Relaxed);
        let report = Arc::new(inspect(&self.settings).await);
        // Keep the old entry if the inputs were replaced during validation. The
        // next reader will see the new fingerprint and validate it again.
        if self.inputs().await == inputs {
            *self.cached.lock().await = Some(Cached {
                inputs,
                generation,
                built_at: Instant::now(),
                report: Arc::clone(&report),
            });
        }
        report
    }
}
