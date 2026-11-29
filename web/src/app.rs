use std::{collections::BTreeMap, io, sync::Arc, time::Duration};

use chrono::{Datelike, Local, NaiveTime, Utc};

use askama::Template;
use axum::{
    Extension, Form, Json, Router,
    body::{Bytes, to_bytes},
    extract::{Path, Query, RawForm, State},
    http::{StatusCode, Uri, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::{
    Settings,
    artwork::Artwork,
    auth::{Auth, Session},
    catalog::CatalogCache,
    profiles::{Assignment, Kind, ProfileStore, Profiles},
    runs::{History, Run, RunMode, StartError},
    schedules::{ActivityStatus, Clock, Schedule, ScheduleActivity, Schedules},
    subscriptions::{
        MediaUpdatePlan, Report, Subscription, add, check_profile, delete, inspect, normalize,
        rename, snapshot, update_media,
    },
    youtube_key,
};

#[derive(Clone)]
struct App {
    settings: Settings,
    history: Arc<History>,
    catalog: Arc<CatalogCache>,
    profiles: Arc<Mutex<ProfileStore>>,
    artwork: Arc<Mutex<BTreeMap<Uuid, Artwork>>>,
    renumber_job: Arc<Mutex<Option<RenumberJob>>>,
}

pub async fn router(settings: Settings) -> io::Result<Router> {
    let catalog = CatalogCache::new(settings.clone());
    let history = History::open(settings.history_dir.clone(), Arc::clone(&catalog)).await?;
    youtube_key::initialize(&settings).await?;
    let auth = Auth::open(&settings.history_dir)?;
    let mut profiles = ProfileStore::open(&settings.history_dir)?;
    let report = catalog.get().await;
    if report.status == "Valid" {
        let shared = report.shared_profiles();
        if !shared.is_empty() {
            profiles.import(&shared).map_err(io::Error::other)?;
        }
    }
    let app = App {
        settings,
        history: Arc::new(history),
        catalog,
        profiles: Arc::new(Mutex::new(profiles)),
        artwork: Arc::new(Mutex::new(BTreeMap::new())),
        renumber_job: Arc::new(Mutex::new(None)),
    };
    start_scheduler(&app);
    let protected = Router::new()
        .route("/", get(subscriptions))
        .route("/subscriptions", axum::routing::post(add_subscription))
        .route(
            "/subscriptions/delete",
            axum::routing::post(delete_subscription),
        )
        .route(
            "/subscriptions/normalize",
            axum::routing::post(normalize_subscriptions),
        )
        .route(
            "/subscriptions/rename",
            axum::routing::post(rename_subscription),
        )
        .route(
            "/subscriptions/update-media",
            axum::routing::post(media_update),
        )
        .route("/subscriptions/renumbering/{id}", get(renumber_status))
        .route("/subscriptions/renumbering/{id}/ready", get(renumber_ready))
        .route("/artwork/{id}", get(artwork))
        .route("/settings", get(settings_page).post(save_profile))
        .route(
            "/settings/youtube-key",
            axum::routing::post(save_youtube_key),
        )
        .route("/settings/delete", axum::routing::post(delete_profile))
        .route(
            "/help",
            get(|Extension(session): Extension<Session>| async move {
                page(HelpPage {
                    token: session.csrf,
                })
            }),
        )
        .route(
            "/subscriptions/assign",
            axum::routing::post(assign_profiles),
        )
        .route("/profiles", get(|| async { Redirect::to("/settings") }))
        .route("/runs", get(runs).post(start))
        .route("/runs/{id}", get(run))
        .route("/runs/{id}/console", get(console))
        .route("/settings/schedules", axum::routing::post(save_schedule))
        .route(
            "/settings/schedules/time-zone",
            axum::routing::post(save_schedule_time_zone),
        )
        .route(
            "/settings/schedules/delete",
            axum::routing::post(delete_schedule),
        )
        .route(
            "/subscriptions/schedule",
            axum::routing::post(assign_schedule),
        )
        .with_state(app);
    Ok(auth
        .protect(protected)
        .route("/healthz", get(|| async { StatusCode::NO_CONTENT })))
}

fn start_scheduler(app: &App) {
    let profiles = Arc::downgrade(&app.profiles);
    let history = Arc::downgrade(&app.history);
    let settings = app.settings.clone();
    let mut clock = Clock::new(Utc::now());
    let mut last_scheduled_run: Option<(Uuid, Uuid)> = None;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let (Some(store), Some(history)) = (profiles.upgrade(), history.upgrade()) else {
                break;
            };
            let store = store.lock().await;
            let schedules = match store.schedules() {
                Ok(schedules) => schedules,
                Err(error) => {
                    eprintln!("Unable to read download schedules: {error}");
                    continue;
                }
            };
            let now = Utc::now();
            for (id, already_queued) in clock.tick(now, &schedules) {
                let Some(schedule) = schedules.entries.iter().find(|schedule| schedule.id == id)
                else {
                    continue;
                };
                if !schedules
                    .assignments
                    .values()
                    .any(|assigned| assigned.contains(&id))
                {
                    continue;
                }
                let mut active_run = None;
                if let Some((active_schedule, run_id)) = last_scheduled_run
                    && active_schedule == id
                    && history.get(run_id).await.is_ok_and(|run| run.is_running())
                {
                    active_run = Some(run_id);
                }
                let message = match (active_run.is_some(), already_queued) {
                    (true, true) => {
                        "The previous run was still active. An occurrence was already waiting, so this one was combined with it."
                    }
                    (true, false) => {
                        "The previous run was still active when this schedule came due. The next run was queued."
                    }
                    (false, true) => {
                        "This schedule came due again while an occurrence was still queued. The two occurrences were combined."
                    }
                    (false, false) => continue,
                };
                store.record_schedule_event(
                    now,
                    &schedule.name,
                    ActivityStatus::Warning,
                    message,
                    active_run,
                );
            }
            let Some(&id) = clock.pending.front() else {
                continue;
            };
            // Manual runs and edits also take the profile lock before launching work.
            if history.lock_idle().is_err() {
                continue;
            }
            clock.pending.pop_front();
            let Some(schedule) = schedules.entries.iter().find(|schedule| schedule.id == id) else {
                continue;
            };
            let mut names: Vec<_> = schedules
                .assignments
                .into_iter()
                .filter(|(_, schedule_ids)| schedule_ids.contains(&id))
                .map(|(name, _)| name)
                .collect();
            if names.is_empty() {
                continue;
            }
            let report = inspect(&settings).await;
            if report.status != "Valid" {
                store.record_schedule_event(
                    Utc::now(),
                    &schedule.name,
                    ActivityStatus::Failed,
                    &report.detail,
                    None,
                );
                continue;
            }
            names.retain(|name| report.entries.iter().any(|entry| entry.name == *name));
            if names.is_empty() {
                store.record_schedule_event(
                    Utc::now(),
                    &schedule.name,
                    ActivityStatus::Failed,
                    "None of the assigned subscriptions exist in the YAML.",
                    None,
                );
                continue;
            }
            let profiles = store.read();
            let result = async {
                let profiles = profiles.map_err(|error| error.to_string())?;
                let yaml = snapshot(&settings, &names, &profiles).await?;
                history
                    .start(
                        settings.clone(),
                        RunMode::Download,
                        None,
                        names,
                        Some(yaml),
                        Some(schedule.name.clone()),
                    )
                    .await
                    .map_err(|error| match error {
                        StartError::Busy => "another run is active".into(),
                        StartError::Storage(error) => error.to_string(),
                    })
            }
            .await;
            match result {
                Ok(run_id) => last_scheduled_run = Some((id, run_id)),
                Err(error) => store.record_schedule_event(
                    Utc::now(),
                    &schedule.name,
                    ActivityStatus::Failed,
                    &format!("Could not start the download: {error}"),
                    None,
                ),
            }
        }
    });
}

