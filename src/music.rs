//! YouTube Music metadata and rating adapter. No player URLs are consumed.
use crate::{
    google::read,
    http::{Http, Query},
};
use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Instant,
};

const ORIGIN: &str = "https://music.youtube.com";

pub struct Music {
    dir: PathBuf,
    expected: Option<String>,
    checked: Option<Instant>,
    headers: Value,
}

fn first<'a>(tree: &'a Value, key: &str) -> Option<&'a Value> {
    match tree {
        Value::Object(m) => m
            .get(key)
            .or_else(|| m.values().find_map(|v| first(v, key))),
        Value::Array(a) => a.iter().find_map(|v| first(v, key)),
        _ => None,
    }
}

fn rating_status(body: &Value, id: &str) -> Result<bool> {
    let panel = first(body, "playlistPanelRenderer").context("Music: no playlist panel")?;
    let item = panel
        .pointer("/contents/0")
        .context("Music: no first track")?;
    let track = item
        .get("playlistPanelVideoRenderer")
        .or_else(|| {
            item.pointer(
                "/playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer",
            )
        })
        .context("Music: missing primary renderer")?;
    ensure!(
        track["videoId"] == id,
        "Music returned a different recording"
    );
    let items = track
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)
        .context("Music: no rating menu")?;
    for entry in items {
        let Some(like) =
            entry.pointer("/toggleMenuServiceItemRenderer/defaultServiceEndpoint/likeEndpoint")
        else {
            continue;
        };
        if let Some(target) = like.pointer("/target/videoId") {
            ensure!(target == id, "Music rating target mismatch");
        }
        // This is the action shown to the user, not the current rating.
        return match like["status"].as_str() {
            Some("INDIFFERENT") => Ok(true),
            Some("LIKE") => Ok(false),
            _ => bail!("Music: unexpected rating"),
        };
    }
    bail!("Music: missing rating")
}

