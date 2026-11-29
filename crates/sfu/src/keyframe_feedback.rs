use std::{collections::VecDeque, time::Instant};

use rtc::{
    interceptor::{Attribute, Interceptor, Packet, StreamInfo, TaggedPacket},
    rtcp::payload_feedbacks::{
        full_intra_request::FullIntraRequest, picture_loss_indication::PictureLossIndication,
    },
    sansio::Protocol,
    shared::error::Error,
};

/// The default interceptor chain consumes inbound RTCP unless it is marked for delivery.
#[derive(Default)]
pub(crate) struct KeyframeFeedback {
    inbound: VecDeque<TaggedPacket>,
    outbound: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for KeyframeFeedback {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Error> {
        if let Packet::Rtcp(packets) = &mut msg.message.packet {
            packets.retain(|p| {
                p.as_any().is::<PictureLossIndication>() || p.as_any().is::<FullIntraRequest>()
            });
            if !packets.is_empty() {
                msg.message.add(Attribute::DeliverToApplication);
            }
        }
        self.inbound.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.inbound.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.outbound.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.outbound.pop_front()
    }
}

impl Interceptor for KeyframeFeedback {
    fn bind_local_stream(&mut self, _: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _: &StreamInfo) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::interceptor::{Registry, Slot};
    use rtc::rtcp::receiver_report::ReceiverReport;

    #[test]
    fn subscriber_keyframe_requests_reach_the_application() -> Result<(), Error> {
        let mut chain = Registry::new()
            .with(Slot::from(14_000), KeyframeFeedback::default())
            .build();
        let packet = TaggedPacket {
            now: Instant::now(),
            transport: Default::default(),
            message: Packet::Rtcp(vec![
                Box::new(ReceiverReport::default()),
                Box::new(PictureLossIndication {
                    sender_ssrc: 4,
                    media_ssrc: 9,
                }),
                Box::new(FullIntraRequest::default()),
            ])
            .into(),
        };
        chain.handle_read(packet)?;
        let forwarded = chain
            .poll_read()
            .expect("subscriber feedback must pass the RTCP terminus");
        let Packet::Rtcp(requests) = forwarded.message.packet else {
            panic!("expected RTCP feedback")
        };
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]
                .as_any()
                .downcast_ref::<PictureLossIndication>()
                .map(|pli| pli.media_ssrc),
            Some(9)
        );
        assert!(requests[1].as_any().is::<FullIntraRequest>());
        Ok(())
    }
}