#[derive(Template)]
#[template(path = "subscriptions.html")]
struct SubscriptionsPage {
    path: String,
    filename: String,
    status: &'static str,
    detail: String,
    raw: String,
    missing_subscriptions: Vec<String>,
    groups: Vec<SubscriptionGroup>,
    profiles: Profiles,
    schedules: Schedules,
    view: SubscriptionView,
    total: usize,
    visible: usize,
    token: Uuid,
    subscription_writes: bool,
    current_year: i32,
    youtube_renumbering_enabled: bool,
}

struct SubscriptionGroup {
    category: String,
    rows: Vec<SubscriptionRow>,
    visible: bool,
}

struct SubscriptionRow {
    entry: Subscription,
    filters: String,
    visible: bool,
    icon: Option<Uuid>,
    details_open: bool,
}

impl SubscriptionRow {
    fn youtube_url(&self) -> Option<&str> {
        self.entry
            .sources
            .iter()
            .map(String::as_str)
            .find(|source| {
                if source.contains(|ch: char| ch.is_ascii_whitespace() || ch == '\\') {
                    return false;
                }
                source.parse::<Uri>().is_ok_and(|uri| {
                    matches!(uri.scheme_str(), Some("http" | "https"))
                        && uri.host().is_some_and(|host| {
                            let host = host.to_ascii_lowercase();
                            host == "youtube.com"
                                || host.ends_with(".youtube.com")
                                || host == "youtu.be"
                        })
                })
            })
    }

    fn initial(&self) -> char {
        self.entry
            .name
            .chars()
            .next()
            .and_then(|letter| letter.to_uppercase().next())
            .unwrap_or('?')
    }
}

#[derive(Default, Deserialize)]
struct SubscriptionView {
    #[serde(default)]
    view: String,
    details: Option<String>,
}

impl SubscriptionView {
    fn selection(&self) -> Option<(&str, &str)> {
        self.view.split_once(':')
    }

    fn selected(&self, kind: &str, value: &str) -> bool {
        self.selection() == Some((kind, value))
    }

    fn has_filter(&self) -> bool {
        matches!(self.selection(), Some(("category" | "input" | "output", _)))
    }

    fn includes(&self, entry: &Subscription, profiles: &Profiles) -> bool {
        match self.selection() {
            Some(("category", category)) => entry.category == category,
            Some(("input", name)) => entry.matches_profile(Kind::Input, name, profiles),
            Some(("output", name)) => entry.matches_profile(Kind::Output, name, profiles),
            _ => true,
        }
    }
}

#[derive(Template)]
#[template(path = "settings.html")]
struct SettingsPage {
    report: Arc<Report>,
    profiles: Profiles,
    schedules: Schedules,
    schedule_days: [&'static str; 7],
    schedule_timezone: String,
    server_timezone: String,
    timezone_choices: Vec<TimeZoneChoice>,
    utc_time: String,
    youtube_publication_enabled: bool,
    youtube_key_saved: bool,
    secret_store_enabled: bool,
    token: Uuid,
}

#[derive(Template)]
#[template(path = "help.html")]
struct HelpPage {
    token: Uuid,
}

#[derive(Template)]
#[template(path = "runs.html")]
struct RunsPage {
    token: Uuid,
    runs: Vec<Run>,
    schedule_activity: Vec<ScheduleActivity>,
    scheduled_successes: usize,
    scheduled_failures: usize,
    schedule_warnings: usize,
}

#[derive(Serialize, Template)]
#[template(path = "run.html")]
struct RunPage {
    #[serde(skip)]
    token: Uuid,
    run: Run,
    stdout: String,
    stderr: String,
}

fn page(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => ([(header::CACHE_CONTROL, "no-store")], Html(html)).into_response(),
        Err(error) => internal_error(error),
    }
}

fn internal_error(error: impl std::fmt::Display) -> Response {
    eprintln!("{error}");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "Unable to load or store web data.",
    )
        .into_response()
}

