use serde::{Deserialize, Serialize};
use std::sync::{Arc, LazyLock};

use gilvave_core::{
    dto::{
        messages::MessageView,
        voice::{VoiceParticipantView, VoiceSignalData},
    },
    ids::{ChannelId, MessageId, ServerId, UserId},
};

static HEARTBEAT_ACK_JSON: LazyLock<Arc<str>> =
    LazyLock::new(|| Arc::from("{\"op\":\"HEARTBEAT_ACK\"}"));
static HELLO_JSON: LazyLock<Arc<str>> = LazyLock::new(|| Arc::from("{\"op\":\"HELLO\"}"));
static JOIN_SUCCESS_JSON: LazyLock<Arc<str>> =
    LazyLock::new(|| Arc::from("{\"op\":\"JOIN_SUCCESS\"}"));

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "d")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ServerEvent {
    HeartbeatAck,
    Hello,
    Error {
        message: String,
    },
    MessageCreate(MessageView),
    MessageUpdate(MessageView),
    MessageDelete {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    ChannelMessagesCleared {
        channel_id: ChannelId,
    },
    JoinSuccess,
    DirectChannelStatus {
        channel_id: ChannelId,
        exists: bool,
    },
    ChannelHistoryBefore(Vec<MessageView>),
    ChannelHistoryAfter(Vec<MessageView>),
    ServerOnline {
        server_id: ServerId,
        online_users: Vec<UserId>,
    },
    UserOnline {
        user_id: UserId,
    },
    UserOffline {
        user_id: UserId,
    },
    VoiceRoomJoined {
        channel_id: ChannelId,
        participants: Vec<VoiceParticipantView>,
    },
    VoiceParticipantJoined {
        channel_id: ChannelId,
        participant: VoiceParticipantView,
    },
    VoiceParticipantLeft {
        channel_id: ChannelId,
        user_id: UserId,
    },
    VoiceCallMoved {
        channel_id: ChannelId,
    },
    VoiceStateUpdate {
        channel_id: ChannelId,
        user_id: UserId,
        is_muted: bool,
        is_deafened: bool,
    },
    VoiceSignal {
        channel_id: ChannelId,
        signal: VoiceSignalData,
    },
    VoiceSpeaking {
        channel_id: ChannelId,
        user_id: UserId,
        is_speaking: bool,
    },
    VoiceVideoState {
        channel_id: ChannelId,
        user_id: UserId,
        is_camera_on: bool,
        is_screen_sharing: bool,
    },
}

impl ServerEvent {
    pub fn to_json(&self) -> Arc<str> {
        match self {
            Self::HeartbeatAck => HEARTBEAT_ACK_JSON.clone(),
            Self::Hello => HELLO_JSON.clone(),
            Self::JoinSuccess => JOIN_SUCCESS_JSON.clone(),
            _ => Arc::from(serde_json::to_string(self).unwrap_or_else(|_| "{}".to_string())),
        }
    }
}
