use std::io::{self, BufRead, IsTerminal};

use ytdl_sub_web::{Settings, app, bind_address};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let settings = Settings::from_env()?;
    let command = std::env::args().nth(1);
    if command.as_deref() == Some("create-recovery-code") {
        println!(
            "{}",
            ytdl_sub_web::auth::create_recovery_code(&settings.history_dir)?
        );
        return Ok(());
    }
    if command.as_deref() == Some("reset-admin-password") {
        let stdin = io::stdin();
        if stdin.is_terminal() {
            return Err(io::Error::other("Supply the new password over standard input.").into());
        }
        let mut password = String::new();
        stdin.lock().read_line(&mut password)?;
        ytdl_sub_web::auth::reset_password(
            &settings.history_dir,
            password.trim_end_matches(['\r', '\n']),
        )?;
        eprintln!("Admin password reset and existing sessions revoked.");
        return Ok(());
    }
    let app = app::router(settings).await?;
    let listener = tokio::net::TcpListener::bind(bind_address()?).await?;
    eprintln!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