async fn subscriptions(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Query(view): Query<SubscriptionView>,
) -> Response {
    let (profiles, schedules) = match read_settings(&app).await {
        Ok(settings) => settings,
        Err(error) => return internal_error(error),
    };
    let report = (*app.catalog.get().await).clone();
    let total = report.entries.len();
    let missing_subscriptions = if report.status == "Valid" {
        profiles
            .assignments
            .keys()
            .filter(|name| !report.entries.iter().any(|entry| &entry.name == *name))
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    let mut artwork = app.artwork.lock().await;
    let previous = std::mem::take(&mut *artwork);
    let rows = report.entries.into_iter().map(|entry| {
        let mut filters = vec![format!("category:{}", entry.category)];
        for (kind, definitions) in [
            (Kind::Input, &profiles.input),
            (Kind::Output, &profiles.output),
        ] {
            filters.extend(
                definitions
                    .keys()
                    .filter(|name| entry.matches_profile(kind, name, &profiles))
                    .map(|name| format!("{}:{name}", kind.key())),
            );
        }
        let icon = entry
            .artwork
            .as_ref()
            .map(|image| image.register(&previous, &mut artwork));
        let visible = view.includes(&entry, &profiles);
        let details_open = visible && view.details.as_deref() == Some(entry.name.as_str());
        SubscriptionRow {
            entry,
            visible,
            filters: serde_json::to_string(&filters).expect("a list of strings serializes as JSON"),
            icon,
            details_open,
        }
    });
    let mut grouped = BTreeMap::<String, Vec<SubscriptionRow>>::new();
    let mut visible = 0;
    for row in rows {
        visible += usize::from(row.visible);
        grouped
            .entry(row.entry.category.clone())
            .or_default()
            .push(row);
    }
    drop(artwork);
    let mut groups: Vec<_> = grouped
        .into_iter()
        .map(|(category, mut rows)| {
            rows.sort_by_cached_key(|row| (row.entry.name.to_lowercase(), row.entry.name.clone()));
            SubscriptionGroup {
                category,
                visible: rows.iter().any(|row| row.visible),
                rows,
            }
        })
        .collect();
    groups.sort_by_cached_key(|group| (group.category.to_lowercase(), group.category.clone()));
    let youtube_renumbering_enabled = match youtube_key::load(&app.settings).await {
        Ok(key) => key.is_some_and(|key| !key.value.is_empty()),
        Err(error) => {
            eprintln!("Unable to load the YouTube API key: {error}");
            false
        }
    };
    page(SubscriptionsPage {
        path: app.settings.subscriptions.display().to_string(),
        filename: app
            .settings
            .subscriptions
            .file_name()
            .unwrap_or(app.settings.subscriptions.as_os_str())
            .to_string_lossy()
            .into_owned(),
        status: report.status,
        detail: report.detail,
        raw: report.raw,
        missing_subscriptions,
        groups,
        profiles,
        schedules,
        view,
        total,
        visible,
        token: session.csrf,
        subscription_writes: app.settings.subscription_writes,
        current_year: Local::now().year(),
        youtube_renumbering_enabled,
    })
}

#[derive(Deserialize)]
struct NormalizeForm {
    token: Uuid,
    approval: Option<String>,
}

#[derive(Template)]
#[template(path = "normalize.html")]
struct NormalizePage {
    token: Uuid,
    normalization: crate::subscriptions::YamlNormalization,
}

async fn normalize_subscriptions(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<NormalizeForm>,
) -> Response {
    if !app.settings.subscription_writes || form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let _store = app.profiles.lock().await;
    let _idle = if form.approval.is_some() {
        let Ok(idle) = app.history.lock_idle() else {
            return (
                StatusCode::CONFLICT,
                "Wait for the current run to finish before normalizing.",
            )
                .into_response();
        };
        Some(idle)
    } else {
        None
    };
    match normalize(&app.settings, form.approval.as_deref()).await {
        Ok(_) if form.approval.is_some() => {
            app.catalog.invalidate();
            Redirect::to("/").into_response()
        }
        Ok(normalization) => page(NormalizePage {
            token: session.csrf,
            normalization,
        }),
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    }
}

#[derive(Deserialize)]
struct AddSubscriptionForm {
    token: Uuid,
    url: String,
    #[serde(default)]
    name: String,
    category: String,
    input: String,
    output: String,
    #[serde(default)]
    schedule: String,
}

async fn add_subscription(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<AddSubscriptionForm>,
) -> Response {
    if !app.settings.subscription_writes || form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    if form.url.len() > 2048 || form.category.trim().is_empty() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a YouTube URL and choose a category.",
        )
            .into_response();
    }
    let store = app.profiles.lock().await;
    let profiles = match store.read() {
        Ok(profiles) => profiles,
        Err(error) => return internal_error(error),
    };
    let schedules = match store.schedules() {
        Ok(schedules) => schedules,
        Err(error) => return internal_error(error),
    };
    let schedule = match schedule_id(&form.schedule, &schedules) {
        Ok(id) => id,
        Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    };
    let mut selected = BTreeMap::new();
    for (kind, name, definitions) in [
        ("input", &form.input, &profiles.input),
        ("output", &form.output, &profiles.output),
    ] {
        if name.is_empty() {
            continue;
        }
        match definitions.get(name) {
            Some(text) => {
                selected.insert(kind, text.as_str());
            }
            None => {
                return (StatusCode::UNPROCESSABLE_ENTITY, "Select existing filters.")
                    .into_response();
            }
        }
    }
    match add(&app.settings, form.url, form.name, form.category, selected).await {
        Ok(name) => {
            app.catalog.invalidate();
            match store.assign_schedules(&name, schedule.as_slice()) {
                Ok(_) => Redirect::to("/").into_response(),
                Err(error) => internal_error(error),
            }
        }
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    }
}

