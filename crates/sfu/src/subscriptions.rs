use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicU8, Ordering},
    },
};

use gilvave_core::ids::UserId;
use rtc::rtp_transceiver::rtp_sender::RTCRtpSendParameters;
use rtc::{rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication, rtp::Packet};
use tokio::{sync::broadcast, task::JoinHandle};
use webrtc::{
    media_stream::track_local::{TrackLocal, TrackLocalEvent},
    peer_connection::PeerConnection,
    rtp_transceiver::RtpSender,
};

use crate::{
    error::SfuError,
    session::{PeerSession, TrackKindType},
};

struct Subscription {
    producer: Weak<PeerSession>,
    source_ssrc: Option<u32>,
    sender: Arc<dyn RtpSender>,
    payload_type: Arc<AtomicU8>,
    forwarding: JoinHandle<()>,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.forwarding.abort();
    }
}

#[derive(Default)]
pub(crate) struct Subscriptions {
    tracks: HashMap<(UserId, TrackKindType), Subscription>,
    needs_offer: bool,
}

impl Subscriptions {
    pub(crate) fn departed(
        &self,
        still_present: impl Fn(&UserId, &PeerSession) -> bool,
    ) -> Vec<(UserId, TrackKindType)> {
        self.tracks
            .iter()
            .filter_map(|(key, subscription)| {
                let present = subscription
                    .producer
                    .upgrade()
                    .is_some_and(|producer| still_present(&key.0, &producer));
                (!present).then_some(*key)
            })
            .collect()
    }

    pub(crate) async fn add(
        &mut self,
        pc: &dyn PeerConnection,
        producer: &Arc<PeerSession>,
        kind: TrackKindType,
    ) -> Result<(), SfuError> {
        let key = (producer.user_id, kind);
        let is_video = matches!(kind, TrackKindType::Camera | TrackKindType::Screen);
        let (broadcast, remote) = match kind {
            TrackKindType::Audio => (&producer.audio_broadcast_tx, None),
            TrackKindType::Camera => (
                &producer.video_broadcast_tx,
                Some(&producer.camera_track_remote),
            ),
            TrackKindType::Screen => (
                &producer.screen_broadcast_tx,
                Some(&producer.screen_track_remote),
            ),
            TrackKindType::ScreenAudio => (
                &producer.screen_audio_broadcast_tx,
                Some(&producer.screen_audio_track_remote),
            ),
        };
        let upstream = if let Some(remote) = remote {
            let Some(track) = remote.read().await.clone() else {
                return self.remove(pc, producer.user_id, kind).await;
            };
            let Some(ssrc) = track.ssrcs().await.first().copied() else {
                tracing::warn!(publisher = %producer.user_id, ?kind, "Skipping media subscription: remote track has no SSRCs");
                return Ok(());
            };
            Some((track, ssrc))
        } else {
            None
        };
        let source_ssrc = upstream.as_ref().map(|(_, ssrc)| *ssrc);
        let producer_ref = Arc::downgrade(producer);
        if let Some(existing) = self.tracks.get(&key) {
            if existing.producer.ptr_eq(&producer_ref) && existing.source_ssrc == source_ssrc {
                return Ok(());
            }
            self.remove(pc, producer.user_id, kind).await?;
        }
        let (track, ssrc) = match (kind, upstream.as_ref()) {
            (TrackKindType::Audio, _) => PeerSession::create_local_audio_track(producer.user_id),
            (TrackKindType::ScreenAudio, _) => {
                PeerSession::create_local_screen_audio_track(producer.user_id)
            }
            (TrackKindType::Camera | TrackKindType::Screen, Some((remote, ssrc))) => {
                PeerSession::create_local_video_track(
                    producer.user_id,
                    kind,
                    remote.codec(*ssrc).await,
                )
            }
            (TrackKindType::Camera | TrackKindType::Screen, None) => return Ok(()),
        };
        let receiver = broadcast.subscribe();
        let sender = pc.add_track(track.clone()).await?;
        let payload_type = match sender
            .get_parameters()
            .await
            .and_then(payload_type_for_encoding)
        {
            Ok(pt) => pt,
            Err(err) => {
                pc.remove_track(&sender).await?;
                return Err(err.into());
            }
        };
        if is_video {
            // Negotiate the viewer's other codecs too: a later publication can use a different encoder.
            let transceiver = pc
                .get_transceivers()
                .await
                .into_iter()
                .find(|t| t.id() == usize::from(sender.id()));
            if let Some(transceiver) = transceiver
                && let Err(err) = transceiver.set_codec_preferences(Vec::new()).await
            {
                pc.remove_track(&sender).await?;
                return Err(err.into());
            }
        }
        let payload_type = Arc::new(AtomicU8::new(payload_type));
        let forwarding = tokio::spawn({
            let payload_type = Arc::clone(&payload_type);
            async move {
                let rtp = forward_rtp(track.clone(), receiver, ssrc, payload_type);
                if is_video && let Some((remote, source_ssrc)) = upstream {
                    let feedback = async {
                        while let Some(event) = track.poll().await {
                            if let TrackLocalEvent::OnRtcpPacket(_) = event {
                                let pli = PictureLossIndication {
                                    sender_ssrc: 0,
                                    media_ssrc: source_ssrc,
                                };
                                if let Err(err) = remote.write_rtcp(vec![Box::new(pli)]).await {
                                    tracing::debug!(%err, "Could not request upstream keyframe");
                                }
                            }
                        }
                    };
                    tokio::select! { () = rtp => {}, () = feedback => {} }
                } else {
                    rtp.await;
                }
            }
        });
        self.tracks.insert(
            key,
            Subscription {
                producer: producer_ref,
                source_ssrc,
                sender,
                payload_type,
                forwarding,
            },
        );
        self.needs_offer = true;
        Ok(())
    }

