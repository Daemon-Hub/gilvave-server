use dashmap::DashMap;
use std::sync::Arc;

use gilvave_core::{
    dto::voice::VoiceSignalData,
    ids::{ChannelId, UserId},
};

use crate::error::SfuError;
use crate::room::{SignalSender, VoiceRoom};
use crate::session::PeerSession;

/// Central SFU Voice Router managing all active voice rooms and WebRTC signaling sessions.
pub struct VoiceRouter {
    rooms: DashMap<ChannelId, Arc<VoiceRoom>>,
    signal_sender: SignalSender,
}

impl VoiceRouter {
    pub fn new(signal_sender: SignalSender) -> Self {
        Self {
            rooms: DashMap::new(),
            signal_sender,
        }
    }

    /// Retrieves an existing room or instantiates a new one for the given channel.
    pub fn get_or_create_room(&self, channel_id: ChannelId) -> Arc<VoiceRoom> {
        self.rooms
            .entry(channel_id)
            .or_insert_with(|| Arc::new(VoiceRoom::new(channel_id, self.signal_sender.clone())))
            .clone()
    }

    /// Adds a user into a voice channel's SFU room.
    pub fn join(&self, channel_id: ChannelId, user_id: UserId) -> Arc<PeerSession> {
        let room = self
            .rooms
            .entry(channel_id)
            .or_insert_with(|| Arc::new(VoiceRoom::new(channel_id, self.signal_sender.clone())));
        room.add_participant(user_id)
    }

    /// Disconnects a user from a voice channel's SFU room and cleans up empty rooms.
    pub async fn leave(&self, channel_id: ChannelId, user_id: UserId) {
        if let Some(room) = self.rooms.get(&channel_id).map(|r| r.clone()) {
            room.remove_participant(user_id).await;
            if self
                .rooms
                .remove_if(&channel_id, |_, current| {
                    Arc::ptr_eq(current, &room) && current.participants.is_empty()
                })
                .is_some()
            {
                tracing::info!("[SFU] Voice room {} disposed (empty)", channel_id);
            }
        }
    }

    /// Updates video states for a participant in the voice room.
    pub async fn update_video_state(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
        is_camera_on: bool,
        is_screen_sharing: bool,
    ) {
        if let Some(room) = self.rooms.get(&channel_id).map(|r| r.clone()) {
            room.update_video_state(user_id, is_camera_on, is_screen_sharing)
                .await;
        }
    }

    /// Dispatches an incoming WebRTC signal to the appropriate room.
    pub async fn handle_signal(
        &self,
        channel_id: ChannelId,
        user_id: UserId,
        signal: VoiceSignalData,
    ) -> Result<(), SfuError> {
        let room = self
            .rooms
            .get(&channel_id)
            .map(|r| r.clone())
            .ok_or(SfuError::RoomNotFound(channel_id))?;

        room.handle_signal(user_id, signal).await
    }
}
