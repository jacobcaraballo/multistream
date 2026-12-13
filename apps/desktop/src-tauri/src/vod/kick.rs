//! Kick VODs.
//!
//! Kick serves VODs from `web.kick.com`, keyed by the numeric channel id and a UUIDv7 video id.
//! The older `kick.com/api/v1/video/<uuid>` endpoint is gone, and VODs recorded before the
//! switch were given new ids: links saved with an old id are mapped through the legacy channel
//! list, which still pairs each old id with its broadcast's start time.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::Value;

use super::error::VodError;
use super::previews::{kick_frames, VodPreviews};
use super::types::{http_client, is_valid_channel, parse_timestamp_ms, Vod};

const WEB_API: &str = "https://web.kick.com/api/v1";
const LEGACY_API: &str = "https://kick.com/api/v2";
/// Finest storyboard Kick offers (it also has 60 s and a 300 s default).
const STORYBOARD_INTERVAL_S: u32 = 10;
/// Broadcasts in both lists that start this close together are the same one.
const SAME_BROADCAST_MS: i64 = 5_000;

pub fn is_valid_vod_id(id: &str) -> bool {
    id.len() == 36 && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn cache<K, V>(cell: &'static OnceLock<Mutex<HashMap<K, V>>>) -> &'static Mutex<HashMap<K, V>> {
    cell.get_or_init(|| Mutex::new(HashMap::new()))
}

static CHANNEL_IDS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
static LEGACY_IDS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

/// Parses a `web.kick.com` video object, from the channel list or the single-video endpoint.
pub(crate) fn parse_video(video: &Value, now_ms: i64) -> Option<Vod> {
    let id = video["id"].as_str().filter(|id| is_valid_vod_id(id))?;
    let channel = video["channel"]["slug"].as_str()?;
    let started_at = video["start_time"].as_str().and_then(parse_timestamp_ms)?;
    let is_recording = video["is_live"].as_bool().unwrap_or(false);
    let duration_seconds = match video["duration"].as_u64() {
        Some(s) if s > 0 => s,
        _ if is_recording => ((now_ms - started_at).max(0) / 1000) as u64,
        _ => 0,
    };
    // a finished VOD's own thumbnail is signed per request; this path is stable and unsigned.
    // While recording, the channel's live thumbnail stands in.
    let thumbnail_url = if is_recording {
        video["thumbnail"]["src"]
            .as_str()
            .filter(|url| url.starts_with("https://"))
            .map(str::to_string)
    } else {
        Some(format!("{}/videos/{}/thumbnail.jpeg", WEB_API, id))
    };

    Some(Vod {
        id: id.to_string(),
        platform: "kick".into(),
        channel: channel.to_string(),
        display_name: video["channel"]["username"]
            .as_str()
            .unwrap_or(channel)
            .to_string(),
        title: video["title"].as_str().unwrap_or_default().to_string(),
        started_at,
        duration_seconds,
        is_recording,
        thumbnail_url,
        category: video["category"]["name"].as_str().map(str::to_string),
        view_count: video["viewer_count"].as_u64(),
    })
}

pub(crate) fn parse_channel_videos(body: &Value, now_ms: i64) -> Vec<Vod> {
    body["data"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| parse_video(v, now_ms))
                .collect()
        })
        .unwrap_or_default()
}

/// The single-video response, with the HLS playlist (only this endpoint includes it).
pub(crate) fn parse_video_details(body: &Value, now_ms: i64) -> Option<(Vod, Option<String>)> {
    let video = &body["data"];
    let vod = parse_video(video, now_ms)?;
    let source = video["recording_url"]
        .as_str()
        .filter(|url| url.starts_with("https://"))
        .map(str::to_string);
    Some((vod, source))
}

/// Picks the sharpest storyboard rendition. Sheets are full URLs; only Kick's own are accepted.
pub(crate) fn parse_storyboards(body: &Value, id: &str) -> Option<VodPreviews> {
    let interval = body["interval_secs"].as_f64().filter(|i| *i > 0.0)?;
    let count = body["count"].as_u64().and_then(|c| u32::try_from(c).ok())?;
    let sheet_prefix = format!("{}/videos/{}/storyboards/", WEB_API, id);
    let field = |r: &Value, key: &str| r[key].as_u64().and_then(|v| u32::try_from(v).ok());

    body["renditions"]
        .as_array()?
        .iter()
        .filter_map(|r| {
            let images = r["sheets"]
                .as_array()?
                .iter()
                .map(|url| {
                    url.as_str()
                        .filter(|u| u.starts_with(&sheet_prefix) && !u.contains(".."))
                        .map(str::to_string)
                })
                .collect::<Option<Vec<_>>>()?;
            let (cols, rows) = (field(r, "columns")?, field(r, "rows")?);
            let (width, height) = (field(&r["tile"], "width")?, field(&r["tile"], "height")?);
            (count > 0 && cols > 0 && rows > 0 && width > 0 && height > 0 && !images.is_empty())
                .then_some(VodPreviews::Sprites {
                    interval,
                    count,
                    cols,
                    rows,
                    width,
                    height,
                    images,
                })
        })
        .max_by_key(|p| match p {
            VodPreviews::Sprites { width, .. } => *width,
            VodPreviews::Frames { .. } => 0,
        })
}