#[derive(Deserialize)]
struct DeleteSubscriptionForm {
    token: Uuid,
    subscription: String,
    #[serde(default)]
    view: String,
}

async fn delete_subscription(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<DeleteSubscriptionForm>,
) -> Response {
    if !app.settings.subscription_writes || form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let store = app.profiles.lock().await;
    match delete(&app.settings, form.subscription.clone()).await {
        Ok(()) => {
            app.catalog.invalidate();
            match store.assign_schedules(&form.subscription, &[]) {
                Ok(_) => redirect_to_subscriptions(&form.view, None),
                Err(error) => internal_error(error),
            }
        }
        Err(error) => (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
    }
}

#[derive(Deserialize)]
struct RenameSubscriptionForm {
    token: Uuid,
    subscription: String,
    new_name: String,
    #[serde(default)]
    view: String,
}

async fn rename_subscription(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<RenameSubscriptionForm>,
) -> Response {
    if !app.settings.subscription_writes || form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Complete the YAML and database updates even if the client navigates away.
    match tokio::spawn(apply_subscription_rename(app, form)).await {
        Ok(response) => response,
        Err(error) => internal_error(error),
    }
}

async fn apply_subscription_rename(app: App, form: RenameSubscriptionForm) -> Response {
    let new = form.new_name.trim();
    let old = &form.subscription;
    let mut store = app.profiles.lock().await;
    let Ok(_idle) = app.history.lock_idle() else {
        return (
            StatusCode::CONFLICT,
            "Wait for the current run to finish before renaming.",
        )
            .into_response();
    };
    let profiles = match store.read() {
        Ok(profiles) => profiles,
        Err(error) => return internal_error(error),
    };
    if old != new
        && profiles
            .assignments
            .keys()
            .any(|name| name != old && name.to_lowercase() == new.to_lowercase())
    {
        return (
            StatusCode::CONFLICT,
            "Clear the existing profile assignment for that name before renaming.",
        )
            .into_response();
    }
    match store
        .rename_subscription(old, new, rename(&app.settings, old, new, &profiles))
        .await
    {
        Ok(Ok(())) => {
            app.catalog.invalidate();
            redirect_to_subscriptions(&form.view, Some(new))
        }
        Ok(Err(error)) => (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct MediaUpdateForm {
    token: Uuid,
    subscription: String,
    #[serde(default)]
    view: String,
    approval: Option<String>,
    year: Option<u16>,
    confirm_renumbering: Option<String>,
}

#[derive(Template)]
#[template(path = "media_update.html")]
struct MediaUpdatePage {
    token: Uuid,
    subscription: String,
    back: String,
    view: String,
    plan: MediaUpdatePlan,
    applied: bool,
    year: Option<u16>,
}

struct RenumberJob {
    session: Uuid,
    id: Uuid,
    subscription: String,
    year: u16,
    result: Option<(axum::http::response::Parts, Bytes)>,
    ready: watch::Receiver<bool>,
}

#[derive(Template)]
#[template(path = "renumber_pending.html")]
struct RenumberPendingPage {
    token: Uuid,
    id: Uuid,
    subscription: String,
    year: u16,
}

async fn start_renumbering(
    app: App,
    session: Session,
    form: MediaUpdateForm,
    year: u16,
) -> Response {
    let jobs = Arc::clone(&app.renumber_job);
    let id = Uuid::new_v4();
    let (complete, ready) = watch::channel(false);
    {
        let mut job = jobs.lock().await;
        if let Some(existing) = job.as_ref().filter(|existing| existing.result.is_none()) {
            if existing.session != session.csrf {
                return (
                    StatusCode::CONFLICT,
                    "Wait for the current media preview to finish.",
                )
                    .into_response();
            }
            return Redirect::to(&format!("/subscriptions/renumbering/{}", existing.id))
                .into_response();
        }
        *job = Some(RenumberJob {
            session: session.csrf,
            id,
            subscription: form.subscription.clone(),
            year,
            result: None,
            ready,
        });
    }
    tokio::spawn(async move {
        let response = match tokio::spawn(show_media_update(app, session, form)).await {
            Ok(response) => response,
            Err(error) => internal_error(error),
        };
        let (parts, body) = response.into_parts();
        let result = match to_bytes(body, usize::MAX).await {
            Ok(body) => (parts, body),
            Err(error) => {
                let (parts, _) = internal_error(error).into_parts();
                (parts, Bytes::from_static(b"Unable to render the result."))
            }
        };
        if let Some(job) = jobs.lock().await.as_mut().filter(|job| job.id == id) {
            job.result = Some(result);
            complete.send_replace(true);
        }
    });
    Redirect::to(&format!("/subscriptions/renumbering/{id}")).into_response()
}

async fn renumber_status(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Path(id): Path<Uuid>,
) -> Response {
    let jobs = app.renumber_job.lock().await;
    let Some(job) = jobs
        .as_ref()
        .filter(|job| job.id == id && job.session == session.csrf)
    else {
        return (
            StatusCode::NOT_FOUND,
            "This renumbering result is no longer available. Start a new preview.",
        )
            .into_response();
    };
    if let Some((parts, body)) = &job.result {
        return (parts.status, parts.headers.clone(), body.clone()).into_response();
    }
    page(RenumberPendingPage {
        token: session.csrf,
        id,
        subscription: job.subscription.clone(),
        year: job.year,
    })
}

async fn renumber_ready(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Path(id): Path<Uuid>,
) -> Response {
    let ready = app
        .renumber_job
        .lock()
        .await
        .as_ref()
        .filter(|job| job.id == id && job.session == session.csrf)
        .map(|job| job.ready.clone());
    let Some(mut ready) = ready else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Keep the page in place across proxy idle timeouts. Only the waiting request renews.
    let status =
        match tokio::time::timeout(Duration::from_secs(25), ready.wait_for(|done| *done)).await {
            Ok(Ok(_)) => StatusCode::NO_CONTENT,
            Ok(Err(_)) => StatusCode::NOT_FOUND,
            Err(_) => StatusCode::ACCEPTED,
        };
    (status, [(header::CACHE_CONTROL, "no-store")]).into_response()
}

async fn media_update(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<MediaUpdateForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Some(year) = form.year {
        if year < 2005 || i32::from(year) > Local::now().year() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Choose a valid upload year.",
            )
                .into_response();
        }
        if form
            .approval
            .as_deref()
            .is_some_and(|approval| approval != "resume")
            && form.confirm_renumbering.as_deref() != Some("yes")
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Confirm that episode renumbering can affect watch state.",
            )
                .into_response();
        }
    }
    if let Some(year) = form.year
        && form.approval.as_deref() != Some("resume")
    {
        match youtube_key::load(&app.settings).await {
            Ok(Some(key)) if !key.value.is_empty() => {}
            Ok(_) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Set a YouTube Data API key in Settings to renumber episodes.",
                )
                    .into_response();
            }
            Err(error) => return internal_error(error),
        }
        return start_renumbering(app, session, form, year).await;
    }
    match tokio::spawn(show_media_update(app, session, form)).await {
        Ok(response) => response,
        Err(error) => internal_error(error),
    }
}

