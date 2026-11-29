use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    events::{BrokerEvent, EventHandler, ServerEvent},
    state::AppState,
};
use gilvave_core::{
    dto::{
        messages::{CreateInfo, GetHistoryInfo},
        users::User,
        voice::VoiceSignalData,
    },
    ids::{ChannelId, MessageId, ServerId},
    validation::validate_message,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", content = "d")]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ClientEvent {
    Heartbeat,
    MessageCreate {
        channel_id: ChannelId,
        content: String,
        #[serde(default)]
        reply_to_id: Option<MessageId>,
        #[serde(default)]
        forwarded_from: Option<serde_json::Value>,
    },
    #[serde(alias = "MESSAGE_EDIT")]
    MessageUpdate {
        channel_id: ChannelId,
        message_id: MessageId,
        content: String,
    },
    MessageDelete {
        channel_id: ChannelId,
        message_id: MessageId,
    },
    ClearChannelMessages {
        channel_id: ChannelId,
    },
    ServerOnline {
        server_id: ServerId,
    },
    JoinChannel {
        channel_id: ChannelId,
    },
    CheckDirectChannel {
        channel_id: ChannelId,
    },
    InitDirectByMessage {
        channel_id: ChannelId,
        content: String,
        #[serde(default)]
        reply_to_id: Option<MessageId>,
        #[serde(default)]
        forwarded_from: Option<serde_json::Value>,
    },
    LeftChannel {
        channel_id: ChannelId,
    },
    ChannelHistoryBefore {
        channel_id: ChannelId,
        #[serde(with = "time::serde::rfc3339")]
        timestamp: time::OffsetDateTime,
    },
    ChannelHistoryAfter {
        channel_id: ChannelId,
        #[serde(with = "time::serde::rfc3339")]
        timestamp: time::OffsetDateTime,
    },
    JoinVoiceChannel {
        channel_id: ChannelId,
    },
    LeftVoiceChannel {
        channel_id: ChannelId,
    },
    VoiceStateUpdate {
        channel_id: ChannelId,
        is_muted: bool,
        is_deafened: bool,
    },
    VoiceSignal {
        channel_id: ChannelId,
        signal: VoiceSignalData,
    },
    VoiceSpeaking {
        channel_id: ChannelId,
        is_speaking: bool,
    },
    VoiceVideoState {
        channel_id: ChannelId,
        is_camera_on: bool,
        is_screen_sharing: bool,
    },
}

