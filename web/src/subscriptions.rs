use std::{process::Stdio, time::Duration};

use tokio::{fs, process::Command, time::timeout};

use crate::Settings;

pub(crate) struct Report {
    pub raw: String,
    pub status: &'static str,
    pub detail: String,
}

pub(crate) async fn inspect(settings: &Settings) -> Report {
    let bytes = match fs::read(&settings.subscriptions).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Report {
                raw: String::new(),
                status: "Read error",
                detail: error.to_string(),
            };
        }
    };
    let raw = match String::from_utf8(bytes) {
        Ok(raw) => raw,
        Err(error) => {
            return Report {
                raw: String::from_utf8_lossy(error.as_bytes()).into_owned(),
                status: "Read error",
                detail: "The file contains invalid UTF-8. Unreadable bytes are shown as �.".into(),
            };
        }
    };

    let mut command = Command::new(&settings.python);
    command
        .arg("-c")
        .arg(include_str!("../scripts/validate_subscriptions.py"))
        .arg(&settings.subscriptions)
        .current_dir(&settings.work_dir)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(config) = &settings.config {
        command.arg(config);
    }

    let (status, detail) = match timeout(Duration::from_secs(15), command.output()).await {
        Ok(Ok(output)) if output.status.success() => ("Valid", String::new()),
        Ok(Ok(output)) => {
            let status = match output.status.code() {
                Some(2) => "YAML parse or document error",
                Some(3) => "Subscription or config validation error",
                _ => "Validator error",
            };
            (
                status,
                String::from_utf8_lossy(&output.stderr).trim().into(),
            )
        }
        Ok(Err(error)) => ("Validator unavailable", error.to_string()),
        Err(_) => (
            "Validator timed out",
            "Validation exceeded 15 seconds.".into(),
        ),
    };

    Report {
        raw,
        status,
        detail,
    }
}