async fn show_media_update(app: App, session: Session, form: MediaUpdateForm) -> Response {
    let store = app.profiles.lock().await;
    let Ok(_idle) = app.history.lock_idle() else {
        return (
            StatusCode::CONFLICT,
            "Wait for the current run to finish before updating media.",
        )
            .into_response();
    };
    let profiles = match store.read() {
        Ok(profiles) => profiles,
        Err(error) => return internal_error(error),
    };
    let _store = form.approval.is_some().then_some(store);
    let plan = update_media(
        &app.settings,
        &form.subscription,
        &profiles,
        form.approval.as_deref(),
        form.year,
    )
    .await;
    let (status, plan, applied) = match plan {
        Ok(plan) => {
            let applied = form.approval.is_some() && plan.issues.is_empty();
            (StatusCode::OK, plan, applied)
        }
        Err(error) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            MediaUpdatePlan {
                issues: vec![error],
                ..MediaUpdatePlan::default()
            },
            false,
        ),
    };
    if form.approval.is_some() {
        // A failed or interrupted apply can still have moved some files.
        app.catalog.invalidate();
    }
    let back = subscriptions_path(&form.view, Some(&form.subscription));
    (
        status,
        page(MediaUpdatePage {
            token: session.csrf,
            subscription: form.subscription,
            back,
            view: form.view,
            plan,
            applied,
            year: form.year,
        }),
    )
        .into_response()
}

fn redirect_to_subscriptions(view: &str, details: Option<&str>) -> Response {
    Redirect::to(&subscriptions_path(view, details)).into_response()
}

fn subscriptions_path(view: &str, details: Option<&str>) -> String {
    let mut fields = Vec::new();
    if !view.is_empty() {
        fields.push(("view", view));
    }
    if let Some(name) = details {
        fields.push(("details", name));
    }
    if fields.is_empty() {
        return "/".into();
    }
    let query =
        serde_urlencoded::to_string(fields).expect("string pairs serialize as query parameters");
    format!("/?{query}")
}

