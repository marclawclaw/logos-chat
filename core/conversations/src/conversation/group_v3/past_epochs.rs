//! Who was in the group in the last few epochs, so a message written just before a commit took
//! effect still opens after it, and shows who wrote it.
//!
//! OpenMLS keeps the keys of past epochs, but names a sender by leaf, and a commit can give a leaf
//! to somebody else.

use std::collections::VecDeque;

use openmls::group::MlsGroup;
use openmls::prelude::{LeafNodeIndex, Member};
use serde::{Deserialize, Serialize};

use crate::conversation::mls_groups::MAX_PAST_EPOCHS;

/// The signers of past epochs by leaf, newest epoch last.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct PastEpochs(VecDeque<PastEpoch>);

#[derive(Debug, Serialize, Deserialize)]
struct PastEpoch {
    epoch: u64,
    signers: Vec<(u32, Vec<u8>)>,
}

impl PastEpochs {
    /// Keeps who is in `group` now. Call before merging the commit that ends its epoch.
    pub(super) fn keep(&mut self, group: &MlsGroup) {
        self.0.push_back(PastEpoch {
            epoch: group.epoch().as_u64(),
            signers: group
                .members()
                .map(|member| (member.index.u32(), member.signature_key))
                .collect(),
        });
        while self.0.len() > MAX_PAST_EPOCHS {
            self.0.pop_front();
        }
    }

    /// Whether messages from `epoch` can still be opened.
    pub(super) fn holds(&self, epoch: u64) -> bool {
        self.0.iter().any(|past| past.epoch == epoch)
    }

    /// Who held `leaf` at `epoch`, as the member they are in `group` now. `None` once they left:
    /// nobody then expects a message from them.
    pub(super) fn sender(
        &self,
        group: &MlsGroup,
        epoch: u64,
        leaf: LeafNodeIndex,
    ) -> Option<Member> {
        let past = self.0.iter().find(|past| past.epoch == epoch)?;
        let (_, key) = past
            .signers
            .iter()
            .find(|(index, _)| *index == leaf.u32())?;
        group.members().find(|member| member.signature_key == *key)
    }
}
