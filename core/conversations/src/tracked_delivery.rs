use std::collections::{BTreeSet, HashMap};

use crate::DeliveryService;
use crate::conversation::{ConversationId, MessageId};
use crate::outcomes::{SendReport, SendResult};
use crate::types::{AddressedEnvelope, DeliveryMsgId, PublishReceipt, PublishedId};

/// A Wrapper for a DeliveryService which keeps the delivery tracking state
///
/// A service that learns a payload's id only after `publish` returns names the payload by its own
/// receipt. This type keeps the message each receipt names, so implementations need not.
#[derive(Debug)]
pub struct TrackedDelivery<T: DeliveryService> {
    inner: T,
    pending: HashMap<PublishReceipt, TrackedMessage>,
    subscribed: BTreeSet<String>,
    /// What became of each send since the last [`Self::take_reports`].
    reports: Vec<SendReport>,
}

/// Which results of a publish the app hears about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reported {
    /// None: the app doesn't know the message, such as a commit.
    Never,
    /// A success only: the app already heard what became of the first try.
    Success,
    Always,
}

/// The message a payload carries, kept until the service reports the payload's id.
#[derive(Debug, Clone)]
pub struct TrackedMessage {
    pub convo_id: String,
    pub message_id: String,
    pub reported: Reported,
}

impl TrackedMessage {
    fn into_report(self, result: SendResult) -> Option<SendReport> {
        let is_reported = match self.reported {
            Reported::Never => false,
            Reported::Success => result == SendResult::Sent,
            Reported::Always => true,
        };
        is_reported.then_some(SendReport {
            convo_id: self.convo_id,
            message_id: self.message_id,
            result,
        })
    }
}

impl<T: DeliveryService> TrackedDelivery<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            pending: HashMap::new(),
            subscribed: BTreeSet::new(),
            reports: Vec::new(),
        }
    }

    /// Every delivery address subscribed to, sorted.
    pub fn subscribed(&self) -> impl Iterator<Item = &str> {
        self.subscribed.iter().map(String::as_str)
    }

    pub fn is_subscribed(&self, delivery_address: &str) -> bool {
        self.subscribed.contains(delivery_address)
    }

    pub fn get_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    /// Publishes `envelope`, which carries `message`, and returns the payload's id if the service
    /// knows it. A receipt keeps the message for [`Self::settle`]. An error is the caller's to
    /// return or to [report](Self::report_failed).
    pub fn publish_tracked(
        &mut self,
        envelope: AddressedEnvelope,
        message: TrackedMessage,
    ) -> Result<Option<DeliveryMsgId>, T::Error> {
        Ok(match self.inner.publish(envelope)? {
            PublishedId::Known(delivery_msg_id) => {
                self.reports.extend(message.into_report(SendResult::Sent));
                Some(delivery_msg_id)
            }
            PublishedId::Pending(receipt) => {
                self.pending.insert(receipt, message);
                None
            }
            PublishedId::Unknown => None,
        })
    }

    /// Reports a message whose publish failed at once.
    pub fn report_failed(&mut self, message: TrackedMessage, reason: String) {
        self.reports
            .extend(message.into_report(SendResult::Failed(Some(reason))));
    }

    /// Takes the service's first report under `receipt`, and returns the conversation and the id
    /// of the message published under it.
    pub fn settle(
        &mut self,
        receipt: &PublishReceipt,
        is_sent: bool,
    ) -> Option<(ConversationId, MessageId)> {
        let message = self.pending.remove(receipt)?;
        let named = (message.convo_id.clone(), message.message_id.clone());
        let result = if is_sent {
            SendResult::Sent
        } else {
            SendResult::Failed(None)
        };
        self.reports.extend(message.into_report(result));
        Some(named)
    }

    /// What became of each send since the last call.
    pub fn take_reports(&mut self) -> Vec<SendReport> {
        std::mem::take(&mut self.reports)
    }
}

impl<T: DeliveryService> DeliveryService for TrackedDelivery<T> {
    type Error = T::Error;

