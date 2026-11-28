use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    time::Duration,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

pub(crate) struct Lookup {
    pub series: String,
    pub playlist: Option<String>,
    pub key: String,
}

impl Lookup {
    pub fn fetch(self) -> io::Result<Value> {
        let invalid =
            || io::Error::other("The YouTube Data API did not return usable publication metadata.");
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| invalid())?;
        let mut key = reqwest::header::HeaderValue::from_str(&self.key).map_err(|_| invalid())?;
        key.set_sensitive(true);
        fetch(&self.series, self.playlist.as_deref(), |resource, query| {
            let response = client
                .get(format!("https://www.googleapis.com/youtube/v3/{resource}"))
                .query(query)
                .header("X-Goog-Api-Key", key.clone())
                .send()
                .map_err(|_| invalid())?;
            if !response.status().is_success() {
                return Err(io::Error::other(format!(
                    "YouTube Data API request failed (HTTP {}). Check the API key, quota, and source visibility.",
                    response.status().as_u16()
                )));
            }
            response.json().map_err(|_| invalid())
        })
    }
}

fn fetch(
    series: &str,
    playlist: Option<&str>,
    mut request: impl FnMut(&str, &[(&str, &str)]) -> io::Result<Value>,
) -> io::Result<Value> {
    let channel_uploads = playlist.is_none_or(str::is_empty);
    let uploads;
    let playlist = if channel_uploads {
        let response = request(
            "channels",
            &[
                ("part", "contentDetails"),
                ("id", series),
                ("fields", "items(contentDetails/relatedPlaylists/uploads)"),
            ],
        )?;
        uploads = response["items"]
            .as_array()
            .filter(|items| items.len() == 1)
            .and_then(|items| items[0]["contentDetails"]["relatedPlaylists"]["uploads"].as_str())
            .ok_or_else(|| {
                io::Error::other(format!(
                    "YouTube did not return an uploads playlist for {series}."
                ))
            })?
            .to_owned();
        &uploads
    } else {
        playlist.unwrap_or_default()
    };

    let mut entries = BTreeMap::new();
    let mut owners = BTreeSet::new();
    let mut tokens = BTreeSet::new();
    let mut token = String::new();
    loop {
        let mut query = vec![
            ("part", "contentDetails,snippet"),
            ("playlistId", playlist),
            ("maxResults", "50"),
            (
                "fields",
                "nextPageToken,items(contentDetails(videoId,videoPublishedAt),snippet(title,videoOwnerChannelId))",
            ),
        ];
        if !token.is_empty() {
            query.push(("pageToken", &token));
        }
        let page = request("playlistItems", &query)?;
        for item in page["items"].as_array().into_iter().flatten() {
            let details = &item["contentDetails"];
            let Some(id) = details["videoId"].as_str().filter(|id| valid_id(id, 11)) else {
                continue;
            };
            let Some(published) = details["videoPublishedAt"]
                .as_str()
                .filter(|date| !date.is_empty())
            else {
                continue;
            };
            let published = DateTime::parse_from_rfc3339(published)
                .map_err(|_| {
                    io::Error::other(format!("Invalid YouTube publication date for {id}."))
                })?
                .with_timezone(&Utc);
            let format = if published.timestamp_subsec_micros() == 0 {
                SecondsFormat::Secs
            } else {
                SecondsFormat::Micros
            };
            let snippet = &item["snippet"];
            let title = snippet["title"]
                .as_str()
                .filter(|title| !title.is_empty())
                .unwrap_or(id);
            entries.insert(
                id.to_owned(),
                (published.to_rfc3339_opts(format, false), title.to_owned()),
            );
            let owner = if channel_uploads {
                series
            } else {
                snippet["videoOwnerChannelId"].as_str().unwrap_or_default()
            };
            if valid_id(owner, 24) && owner.starts_with("UC") {
                owners.insert(owner.to_owned());
            }
        }
        let Some(next) = page["nextPageToken"]
            .as_str()
            .filter(|next| !next.is_empty())
        else {
            return Ok(json!({"videos": entries, "owners": owners}));
        };
        if !tokens.insert(next.to_owned()) {
            return Err(io::Error::other(
                "The YouTube Data API repeated a playlist page.",
            ));
        }
        token = next.to_owned();
    }
}

fn valid_id(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paginates_the_uploads_playlist_and_skips_unpublished_items() {
        let series = "UC0123456789012345678901";
        let mut requests = 0;
        let result = fetch(series, None, |resource, query| {
            requests += 1;
            Ok(match requests {
                1 => {
                    assert_eq!(resource, "channels");
                    assert!(query.contains(&("id", series)));
                    json!({"items": [{"contentDetails": {"relatedPlaylists": {"uploads": "test-list"}}}]})
                }
                2 => {
                    assert!(query.contains(&("maxResults", "50")));
                    assert!(query.contains(&("playlistId", "test-list")));
                    json!({"nextPageToken": "next", "items": [
                        {"contentDetails": {"videoId": "video000001", "videoPublishedAt": "2026-12-02T12:00:00+01:00"}}
                    ]})
                }
                3 => {
                    assert!(query.contains(&("pageToken", "next")));
                    json!({"items": [
                        {"contentDetails": {"videoId": "video000002", "videoPublishedAt": "2026-12-02T12:00:00Z"}},
                        {"contentDetails": {"videoId": "removed0001"}}
                    ]})
                }
                _ => panic!("unexpected page"),
            })
        }).unwrap();
        assert_eq!(result["owners"], json!([series]));
        assert_eq!(
            result["videos"]["video000001"][0],
            "2026-12-02T11:00:00+00:00"
        );
        assert_eq!(
            result["videos"]["video000002"][0],
            "2026-12-02T12:00:00+00:00"
        );
        assert!(result["videos"].get("removed0001").is_none());
    }
}
