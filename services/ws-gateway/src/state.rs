use axum::extract::FromRef;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{Mutex, MutexGuard, RwLock, mpsc};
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
pub(crate) struct VoiceSocket {
    pub(crate) channel_id: ChannelId,
    pub(crate) sender: Tx,
}

const VOICE_LOCK_SHARDS: usize = 64;

#[derive(Clone)]
pub struct AppState {
    pub node_id: Uuid,

    pub users: Dict<UserId, Tx>,
    pub channels: Dict<ChannelId, HashSet<UserId>>,
    pub user_channels: Dict<UserId, HashSet<ChannelId>>,

    pub sfu: Arc<VoiceRouter>,
    pub(crate) voice_sockets: Dict<UserId, VoiceSocket>,
    voice_locks: Arc<[Mutex<()>; VOICE_LOCK_SHARDS]>,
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

        let voice_sockets: Dict<UserId, VoiceSocket> = Arc::default();
        let sockets_for_sfu = voice_sockets.clone();
        let signal_sender = Arc::new(
            move |channel_id: ChannelId, user_id: UserId, signal: VoiceSignalData| {
                let sockets = sockets_for_sfu.clone();
                tokio::spawn(async move {
                    let sockets = sockets.read().await;
                    send_voice_signal(&sockets, channel_id, user_id, signal);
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
            voice_sockets,
            voice_locks: Arc::new(std::array::from_fn(|_| Mutex::new(()))),
            voice_participants: Arc::new(RwLock::new(HashMap::new())),
            redis: RedisService::new().await.unwrap(),
            broker: IggyBroker::new(&node_id.to_string()).await.unwrap(),
            users_service: UsersService::new(db.clone()),
            messages_service: MessagesService { db: db.clone() },
            servers_service: ServersService::new(db.clone()),
            files_service: FilesService::new(db),
        }
    }

    pub(crate) async fn broadcast_voice_event(&self, event: &ServerEvent) {
        let json = event.to_json();
        let (users, sockets) = tokio::join!(self.users.read(), self.voice_sockets.read());
        broadcast_to_voice_sockets(&users, &sockets, &json);
    }

    pub(crate) async fn lock_voice(&self, user_id: UserId) -> MutexGuard<'_, ()> {
        let shard = usize::from(user_id.0.as_bytes()[15]) % VOICE_LOCK_SHARDS;
        self.voice_locks[shard].lock().await
    }

    pub(crate) async fn owns_voice(
        &self,
        user_id: UserId,
        channel_id: ChannelId,
        sender: &Tx,
    ) -> bool {
        self.voice_sockets
            .read()
            .await
            .get(&user_id)
            .is_some_and(|socket| {
                socket.channel_id == channel_id && socket.sender.same_channel(sender)
            })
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

    pub(crate) async fn leave_voice_channel(&self, user_id: UserId) {
        let socket = self.voice_sockets.write().await.remove(&user_id);
        if let Some(VoiceSocket { channel_id, .. }) = socket {
            self.sfu.leave(channel_id, user_id).await;

            {
                let mut participants_guard = self.voice_participants.write().await;
                if let Some(participants) = participants_guard.get_mut(&channel_id) {
                    participants.remove(&user_id);
                    if participants.is_empty() {
                        participants_guard.remove(&channel_id);
                    }
                }
            }

            self.broadcast_voice_event(&ServerEvent::VoiceParticipantLeft {
                channel_id,
                user_id,
            })
            .await;

            tracing::info!("[Voice] User {user_id} left voice channel {channel_id}");
        }
    }
}

fn send_voice_signal(
    sockets: &HashMap<UserId, VoiceSocket>,
    channel_id: ChannelId,
    user_id: UserId,
    signal: VoiceSignalData,
) {
    if let Some(socket) = sockets
        .get(&user_id)
        .filter(|socket| socket.channel_id == channel_id)
    {
        let _ = socket
            .sender
            .send(ServerEvent::VoiceSignal { channel_id, signal }.to_json());
    }
}

fn broadcast_to_voice_sockets(
    users: &HashMap<UserId, Tx>,
    sockets: &HashMap<UserId, VoiceSocket>,
    json: &Arc<str>,
) {
    for sender in users.values() {
        let _ = sender.send(json.clone());
    }
    for (user_id, socket) in sockets {
        if !users
            .get(user_id)
            .is_some_and(|sender| sender.same_channel(&socket.sender))
        {
            let _ = socket.sender.send(json.clone());
        }
    }
}

impl FromRef<AppState> for UsersService {
    fn from_ref(state: &AppState) -> Self {
        state.users_service.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gilvave_core::dto::voice::VoiceSessionType;

    #[test]
    fn another_window_cannot_take_over_an_active_voice_socket() {
        let user = UserId::default();
        let channel = ChannelId::default();
        let (in_call, mut call_rx) = mpsc::unbounded_channel();
        let (other_window, mut other_rx) = mpsc::unbounded_channel();
        let users = HashMap::from([(user, other_window)]);
        let sockets = HashMap::from([(
            user,
            VoiceSocket {
                channel_id: channel,
                sender: in_call,
            },
        )]);
        let status = ServerEvent::VoiceVideoState {
            channel_id: channel,
            user_id: UserId::default(),
            is_camera_on: false,
            is_screen_sharing: true,
        }
        .to_json();
        broadcast_to_voice_sockets(&users, &sockets, &status);
        assert_eq!(call_rx.try_recv().ok(), Some(status.clone()));
        assert_eq!(other_rx.try_recv().ok(), Some(status));

        let signal = VoiceSignalData::Answer {
            session: VoiceSessionType::Publisher,
            sdp: String::new(),
        };
        let expected = ServerEvent::VoiceSignal {
            channel_id: channel,
            signal: signal.clone(),
        }
        .to_json();
        send_voice_signal(&sockets, channel, user, signal.clone());
        send_voice_signal(&sockets, ChannelId::default(), user, signal);
        assert_eq!(call_rx.try_recv().ok(), Some(expected));
        assert!(call_rx.try_recv().is_err());
        assert!(other_rx.try_recv().is_err());
    }
}
