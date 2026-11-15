use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{RwLock, broadcast};

use gilvave_core::ids::UserId;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::transport::RTCIceCandidateInit;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp::Packet;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_remote::TrackRemote;
use webrtc::peer_connection::PeerConnection;

pub const RTP_BROADCAST_BUFFER_SIZE: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrackKindType {
    Audio,
    Camera,
    Screen,
}

pub type TrackBinding = (Arc<TrackLocalStaticRTP>, u32);
pub type SubscribedTracks = Arc<RwLock<HashMap<(UserId, TrackKindType), TrackBinding>>>;

/// Session representing a single participant in an SFU room.
pub struct PeerSession {
    pub user_id: UserId,
    pub publisher_pc: Arc<RwLock<Option<Arc<dyn PeerConnection>>>>,
    pub subscriber_pc: Arc<RwLock<Option<Arc<dyn PeerConnection>>>>,
    pub pending_publisher_ice: Arc<RwLock<Vec<RTCIceCandidateInit>>>,
    pub pending_subscriber_ice: Arc<RwLock<Vec<RTCIceCandidateInit>>>,
    pub audio_broadcast_tx: broadcast::Sender<Packet>,
    pub video_broadcast_tx: broadcast::Sender<Packet>,
    pub screen_broadcast_tx: broadcast::Sender<Packet>,
    pub camera_track_remote: Arc<RwLock<Option<Arc<dyn TrackRemote>>>>,
    pub screen_track_remote: Arc<RwLock<Option<Arc<dyn TrackRemote>>>>,
    pub camera_codec: Arc<RwLock<Option<RTCRtpCodec>>>,
    pub screen_codec: Arc<RwLock<Option<RTCRtpCodec>>>,
    pub is_camera_active: std::sync::atomic::AtomicBool,
    pub is_screen_active: std::sync::atomic::AtomicBool,
    pub subscribed_tracks: SubscribedTracks,
}

impl PeerSession {
    pub fn new(user_id: UserId) -> Self {
        let (audio_broadcast_tx, _) = broadcast::channel(RTP_BROADCAST_BUFFER_SIZE);
        let (video_broadcast_tx, _) = broadcast::channel(RTP_BROADCAST_BUFFER_SIZE);
        let (screen_broadcast_tx, _) = broadcast::channel(RTP_BROADCAST_BUFFER_SIZE);
        Self {
            user_id,
            publisher_pc: Arc::new(RwLock::new(None)),
            subscriber_pc: Arc::new(RwLock::new(None)),
            pending_publisher_ice: Arc::new(RwLock::new(Vec::new())),
            pending_subscriber_ice: Arc::new(RwLock::new(Vec::new())),
            audio_broadcast_tx,
            video_broadcast_tx,
            screen_broadcast_tx,
            camera_track_remote: Arc::new(RwLock::new(None)),
            screen_track_remote: Arc::new(RwLock::new(None)),
            camera_codec: Arc::new(RwLock::new(None)),
            screen_codec: Arc::new(RwLock::new(None)),
            is_camera_active: std::sync::atomic::AtomicBool::new(false),
            is_screen_active: std::sync::atomic::AtomicBool::new(false),
            subscribed_tracks: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Creates an Opus audio track for this peer session with a unique SSRC.
    pub fn create_local_audio_track(producer_user_id: UserId) -> (Arc<TrackLocalStaticRTP>, u32) {
        let ssrc = rand::random::<u32>();
        let track_name = format!("audio-{}", producer_user_id);
        let stream_name = format!("voice-{}", producer_user_id);

        let media_track = MediaStreamTrack::new(
            stream_name.clone(),
            stream_name.clone(),
            track_name,
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: RTCRtpCodec {
                    mime_type: "audio/opus".to_string(),
                    clock_rate: 48000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_string(),
                    rtcp_feedback: Vec::new(),
                },
                ..Default::default()
            }],
        );

        (Arc::new(TrackLocalStaticRTP::new(media_track)), ssrc)
    }

    /// Maps a video mime type to its standard WebRTC RTP payload type.
    pub fn payload_type_for_mime(mime: &str) -> u8 {
        if mime.eq_ignore_ascii_case("video/VP8") {
            96
        } else if mime.eq_ignore_ascii_case("video/VP9") {
            98
        } else if mime.eq_ignore_ascii_case("video/H264") {
            102
        } else if mime.eq_ignore_ascii_case("video/AV1") {
            45
        } else {
            96
        }
    }

    /// Creates a video track (camera or screen) for this peer session with a unique SSRC
    /// matching the producer's codec and proper RTP payload type.
    pub fn create_local_video_track(
        producer_user_id: UserId,
        track_type: TrackKindType,
        codec: Option<RTCRtpCodec>,
    ) -> (Arc<TrackLocalStaticRTP>, u32, u8) {
        let ssrc = rand::random::<u32>();
        let prefix = match track_type {
            TrackKindType::Camera => "camera",
            TrackKindType::Screen => "screen",
            TrackKindType::Audio => "audio",
        };
        let track_name = format!("{prefix}-{}", producer_user_id);
        let stream_name = format!("{prefix}-stream-{}", producer_user_id);

        let (codec_obj, pt) = if let Some(ref c) = codec {
            let pt = Self::payload_type_for_mime(&c.mime_type);
            (c.clone(), pt)
        } else {
            (
                RTCRtpCodec {
                    mime_type: "video/VP8".to_string(),
                    clock_rate: 90000,
                    channels: 0,
                    sdp_fmtp_line: String::new(),
                    rtcp_feedback: Vec::new(),
                },
                96,
            )
        };

        let media_track = MediaStreamTrack::new(
            stream_name.clone(),
            stream_name.clone(),
            track_name,
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                codec: codec_obj,
                ..Default::default()
            }],
        );

        (Arc::new(TrackLocalStaticRTP::new(media_track)), ssrc, pt)
    }

    /// Dispatches an RTCP PictureLossIndication (PLI) packet to the publisher for an immediate keyframe.
    pub async fn request_key_frame(&self, track_type: TrackKindType) {
        let remote_opt = match track_type {
            TrackKindType::Camera => self.camera_track_remote.read().await.clone(),
            TrackKindType::Screen => self.screen_track_remote.read().await.clone(),
            TrackKindType::Audio => None,
        };

        if let Some(track) = remote_opt {
            let ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
            let pli = PictureLossIndication {
                sender_ssrc: 0,
                media_ssrc: ssrc,
            };
            if let Err(e) = track.write_rtcp(vec![Box::new(pli)]).await {
                tracing::debug!(
                    "[SFU] Failed to send PLI to publisher {}: {:?}",
                    self.user_id,
                    e
                );
            } else {
                tracing::info!(
                    "[SFU] Sent PLI keyframe request to publisher {} for {:?}",
                    self.user_id,
                    track_type
                );
            }
        }
    }

    /// Closes both publisher and subscriber connections and cleans up state.
    pub async fn close(&self) {
        if let Some(pc) = self.publisher_pc.write().await.take() {
            let _ = pc.close().await;
        }
        if let Some(pc) = self.subscriber_pc.write().await.take() {
            let _ = pc.close().await;
        }
        self.pending_publisher_ice.write().await.clear();
        self.pending_subscriber_ice.write().await.clear();
        self.subscribed_tracks.write().await.clear();
        *self.camera_track_remote.write().await = None;
        *self.screen_track_remote.write().await = None;
        *self.camera_codec.write().await = None;
        *self.screen_codec.write().await = None;
        self.is_camera_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
        self.is_screen_active
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}
