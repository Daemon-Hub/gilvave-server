use axum::extract::FromRef;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{RwLock, mpsc};
use uuid::Uuid;

use gilvave_core::{
    dto::voice::{VoiceParticipantView, VoiceSignalData},
    ids::{ChannelId, UserId},
};
use gilvave_infra::{
    db::Database,
    services::{FilesService, MessagesService, ServersService, UsersService},
};
use gilvave_messaging::IggyBroker;
use gilvave_redis::RedisService;
use gilvave_sfu::VoiceRouter;

use crate::events::ServerEvent;

pub type Tx = mpsc::UnboundedSender<Arc<str>>;
pub type Dict<K, V> = Arc<RwLock<HashMap<K, V>>>;

#[derive(Clone)]
pub struct AppState {
    pub node_id: Uuid,

    pub users: Dict<UserId, Tx>,
    pub channels: Dict<ChannelId, HashSet<UserId>>,
    pub user_channels: Dict<UserId, HashSet<ChannelId>>,

    pub sfu: Arc<VoiceRouter>,
    pub user_voice_channels: Dict<UserId, ChannelId>,
    pub voice_participants: Dict<ChannelId, HashMap<UserId, VoiceParticipantView>>,

    pub redis: RedisService,
    pub broker: IggyBroker,
    pub users_service: UsersService,
    pub messages_service: MessagesService,
    pub servers_service: ServersService,
    pub files_service: FilesService,
}

impl AppState {
    pub async fn new(db: Arc<Database>) -> Self {
        let node_id = Uuid::new_v4();
        let users: Dict<UserId, Tx> = Arc::new(RwLock::new(HashMap::new()));

        let users_for_sfu = users.clone();
        let signal_sender = Arc::new(
            move |channel_id: ChannelId, user_id: UserId, signal: VoiceSignalData| {
                let users = users_for_sfu.clone();
                tokio::spawn(async move {
                    let json = ServerEvent::VoiceSignal { channel_id, signal }.to_json();
                    let users_guard = users.read().await;
                    if let Some(user_tx) = users_guard.get(&user_id) {
                        let _ = user_tx.send(json);
                    }
                });
            },
        );

        let sfu = Arc::new(VoiceRouter::new(signal_sender));

        Self {
            node_id,
            users,
            channels: Arc::new(RwLock::new(HashMap::new())),
            user_channels: Arc::new(RwLock::new(HashMap::new())),
            sfu,
            user_voice_channels: Arc::new(RwLock::new(HashMap::new())),
            voice_participants: Arc::new(RwLock::new(HashMap::new())),
            redis: RedisService::new().await.unwrap(),
            broker: IggyBroker::new(&node_id.to_string()).await.unwrap(),
            users_service: UsersService::new(db.clone()),
            messages_service: MessagesService { db: db.clone() },
            servers_service: ServersService::new(db.clone()),
            files_service: FilesService::new(db),
        }
    }

    pub async fn broadcast_all(&self, server_event: &ServerEvent) {
        let json = server_event.to_json();
        let users = self.users.read().await;
        for user_tx in users.values() {
            let _ = user_tx.send(json.clone());
        }
    }

    pub async fn broadcast_to_users(&self, uids: &[UserId], server_event: ServerEvent) {
        let json = server_event.to_json();

        let users = self.users.read().await;

        for uid in uids {
            if let Some(user_tx) = users.get(uid) {
                user_tx.send(json.clone()).ok();
            }
        }
    }

    pub async fn broadcast_to_channel(&self, channel_id: ChannelId, server_event: ServerEvent) {
        let json = server_event.to_json();

        let (channels, users) = tokio::join!(self.channels.read(), self.users.read());

        if let Some(channel_users) = channels.get(&channel_id) {
            for uid in channel_users {
                if let Some(user_tx) = users.get(uid) {
                    user_tx.send(json.clone()).ok();
                }
            }
        }
    }

    pub async fn broadcast_to_voice_channel(
        &self,
        channel_id: ChannelId,
        server_event: ServerEvent,
    ) {
        let json = server_event.to_json();
        let (participants_guard, users_guard) =
            tokio::join!(self.voice_participants.read(), self.users.read());

        if let Some(participants) = participants_guard.get(&channel_id) {
            for uid in participants.keys() {
                if let Some(user_tx) = users_guard.get(uid) {
                    let _ = user_tx.send(json.clone());
                }
            }
        }
    }

    pub async fn broadcast_to_voice_channel_except(
        &self,
        channel_id: ChannelId,
        except_user_id: UserId,
        server_event: ServerEvent,
    ) {
        let json = server_event.to_json();
        let (participants_guard, users_guard) =
            tokio::join!(self.voice_participants.read(), self.users.read());

        if let Some(participants) = participants_guard.get(&channel_id) {
            for uid in participants.keys() {
                if *uid != except_user_id
                    && let Some(user_tx) = users_guard.get(uid)
                {
                    let _ = user_tx.send(json.clone());
                }
            }
        }
    }

    pub async fn leave_voice_channel(&self, user_id: UserId) -> Option<ChannelId> {
        let prev_channel_id = {
            let mut user_voice_channels = self.user_voice_channels.write().await;
            user_voice_channels.remove(&user_id)
        };

        if let Some(channel_id) = prev_channel_id {
            self.sfu.leave(channel_id, user_id).await;

            let is_empty = {
                let mut participants_guard = self.voice_participants.write().await;
                if let Some(participants) = participants_guard.get_mut(&channel_id) {
                    participants.remove(&user_id);
                    participants.is_empty()
                } else {
                    false
                }
            };

            if is_empty {
                let mut participants_guard = self.voice_participants.write().await;
                participants_guard.remove(&channel_id);
            }

            self.broadcast_all(&ServerEvent::VoiceParticipantLeft {
                channel_id,
                user_id,
            })
            .await;

            tracing::info!("[Voice] User {user_id} left voice channel {channel_id}");
            Some(channel_id)
        } else {
            None
        }
    }
}

impl FromRef<AppState> for UsersService {
    fn from_ref(state: &AppState) -> Self {
        state.users_service.clone()
    }
}
