use std::{collections::BTreeMap, io, path::Path, process::Stdio, time::Duration};

use serde::Deserialize;
use tokio::{fs, io::AsyncWriteExt, process::Command, time::timeout};

use crate::{
    Settings,
    artwork::Artwork,
    profiles::{Candidate, Kind, Profiles, SharedProfile},
    youtube_key,
};

#[derive(Clone, Deserialize)]
pub(crate) struct Subscription {
    pub name: String,
    pub category: String,
    pub sources: Vec<String>,
    pub output_directory: String,
    pub archive_entries: usize,
    pub artwork: Option<Artwork>,
    pub input_options: String,
    pub output_options: String,
    #[serde(default)]
    profile_candidates: Vec<Candidate>,
}

impl Subscription {
    pub fn matches_profile(&self, kind: Kind, name: &str, profiles: &Profiles) -> bool {
        let (assigned, definitions) = match kind {
            Kind::Input => (profiles.input_for(&self.name), &profiles.input),
            Kind::Output => (profiles.output_for(&self.name), &profiles.output),
        };
        if !assigned.is_empty() {
            return assigned == name;
        }
        definitions.get(name).is_some_and(|settings| {
            self.profile_candidates
                .iter()
                .any(|candidate| candidate.kind == kind && &candidate.settings == settings)
        })
    }
}

#[derive(Clone, Deserialize)]
pub(crate) struct GlobalSetting {
    pub name: String,
    pub settings: String,
}

#[derive(Deserialize)]
struct Catalog {
    entries: Vec<Subscription>,
    global_settings: Vec<GlobalSetting>,
    validation_error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Report {
    pub raw: String,
    pub status: &'static str,
    pub detail: String,
    pub entries: Vec<Subscription>,
    pub global_settings: Vec<GlobalSetting>,
}

impl Report {
    pub fn shared_profiles(&self) -> Vec<SharedProfile> {
        let mut groups = BTreeMap::new();
        for entry in &self.entries {
            for candidate in &entry.profile_candidates {
                let shared = groups
                    .entry((candidate.kind, candidate.settings.as_str()))
                    .or_insert_with(|| SharedProfile {
                        candidate: candidate.clone(),
                        subscriptions: 0,
                    });
                shared.subscriptions += 1;
            }
        }
        groups
            .into_values()
            .filter(|shared| shared.subscriptions >= 2)
            .collect()
    }
}

pub(crate) async fn inspect(settings: &Settings) -> Report {
    let mut report = Report {
        raw: String::new(),
        status: "Read error",
        detail: String::new(),
        entries: Vec::new(),
        global_settings: Vec::new(),
    };
    match fs::read(&settings.subscriptions).await {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(raw) => report.raw = raw,
            Err(error) => {
                report.raw = String::from_utf8_lossy(error.as_bytes()).into_owned();
                report.detail =
                    "The file contains invalid UTF-8. Unreadable bytes are shown as �.".into();
                return report;
            }
        },
        Err(error) => {
            report.detail = error.to_string();
            return report;
        }
    }

    let (status, detail) = match adapter(settings, None).await {
        Ok(output) => match serde_json::from_slice::<Catalog>(&output) {
            Ok(catalog) => {
                report.entries = catalog.entries;
                report.global_settings = catalog.global_settings;
                match catalog.validation_error {
                    Some(error) => ("Subscription or config validation error", error),
                    None => ("Valid", String::new()),
                }
            }
            Err(error) => ("Invalid validator response", error.to_string()),
        },
        Err(error) => error,
    };
    report.status = status;
    report.detail = detail;
    report
}

pub(crate) async fn snapshot(
    settings: &Settings,
    names: &[String],
    profiles: &Profiles,
) -> Result<Vec<u8>, String> {
    let request = serde_json::json!({"names": names, "profiles": profiles.for_run(names)});
    request_adapter(settings, "--snapshot", request).await
}

pub(crate) async fn check_profile(
    settings: &Settings,
    kind: Kind,
    text: &str,
) -> Result<(), String> {
    let request = serde_json::json!({"kind": kind.key(), "text": text});
    request_adapter(settings, "--check-profile", request)
        .await
        .map(|_| ())
}

pub(crate) async fn add(
    settings: &Settings,
    url: String,
    name: String,
    category: String,
    profiles: BTreeMap<&str, &str>,
) -> Result<String, String> {
    let request =
        serde_json::json!({"url": url, "name": name, "category": category, "profiles": profiles});
    request_adapter(settings, "--add-subscription", request)
        .await
        .and_then(|bytes| String::from_utf8(bytes).map_err(|error| error.to_string()))
        .map(|name| name.trim_end_matches(['\r', '\n']).to_owned())
}

pub(crate) async fn delete(settings: &Settings, name: String) -> Result<(), String> {
    request_adapter(
        settings,
        "--delete-subscription",
        serde_json::json!({"name": name}),
    )
    .await
    .map(|_| ())
}

