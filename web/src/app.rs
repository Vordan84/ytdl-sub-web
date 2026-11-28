use std::io;

use askama::Template;
use axum::{
    Form, Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Settings,
    runs::{History, Run, RunMode, StartError},
    subscriptions::{Report, inspect},
};

#[derive(Clone)]
struct App {
    settings: Settings,
    history: History,
    form_token: Uuid,
}

pub async fn router(settings: Settings) -> io::Result<Router> {
    let history = History::open(settings.history_dir.clone()).await?;
    Ok(Router::new()
        .route("/", get(subscriptions))
        .route("/runs", get(runs).post(start))
        .route("/runs/{id}", get(run))
        .route("/runs/{id}/console", get(console))
        .with_state(App {
            settings,
            history,
            form_token: Uuid::new_v4(),
        }))
}

#[derive(Template)]
#[template(path = "subscriptions.html")]
struct SubscriptionsPage {
    path: String,
    report: Report,
    token: Uuid,
}

#[derive(Template)]
#[template(path = "runs.html")]
struct RunsPage {
    runs: Vec<Run>,
}

#[derive(Serialize, Template)]
#[template(path = "run.html")]
struct RunPage {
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

async fn subscriptions(State(app): State<App>) -> Response {
    page(SubscriptionsPage {
        path: app.settings.subscriptions.display().to_string(),
        report: inspect(&app.settings).await,
        token: app.form_token,
    })
}

async fn runs(State(app): State<App>) -> Response {
    match app.history.list().await {
        Ok(runs) => page(RunsPage { runs }),
        Err(error) => internal_error(error),
    }
}

async fn run(State(app): State<App>, Path(id): Path<Uuid>) -> Response {
    run_response(&app.history, id, page).await
}

async fn console(State(app): State<App>, Path(id): Path<Uuid>) -> Response {
    run_response(&app.history, id, |snapshot| {
        ([(header::CACHE_CONTROL, "no-store")], Json(snapshot)).into_response()
    })
    .await
}

async fn run_response(
    history: &History,
    id: Uuid,
    render: impl FnOnce(RunPage) -> Response,
) -> Response {
    let snapshot = async {
        let run = history.get(id).await?;
        let (stdout, stderr) = history.logs(id).await?;
        Ok::<_, io::Error>(RunPage {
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
}

async fn start(State(app): State<App>, Form(form): Form<RunForm>) -> Response {
    if form.token != app.form_token {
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
    match app
        .history
        .start(app.settings, form.mode, name_filter)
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
