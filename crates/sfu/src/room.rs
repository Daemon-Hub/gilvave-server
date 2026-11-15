use dashmap::DashMap;
use std::sync::Arc;

use gilvave_core::{
    dto::voice::{VoiceSessionType, VoiceSignalData},
    ids::{ChannelId, UserId},
};
use rtc::interceptor::Registry;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::peer_connection::event::RTCPeerConnectionIceEvent;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{RTCIceCandidateInit, RTCIceServer};
use rtc::rtp_transceiver::rtp_sender::RTCRtpCodec;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler};

use crate::error::SfuError;
use crate::session::{PeerSession, TrackKindType};

pub type SignalSender = Arc<dyn Fn(ChannelId, UserId, VoiceSignalData) + Send + Sync + 'static>;

#[derive(Clone)]
struct PublisherHandler {
    channel_id: ChannelId,
    user_id: UserId,
    audio_broadcast_tx: tokio::sync::broadcast::Sender<rtc::rtp::Packet>,
    video_broadcast_tx: tokio::sync::broadcast::Sender<rtc::rtp::Packet>,
    screen_broadcast_tx: tokio::sync::broadcast::Sender<rtc::rtp::Packet>,
    camera_track_remote: Arc<tokio::sync::RwLock<Option<Arc<dyn TrackRemote>>>>,
    screen_track_remote: Arc<tokio::sync::RwLock<Option<Arc<dyn TrackRemote>>>>,
    signal_sender: SignalSender,
    room_participants: DashMap<UserId, Arc<PeerSession>>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for PublisherHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(init) = event.candidate.to_json() {
            (self.signal_sender)(
                self.channel_id,
                self.user_id,
                VoiceSignalData::IceCandidate {
                    session: VoiceSessionType::Publisher,
                    candidate: init.candidate,
                    sdp_mid: init.sdp_mid,
                    sdp_mline_index: init.sdp_mline_index,
                },
            );
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let kind = track.kind().await;
        let stream_id = track.stream_id().await;
        let track_id = track.track_id().await;
        let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
        let codec = track.codec(ssrc).await;
        tracing::info!(
            "[SFU] Ingress track received from user {}: kind={:?}, ssrc={}, codec={:?}, track_id={}, stream_id={}",
            self.user_id,
            kind,
            ssrc,
            codec,
            track_id,
            stream_id
        );

        match kind {
            rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Audio => {
                let broadcast_tx = self.audio_broadcast_tx.clone();
                let user_id = self.user_id;
                tokio::spawn(async move {
                    let mut packet_count = 0u64;
                    while let Some(evt) = track.poll().await {
                        if let TrackRemoteEvent::OnRtpPacket(packet) = evt {
                            packet_count += 1;
                            if packet_count == 1 || packet_count.is_multiple_of(500) {
                                tracing::info!(
                                    "[SFU] Ingress: received {packet_count} RTP audio packets from user {user_id}"
                                );
                            }
                            let _ = broadcast_tx.send(packet);
                        }
                    }
                    tracing::info!("[SFU] Ingress audio track ended for user {user_id}");
                });
            }
            rtc::rtp_transceiver::rtp_sender::RtpCodecKind::Video => {
                let session_opt = self.room_participants.get(&self.user_id).map(|e| e.clone());
                let is_screen = if stream_id.contains("screen") || track_id.contains("screen") {
                    true
                } else if stream_id.contains("camera") || track_id.contains("camera") {
                    false
                } else if let Some(ref s) = session_opt {
                    if s.is_screen_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                        && !s
                            .is_camera_active
                            .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        true
                    } else if s
                        .is_camera_active
                        .load(std::sync::atomic::Ordering::Relaxed)
                        && !s
                            .is_screen_active
                            .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        false
                    } else {
                        s.camera_track_remote.read().await.is_some()
                    }
                } else {
                    false
                };

                let (broadcast_tx, track_type) = if is_screen {
                    *self.screen_track_remote.write().await = Some(track.clone());
                    if let Some(ref s) = session_opt {
                        *s.screen_codec.write().await = codec.clone();
                    }
                    (self.screen_broadcast_tx.clone(), TrackKindType::Screen)
                } else {
                    *self.camera_track_remote.write().await = Some(track.clone());
                    if let Some(ref s) = session_opt {
                        *s.camera_codec.write().await = codec.clone();
                    }
                    (self.video_broadcast_tx.clone(), TrackKindType::Camera)
                };

                let user_id = self.user_id;
                let track_remote = track.clone();
                let btx = broadcast_tx.clone();
                let session_for_pli = session_opt.clone();
                tokio::spawn(async move {
                    let mut packet_count = 0u64;
                    while let Some(evt) = track_remote.poll().await {
                        if let TrackRemoteEvent::OnRtpPacket(packet) = evt {
                            packet_count += 1;
                            if (packet_count == 1 || packet_count == 30 || packet_count == 90)
                                && let Some(ref s) = session_for_pli
                            {
                                s.request_key_frame(track_type).await;
                            }
                            if packet_count == 1 || packet_count.is_multiple_of(500) {
                                tracing::info!(
                                    "[SFU] Ingress: received {packet_count} RTP video ({:?}) packets from user {user_id}",
                                    track_type
                                );
                            }
                            let _ = btx.send(packet);
                        }
                    }
                    tracing::info!(
                        "[SFU] Ingress video ({:?}) track ended for user {user_id}",
                        track_type
                    );
                });

                Self::link_video_track_to_subscribers(
                    self.channel_id,
                    self.user_id,
                    track_type,
                    codec,
                    &broadcast_tx,
                    &self.room_participants,
                    &self.signal_sender,
                )
                .await;
            }
            _ => {
                tracing::debug!("[SFU] Ingress track of unknown kind {:?} ignored", kind);
            }
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::debug!(
            "[SFU] Publisher PC state change for user {}: {:?}",
            self.user_id,
            state
        );
    }
}