fn extract(rows: &[Value], known: &mut HashSet<String>) -> Result<Option<String>> {
    let mut next = None;
    for row in rows {
        if let Some(cont) = row.get("continuationItemRenderer") {
            let token = first(cont, "continuationCommand")
                .and_then(|v| v["token"].as_str())
                .context("Music: unknown continuation")?;
            ensure!(
                next.is_none() && !token.is_empty(),
                "Music: invalid continuation"
            );
            next = Some(token.to_owned());
            continue;
        }
        let track = row
            .get("musicResponsiveListItemRenderer")
            .context("Music: unknown liked item")?;
        let id=track.pointer("/playlistItemData/videoId").or_else(||track.pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId")).and_then(Value::as_str);
        if let Some(id) = id {
            known.insert(id.to_owned());
        } else {
            ensure!(
                track["musicItemRendererDisplayPolicy"]
                    == "MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT",
                "Music: incomplete item"
            );
        }
    }
    Ok(next)
}

impl Music {
    pub fn new(dir: &Path) -> Result<Self> {
        let file = dir.join("music_bridge.json");
        let expected = if file.try_exists()? {
            let v = read(&file)?;
            if v["enabled"] == true {
                Some(
                    v["channel_handle"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .context("Music channel missing")?
                        .to_owned(),
                )
            } else {
                None
            }
        } else {
            None
        };
        Ok(Self {
            dir: dir.to_owned(),
            expected,
            headers: Value::Null,
            checked: None,
        })
    }
    pub fn enabled(&self) -> bool {
        self.expected.is_some()
    }
    fn call(
        &self,
        http: &mut Http,
        path: &str,
        mut body: Value,
        authenticated: bool,
    ) -> Result<Value> {
        let now = Timestamp::now();
        let version = format!("1.{}.01.00", now.strftime("%Y%m%d"));
        body["context"] =
            json!({"client":{"clientName":"WEB_REMIX","clientVersion":version},"user":{}});
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("Origin", ORIGIN),
            ("X-Origin", ORIGIN),
            ("Referer", "https://music.youtube.com/"),
        ];
        let auth;
        if authenticated {
            let cookie = self.headers["cookie"]
                .as_str()
                .context("missing Music cookie")?;
            let sid = cookie
                .split(';')
                .map(str::trim)
                .find_map(|v| v.strip_prefix("__Secure-3PAPISID="))
                .filter(|v| !v.is_empty())
                .context("Music session invalid")?;
            let secs = now.as_second();
            let hash = Sha1::digest(format!("{secs} {sid} {ORIGIN}"));
            auth = format!("SAPISIDHASH {secs}_{hash:x}");
            headers.extend([
                ("Cookie", cookie),
                ("Authorization", auth.as_str()),
                (
                    "X-Goog-AuthUser",
                    self.headers["x-goog-authuser"].as_str().unwrap_or("0"),
                ),
            ]);
            if let Some(ua) = self.headers["user-agent"].as_str() {
                headers.push(("User-Agent", ua))
            }
        }
        let mask = if path == "player" {
            "&fields=videoDetails(videoId,musicVideoType),playabilityStatus/status"
        } else {
            ""
        };
        let url = format!("{ORIGIN}/youtubei/v1/{path}?alt=json{mask}");
        let (code, v) = http.send(Query {
            label: path,
            url: &url,
            body: Some(&body.to_string()),
            headers: &headers,
            read_only: !path.starts_with("like/"),
        })?;
        ensure!(
            code == 200 && v.get("error").is_none(),
            "Music {path}: HTTP {code}"
        );
        Ok(v)
    }
    pub fn verify(&mut self, http: &mut Http) -> Result<()> {
        if self.checked.is_some_and(|t| t.elapsed().as_secs() < 120) {
            return Ok(());
        }
        let handle = self.expected.as_ref().context("Music bridge disabled")?;
        self.headers = read(&self.dir.join("music_browser.json"))?;
        let v = self.call(http, "account/account_menu", json!({}), true)?;
        let current=v.pointer("/actions/0/openPopupAction/popup/multiPageMenuRenderer/header/activeAccountHeaderRenderer/channelHandle/runs/0/text").and_then(Value::as_str);
        ensure!(
            current == Some(handle.as_str()),
            "Music: session expired or unexpected channel"
        );
        self.checked = Some(Instant::now());
        Ok(())
    }
    pub fn classify(&self, http: &mut Http, id: &str) -> Result<bool> {
        let v = self.call(http, "player", json!({"videoId":id}), false)?;
        let info = &v["videoDetails"];
        // Music can map a liked clip to its official recording for classification.
        // Insertion and rating still target only the originally liked ID.
        ensure!(
            info["videoId"].as_str().is_some_and(crate::likes::valid_id),
            "Music: missing video metadata"
        );
        Ok(matches!(
            info["musicVideoType"].as_str(),
            Some("MUSIC_VIDEO_TYPE_ATV" | "MUSIC_VIDEO_TYPE_OMV" | "MUSIC_VIDEO_TYPE_UGC")
        ))
    }
    pub fn likes(&mut self, http: &mut Http, full: bool) -> Result<HashSet<String>> {
        self.verify(http)?;
        let mut known = HashSet::new();
        let mut seen = HashSet::new();
        let mut data = json!({"browseId":"VLLM"});
        for index in 0..100 {
            let v = self.call(http, "browse", data, true)?;
            let rows = if index == 0 {
                first(&v, "musicPlaylistShelfRenderer").and_then(|s| s["contents"].as_array())
            } else {
                v.pointer(
                    "/onResponseReceivedActions/0/appendContinuationItemsAction/continuationItems",
                )
                .and_then(Value::as_array)
            }
            .context("Music: invalid liked playlist")?;
            let Some(token) = extract(rows, &mut known)? else {
                return Ok(known);
            };
            if !full {
                return Ok(known);
            }
            ensure!(seen.insert(token.clone()), "Music: repeated continuation");
            data = json!({"continuation":token});
        }
        bail!("Music: too many pages")
    }
    pub fn rating(&mut self, http: &mut Http, id: &str) -> Result<bool> {
        self.verify(http)?;
        let v=self.call(http,"next",json!({"videoId":id,"playlistId":format!("RDAMVM{id}"),"isAudioOnly":true,"enablePersistentPlaylistPanel":true,"tunerSettingValue":"AUTOMIX_SETTING_NORMAL","watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"hasPersistentPlaylistPanel":true,"musicVideoType":"MUSIC_VIDEO_TYPE_ATV"}}}),true)?;
        rating_status(&v, id)
    }
    pub fn rate(&mut self, http: &mut Http, id: &str, liked: bool) -> Result<()> {
        self.verify(http)?;
        let endpoint = if liked {
            "like/like"
        } else {
            "like/removelike"
        };
        self.call(http, endpoint, json!({"target":{"videoId":id}}), true)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rating_matches_exact_primary() {
        let menu = json!({"toggleMenuServiceItemRenderer":{"defaultServiceEndpoint":{"likeEndpoint":{"status":"INDIFFERENT"}}}});
        let v = json!({"playlistPanelRenderer":{"contents":[{"playlistPanelVideoRenderer":{"videoId":"a","menu":{"menuRenderer":{"items":[menu]}}}}]}});
        assert!(rating_status(&v, "a").unwrap());
        assert!(rating_status(&v, "b").is_err());
    }
    #[test]
    fn detect_bad_data_before_music_writes() {
        let mut known = HashSet::new();
        assert!(extract(&[json!({"unknown":1})], &mut known).is_err());
        let next=extract(&[json!({"musicResponsiveListItemRenderer":{"playlistItemData":{"videoId":"id"}}}),json!({"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"page2"}}}})],&mut known).unwrap();
        assert_eq!(next.as_deref(), Some("page2"));
        assert!(known.contains("id"));
    }
}
