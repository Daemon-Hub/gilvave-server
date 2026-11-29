pub mod v4;
pub mod v7;

pub use v4::*;
pub use v7::*;

/// Deterministically computes a DM channel ID for a pair of users using UUID v5.
#[inline]
pub fn compute_dm_channel_id(user_a: UserId, user_b: UserId) -> ChannelId {
    let (min_u, max_u) = if user_a.0 < user_b.0 {
        (user_a.0, user_b.0)
    } else {
        (user_b.0, user_a.0)
    };
    let combined = format!("gilvave:dm:{min_u}:{max_u}");
    let uuid = uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, combined.as_bytes());
    ChannelId(uuid)
}
