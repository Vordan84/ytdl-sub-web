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
    let key = dir.join("master-key");
    if !key.exists() {
        std::fs::write(&key, "ab".repeat(32)).unwrap();
    }
    Settings {
        work_dir: dir.into(),
        subscriptions: dir.join("subscriptions.yaml"),
        config: None,
        history_dir: dir.join("history"),
        secret_key_file: Some(key),
        executable: dir.join("fake-runner"),
        python: dir.join("fake-validator"),
        subscription_writes: false,
    }
}

fn script(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

const ADMIN_PASSWORD: &str = "test-admin-password-42";

async fn authenticated_router(settings: Settings) -> Router {
    let router = app::router(settings).await.unwrap();
    let route = get(&router, "/").await.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    let response = authenticate(&router, &route, ADMIN_PASSWORD).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()[header::LOCATION], "/");
    let cookie = response_cookie(&response, "ytdl-session");
    router.layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let cookie = cookie.clone();
            async move {
                request.headers_mut().insert(header::COOKIE, cookie);
                next.run(request).await
            }
        },
    ))
}

fn response_cookie(response: &Response, name: &str) -> axum::http::HeaderValue {
    let cookie = response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|value| {
            let cookie = value.to_str().ok()?.split_once(';')?.0;
            cookie.split_once('=')?.0.ends_with(name).then_some(cookie)
        })
        .expect("expected a cookie");
    axum::http::HeaderValue::from_str(cookie).unwrap()
}

