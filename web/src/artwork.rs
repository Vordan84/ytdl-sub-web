use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

use axum::{
    http::{StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::{fs, io::AsyncReadExt};
use uuid::Uuid;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Artwork {
    directory: PathBuf,
    path: PathBuf,
}

#[derive(Clone, Deserialize)]
pub(crate) struct Poster {
    template: PathBuf,
    files: Vec<Vec<PathBuf>>,
}

fn safe_relative(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

impl Poster {
    pub fn find(
        &self,
        work_dir: &Path,
        output: &str,
        name: &str,
        sources: &[String],
    ) -> Option<Artwork> {
        if !sources.iter().any(|source| {
            source
                .parse::<Uri>()
                .ok()
                .and_then(|uri| uri.host().map(str::to_ascii_lowercase))
                .is_some_and(|host| {
                    matches!(
                        host.as_str(),
                        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be"
                    )
                })
        }) || !safe_relative(&self.template)
        {
            return None;
        }
        let filename = self.template.file_name()?.to_str()?;
        if filename.contains('{') {
            return None;
        }
        let directory = work_dir.join(output).canonicalize().ok()?;
        let existing = |relative: &Path| {
            let path = directory.join(relative).canonicalize().ok()?;
            (path.starts_with(&directory) && path.is_file()).then(|| Artwork {
                directory: directory.clone(),
                path,
            })
        };
        if !self.template.to_string_lossy().contains('{') {
            return existing(&self.template);
        }

        let depth = self.template.components().count() - 1;
        let mut seen = BTreeSet::new();
        for file in self
            .files
            .iter()
            .flatten()
            .filter(|file| safe_relative(file))
        {
            let mut parts = file.components();
            let parent: PathBuf = parts.by_ref().take(depth).collect();
            if parts.next().is_some()
                && seen.insert(parent.clone())
                && let Some(artwork) = existing(&parent.join(filename))
            {
                return Some(artwork);
            }
        }

        // Retention can empty the archive while leaving the saved channel poster.
        let template_dir = self.template.parent()?.to_str()?;
        let (channel, channel_id) = template_dir.split_once("} [{")?;
        if depth != 1
            || channel.strip_prefix('{')?.trim() != "channel"
            || channel_id.strip_suffix("}]")?.trim() != "channel_id"
        {
            return None;
        }
        let mut matches = std::fs::read_dir(&directory)
            .ok()?
            .flatten()
            .filter_map(|entry| {
                let folder = entry.file_name();
                let (title, id) = folder.to_str()?.strip_suffix(']')?.rsplit_once(" [")?;
                if title.to_lowercase() != name.to_lowercase()
                    || id.len() != 24
                    || !id.starts_with("UC")
                    || !id
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                {
                    return None;
                }
                existing(&Path::new(&folder).join(filename))
            });
        let artwork = matches.next()?;
        matches.next().is_none().then_some(artwork)
    }
}

impl Artwork {
    pub fn register(
        &self,
        previous: &BTreeMap<Uuid, Self>,
        current: &mut BTreeMap<Uuid, Self>,
    ) -> Uuid {
        let id = previous
            .iter()
            .chain(current.iter())
            .find_map(|(id, image)| (image == self).then_some(*id))
            .unwrap_or_else(Uuid::new_v4);
        current.insert(id, self.clone());
        id
    }

    pub async fn response(self) -> Response {
        match self.read().await {
            Some((mime, bytes)) => (
                [
                    (header::CONTENT_TYPE, mime),
                    (header::CACHE_CONTROL, "private, max-age=300"),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                bytes,
            )
                .into_response(),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn read(self) -> Option<(&'static str, Vec<u8>)> {
        const MAX_BYTES: u64 = 2 * 1024 * 1024;
        let path = fs::canonicalize(&self.path).await.ok()?;
        if !path.starts_with(self.directory) {
            return None;
        }
        let metadata = fs::metadata(&path).await.ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BYTES {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(path)
            .await
            .ok()?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .await
            .ok()?;
        if bytes.len() as u64 > MAX_BYTES {
            return None;
        }
        let mime = match bytes.as_slice() {
            [0xff, 0xd8, 0xff, ..] => "image/jpeg",
            data if data.starts_with(b"\x89PNG\r\n\x1a\n") => "image/png",
            [
                b'R',
                b'I',
                b'F',
                b'F',
                _,
                _,
                _,
                _,
                b'W',
                b'E',
                b'B',
                b'P',
                ..,
            ] => "image/webp",
            _ => return None,
        };
        Some((mime, bytes))
    }
}