impl PublisherHandler {
    async fn link_video_track_to_subscribers(
        channel_id: ChannelId,
        producer_user_id: UserId,
        track_type: TrackKindType,
        codec: Option<RTCRtpCodec>,
        broadcast_tx: &tokio::sync::broadcast::Sender<rtc::rtp::Packet>,
        participants: &DashMap<UserId, Arc<PeerSession>>,
        signal_sender: &SignalSender,
    ) {
        for entry in participants.iter() {
            let sub_user_id = *entry.key();
            if sub_user_id == producer_user_id {
                continue;
            }

            let sub_session = entry.value();
            let sub_pc = {
                let guard = sub_session.subscriber_pc.read().await;
                guard.clone()
            };
            let sub_pc = match sub_pc {
                Some(pc) => pc,
                None => {
                    let mut guard = sub_session.subscriber_pc.write().await;
                    if let Some(pc) = guard.as_ref() {
                        Arc::clone(pc)
                    } else {
                        let handler = Arc::new(SubscriberHandler {
                            channel_id,
                            user_id: sub_user_id,
                            signal_sender: signal_sender.clone(),
                        });
                        match VoiceRoom::create_base_pc(handler).await {
                            Ok(pc) => {
                                *guard = Some(Arc::clone(&pc));
                                pc
                            }
                            Err(e) => {
                                tracing::error!(
                                    "[SFU] Failed to create subscriber PC for {sub_user_id}: {:?}",
                                    e
                                );
                                continue;
                            }
                        }
                    }
                }
            };

            let mut subscribed_tracks = sub_session.subscribed_tracks.write().await;
            if subscribed_tracks.contains_key(&(producer_user_id, track_type)) {
                continue;
            }

            let (local_track, track_ssrc, pt) =
                PeerSession::create_local_video_track(producer_user_id, track_type, codec.clone());
            match sub_pc
                .add_track(Arc::clone(&local_track) as Arc<dyn TrackLocal>)
                .await
            {
                Ok(_) => {
                    let mut broadcast_rx = broadcast_tx.subscribe();
                    let forward_track = Arc::clone(&local_track);
                    let target_user_id = sub_user_id;
                    tokio::spawn(async move {
                        let mut count = 0u64;
                        while let Ok(mut packet) = broadcast_rx.recv().await {
                            packet.header.ssrc = track_ssrc;
                            packet.header.payload_type = pt;
                            packet.header.extension = false;
                            packet.header.extension_profile = 0;
                            packet.header.extensions_padding = 0;
                            packet.header.extensions.clear();
                            count += 1;
                            if count == 1 || count.is_multiple_of(500) {
                                tracing::info!(
                                    "[SFU] Forwarded {count} RTP video ({:?}, pt={pt}) packets from user {producer_user_id} to subscriber {target_user_id}",
                                    track_type
                                );
                            }
                            if let Err(e) = forward_track.write_rtp(packet).await {
                                tracing::trace!("[SFU] forward_track.write_rtp video: {:?}", e);
                            }
                        }
                    });

                    let mut offer_res = sub_pc.create_offer(None).await;
                    if offer_res.is_err() {
                        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;
                        offer_res = sub_pc.create_offer(None).await;
                    }
                    match offer_res {
                        Ok(offer) => {
                            if let Err(e) = sub_pc.set_local_description(offer.clone()).await {
                                tracing::error!(
                                    "[SFU] Failed to set_local_description for subscriber {sub_user_id}: {:?}",
                                    e
                                );
                            } else {
                                subscribed_tracks.insert(
                                    (producer_user_id, track_type),
                                    (local_track, track_ssrc),
                                );
                                tracing::info!(
                                    "[SFU] Sent subscriber offer with {:?} track from producer {producer_user_id} to subscriber {sub_user_id}",
                                    track_type
                                );
                                (signal_sender)(
                                    channel_id,
                                    sub_user_id,
                                    VoiceSignalData::Offer {
                                        session: VoiceSessionType::Subscriber,
                                        sdp: offer.sdp,
                                    },
                                );
                            }
                        }
                        Err(e) => {
                            tracing::error!(
                                "[SFU] Failed to create_offer for subscriber {sub_user_id}: {:?}",
                                e
                            );
                        }
                    }

                    if let Some(producer_session) = participants.get(&producer_user_id) {
                        let ps = producer_session.clone();
                        tokio::spawn(async move {
                            ps.request_key_frame(track_type).await;
                            tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
                            ps.request_key_frame(track_type).await;
                            tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
                            ps.request_key_frame(track_type).await;
                            tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
                            ps.request_key_frame(track_type).await;
                        });
                    }
                }
                Err(e) => {
                    tracing::error!(
                        "[SFU] Failed to add {:?} track to subscriber {sub_user_id}: {:?}",
                        track_type,
                        e
                    );
                }
            }
        }
    }
}