fn form_token(html: &str) -> &str {
    html.split_once("name=\"token\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0
}

async fn authenticate(router: &Router, route: &str, password: &str) -> Response {
    let page = get(router, route).await;
    assert_eq!(page.status(), StatusCode::OK);
    let cookie = response_cookie(&page, "ytdl-form");
    let page = body(page).await;
    post_with_cookie(
        router,
        route,
        cookie,
        &[
            ("token", form_token(&page)),
            ("username", "admin"),
            ("password", password),
            ("confirmation", password),
        ],
    )
    .await
}

async fn post_with_cookie(
    router: &Router,
    uri: &str,
    cookie: axum::http::HeaderValue,
    fields: &[(&str, &str)],
) -> Response {
    router
        .clone()
        .oneshot(
            Request::post(uri)
                .header(header::COOKIE, cookie)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn get_with_cookie(router: &Router, uri: &str, cookie: axum::http::HeaderValue) -> Response {
    router
        .clone()
        .oneshot(
            Request::get(uri)
                .header(header::COOKIE, cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn admin_setup_protects_routes_and_sessions_survive_restart_until_revoked() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let router = app::router(settings.clone()).await.unwrap();
    assert_eq!(
        get(&router, "/healthz").await.status(),
        StatusCode::NO_CONTENT
    );
    for path in [
        "/",
        "/settings",
        "/runs",
        "/runs/id/console",
        "/artwork/id",
        "/subscriptions/renumbering/id/ready",
    ] {
        assert_eq!(
            get(&router, path).await.headers()[header::LOCATION],
            "/setup"
        );
    }
    let setup = get(&router, "/setup").await;
    assert!(body(setup).await.contains("Create admin account"));
    let first = authenticate(&router, "/setup", ADMIN_PASSWORD).await;
    assert_eq!(first.headers()[header::LOCATION], "/");
    let cookie = response_cookie(&first, "ytdl-session");
    assert_eq!(
        get(&router, "/setup").await.headers()[header::LOCATION],
        "/login"
    );
    assert_eq!(
        get(&router, "/settings").await.headers()[header::LOCATION],
        "/login"
    );

    let db = rusqlite::Connection::open(settings.history_dir.join("auth.sqlite3")).unwrap();
    let hash: String = db
        .query_row("SELECT password_hash FROM admin", [], |row| row.get(0))
        .unwrap();
    assert!(hash.starts_with("$argon2id$"));
    assert!(!hash.contains(ADMIN_PASSWORD));

    drop(router);
    let router = app::router(settings.clone()).await.unwrap();
    assert_eq!(
        get_with_cookie(&router, "/settings", cookie.clone())
            .await
            .status(),
        StatusCode::OK
    );
    let login = body(get(&router, "/login").await).await;
    assert!(login.contains("Forgot password?"));
    let recovery = body(get(&router, "/password-recovery").await).await;
    assert!(recovery.contains("create-recovery-code"));
    assert_eq!(
        get_with_cookie(&router, "/logout", cookie.clone())
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let account_page = body(get_with_cookie(&router, "/settings", cookie.clone()).await).await;
    assert!(account_page.contains("method=\"post\" action=\"/logout\""));
    let logout_token = form_token(&account_page);
    let failed = post_with_cookie(
        &router,
        "/logout",
        cookie.clone(),
        &[("token", "00000000-0000-0000-0000-000000000000")],
    )
    .await;
    assert_eq!(failed.status(), StatusCode::FORBIDDEN);
    let second = authenticate(&router, "/login", ADMIN_PASSWORD).await;
    let second = response_cookie(&second, "ytdl-session");
    assert_eq!(
        post_with_cookie(
            &router,
            "/logout",
            second.clone(),
            &[("token", logout_token)]
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        post_with_cookie(
            &router,
            "/logout",
            cookie.clone(),
            &[("token", logout_token)]
        )
        .await
        .headers()[header::LOCATION],
        "/login"
    );
    assert_eq!(
        get_with_cookie(&router, "/settings", cookie)
            .await
            .headers()[header::LOCATION],
        "/login"
    );

    ytdl_sub_web::auth::reset_password(&settings.history_dir, "replaced-test-password").unwrap();
    assert_eq!(
        get_with_cookie(&router, "/settings", second)
            .await
            .headers()[header::LOCATION],
        "/login"
    );
    assert_eq!(
        authenticate(&router, "/login", ADMIN_PASSWORD)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        authenticate(&router, "/login", "replaced-test-password")
            .await
            .headers()[header::LOCATION],
        "/"
    );
}

#[tokio::test]
async fn terminal_recovery_codes_replace_expire_and_revoke_sessions() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let router = app::router(settings.clone()).await.unwrap();
    let issue = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_ytdl-sub-web"))
            .arg("create-recovery-code")
            .env("YTDL_WEB_HISTORY_DIR", &settings.history_dir)
            .output()
            .unwrap()
    };
    assert!(!issue().status.success());
    let first = authenticate(&router, "/setup", ADMIN_PASSWORD).await;
    let session = response_cookie(&first, "ytdl-session");
    let code = || {
        let output = issue();
        assert!(output.status.success());
        let code = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        assert_eq!(code.len(), 64);
        assert!(output.stderr.is_empty());
        code
    };

    async fn submit_code(router: &Router, code: &str) -> Response {
        let page = get(router, "/password-recovery").await;
        let cookie = response_cookie(&page, "ytdl-form");
        let html = body(page).await;
        post_with_cookie(
            router,
            "/password-recovery",
            cookie,
            &[
                ("token", form_token(&html)),
                ("code", code),
                ("password", "new-test-password"),
                ("confirmation", "new-test-password"),
            ],
        )
        .await
    }

    let replaced = code();
    let expired = code();
    assert_eq!(
        submit_code(&router, &replaced).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let database = rusqlite::Connection::open(settings.history_dir.join("auth.sqlite3")).unwrap();
    database
        .execute("UPDATE password_recovery SET expires = 0", [])
        .unwrap();
    assert_eq!(
        submit_code(&router, &expired).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let valid = code();
    let response = submit_code(&router, &valid).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(body(response).await.contains("Password reset."));
    assert_eq!(
        submit_code(&router, &valid).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        get_with_cookie(&router, "/", session).await.headers()[header::LOCATION],
        "/login"
    );
    assert_eq!(
        authenticate(&router, "/login", "new-test-password")
            .await
            .headers()[header::LOCATION],
        "/"
    );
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
async fn catalog_is_warmed_once_and_rebuilt_once_after_input_edits() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    let config = dir.path().join("config.yaml");
    settings.config = Some(config.clone());
    std::fs::write(&settings.subscriptions, "# original subscriptions\n{}\n").unwrap();
    std::fs::write(&config, "{}\n").unwrap();
    script(
        &settings.python,
        "printf 'validation\n' >> validation-count; sleep 0.05; echo '{\"entries\":[],\"global_settings\":[]}'",
    );
    let app = authenticated_router(settings.clone()).await;
    let count = || {
        std::fs::read_to_string(dir.path().join("validation-count"))
            .unwrap()
            .lines()
            .count()
    };

    assert_eq!(count(), 1);
    assert!(
        body(get(&app, "/").await)
            .await
            .contains("original subscriptions")
    );
    assert_eq!(get(&app, "/settings").await.status(), StatusCode::OK);
    assert_eq!(count(), 1);

    std::fs::write(&settings.subscriptions, "# edited subscriptions\n{}\n").unwrap();
    let (subscriptions, settings_page) = tokio::join!(get(&app, "/"), get(&app, "/settings"));
    assert!(body(subscriptions).await.contains("edited subscriptions"));
    assert_eq!(settings_page.status(), StatusCode::OK);
    assert_eq!(count(), 2);

    std::fs::write(config, "# edited config\n{}\n").unwrap();
    assert_eq!(get(&app, "/settings").await.status(), StatusCode::OK);
    assert_eq!(count(), 3);
}

#[tokio::test]
async fn schedule_time_zone_is_saved_and_can_return_to_the_server_default() {
    let directory = TempDir::new().unwrap();
    let settings = settings(directory.path());
    let app = authenticated_router(settings.clone()).await;
    let uri = "/settings/schedules/time-zone";
    let csrf = token(&app).await;
    let page = body(get(&app, "/settings").await).await;
    assert!(page.find(uri).unwrap() < page.find("Add schedule").unwrap());
    let invalid = submit_fields(
        &app,
        uri,
        &[("token", &csrf), ("time_zone", "Invalid/Zone")],
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let saved = submit_fields(
        &app,
        uri,
        &[("token", &csrf), ("time_zone", "Europe/Berlin")],
    )
    .await;
    assert_eq!(saved.headers()[header::LOCATION], "/settings#schedules");
    drop(app);
    let app = authenticated_router(settings).await;
    let page = body(get(&app, "/settings").await).await;
    assert!(page.contains(
        "value=\"Europe/Berlin\" data-zone-label=\"UTC+01:00 (Berlin, Paris, Rome)\" selected"
    ));
    assert!(page.contains("id=\"schedule-utc-time\""));
    assert!(page.matches("data-zone-label=").count() < 65);
    assert!(!page.contains("value=\"Europe/Paris\""));
    let csrf = token(&app).await;
    let other = submit_fields(
        &app,
        uri,
        &[("token", &csrf), ("time_zone", "Asia/Tbilisi")],
    )
    .await;
    assert_eq!(other.status(), StatusCode::SEE_OTHER);
    let page = body(get(&app, "/settings").await).await;
    assert!(
        page.contains(
            "value=\"Asia/Tbilisi\" data-zone-label=\"UTC+04:00 (Asia/Tbilisi)\" selected"
        )
    );
    let default = submit_fields(&app, uri, &[("token", &csrf), ("time_zone", "")]).await;
    assert_eq!(default.status(), StatusCode::SEE_OTHER);
    let page = body(get(&app, "/settings").await).await;
    assert!(page.contains("value=\"\" selected>Server default"));
}

#[tokio::test]
async fn assigning_a_schedule_reuses_the_catalog_and_checks_yaml_changes() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::write(
        &settings.subscriptions,
        "Example: https://example.invalid/feed\n",
    )
    .unwrap();
    script(
        &settings.python,
        r#"
        printf 'validation\n' >> validation-count
        if grep -q '^Example:' "$3"; then
            echo '{"entries":[{"name":"Example","category":"News","sources":[],"output_directory":"","archive_entries":0,"input_options":"","output_options":""}],"global_settings":[]}'
        else
            echo '{"entries":[],"global_settings":[]}'
        fi
    "#,
    );
    let app = authenticated_router(settings.clone()).await;
    let csrf = token(&app).await;
    for name in ["Early", "Late"] {
        let created = submit_fields(
            &app,
            "/settings/schedules",
            &[
                ("token", &csrf),
                ("name", name),
                ("time", "09:00"),
                ("Mon", "on"),
            ],
        )
        .await;
        assert_eq!(created.status(), StatusCode::SEE_OTHER);
    }
    let database =
        rusqlite::Connection::open(settings.history_dir.join("profiles.sqlite3")).unwrap();
    let ids: Vec<String> = database
        .prepare("SELECT id FROM schedules ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let (first, second) = (ids[0].as_str(), ids[1].as_str());
    let fields = [
        ("token", csrf.as_str()),
        ("subscription", "Example"),
        ("schedule", first),
        ("schedule", second),
        ("schedule", second),
    ];
    let assigned = submit_fields(&app, "/subscriptions/schedule", &fields).await;
    assert_eq!(assigned.status(), StatusCode::SEE_OTHER);
    let details = body(get(&app, "/?details=Example").await).await;
    let general = details.find("<h4>General</h4>").unwrap();
    let schedules = details.find("<h4>Schedules</h4>").unwrap();
    let advanced = details.find("<h4>Advanced</h4>").unwrap();
    assert!(general < schedules && schedules < advanced);
    for id in &ids {
        assert!(details.contains(&format!("name=\"schedule\" value=\"{id}\" checked")));
    }
    assert!(details.contains("<details class=\"subscription-inherited\">"));
    assert!(!details.contains("<details class=\"subscription-inherited\" open"));
    let removed = submit_fields(
        &app,
        "/settings/schedules/delete",
        &[("token", &csrf), ("id", first)],
    )
    .await;
    assert_eq!(removed.status(), StatusCode::SEE_OTHER);
    let retained: String = database
        .query_row(
            "SELECT schedule_id FROM schedule_assignments WHERE subscription = 'Example'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(retained, second);
    let cleared = submit_fields(&app, "/subscriptions/schedule", &fields[..2]).await;
    assert_eq!(cleared.status(), StatusCode::SEE_OTHER);
    let assignment_count: usize = database
        .query_row("SELECT count(*) FROM schedule_assignments", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(assignment_count, 0);
    let count = || {
        std::fs::read_to_string(dir.path().join("validation-count"))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(count(), 1, "the assignment must reuse startup validation");

    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    let retained_schedule = [fields[0], fields[1], fields[3]];
    let rejected = submit_fields(&app, "/subscriptions/schedule", &retained_schedule).await;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(count(), 2, "the assignment must revalidate changed YAML");
}

#[tokio::test]
async fn subscriptions_show_read_and_validator_errors_without_writing() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let app = authenticated_router(settings.clone()).await;
    assert!(body(get(&app, "/").await).await.contains("Read error"));

    let source = b"broken: [<script>\n";
    std::fs::write(&settings.subscriptions, source).unwrap();
    script(&settings.python, "echo 'bad <YAML>' >&2; exit 2");
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("YAML parse or document error"));
    assert!(html.contains("bad &#60;YAML&#62;") || html.contains("bad &lt;YAML&gt;"));
    assert!(!html.contains("<article class=\"subscription-entry\""));
    assert!(html.contains("Select 0 subscriptions</span>"));
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), source);
}

#[tokio::test]
async fn subscription_view_filters_categories_and_effective_profiles() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    std::fs::create_dir(&settings.history_dir).unwrap();
    std::fs::write(
        settings.history_dir.join("profiles.json"),
        r#"{
            "input":{"Shared input":"format: best","Assigned input":"format: worst"},
            "output":{"Shared output":"output_options: {}"},
            "assignments":{"Second":{"input":"Assigned input","output":""}}
        }"#,
    )
    .unwrap();
    let shared = serde_json::json!([
        {"kind":"input","name":"Shared input","settings":"format: best"},
        {"kind":"output","name":"Shared output","settings":"output_options: {}"},
        {"kind":"output","name":"Auto-imported output","settings":"output_options:\n  keep_max_files: 7"}
    ]);
    let entries: Vec<_> = [
        ("First", "Documentaries", shared.clone()),
        ("Second", "News", shared),
        ("Third", "Documentaries", serde_json::json!([])),
    ]
    .into_iter()
    .map(|(name, category, candidates)| {
        let sources = match name {
            "First" => vec!["https://example.org/feed", "https://www.youtube.com/@first"],
            "Second" => vec!["https://www.youtube.com/playlist?list=test&index=1"],
            _ => vec![
                "https://youtube.com.example.org/@third",
                "javascript:alert(1)",
            ],
        };
        serde_json::json!({
            "name":name,"category":category,"sources":sources,"output_directory":"media",
            "archive_entries":0,"input_options":"","output_options":"",
            "profile_candidates":candidates
        })
    })
    .collect();
    std::fs::write(
        dir.path().join("catalog.json"),
        serde_json::to_vec(&serde_json::json!({
            "entries":entries,"global_settings":[{"name":"overrides","settings":"only_recent_max_files: 10"}]
        })).unwrap(),
    ).unwrap();
    script(
        &settings.python,
        r#"
        if [ "$4" = "--snapshot" ]; then
            case "$(cat)" in
                '{"names":["First","Third"],"profiles":{}}'|'{"names":["First"],"profiles":{}}') ;;
                *) exit 3 ;;
            esac
            printf 'Filtered snapshot\n'
        else
            cat catalog.json
        fi
        "#,
    );
    script(&settings.executable, "cat \"$4\"");
    let app = authenticated_router(settings).await;

    for (uri, expected) in [
        ("/", [true, true, true]),
        ("/?view=category%3ADocumentaries", [true, false, true]),
        ("/?view=input%3AShared+input", [true, false, false]),
        ("/?view=input%3AAssigned+input", [false, true, false]),
        ("/?view=output%3AShared+output", [true, true, false]),
        ("/?view=category%3AMissing", [false, false, false]),
    ] {
        let html = body(get(&app, uri).await).await;
        assert!(!html.contains("Global settings"));
        assert!(html.contains("aria-label=\"Filter subscriptions\""));
        let raw_yaml = html.find("<summary>Raw YAML</summary>").unwrap();
        assert!(html.find("class=\"subscription-status\"").unwrap() < raw_yaml);
        assert!(raw_yaml < html.find("<h2>Get</h2>").unwrap());
        let controls = html.split_once("class=\"run-controls\"").unwrap().1;
        let (controls, _) = controls.split_once("A dry run").unwrap();
        assert!(controls.contains("<legend>Mode</legend>"));
        assert!(controls.contains("id=\"get-subscriptions\""));
        assert!(
            html.contains("class=\"subscription-source\" href=\"https://www.youtube.com/@first\"")
        );
        assert!(html.contains(
            "class=\"subscription-source\" href=\"https://www.youtube.com/playlist?list=test"
        ));
        assert!(!html.contains("href=\"https://youtube.com.example.org"));
        assert!(!html.contains("href=\"javascript:"));
        assert!(html.contains("target=\"_blank\" rel=\"noopener noreferrer\""));
        let get = html.find("title=\"Get First\"").unwrap();
        assert!(get < html.find("title=\"Edit First\"").unwrap());
        assert!(
            html[get..]
                .split_once("</button>")
                .unwrap()
                .0
                .contains("<svg")
        );
        assert!(html.contains("<legend>Selection</legend>"));
        assert!(html.contains("name=\"scope\" value=\"all\" checked"));
        assert!(html.contains("aria-label=\"Get All (Dry run)\""));
        assert!(html.contains("<h2>Library</h2>"));
        let visible = expected.iter().filter(|shown| **shown).count();
        let noun = if visible == 1 {
            "subscription"
        } else {
            "subscriptions"
        };
        assert!(html.contains(&format!("Select {visible} {noun}</span>")));
        assert!(html.find("<h3>Documentaries</h3>").unwrap() < html.find("<h3>News</h3>").unwrap());
        assert!(html.find("value=\"First\"").unwrap() < html.find("value=\"Third\"").unwrap());
        assert_eq!(
            html.contains("<section data-subscription-category hidden>"),
            !expected[1] || (!expected[0] && !expected[2])
        );
        for (name, visible) in ["First", "Second", "Third"].into_iter().zip(expected) {
            assert_eq!(
                html.contains(&format!(
                    "type=\"checkbox\" form=\"run-form\" name=\"subscription\" value=\"{name}\" aria-label=\"Select {name}\">"
                )),
                visible,
                "{uri}: {name}",
            );
        }
    }
    let response = get(&app, "/profiles").await;
    assert_eq!(response.headers()[header::LOCATION], "/settings");
    let settings = body(get(&app, "/settings").await).await;
    assert!(settings.contains("<h1>Settings</h1>"));
    let general = settings.find("<h2 id=\"general\">General</h2>").unwrap();
    let schedules = settings
        .find("<h2 id=\"schedules\">Schedules</h2>")
        .unwrap();
    let subscriptions = settings
        .find("<h2 id=\"subscriptions\">Subscriptions</h2>")
        .unwrap();
    let global_presets = settings.find("Global subscription presets").unwrap();
    let define_profile = settings.find("Define an input or output profile").unwrap();
    assert!(
        general < schedules
            && schedules < subscriptions
            && subscriptions < global_presets
            && global_presets < define_profile
    );
    assert!(settings.contains("Auto-imported output"));
    assert!(!settings.contains("Save shared profiles"));
    assert!(!settings.contains("Plex NFO Series"));
    let help = body(get(&app, "/help").await).await;
    assert!(help.contains("<h2 id=\"metadata\">Meta Data</h2>"));
    assert!(help.contains("<h3>Jellyfin</h3>"));
    assert!(help.contains("<h3>Plex</h3>"));
    assert!(help.contains("Plex NFO Series"));
    assert!(settings.contains("only_recent_max_files: 10"));
    assert!(!settings.contains("/subscriptions/assign"));

    let csrf = token(&app).await;
    for query in ["", "&view=category%3AMissing", "&view=unexpected%3ANews"] {
        let response =
            submit_run(&app, &csrf, &format!("mode=dry_run&scope=filtered{query}")).await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
    for (filter, third_visible) in [
        ("category%3ADocumentaries", true),
        ("input%3AShared+input", false),
    ] {
        let response = submit_run(
            &app,
            &csrf,
            &format!("mode=dry_run&scope=filtered&view={filter}&subscription=Second"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        let result = wait_for(&app, location, "Exited successfully").await;
        assert!(result.contains("Filtered snapshot"));
        assert!(result.contains("<li>First</li>"));
        assert_eq!(result.contains("<li>Third</li>"), third_visible);
        assert!(!result.contains("<li>Second</li>"));
    }
}

#[tokio::test]
async fn subscription_artwork_serves_images_within_their_output_directory() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let output = dir.path().join("media");
    std::fs::create_dir(&output).unwrap();
    let image = output.join("poster.jpg");
    let jpeg = [0xff, 0xd8, 0xff, 0xd9];
    std::fs::write(&image, jpeg).unwrap();
    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    let outside = dir.path().join("outside.jpg");
    std::fs::write(&outside, jpeg).unwrap();
    let channel_folder = "Channel [UCaaaaaaaaaaaaaaaaaaaaaa]";
    std::fs::create_dir(output.join(channel_folder)).unwrap();
    std::fs::write(output.join(channel_folder).join("poster.jpg"), jpeg).unwrap();
    let entries: Vec<_> = [
        (
            "Direct",
            serde_json::json!({"template": "poster.jpg", "files": []}),
        ),
        (
            "Channel",
            serde_json::json!({
                "template": "{ channel } [{ channel_id }]/poster.jpg",
                "files": [[format!("{channel_folder}/video.mp4")]],
            }),
        ),
        (
            "Outside",
            serde_json::json!({"template": "../outside.jpg", "files": []}),
        ),
    ]
    .into_iter()
    .map(|(name, poster)| {
        serde_json::json!({
            "name": name, "category": "News", "sources": ["https://www.youtube.com/@example"],
            "output_directory": "media", "archive_entries": 1, "input_options": "",
            "output_options": "", "poster": poster,
        })
    })
    .collect();
    std::fs::write(
        dir.path().join("catalog.json"),
        serde_json::to_vec(&serde_json::json!({"entries": entries, "global_settings": []}))
            .unwrap(),
    )
    .unwrap();
    script(&settings.python, "cat catalog.json");
    let app = authenticated_router(settings).await;
    let html = body(get(&app, "/").await).await;
    let urls: Vec<_> = html
        .split("src=\"/artwork/")
        .skip(1)
        .map(|part| format!("/artwork/{}", part.split('"').next().unwrap()))
        .collect();
    assert_eq!(urls.len(), 2);
    let response = get(&app, &urls[0]).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap().as_ref(),
        jpeg
    );
    assert_eq!(get(&app, &urls[1]).await.status(), StatusCode::OK);
    std::fs::remove_file(&image).unwrap();
    std::os::unix::fs::symlink(&outside, &image).unwrap();
    assert_eq!(get(&app, &urls[1]).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn subscription_edit_rejects_a_file_changed_during_validation() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    settings.subscription_writes = true;
    let source = settings.subscriptions.clone();
    std::fs::write(&source, "Example: https://example.invalid/feed\n").unwrap();
    script(
        &settings.python,
        r#"
        case "$4" in
          --delete-subscription)
            cat >/dev/null
            printf '%s\n' '{"name":"Example","candidates":[{"start":0,"end":38,"text":"{}\n","fingerprint":"fixture"}]}'
            ;;
          --validate-edit)
            cat >/dev/null
            test "$(cat "$3")" = '{}' || exit 3
            printf '%s\n' '# External edit' >>subscriptions.yaml
            ;;
          *) printf '%s\n' '{"entries":[],"global_settings":[]}' ;;
        esac
        "#,
    );
    let app = authenticated_router(settings).await;
    let csrf = token(&app).await;
    let response = submit_fields(
        &app,
        "/subscriptions/delete",
        &[("token", &csrf), ("subscription", "Example")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body(response)
            .await
            .contains("The subscription file changed.")
    );
    assert_eq!(
        std::fs::read_to_string(source).unwrap(),
        "Example: https://example.invalid/feed\n# External edit\n"
    );
    assert!(std::fs::read_dir(dir.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".subscriptions-")
    }));
}

#[tokio::test]
#[ignore = "requires the installed ytdl-sub Python package"]
async fn yaml_normalization_requires_approval_and_keeps_effective_subscriptions() {
    let directory = TempDir::new().unwrap();
    let mut settings = settings(directory.path());
    settings.subscription_writes = true;
    settings.python = std::env::var_os("YTDL_WEB_PYTHON")
        .unwrap_or_else(|| "python3".into())
        .into();
    let fixture =
        include_str!("../fixtures/dev/subscriptions.yaml").replace("/channels", "channels");
    let original = format!("# Existing comment\n{fixture}");
    let source = settings.subscriptions.clone();
    std::fs::write(&source, &original).unwrap();
    let app = authenticated_router(settings).await;
    let csrf = token(&app).await;
    let uri = "/subscriptions/normalize";
    let preview = body(submit_fields(&app, uri, &[("token", &csrf)]).await).await;
    assert!(preview.contains("# Managed by ytdl-sub Web."), "{preview}");
    assert!(!preview.contains("# Existing comment"));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
    let approval = preview
        .split_once("name=\"approval\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;

    let edited = format!("# New comment\n{original}");
    std::fs::write(&source, &edited).unwrap();
    let response = submit_fields(&app, uri, &[("token", &csrf), ("approval", approval)]).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(std::fs::read_to_string(&source).unwrap(), edited);

    let preview = body(submit_fields(&app, uri, &[("token", &csrf)]).await).await;
    let approval = preview
        .split_once("name=\"approval\" value=\"")
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    let response = submit_fields(&app, uri, &[("token", &csrf), ("approval", approval)]).await;
    let status = response.status();
    assert_eq!(status, StatusCode::SEE_OTHER, "{}", body(response).await);
    let normalized = std::fs::read_to_string(&source).unwrap();
    assert!(normalized.contains("subscription_indent_1: Documentaries"));
    assert!(normalized.contains("Archive Field Notes:"));
    assert!(!normalized.contains("# Existing comment"));
    let preview = body(submit_fields(&app, uri, &[("token", &csrf)]).await).await;
    assert!(
        preview.contains("The file already uses this format."),
        "{preview}"
    );
}

#[tokio::test]
#[ignore = "requires the installed ytdl-sub Python package"]
async fn adding_subscription_saves_into_yaml_with_selected_profiles() {
    let directory = TempDir::new().unwrap();
    let mut settings = settings(directory.path());
    settings.subscription_writes = true;
    settings.python = std::env::var_os("YTDL_WEB_PYTHON")
        .unwrap_or_else(|| "python3".into())
        .into();
    let original =
        include_str!("../fixtures/dev/subscriptions.yaml").replace("/channels", "channels");
    std::fs::write(&settings.subscriptions, &original).unwrap();
    std::fs::create_dir(&settings.history_dir).unwrap();
    std::fs::write(
        settings.history_dir.join("profiles.json"),
        r#"{
            "input":{"Best":"format: best"},
            "output":{"Keep two":"output_options:\n  keep_max_files: 2"},
            "assignments":{}
        }"#,
    )
    .unwrap();
    let app = authenticated_router(settings.clone()).await;
    let csrf = token(&app).await;
    let schedule_response = submit_fields(
        &app,
        "/settings/schedules",
        &[
            ("token", &csrf),
            ("name", "Local test schedule"),
            ("time", "03:17"),
            ("Mon", "on"),
            ("Fri", "on"),
        ],
    )
    .await;
    assert_eq!(
        schedule_response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(schedule_response).await
    );
    let schedule_page = body(get(&app, "/settings").await).await;
    assert!(schedule_page.contains("value=\"03:17\""));
    assert!(schedule_page.contains("name=\"Mon\" checked"));
    let schedule = schedule_page
        .split_once("name=\"id\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();

    let response = submit_fields(
        &app,
        "/subscriptions",
        &[
            ("token", &csrf),
            ("url", "https://www.youtube.com/@NewChannel/videos"),
            ("category", "Documentaries"),
            ("input", "Best"),
            ("output", "Keep two"),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    let updated = std::fs::read_to_string(&settings.subscriptions).unwrap();
    let start = updated.find("    NewChannel:\n").unwrap();
    let end = start + updated[start..].find("  = News ").unwrap();
    let addition = &updated[start..end];
    assert_eq!(
        format!("{}{}", &updated[..start], &updated[end..]),
        original
    );
    assert!(updated[..start].contains("= Documentaries | Only Recent | Max 1080p:"));
    assert!(!addition.contains("subscription_indent_1"));
    assert!(addition.contains("format: best"));
    assert!(addition.contains("keep_max_files: 2"));

    for invalid_url in [
        "https://www.youtube.com/watch?v=video-only",
        "https://www.youtube.com/@NewChannel",
    ] {
        let response = submit_fields(
            &app,
            "/subscriptions",
            &[
                ("token", &csrf),
                ("url", invalid_url),
                ("category", "Documentaries"),
                ("input", ""),
                ("output", ""),
            ],
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            std::fs::read_to_string(&settings.subscriptions).unwrap(),
            updated
        );
    }
    let response = submit_fields(
        &app,
        "/subscriptions",
        &[
            ("token", &csrf),
            ("url", "https://www.youtube.com/@B%C3%BChnenBeispiel"),
            ("name", "Berliner Züge"),
            ("schedule", schedule),
            ("category", "Documentaries"),
            ("input", ""),
            ("output", ""),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    let simple = std::fs::read_to_string(&settings.subscriptions).unwrap();
    let grouped_line = "    \"Berliner Züge\": \"https://www.youtube.com/@B%C3%BChnenBeispiel\"\n";
    assert_eq!(simple.replacen(grouped_line, "", 1), updated);
    let page = body(get(&app, "/").await).await;
    assert!(page.contains("value=\"NewChannel\""));
    assert!(page.contains(&format!(
        "value=\"{schedule}\" checked> Local test schedule"
    )));
    let edited = submit_fields(
        &app,
        "/settings/schedules",
        &[
            ("token", &csrf),
            ("id", schedule),
            ("name", "Renamed schedule"),
            ("time", "04:18"),
            ("Thu", "on"),
        ],
    )
    .await;
    assert_eq!(edited.status(), StatusCode::SEE_OTHER);
    let page = body(get(&app, "/").await).await;
    assert!(page.contains(&format!("value=\"{schedule}\" checked> Renamed schedule")));

    assert!(page.find("<h2>Get</h2>").unwrap() < page.find("<h2>Add</h2>").unwrap());
    assert!(page.find("<h2>Add</h2>").unwrap() < page.find("<h2>Library</h2>").unwrap());
    assert!(page.find("<h2>Library</h2>").unwrap() < page.find("id=\"view\"").unwrap());
    assert!(page.contains("aria-label=\"Add subscription\" title=\"Add subscription\">+</button>"));
    assert!(page.contains("id=\"select-visible\""));
    assert!(page.contains(
        "data-category-select aria-label=\"Select visible subscriptions in Documentaries\""
    ));
    let get_button = page.find("title=\"Get Berliner Züge\"").unwrap();
    let edit = page.find("title=\"Edit Berliner Züge\"").unwrap();
    let delete = page.find("title=\"Delete Berliner Züge\"").unwrap();
    assert!(get_button < edit && edit < delete);
    let media = directory.path().join("channels");
    std::fs::create_dir_all(&media).unwrap();
    let archive = media.join(".ytdl-sub-Berliner Züge-download-archive.json");
    std::fs::write(&archive, "{}").unwrap();
    let response = submit_fields(
        &app,
        "/subscriptions/delete",
        &[
            ("token", &csrf),
            ("subscription", "Berliner Züge"),
            ("view", "category:Documentaries"),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    assert_eq!(
        response.headers()[header::LOCATION],
        "/?view=category%3ADocumentaries"
    );
    assert_eq!(
        std::fs::read_to_string(&settings.subscriptions).unwrap(),
        updated
    );
    assert_eq!(std::fs::read_to_string(archive).unwrap(), "{}");
    let response = submit_fields(
        &app,
        "/subscriptions/delete",
        &[("token", &csrf), ("subscription", "Regional Report")],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    assert!(
        !std::fs::read_to_string(&settings.subscriptions)
            .unwrap()
            .contains("  = News")
    );
    drop(app);

    settings.subscription_writes = false;
    let app = authenticated_router(settings).await;
    let csrf = token(&app).await;
    let schedule_page = body(get(&app, "/settings").await).await;
    assert!(schedule_page.contains("Renamed schedule"));
    let response = submit_fields(
        &app,
        "/subscriptions",
        &[
            ("token", &csrf),
            ("url", "https://www.youtube.com/@OtherChannel"),
            ("category", "Documentaries"),
            ("input", ""),
            ("output", ""),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let deleted = submit_fields(
        &app,
        "/settings/schedules/delete",
        &[("token", &csrf), ("id", schedule)],
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::SEE_OTHER);
    let page = body(get(&app, "/settings").await).await;
    assert!(!page.contains("Renamed schedule"));
}

#[tokio::test]
#[ignore = "requires the installed ytdl-sub Python package"]
async fn renaming_retains_archives_and_profiles_and_rejects_output_changes() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    settings.subscription_writes = true;
    settings.python = std::env::var_os("YTDL_WEB_PYTHON")
        .unwrap_or_else(|| "python3".into())
        .into();
    let source = include_str!("../fixtures/dev/subscriptions.yaml")
        .replace("/channels", "channels")
        .replace("  subtitles:", "  output_options:\n    output_directory: channels\n  subtitles:")
        .replace(
            "    Pixel Workshop: https://example.invalid/pixel-workshop",
            "    Pixel Workshop:\n      overrides:\n        subscription_value: https://example.invalid/pixel-workshop\n      output_options:\n        output_directory: channels/{subscription_name}",
        );
    std::fs::write(&settings.subscriptions, &source).unwrap();
    std::fs::create_dir(&settings.history_dir).unwrap();
    std::fs::write(
        settings.history_dir.join("profiles.json"),
        r#"{
            "input":{"HD":"format: best"},"output":{},
            "assignments":{"Regional Report":{"input":"HD","output":""},"Pixel Workshop":{"input":"HD","output":""}}
        }"#,
    )
    .unwrap();
    let media = dir.path().join("channels");
    std::fs::create_dir(&media).unwrap();
    let archive = media.join(".ytdl-sub-Regional Report-download-archive.json");
    let contents =
        r#"{"video":{"upload_date":"20260101","extractor":"youtube","file_names":["video.mp4"]}}"#;
    std::fs::write(&archive, contents).unwrap();
    let app = authenticated_router(settings.clone()).await;
    let csrf = token(&app).await;
    let response = submit_fields(
        &app,
        "/subscriptions/rename",
        &[
            ("token", &csrf),
            ("subscription", "Regional Report"),
            ("new_name", "Regional News"),
            ("view", "input:HD"),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    assert_eq!(location, "/?view=input%3AHD&details=Regional+News");
    let html = body(get(&app, location).await).await;
    assert!(html.contains("name=\"new_name\" value=\"Regional News\""));
    assert!(html.contains("<option value=\"HD\" selected>HD</option>"));
    let row = html.split("value=\"Regional News\"").nth(1).unwrap();
    assert!(
        row.split("</article>")
            .next()
            .unwrap()
            .contains(">1 archived</span>")
    );
    let updated = std::fs::read_to_string(&settings.subscriptions).unwrap();
    assert!(
        updated.contains("download_archive_name: .ytdl-sub-Regional Report-download-archive.json")
    );
    assert!(
        !media
            .join(".ytdl-sub-Regional News-download-archive.json")
            .exists()
    );
    assert_eq!(std::fs::read_to_string(archive).unwrap(), contents);

    for (new_name, diagnostic) in [
        ("Small Museums", "already exists"),
        (
            "New Workshop",
            "would change the subscription source, output paths, or archive",
        ),
    ] {
        let response = submit_fields(
            &app,
            "/subscriptions/rename",
            &[
                ("token", &csrf),
                ("subscription", "Pixel Workshop"),
                ("new_name", new_name),
            ],
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "{}",
            body(response).await
        );
        assert!(body(response).await.contains(diagnostic));
        assert_eq!(
            std::fs::read_to_string(&settings.subscriptions).unwrap(),
            updated
        );
    }
    let html = body(get(&app, "/?view=input%3AHD&details=Pixel+Workshop").await).await;
    assert!(html.contains("value=\"Pixel Workshop\" aria-label=\"Select Pixel Workshop\">"));
}

#[tokio::test]
#[ignore = "requires the installed ytdl-sub Python package"]
async fn youtube_tv_default_exports_new_downloads_only() {
    let dir = TempDir::new().unwrap();
    let mut settings = settings(dir.path());
    settings.python = std::env::var_os("YTDL_WEB_PYTHON")
        .unwrap_or_else(|| "python3".into())
        .into();
    let source = r#"
__preset__:
  overrides:
    tv_show_directory: media
    web_youtube_tv_library: "."
  output_options:
    output_directory: media
Jellyfin TV Show by Date:
  Channel: https://www.youtube.com/@example
"#;
    std::fs::write(&settings.subscriptions, source).unwrap();
    let media = dir.path().join("media");
    let show = media.join("Original Channel Folder");
    std::fs::create_dir_all(&show).unwrap();
    let old = r#"{"old_video01":{"upload_date":"20261101","extractor":"youtube","file_names":["Original Channel Folder/old.mp4","Original Channel Folder/old.info.json"]}}"#;
    let new = r#"{"old_video01":{"upload_date":"20261101","extractor":"youtube","file_names":["Original Channel Folder/old.mp4","Original Channel Folder/old.info.json"]},"new_video01":{"upload_date":"20261102","extractor":"youtube","file_names":["Original Channel Folder/new.mp4","Original Channel Folder/new.info.json"]}}"#;
    std::fs::write(media.join(".ytdl-sub-Channel-download-archive.json"), old).unwrap();
    std::fs::write(dir.path().join("next.json"), new).unwrap();
    for id in ["old", "new"] {
        std::fs::write(show.join(format!("{id}.mp4")), b"video").unwrap();
        std::fs::write(
            show.join(format!("{id}.info.json")),
            serde_json::json!({
                "id": format!("{id}_video01"),"title": id,
                "channel_id": "UC0123456789012345678901","channel":"Channel",
                "description":"Episode summary","upload_date":"20261102",
                "playlist_metadata":{"id":"UC0123456789012345678901","description":"Channel summary"}
            }).to_string(),
        ).unwrap();
    }
    script(
        &settings.executable,
        r#"
        if [ "$2" != "--dry-run" ] && ! grep -q new_video01 media/.ytdl-sub-Channel-download-archive.json; then
            cp next.json media/.ytdl-sub-Channel-download-archive.json
        fi
    "#,
    );
    let app = authenticated_router(settings.clone()).await;
    let token = token(&app).await;
    let dry_run = submit_run(&app, &token, "mode=dry_run&single=Channel").await;
    assert_eq!(dry_run.status(), StatusCode::SEE_OTHER);
    wait_for(
        &app,
        dry_run.headers()[header::LOCATION].to_str().unwrap(),
        "Exited successfully",
    )
    .await;
    assert!(!show.join("Season 2026").exists());
    assert!(
        !settings
            .history_dir
            .join("episode-numbers.sqlite3")
            .exists()
    );

    for _ in 0..2 {
        let response = submit_run(&app, &token, "mode=download&single=Channel").await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "{}",
            body(response).await
        );
        let location = response.headers()[header::LOCATION].to_str().unwrap();
        let page = wait_for(&app, location, "Exited successfully").await;
        assert!(page.contains("YouTube TV library updated"));
    }
    let season = show.join("Season 2026");
    assert!(season.join("S2026E001 - new [new_video01].mp4").exists());
    assert!(!season.join("S2026E001 - old [old_video01].mp4").exists());
    assert!(
        std::fs::read_to_string(show.join("tvshow.nfo"))
            .unwrap()
            .contains("Channel summary")
    );
    let archive_path = media.join(".ytdl-sub-Channel-download-archive.json");
    let archive: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&archive_path).unwrap()).unwrap();
    assert_eq!(
        archive["old_video01"]["file_names"][0],
        "Original Channel Folder/old.mp4"
    );
    assert!(
        archive["new_video01"]["file_names"]
            .as_array()
            .unwrap()
            .iter()
            .all(|name| name
                .as_str()
                .unwrap()
                .starts_with("Original Channel Folder/Season 2026/"))
    );
    assert!(!media.join("Original Channel Folder/new.mp4").exists());
    assert_eq!(
        std::fs::read_to_string(&settings.subscriptions).unwrap(),
        source
    );

    let subscription_page = body(get(&app, "/?details=Channel").await).await;
    assert!(subscription_page.contains("Episode renumbering requires a"));
    assert!(!subscription_page.contains("Preview episode renumbering"));
    let current_year = chrono::Datelike::year(&chrono::Local::now()).to_string();
    let unconfirmed = submit_fields(
        &app,
        "/subscriptions/update-media",
        &[
            ("token", &token),
            ("subscription", "Channel"),
            ("year", &current_year),
            ("approval", "test"),
        ],
    )
    .await;
    assert_eq!(unconfirmed.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(unconfirmed).await.contains("can affect watch state"));
    let unavailable = submit_fields(
        &app,
        "/subscriptions/update-media",
        &[
            ("token", &token),
            ("subscription", "Channel"),
            ("year", &current_year),
        ],
    )
    .await;
    assert_eq!(unavailable.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        body(unavailable)
            .await
            .contains("Set a YouTube Data API key")
    );
    let fields = [("token", token.as_str()), ("subscription", "Channel")];
    let page = body(submit_fields(&app, "/subscriptions/update-media", &fields).await).await;
    assert!(page.contains("Apply updates"), "{page}");
    let approval = page
        .split_once("name=\"approval\" value=\"")
        .unwrap()
        .1
        .split('"')
        .next()
        .unwrap();
    let old_export = season.join("S2026E002 - old [old_video01].mp4");
    assert!(!old_export.exists());

    std::fs::write(&old_export, "conflicting file").unwrap();
    let blocked = body(submit_fields(&app, "/subscriptions/update-media", &fields).await).await;
    assert!(blocked.contains("Conflicting destination"));
    assert!(!blocked.contains("Apply updates"));
    let apply = [fields[0], fields[1], ("approval", approval)];
    let stale = submit_fields(&app, "/subscriptions/update-media", &apply).await;
    assert_eq!(stale.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body(stale).await.contains("Preview the update again"));
    assert_eq!(
        std::fs::read_to_string(&old_export).unwrap(),
        "conflicting file"
    );
    std::fs::remove_file(&old_export).unwrap();

    let applied = submit_fields(&app, "/subscriptions/update-media", &apply).await;
    assert_eq!(applied.status(), StatusCode::OK, "{}", body(applied).await);
    assert!(body(applied).await.contains("Updated the TV library"));
    assert_eq!(std::fs::read(&old_export).unwrap(), b"video");
    assert!(old_export.with_extension("nfo").exists());
    assert!(!media.join("youtube-tv").exists());
    let archive: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&archive_path).unwrap()).unwrap();
    assert!(
        archive["old_video01"]["file_names"]
            .as_array()
            .unwrap()
            .iter()
            .all(|name| media.join(name.as_str().unwrap()).is_file())
    );
    assert!(!media.join("Original Channel Folder/old.mp4").exists());
    assert!(
        !media
            .join(".ytdl-sub-Channel-download-archive.json.web-move.json")
            .exists()
    );
}

#[tokio::test]
async fn settings_saves_and_removes_a_youtube_key_without_rendering_it() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    script(
        &settings.python,
        r#"
        cat >/dev/null
        case "$4" in
          --snapshot) echo '{}' ;;
          --media-targets)
            [ -z "$YTDL_WEB_YOUTUBE_API_KEY" ] || exit 3
            echo '[]'
            ;;
          *) echo '{"entries":[],"global_settings":[]}' ;;
        esac
    "#,
    );
    let app = authenticated_router(settings.clone()).await;
    let csrf = token(&app).await;
    let key = "local-test-key_123";
    let response = submit_fields(
        &app,
        "/settings/youtube-key",
        &[("token", &csrf), ("key", key)],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let path = settings.history_dir.join("secrets.sqlite3");
    let legacy = settings.history_dir.join(".youtube-api-key");
    assert!(!legacy.exists());
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.windows(key.len()).any(|part| part == key.as_bytes()));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(app);

    let app = authenticated_router(settings).await;
    let html = body(get(&app, "/settings").await).await;
    assert!(html.contains("Using the saved API key."));
    assert!(html.contains("name=\"key\" type=\"password\""));
    assert!(!html.contains(key));
    let csrf = token(&app).await;
    let year = chrono::Datelike::year(&chrono::Local::now()).to_string();
    let preview = submit_fields(
        &app,
        "/subscriptions/update-media",
        &[
            ("token", &csrf),
            ("subscription", "Channel"),
            ("year", &year),
        ],
    )
    .await;
    let location = preview.headers()[header::LOCATION].to_str().unwrap();
    let preview = wait_for(&app, location, "no supported YouTube TV layout").await;
    assert!(!preview.contains(key));
    assert!(!preview.contains("Apply episode renumbering"));

    let response = submit_fields(
        &app,
        "/settings/youtube-key",
        &[("token", &csrf), ("remove", "yes")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let database = rusqlite::Connection::open(path).unwrap();
    let saved: bool = database
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM secrets WHERE name = 'youtube-data-api-key')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(!saved);
    assert!(!legacy.exists());
    let html = body(get(&app, "/settings").await).await;
    assert!(!html.contains("Using the saved API key."));
    assert!(!html.contains(key));
}

#[tokio::test]
async fn legacy_api_key_migrates_and_a_wrong_master_key_cannot_open_the_store() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::create_dir(&settings.history_dir).unwrap();
    let legacy = settings.history_dir.join(".youtube-api-key");
    let value = "legacy-fixture-key";
    std::fs::write(&legacy, value).unwrap();
    let app = authenticated_router(settings.clone()).await;
    assert!(!legacy.exists());
    let html = body(get(&app, "/settings").await).await;
    assert!(html.contains("Using the saved API key."));
    assert!(!html.contains(value));
    drop(app);

    let key_file = settings.secret_key_file.as_ref().unwrap();
    std::fs::write(key_file, "dc".repeat(32)).unwrap();
    match app::router(settings.clone()).await {
        Ok(_) => panic!("wrong master key unlocked the store"),
        Err(error) => assert!(error.to_string().contains("Could not decrypt")),
    }
    std::fs::write(key_file, "ab".repeat(32)).unwrap();
    let app = authenticated_router(settings).await;
    assert!(
        body(get(&app, "/settings").await)
            .await
            .contains("Using the saved API key.")
    );
}

#[tokio::test]
async fn renumbering_preview_runs_in_background_and_signals_completion() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    script(
        &settings.python,
        r#"
        cat >/dev/null
        if [ "$4" = "--snapshot" ]; then
            echo '{}'
        elif [ "$4" = "--media-targets" ]; then
            while [ ! -f preview-ready ]; do sleep 0.05; done
            echo '[]'
        else
            echo '{"entries":[],"global_settings":[]}'
        fi
        "#,
    );
    let app = authenticated_router(settings).await;
    let token = token(&app).await;
    let saved = submit_fields(
        &app,
        "/settings/youtube-key",
        &[("token", &token), ("key", "test-background-key")],
    )
    .await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    let year = chrono::Datelike::year(&chrono::Local::now()).to_string();
    let response = submit_fields(
        &app,
        "/subscriptions/update-media",
        &[
            ("token", &token),
            ("subscription", "Channel"),
            ("year", &year),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let path = response.headers()[header::LOCATION].to_str().unwrap();
    assert!(path.starts_with("/subscriptions/renumbering/"));
    let pending = body(get(&app, path).await).await;
    assert!(pending.contains("class=\"renumber-spinner\""));
    assert!(!pending.contains("setTimeout"));
    let ready = format!("{path}/ready");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), get(&app, &ready))
            .await
            .is_err()
    );
    std::fs::write(dir.path().join("preview-ready"), b"").unwrap();
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), get(&app, &ready))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let html = wait_for(&app, path, "no supported YouTube TV layout").await;
    assert!(!html.contains("class=\"renumber-spinner\""));
}

