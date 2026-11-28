use std::{collections::BTreeMap, io, path::Path, process::Stdio, time::Duration};

use axum::http::Uri;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::{fs, io::AsyncWriteExt, process::Command, time::timeout};

use crate::{
    Settings,
    artwork::{Artwork, Poster},
    media_workflow::{Target, Workflow},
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
    #[serde(skip)]
    pub artwork: Option<Artwork>,
    poster: Option<Poster>,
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
                let work_dir = settings.work_dir.clone();
                let mut entries = catalog.entries;
                if entries.iter().any(|entry| entry.poster.is_some()) {
                    entries = match tokio::task::spawn_blocking(move || {
                        for entry in &mut entries {
                            if let Some(poster) = entry.poster.take() {
                                entry.artwork = poster.find(
                                    &work_dir,
                                    &entry.output_directory,
                                    &entry.name,
                                    &entry.sources,
                                );
                            }
                        }
                        entries
                    })
                    .await
                    {
                        Ok(entries) => entries,
                        Err(error) => {
                            report.status = "Catalog unavailable";
                            report.detail = error.to_string();
                            return report;
                        }
                    };
                }
                report.entries = entries;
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
    let (default_name, url) = youtube_subscription(&url)?;
    let name = name.trim();
    let name = if name.is_empty() {
        &default_name
    } else {
        validate_name(name)?;
        name
    };
    let request =
        serde_json::json!({"url": url, "name": name, "category": category, "profiles": profiles});
    edit(settings, "--add-subscription", request).await
}

