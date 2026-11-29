use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    process::Command,
    sync::Mutex,
};
use uuid::Uuid;

use crate::{
    Settings,
    catalog::CatalogCache,
    media_workflow::Workflow,
    subscriptions::{media_targets, subscription_shorts},
    youtube_key,
};

#[derive(Clone)]
pub(crate) struct History {
    path: PathBuf,
    active: Arc<Mutex<()>>,
    _lock: Arc<File>,
    catalog: Arc<CatalogCache>,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Run {
    pub id: Uuid,
    #[serde(default)]
    pub mode: RunMode,
    #[serde(default)]
    pub name_filter: Option<String>,
    #[serde(default)]
    pub selected_names: Vec<String>,
    #[serde(default)]
    pub schedule: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub error: Option<String>,
    pub interrupted: bool,
}

#[derive(Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunMode {
    #[default]
    Download,
    DryRun,
}

impl RunMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Download => "Download",
            Self::DryRun => "Dry run",
        }
    }
}

impl Run {
    pub fn is_running(&self) -> bool {
        self.ended_at.is_none() && !self.interrupted
    }

    pub fn status(&self) -> &'static str {
        if self.interrupted {
            "Interrupted"
        } else if self.ended_at.is_none() {
            "Running"
        } else if self.error.is_some() {
            "Execution error"
        } else if self.exit_code == Some(0) {
            "Exited successfully"
        } else {
            "Exited unsuccessfully"
        }
    }

    fn record_exit(&mut self, status: ExitStatus) {
        self.exit_code = status.code();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            self.signal = status.signal();
        }
    }
}

pub(crate) enum StartError {
    Busy,
    Storage(io::Error),
}

impl History {
    pub async fn open(path: PathBuf, catalog: Arc<CatalogCache>) -> io::Result<Self> {
        fs::create_dir_all(&path).await?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join(".lock"))?;
        lock.try_lock().map_err(io::Error::from)?;

        let history = Self {
            path,
            active: Arc::new(Mutex::new(())),
            _lock: Arc::new(lock),
            catalog,
        };
        for mut run in history.list().await? {
            if run.ended_at.is_none() && !run.interrupted {
                run.interrupted = true;
                history.save(&run).await?;
            }
        }
        Ok(history)
    }

    fn directory(&self, id: Uuid) -> PathBuf {
        self.path.join(id.to_string())
    }

    pub async fn get(&self, id: Uuid) -> io::Result<Run> {
        let bytes = fs::read(self.directory(id).join("run.json")).await?;
        let run: Run = serde_json::from_slice(&bytes)?;
        if run.id != id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Run ID mismatch",
            ));
        }
        Ok(run)
    }

    pub async fn list(&self) -> io::Result<Vec<Run>> {
        let mut entries = fs::read_dir(&self.path).await?;
        let mut runs = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| Uuid::parse_str(name).ok())
            {
                match self.get(id).await {
                    Ok(run) => runs.push(run),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => eprintln!("Unable to load run {id}: {error}"),
                }
            }
        }
        runs.sort_unstable_by_key(|run| std::cmp::Reverse(run.started_at));
        Ok(runs)
    }

    async fn save(&self, run: &Run) -> io::Result<()> {
        let directory = self.directory(run.id);
        let pending = directory.join("run.json.tmp");
        fs::write(&pending, serde_json::to_vec_pretty(run)?).await?;
        fs::rename(pending, directory.join("run.json")).await
    }

    pub(crate) fn lock_idle(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, StartError> {
        self.active
            .clone()
            .try_lock_owned()
            .map_err(|_| StartError::Busy)
    }

    pub async fn start(
        &self,
        settings: Settings,
        mode: RunMode,
        name_filter: Option<String>,
        selected_names: Vec<String>,
        selected_yaml: Option<Vec<u8>>,
        schedule: Option<String>,
    ) -> Result<Uuid, StartError> {
        let guard = self.lock_idle()?;
        let id = Uuid::new_v4();
        fs::create_dir(self.directory(id))
            .await
            .map_err(StartError::Storage)?;
        let mut run = Run {
            id,
            mode,
            name_filter,
            selected_names,
            schedule,
            started_at: Utc::now(),
            ended_at: None,
            exit_code: None,
            signal: None,
            error: None,
            interrupted: false,
        };
        self.save(&run).await.map_err(StartError::Storage)?;

        let history = self.clone();
        tokio::spawn(async move {
            match execute(&settings, &history.directory(id), &run, selected_yaml).await {
                Ok((status, export_error)) => {
                    run.record_exit(status);
                    run.error = export_error;
                }
                Err(error) => run.error = Some(error.to_string()),
            }
            run.ended_at = Some(Utc::now());
            if let Err(error) = history.save(&run).await {
                eprintln!("Unable to save result for run {id}: {error}");
            }
            if matches!(run.mode, RunMode::Download) {
                history.catalog.invalidate();
            }
            drop(guard);
        });
        Ok(id)
    }

    pub async fn logs(&self, id: Uuid) -> io::Result<(String, String)> {
        let directory = self.directory(id);
        tokio::try_join!(
            read_log(directory.join("stdout.log")),
            read_log(directory.join("stderr.log")),
        )
    }
}

