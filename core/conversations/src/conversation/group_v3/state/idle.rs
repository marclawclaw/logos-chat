use serde::{Deserialize, Serialize};
use tracing::info;

use crate::conversation::MessageId;
use crate::service_context::TxContext;
use crate::{ChatError, ExternalServices, GroupChange, SignerKey, SignerRef};

use super::{GroupV3ConvoData, Gv3States, StateMeta, StateOps, StateUpdate, SyncStatus, defaults};

#[derive(PartialEq, Serialize, Deserialize)]
pub(in super::super) struct IdleState;

impl StateMeta for IdleState {
    fn name(&self) -> &'static str {
        "Idle"
    }

    fn on_enter(&self, _data: &mut GroupV3ConvoData) {
        info!(state = self.name(), "Enter State")
    }

    fn on_exit(&self, _data: &mut GroupV3ConvoData) {
        info!(state = self.name(), "Exit State")
    }

    fn on_sync_change(&self, _data: &mut GroupV3ConvoData, now: &SyncStatus) -> Option<Gv3States> {
        match now {
            SyncStatus::Forked => Some(Gv3States::forked()),
            _ => None,
        }
    }
}

impl<S: ExternalServices> StateOps<S> for IdleState {
    fn add_signer(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
        signers: &[SignerKey],
    ) -> Result<StateUpdate<()>, ChatError> {
        defaults::add_signer(data, cx, signers)
    }

    fn remove_signer(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
        signers: &[SignerRef],
    ) -> Result<StateUpdate<()>, ChatError> {
        defaults::remove_signer(data, cx, signers)
    }

    fn change_details(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
        change: GroupChange,
    ) -> Result<StateUpdate<()>, ChatError> {
        data.change_details(cx, change).map(StateUpdate::stay)
    }

    fn leave(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
    ) -> Result<StateUpdate<()>, ChatError> {
        data.leave(cx).map(StateUpdate::stay)
    }

    fn send_content(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
        content: &[u8],
    ) -> Result<StateUpdate<MessageId>, ChatError> {
        defaults::send_content(data, cx, content)
    }

    fn resend_content(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
        message_id: &str,
    ) -> Result<StateUpdate<()>, ChatError> {
        defaults::resend_content(data, cx, message_id)
    }
}