pub(crate) async fn delete(settings: &Settings, name: String) -> Result<(), String> {
    edit(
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
    validate_name(new_name)?;
    let profiles = profiles.for_run(&[name.to_owned()]);
    edit(
        settings,
        "--rename-subscription",
        serde_json::json!({"name": name, "new_name": new_name, "profiles": profiles.get(name)}),
    )
    .await
    .map(|_| ())
}

fn youtube_subscription(value: &str) -> Result<(String, String), String> {
    const URL_ERROR: &str = "Enter a YouTube channel or playlist URL.";
    const CHANNEL_ERROR: &str = "The YouTube channel URL is invalid.";
    let value = value.trim().split('#').next().unwrap_or_default();
    // HTTP Uri requires ASCII on the wire, including when a pasted handle
    // contains a literal Unicode character.
    let mut encoded = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii() {
            encoded.push(ch);
        } else {
            let mut bytes = [0; 4];
            encoded.extend(utf8_percent_encode(
                ch.encode_utf8(&mut bytes),
                NON_ALPHANUMERIC,
            ));
        }
    }
    let uri: Uri = encoded.parse().map_err(|_| URL_ERROR)?;
    let authority = uri.authority().ok_or(URL_ERROR)?;
    let host = authority.host().to_ascii_lowercase();
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || !matches!(
            host.as_str(),
            "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be"
        )
        || authority.as_str().contains('@')
        || (authority.as_str().contains(':') && !matches!(authority.port_u16(), Some(80 | 443)))
    {
        return Err(URL_ERROR.into());
    }
    let query: Vec<(String, String)> =
        serde_urlencoded::from_str(uri.query().unwrap_or_default()).map_err(|_| URL_ERROR)?;
    let mut playlists = query
        .iter()
        .filter(|(key, id)| key == "list" && !id.is_empty());
    if let Some((_, id)) = playlists.next()
        && (matches!(uri.path(), "/playlist" | "/watch") || host == "youtu.be")
    {
        if playlists.next().is_some()
            || !(2..=100).contains(&id.len())
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("The YouTube playlist ID is invalid.".into());
        }
        return Ok((
            format!("Playlist {id}"),
            format!("https://www.youtube.com/playlist?list={id}"),
        ));
    }

    let path = percent_decode_str(uri.path())
        .decode_utf8()
        .map_err(|_| CHANNEL_ERROR)?;
    let segments: Vec<_> = path.trim_matches('/').split('/').collect();
    if host == "youtu.be" {
        return Err(URL_ERROR.into());
    }
    let (name, tabs) = match segments.as_slice() {
        [handle, tabs @ ..] if handle.starts_with('@') => (&handle[1..], tabs),
        ["channel" | "c" | "user", name, tabs @ ..] => (*name, tabs),
        _ => return Err(URL_ERROR.into()),
    };
    if !(1..=100).contains(&name.chars().count())
        || !name
            .chars()
            .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.' | '-'))
        || !matches!(
            tabs,
            [] | ["videos" | "shorts" | "streams" | "playlists" | "featured"]
        )
    {
        return Err(CHANNEL_ERROR.into());
    }
    Ok((
        name.into(),
        format!(
            "https://www.youtube.com{}",
            uri.path().trim_end_matches('/')
        ),
    ))
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.chars().count() > 100
        || name.starts_with(['~', '+', '='])
        || matches!(name, "." | "..")
        || name
            .chars()
            .any(|ch| ch.is_ascii_control() || r#"<>:"/\|?*"#.contains(ch))
    {
        return Err(
            "Use a subscription name of up to 100 characters without path separators or reserved symbols."
                .into(),
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct SubscriptionEdit {
    name: String,
    url: Option<String>,
    candidates: Vec<YamlPatch>,
    #[serde(default)]
    unchanged: bool,
}

#[derive(Deserialize)]
struct YamlPatch {
    start: usize,
    end: usize,
    text: String,
    fingerprint: String,
    #[serde(default)]
    rank: [i32; 5],
}

impl YamlPatch {
    fn apply(&self, yaml: &str) -> Result<String, String> {
        if self.start > self.end
            || !yaml.is_char_boundary(self.start)
            || !yaml.is_char_boundary(self.end)
        {
            return Err("The validator returned an invalid YAML source range.".into());
        }
        let mut yaml = yaml.to_owned();
        yaml.replace_range(self.start..self.end, &self.text);
        Ok(yaml)
    }
}

async fn edit(
    settings: &Settings,
    flag: &'static str,
    mut request: serde_json::Value,
) -> Result<String, String> {
    let source = YamlSource::read(settings).await?;
    request["yaml"] = serde_json::Value::String(source.original.clone());

    let result = request_adapter(settings, flag, request).await?;
    let mut edit: SubscriptionEdit =
        serde_json::from_slice(&result).map_err(|error| error.to_string())?;
    if edit.unchanged {
        return Ok(edit.name);
    }
    edit.candidates.sort_by_key(|candidate| candidate.rank);
    let mut error =
        "The subscription could not be edited without changing other YAML entries.".to_owned();
    for candidate in edit.candidates {
        let yaml = candidate.apply(&source.original)?;
        let validation = serde_json::json!({
            "name": edit.name, "url": edit.url, "entries_fingerprint": candidate.fingerprint,
        });
        match source.validate(&yaml, validation).await {
            Ok(pending) => {
                source.commit(pending).await?;
                return Ok(edit.name);
            }
            Err(problem) => error = problem,
        }
    }
    Err(error)
}

#[derive(Deserialize)]
struct NormalizationSections {
    global: Option<String>,
    entries: Vec<String>,
    fingerprint: String,
}

pub(crate) struct YamlNormalization {
    pub yaml: String,
    pub approval: String,
    pub changed: bool,
}

pub(crate) async fn normalize(
    settings: &Settings,
    approval: Option<&str>,
) -> Result<YamlNormalization, String> {
    let source = YamlSource::read(settings).await?;
    let result = request_adapter(
        settings,
        "--normalize-sections",
        serde_json::json!({"yaml": source.original}),
    )
    .await?;
    let sections: NormalizationSections =
        serde_json::from_slice(&result).map_err(|error| error.to_string())?;
    let mut yaml = String::from("# Managed by ytdl-sub Web.\n");
    let has_global = sections.global.is_some();
    if let Some(global) = sections.global {
        yaml.push_str("# Global presets apply to each subscription.\n");
        yaml.push_str(&global);
        yaml.push('\n');
    }
    if !sections.entries.is_empty() {
        yaml.push_str(
            "# Subscriptions are listed in run order. Each entry names its presets explicitly.\n",
        );
        yaml.push_str(
            "# The subscription_indent_1 override sets its category in the web frontend.\n",
        );
        yaml.push_str(&sections.entries.join("\n"));
    } else if !has_global {
        yaml.push_str("{}\n");
    }
    let changed = yaml != source.original;
    let mut digest = Sha256::new();
    digest.update(Sha256::digest(source.original.as_bytes()));
    digest.update(Sha256::digest(yaml.as_bytes()));
    digest.update(sections.fingerprint.as_bytes());
    let expected = format!("{:x}", digest.finalize());
    if approval.is_some_and(|approval| approval != expected) {
        return Err("The YAML or configuration changed. Preview normalization again.".into());
    }
    if changed {
        let pending = source
            .validate(
                &yaml,
                serde_json::json!({"fingerprint": sections.fingerprint}),
            )
            .await?;
        if approval.is_some() {
            source.commit(pending).await?;
        }
    }
    Ok(YamlNormalization {
        yaml,
        approval: expected,
        changed,
    })
}

struct YamlSource<'a> {
    settings: &'a Settings,
    directory: &'a Path,
    original: String,
    permissions: std::fs::Permissions,
    _lock: std::fs::File,
}

impl<'a> YamlSource<'a> {
    async fn read(settings: &'a Settings) -> Result<Self, String> {
        let source = &settings.subscriptions;
        let directory = source
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = directory.to_owned();
        let lock = tokio::task::spawn_blocking(move || {
            let directory = std::fs::File::open(parent)?;
            directory.lock()?;
            Ok::<_, io::Error>(directory)
        })
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;

        let metadata = fs::symlink_metadata(source)
            .await
            .map_err(|error| error.to_string())?;
        if !metadata.is_file() {
            return Err("The subscription path must be a regular YAML file.".into());
        }
        let original = fs::read_to_string(source)
            .await
            .map_err(|error| error.to_string())?;
        Ok(Self {
            settings,
            directory,
            original,
            permissions: metadata.permissions(),
            _lock: lock,
        })
    }

    async fn validate(
        &self,
        yaml: &str,
        validation: serde_json::Value,
    ) -> Result<tempfile::NamedTempFile, String> {
        let pending = tempfile::Builder::new()
            .prefix(".subscriptions-")
            .tempfile_in(self.directory)
            .map_err(|error| error.to_string())?;
        fs::write(pending.path(), yaml)
            .await
            .map_err(|error| error.to_string())?;
        let input = serde_json::to_vec(&validation).map_err(|error| error.to_string())?;
        adapter_at(
            self.settings,
            pending.path(),
            Some(("--validate-edit", input)),
        )
        .await
        .map_err(|(status, detail)| format!("{status}. {detail}"))?;
        Ok(pending)
    }

    async fn commit(&self, pending: tempfile::NamedTempFile) -> Result<(), String> {
        let source = &self.settings.subscriptions;
        if !fs::symlink_metadata(source)
            .await
            .map_err(|error| error.to_string())?
            .is_file()
            || fs::read(source).await.map_err(|error| error.to_string())?
                != self.original.as_bytes()
        {
            return Err("The subscription file changed. Reload the page and try again.".into());
        }
        let file = fs::File::from_std(pending.reopen().map_err(|error| error.to_string())?);
        file.set_permissions(self.permissions.clone())
            .await
            .map_err(|error| error.to_string())?;
        file.sync_all().await.map_err(|error| error.to_string())?;
        pending.persist(source).map_err(|error| error.to_string())?;
        Ok(())
    }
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
        let mut targets = media_targets(settings, &temporary, None).await?;
        if targets.len() > 1 {
            return Err(io::Error::other(
                "Expected a single subscription for a media update",
            ));
        }
        let target = targets.pop();
        let key = youtube_key::load(&settings.history_dir)
            .await?
            .map(|key| key.value)
            .filter(|key| !key.is_empty());
        let settings = settings.clone();
        let snapshot = temporary.clone();
        let approval = approval.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let shorts = |name: &str, owners: &std::collections::BTreeSet<String>| {
                subscription_shorts(&settings, &snapshot, name, owners)
            };
            let workflow = Workflow::new(&settings.history_dir, key.as_deref(), &shorts);
            let result = workflow.update(target.as_ref(), &yaml, approval.as_deref(), year)?;
            serde_json::from_value(result).map_err(io::Error::other)
        })
        .await?
    }
    .await;
    if let Err(error) = fs::remove_file(temporary).await
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("Unable to remove media update snapshot: {error}");
    }
    result.map_err(|error| error.to_string())
}

