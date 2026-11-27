use ytdl_sub_web::{Settings, app, bind_address};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = app::router(Settings::from_env()?).await?;
    let listener = tokio::net::TcpListener::bind(bind_address()?).await?;
    eprintln!("Listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
