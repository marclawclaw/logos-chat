//! What the member is doing, as a state machine.
//!
//! ```text
//! state.rs      Gv3States, StateOps, StateMeta, StateUpdate
//! state/
//!   defaults.rs what each op does unless a state overrides it
//!   idle.rs     nothing in the way
//!   forked.rs   verified peers hold another branch
//!   closed.rs   we left, or were removed
//! ```
//!
//! - `Gv3States::dispatch` is the only way to run an op.
//! - Ops run inside the group's transaction, which ends with the state stored.
//! - Sync is not a state: it is read from `GroupV3ConvoData::sync`, and a change
//!   is offered to the current state after every op.

mod closed;
mod defaults;
mod forked;
mod idle;

use closed::ClosedState;
pub(super) use defaults::add_device;
use forked::ForkedState;
use idle::IdleState;
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::conversation::MessageId;
use crate::service_context::TxContext;
use crate::types::ChangeFailure;
use crate::{ChatError, ExternalServices, GroupChange, Observation, SignerKey, SignerRef};

use super::{GroupV3ConvoData, SyncStatus};

pub(super) trait StateOps<S: ExternalServices>: StateMeta {
    fn add_signer(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
        _signers: &[SignerKey],
    ) -> Result<StateUpdate<()>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "add_signer",
            state: self.name(),
        })
    }

    fn remove_signer(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
        _signers: &[SignerRef],
    ) -> Result<StateUpdate<()>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "remove_signer",
            state: self.name(),
        })
    }

    fn change_details(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
        _change: GroupChange,
    ) -> Result<StateUpdate<()>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "change_details",
            state: self.name(),
        })
    }

    fn leave(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
    ) -> Result<StateUpdate<()>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "leave",
            state: self.name(),
        })
    }

    fn send_content(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
        _content: &[u8],
    ) -> Result<StateUpdate<MessageId>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "send_content",
            state: self.name(),
        })
    }

    fn resend_content(
        &self,
        data: &mut GroupV3ConvoData,
        _cx: &mut TxContext<'_, S>,
        _message_id: &str,
    ) -> Result<StateUpdate<()>, ChatError> {
        Err(ChatError::NotAllowedInState {
            convo_id: data.convo_id.clone(),
            op: "resend_content",
            state: self.name(),
        })
    }
}

/// What the state machine itself needs from a state.
///
/// - `on_exit` undoes what `on_enter` set up; both run on every move, however it was caused.
/// - Neither can fail or reach services: anything that publishes belongs in an op.
pub(super) trait StateMeta {
    fn name(&self) -> &'static str;
    fn on_enter(&self, data: &mut GroupV3ConvoData);
    fn on_exit(&self, data: &mut GroupV3ConvoData);

    /// Our `SyncStatus` changed during an op; the state to move to, if any.
    fn on_sync_change(&self, data: &mut GroupV3ConvoData, now: &SyncStatus) -> Option<Gv3States>;
}

/// An operation's result, and the state to move to, if any.
pub(super) struct StateUpdate<T> {
    value: T,
    next: Option<Gv3States>,
}

impl<T> StateUpdate<T> {
    fn stay(value: T) -> Self {
        Self { value, next: None }
    }
}

#[derive(PartialEq, Serialize, Deserialize)]
pub(super) enum Gv3States {
    Idle(IdleState),
    Forked(ForkedState),
    Closed(ClosedState),
}

impl Gv3States {
    /// The state a conversation starts in.
    pub(super) fn initial(data: &mut GroupV3ConvoData) -> Self {
        let state = Self::idle();
        state.meta().on_enter(data);
        state
    }

    fn ops<S: ExternalServices>(&self) -> &dyn StateOps<S> {
        match self {
            Gv3States::Idle(s) => s,
            Gv3States::Forked(s) => s,
            Gv3States::Closed(s) => s,
        }
    }

    fn meta(&self) -> &dyn StateMeta {
        match self {
            Gv3States::Idle(s) => s,
            Gv3States::Forked(s) => s,
            Gv3States::Closed(s) => s,
        }
    }

    fn name(&self) -> &'static str {
        self.meta().name()
    }

    fn set_state(&mut self, data: &mut GroupV3ConvoData, state: Gv3States) {
        if *self != state {
            let from = self.name();
            self.meta().on_exit(data);
            *self = state;
            debug!(from, to = self.name(), "groupv3 state changed");
            self.meta().on_enter(data);
        }
    }

    /// Carries on with the work that waits for the group to be quiet.
    pub(super) fn advance<S: ExternalServices>(
        &self,
        data: &mut GroupV3ConvoData,
        cx: &mut TxContext<'_, S>,
    ) -> Vec<Observation> {
        if data.is_closed() {
            if let Err(e) = data.advance_leaving(cx) {
                warn!(error = %e, "could not ask to be removed");
            }
            return data.fail_changes(ChangeFailure::Closed);
        }
        match self {
            Gv3States::Idle(_) => {
                data.answer_leaves(cx);
                data.advance_changes(cx)
            }
            Gv3States::Forked(_) | Gv3States::Closed(_) => Vec::new(),
        }
    }

    /// Closes the conversation once we left or were removed, whichever op brought that about.
    pub(super) fn close_if_over(&mut self, data: &mut GroupV3ConvoData) {
        if data.is_closed() {
            self.set_state(data, Self::Closed(ClosedState));
        }
    }

    /// Runs `op` on the current state, then applies any move it or a sync change asks for.
    pub(super) fn dispatch<S: ExternalServices, T>(
        &mut self,
        data: &mut GroupV3ConvoData,
        op: impl FnOnce(&dyn StateOps<S>, &mut GroupV3ConvoData) -> Result<StateUpdate<T>, ChatError>,
    ) -> Result<T, ChatError> {
        let before = data.sync_status();

        let result = op(self.ops(), data).map(|update| {
            if let Some(next) = update.next {
                self.set_state(data, next);
            }
            update.value
        });

        // Checked even when the op failed: it may have changed our status first.
        let now = data.sync_status();
        if now != before
            && let Some(next) = self.meta().on_sync_change(data, &now)
        {
            self.set_state(data, next);
        }

        result
    }
}

impl Gv3States {
    pub(super) fn idle() -> Self {
        Self::Idle(IdleState)
    }

    pub(super) fn forked() -> Self {
        Self::Forked(ForkedState)
    }
}