#[tokio::test]
async fn run_history_summarizes_the_last_seven_days_of_schedules() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let app = authenticated_router(settings.clone()).await;
    let now = chrono::Utc::now();
    for (schedule, age, code) in [
        (Some("Weekdays"), 1, 0),
        (Some("Weekend"), 2, 1),
        (Some("Old scheduled run"), 8, 0),
        (None, 1, 0),
    ] {
        let id = Uuid::new_v4();
        let at = now - chrono::Duration::days(age);
        let path = settings.history_dir.join(id.to_string());
        std::fs::create_dir(&path).unwrap();
        std::fs::write(
            path.join("run.json"),
            serde_json::json!({
                "id": id, "schedule": schedule, "started_at": at, "ended_at": at,
                "exit_code": code, "interrupted": false
            })
            .to_string(),
        )
        .unwrap();
    }
    let database =
        rusqlite::Connection::open(settings.history_dir.join("profiles.sqlite3")).unwrap();
    for (age, warning, message) in [
        (1, true, "Previous run still active"),
        (1, false, "Could not start the download"),
        (8, true, "Old schedule warning"),
    ] {
        database.execute(
            "INSERT INTO schedule_events (at, schedule_name, warning, message) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![(now - chrono::Duration::days(age)).timestamp(), "Weekdays", warning, message],
        ).unwrap();
    }
    let html = body(get(&app, "/runs").await).await;
    let report = html.split_once("<h2>All runs</h2>").unwrap().0;
    assert!(report.contains(
        "<strong>1</strong> successful · <strong>2</strong> failed · <strong>1</strong> warnings"
    ));
    assert!(report.contains("Previous run still active"));
    assert!(report.contains("Could not start the download"));
    assert!(!report.contains("Old scheduled run"));
    assert!(!report.contains("Old schedule warning"));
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

    let app = authenticated_router(settings.clone()).await;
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

    let app = authenticated_router(settings).await;
    let history = body(get(&app, "/runs").await).await;
    assert!(history.find(&success).unwrap() < history.find(&path).unwrap());
    assert!(
        body(get(&app, &path).await)
            .await
            .contains("separate stderr")
    );
}

