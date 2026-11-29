use std::sync::{Arc, Weak, atomic::Ordering};

use dashmap::DashMap;
use gilvave_core::{
    dto::voice::{VoiceSessionType, VoiceSignalData},
    ids::{ChannelId, UserId},
};
use rtc::interceptor::{Registry, Slot};
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::event::RTCPeerConnectionIceEvent;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{RTCIceCandidateInit, RTCIceServer};
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};

use crate::error::SfuError;
use crate::keyframe_feedback::KeyframeFeedback;
use crate::session::{PeerSession, TrackKindType};

pub type SignalSender = Arc<dyn Fn(ChannelId, UserId, VoiceSignalData) + Send + Sync + 'static>;

struct PeerHandler {
    room: Weak<VoiceRoom>,
    session: Weak<PeerSession>,
    leg: VoiceSessionType,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PeerHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let (Some(room), Some(session), Ok(init)) = (
            self.room.upgrade(),
            self.session.upgrade(),
            event.candidate.to_json(),
        ) {
            (room.signal_sender)(
                room.channel_id,
                session.user_id,
                VoiceSignalData::IceCandidate {
                    session: self.leg,
                    candidate: init.candidate,
                    sdp_mid: init.sdp_mid,
                    sdp_mline_index: init.sdp_mline_index,
                },
            );
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if self.leg != VoiceSessionType::Publisher {
            return;
        }
        let (Some(room), Some(session)) = (self.room.upgrade(), self.session.upgrade()) else {
            return;
        };
        let kind = match track.kind().await {
            RtpCodecKind::Audio => {
                let stream_id = track.stream_id().await;
                let screen_id = session.screen_stream_id.read().await.clone();
                let is_screen_audio = screen_id.as_deref().is_some_and(|id| stream_id == id)
                    || stream_id.contains("screen");
                if is_screen_audio {
                    *session.screen_audio_track_remote.write().await = Some(track.clone());
                    session
                        .is_screen_audio_active
                        .store(true, Ordering::Relaxed);
                    TrackKindType::ScreenAudio
                } else {
                    TrackKindType::Audio
                }
            }
            RtpCodecKind::Video => {
                let stream_id = track.stream_id().await;
                let track_id = track.track_id().await;
                let screen_id = session.screen_stream_id.read().await.clone();
                let is_cam_active = session.is_camera_active.load(Ordering::Relaxed);
                let is_scr_active = session.is_screen_active.load(Ordering::Relaxed);
                let has_cam_track = session.camera_track_remote.read().await.is_some();
                let is_screen = if is_scr_active && !is_cam_active {
                    true
                } else if is_cam_active && !is_scr_active {
                    false
                } else if let Some(id) = screen_id.as_deref() {
                    stream_id == id
                } else {
                    stream_id.contains("screen")
                        || track_id.contains("screen")
                        || (!stream_id.contains("camera")
                            && !track_id.contains("camera")
                            && is_scr_active
                            && (!is_cam_active || has_cam_track))
                };
                if is_screen {
                    *session.screen_track_remote.write().await = Some(track.clone());
                    if screen_id.is_some() {
                        session.is_screen_active.store(true, Ordering::Relaxed);
                    }
                    TrackKindType::Screen
                } else {
                    *session.camera_track_remote.write().await = Some(track.clone());
                    TrackKindType::Camera
                }
            }
            _ => return,
        };
        let tx = match kind {
            TrackKindType::Audio => &session.audio_broadcast_tx,
            TrackKindType::Camera => &session.video_broadcast_tx,
            TrackKindType::Screen => &session.screen_broadcast_tx,
            TrackKindType::ScreenAudio => &session.screen_audio_broadcast_tx,
        }
        .clone();
        let poll_track = Arc::clone(&track);
        let ended_room = Weak::clone(&self.room);
        let ended_session = Weak::clone(&self.session);
        let ended_track = Arc::clone(&track);
        tokio::spawn(async move {
            while let Some(event) = poll_track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(packet) => {
                        let _ = tx.send(packet);
                    }
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
            if kind == TrackKindType::ScreenAudio
                && let (Some(room), Some(session)) = (ended_room.upgrade(), ended_session.upgrade())
            {
                let mut guard = session.screen_audio_track_remote.write().await;
                if guard
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &ended_track))
                {
                    *guard = None;
                    drop(guard);
                    session
                        .is_screen_audio_active
                        .store(false, Ordering::Relaxed);
                    room.refresh_subscribers().await;
                }
            }
        });
        if kind != TrackKindType::Audio {
            let stream_id = track.stream_id().await;
            let track_id = track.track_id().await;
            let ssrcs = track.ssrcs().await;
            tracing::info!(
                channel = %room.channel_id,
                publisher = %session.user_id,
                ?kind,
                %stream_id,
                %track_id,
                ?ssrcs,
                cam_active = session.is_camera_active.load(Ordering::Relaxed),
                scr_active = session.is_screen_active.load(Ordering::Relaxed),
                scr_audio_active = session.is_screen_audio_active.load(Ordering::Relaxed),
                "Received publisher track"
            );
            tokio::spawn(async move {
                room.refresh_subscribers().await;
            });
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if let Some(session) = self.session.upgrade() {
            tracing::debug!(user = %session.user_id, leg = ?self.leg, ?state, "Voice connection state changed");
        }
    }
}

