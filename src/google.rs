use crate::{
    atomic,
    http::{Http, Query, params},
    likes::{Api, Page},
    music::Music,
};
use anyhow::{Context, Result, bail, ensure};
use jiff::{Timestamp, tz::TimeZone};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

const API: &str = "https://www.googleapis.com/youtube/v3";
const TOKEN: &str = "https://oauth2.googleapis.com/token";

pub fn setting(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}
pub fn read(path: &Path) -> Result<Value> {
    serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("invalid JSON in {}", path.display()))
}
/// Credentials for the device-code grant and subsequent background refreshes.
pub fn client_credentials(dir: &Path) -> Result<(String, String)> {
    let path = dir.join("oauth_client.json");
    let file = if path.try_exists()? {
        read(&path)?
    } else {
        Value::Null
    };
    let get = |key: &str, k: &str| {
        setting(key)
            .or_else(|| {
                file[k]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_owned)
            })
            .context("missing OAuth client credentials")
    };
    Ok((
        get("YTM_OAUTH_CLIENT_ID", "client_id")?,
        get("YTM_OAUTH_CLIENT_SECRET", "client_secret")?,
    ))
}

fn reset(now: Timestamp) -> Result<i64> {
    let tz = TimeZone::get("America/Los_Angeles")?;
    Ok(now
        .to_zoned(tz.clone())
        .date()
        .tomorrow()?
        .at(0, 2, 0, 0)
        .to_zoned(tz)?
        .timestamp()
        .as_second())
}
pub fn resume_at(dir: &Path) -> Result<i64> {
    let file = dir.join("youtube_quota.json");
    if !file.try_exists()? {
        return Ok(0);
    }
    let v = read(&file)?;
    let seconds = v["resume_at"].as_f64().context("corrupt quota state")?;
    ensure!(
        seconds.is_finite() && seconds >= 0.0,
        "invalid quota timestamp"
    );
    Ok(seconds as i64)
}

fn quota(body: &Value) -> bool {
    body["error"]["errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|e| {
            matches!(
                e["reason"].as_str(),
                Some("quotaExceeded" | "dailyLimitExceeded")
            )
        })
    })
}

/// Avoid replaying an insert if a connection died after Google accepted
/// the POST but before the new position became visible in playlistItems.
fn reserve_insert(dir: &Path, list: &str, id: &str, now: i64) -> Result<()> {
    let path = dir.join("recent-inserts.json");
    let mut recent: HashMap<String, i64> = if path.try_exists()? {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        HashMap::new()
    };
    recent.retain(|_, t| now.saturating_sub(*t) < 300);
    let key = format!("{list}/{id}");
    ensure!(
        !recent.contains_key(&key),
        "waiting for a previous Main insert to settle"
    );
    recent.insert(key, now);
    atomic(&path, &serde_json::to_vec(&recent)?)
}

pub struct Google {
    pub http: Http,
    dir: PathBuf,
    token: Value,
    pub music: Music,
    dry: bool,
    pub writes: usize,
    pub quota_until: i64,
    api_key: Option<String>,
    heads: HashMap<String, Page>,
}

impl Google {
    pub fn new(dir: &Path, dry: bool) -> Result<Self> {
        let file = dir.join("oauth.json");
        let token = if file.try_exists()? {
            read(&file)?
        } else {
            Value::Null
        };
        let api_key = setting("YT_API_KEY");
        ensure!(
            !token.is_null() || api_key.is_some(),
            "missing OAuth token or API key"
        );
        Ok(Self {
            http: Http::new(dir)?,
            dir: dir.into(),
            token,
            music: Music::new(dir)?,
            dry,
            writes: 0,
            quota_until: resume_at(dir)?,
            api_key,
            heads: HashMap::new(),
        })
    }
    /// A minute probe and its transfer share the same two immutable heads.
    /// No response survives into the next cycle or across a Music write.
    pub fn begin_cycle(&mut self) {
        self.heads.clear();
    }

