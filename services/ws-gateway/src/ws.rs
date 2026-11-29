use axum::{
    extract::State,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    http::{HeaderMap, Uri},
    response::{IntoResponse, Response},
};
use futures::{SinkExt, StreamExt};
use std::sync::Arc;
use tokio::sync::mpsc::{self, UnboundedSender};

use crate::events::{ClientEvent, EventHandler, ServerEvent};
use crate::state::AppState;
use crate::{dispatch_event, events::BrokerEvent};

use gilvave_core::{
    dto::users::User,
    error::CoreError,
    ids::{ServerId, UserId},
};
use gilvave_security::auth::extract_claims_from_headers;

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    uri: Uri,
    State(state): State<AppState>,
) -> Result<Response, CoreError> {
    let claims = extract_claims_from_headers(&headers, uri.query())?;

    let user = state
        .users_service
        .find_by_id(claims.sub)
        .await
        .map_err(|e| CoreError::InternalServerError(e.to_string()))?
        .ok_or_else(|| CoreError::Unauthorized("User not found".to_string()))?;

    if !user.is_active {
        return Err(CoreError::Unauthorized("User is inactive".to_string()));
    }

    Ok(ws
        .on_upgrade(move |socket| handle_socket(socket, user, state))
        .into_response())
}

pub async fn handle_socket(ws: WebSocket, user: User, state: AppState) {
    let (mut sender, mut receiver) = ws.split();

    let hello_json = ServerEvent::Hello.to_json();

    if let Err(e) = sender.send(Message::Text(hello_json.as_ref().into())).await {
        tracing::error!("[WS] Failed to send Hello: {}", e);
        return;
    }

    let (tx, mut rx) = mpsc::unbounded_channel::<Arc<str>>();

    tokio::join!(
        async {
            let mut users = state.users.write().await;
            users.insert(user.id, tx.clone());
            tracing::info!(
                "[WS] User {} connected. Total online: {}",
                user.id.0,
                users.len()
            );
        },
        async {
            let server_ids: Vec<ServerId> = state
                .servers_service
                .retrieve_user_servers(user.id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.id)
                .collect();

            state
                .redis
                .set_user_online(user.id, &server_ids)
                .await
                .map_err(|e| tracing::error!("[Redis] Failed to set user online: {}", e))
                .ok();

            let broker_event = BrokerEvent::UserOnline {
                user_id: user.id,
                server_ids,
            };

            if let Err(e) = state.broker.publish(&broker_event).await {
                tracing::error!("[Apache Iggy] Publish error: {e}");
            }
        }
    );

    {
        let participants_guard = state.voice_participants.read().await;
        for (channel_id, room_map) in participants_guard.iter() {
            if !room_map.is_empty() {
                let participants: Vec<gilvave_core::dto::voice::VoiceParticipantView> =
                    room_map.values().cloned().collect();
                let _ = tx.send(
                    ServerEvent::VoiceRoomJoined {
                        channel_id: *channel_id,
                        participants,
                    }
                    .to_json(),
                );
            }
        }
    }

    let recv_task = async {
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(text) => {
                    handle_event(text.as_str(), &state, &user, &tx).await;
                }
                Message::Close(_) => {
                    break;
                }
                Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => {}
            }
        }
    };

    let send_task = async {
        while let Some(json) = rx.recv().await {
            if sender
                .send(Message::Text(json.as_ref().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    };

    tokio::select! {
        _ = recv_task => { tracing::info!("[WS] Receiver task ended for user {}", user.id.0); },
        _ = send_task => { tracing::info!("[WS] Sender task ended for user {}", user.id.0); },
    };

    cleanup_user(user.id, &state, &tx).await.ok();
}

pub async fn handle_event(
    text: &str,
    state: &AppState,
    user: &User,
    sender: &UnboundedSender<Arc<str>>,
) {
    dispatch_event!(text, state, user, sender, [ClientEvent,]);
}

async fn cleanup_user(
    user_id: UserId,
    state: &AppState,
    sender: &UnboundedSender<Arc<str>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    {
        let _voice = state.lock_voice(user_id).await;
        let voice_socket = state
            .voice_sockets
            .read()
            .await
            .get(&user_id)
            .map(|socket| socket.sender.clone());
        let still_in_call = voice_socket.filter(|voice_sender| !voice_sender.same_channel(sender));
        if still_in_call.is_none() {
            state.leave_voice_channel(user_id).await;
        }
        let mut users = state.users.write().await;
        if !users
            .get(&user_id)
            .is_some_and(|active| active.same_channel(sender))
        {
            return Ok(());
        }
        if let Some(voice_sender) = still_in_call {
            users.insert(user_id, voice_sender);
            return Ok(());
        }
        users.remove(&user_id);
    }
    tokio::join!(
        async {
            // Очищаем только каналы, в которых реально состоял пользователь (O(k) вместо O(N всех каналов системы))
            let joined = state.user_channels.write().await.remove(&user_id);
            if let Some(chans) = joined {
                let mut channels = state.channels.write().await;
                for cid in chans {
                    if let Some(users) = channels.get_mut(&cid) {
                        users.remove(&user_id);
                    }
                }
            }
        },
        async {
            let server_ids: Vec<ServerId> = state
                .servers_service
                .retrieve_user_servers(user_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|s| s.id)
                .collect();

            state
                .redis
                .del_user_online(user_id, &server_ids)
                .await
                .map_err(|e| tracing::error!("[Redis] Failed to delete user online: {}", e))
                .ok();

            let broker_event = BrokerEvent::UserOffline {
                user_id,
                server_ids,
            };

            if let Err(e) = state.broker.publish(&broker_event).await {
                tracing::error!("[Apache Iggy] Publish error: {e}");
            }
        }
    );
    tracing::info!("[WS] User {} cleaned up", user_id.0);
    Ok(())
}