/// A voice channel and its current WebRTC participants.
pub struct VoiceRoom {
    pub channel_id: ChannelId,
    pub participants: DashMap<UserId, Arc<PeerSession>>,
    signal_sender: SignalSender,
}

impl VoiceRoom {
    pub fn new(channel_id: ChannelId, signal_sender: SignalSender) -> Self {
        Self {
            channel_id,
            participants: DashMap::new(),
            signal_sender,
        }
    }

    pub fn add_participant(&self, user_id: UserId) -> Arc<PeerSession> {
        self.participants
            .entry(user_id)
            .or_insert_with(|| Arc::new(PeerSession::new(user_id)))
            .clone()
    }

    fn sessions(&self) -> Vec<Arc<PeerSession>> {
        self.participants
            .iter()
            .map(|entry| Arc::clone(entry.value()))
            .collect()
    }

    pub async fn remove_participant(&self, user_id: UserId) {
        if let Some((_, session)) = self.participants.remove(&user_id) {
            session.close().await;
            self.refresh_subscribers().await;
        }
    }

    pub async fn update_video_state(
        &self,
        user_id: UserId,
        is_camera_on: bool,
        is_screen_sharing: bool,
    ) {
        let Some(session) = self.participants.get(&user_id).map(|s| s.clone()) else {
            return;
        };
        session
            .is_camera_active
            .store(is_camera_on, Ordering::Relaxed);
        if !is_camera_on {
            *session.camera_track_remote.write().await = None;
        }
        if is_screen_sharing {
            session.is_screen_active.store(true, Ordering::Relaxed);
        } else {
            let mut screen_id = session.screen_stream_id.write().await;
            *screen_id = None;
            *session.screen_track_remote.write().await = None;
            *session.screen_audio_track_remote.write().await = None;
            session.is_screen_active.store(false, Ordering::Relaxed);
            session
                .is_screen_audio_active
                .store(false, Ordering::Relaxed);
        }
        self.refresh_subscribers().await;
    }

    async fn refresh_subscribers(&self) {
        for session in self.sessions() {
            if let Err(err) = self.refresh_subscriber(&session).await {
                tracing::error!(user = %session.user_id, %err, "Could not update voice subscriptions");
            }
        }
    }

    async fn refresh_subscriber(&self, session: &PeerSession) -> Result<(), SfuError> {
        let Some(pc) = session.subscriber_pc.read().await.clone() else {
            return Ok(());
        };
        let mut subscriptions = session.subscriptions.lock().await;
        // Keep the transceivers unchanged until the answer to their current offer arrives.
        if pc.pending_local_description().await.is_some() {
            return Ok(());
        }
        for (user, kind) in subscriptions.departed(|id, source| {
            self.participants
                .get(id)
                .is_some_and(|current| std::ptr::eq(current.value().as_ref(), source))
        }) {
            subscriptions.remove(pc.as_ref(), user, kind).await?;
        }
        for producer in self.sessions() {
            if producer.user_id == session.user_id || producer.publisher_pc.read().await.is_none() {
                continue;
            }
            subscriptions
                .add(pc.as_ref(), &producer, TrackKindType::Audio)
                .await?;
            let screen_audio_active = producer.is_screen_active.load(Ordering::Relaxed)
                && producer.is_screen_audio_active.load(Ordering::Relaxed);
            for (kind, active) in [
                (
                    TrackKindType::Camera,
                    producer.is_camera_active.load(Ordering::Relaxed),
                ),
                (
                    TrackKindType::Screen,
                    producer.is_screen_active.load(Ordering::Relaxed),
                ),
                (TrackKindType::ScreenAudio, screen_audio_active),
            ] {
                if active {
                    if let Err(err) = subscriptions.add(pc.as_ref(), &producer, kind).await {
                        tracing::warn!(viewer = %session.user_id, publisher = %producer.user_id, ?kind, %err, "Could not subscribe to media track");
                    }
                } else {
                    subscriptions
                        .remove(pc.as_ref(), producer.user_id, kind)
                        .await?;
                }
            }
        }
        if let Some(sdp) = subscriptions.pending_offer(pc.as_ref()).await? {
            tracing::info!(viewer = %session.user_id, "Sending subscriber media offer");
            (self.signal_sender)(
                self.channel_id,
                session.user_id,
                VoiceSignalData::Offer {
                    session: VoiceSessionType::Subscriber,
                    sdp,
                    screen_stream_id: None,
                },
            );
        }
        Ok(())
    }

