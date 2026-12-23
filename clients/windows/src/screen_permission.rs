//! Ephemeral screen authorization. Preferences are persisted separately; a
//! grant itself lives only in memory and can only authorize explicit requests.
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    monotonic_deadline: Instant,
    wall_deadline: SystemTime,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScreenPermission {
    grant: Option<Grant>,
}

impl ScreenPermission {
    pub fn grant(&mut self, duration: Duration, now: Instant, wall: SystemTime) {
        if duration.is_zero() {
            self.grant = None;
            return;
        }
        self.grant = Some(Grant {
            monotonic_deadline: now + duration,
            wall_deadline: wall + duration,
        });
    }
    pub fn revoke(&mut self) {
        self.grant = None;
    }
    pub fn remaining(&self, now: Instant, wall: SystemTime) -> Option<Duration> {
        let grant = self.grant?;
        let monotonic = grant.monotonic_deadline.saturating_duration_since(now);
        let wall = grant.wall_deadline.duration_since(wall).unwrap_or_default();
        let left = monotonic.min(wall);
        if left.is_zero() { None } else { Some(left) }
    }
    /// A valid grant is deliberately insufficient without a user request.
    pub fn authorizes(&mut self, explicit_request: bool, now: Instant, wall: SystemTime) -> bool {
        explicit_request && self.remaining(now, wall).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn origin() -> (Instant, SystemTime) {
        (Instant::now(), SystemTime::now())
    }
    #[test]
    fn active_grant_only_covers_explicit_requests() {
        let (i, w) = origin();
        let mut p = ScreenPermission::default();
        p.grant(Duration::from_secs(600), i, w);
        assert!(p.authorizes(true, i, w));
        assert!(!p.authorizes(false, i, w));
    }
    #[test]
    fn expiration_and_manual_revoke_clear_the_grant() {
        let (i, w) = origin();
        let mut p = ScreenPermission::default();
        p.grant(Duration::from_secs(5), i, w);
        assert_eq!(
            p.remaining(i + Duration::from_secs(5), w + Duration::from_secs(5)),
            None
        );
        p.grant(Duration::from_secs(60), i, w);
        p.revoke();
        assert!(!p.authorizes(true, i, w));
    }
    #[test]
    fn wall_clock_expiration_covers_system_sleep() {
        let (i, w) = origin();
        let mut p = ScreenPermission::default();
        p.grant(Duration::from_secs(60), i, w);
        assert_eq!(p.remaining(i, w + Duration::from_secs(61)), None);
    }
    #[test]
    fn a_new_application_instance_has_no_permission() {
        let (i, w) = origin();
        let mut running = ScreenPermission::default();
        running.grant(Duration::from_secs(60), i, w);
        let restarted = ScreenPermission::default();
        assert_eq!(restarted.grant, None);
    }
}