    pub(crate) async fn sync_payload_types(&self) {
        for subscription in self.tracks.values() {
            if let Ok(params) = subscription.sender.get_parameters().await
                && let Ok(pt) = payload_type_for_encoding(params)
            {
                subscription.payload_type.store(pt, Ordering::Relaxed);
            }
        }
    }

    pub(crate) async fn remove(
        &mut self,
        pc: &dyn PeerConnection,
        user: UserId,
        kind: TrackKindType,
    ) -> Result<(), SfuError> {
        let key = (user, kind);
        if let Some(track) = self.tracks.get(&key) {
            pc.remove_track(&track.sender).await?;
            self.tracks.remove(&key);
            self.needs_offer = true;
        }
        Ok(())
    }

    pub(crate) async fn pending_offer(
        &mut self,
        pc: &dyn PeerConnection,
    ) -> Result<Option<String>, SfuError> {
        if !self.needs_offer || pc.pending_local_description().await.is_some() {
            return Ok(None);
        }
        let offer = pc.create_offer(None).await?;
        pc.set_local_description(offer.clone()).await?;
        self.needs_offer = false;
        Ok(Some(offer.sdp))
    }
}

fn payload_type_for_encoding(params: RTCRtpSendParameters) -> webrtc::error::Result<u8> {
    let encoding = params
        .encodings
        .first()
        .ok_or(webrtc::error::Error::ErrRTPSenderNoBaseEncoding)?;
    let mut matching = params.rtp_parameters.codecs.iter().filter(|codec| {
        codec
            .rtp_codec
            .mime_type
            .eq_ignore_ascii_case(&encoding.codec.mime_type)
    });
    let codec = matching
        .clone()
        .find(|codec| codec.rtp_codec.sdp_fmtp_line == encoding.codec.sdp_fmtp_line)
        .or_else(|| matching.next());
    codec
        .map(|codec| codec.payload_type)
        .ok_or(webrtc::error::Error::ErrRTPTransceiverCodecUnsupported)
}

async fn forward_rtp(
    track: Arc<dyn TrackLocal>,
    mut receiver: broadcast::Receiver<Packet>,
    ssrc: u32,
    payload_type: Arc<AtomicU8>,
) {
    loop {
        let mut packet = match receiver.recv().await {
            Ok(packet) => packet,
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        };
        packet.header.ssrc = ssrc;
        packet.header.payload_type = payload_type.load(Ordering::Relaxed);
        packet.header.extension = false;
        packet.header.extension_profile = 0;
        packet.header.extensions_padding = 0;
        packet.header.extensions.clear();
        if let Err(err) = track.write_rtp(packet).await {
            tracing::trace!(?err, "Could not forward RTP packet");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodecParameters, RTCRtpEncodingParameters,
    };

    #[test]
    fn reused_sender_uses_the_new_tracks_payload_type() -> webrtc::error::Result<()> {
        let mut params = RTCRtpSendParameters::default();
        for (mime, pt) in [("video/VP8", 96), ("video/AV1", 41)] {
            params.rtp_parameters.codecs.push(RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: mime.into(),
                    ..Default::default()
                },
                payload_type: pt,
            });
        }
        params.encodings.push(RTCRtpEncodingParameters {
            codec: params.rtp_parameters.codecs[1].rtp_codec.clone(),
            ..Default::default()
        });
        assert_eq!(payload_type_for_encoding(params)?, 41);
        Ok(())
    }
}