#[derive(Clone)]
struct SubscriberHandler {
    channel_id: ChannelId,
    user_id: UserId,
    signal_sender: SignalSender,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for SubscriberHandler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(init) = event.candidate.to_json() {
            (self.signal_sender)(
                self.channel_id,
                self.user_id,
                VoiceSignalData::IceCandidate {
                    session: VoiceSessionType::Subscriber,
                    candidate: init.candidate,
                    sdp_mid: init.sdp_mid,
                    sdp_mline_index: init.sdp_mline_index,
                },
            );
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::debug!(
            "[SFU] Subscriber PC state change for user {}: {:?}",
            self.user_id,
            state
        );
    }
}

/// A single voice channel room hosting publishers and subscriber forwarding loops.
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

    /// Registers a new participant into the room session map.
    pub fn add_participant(&self, user_id: UserId) -> Arc<PeerSession> {
        self.participants
            .entry(user_id)
            .or_insert_with(|| Arc::new(PeerSession::new(user_id)))
            .clone()
    }

    /// Gracefully removes a participant from the room and disposes resources.
    pub async fn remove_participant(&self, user_id: UserId) {
        if let Some((_, session)) = self.participants.remove(&user_id) {
            session.close().await;
            for other_entry in self.participants.iter() {
                other_entry
                    .value()
                    .subscribed_tracks
                    .write()
                    .await
                    .retain(|(uid, _), _| *uid != user_id);
            }
            tracing::info!(
                "[SFU] User {} disconnected from voice room {}",
                user_id,
                self.channel_id
            );
        }
    }

    /// Updates the active video states (camera, screen sharing) for a participant.
    pub async fn update_video_state(
        &self,
        user_id: UserId,
        is_camera_on: bool,
        is_screen_sharing: bool,
    ) {
        if let Some(session) = self.participants.get(&user_id) {
            session
                .is_camera_active
                .store(is_camera_on, std::sync::atomic::Ordering::Relaxed);
            session
                .is_screen_active
                .store(is_screen_sharing, std::sync::atomic::Ordering::Relaxed);

            if is_screen_sharing && session.screen_track_remote.read().await.is_some() {
                let codec = session.screen_codec.read().await.clone();
                PublisherHandler::link_video_track_to_subscribers(
                    self.channel_id,
                    user_id,
                    TrackKindType::Screen,
                    codec,
                    &session.screen_broadcast_tx,
                    &self.participants,
                    &self.signal_sender,
                )
                .await;
            }

            if is_camera_on && session.camera_track_remote.read().await.is_some() {
                let codec = session.camera_codec.read().await.clone();
                PublisherHandler::link_video_track_to_subscribers(
                    self.channel_id,
                    user_id,
                    TrackKindType::Camera,
                    codec,
                    &session.video_broadcast_tx,
                    &self.participants,
                    &self.signal_sender,
                )
                .await;
            }

            if !is_camera_on {
                *session.camera_track_remote.write().await = None;
                *session.camera_codec.write().await = None;
                for other_entry in self.participants.iter() {
                    other_entry
                        .value()
                        .subscribed_tracks
                        .write()
                        .await
                        .remove(&(user_id, TrackKindType::Camera));
                }
            }
            if !is_screen_sharing {
                *session.screen_track_remote.write().await = None;
                *session.screen_codec.write().await = None;
                for other_entry in self.participants.iter() {
                    other_entry
                        .value()
                        .subscribed_tracks
                        .write()
                        .await
                        .remove(&(user_id, TrackKindType::Screen));
                }
            }
        }
    }

    /// Handles WebRTC signaling signals (Offer, Answer, IceCandidate) for a participant.
    pub async fn handle_signal(
        &self,
        user_id: UserId,
        signal: VoiceSignalData,
    ) -> Result<(), SfuError> {
        let session = self
            .participants
            .get(&user_id)
            .map(|s| s.clone())
            .ok_or(SfuError::ParticipantNotFound(user_id))?;

        match signal {
            VoiceSignalData::Offer {
                session: session_type,
                sdp,
            } => match session_type {
                VoiceSessionType::Publisher => {
                    self.handle_publisher_offer(&session, sdp).await?;
                }
                VoiceSessionType::Subscriber => {
                    self.handle_subscriber_offer(&session, sdp).await?;
                }
            },
            VoiceSignalData::Answer {
                session: session_type,
                sdp,
            } => {
                let desc = RTCSessionDescription::answer(sdp)?;
                match session_type {
                    VoiceSessionType::Publisher => {
                        if let Some(pc) = session.publisher_pc.read().await.as_ref() {
                            pc.set_remote_description(desc).await?;
                            let pending = session
                                .pending_publisher_ice
                                .write()
                                .await
                                .drain(..)
                                .collect::<Vec<_>>();
                            for cand in pending {
                                let _ = pc.add_ice_candidate(cand).await;
                            }
                        }
                    }
                    VoiceSessionType::Subscriber => {
                        if let Some(pc) = session.subscriber_pc.read().await.as_ref() {
                            pc.set_remote_description(desc).await?;
                            let pending = session
                                .pending_subscriber_ice
                                .write()
                                .await
                                .drain(..)
                                .collect::<Vec<_>>();
                            for cand in pending {
                                let _ = pc.add_ice_candidate(cand).await;
                            }

                            let mut other_sessions = Vec::new();
                            for other_entry in self.participants.iter() {
                                if *other_entry.key() != user_id {
                                    let other_session = other_entry.value().clone();
                                    other_session.request_key_frame(TrackKindType::Camera).await;
                                    other_session.request_key_frame(TrackKindType::Screen).await;
                                    other_sessions.push(other_session);
                                }
                            }
                            if !other_sessions.is_empty() {
                                tokio::spawn(async move {
                                    tokio::time::sleep(tokio::time::Duration::from_millis(350))
                                        .await;
                                    for session in other_sessions {
                                        session.request_key_frame(TrackKindType::Camera).await;
                                        session.request_key_frame(TrackKindType::Screen).await;
                                    }
                                });
                            }
                        }
                    }
                }
            }
            VoiceSignalData::IceCandidate {
                session: session_type,
                candidate,
                sdp_mid,
                sdp_mline_index,
            } => {
                if candidate.trim().is_empty() {
                    return Ok(());
                }

                let cand_init = RTCIceCandidateInit {
                    candidate,
                    sdp_mid,
                    sdp_mline_index,
                    username_fragment: None,
                    url: None,
                };

                match session_type {
                    VoiceSessionType::Publisher => {
                        let pc_lock = session.publisher_pc.read().await;
                        if let Some(pc) = pc_lock.as_ref() {
                            if pc.remote_description().await.is_some() {
                                pc.add_ice_candidate(cand_init).await?;
                            } else {
                                session.pending_publisher_ice.write().await.push(cand_init);
                            }
                        } else {
                            session.pending_publisher_ice.write().await.push(cand_init);
                        }
                    }
                    VoiceSessionType::Subscriber => {
                        let pc_lock = session.subscriber_pc.read().await;
                        if let Some(pc) = pc_lock.as_ref() {
                            if pc.remote_description().await.is_some() {
                                pc.add_ice_candidate(cand_init).await?;
                            } else {
                                session.pending_subscriber_ice.write().await.push(cand_init);
                            }
                        } else {
                            session.pending_subscriber_ice.write().await.push(cand_init);
                        }
                    }
                }
            }
        }

        Ok(())
    }

    async fn create_base_pc(
        handler: Arc<dyn PeerConnectionEventHandler>,
    ) -> Result<Arc<dyn PeerConnection>, SfuError> {
        let mut media_engine = MediaEngine::default();
        media_engine.register_default_codecs()?;
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;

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
                .with_handler(handler)
                .with_udp_addrs(vec!["0.0.0.0:0".to_string()])
                .build()
                .await?,
        );

        Ok(pc)
    }

    async fn ensure_subscriber_pc(
        &self,
        session: &Arc<PeerSession>,
    ) -> Result<Arc<dyn PeerConnection>, SfuError> {
        {
            let sub_pc_guard = session.subscriber_pc.read().await;
            if let Some(pc) = sub_pc_guard.as_ref() {
                return Ok(Arc::clone(pc));
            }
        }

        let mut sub_pc_guard = session.subscriber_pc.write().await;
        if let Some(pc) = sub_pc_guard.as_ref() {
            return Ok(Arc::clone(pc));
        }

        let handler = Arc::new(SubscriberHandler {
            channel_id: self.channel_id,
            user_id: session.user_id,
            signal_sender: self.signal_sender.clone(),
        });

        let pc = Self::create_base_pc(handler).await?;
        *sub_pc_guard = Some(Arc::clone(&pc));
        Ok(pc)
    }

    async fn handle_publisher_offer(
        &self,
        session: &Arc<PeerSession>,
        sdp: String,
    ) -> Result<(), SfuError> {
        let existing_pc = {
            let guard = session.publisher_pc.read().await;
            guard.clone()
        };

        let pc = match existing_pc {
            Some(p) => p,
            None => {
                let handler = Arc::new(PublisherHandler {
                    channel_id: self.channel_id,
                    user_id: session.user_id,
                    audio_broadcast_tx: session.audio_broadcast_tx.clone(),
                    video_broadcast_tx: session.video_broadcast_tx.clone(),
                    screen_broadcast_tx: session.screen_broadcast_tx.clone(),
                    camera_track_remote: session.camera_track_remote.clone(),
                    screen_track_remote: session.screen_track_remote.clone(),
                    signal_sender: self.signal_sender.clone(),
                    room_participants: self.participants.clone(),
                });
                let new_pc = Self::create_base_pc(handler).await?;
                *session.publisher_pc.write().await = Some(Arc::clone(&new_pc));
                new_pc
            }
        };

        let desc = RTCSessionDescription::offer(sdp)?;
        pc.set_remote_description(desc).await?;

        let answer = pc.create_answer(None).await?;
        pc.set_local_description(answer.clone()).await?;

        let pending = session
            .pending_publisher_ice
            .write()
            .await
            .drain(..)
            .collect::<Vec<_>>();
        for cand in pending {
            let _ = pc.add_ice_candidate(cand).await;
        }

        (self.signal_sender)(
            self.channel_id,
            session.user_id,
            VoiceSignalData::Answer {
                session: VoiceSessionType::Publisher,
                sdp: answer.sdp,
            },
        );

        // Ensure subscriber_pc is ready for receiving incoming media from others
        let _ = self.ensure_subscriber_pc(session).await;

        // Link all existing producers in this room to this subscriber
        self.link_existing_producers_to_subscriber(session).await;

        // Notify existing subscribers in this room about the new publisher audio track
        self.link_new_publisher_to_existing_subscribers(
            session.user_id,
            &session.audio_broadcast_tx,
        )
        .await;

        if session.screen_track_remote.read().await.is_some() {
            let codec = session.screen_codec.read().await.clone();
            PublisherHandler::link_video_track_to_subscribers(
                self.channel_id,
                session.user_id,
                TrackKindType::Screen,
                codec,
                &session.screen_broadcast_tx,
                &self.participants,
                &self.signal_sender,
            )
            .await;
        }

        if session.camera_track_remote.read().await.is_some() {
            let codec = session.camera_codec.read().await.clone();
            PublisherHandler::link_video_track_to_subscribers(
                self.channel_id,
                session.user_id,
                TrackKindType::Camera,
                codec,
                &session.video_broadcast_tx,
                &self.participants,
                &self.signal_sender,
            )
            .await;
        }

        Ok(())
    }

    async fn handle_subscriber_offer(
        &self,
        session: &Arc<PeerSession>,
        sdp: String,
    ) -> Result<(), SfuError> {
        let existing_pc = {
            let guard = session.subscriber_pc.read().await;
            guard.clone()
        };

        let pc = match existing_pc {
            Some(p) => p,
            None => {
                let handler = Arc::new(SubscriberHandler {
                    channel_id: self.channel_id,
                    user_id: session.user_id,
                    signal_sender: self.signal_sender.clone(),
                });
                let new_pc = Self::create_base_pc(handler).await?;
                *session.subscriber_pc.write().await = Some(Arc::clone(&new_pc));
                new_pc
            }
        };

        let desc = RTCSessionDescription::offer(sdp)?;
        pc.set_remote_description(desc).await?;

        let answer = pc.create_answer(None).await?;
        pc.set_local_description(answer.clone()).await?;

        let pending = session
            .pending_subscriber_ice
            .write()
            .await
            .drain(..)
            .collect::<Vec<_>>();
        for cand in pending {
            let _ = pc.add_ice_candidate(cand).await;
        }

        (self.signal_sender)(
            self.channel_id,
            session.user_id,
            VoiceSignalData::Answer {
                session: VoiceSessionType::Subscriber,
                sdp: answer.sdp,
            },
        );

        // Link all existing producers in this room to this subscriber
        self.link_existing_producers_to_subscriber(session).await;

        Ok(())
    }

    async fn link_existing_producers_to_subscriber(&self, session: &Arc<PeerSession>) {
        let sub_pc = match self.ensure_subscriber_pc(session).await {
            Ok(pc) => pc,
            Err(_) => return,
        };

        let mut tracks_added = false;
        let mut keyframes_to_request: Vec<(Arc<PeerSession>, TrackKindType)> = Vec::new();

        for entry in self.participants.iter() {
            let other_user_id = *entry.key();
            if other_user_id == session.user_id {
                continue;
            }

            let other_session = entry.value();
            if other_session.publisher_pc.read().await.is_none() {
                continue;
            }

            // 1. Audio track forwarding
            {
                let mut subscribed_tracks = session.subscribed_tracks.write().await;
                if let std::collections::hash_map::Entry::Vacant(e) =
                    subscribed_tracks.entry((other_user_id, TrackKindType::Audio))
                {
                    let (track, track_ssrc) = PeerSession::create_local_audio_track(other_user_id);
                    if sub_pc
                        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
                        .await
                        .is_ok()
                    {
                        let mut broadcast_rx = other_session.audio_broadcast_tx.subscribe();
                        let forward_track = Arc::clone(&track);
                        let _target_user_id = session.user_id;
                        tokio::spawn(async move {
                            while let Ok(mut packet) = broadcast_rx.recv().await {
                                packet.header.ssrc = track_ssrc;
                                packet.header.payload_type = 111;
                                packet.header.extension = false;
                                packet.header.extension_profile = 0;
                                packet.header.extensions_padding = 0;
                                packet.header.extensions.clear();
                                let _ = forward_track.write_rtp(packet).await;
                            }
                        });

                        e.insert((track, track_ssrc));
                        tracks_added = true;
                    }
                }
            }

            // 2. Camera video track forwarding if producer has active camera
            if other_session.camera_track_remote.read().await.is_some() {
                let mut subscribed_tracks = session.subscribed_tracks.write().await;
                if let std::collections::hash_map::Entry::Vacant(e) =
                    subscribed_tracks.entry((other_user_id, TrackKindType::Camera))
                {
                    let codec = other_session.camera_codec.read().await.clone();
                    let (track, track_ssrc, pt) = PeerSession::create_local_video_track(
                        other_user_id,
                        TrackKindType::Camera,
                        codec,
                    );
                    if sub_pc
                        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
                        .await
                        .is_ok()
                    {
                        let mut broadcast_rx = other_session.video_broadcast_tx.subscribe();
                        let forward_track = Arc::clone(&track);
                        tokio::spawn(async move {
                            while let Ok(mut packet) = broadcast_rx.recv().await {
                                packet.header.ssrc = track_ssrc;
                                packet.header.payload_type = pt;
                                packet.header.extension = false;
                                packet.header.extension_profile = 0;
                                packet.header.extensions_padding = 0;
                                packet.header.extensions.clear();
                                let _ = forward_track.write_rtp(packet).await;
                            }
                        });

                        e.insert((track, track_ssrc));
                        tracks_added = true;
                        keyframes_to_request.push((other_session.clone(), TrackKindType::Camera));
                    }
                }
            }

            // 3. Screen video track forwarding if producer has active screen share
            if other_session.screen_track_remote.read().await.is_some() {
                let mut subscribed_tracks = session.subscribed_tracks.write().await;
                if let std::collections::hash_map::Entry::Vacant(e) =
                    subscribed_tracks.entry((other_user_id, TrackKindType::Screen))
                {
                    let codec = other_session.screen_codec.read().await.clone();
                    let (track, track_ssrc, pt) = PeerSession::create_local_video_track(
                        other_user_id,
                        TrackKindType::Screen,
                        codec,
                    );
                    if sub_pc
                        .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
                        .await
                        .is_ok()
                    {
                        let mut broadcast_rx = other_session.screen_broadcast_tx.subscribe();
                        let forward_track = Arc::clone(&track);
                        tokio::spawn(async move {
                            while let Ok(mut packet) = broadcast_rx.recv().await {
                                packet.header.ssrc = track_ssrc;
                                packet.header.payload_type = pt;
                                packet.header.extension = false;
                                packet.header.extension_profile = 0;
                                packet.header.extensions_padding = 0;
                                packet.header.extensions.clear();
                                let _ = forward_track.write_rtp(packet).await;
                            }
                        });

                        e.insert((track, track_ssrc));
                        tracks_added = true;
                        keyframes_to_request.push((other_session.clone(), TrackKindType::Screen));
                    }
                }
            }
        }

        if tracks_added
            && let Ok(offer) = sub_pc.create_offer(None).await
            && sub_pc.set_local_description(offer.clone()).await.is_ok()
        {
            (self.signal_sender)(
                self.channel_id,
                session.user_id,
                VoiceSignalData::Offer {
                    session: VoiceSessionType::Subscriber,
                    sdp: offer.sdp,
                },
            );

            // Request keyframes repeatedly from video producers so the subscriber decodes video immediately
            let kf = keyframes_to_request;
            tokio::spawn(async move {
                for (producer, track_type) in &kf {
                    producer.request_key_frame(*track_type).await;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
                for (producer, track_type) in &kf {
                    producer.request_key_frame(*track_type).await;
                }
                tokio::time::sleep(tokio::time::Duration::from_millis(600)).await;
                for (producer, track_type) in &kf {
                    producer.request_key_frame(*track_type).await;
                }
            });
        }
    }

    async fn link_new_publisher_to_existing_subscribers(
        &self,
        new_producer_id: UserId,
        broadcast_tx: &tokio::sync::broadcast::Sender<rtc::rtp::Packet>,
    ) {
        for entry in self.participants.iter() {
            let existing_user_id = *entry.key();
            if existing_user_id == new_producer_id {
                continue;
            }

            let existing_session = entry.value();
            let sub_pc = match self.ensure_subscriber_pc(existing_session).await {
                Ok(pc) => pc,
                Err(_) => continue,
            };

            let mut subscribed_tracks = existing_session.subscribed_tracks.write().await;
            if subscribed_tracks.contains_key(&(new_producer_id, TrackKindType::Audio)) {
                continue;
            }

            let (track, track_ssrc) = PeerSession::create_local_audio_track(new_producer_id);
            if sub_pc
                .add_track(Arc::clone(&track) as Arc<dyn TrackLocal>)
                .await
                .is_ok()
            {
                let mut broadcast_rx = broadcast_tx.subscribe();
                let forward_track = Arc::clone(&track);
                tokio::spawn(async move {
                    while let Ok(mut packet) = broadcast_rx.recv().await {
                        packet.header.ssrc = track_ssrc;
                        packet.header.payload_type = 111;
                        packet.header.extension = false;
                        packet.header.extension_profile = 0;
                        packet.header.extensions_padding = 0;
                        packet.header.extensions.clear();
                        let _ = forward_track.write_rtp(packet).await;
                    }
                });

                subscribed_tracks
                    .insert((new_producer_id, TrackKindType::Audio), (track, track_ssrc));

                // Renegotiate subscriber connection so client's browser attaches the new track
                if let Ok(offer) = sub_pc.create_offer(None).await
                    && sub_pc.set_local_description(offer.clone()).await.is_ok()
                {
                    (self.signal_sender)(
                        self.channel_id,
                        existing_user_id,
                        VoiceSignalData::Offer {
                            session: VoiceSessionType::Subscriber,
                            sdp: offer.sdp,
                        },
                    );
                }
            }
        }
    }
}