    pub async fn handle_signal(
        self: &Arc<Self>,
        user_id: UserId,
        signal: VoiceSignalData,
    ) -> Result<(), SfuError> {
        let session = self
            .participants
            .get(&user_id)
            .map(|s| s.clone())
            .ok_or(SfuError::ParticipantNotFound(user_id))?;
        let leg = match &signal {
            VoiceSignalData::Offer { session, .. }
            | VoiceSignalData::Answer { session, .. }
            | VoiceSignalData::IceCandidate { session, .. } => *session,
        };
        let (connection, pending_ice) = match leg {
            VoiceSessionType::Publisher => (&session.publisher_pc, &session.pending_publisher_ice),
            VoiceSessionType::Subscriber => {
                (&session.subscriber_pc, &session.pending_subscriber_ice)
            }
        };
        match signal {
            VoiceSignalData::IceCandidate {
                candidate,
                sdp_mid,
                sdp_mline_index,
                ..
            } => {
                if candidate.trim().is_empty() {
                    return Ok(());
                }
                let candidate = RTCIceCandidateInit {
                    candidate,
                    sdp_mid,
                    sdp_mline_index,
                    username_fragment: None,
                    url: None,
                };
                let mut pending = pending_ice.write().await;
                let pc = connection.read().await.clone();
                if let Some(pc) = pc
                    && pc.remote_description().await.is_some()
                {
                    drop(pending);
                    pc.add_ice_candidate(candidate).await?;
                } else {
                    pending.push(candidate);
                }
                return Ok(());
            }
            VoiceSignalData::Offer {
                sdp,
                screen_stream_id,
                ..
            } => {
                let pc = self.ensure_connection(&session, leg).await?;
                if leg == VoiceSessionType::Publisher {
                    let prev_screen_id = session.screen_stream_id.read().await.clone();
                    let active_id = screen_stream_id.as_deref().or(prev_screen_id.as_deref());
                    if session.is_screen_audio_active.load(Ordering::Relaxed) {
                        let keep_screen_audio =
                            active_id.is_some_and(|id| sdp_has_active_screen_audio(&sdp, id));
                        if !keep_screen_audio {
                            *session.screen_audio_track_remote.write().await = None;
                            session
                                .is_screen_audio_active
                                .store(false, Ordering::Relaxed);
                        }
                    }
                    *session.screen_stream_id.write().await = screen_stream_id;
                }
                pc.set_remote_description(RTCSessionDescription::offer(sdp)?)
                    .await?;
                let answer = pc.create_answer(None).await?;
                pc.set_local_description(answer.clone()).await?;
                (self.signal_sender)(
                    self.channel_id,
                    user_id,
                    VoiceSignalData::Answer {
                        session: leg,
                        sdp: answer.sdp,
                    },
                );
            }
            VoiceSignalData::Answer { sdp, .. } => {
                let Some(pc) = connection.read().await.clone() else {
                    return Ok(());
                };
                pc.set_remote_description(RTCSessionDescription::answer(sdp)?)
                    .await?;
            }
        }
        let pc = connection.read().await.clone();
        if let Some(pc) = pc {
            let pending = std::mem::take(&mut *pending_ice.write().await);
            for candidate in pending {
                let _ = pc.add_ice_candidate(candidate).await;
            }
        }
        match leg {
            VoiceSessionType::Publisher => {
                self.ensure_connection(&session, VoiceSessionType::Subscriber)
                    .await?;
                self.refresh_subscribers().await;
            }
            VoiceSessionType::Subscriber => {
                session
                    .subscriptions
                    .lock()
                    .await
                    .sync_payload_types()
                    .await;
                self.refresh_subscriber(&session).await?;
                let room_weak = Arc::downgrade(self);
                for producer in self.sessions() {
                    if producer.user_id != user_id {
                        producer.request_key_frame(TrackKindType::Camera).await;
                        producer.request_key_frame(TrackKindType::Screen).await;
                    }
                }
                // Static screen shares emit no periodic frames until a PLI arrives after the viewer's decoder binds.
                tokio::spawn(async move {
                    for delay_ms in [300_u64, 1200, 2500] {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        let Some(room) = room_weak.upgrade() else {
                            break;
                        };
                        if !room.participants.contains_key(&user_id) {
                            break;
                        }
                        for producer in room.sessions() {
                            if producer.user_id != user_id {
                                if producer.is_camera_active.load(Ordering::Relaxed) {
                                    producer.request_key_frame(TrackKindType::Camera).await;
                                }
                                if producer.is_screen_active.load(Ordering::Relaxed) {
                                    producer.request_key_frame(TrackKindType::Screen).await;
                                }
                            }
                        }
                    }
                });
            }
        }
        Ok(())
    }

