#[path = "recovery.rs"]
mod recovery;

use std::{
    fs, io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier, password_hash::SaltString};
use askama::Template;
use axum::{
    Extension, Form, Router,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::get,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

const SESSION_SECONDS: i64 = 12 * 60 * 60;
const FORM_SECONDS: i64 = 15 * 60;

#[derive(Clone)]
pub(crate) struct Auth {
    database: Arc<Mutex<Connection>>,
    attempts: Arc<Mutex<(Instant, u8)>>,
    secure: bool,
}

#[derive(Clone, Copy)]
pub(crate) struct Session {
    pub csrf: Uuid,
    digest: [u8; 32],
}

impl Auth {
    pub fn open(directory: &Path) -> io::Result<Self> {
        let path = directory.join("auth.sqlite3");
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        let mut database = Connection::open(path).map_err(io::Error::other)?;
        database
            .execute_batch(
                "
            CREATE TABLE IF NOT EXISTS admin (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                username TEXT NOT NULL,
                password_hash TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sessions (
                digest BLOB PRIMARY KEY,
                csrf TEXT NOT NULL,
                expires INTEGER NOT NULL
            );
        ",
            )
            .map_err(io::Error::other)?;
        recovery::initialize(&mut database).map_err(io::Error::other)?;
        let secure = std::env::var("YTDL_WEB_INSECURE_HTTP").as_deref() != Ok("1");
        Ok(Self {
            database: Arc::new(Mutex::new(database)),
            attempts: Arc::new(Mutex::new((Instant::now(), 0))),
            secure,
        })
    }

    fn database(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.database.lock().expect("auth database mutex")
    }

    fn initialized(&self) -> rusqlite::Result<bool> {
        self.database()
            .query_row("SELECT EXISTS(SELECT 1 FROM admin)", [], |row| row.get(0))
    }

    fn allow_attempt(&self) -> bool {
        let mut attempts = self.attempts.lock().expect("auth rate limit mutex");
        if attempts.0.elapsed() >= Duration::from_secs(60) {
            *attempts = (Instant::now(), 0);
        }
        if attempts.1 >= 8 {
            return false;
        }
        attempts.1 += 1;
        true
    }

    fn cookie_name(&self, session: bool) -> &'static str {
        match (self.secure, session) {
            (true, true) => "__Host-ytdl-session",
            (true, false) => "__Host-ytdl-form",
            (false, true) => "ytdl-session",
            (false, false) => "ytdl-form",
        }
    }

    fn cookie(&self, session: bool, value: &str, age: i64) -> HeaderValue {
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!(
            "{}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={age}{secure}",
            self.cookie_name(session)
        ))
        .expect("auth cookie contains only generated characters")
    }

    fn session(&self, headers: &HeaderMap) -> rusqlite::Result<Option<Session>> {
        let Some(cookie) =
            cookie_value(headers, self.cookie_name(true)).filter(|value| valid_token(value))
        else {
            return Ok(None);
        };
        let digest = digest(cookie);
        let csrf: Option<String> = self
            .database()
            .query_row(
                "SELECT csrf FROM sessions WHERE digest = ? AND expires > ?",
                params![&digest[..], now()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(csrf
            .and_then(|csrf| Uuid::parse_str(&csrf).ok())
            .map(|csrf| Session { csrf, digest }))
    }

    fn issue_if_current(&self, expected: &str) -> rusqlite::Result<Response> {
        let token = random_token();
        let digest = digest(&token);
        let mut database = self.database();
        let transaction =
            database.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: String =
            transaction.query_row("SELECT password_hash FROM admin", [], |row| row.get(0))?;
        if current != expected {
            return Ok(StatusCode::UNAUTHORIZED.into_response());
        }
        transaction.execute("DELETE FROM sessions WHERE expires <= ?", [now()])?;
        transaction.execute(
            "INSERT INTO sessions (digest, csrf, expires) VALUES (?, ?, ?)",
            params![
                &digest[..],
                Uuid::new_v4().to_string(),
                now() + SESSION_SECONDS
            ],
        )?;
        transaction.commit()?;
        let mut response = Redirect::to("/").into_response();
        response.headers_mut().append(
            header::SET_COOKIE,
            self.cookie(true, &token, SESSION_SECONDS),
        );
        response
            .headers_mut()
            .append(header::SET_COOKIE, self.cookie(false, "", 0));
        Ok(response)
    }

    pub fn protect(&self, router: Router) -> Router {
        router
            .route(
                "/logout",
                axum::routing::post(logout).with_state(self.clone()),
            )
            .route_layer(middleware::from_fn_with_state(
                self.clone(),
                require_session,
            ))
            .merge(
                Router::new()
                    .route("/setup", get(setup_page).post(setup))
                    .route("/login", get(login_page).post(login))
                    .route(
                        "/password-recovery",
                        get(recovery::page).post(recovery::reset),
                    )
                    .layer(middleware::from_fn(no_cache))
                    .with_state(self.clone()),
            )
    }
}

async fn require_session(State(auth): State<Auth>, mut request: Request, next: Next) -> Response {
    match auth.session(request.headers()) {
        Ok(Some(session)) => {
            request.extensions_mut().insert(session);
            private(next.run(request).await)
        }
        Ok(None) => match auth.initialized() {
            Ok(initialized) => {
                private(Redirect::to(if initialized { "/login" } else { "/setup" }).into_response())
            }
            Err(error) => internal(error),
        },
        Err(error) => internal(error),
    }
}

async fn no_cache(request: Request, next: Next) -> Response {
    private(next.run(request).await)
}

fn private(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

#[derive(Template)]
#[template(path = "auth.html")]
struct AuthPage<'a> {
    setup: bool,
    token: &'a str,
    error: &'a str,
}

async fn setup_page(State(auth): State<Auth>) -> Response {
    auth_page(&auth, true)
}

async fn login_page(State(auth): State<Auth>) -> Response {
    auth_page(&auth, false)
}

fn auth_page(auth: &Auth, setup: bool) -> Response {
    match auth.initialized() {
        Ok(initialized) if initialized == setup => {
            Redirect::to(if initialized { "/login" } else { "/setup" }).into_response()
        }
        Ok(_) => form_page(auth, setup, StatusCode::OK, ""),
        Err(error) => internal(error),
    }
}

fn form_page(auth: &Auth, setup: bool, status: StatusCode, error: &str) -> Response {
    let token = random_token();
    let mut response = (
        status,
        render(AuthPage {
            setup,
            token: &token,
            error,
        }),
    )
        .into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, auth.cookie(false, &token, FORM_SECONDS));
    response
}

#[derive(Deserialize)]
struct Credentials {
    token: String,
    username: String,
    password: String,
    #[serde(default)]
    confirmation: String,
}

async fn setup(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Form(form): Form<Credentials>,
) -> Response {
    match auth.initialized() {
        Ok(true) => return Redirect::to("/login").into_response(),
        Ok(false) => {}
        Err(error) => return internal(error),
    }
    if !valid_form(&auth, &headers, &form.token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let username = form.username.trim();
    if username.is_empty() || username.len() > 128 || username.chars().any(char::is_control) {
        return form_page(
            &auth,
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Enter a valid username.",
        );
    }
    if form.password != form.confirmation || !valid_password(&form.password) {
        return form_page(
            &auth,
            true,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a matching password of at least 12 characters and at most 1024 bytes.",
        );
    }
    if !auth.allow_attempt() {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let password = form.password;
    let hashed = match tokio::task::spawn_blocking(move || hash_password(&password)).await {
        Ok(Ok(hashed)) => hashed,
        Ok(Err(error)) => return internal(error),
        Err(error) => return internal(error),
    };
    let result = auth.database().execute(
        "INSERT OR IGNORE INTO admin (id, username, password_hash) VALUES (1, ?, ?)",
        params![username, &hashed],
    );
    match result {
        Ok(1) => auth.issue_if_current(&hashed).unwrap_or_else(internal),
        Ok(_) => Redirect::to("/login").into_response(),
        Err(error) => internal(error),
    }
}

async fn login(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Form(form): Form<Credentials>,
) -> Response {
    if !valid_form(&auth, &headers, &form.token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !auth.allow_attempt() {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let admin: rusqlite::Result<Option<(String, String)>> = auth
        .database()
        .query_row("SELECT username, password_hash FROM admin", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional();
    let (username, stored) = match admin {
        Ok(Some(admin)) => admin,
        Ok(None) => return Redirect::to("/setup").into_response(),
        Err(error) => return internal(error),
    };
    let matches = form.username.trim() == username;
    let password = form.password;
    let verification = stored.clone();
    let result = tokio::task::spawn_blocking(move || {
        password.len() <= 1024
            && PasswordHash::new(&verification).is_ok_and(|hash| {
                Argon2::default()
                    .verify_password(password.as_bytes(), &hash)
                    .is_ok()
            })
    })
    .await;
    match result {
        Ok(true) if matches => {
            // A password reset that completed during verification must invalidate this login.
            auth.issue_if_current(&stored).unwrap_or_else(internal)
        }
        Ok(_) => form_page(
            &auth,
            false,
            StatusCode::UNAUTHORIZED,
            "Incorrect username or password.",
        ),
        Err(error) => internal(error),
    }
}

#[derive(Deserialize)]
struct LogoutForm {
    token: Uuid,
}

async fn logout(
    State(auth): State<Auth>,
    Extension(session): Extension<Session>,
    Form(form): Form<LogoutForm>,
) -> Response {
    if form.token != session.csrf {
        return StatusCode::FORBIDDEN.into_response();
    }
    if let Err(error) = auth.database().execute(
        "DELETE FROM sessions WHERE digest = ?",
        [&session.digest[..]],
    ) {
        return internal(error);
    }
    let mut response = Redirect::to("/login").into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, auth.cookie(true, "", 0));
    response
}

fn render(template: impl Template) -> Response {
    match template.render() {
        Ok(html) => Html(html).into_response(),
        Err(error) => internal(error),
    }
}

fn internal(error: impl std::fmt::Display) -> Response {
    eprintln!("Authentication error: {error}");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn valid_form(auth: &Auth, headers: &HeaderMap, token: &str) -> bool {
    valid_token(token) && cookie_value(headers, auth.cookie_name(false)) == Some(token)
}

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .find_map(|cookie| {
            let (key, value) = cookie.trim().split_once('=')?;
            (key == name).then_some(value)
        })
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}
fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}
fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
fn valid_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|byte| byte.is_ascii_hexdigit())
}
fn valid_password(password: &str) -> bool {
    password.len() <= 1024 && password.chars().count() >= 12
}

fn hash_password(password: &str) -> io::Result<String> {
    let salt = SaltString::encode_b64(Uuid::new_v4().as_bytes())
        .map_err(|error| io::Error::other(error.to_string()))?;
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| io::Error::other(error.to_string()))
}

pub use recovery::create_recovery_code;

/// Reset the admin password using input from the local container operator.
pub fn reset_password(directory: &Path, password: &str) -> io::Result<()> {
    if !valid_password(password) {
        return Err(io::Error::other(
            "Use at least 12 characters and at most 1024 bytes.",
        ));
    }
    let auth = Auth::open(directory)?;
    let hash = hash_password(password)?;
    let mut database = auth.database();
    let transaction = database.transaction().map_err(io::Error::other)?;
    let count = transaction
        .execute("UPDATE admin SET password_hash = ? WHERE id = 1", [hash])
        .map_err(io::Error::other)?;
    if count != 1 {
        return Err(io::Error::other(
            "Create an admin account in the browser first.",
        ));
    }
    transaction
        .execute("DELETE FROM sessions", [])
        .map_err(io::Error::other)?;
    transaction
        .execute("DELETE FROM password_recovery", [])
        .map_err(io::Error::other)?;
    transaction.commit().map_err(io::Error::other)
}