async fn artwork(State(app): State<App>, Path(id): Path<Uuid>) -> Response {
    let artwork = app.artwork.lock().await.get(&id).cloned();
    match artwork {
        Some(image) => image.response().await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn read_settings(app: &App) -> rusqlite::Result<(Profiles, Schedules)> {
    let store = app.profiles.lock().await;
    Ok((store.read()?, store.schedules()?))
}

struct TimeZoneChoice {
    name: &'static str,
    label: String,
    local_time: String,
    selected: bool,
}

// Representative zones use local daylight saving rules. Where a shared
// standard offset has a common alternative, keep that choice explicit.
const SCHEDULE_ZONES: &[(&str, &str)] = &[
    ("Etc/GMT+12", "International Date Line West"),
    ("Pacific/Pago_Pago", "American Samoa, Niue"),
    ("Pacific/Honolulu", "Honolulu, Tahiti"),
    ("Pacific/Marquesas", "Marquesas Islands"),
    ("America/Anchorage", "Anchorage"),
    ("Pacific/Gambier", "Gambier Islands"),
    ("America/Los_Angeles", "Los Angeles, Vancouver"),
    ("Pacific/Pitcairn", "Pitcairn Islands"),
    ("America/Denver", "Denver, Calgary"),
    ("America/Phoenix", "Phoenix"),
    ("America/Chicago", "Chicago, Winnipeg"),
    ("America/Mexico_City", "Mexico City, Guatemala City"),
    ("America/New_York", "New York, Toronto"),
    ("America/Bogota", "Bogotá, Lima"),
    ("America/Halifax", "Halifax"),
    ("America/Puerto_Rico", "San Juan, Santo Domingo"),
    ("America/St_Johns", "St. John’s"),
    ("America/Sao_Paulo", "São Paulo, Buenos Aires"),
    ("America/Noronha", "Fernando de Noronha"),
    ("Atlantic/Azores", "Azores"),
    ("Atlantic/Cape_Verde", "Cape Verde"),
    ("UTC", "Coordinated Universal Time"),
    ("Europe/London", "London, Dublin, Lisbon"),
    ("Europe/Berlin", "Berlin, Paris, Rome"),
    ("Africa/Lagos", "Lagos, Algiers, Tunis"),
    ("Europe/Athens", "Athens, Helsinki, Bucharest"),
    ("Africa/Johannesburg", "Johannesburg, Harare"),
    ("Europe/Istanbul", "Istanbul, Moscow, Riyadh"),
    ("Asia/Tehran", "Tehran"),
    ("Asia/Dubai", "Dubai, Muscat, Baku"),
    ("Asia/Kabul", "Kabul"),
    ("Asia/Karachi", "Karachi, Tashkent, Malé"),
    ("Asia/Kolkata", "Delhi, Mumbai, Colombo"),
    ("Asia/Kathmandu", "Kathmandu"),
    ("Asia/Dhaka", "Dhaka, Thimphu"),
    ("Asia/Yangon", "Yangon, Cocos Islands"),
    ("Asia/Bangkok", "Bangkok, Hanoi, Jakarta"),
    ("Asia/Singapore", "Singapore, Beijing, Perth"),
    ("Australia/Eucla", "Eucla"),
    ("Asia/Tokyo", "Tokyo, Seoul, Osaka"),
    ("Australia/Adelaide", "Adelaide"),
    ("Australia/Darwin", "Darwin"),
    ("Australia/Sydney", "Sydney, Melbourne"),
    ("Australia/Brisbane", "Brisbane, Port Moresby"),
    ("Australia/Lord_Howe", "Lord Howe Island"),
    ("Pacific/Noumea", "Nouméa, Honiara"),
    ("Pacific/Auckland", "Auckland, Wellington"),
    ("Pacific/Fiji", "Fiji, Majuro"),
    ("Pacific/Chatham", "Chatham Islands"),
    ("Pacific/Apia", "Apia, Nukuʻalofa"),
    ("Pacific/Kiritimati", "Kiritimati"),
];

fn schedule_time_zone_choices(
    now: chrono::DateTime<Utc>,
    saved: Option<chrono_tz::Tz>,
) -> Vec<TimeZoneChoice> {
    use chrono_tz::OffsetComponents;

    let mut zones: Vec<_> = SCHEDULE_ZONES
        .iter()
        .map(|(name, cities)| {
            (
                name.parse::<chrono_tz::Tz>()
                    .expect("built-in schedule time zone is valid"),
                *cities,
            )
        })
        .collect();
    if let Some(saved) = saved
        && !zones.iter().any(|(zone, _)| *zone == saved)
    {
        zones.push((saved, saved.name()));
    }
    let standard_offset = |zone: chrono_tz::Tz| now.with_timezone(&zone).offset().base_utc_offset();
    zones.sort_by_key(|(zone, _)| standard_offset(*zone));
    zones
        .into_iter()
        .map(|(zone, cities)| {
            let offset = chrono::FixedOffset::east_opt(standard_offset(zone).num_seconds() as i32)
                .expect("schedule offset fits in a civil time zone");
            TimeZoneChoice {
                name: zone.name(),
                label: format!("UTC{offset} ({cities})"),
                local_time: now.with_timezone(&zone).format("%H:%M").to_string(),
                selected: saved == Some(zone),
            }
        })
        .collect()
}

const SCHEDULE_DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];

async fn settings_page(State(app): State<App>, Extension(session): Extension<Session>) -> Response {
    let report = app.catalog.get().await;
    let (profiles, schedules) = match read_settings(&app).await {
        Ok(settings) => settings,
        Err(error) => return internal_error(error),
    };
    let now = Utc::now();
    let offset = now.with_timezone(&Local).format("UTC%:z").to_string();
    let server_timezone =
        std::env::var("TZ").map_or(offset.clone(), |zone| format!("{zone}, {offset}"));
    let schedule_timezone = schedules.time_zone.map_or_else(
        || server_timezone.clone(),
        |zone| {
            format!(
                "{}, {}",
                zone.name(),
                schedules.local_time(now).format("UTC%:z")
            )
        },
    );
    let timezone_choices = schedule_time_zone_choices(now, schedules.time_zone);
    let key = match youtube_key::load(&app.settings).await {
        Ok(key) => key,
        Err(error) => return internal_error(error),
    };
    page(SettingsPage {
        report,
        profiles,
        schedules,
        schedule_days: SCHEDULE_DAYS,
        schedule_timezone,
        server_timezone,
        timezone_choices,
        utc_time: now.format("%H:%M").to_string(),
        youtube_publication_enabled: key.as_ref().is_some_and(|key| !key.value.is_empty()),
        youtube_key_saved: key.as_ref().is_some_and(|key| key.saved),
        secret_store_enabled: app.settings.secret_key_file.is_some(),
        token: session.csrf,
    })
}

#[derive(Deserialize)]
struct YoutubeKeyForm {
    token: Uuid,
    key: Option<String>,
    remove: Option<String>,
}

async fn save_youtube_key(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<YoutubeKeyForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    if app.settings.secret_key_file.is_none() {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Configure the encrypted secret store to manage API keys.",
        )
            .into_response();
    }
    let result = if form.remove.as_deref() == Some("yes") {
        youtube_key::clear(&app.settings).await
    } else {
        let key = form.key.as_deref().unwrap_or_default().trim();
        if key.is_empty()
            || key.len() > 256
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Enter a valid YouTube Data API key.",
            )
                .into_response();
        }
        youtube_key::save(&app.settings, key).await
    };
    match result {
        Ok(()) => Redirect::to("/settings#youtube-numbering").into_response(),
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct ScheduleForm {
    token: Uuid,
    id: Option<Uuid>,
    name: String,
    time: String,
    #[serde(rename = "Mon")]
    mon: Option<String>,
    #[serde(rename = "Tue")]
    tue: Option<String>,
    #[serde(rename = "Wed")]
    wed: Option<String>,
    #[serde(rename = "Thu")]
    thu: Option<String>,
    #[serde(rename = "Fri")]
    fri: Option<String>,
    #[serde(rename = "Sat")]
    sat: Option<String>,
    #[serde(rename = "Sun")]
    sun: Option<String>,
}

#[derive(Deserialize)]
struct ScheduleTimeZoneForm {
    token: Uuid,
    time_zone: String,
}

async fn save_schedule_time_zone(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<ScheduleTimeZoneForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let zone = if form.time_zone.is_empty() {
        None
    } else {
        match form.time_zone.parse::<chrono_tz::Tz>() {
            Ok(zone) => Some(zone),
            Err(_) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Choose a valid time zone.",
                )
                    .into_response();
            }
        }
    };
    match app.profiles.lock().await.save_schedule_time_zone(zone) {
        Ok(()) => Redirect::to("/settings#schedules").into_response(),
        Err(error) => internal_error(error),
    }
}

