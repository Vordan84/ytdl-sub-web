#![cfg(unix)]

use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
    response::Response,
};
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;
use ytdl_sub_web::{Settings, app};

fn settings(dir: &Path) -> Settings {
    Settings {
        work_dir: dir.into(),
        subscriptions: dir.join("subscriptions.yaml"),
        config: None,
        history_dir: dir.join("history"),
        executable: dir.join("fake-runner"),
        python: dir.join("fake-validator"),
    }
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

async fn get(app: &Router, uri: &str) -> Response {
    app.clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn body(response: Response) -> String {
    String::from_utf8(
        to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap()
}

async fn submit(app: &Router, token: &str) -> Response {
    submit_run(app, token, "mode=download").await
}

async fn submit_run(app: &Router, token: &str, options: &str) -> Response {
    app.clone()
        .oneshot(
            Request::post("/runs")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!("token={token}&{options}")))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn token(app: &Router) -> String {
    body(get(app, "/").await)
        .await
        .split_once("name=\"token\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
        .to_owned()
}

async fn wait_for(app: &Router, path: &str, status: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let html = body(get(app, path).await).await;
            if html.contains(status) {
                return html;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Run did not reach {status}"))
}

#[tokio::test]
async fn subscriptions_show_read_and_validator_errors_without_writing() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let app = app::router(settings.clone()).await.unwrap();
    assert!(body(get(&app, "/").await).await.contains("Read error"));

    let source = b"broken: [<script>\n";
    std::fs::write(&settings.subscriptions, source).unwrap();
    script(&settings.python, "echo 'bad <YAML>' >&2; exit 2");
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("YAML parse or document error"));
    assert!(html.contains("bad &#60;YAML&#62;") || html.contains("bad &lt;YAML&gt;"));
    assert!(!html.contains("<script>"));
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), source);
}

#[tokio::test]
async fn runs_capture_output_status_and_survive_restart() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    settings.config = Some(dir.path().join("config with spaces.yaml"));
    let source = b"# original\n{}\n";
    std::fs::write(&settings.subscriptions, source).unwrap();
    script(&settings.python, "exit 0");
    script(
        &settings.executable,
        r#"
        echo 'live stdout'
        echo 'live stderr' >&2
        while [ ! -f release-run ]; do sleep 0.05; done
        printf 'argument: %s\n' "$@"
        echo 'separate stderr' >&2
        exit 7
        "#,
    );

    let app = app::router(settings.clone()).await.unwrap();
    let token = token(&app).await;
    assert_eq!(
        submit(&app, &Uuid::nil().to_string()).await.status(),
        StatusCode::FORBIDDEN
    );
    let response = submit_run(&app, &token, "mode=dry_run&name_filter=+--two+words+").await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let path = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(submit(&app, &token).await.status(), StatusCode::CONFLICT);
    let console_path = format!("{path}/console");
    let snapshot = wait_for(&app, &console_path, "live stderr").await;
    let snapshot: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    assert_eq!(snapshot["stdout"], "live stdout\n");
    assert_eq!(snapshot["stderr"], "live stderr\n");
    assert!(snapshot["run"]["ended_at"].is_null());
    std::fs::write(dir.path().join("release-run"), "").unwrap();
    let html = wait_for(&app, &path, "Exited unsuccessfully").await;
    assert!(html.contains("<dt>Exit code</dt><dd>7</dd>"));
    assert!(html.contains("<dt>Started</dt><dd>20"));
    assert!(html.contains("<dt>Ended</dt><dd>20"));
    assert!(html.contains("argument: --config\nargument: "));
    assert!(html.contains("config with spaces.yaml\nargument: --dry-run\nargument: sub\n"));
    assert!(html.contains("argument: --match=--two words\n"));
    assert!(html.contains("<dt>Mode</dt><dd>Dry run</dd>"));
    assert!(html.contains("<dt>Name filter</dt><dd>--two words</dd>"));
    assert!(html.contains("separate stderr"));
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), source);

    script(&settings.executable, "exit 0");
    let response = submit(&app, &token).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let success = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    wait_for(&app, &success, "Exited successfully").await;
    drop(app);

    let app = app::router(settings).await.unwrap();
    let history = body(get(&app, "/runs").await).await;
    assert!(history.find(&success).unwrap() < history.find(&path).unwrap());
    assert!(
        body(get(&app, &path).await)
            .await
            .contains("separate stderr")
    );
}

#[tokio::test]
async fn unfinished_history_is_recovered_and_launch_errors_are_visible() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    script(&settings.python, "exit 0");

    let unfinished = Uuid::new_v4();
    let run_dir = settings.history_dir.join(unfinished.to_string());
    std::fs::create_dir_all(&run_dir).unwrap();
    std::fs::write(
        run_dir.join("run.json"),
        serde_json::to_vec(&serde_json::json!({
            "id": unfinished,
            "started_at": "2026-01-01T00:00:00Z",
            "ended_at": null,
            "exit_code": null,
            "signal": null,
            "error": null,
            "interrupted": false
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(run_dir.join("stdout.log"), "Output before restart").unwrap();

    let app = app::router(settings).await.unwrap();
    let html = body(get(&app, &format!("/runs/{unfinished}")).await).await;
    assert!(html.contains("Interrupted"));
    assert!(html.contains("<dt>Mode</dt><dd>Download</dd>"));
    assert!(html.contains("Output before restart"));

    let response = submit(&app, &token(&app).await).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let path = response.headers()[header::LOCATION].to_str().unwrap();
    let html = wait_for(&app, path, "Execution error").await;
    assert!(html.contains("<dt>Error</dt>"));
    assert!(!html.contains("<dt>Exit code</dt>"));
}

#[tokio::test]
#[ignore = "requires the repository's Python package installed in YTDL_WEB_PYTHON"]
async fn real_validator_accepts_existing_examples_and_reports_invalid_entries() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    settings.python = std::env::var_os("YTDL_WEB_PYTHON")
        .unwrap_or_else(|| "python3".into())
        .into();
    let app = app::router(settings.clone()).await.unwrap();
    let example = include_str!("../../examples/tv_show_subscriptions.yaml")
        .replace("\"/tv_shows\"", "\"tv_shows\"");
    std::fs::write(&settings.subscriptions, &example).unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("<strong>Valid</strong>"), "{html}");
    assert_eq!(
        std::fs::read(&settings.subscriptions).unwrap(),
        example.as_bytes()
    );

    let mut invalid = example.into_bytes();
    invalid.extend_from_slice(b"\nUnexpected entry: true\n");
    std::fs::write(&settings.subscriptions, &invalid).unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(
        html.contains("Subscription or config validation error"),
        "{html}"
    );
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), invalid);

    std::fs::write(&settings.subscriptions, "broken: [\n").unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("YAML parse or document error"), "{html}");
}