    fn bearer(&mut self, force: bool) -> Result<String> {
        let now = Timestamp::now().as_second();
        if !force
            && self.token["expires_at"].as_f64().unwrap_or_default() > (now + 60) as f64
            && let Some(s) = self.token["access_token"].as_str()
        {
            return Ok(format!("Bearer {s}"));
        }
        let (client_id, client_secret) = client_credentials(&self.dir)?;
        let form = params(&[
            ("grant_type", "refresh_token"),
            (
                "refresh_token",
                self.token["refresh_token"]
                    .as_str()
                    .context("missing refresh token")?,
            ),
            ("client_id", &client_id),
            ("client_secret", &client_secret),
        ]);
        let (code, body) = self.http.send(Query {
            url: TOKEN,
            label: "OAuth",
            headers: &[("Content-Type", "application/x-www-form-urlencoded")],
            body: Some(&form),
            read_only: false,
        })?;
        ensure!(code == 200, "OAuth refresh failed: HTTP {code}");
        let access = body["access_token"]
            .as_str()
            .context("missing access token")?;
        let ttl = body["expires_in"]
            .as_i64()
            .filter(|v| (60..=86400).contains(v))
            .context("invalid token lifetime")?;
        self.token["access_token"] = json!(access);
        self.token["expires_at"] = json!(now + ttl);
        if body["refresh_token"].is_string() {
            self.token["refresh_token"] = body["refresh_token"].clone();
        }
        if !self.dry {
            atomic(
                &self.dir.join("oauth.json"),
                &serde_json::to_vec(&self.token)?,
            )?;
        }
        Ok(format!("Bearer {access}"))
    }