#[tokio::test]
async fn selected_run_uses_a_separate_snapshot_and_preserves_the_source() {
    let dir = TempDir::new().unwrap();
    let settings = settings(dir.path());
    let signature = b"# untouched workspace file\n{}\n";
    std::fs::write(&settings.subscriptions, signature).unwrap();
    script(
        &settings.python,
        r#"
        if [ "$4" = "--snapshot" ]; then
            request="$(cat)"
            case "$request" in
                '{"names":["First","First Extra"],"profiles":{}}'|'{"names":["First"],"profiles":{}}') ;;
                *) exit 3 ;;
            esac
            printf 'Only the selected definitions\n'
        else
            printf '{"entries":[],"global_settings":[]}\n'
        fi
        "#,
    );
    script(&settings.executable, "cat \"$3\"");
    let app = authenticated_router(settings.clone()).await;
    let token = token(&app).await;
    let empty = submit_run(&app, &token, "mode=download&scope=selected").await;
    assert_eq!(empty.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = submit_run(
        &app,
        &token,
        "mode=download&scope=selected&subscription=First&subscription=First+Extra",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let report = wait_for(&app, location, "Exited successfully").await;
    assert!(report.contains("Only the selected definitions"));
    assert!(report.contains("<li>First</li><li>First Extra</li>"));
    let response = submit_run(
        &app,
        &token,
        "mode=dry_run&single=First&subscription=First+Extra",
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let report = wait_for(&app, location, "Selected subscriptions").await;
    assert!(report.contains("<li>First</li>"));
    assert!(!report.contains("<li>First Extra</li>"));
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), signature);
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

    let app = authenticated_router(settings).await;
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
    let app = authenticated_router(settings.clone()).await;
    let example = include_str!("../../examples/tv_show_subscriptions.yaml")
        .replace("\"/tv_shows\"", "\"tv_shows\"");
    std::fs::write(&settings.subscriptions, &example).unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("<strong>Valid</strong>"), "{html}");
    assert!(
        html.contains("option value=\"category:Documentaries\""),
        "{html}"
    );
    assert!(!html.contains("Global settings"));
    assert!(html.contains("name=\"subscription\" value=\"NOVA PBS\""));
    assert!(html.contains("Inherited input settings"));
    assert!(html.contains(">0 archived</span>"));
    assert_eq!(
        std::fs::read(&settings.subscriptions).unwrap(),
        example.as_bytes()
    );

    script(&settings.executable, "cat \"$4\"");
    let response = submit_run(
        &app,
        &token(&app).await,
        "mode=dry_run&scope=selected&subscription=NOVA+PBS",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let result = wait_for(&app, location, "Exited successfully").await;
    assert!(result.contains("NOVA PBS:"));
    assert!(!result.contains("National Geographic:"));

    for (kind, name, text) in [
        ("input", "720p", "ytdl_options:\n  format_sort: [res:720]"),
        ("output", "Keep two", "output_options:\n  keep_max_files: 2"),
    ] {
        let token = token(&app).await;
        let response = submit_fields(
            &app,
            "/settings",
            &[
                ("token", &token),
                ("kind", kind),
                ("name", name),
                ("settings", text),
            ],
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::SEE_OTHER,
            "{}",
            body(response).await
        );
    }
    let csrf = token(&app).await;
    let response = submit_fields(
        &app,
        "/subscriptions/assign",
        &[
            ("token", &csrf),
            ("subscription", "NOVA PBS"),
            ("input", "720p"),
            ("output", "Keep two"),
            ("view", "category:Documentaries"),
        ],
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    assert_eq!(
        response.headers()[header::LOCATION],
        "/?view=category%3ADocumentaries&details=NOVA+PBS"
    );
    let response = submit_fields(
        &app,
        "/settings/delete",
        &[("token", &csrf), ("kind", "input"), ("name", "720p")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = submit_fields(
        &app,
        "/settings",
        &[
            ("token", &csrf),
            ("kind", "input"),
            ("previous", "720p"),
            ("name", "Compact"),
            ("settings", "ytdl_options:\n  format_sort: [res:720]"),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let details = body(get(&app, "/?details=NOVA+PBS").await).await;
    assert!(details.contains("<option value=\"Compact\" selected>Compact</option>"));
    assert!(details.contains("aria-expanded=\"true\"\n            aria-label=\"Edit NOVA PBS\""));
    let response = submit_run(
        &app,
        &csrf,
        "mode=dry_run&scope=selected&subscription=NOVA+PBS",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::SEE_OTHER,
        "{}",
        body(response).await
    );
    let location = response.headers()[header::LOCATION].to_str().unwrap();
    let result = wait_for(&app, location, "Exited successfully").await;
    assert!(result.contains("keep_max_files: 2"));
    assert!(result.contains("res:720"));
    assert!(result.contains("NOVA PBS:"));
    assert!(!result.contains("National Geographic:"));
    assert_eq!(
        std::fs::read(&settings.subscriptions).unwrap(),
        example.as_bytes()
    );

    std::fs::write(&settings.subscriptions, "{}\n").unwrap();
    let subscriptions = body(get(&app, "/").await).await;
    assert!(subscriptions.contains("Assignments for removed subscriptions"));
    let response = submit_fields(
        &app,
        "/subscriptions/assign",
        &[
            ("token", &csrf),
            ("subscription", "NOVA PBS"),
            ("input", ""),
            ("output", ""),
        ],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let response = submit_fields(
        &app,
        "/settings/delete",
        &[("token", &csrf), ("kind", "input"), ("name", "Compact")],
    )
    .await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);

    let mut invalid = example.into_bytes();
    invalid.extend_from_slice(b"\nUnexpected entry: true\n");
    std::fs::write(&settings.subscriptions, &invalid).unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(
        html.contains("Subscription or config validation error"),
        "{html}"
    );
    assert!(!html.contains("Global settings"));
    let settings_page = body(get(&app, "/settings").await).await;
    assert!(settings_page.contains("Global subscription presets"));
    assert_eq!(std::fs::read(&settings.subscriptions).unwrap(), invalid);

    std::fs::write(&settings.subscriptions, "broken: [\n").unwrap();
    let html = body(get(&app, "/").await).await;
    assert!(html.contains("YAML parse or document error"), "{html}");
}

async fn submit_fields(app: &Router, path: &str, fields: &[(&str, &str)]) -> Response {
    app.clone()
        .oneshot(
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(serde_urlencoded::to_string(fields).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}
