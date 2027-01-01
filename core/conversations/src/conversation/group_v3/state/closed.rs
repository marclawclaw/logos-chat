use serde::{Deserialize, Serialize};
use tracing::info;

use crate::ExternalServices;

use super::{GroupV3ConvoData, Gv3States, StateMeta, StateOps, SyncStatus};

#[derive(PartialEq, Serialize, Deserialize)]
pub(in super::super) struct ClosedState;

impl StateMeta for ClosedState {
    fn name(&self) -> &'static str {
        "Closed"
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

/// Refuses every op for good.
impl<S: ExternalServices> StateOps<S> for ClosedState {}
