use super::*;

const RECOVERY_SECONDS: i64 = 15 * 60;

pub(super) fn initialize(database: &mut Connection) -> rusqlite::Result<()> {
    let transaction =
        database.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS password_recovery (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            digest BLOB NOT NULL,
            expires INTEGER NOT NULL
        );
        DROP TABLE IF EXISTS recovery_links;
        DROP TABLE IF EXISTS verified_recovery;
    ",
    )?;
    let legacy_email: bool = transaction.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('admin') WHERE name = 'recovery_email')",
        [],
        |row| row.get(0),
    )?;
    if legacy_email {
        transaction.execute("ALTER TABLE admin DROP COLUMN recovery_email", [])?;
    }
    transaction.commit()
}

/// Issue a recovery code for the local operator. Only its digest is stored.
pub fn create_recovery_code(directory: &Path) -> io::Result<String> {
    let auth = Auth::open(directory)?;
    let code = random_token();
    let inserted = auth
        .database()
        .execute(
            "INSERT OR REPLACE INTO password_recovery (id, digest, expires)
         SELECT id, ?, ? FROM admin WHERE id = 1",
            params![&digest(&code)[..], now() + RECOVERY_SECONDS],
        )
        .map_err(io::Error::other)?;
    if inserted != 1 {
        return Err(io::Error::other(
            "Create an admin account in the browser first.",
        ));
    }
    Ok(code)
}

#[derive(Template)]
#[template(path = "password_recovery.html")]
struct RecoveryPage<'a> {
    token: &'a str,
    error: &'a str,
    complete: bool,
}

pub(super) async fn page(State(auth): State<Auth>) -> Response {
    form_page(&auth, StatusCode::OK, "")
}

fn form_page(auth: &Auth, status: StatusCode, error: &str) -> Response {
    let token = random_token();
    let mut response = (
        status,
        render(RecoveryPage {
            token: &token,
            error,
            complete: false,
        }),
    )
        .into_response();
    response
        .headers_mut()
        .append(header::SET_COOKIE, auth.cookie(false, &token, FORM_SECONDS));
    response
}

#[derive(Deserialize)]
pub(super) struct ResetForm {
    token: String,
    code: String,
    password: String,
    confirmation: String,
}

pub(super) async fn reset(
    State(auth): State<Auth>,
    headers: HeaderMap,
    Form(form): Form<ResetForm>,
) -> Response {
    if !valid_form(&auth, &headers, &form.token) {
        return StatusCode::FORBIDDEN.into_response();
    }
    if form.password != form.confirmation || !valid_password(&form.password) {
        return form_page(
            &auth,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a matching password of at least 12 characters and at most 1024 bytes.",
        );
    }
    let code = form.code.trim();
    let check = digest(code);
    let common_error = "This code is invalid, expired, or already used.";
    let valid = valid_token(code)
        && match auth.database().query_row(
            "SELECT EXISTS(SELECT 1 FROM password_recovery WHERE digest = ? AND expires > ?)",
            params![&check[..], now()],
            |row| row.get::<_, bool>(0),
        ) {
            Ok(valid) => valid,
            Err(error) => return internal(error),
        };
    if !valid {
        return form_page(&auth, StatusCode::UNPROCESSABLE_ENTITY, common_error);
    }
    let worker = auth.clone();
    let result = tokio::task::spawn_blocking(move || {
        let hash = hash_password(&form.password)?;
        apply_reset(&worker, &check, &hash).map_err(io::Error::other)
    })
    .await;
    match result {
        Ok(Ok(true)) => {
            let mut response = render(RecoveryPage {
                token: "",
                error: "",
                complete: true,
            });
            response
                .headers_mut()
                .append(header::SET_COOKIE, auth.cookie(true, "", 0));
            response
                .headers_mut()
                .append(header::SET_COOKIE, auth.cookie(false, "", 0));
            response
        }
        Ok(Ok(false)) => form_page(&auth, StatusCode::UNPROCESSABLE_ENTITY, common_error),
        Ok(Err(error)) => internal(error),
        Err(error) => internal(error),
    }
}

fn apply_reset(auth: &Auth, digest: &[u8; 32], hash: &str) -> rusqlite::Result<bool> {
    let mut database = auth.database();
    let transaction =
        database.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let consumed = transaction.execute(
        "DELETE FROM password_recovery WHERE digest = ? AND expires > ?",
        params![&digest[..], now()],
    )?;
    if consumed != 1 {
        return Ok(false);
    }
    if transaction.execute("UPDATE admin SET password_hash = ? WHERE id = 1", [hash])? != 1 {
        return Ok(false);
    }
    transaction.execute("DELETE FROM sessions", [])?;
    transaction.commit()?;
    Ok(true)
}