async fn execute(
    settings: &Settings,
    directory: &Path,
    run: &Run,
    selected_yaml: Option<Vec<u8>>,
) -> io::Result<(ExitStatus, Option<String>)> {
    let stdout = fs::File::create(directory.join("stdout.log"))
        .await?
        .into_std()
        .await;
    let stderr = fs::File::create(directory.join("stderr.log"))
        .await?
        .into_std()
        .await;
    let mut command = Command::new(&settings.executable);
    command
        .current_dir(&settings.work_dir)
        .env("PYTHONUNBUFFERED", "1")
        .env_remove(youtube_key::ENV_NAME)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .kill_on_drop(true)
        .arg("--suppress-colors");
    if let Some(config) = &settings.config {
        command.arg("--config").arg(config);
    }
    if matches!(run.mode, RunMode::DryRun) {
        command.arg("--dry-run");
    }
    let snapshot_path = directory.join("selected.yaml");
    let subscriptions = if let Some(yaml) = selected_yaml {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&snapshot_path).await?;
        file.write_all(&yaml).await?;
        file.flush().await?;
        &snapshot_path
    } else {
        &settings.subscriptions
    };
    command.arg("sub").arg(subscriptions);
    if let Some(filter) = &run.name_filter {
        command.arg(format!("--match={filter}"));
    }
    let export_enabled = matches!(run.mode, RunMode::Download)
        && fs::read(subscriptions).await.is_ok_and(|yaml| {
            let setting = b"web_youtube_tv_library";
            yaml.windows(setting.len()).any(|window| window == setting)
        });
    let result = async {
        if export_enabled {
            youtube_tv_export(settings, directory, subscriptions, run, "before").await?;
        }
        let status = command.spawn()?.wait().await?;
        let export_error = if export_enabled && status.success() {
            youtube_tv_export(settings, directory, subscriptions, run, "after")
                .await
                .err()
                .map(|error| error.to_string())
        } else {
            None
        };
        Ok((status, export_error))
    }
    .await;
    if subscriptions == &snapshot_path
        && let Err(error) = fs::remove_file(&snapshot_path).await
    {
        eprintln!(
            "Unable to remove run snapshot {}: {error}",
            snapshot_path.display()
        );
    }
    result
}

async fn youtube_tv_export(
    settings: &Settings,
    directory: &Path,
    subscriptions: &Path,
    run: &Run,
    phase: &str,
) -> io::Result<()> {
    use std::io::Write;

    let mut stderr = OpenOptions::new()
        .append(true)
        .open(directory.join("stderr.log"))?;
    let result = async {
        let targets = media_targets(settings, subscriptions, run.name_filter.as_deref()).await?;
        let key = youtube_key::load(settings)
            .await?
            .map(|key| key.value)
            .filter(|key| !key.is_empty());
        let settings = settings.clone();
        let subscriptions = subscriptions.to_owned();
        let before = phase == "before";
        let mut stdout = OpenOptions::new()
            .append(true)
            .open(directory.join("stdout.log"))?;
        tokio::task::spawn_blocking(move || {
            let shorts = |name: &str, owners: &std::collections::BTreeSet<String>| {
                subscription_shorts(&settings, &subscriptions, name, owners)
            };
            let workflow = Workflow::new(&settings.history_dir, key.as_deref(), &shorts);
            if before {
                workflow.before(&targets)
            } else {
                workflow.after(&targets, &mut stdout)
            }
        })
        .await?
    }
    .await;
    if let Err(error) = result {
        writeln!(stderr, "YouTube TV export failed: {error}")?;
        return Err(io::Error::other(format!(
            "YouTube TV export failed ({phase} downloads). See the run console."
        )));
    }
    Ok(())
}

async fn read_log(path: PathBuf) -> io::Result<String> {
    const DISPLAY_BYTES: u64 = 128 * 1024;

    let mut file = match fs::File::open(path).await {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    let offset = file.metadata().await?.len().saturating_sub(DISPLAY_BYTES);
    file.seek(io::SeekFrom::Start(offset)).await?;
    let mut bytes = Vec::new();
    file.take(DISPLAY_BYTES).read_to_end(&mut bytes).await?;
    let output = String::from_utf8_lossy(&bytes);
    if offset == 0 {
        Ok(output.into_owned())
    } else {
        Ok(format!("[Showing the last 128 KiB]\n{output}"))
    }
}
