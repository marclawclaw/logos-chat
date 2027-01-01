use serde::{Deserialize, Serialize};
use tracing::info;

use crate::service_context::TxContext;
use crate::{ChatError, ExternalServices};

use super::{GroupV3ConvoData, Gv3States, StateMeta, StateOps, StateUpdate, SyncStatus};

#[derive(PartialEq, Serialize, Deserialize)]
pub(in super::super) struct ForkedState;

impl StateMeta for ForkedState {
    fn name(&self) -> &'static str {
        "Forked"
    }

    fn on_enter(&self, _data: &mut GroupV3ConvoData) {
        info!(state = self.name(), "Enter State")
    }

    fn on_exit(&self, _data: &mut GroupV3ConvoData) {
        info!(state = self.name(), "Exit State")
    }

    fn on_sync_change(&self, _data: &mut GroupV3ConvoData, _now: &SyncStatus) -> Option<Gv3States> {
        None
    }
}

/// Refuses every op but these.
impl<S: ExternalServices> StateOps<S> for ForkedState {
    // Only those on our branch hear of it.
    fn leave(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
    ) -> Result<StateUpdate<()>, ChatError> {
        data.leave(cx).map(StateUpdate::stay)
    }
}
