pub mod app;
mod artwork;
pub mod auth;
mod catalog;
mod episode_numbers;
mod media_files;
mod media_workflow;
mod profiles;
mod publications;
mod runs;
mod schedules;
mod secret_store;
mod subscriptions;
mod youtube_key;

use std::{env, io, net::SocketAddr, path::PathBuf};

#[derive(Clone)]
pub struct Settings {
    pub work_dir: PathBuf,
    pub subscriptions: PathBuf,
    pub config: Option<PathBuf>,
    pub history_dir: PathBuf,
    pub secret_key_file: Option<PathBuf>,
    pub executable: PathBuf,
    pub python: PathBuf,
    pub subscription_writes: bool,
}

impl Settings {
    pub fn from_env() -> io::Result<Self> {
        let work_dir = env::current_dir()?.join(path_env("YTDL_WEB_WORK_DIR", "."));
        Ok(Self {
            subscriptions: work_dir.join(path_env("YTDL_WEB_SUBSCRIPTIONS", "subscriptions.yaml")),
            config: env::var_os("YTDL_WEB_CONFIG")
                .filter(|value| !value.is_empty())
                .map(|value| work_dir.join(value)),
            history_dir: work_dir.join(path_env("YTDL_WEB_HISTORY_DIR", ".history")),
            secret_key_file: env::var_os("YTDL_WEB_SECRETS_KEY_FILE")
                .filter(|value| !value.is_empty())
                .map(|value| work_dir.join(value)),
            executable: command_path("YTDL_WEB_EXECUTABLE", "ytdl-sub")?,
            python: command_path("YTDL_WEB_PYTHON", "python3")?,
            subscription_writes: env::var("YTDL_WEB_ALLOW_SUBSCRIPTION_WRITES").as_deref()
                == Ok("1"),
            work_dir,
        })
    }
}

fn path_env(key: &str, default: &str) -> PathBuf {
    env::var_os(key).map_or_else(|| default.into(), Into::into)
}

fn command_path(key: &str, default: &str) -> io::Result<PathBuf> {
    let path = path_env(key, default);
    if path.is_relative()
        && path
            .parent()
            .is_some_and(|parent| !parent.as_os_str().is_empty())
    {
        return Ok(env::current_dir()?.join(path));
    }
    Ok(path)
}

pub fn bind_address() -> Result<SocketAddr, std::net::AddrParseError> {
    env::var("YTDL_WEB_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8080".into())
        .parse()
}