async fn save_schedule(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<ScheduleForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let name = form.name.trim();
    let days = [
        form.mon, form.tue, form.wed, form.thu, form.fri, form.sat, form.sun,
    ]
    .iter()
    .enumerate()
    .fold(0, |days, (index, value)| {
        days | (u8::from(value.is_some()) << index)
    });
    if name.is_empty() || name.chars().count() > 80 || days == 0 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a schedule name and select at least one day.",
        )
            .into_response();
    }
    let Ok(time) = NaiveTime::parse_from_str(&form.time, "%H:%M") else {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a time in hours and minutes.",
        )
            .into_response();
    };
    let schedule = Schedule {
        id: form.id.unwrap_or_else(Uuid::new_v4),
        name: name.to_owned(),
        time,
        days,
    };
    let store = app.profiles.lock().await;
    match store.save_schedule(&schedule, form.id.is_none()) {
        Ok(0) => StatusCode::NOT_FOUND.into_response(),
        Ok(_) => Redirect::to("/settings#schedules").into_response(),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            (
                StatusCode::CONFLICT,
                "A schedule with that name already exists.",
            )
                .into_response()
        }
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct DeleteScheduleForm {
    token: Uuid,
    id: Uuid,
}

async fn delete_schedule(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<DeleteScheduleForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    match app.profiles.lock().await.delete_schedule(form.id) {
        Ok(0) => StatusCode::NOT_FOUND.into_response(),
        Ok(_) => Redirect::to("/settings#schedules").into_response(),
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct AssignScheduleForm {
    token: Uuid,
    subscription: String,
    #[serde(default)]
    view: String,
}

fn schedule_id(value: &str, schedules: &Schedules) -> Result<Option<Uuid>, &'static str> {
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse::<Uuid>()
        .ok()
        .filter(|id| schedules.contains(*id))
        .map(Some)
        .ok_or("Choose an existing schedule.")
}

async fn assign_schedule(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    RawForm(body): RawForm,
) -> Response {
    let Ok(form) = serde_urlencoded::from_bytes::<AssignScheduleForm>(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid schedule form.").into_response();
    };
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let store = app.profiles.lock().await;
    let schedules = match store.schedules() {
        Ok(schedules) => schedules,
        Err(error) => return internal_error(error),
    };
    let Ok(fields) = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid schedule form.").into_response();
    };
    let mut selected = Vec::new();
    for (_, value) in fields.iter().filter(|(name, _)| name == "schedule") {
        match schedule_id(value, &schedules) {
            Ok(Some(id)) if !selected.contains(&id) => selected.push(id),
            Ok(_) => {}
            Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
        }
    }
    let report = app.catalog.get().await;
    if report.status != "Valid"
        || !report
            .entries
            .iter()
            .any(|entry| entry.name == form.subscription)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Choose an existing subscription in a valid YAML file.",
        )
            .into_response();
    }
    match store.assign_schedules(&form.subscription, &selected) {
        Ok(_) => redirect_to_subscriptions(&form.view, Some(&form.subscription)),
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct ProfileForm {
    token: Uuid,
    kind: Kind,
    name: String,
    settings: String,
    previous: Option<String>,
}

async fn save_profile(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<ProfileForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let name = form.name.trim();
    if name.is_empty() || name.chars().count() > 80 {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a profile name of 1–80 characters.",
        )
            .into_response();
    }
    if let Err(error) = check_profile(&app.settings, form.kind, &form.settings).await {
        return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response();
    }
    let store = app.profiles.lock().await;
    profile_write(
        store.save(form.kind, name, &form.settings, form.previous.as_deref()),
        "A profile with that name already exists in this category.",
    )
}

#[derive(Deserialize)]
struct DeleteProfileForm {
    token: Uuid,
    kind: Kind,
    name: String,
}

async fn delete_profile(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<DeleteProfileForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let store = app.profiles.lock().await;
    profile_write(
        store.delete(form.kind, &form.name),
        "Reassign the subscriptions using this profile before deleting it.",
    )
}

fn profile_write(result: rusqlite::Result<usize>, conflict: &'static str) -> Response {
    match result {
        Ok(0) => (StatusCode::NOT_FOUND, "Profile not found.").into_response(),
        Ok(_) => Redirect::to("/settings#subscriptions").into_response(),
        Err(rusqlite::Error::SqliteFailure(error, _))
            if error.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            (StatusCode::CONFLICT, conflict).into_response()
        }
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct AssignmentForm {
    token: Uuid,
    subscription: String,
    input: String,
    output: String,
    #[serde(default)]
    view: String,
}

async fn assign_profiles(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Form(form): Form<AssignmentForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    let store = app.profiles.lock().await;
    let mut updated = match store.read() {
        Ok(profiles) => profiles,
        Err(error) => return internal_error(error),
    };
    let assignment = Assignment {
        input: form.input,
        output: form.output,
    };
    if (!assignment.input.is_empty() && !updated.input.contains_key(&assignment.input))
        || (!assignment.output.is_empty() && !updated.output.contains_key(&assignment.output))
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            "Select existing profiles.",
        )
            .into_response();
    }
    if assignment.input.is_empty() && assignment.output.is_empty() {
        return match store.assign(&form.subscription, &assignment) {
            Ok(_) => redirect_to_subscriptions(&form.view, Some(&form.subscription)),
            Err(error) => internal_error(error),
        };
    }
    updated
        .assignments
        .insert(form.subscription.clone(), assignment.clone());
    if let Err(error) = snapshot(
        &app.settings,
        std::slice::from_ref(&form.subscription),
        &updated,
    )
    .await
    {
        return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response();
    }
    if let Err(error) = store.assign(&form.subscription, &assignment) {
        return internal_error(error);
    }
    redirect_to_subscriptions(&form.view, Some(&form.subscription))
}