    fn publish(&mut self, envelope: AddressedEnvelope) -> Result<PublishedId, Self::Error> {
        self.inner.publish(envelope)
    }

    fn subscribe(&mut self, delivery_address: &str) -> Result<(), Self::Error> {
        self.inner.subscribe(delivery_address)?;
        self.subscribed.insert(delivery_address.to_owned());
        Ok(())
    }

    fn unsubscribe(&mut self, delivery_address: &str) -> Result<(), Self::Error> {
        self.subscribed.remove(delivery_address);
        self.inner.unsubscribe(delivery_address)
    }

    fn fetch_messages(
        &mut self,
        delivery_address: &str,
        delivery_msg_ids: &[DeliveryMsgId],
    ) -> Result<(), Self::Error> {
        self.inner
            .fetch_messages(delivery_address, delivery_msg_ids)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;

    /// A service whose `publish` returns `next`.
    #[derive(Debug)]
    struct Returns {
        next: PublishedId,
    }

    impl DeliveryService for Returns {
        type Error = Infallible;

        fn publish(&mut self, _: AddressedEnvelope) -> Result<PublishedId, Infallible> {
            Ok(self.next.clone())
        }

        fn subscribe(&mut self, _: &str) -> Result<(), Infallible> {
            Ok(())
        }

        fn fetch_messages(&mut self, _: &str, _: &[DeliveryMsgId]) -> Result<(), Infallible> {
            Ok(())
        }
    }

    fn envelope() -> AddressedEnvelope {
        AddressedEnvelope {
            delivery_address: "group".into(),
            data: b"m1".to_vec(),
        }
    }

    fn m1(reported: Reported) -> TrackedMessage {
        TrackedMessage {
            convo_id: "convo".into(),
            message_id: "m1".into(),
            reported,
        }
    }

    fn report(result: SendResult) -> SendReport {
        SendReport {
            convo_id: "convo".into(),
            message_id: "m1".into(),
            result,
        }
    }

    #[test]
    fn a_receipt_names_its_message_for_one_report() {
        let receipt = PublishReceipt::from(b"r1".to_vec());
        let mut delivery = TrackedDelivery::new(Returns {
            next: PublishedId::Pending(receipt.clone()),
        });

        let id = delivery
            .publish_tracked(envelope(), m1(Reported::Always))
            .unwrap();

        assert_eq!(id, None);
        assert_eq!(delivery.take_reports(), [], "nothing is known yet");
        assert_eq!(
            delivery.settle(&receipt, true),
            Some(("convo".into(), "m1".into()))
        );
        assert_eq!(delivery.settle(&receipt, false), None, "a repeated report");
        assert_eq!(delivery.take_reports(), [report(SendResult::Sent)]);
    }

    #[test]
    fn a_known_id_keeps_nothing() {
        let id = DeliveryMsgId::from(b"h1".to_vec());
        let mut delivery = TrackedDelivery::new(Returns {
            next: PublishedId::Known(id.clone()),
        });

        assert_eq!(
            delivery
                .publish_tracked(envelope(), m1(Reported::Always))
                .unwrap(),
            Some(id)
        );
        assert!(delivery.pending.is_empty());
        assert_eq!(delivery.take_reports(), [report(SendResult::Sent)]);
    }

    /// A message the service gave up on is reported, unless the app heard of its first try or
    /// never knew of it.
    #[test]
    fn a_failure_is_reported_for_the_first_try_only() {
        let receipt = PublishReceipt::from(b"r1".to_vec());
        let mut delivery = TrackedDelivery::new(Returns {
            next: PublishedId::Pending(receipt.clone()),
        });
        let mut fail = |reported| {
            delivery.publish_tracked(envelope(), m1(reported)).unwrap();
            delivery.settle(&receipt, false);
            delivery.take_reports()
        };

        assert_eq!(fail(Reported::Always), [report(SendResult::Failed(None))]);
        assert_eq!(fail(Reported::Success), []);
        assert_eq!(fail(Reported::Never), []);
    }
}
