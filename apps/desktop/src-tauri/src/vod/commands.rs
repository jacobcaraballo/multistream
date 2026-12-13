use super::error::VodError;
use super::previews::VodPreviews;
use super::types::{Vod, VodChapter, VodPage};
use super::{kick, twitch};
use tauri::AppHandle;

/// Kick looks VODs up per channel, so its commands need the channel's slug.
fn kick_channel(channel: Option<String>) -> Result<String, VodError> {
    channel
        .filter(|c| !c.is_empty())
        .ok_or_else(|| VodError::Validation("Kick VODs need their channel".into()))
}

fn unsupported(platform: &str) -> VodError {
    VodError::Validation(format!(
        "VODs are not supported for platform '{}'",
        platform
    ))
}

#[tauri::command]
pub async fn vod_list(
    platform: String,
    channel: String,
    cursor: Option<String>,
) -> Result<VodPage, VodError> {
    match platform.as_str() {
        "twitch" => twitch::list_vods(&channel, cursor).await,
        "kick" => Ok(VodPage {
            vods: kick::list_vods(&channel).await?,
            cursor: None,
        }),
        other => Err(unsupported(other)),
    }
}

#[tauri::command]
pub async fn vod_get(
    platform: String,
    id: String,
    channel: Option<String>,
) -> Result<Vod, VodError> {
    match platform.as_str() {
        "twitch" => twitch::get_vod(&id).await,
        "kick" => kick::get_vod(&kick_channel(channel)?, &id).await,
        other => Err(unsupported(other)),
    }
}

#[tauri::command]
pub async fn vod_get_playback_url(
    app: AppHandle,
    platform: String,
    id: String,
    channel: Option<String>,
) -> Result<String, VodError> {
    match platform.as_str() {
        "twitch" => {
            let session = crate::twitch::web_session::auth_token(&app);
            twitch::get_playback_url(&id, session.as_deref()).await
        }
        "kick" => kick::get_playback_url(&kick_channel(channel)?, &id).await,
        other => Err(unsupported(other)),
    }
}

#[tauri::command]
pub async fn vod_chapters(platform: String, id: String) -> Result<Vec<VodChapter>, VodError> {
    match platform.as_str() {
        "twitch" => twitch::get_chapters(&id).await,
        // Kick has no chapter markers
        "kick" => Ok(Vec::new()),
        other => Err(unsupported(other)),
    }
}

/// Seek-bar preview thumbnails, or `None` when the platform has none for this VOD (yet).
#[tauri::command]
pub async fn vod_previews(
    platform: String,
    id: String,
    channel: Option<String>,
) -> Result<Option<VodPreviews>, VodError> {
    match platform.as_str() {
        "twitch" => twitch::get_previews(&id).await,
        "kick" => kick::get_previews(&kick_channel(channel)?, &id).await,
        other => Err(unsupported(other)),
    }
}