pub(crate) async fn rename(
    settings: &Settings,
    name: &str,
    new_name: &str,
    profiles: &Profiles,
) -> Result<(), String> {
    let profiles = profiles.for_run(&[name.to_owned()]);
    request_adapter(
        settings,
        "--rename-subscription",
        serde_json::json!({"name": name, "new_name": new_name, "profiles": profiles.get(name)}),
    )
    .await
    .map(|_| ())
}

const MEDIA_EXPORTER: &[u8] = include_bytes!("../scripts/export_media_pilot.py");

pub(crate) async fn youtube_tv_command(
    settings: &Settings,
    subscriptions: &Path,
    phase: &str,
) -> io::Result<Command> {
    let mut command = Command::new(&settings.python);
    command
        .arg("-c")
        .arg(include_str!("../scripts/validate_subscriptions.py"))
        .arg(subscriptions)
        .current_dir(&settings.work_dir)
        .stdin(Stdio::piped())
        .kill_on_drop(true);
    if let Some(config) = &settings.config {
        command.arg(config);
    }
    command
        .args(["--youtube-tv-export", phase, "--export-state"])
        .arg(&settings.history_dir);
    if let Some(key) = youtube_key::load(&settings.history_dir).await? {
        command.env(youtube_key::ENV_NAME, key.value);
    }
    Ok(command)
}

pub(crate) async fn write_exporter(child: &mut tokio::process::Child) -> io::Result<()> {
    child
        .stdin
        .take()
        .expect("exporter stdin is piped")
        .write_all(MEDIA_EXPORTER)
        .await
}

#[derive(Default, Deserialize)]
pub(crate) struct MediaUpdatePlan {
    pub library: String,
    pub archive: String,
    pub files: Vec<MediaUpdateFile>,
    pub metadata: Vec<String>,
    pub issues: Vec<String>,
    pub approval: String,
    #[serde(default)]
    pub renumbering: Vec<EpisodeNumberChange>,
    pub visible_uploads: Option<usize>,
    #[serde(default)]
    pub publication_order: bool,
}

#[derive(Deserialize)]
pub(crate) struct EpisodeNumberChange {
    pub title: String,
    pub before: String,
    pub after: u16,
    pub season: Option<u16>,
}

#[derive(Deserialize)]
pub(crate) struct MediaUpdateFile {
    pub source: String,
    pub destination: String,
    pub action: String,
}

pub(crate) async fn update_media(
    settings: &Settings,
    subscription: &str,
    profiles: &Profiles,
    approval: Option<&str>,
    year: Option<u16>,
) -> Result<MediaUpdatePlan, String> {
    let names = [subscription.to_owned()];
    let yaml = snapshot(settings, &names, profiles).await?;
    let temporary = settings
        .history_dir
        .join(format!(".media-update-{}.yaml", uuid::Uuid::new_v4()));
    let result = async {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temporary).await?;
        file.write_all(&yaml).await?;
        drop(file);
        let phase = if approval.is_some() {
            "apply"
        } else {
            "preview"
        };
        let mut command = youtube_tv_command(settings, &temporary, phase).await?;
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(approval) = approval {
            command.arg("--export-approval").arg(approval);
        }
        if let Some(year) = year {
            command.arg("--renumber-year").arg(year.to_string());
        }
        let mut child = command.spawn()?;
        write_exporter(&mut child).await?;
        child.wait_with_output().await
    }
    .await;
    if let Err(error) = fs::remove_file(temporary).await
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("Unable to remove media update snapshot: {error}");
    }
    let output = result.map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().into());
    }
    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())
}

async fn request_adapter(
    settings: &Settings,
    flag: &'static str,
    request: serde_json::Value,
) -> Result<Vec<u8>, String> {
    let bytes = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    adapter(settings, Some((flag, bytes)))
        .await
        .map_err(|(status, detail)| format!("{status}. {detail}"))
}

async fn adapter(
    settings: &Settings,
    request: Option<(&str, Vec<u8>)>,
) -> Result<Vec<u8>, (&'static str, String)> {
    let mut command = Command::new(&settings.python);
    command
        .arg("-c")
        .arg(include_str!("../scripts/validate_subscriptions.py"))
        .arg(&settings.subscriptions)
        .current_dir(&settings.work_dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(config) = &settings.config {
        command.arg(config);
    }
    if let Some((flag, _)) = &request {
        command.arg(flag).stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }

    let output = match timeout(Duration::from_secs(30), async {
        let mut child = command.spawn()?;
        if let Some((_, request)) = request {
            let mut stdin = child.stdin.take().expect("adapter stdin is piped");
            if let Err(error) = stdin.write_all(&request).await
                && error.kind() != io::ErrorKind::BrokenPipe
            {
                return Err(error);
            }
        }
        child.wait_with_output().await
    })
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(("Validator unavailable", error.to_string())),
        Err(_) => {
            return Err((
                "Validator timed out",
                "Validation exceeded 30 seconds.".into(),
            ));
        }
    };
    if output.status.success() {
        return Ok(output.stdout);
    }
    let status = match output.status.code() {
        Some(2) => "YAML parse or document error",
        Some(3) => "Subscription or config validation error",
        _ => "Validator error",
    };
    Err((
        status,
        String::from_utf8_lossy(&output.stderr).trim().into(),
    ))
}
