use crate::queue_store::{MaintenanceOrder, ReadyGeneration};
use std::time::{Duration, Instant};

#[cfg(test)]
pub(crate) const MAINTENANCE_PROBE: Duration = Duration::from_millis(250);
pub(crate) const STUDY_OFFER: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Default)]
pub(crate) struct PublicationPacing {
    offered: Option<(ReadyGeneration, Instant)>,
}

impl PublicationPacing {
    pub(crate) fn admit(&mut self, now: Instant, ready: MaintenanceOrder) -> bool {
        let generation = match ready {
            MaintenanceOrder::Preparing => {
                self.offered = None;
                return false;
            }
            MaintenanceOrder::NoTacticOffer => {
                *self = Self::default();
                return true;
            }
            MaintenanceOrder::Offer(generation) => generation,
        };
        let deadline = self
            .offered
            .filter(|(prior, _)| *prior == generation)
            .map_or(now + STUDY_OFFER, |(_, deadline)| deadline);
        if now >= deadline {
            *self = Self::default();
            return true;
        }
        self.offered = Some((generation, deadline));
        false
    }
}
