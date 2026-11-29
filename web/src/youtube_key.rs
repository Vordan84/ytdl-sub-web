use std::{env, fs, io};

use crate::{
    Settings,
    secret_store::{DATABASE, SecretStore},
};

pub(crate) const ENV_NAME: &str = "YTDL_WEB_YOUTUBE_API_KEY";
const LEGACY_FILE: &str = ".youtube-api-key";
const SECRET_NAME: &str = "youtube-data-api-key";

pub(crate) struct YoutubeKey {
    pub value: String,
    pub saved: bool,
}

pub(crate) async fn initialize(settings: &Settings) -> io::Result<()> {
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        let legacy_path = settings.history_dir.join(LEGACY_FILE);
        let Some(key_file) = &settings.secret_key_file else {
            if settings.history_dir.join(DATABASE).try_exists()? {
                return Err(missing_key());
            }
            if legacy_path.try_exists()? {
                eprintln!(
                    "Provide YTDL_WEB_SECRETS_KEY_FILE to migrate the saved YouTube API key."
                );
            }
            return Ok(());
        };
        let store = SecretStore::open(&settings.history_dir, key_file)?;
        let metadata = match fs::symlink_metadata(&legacy_path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        if !metadata.is_file() {
            return Err(io::Error::other(
                "The legacy API key must be a regular file",
            ));
        }
        let original = match fs::read_to_string(&legacy_path) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let value = original.trim();
        if !value.is_empty() {
            store.save_if_absent(SECRET_NAME, value)?;
            if store.load(SECRET_NAME)?.as_deref() != Some(value) {
                return Err(io::Error::other(
                    "The legacy API key differs from the encrypted copy. Both were kept.",
                ));
            }
        }
        match fs::read_to_string(&legacy_path) {
            Ok(current) if current == original => {}
            Ok(_) => {
                return Err(io::Error::other(
                    "The legacy API key changed during migration",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        match fs::remove_file(&legacy_path) {
            Ok(()) => fs::File::open(&settings.history_dir)?.sync_all(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    })
    .await?
}

fn store(settings: &Settings) -> io::Result<Option<SecretStore>> {
    match &settings.secret_key_file {
        Some(path) => SecretStore::attach(&settings.history_dir, path).map(Some),
        None if settings.history_dir.join(DATABASE).try_exists()? => Err(missing_key()),
        None => Ok(None),
    }
}

pub(crate) async fn load(settings: &Settings) -> io::Result<Option<YoutubeKey>> {
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        if let Some(store) = store(&settings)?
            && let Some(value) = store.load(SECRET_NAME)?
        {
            return Ok(Some(YoutubeKey { value, saved: true }));
        }
        Ok(env::var(ENV_NAME).ok().and_then(|value| {
            let key = value.trim();
            (!key.is_empty()).then(|| YoutubeKey {
                value: key.to_owned(),
                saved: false,
            })
        }))
    })
    .await?
}

pub(crate) async fn save(settings: &Settings, value: &str) -> io::Result<()> {
    let settings = settings.clone();
    let value = value.to_owned();
    tokio::task::spawn_blocking(move || {
        store(&settings)?
            .ok_or_else(missing_key)?
            .save(SECRET_NAME, &value)
    })
    .await?
}

pub(crate) async fn clear(settings: &Settings) -> io::Result<()> {
    let settings = settings.clone();
    tokio::task::spawn_blocking(move || {
        store(&settings)?
            .ok_or_else(missing_key)?
            .clear(SECRET_NAME)
    })
    .await?
}

fn missing_key() -> io::Error {
    io::Error::other("Configure YTDL_WEB_SECRETS_KEY_FILE to unlock the encrypted secret store")
}
