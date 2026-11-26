//! Idle leases use monotonic time and positive turn-completion evidence.
use super::observe::Watched;
use crate::relay::daemon::Core;
use crate::relay::state::{ProcessLiveness, WorkState};
use crate::relay::store::Registration;
use std::time::Instant;

#[derive(Default)]
pub(super) struct IdleClock {
    epoch: Option<String>,
    since: Option<Instant>,
}

impl IdleClock {
    pub(super) fn due(
        &mut self,
        epoch: Option<String>,
        idle: bool,
        seconds: u64,
        now: Instant,
    ) -> bool {
        if !idle || epoch.is_none() {
            self.since = None;
        } else if self.since.is_none() || self.epoch != epoch {
            self.since = Some(now);
        }
        self.epoch = epoch;
        self.since
            .is_some_and(|since| now.duration_since(since).as_secs() >= seconds)
    }
}

impl Core {
    /// Called again under removal's delivery locks immediately before end.
    pub(crate) async fn idle_spawn_due(&self, registration: &Registration) -> bool {
        let Some(seconds) = registration
            .spawn
            .as_ref()
            .filter(|s| s.taken_over_at.is_none())
            .and_then(|s| s.idle_end_seconds)
        else {
            return false;
        };
        let spawner = self.plugins.spawner.clone();
        let observer = self.observer();
        let registration = registration.clone();
        let id = registration.agent_id.clone();
        let observed = tokio::task::spawn_blocking(move || {
            let target = &registration.target;
            let process = registration.spawn.as_ref().and_then(|s| s.process);
            let watched = [Watched {
                name: registration.name.clone(),
                target: target.clone(),
                process,
                alive: spawner.alive(target, process.as_ref()),
            }];
            let observation = spawner
                .observe(&watched)
                .unwrap_or_else(|| observer.observe(&watched));
            (spawner.idle_epoch(target), observation.into_iter().next())
        })
        .await;
        let (epoch, idle) = match observed {
            Ok((epoch, Some(o))) => (
                epoch,
                o.process == ProcessLiveness::Running
                    && o.work == WorkState::Idle
                    && !o.turn_in_progress,
            ),
            _ => (None, false),
        };
        self.ledger()
            .lock()
            .idle
            .entry(id)
            .or_default()
            .due(epoch, idle, seconds, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn idle_requires_a_completed_turn_and_resets_on_activity_or_new_result() {
        let mut clock = IdleClock::default();
        let start = Instant::now();
        assert!(!clock.due(None, true, 10, start));
        assert!(!clock.due(Some("one".into()), true, 10, start));
        assert!(!clock.due(Some("one".into()), true, 10, start + Duration::from_secs(9)));
        assert!(clock.due(
            Some("one".into()),
            true,
            10,
            start + Duration::from_secs(10)
        ));
        assert!(!clock.due(
            Some("two".into()),
            true,
            10,
            start + Duration::from_secs(11)
        ));
        assert!(!clock.due(
            Some("two".into()),
            false,
            10,
            start + Duration::from_secs(25)
        ));
        assert!(!clock.due(
            Some("two".into()),
            true,
            10,
            start + Duration::from_secs(26)
        ));
        assert!(clock.due(
            Some("two".into()),
            true,
            10,
            start + Duration::from_secs(36)
        ));
        assert!(!clock.due(None, true, 10, start + Duration::from_secs(40)));
    }
}