    async fn ensure_connection(
        self: &Arc<Self>,
        session: &Arc<PeerSession>,
        leg: VoiceSessionType,
    ) -> Result<Arc<dyn PeerConnection>, SfuError> {
        let connection = match leg {
            VoiceSessionType::Publisher => &session.publisher_pc,
            VoiceSessionType::Subscriber => &session.subscriber_pc,
        };
        let mut guard = connection.write().await;
        if let Some(pc) = guard.as_ref() {
            return Ok(pc.clone());
        }
        let handler = PeerHandler {
            room: Arc::downgrade(self),
            session: Arc::downgrade(session),
            leg,
        };
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        let registry = if leg == VoiceSessionType::Subscriber {
            // Place feedback delivery after the standard RTCP interceptors.
            registry.with(Slot::from(14_000), KeyframeFeedback::default())
        } else {
            registry
        };
        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(vec![RTCIceServer {
                urls: vec!["stun:stun.l.google.com:19302".to_string()],
                ..Default::default()
            }])
            .build();
        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(config)
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(Arc::new(handler))
                .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
                .build()
                .await?,
        );
        *guard = Some(pc.clone());
        Ok(pc)
    }
}

fn sdp_has_active_screen_audio(sdp: &str, screen_stream_id: &str) -> bool {
    let mut in_audio = false;
    let mut has_screen_msid = false;
    let mut is_inactive = false;

    for line in sdp.lines() {
        if line.starts_with("m=") {
            if in_audio && has_screen_msid && !is_inactive {
                return true;
            }
            in_audio = line.starts_with("m=audio ");
            has_screen_msid = false;
            is_inactive = false;
            continue;
        }
        if !in_audio {
            continue;
        }
        if line == "a=inactive" || line == "a=recvonly" {
            is_inactive = true;
        } else if let Some(rest) = line.strip_prefix("a=msid:")
            && rest.split_whitespace().next() == Some(screen_stream_id)
        {
            has_screen_msid = true;
        }
    }

    in_audio && has_screen_msid && !is_inactive
}

#[cfg(test)]
mod tests {
    use super::sdp_has_active_screen_audio;

    #[test]
    fn detects_active_screen_audio_msid_in_sdp() {
        let sdp = "v=0\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
            a=sendrecv\r\n\
            a=msid:mic-stream-1 mic-track-1\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
            a=sendonly\r\n\
            a=msid:screen-stream-42 scr-aud-1\r\n";
        assert!(sdp_has_active_screen_audio(sdp, "screen-stream-42"));
        assert!(!sdp_has_active_screen_audio(sdp, "other-stream"));
    }

    #[test]
    fn ignores_inactive_screen_audio_section() {
        let sdp = "v=0\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
            a=inactive\r\n\
            a=msid:screen-stream-42 scr-aud-1\r\n";
        assert!(!sdp_has_active_screen_audio(sdp, "screen-stream-42"));
    }
}