/// The `web.kick.com` id of the broadcast a legacy list item (`kick.com/api/v2/…/videos`) with
/// video `legacy_id` belongs to: the one starting at the same moment.
pub(crate) fn match_legacy_id(legacy: &Value, current: &[Vod], legacy_id: &str) -> Option<String> {
    let started_at = legacy
        .as_array()?
        .iter()
        .find(|item| {
            item["video"]["uuid"]
                .as_str()
                .is_some_and(|uuid| uuid.eq_ignore_ascii_case(legacy_id))
        })
        .and_then(|item| {
            item["start_time"]
                .as_str()
                .or_else(|| item["created_at"].as_str())
        })
        .and_then(parse_timestamp_ms)?;
    current
        .iter()
        .find(|vod| (vod.started_at - started_at).abs() <= SAME_BROADCAST_MS)
        .map(|vod| vod.id.clone())
}

async fn get_json(url: &str) -> Result<Value, VodError> {
    let res = http_client()
        .get(url)
        .header("Accept", "application/json")
        .send()
        .await?;
    match res.status().as_u16() {
        404 => Err(VodError::NotFound("Kick resource".into())),
        s if !(200..300).contains(&s) => Err(VodError::Api(format!("Kick HTTP {}", s))),
        _ => Ok(res.json().await?),
    }
}

fn valid_slug(channel: &str) -> Result<String, VodError> {
    let slug = channel.to_lowercase();
    if is_valid_channel(&slug) {
        Ok(slug)
    } else {
        Err(VodError::Validation("Invalid channel name".into()))
    }
}

/// The numeric id `web.kick.com` (and the chat history) use for a channel slug.
pub(crate) async fn channel_id(slug: &str) -> Result<u64, VodError> {
    if let Some(id) = cache(&CHANNEL_IDS).lock().unwrap().get(slug) {
        return Ok(*id);
    }
    let body = get_json(&format!("{}/channels/{}", LEGACY_API, slug))
        .await
        .map_err(|e| match e {
            VodError::NotFound(_) => VodError::NotFound("Kick channel".into()),
            other => other,
        })?;
    let id = body["id"]
        .as_u64()
        .ok_or_else(|| VodError::Api("Kick channel has no id".into()))?;
    cache(&CHANNEL_IDS)
        .lock()
        .unwrap()
        .insert(slug.to_string(), id);
    Ok(id)
}

async fn channel_videos(channel_id: u64) -> Result<Vec<Vod>, VodError> {
    let body = get_json(&format!("{}/channels/{}/videos", WEB_API, channel_id)).await?;
    Ok(parse_channel_videos(
        &body,
        chrono::Utc::now().timestamp_millis(),
    ))
}

pub async fn list_vods(channel: &str) -> Result<Vec<Vod>, VodError> {
    let slug = valid_slug(channel)?;
    channel_videos(channel_id(&slug).await?).await
}

async fn current_id(slug: &str, channel_id: u64, legacy_id: &str) -> Result<String, VodError> {
    if let Some(id) = cache(&LEGACY_IDS).lock().unwrap().get(legacy_id) {
        return Ok(id.clone());
    }
    let legacy = get_json(&format!("{}/channels/{}/videos", LEGACY_API, slug)).await?;
    let current = channel_videos(channel_id).await?;
    let id = match_legacy_id(&legacy, &current, legacy_id)
        .ok_or_else(|| VodError::NotFound("Kick VOD".into()))?;
    cache(&LEGACY_IDS)
        .lock()
        .unwrap()
        .insert(legacy_id.to_string(), id.clone());
    Ok(id)
}

async fn fetch_video(channel: &str, id: &str) -> Result<(Vod, Option<String>), VodError> {
    let slug = valid_slug(channel)?;
    let id = id.to_lowercase();
    if !is_valid_vod_id(&id) {
        return Err(VodError::Validation("Invalid Kick VOD id".into()));
    }
    let cid = channel_id(&slug).await?;
    let url = |id: &str| format!("{}/channels/{}/videos/{}", WEB_API, cid, id);

    let body = match get_json(&url(&id)).await {
        Err(VodError::NotFound(_)) => {
            let current = current_id(&slug, cid, &id).await?;
            get_json(&url(&current)).await?
        }
        other => other?,
    };
    parse_video_details(&body, chrono::Utc::now().timestamp_millis())
        .ok_or_else(|| VodError::NotFound("Kick VOD".into()))
}