#[async_trait::async_trait]
impl EventHandler for ClientEvent {
    async fn handle(self, state: &AppState, user: &User, sender: &UnboundedSender<Arc<str>>) {
        match self {
            Self::Heartbeat => {
                _ = sender.send(ServerEvent::HeartbeatAck.to_json());
            }
            Self::MessageCreate {
                channel_id,
                content,
                reply_to_id,
                forwarded_from,
            } => {
                let sanitized_content = match validate_message(&content) {
                    Ok(s) => s,
                    Err(err_msg) => {
                        sender
                            .send(
                                ServerEvent::Error {
                                    message: err_msg.into(),
                                }
                                .to_json(),
                            )
                            .map_err(|e| {
                                tracing::error!("[WS] Failed to send sanitized message error: {e}")
                            })
                            .ok();
                        return;
                    }
                };

                let file_ids = gilvave_core::files::extract_file_ids_from_text(&sanitized_content);

                match state
                    .messages_service
                    .create(CreateInfo {
                        channel_id,
                        author_id: user.id,
                        author_name: user.username.clone(),
                        content: sanitized_content,
                        reply_to_id,
                        forwarded_from,
                    })
                    .await
                {
                    Ok(message_view) => {
                        for file_id in file_ids {
                            if let Err(e) = state
                                .files_service
                                .link_to_message(file_id, message_view.id, user.id)
                                .await
                            {
                                tracing::warn!(
                                    "[Files] Failed to link file {file_id} to message {}: {e}",
                                    message_view.id
                                );
                            }
                        }

                        let broker_event = BrokerEvent::MessageCreated {
                            message: message_view,
                        };

                        if let Err(e) = state.broker.publish(&broker_event).await {
                            tracing::error!("[Apache Iggy] Publish error: {}", e);
                            sender
                                .send(
                                    ServerEvent::Error {
                                        message: "Failed to broadcast".into(),
                                    }
                                    .to_json(),
                                )
                                .map_err(|e| {
                                    tracing::error!(
                                        "[WS] Failed to send message created event error: {e}"
                                    )
                                })
                                .ok();
                        }
                    }
                    Err(e) => {
                        tracing::error!("[DB] Failed to save message to DB: {e}");
                        sender
                            .send(
                                ServerEvent::Error {
                                    message: "Failed to send message".into(),
                                }
                                .to_json(),
                            )
                            .map_err(|e| {
                                tracing::error!(
                                    "[WS] Failed to send message created event error: {e}"
                                )
                            })
                            .ok();
                    }
                }
            }
            Self::MessageUpdate {
                channel_id,
                message_id,
                content,
            } => {
                let sanitized_content = match validate_message(&content) {
                    Ok(s) => s,
                    Err(err_msg) => {
                        sender
                            .send(
                                ServerEvent::Error {
                                    message: err_msg.into(),
                                }
                                .to_json(),
                            )
                            .map_err(|e| {
                                tracing::error!(
                                    "[WS] Failed to send message update event error: {e}"
                                )
                            })
                            .ok();
                        return;
                    }
                };

                match state
                    .messages_service
                    .update(message_id, channel_id, user.id, sanitized_content)
                    .await
                {
                    Ok(message_view) => {
                        let broker_event = BrokerEvent::MessageUpdated {
                            message: message_view,
                        };

                        if let Err(e) = state.broker.publish(&broker_event).await {
                            tracing::error!("[Apache Iggy] Publish error: {}", e);
                            sender
                                .send(
                                    ServerEvent::Error {
                                        message: "Failed to broadcast".into(),
                                    }
                                    .to_json(),
                                )
                                .map_err(|e| {
                                    tracing::error!(
                                        "[WS] Failed to send message update event error: {e}"
                                    )
                                })
                                .ok();
                        }
                    }
                    Err(e) => {
                        tracing::error!("[DB] Failed to update message in DB: {}", e);
                        sender
                            .send(
                                ServerEvent::Error {
                                    message: "Failed to update message".into(),
                                }
                                .to_json(),
                            )
                            .map_err(|e| {
                                tracing::error!("[WS] Failed to send message update error: {e}")
                            })
                            .ok();
                    }
                }
            }
            Self::MessageDelete {
                channel_id,
                message_id,
            } => {
                match state
                    .messages_service
                    .delete(message_id, channel_id, user.id)
                    .await
                {
                    Ok(deleted) => {
                        if deleted {
                            let broker_event = BrokerEvent::MessageDeleted {
                                channel_id,
                                message_id,
                            };

                            if let Err(e) = state.broker.publish(&broker_event).await {
                                tracing::error!("[Apache Iggy] Publish error: {e}");
                                sender
                                    .send(
                                        ServerEvent::Error {
                                            message: "Failed to broadcast".into(),
                                        }
                                        .to_json(),
                                    )
                                    .map_err(|e| {
                                        tracing::error!(
                                            "[WS] Failed to send message delete event error: {e}"
                                        )
                                    })
                                    .ok();
                            }
                        } else {
                            sender
                                .send(
                                    ServerEvent::Error {
                                        message: "Message not found or forbidden".into(),
                                    }
                                    .to_json(),
                                )
                                .map_err(|e| {
                                    tracing::error!("[WS] Failed to send message delete error: {e}")
                                })
                                .ok();
                        }
                    }
                    Err(e) => {
                        tracing::error!("[DB] Failed to delete message from DB: {}", e);
                        sender
                            .send(
                                ServerEvent::Error {
                                    message: "Failed to delete message".into(),
                                }
                                .to_json(),
                            )
                            .map_err(|e| {
                                tracing::error!("[WS] Failed to send message delete error: {e}")
                            })
                            .ok();
                    }
                }
            }
            Self::ClearChannelMessages { channel_id } => {
                match state
                    .messages_service
                    .clear_channel_messages(channel_id)
                    .await
                {
                    Ok(()) => {
                        let broker_event = BrokerEvent::ChannelMessagesCleared { channel_id };
                        if let Err(e) = state.broker.publish(&broker_event).await {
                            tracing::error!(
                                "[Apache Iggy] Publish error for ClearChannelMessages: {e}"
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!("[DB] Failed to clear messages from DB: {e}");
                    }
                }
            }
            Self::ServerOnline { server_id } => {
                if let Ok(online_users) = state.redis.get_server_online(server_id).await {
                    sender
                        .send(
                            ServerEvent::ServerOnline {
                                server_id,
                                online_users,
                            }
                            .to_json(),
                        )
                        .map_err(|e| {
                            tracing::error!("[WS] Failed to send server online event: {e}")
                        })
                        .ok();
                } else {
                    sender
                        .send(
                            ServerEvent::Error {
                                message: "Failed to fetch online users".into(),
                            }
                            .to_json(),
                        )
                        .map_err(|e| {
                            tracing::error!("[WS] Failed to send server online event error: {e}")
                        })
                        .ok();
                }
            }
            Self::JoinChannel { channel_id } => {
                let (mut channels, mut user_channels) =
                    tokio::join!(state.channels.write(), state.user_channels.write());
                channels.entry(channel_id).or_default().insert(user.id);
                user_channels.entry(user.id).or_default().insert(channel_id);

                let count = channels.get(&channel_id).map_or(0, |u| u.len());
                _ = sender.send(ServerEvent::JoinSuccess.to_json());
                tracing::info!(
                    "[WS] User {} joined channel {channel_id}. Total online in channel: {count}",
                    user.id
                );
            }
            Self::CheckDirectChannel { channel_id } => {
                match state.servers_service.channels.exists(channel_id).await {
                    Ok(exists) => {
                        _ = sender.send(
                            ServerEvent::DirectChannelStatus { channel_id, exists }.to_json(),
                        );
                    }
                    Err(e) => {
                        tracing::error!("[WS] Failed to check direct channel: {e}");
                        _ = sender.send(
                            ServerEvent::DirectChannelStatus {
                                channel_id,
                                exists: false,
                            }
                            .to_json(),
                        );
                    }
                }
            }
            Self::InitDirectByMessage {
                channel_id,
                content,
                reply_to_id,
                forwarded_from,
            } => {
                if let Err(e) = state
                    .servers_service
                    .channels
                    .create_direct_if_not_exists(channel_id)
                    .await
                {
                    tracing::error!("[WS] Failed to create direct channel in DB: {e}");
                    _ = sender.send(
                        ServerEvent::Error {
                            message: "Failed to initialize direct channel".into(),
                        }
                        .to_json(),
                    );
                    return;
                }

                // Register user in channel
                {
                    let (mut channels, mut user_channels) =
                        tokio::join!(state.channels.write(), state.user_channels.write());
                    channels.entry(channel_id).or_default().insert(user.id);
                    user_channels.entry(user.id).or_default().insert(channel_id);
                }

                _ = sender.send(
                    ServerEvent::DirectChannelStatus {
                        channel_id,
                        exists: true,
                    }
                    .to_json(),
                );

                let sanitized_content = match validate_message(&content) {
                    Ok(s) => s,
                    Err(err_msg) => {
                        _ = sender.send(
                            ServerEvent::Error {
                                message: err_msg.into(),
                            }
                            .to_json(),
                        );
                        return;
                    }
                };

                let file_ids = gilvave_core::files::extract_file_ids_from_text(&sanitized_content);

                match state
                    .messages_service
                    .create(CreateInfo {
                        channel_id,
                        author_id: user.id,
                        author_name: user.username.clone(),
                        content: sanitized_content,
                        reply_to_id,
                        forwarded_from,
                    })
                    .await
                {
                    Ok(message_view) => {
                        for file_id in file_ids {
                            if let Err(e) = state
                                .files_service
                                .link_to_message(file_id, message_view.id, user.id)
                                .await
                            {
                                tracing::warn!(
                                    "[Files] Failed to link file {file_id} to message {}: {e}",
                                    message_view.id
                                );
                            }
                        }

                        let broker_event = BrokerEvent::MessageCreated {
                            message: message_view,
                        };

                        if let Err(e) = state.broker.publish(&broker_event).await {
                            tracing::error!("[Apache Iggy] Publish error: {e}");
                            _ = sender.send(
                                ServerEvent::Error {
                                    message: "Failed to broadcast".into(),
                                }
                                .to_json(),
                            );
                        }
                    }
                    Err(e) => {
                        tracing::error!("[DB] Failed to save message in direct channel: {e}");
                        _ = sender.send(
                            ServerEvent::Error {
                                message: "Failed to save message".into(),
                            }
                            .to_json(),
                        );
                    }
                }
            }
            Self::LeftChannel { channel_id } => {
                let (mut channels, mut user_channels) =
                    tokio::join!(state.channels.write(), state.user_channels.write());
                if let Some(users) = channels.get_mut(&channel_id) {
                    users.remove(&user.id);
                    tracing::info!(
                        "[WS] User {} left channel {channel_id}. Total online in channel: {}",
                        user.id,
                        users.len()
                    );
                }
                if let Some(chans) = user_channels.get_mut(&user.id) {
                    chans.remove(&channel_id);
                }
            }
            Self::ChannelHistoryBefore {
                channel_id,
                timestamp,
            } => {
                let history = match state
                    .messages_service
                    .get_history_before(GetHistoryInfo {
                        channel_id,
                        timestamp,
                    })
                    .await
                {
                    Ok(hist) => hist,
                    Err(e) => {
                        tracing::error!("[DB] Failed to get history before: {}", e);
                        return;
                    }
                };
                _ = sender.send(ServerEvent::ChannelHistoryBefore(history).to_json());
            }
            Self::ChannelHistoryAfter {
                channel_id,
                timestamp,
            } => {
                let history = match state
                    .messages_service
                    .get_history_after(GetHistoryInfo {
                        channel_id,
                        timestamp,
                    })
                    .await
                {
                    Ok(hist) => hist,
                    Err(e) => {
                        tracing::error!("[DB] Failed to get history after: {}", e);
                        return;
                    }
                };
                _ = sender.send(ServerEvent::ChannelHistoryAfter(history).to_json());
            }
            Self::JoinVoiceChannel { channel_id } => {
                let channel = match state.servers_service.channels.get_by_id(channel_id).await {
                    Ok(Some(ch)) => ch,
                    Ok(None) => {
                        let _ = sender.send(
                            ServerEvent::Error {
                                message: "Voice channel not found".into(),
                            }
                            .to_json(),
                        );
                        return;
                    }
                    Err(e) => {
                        tracing::error!("[WS] Failed to fetch channel {channel_id}: {e}");
                        let _ = sender.send(
                            ServerEvent::Error {
                                message: "Failed to verify channel".into(),
                            }
                            .to_json(),
                        );
                        return;
                    }
                };

                if channel.r#type != gilvave_core::dto::servers::channels::ChannelType::VOICE {
                    let _ = sender.send(
                        ServerEvent::Error {
                            message: "Channel is not a voice channel".into(),
                        }
                        .to_json(),
                    );
                    return;
                }

                let avatar = match state.users_service.profile.get_user_view(user.id).await {
                    Ok(Some(view)) => view.profile.avatar,
                    _ => String::new(),
                };

                let _voice = state.lock_voice(user.id).await;
                let current = state.voice_sockets.read().await.get(&user.id).cloned();
                if let Some(current) = current {
                    let same_socket = current.sender.same_channel(sender);
                    if current.channel_id == channel_id && same_socket {
                        let participants_guard = state.voice_participants.read().await;
                        let participants = participants_guard
                            .get(&channel_id)
                            .map(|m| m.values().cloned().collect())
                            .unwrap_or_default();
                        let _ = sender.send(
                            ServerEvent::VoiceRoomJoined {
                                channel_id,
                                participants,
                            }
                            .to_json(),
                        );
                        return;
                    }
                    state.leave_voice_channel(user.id).await;
                    if !same_socket {
                        let _ = current.sender.send(
                            ServerEvent::VoiceCallMoved {
                                channel_id: current.channel_id,
                            }
                            .to_json(),
                        );
                    }
                }

                let participant = gilvave_core::dto::voice::VoiceParticipantView {
                    user_id: user.id,
                    username: user.username.clone(),
                    avatar,
                    is_muted: false,
                    is_deafened: false,
                    is_speaking: false,
                    is_camera_on: false,
                    is_screen_sharing: false,
                };

                let current_participants: Vec<gilvave_core::dto::voice::VoiceParticipantView> = {
                    let mut participants_guard = state.voice_participants.write().await;
                    let room_map = participants_guard.entry(channel_id).or_default();
                    room_map.insert(user.id, participant.clone());
                    room_map.values().cloned().collect()
                };

                state.voice_sockets.write().await.insert(
                    user.id,
                    crate::state::VoiceSocket {
                        channel_id,
                        sender: sender.clone(),
                    },
                );
                state.sfu.join(channel_id, user.id);

                let _ = sender.send(
                    ServerEvent::VoiceRoomJoined {
                        channel_id,
                        participants: current_participants,
                    }
                    .to_json(),
                );

                state
                    .broadcast_voice_event(&ServerEvent::VoiceParticipantJoined {
                        channel_id,
                        participant,
                    })
                    .await;

                tracing::info!("[WS] User {} joined voice channel {}", user.id, channel_id);
            }
            Self::LeftVoiceChannel { channel_id } => {
                let _voice = state.lock_voice(user.id).await;
                if state.owns_voice(user.id, channel_id, sender).await {
                    state.leave_voice_channel(user.id).await;
                }
            }
            Self::VoiceStateUpdate {
                channel_id,
                is_muted,
                is_deafened,
            } => {
                let _voice = state.lock_voice(user.id).await;
                if !state.owns_voice(user.id, channel_id, sender).await {
                    return;
                }
                {
                    let mut participants_guard = state.voice_participants.write().await;
                    if let Some(participants) = participants_guard.get_mut(&channel_id)
                        && let Some(p) = participants.get_mut(&user.id)
                    {
                        p.is_muted = is_muted;
                        p.is_deafened = is_deafened;
                    }
                }

                state
                    .broadcast_voice_event(&ServerEvent::VoiceStateUpdate {
                        channel_id,
                        user_id: user.id,
                        is_muted,
                        is_deafened,
                    })
                    .await;
            }
            Self::VoiceSignal { channel_id, signal } => {
                let _voice = state.lock_voice(user.id).await;
                if !state.owns_voice(user.id, channel_id, sender).await {
                    return;
                }
                if let Err(e) = state.sfu.handle_signal(channel_id, user.id, signal).await {
                    tracing::error!(
                        "[SFU] Error handling signal for user {} in channel {}: {:?}",
                        user.id,
                        channel_id,
                        e
                    );
                }
            }
            Self::VoiceSpeaking {
                channel_id,
                is_speaking,
            } => {
                let _voice = state.lock_voice(user.id).await;
                if !state.owns_voice(user.id, channel_id, sender).await {
                    return;
                }
                {
                    let mut participants_guard = state.voice_participants.write().await;
                    if let Some(participants) = participants_guard.get_mut(&channel_id)
                        && let Some(p) = participants.get_mut(&user.id)
                    {
                        p.is_speaking = is_speaking;
                    }
                }

                state
                    .broadcast_voice_event(&ServerEvent::VoiceSpeaking {
                        channel_id,
                        user_id: user.id,
                        is_speaking,
                    })
                    .await;
            }
            Self::VoiceVideoState {
                channel_id,
                is_camera_on,
                is_screen_sharing,
            } => {
                let _voice = state.lock_voice(user.id).await;
                if !state.owns_voice(user.id, channel_id, sender).await {
                    return;
                }
                {
                    let mut participants_guard = state.voice_participants.write().await;
                    let Some(participant) = participants_guard
                        .get_mut(&channel_id)
                        .and_then(|participants| participants.get_mut(&user.id))
                    else {
                        return;
                    };
                    participant.is_camera_on = is_camera_on;
                    participant.is_screen_sharing = is_screen_sharing;
                }

                state
                    .broadcast_voice_event(&ServerEvent::VoiceVideoState {
                        channel_id,
                        user_id: user.id,
                        is_camera_on,
                        is_screen_sharing,
                    })
                    .await;

                state
                    .sfu
                    .update_video_state(channel_id, user.id, is_camera_on, is_screen_sharing)
                    .await;
            }
        }
    }
}
