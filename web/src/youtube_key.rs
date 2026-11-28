use std::{env, io, path::Path};

use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

pub(crate) const ENV_NAME: &str = "YTDL_WEB_YOUTUBE_API_KEY";
const FILE_NAME: &str = ".youtube-api-key";

pub(crate) struct YoutubeKey {
    pub value: String,
    pub saved: bool,
}

pub(crate) async fn load(directory: &Path) -> io::Result<Option<YoutubeKey>> {
    match fs::read_to_string(directory.join(FILE_NAME)).await {
        Ok(value) => Ok(Some(YoutubeKey {
            value: value.trim().to_owned(),
            saved: true,
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(env::var(ENV_NAME).ok().and_then(|value| {
                let key = value.trim();
                (!key.is_empty()).then(|| YoutubeKey {
                    value: key.to_owned(),
                    saved: false,
                })
            }))
        }
        Err(error) => Err(error),
    }
}

pub(crate) async fn save(directory: &Path, value: &str) -> io::Result<()> {
    let pending = directory.join(format!("{FILE_NAME}.{}", Uuid::new_v4()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&pending).await?;
    let result = async {
        file.write_all(value.as_bytes()).await?;
        file.sync_all().await?;
        drop(file);
        fs::rename(&pending, directory.join(FILE_NAME)).await
    }
    .await;
    if result.is_err()
        && let Err(error) = fs::remove_file(&pending).await
    {
        eprintln!("Unable to remove temporary YouTube API key file: {error}");
    }
    result
}

pub(crate) async fn clear(directory: &Path) -> io::Result<()> {
    match fs::remove_file(directory.join(FILE_NAME)).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}