pub(crate) async fn media_targets(
    settings: &Settings,
    path: &Path,
    filter: Option<&str>,
) -> io::Result<Vec<Target>> {
    let request = serde_json::to_vec(&serde_json::json!({"name_filter": filter}))?;
    let result = adapter_at(settings, path, Some(("--media-targets", request)))
        .await
        .map_err(|(status, detail)| io::Error::other(format!("{status}. {detail}")))?;
    serde_json::from_slice(&result).map_err(io::Error::other)
}

pub(crate) fn subscription_shorts(
    settings: &Settings,
    path: &Path,
    name: &str,
    owners: &std::collections::BTreeSet<String>,
) -> io::Result<std::collections::BTreeSet<String>> {
    use std::io::Write;

    let mut command = std::process::Command::new(&settings.python);
    command
        .arg("-c")
        .arg(include_str!("../scripts/validate_subscriptions.py"))
        .arg(path)
        .current_dir(&settings.work_dir)
        .env_remove(youtube_key::ENV_NAME)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(config) = &settings.config {
        command.arg(config);
    }
    let mut child = command.arg("--channel-shorts").spawn()?;
    let input = serde_json::to_vec(&serde_json::json!({"name": name, "owners": owners}))?;
    let result = child
        .stdin
        .take()
        .expect("Shorts request uses piped stdin")
        .write_all(&input);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    result?;
    serde_json::from_slice(&output.stdout).map_err(io::Error::other)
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
    adapter_at(settings, &settings.subscriptions, request).await
}

async fn adapter_at(
    settings: &Settings,
    path: &Path,
    request: Option<(&str, Vec<u8>)>,
) -> Result<Vec<u8>, (&'static str, String)> {
    let mut command = Command::new(&settings.python);
    command
        .arg("-c")
        .arg(include_str!("../scripts/validate_subscriptions.py"))
        .arg(path)
        .current_dir(&settings.work_dir)
        .env_remove(youtube_key::ENV_NAME)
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
