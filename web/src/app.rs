use std::io;

use askama::Template;
use axum::{
    Form, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use serde::Deserialize;
use uuid::Uuid;

use crate::{
    Settings,
    runs::{History, Run, StartError},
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

#[derive(Template)]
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
    let run = match app.history.get(id).await {
        Ok(run) => run,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (StatusCode::NOT_FOUND, "Run not found.").into_response();
        }
        Err(error) => return internal_error(error),
    };
    match app.history.logs(id).await {
        Ok((stdout, stderr)) => page(RunPage {
            run,
            stdout,
            stderr,
        }),
        Err(error) => internal_error(error),
    }
}

#[derive(Deserialize)]
struct RunForm {
    token: Uuid,
}

async fn start(State(app): State<App>, Form(form): Form<RunForm>) -> Response {
    if form.token != app.form_token {
        return (
            StatusCode::FORBIDDEN,
            "Reload the subscriptions page and try again.",
        )
            .into_response();
    }

    match app.history.start(app.settings).await {
        Ok(id) => Redirect::to(&format!("/runs/{id}")).into_response(),
        Err(StartError::Busy) => (
            StatusCode::CONFLICT,
            "A run is already in progress. View /runs for its status.",
        )
            .into_response(),
        Err(StartError::Storage(error)) => internal_error(error),
    }
}