async fn runs(State(app): State<App>, Extension(session): Extension<Session>) -> Response {
    let runs = match app.history.list().await {
        Ok(runs) => runs,
        Err(error) => return internal_error(error),
    };
    let since = Utc::now() - chrono::Duration::days(7);
    let mut activity = match app.profiles.lock().await.schedule_events_since(since) {
        Ok(events) => events,
        Err(error) => return internal_error(error),
    };
    activity.extend(runs.iter().filter_map(|run| {
        let name = run.schedule.as_ref()?;
        let at = run.ended_at.unwrap_or(run.started_at);
        if at < since && !run.is_running() {
            return None;
        }
        let status = if run.is_running() {
            ActivityStatus::Running
        } else if !run.interrupted && run.error.is_none() && run.exit_code == Some(0) {
            ActivityStatus::Successful
        } else {
            ActivityStatus::Failed
        };
        Some(ScheduleActivity {
            at,
            name: name.clone(),
            status,
            message: run.error.clone().unwrap_or_else(|| run.status().into()),
            run_id: Some(run.id),
        })
    }));
    activity.sort_by_key(|event| std::cmp::Reverse(event.at));
    let count = |status| {
        activity
            .iter()
            .filter(|event| event.status == status)
            .count()
    };
    page(RunsPage {
        token: session.csrf,
        scheduled_successes: count(ActivityStatus::Successful),
        scheduled_failures: count(ActivityStatus::Failed),
        schedule_warnings: count(ActivityStatus::Warning),
        schedule_activity: activity,
        runs,
    })
}

async fn run(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    Path(id): Path<Uuid>,
) -> Response {
    run_response(&app.history, id, session.csrf, page).await
}

async fn console(State(app): State<App>, Path(id): Path<Uuid>) -> Response {
    run_response(&app.history, id, Uuid::nil(), |snapshot| {
        ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response()
    })
    .await
}

async fn run_response(
    history: &History,
    id: Uuid,
    token: Uuid,
    render: impl FnOnce(RunPage) -> Response,
) -> Response {
    let snapshot = async {
        let run = history.get(id).await?;
        let (stdout, stderr) = history.logs(id).await?;
        Ok::<_, io::Error>(RunPage {
            token,
            run,
            stdout,
            stderr,
        })
    };
    match snapshot.await {
        Ok(snapshot) => render(snapshot),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            (StatusCode::NOT_FOUND, "Run not found.").into_response()
        }
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct RunForm {
    token: Uuid,
    mode: RunMode,
    name_filter: Option<String>,
    single: Option<String>,
    #[serde(default)]
    view: String,
    #[serde(default)]
    scope: RunScope,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunScope {
    #[default]
    All,
    Selected,
    Filtered,
}

async fn start(
    State(app): State<App>,
    Extension(session): Extension<Session>,
    RawForm(body): RawForm,
) -> Response {
    let Ok(form) = serde_urlencoded::from_bytes::<RunForm>(&body) else {
        return (StatusCode::BAD_REQUEST, "Invalid run form.").into_response();
    };
    if form.token != session.csrf {
        return (
            StatusCode::FORBIDDEN,
            "Reload the subscriptions page and try again.",
        )
            .into_response();
    }

    let name_filter = form
        .name_filter
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut names = Vec::new();
    let mut selected_yaml = None;
    if let Some(name) = form.single {
        if name.trim().is_empty() {
            return (StatusCode::UNPROCESSABLE_ENTITY, "Select a subscription.").into_response();
        }
        names.push(name);
    } else if matches!(form.scope, RunScope::Selected) {
        let Ok(fields) = serde_urlencoded::from_bytes::<Vec<(String, String)>>(&body) else {
            return (StatusCode::BAD_REQUEST, "Invalid subscription selection.").into_response();
        };
        for (key, value) in fields {
            if key == "subscription" && !names.contains(&value) {
                names.push(value);
            }
        }
        if names.is_empty() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Select at least one subscription.",
            )
                .into_response();
        }
    }
    let store = app.profiles.lock().await;
    let profiles = match store.read() {
        Ok(profiles) => profiles,
        Err(error) => return internal_error(error),
    };
    if names.is_empty() && matches!(form.scope, RunScope::Filtered) {
        let view = SubscriptionView {
            view: form.view,
            ..Default::default()
        };
        if !view.has_filter() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "Choose a subscription view filter first.",
            )
                .into_response();
        }
        let report = inspect(&app.settings).await;
        if report.status != "Valid" {
            return (StatusCode::UNPROCESSABLE_ENTITY, report.detail).into_response();
        }
        names.extend(
            report
                .entries
                .into_iter()
                .filter(|entry| view.includes(entry, &profiles))
                .map(|entry| entry.name),
        );
        if names.is_empty() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                "No subscriptions match this filter.",
            )
                .into_response();
        }
    }
    if !names.is_empty() || (name_filter.is_none() && !profiles.assignments.is_empty()) {
        match snapshot(&app.settings, &names, &profiles).await {
            Ok(yaml) => selected_yaml = Some(yaml),
            Err(error) => return (StatusCode::UNPROCESSABLE_ENTITY, error).into_response(),
        }
    }
    let name_filter = if selected_yaml.is_some() {
        None
    } else {
        name_filter
    };
    match app
        .history
        .start(
            app.settings,
            form.mode,
            name_filter,
            names,
            selected_yaml,
            None,
        )
        .await
    {
        Ok(id) => Redirect::to(&format!("/runs/{id}")).into_response(),
        Err(StartError::Busy) => (
            StatusCode::CONFLICT,
            "A run is already in progress. View /runs for its status.",
        )
            .into_response(),
        Err(StartError::Storage(error)) => internal_error(error),
    }
}
