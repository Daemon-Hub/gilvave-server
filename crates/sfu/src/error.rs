use gilvave_core::ids::{ChannelId, UserId};

#[derive(Debug, thiserror::Error)]
pub enum SfuError {
    #[error("WebRTC internal error: {0}")]
    WebRtc(#[from] webrtc::error::Error),

    #[error("Voice room not found for channel: {0}")]
    RoomNotFound(ChannelId),

    #[error("Participant not found: {0}")]
    ParticipantNotFound(UserId),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Session state error: {0}")]
    InvalidState(String),
}
