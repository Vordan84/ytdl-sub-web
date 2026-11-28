use std::{collections::BTreeMap, path::PathBuf};

use axum::{
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::{fs, io::AsyncReadExt};
use uuid::Uuid;

#[derive(Clone, Deserialize, Eq, PartialEq)]
pub(crate) struct Artwork {
    directory: PathBuf,
    path: PathBuf,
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