pub async fn get_vod(channel: &str, id: &str) -> Result<Vod, VodError> {
    fetch_video(channel, id).await.map(|(vod, _)| vod)
}

/// Kick's 10-second storyboard, or the 60-second frames IVS writes next to the playlist when
/// there is none. Both keep growing while the broadcast records.
pub async fn get_previews(channel: &str, id: &str) -> Result<Option<VodPreviews>, VodError> {
    let (vod, source) = fetch_video(channel, id).await?;
    let storyboard = get_json(&format!(
        "{}/videos/{}/storyboards?interval_secs={}",
        WEB_API, vod.id, STORYBOARD_INTERVAL_S
    ))
    .await
    .ok()
    .and_then(|body| parse_storyboards(&body, &vod.id));
    Ok(storyboard.or_else(|| {
        source.and_then(|src| kick_frames(&src, vod.duration_seconds, vod.is_recording))
    }))
}

/// Kick's CDN already allows any origin, so the source playlist is returned as-is.
pub async fn get_playback_url(channel: &str, id: &str) -> Result<String, VodError> {
    fetch_video(channel, id)
        .await?
        .1
        .ok_or_else(|| VodError::NotFound("Kick VOD source".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_797_133_000_000;
    const ID: &str = "01a2676d-9e98-72ff-9889-0a9285168dce";

    fn video(is_live: bool, duration: u64) -> Value {
        json!({
            "id": ID,
            "channel": { "id": 668, "slug": "xqc", "username": "xQc" },
            "category": { "id": 15, "name": "Just Chatting", "slug": "just-chatting" },
            "duration": duration,
            "is_live": is_live,
            "start_time": "2026-12-11T23:26:07Z",
            "recording_url": "",
            "status": "public",
            "thumbnail": {
                "frame_ms": 15475500,
                "src": "https://web.kick.com/api/v1/channels/668/thumbnail.jpeg"
            },
            "title": "GTA",
            "viewer_count": 130817
        })
    }

    #[test]
    fn should_parse_finished_videos_from_the_channel_list() {
        // Arrange
        let body = json!({ "data": [video(false, 30880)], "message": "Success" });

        // Act
        let vods = parse_channel_videos(&body, NOW);

        // Assert
        assert_eq!(vods.len(), 1);
        let vod = &vods[0];
        assert_eq!(vod.id, ID);
        assert_eq!(vod.platform, "kick");
        assert_eq!(vod.channel, "xqc");
        assert_eq!(vod.display_name, "xQc");
        assert_eq!(vod.title, "GTA");
        assert_eq!(vod.duration_seconds, 30_880);
        assert!(!vod.is_recording);
        assert_eq!(vod.view_count, Some(130_817));
        assert_eq!(vod.category.as_deref(), Some("Just Chatting"));
        assert_eq!(
            vod.thumbnail_url.as_deref(),
            Some("https://web.kick.com/api/v1/videos/01a2676d-9e98-72ff-9889-0a9285168dce/thumbnail.jpeg")
        );
    }

    #[test]
    fn should_estimate_duration_and_use_the_live_thumbnail_while_recording() {
        // Arrange
        let body = json!({ "data": [video(true, 0)] });

        // Act
        let vod = parse_channel_videos(&body, NOW).remove(0);

        // Assert
        assert!(vod.is_recording);
        assert_eq!(
            vod.duration_seconds as i64,
            (NOW - parse_timestamp_ms("2026-12-11T23:26:07Z").unwrap()) / 1000
        );
        assert_eq!(
            vod.thumbnail_url.as_deref(),
            Some("https://web.kick.com/api/v1/channels/668/thumbnail.jpeg")
        );
    }

    #[test]
    fn should_skip_videos_with_unsafe_or_missing_ids() {
        // Arrange
        let mut traversal = video(false, 1);
        traversal["id"] = json!("../../../../../../../../etc/passwd/aaaaa");
        let mut missing = video(false, 1);
        missing["id"] = Value::Null;

        // Act
        let vods = parse_channel_videos(&json!({ "data": [traversal, missing] }), NOW);

        // Assert
        assert!(vods.is_empty());
    }

    #[test]
    fn should_read_the_playlist_from_video_details() {
        // Arrange
        let mut details = video(false, 30880);
        details["recording_url"] =
            json!("https://stream.kick.com/3c81249a5ce0/ivs/v1/1/Ab/2026/12/11/23/26/Xy/media/hls/master.m3u8");
        let mut no_source = video(false, 30880);
        no_source["recording_url"] = json!("");

        // Act
        let (vod, source) = parse_video_details(&json!({ "data": details }), NOW).unwrap();
        let (_, missing) = parse_video_details(&json!({ "data": no_source }), NOW).unwrap();

        // Assert
        assert_eq!(vod.id, ID);
        assert_eq!(
            source.as_deref(),
            Some("https://stream.kick.com/3c81249a5ce0/ivs/v1/1/Ab/2026/12/11/23/26/Xy/media/hls/master.m3u8")
        );
        assert!(missing.is_none());
        assert!(parse_video_details(&json!({ "data": { "type": "Not Found" } }), NOW).is_none());
    }

    #[test]
    fn should_parse_storyboards_into_sprites() {
        // Arrange
        let sheet = |n: u32, tiles: u32| {
            format!(
                "https://web.kick.com/api/v1/videos/{ID}/storyboards/lowest/10s/{n}-{tiles}.jpg"
            )
        };
        let body = json!({
            "available_intervals_secs": [10, 60, 300],
            "count": 27,
            "interval_secs": 10,
            "renditions": [{
                "columns": 5,
                "rows": 5,
                "rendition": "lowest",
                "sheets": [sheet(0, 25), sheet(1, 2)],
                "tile": { "height": 90, "width": 160 }
            }]
        });

        // Act
        let previews = parse_storyboards(&body, ID);

        // Assert
        assert_eq!(
            previews,
            Some(VodPreviews::Sprites {
                interval: 10.0,
                count: 27,
                cols: 5,
                rows: 5,
                width: 160,
                height: 90,
                images: vec![sheet(0, 25), sheet(1, 2)],
            })
        );
    }

    #[test]
    fn should_reject_storyboards_with_foreign_sheets_or_missing_fields() {
        // Arrange
        let board = |sheets: Value, count: u64| {
            json!({
                "count": count,
                "interval_secs": 10,
                "renditions": [{ "columns": 5, "rows": 5, "sheets": sheets, "tile": { "height": 90, "width": 160 } }]
            })
        };
        let own =
            format!("https://web.kick.com/api/v1/videos/{ID}/storyboards/lowest/10s/0-25.jpg");

        // Act / Assert
        assert_eq!(
            parse_storyboards(&board(json!(["https://evil.example/0.jpg"]), 5), ID),
            None
        );
        assert_eq!(
            parse_storyboards(
                &board(
                    json!([format!(
                        "https://web.kick.com/api/v1/videos/{ID}/storyboards/../../x.jpg"
                    )]),
                    5
                ),
                ID
            ),
            None
        );
        assert_eq!(parse_storyboards(&board(json!([own.clone()]), 0), ID), None);
        assert_eq!(parse_storyboards(&board(json!([]), 5), ID), None);
        assert_eq!(
            parse_storyboards(&json!({ "data": {}, "message": "Unauthorized" }), ID),
            None
        );
        assert!(parse_storyboards(&board(json!([own]), 5), ID).is_some());
    }

    #[test]
    fn should_map_a_legacy_id_to_the_broadcast_with_the_same_start() {
        // Arrange
        let legacy = json!([
            { "start_time": "2026-12-09 23:55:14", "video": { "uuid": "9b9cfccc-10b4-4420-9e86-4250702e6f4c" } },
            { "start_time": "2026-12-11 23:26:07", "video": { "uuid": "01a2676d-9e98-72ff-9889-0a9285168dce" } }
        ]);
        let mut older = video(false, 33331);
        older["id"] = json!("01a25d3b-8ed0-7caf-8dd1-42e5aed02af5");
        older["start_time"] = json!("2026-12-09T23:55:14Z");
        let current = parse_channel_videos(&json!({ "data": [video(false, 30880), older] }), NOW);

        // Act
        let mapped = match_legacy_id(&legacy, &current, "9B9CFCCC-10b4-4420-9e86-4250702e6f4c");
        let unknown = match_legacy_id(&legacy, &current, "00000000-0000-4000-8000-000000000000");

        // Assert
        assert_eq!(
            mapped.as_deref(),
            Some("01a25d3b-8ed0-7caf-8dd1-42e5aed02af5")
        );
        assert_eq!(unknown, None);
    }

    #[test]
    fn should_validate_kick_vod_ids() {
        // Arrange / Act / Assert
        assert!(is_valid_vod_id("6c3676a7-b79a-497b-bbed-a065c16606d1"));
        assert!(is_valid_vod_id(ID));
        assert!(!is_valid_vod_id("6c3676a7"));
        assert!(!is_valid_vod_id("../../../../../../../../etc/passwd/aaaaa"));
    }
}