    fn data(
        &mut self,
        resource: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> Result<Value> {
        ensure!(
            Timestamp::now().as_second() >= self.quota_until,
            "YouTube quota cooldown until {}",
            self.quota_until
        );
        let mut url = format!("{API}/{resource}?{}", params(query));
        if self.token.is_null() {
            ensure!(
                resource == "playlistItems"
                    && body.is_none()
                    && !query
                        .iter()
                        .any(|(k, v)| *k == "playlistId" && matches!(*v, "LM" | "LL")),
                "OAuth is required for likes"
            );
            url.push('&');
            url.push_str(&params(&[(
                "key",
                self.api_key.as_deref().context("missing API key")?,
            )]));
        }
        let payload = body.map(|v| v.to_string());
        ensure!(!self.dry || payload.is_none(), "dry run refused a write");
        let label = query
            .iter()
            .find_map(|&(key, v)| (key == "playlistId" && matches!(v, "LM" | "LL")).then_some(v))
            .unwrap_or(resource);
        for refreshed in [false, true] {
            let bearer;
            let mut headers = vec![("Content-Type", "application/json")];
            if !self.token.is_null() {
                bearer = self.bearer(refreshed)?;
                headers.push(("Authorization", &bearer));
            }
            let (code, v) = self.http.send(Query {
                label,
                url: &url,
                headers: &headers,
                body: payload.as_deref(),
                read_only: payload.is_none(),
            })?;
            if code == 401 && !refreshed && !self.token.is_null() {
                continue;
            }
            if quota(&v) {
                self.quota_until = reset(Timestamp::now())?;
                if !self.dry {
                    atomic(
                        &self.dir.join("youtube_quota.json"),
                        &serde_json::to_vec(&json!({"resume_at":self.quota_until}))?,
                    )?;
                }
                bail!("YouTube quota exceeded until {}", self.quota_until)
            }
            ensure!((200..300).contains(&code), "{label}: HTTP {code}");
            return Ok(v);
        }
        bail!("OAuth unauthorized")
    }
}

fn parse_page(v: &Value) -> Result<Page> {
    let items = v["items"]
        .as_array()
        .context("no playlist items in API response")?;
    let mut ids = Vec::with_capacity(items.len());
    let mut added_at = HashMap::new();
    for item in items {
        let Some(id) = item["contentDetails"]["videoId"].as_str() else {
            continue;
        };
        if let Some(t) = item["snippet"].get("publishedAt") {
            let time = t
                .as_str()
                .context("invalid playlist addition time")?
                .parse::<Timestamp>()
                .context("invalid playlist addition time")?
                .as_second();
            added_at.insert(id.to_owned(), time);
        }
        ids.push(id.to_owned());
    }
    Ok(Page {
        ids,
        added_at,
        next: v["nextPageToken"].as_str().map(str::to_owned),
        total: v["pageInfo"]["totalResults"].as_u64().map(|v| v as usize),
    })
}
impl Api for Google {
    fn page(&mut self, list: &str, token: Option<&str>, size: usize) -> Result<Page> {
        let likes = matches!(list, "LL" | "LM");
        let head = likes && token.is_none() && size == 50;
        if head && let Some(page) = self.heads.get(list) {
            return Ok(page.clone());
        }
        let count = size.to_string();
        let mut query = vec![
            (
                "part",
                if likes {
                    "contentDetails,snippet"
                } else {
                    "contentDetails"
                },
            ),
            ("playlistId", list),
            ("maxResults", &count),
            (
                "fields",
                if likes {
                    "items(contentDetails/videoId,snippet/publishedAt),nextPageToken,pageInfo/totalResults"
                } else {
                    "items(contentDetails/videoId),nextPageToken,pageInfo/totalResults"
                },
            ),
        ];
        if let Some(t) = token {
            query.push(("pageToken", t))
        }
        let page = parse_page(&self.data("playlistItems", &query, None)?)?;
        if head {
            self.heads.insert(list.to_owned(), page.clone());
        }
        Ok(page)
    }
    fn owns(&mut self, list: &str) -> Result<bool> {
        let channels = self.data("channels", &[("part", "id"), ("mine", "true")], None)?;
        let playlists = self.data(
            "playlists",
            &[
                ("part", "snippet"),
                ("id", list),
                ("fields", "items(snippet/channelId)"),
            ],
            None,
        )?;
        let owner = playlists
            .pointer("/items/0/snippet/channelId")
            .and_then(Value::as_str)
            .context("playlist owner not found")?;
        Ok(channels["items"]
            .as_array()
            .is_some_and(|a| a.iter().any(|c| c["id"] == owner)))
    }
    fn insert(&mut self, list: &str, id: &str) -> Result<()> {
        ensure!(
            !matches!(list, "LL" | "LM") && crate::likes::valid_id(id),
            "invalid playlist write"
        );
        ensure!(!self.dry, "dry run refused a write");
        reserve_insert(&self.dir, list, id, Timestamp::now().as_second())?;
        let body = json!({"snippet":{
            "playlistId":list,
            "resourceId":{"kind":"youtube#video","videoId":id}
        }});
        let r = self.data("playlistItems", &[("part", "snippet")], Some(body))?;
        ensure!(
            r["snippet"]["resourceId"]["videoId"] == id,
            "unexpected video after insert"
        );
        self.writes += 1;
        Ok(())
    }
    fn is_music(&mut self, id: &str) -> Result<bool> {
        self.music.classify(&mut self.http, id)
    }
    fn music_likes(&mut self, full: bool) -> Result<HashSet<String>> {
        self.music.likes(&mut self.http, full)
    }
    fn rating(&mut self, id: &str) -> Result<bool> {
        self.music.rating(&mut self.http, id)
    }
    fn rate(&mut self, id: &str, liked: bool) -> Result<()> {
        ensure!(!self.dry, "dry run refused a rating change");
        self.heads.clear();
        self.music.rate(&mut self.http, id, liked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ambiguous_posts_are_not_repeated_across_restarts() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        reserve_insert(p, "Main", "a", 0).unwrap();
        reserve_insert(p, "Main", "b", 1).unwrap();
        assert!(reserve_insert(p, "Main", "a", 299).is_err());
        assert!(reserve_insert(p, "Main", "a", 300).is_ok());
        assert!(reserve_insert(p, "Main", "b", 300).is_err());
    }
    #[test]
    fn midnight_in_pacific_time() {
        for (now, expected) in [
            ("2026-10-28T06:00:00Z", "2026-10-28T07:02:00Z"),
            ("2026-12-30T06:00:00Z", "2026-12-30T08:02:00Z"),
            ("2026-03-08T11:00:00Z", "2026-03-09T07:02:00Z"),
        ] {
            assert_eq!(
                reset(now.parse().unwrap()).unwrap(),
                expected.parse::<Timestamp>().unwrap().as_second()
            );
        }
    }
    #[test]
    fn quota_only() {
        assert!(quota(
            &json!({"error":{"errors":[{"reason":"quotaExceeded"}]}})
        ));
        assert!(!quota(
            &json!({"error":{"errors":[{"reason":"forbidden"}]}})
        ));
    }
    #[test]
    fn playlist_added_time_is_not_video_release_time() {
        let mut v = json!({"items":[{"contentDetails":{"videoId":"AAAAAAAAAAA","videoPublishedAt":"2000-01-01T00:00:00Z"},"snippet":{"publishedAt":"2026-01-01T00:00:00Z"}}]});
        assert_eq!(parse_page(&v).unwrap().added_at["AAAAAAAAAAA"], 1767225600);
        v["items"][0]["snippet"]["publishedAt"] = json!("broken");
        assert!(parse_page(&v).is_err());
    }
    #[test]
    fn no_partial_or_malformed_pages() {
        assert!(parse_page(&json!({})).is_err());
        let p=parse_page(&json!({"items":[{},{"contentDetails":{"videoId":"AAAAAAAAAAA"}}],"pageInfo":{"totalResults":2}})).unwrap();
        assert_eq!(p.ids, ["AAAAAAAAAAA"]);
        assert_eq!(p.total, Some(2));
    }
}
