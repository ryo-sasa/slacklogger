//! Process-local transport sharing across the explicitly configured targets.

use std::sync::Arc;

use archive_core::membership::{
    CompleteMembershipSnapshot, MembershipAttempt, MembershipSource, MembershipSyncError,
};
use archive_sources::membership::{
    ChannelPrivacy, MembershipFetchLimits, MembershipHttpTransport, MembershipToken,
    ReqwestMembershipTransport, SlackMembershipSource,
};
use async_trait::async_trait;

struct SharedMembershipSource {
    transport: Arc<dyn MembershipHttpTransport>,
}

#[async_trait]
impl MembershipSource for SharedMembershipSource {
    async fn acquire(
        &self,
        attempt: &MembershipAttempt,
    ) -> Result<CompleteMembershipSnapshot, MembershipSyncError> {
        // The durable store has already admitted the exact configured scope.
        // All targets share one transport's per-method pacing within this process.
        // The shape is chosen per attempt from the channel kind read at claim time.
        // A public attempt never accepts a private group, and vice versa.
        let privacy = if attempt.channel_private {
            ChannelPrivacy::AdmittedPrivateGroup
        } else {
            ChannelPrivacy::PublicChannel
        };
        SlackMembershipSource::with_transport(
            &attempt.scope,
            MembershipFetchLimits::default(),
            self.transport.clone(),
        )?
        .with_channel_privacy(privacy)
        .acquire(attempt)
        .await
    }
}

pub(crate) fn build_source(
    token: String,
) -> Result<Arc<dyn MembershipSource>, MembershipSyncError> {
    let transport = ReqwestMembershipTransport::new(MembershipToken::from_secret(token)?)?;
    Ok(Arc::new(SharedMembershipSource {
        transport: Arc::new(transport),
    }))
}
