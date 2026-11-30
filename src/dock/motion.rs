//! Short, interruptible collection-item transitions.

use std::time::{Duration, Instant};

pub const ENTER_MS: u64 = 220;
pub const MOVE_MS: u64 = 240;
pub const EXIT_MS: u64 = 190;
/// How long the notification flyout takes to settle when it opens.
pub const FLYOUT_SETTLE_MS: u64 = 240;
const ENTER_SCALE: f32 = 0.45;

/// The flyout's zoom as it opens: it starts small, settles just past full
/// size, then rests at 1.
pub fn flyout_settle(progress: f32) -> f32 {
    let t = progress.clamp(0.0, 1.0);
    0.82 + 0.18 * (1.0 - super::logic::slide_value(1.0, 0.0, t))
}

pub fn zoom(opacity: f32) -> f32 {
    ENTER_SCALE + (1.0 - ENTER_SCALE) * opacity.clamp(0.0, 1.0)
}

#[derive(Debug, Clone, Copy)]
pub struct Motion {
    pub from: f32,
    pub to: f32,
    pub opacity_from: f32,
    pub opacity_to: f32,
    pub started: Instant,
    pub duration: Duration,
}

impl Motion {
    /// An item travelling towards its place, fading in as it goes.
    pub fn arriving(from: f32, to: f32, opacity_from: f32, duration: Duration, now: Instant) -> Self {
        Self {
            from,
            to,
            opacity_from,
            opacity_to: 1.0,
            started: now,
            duration,
        }
    }

    /// An item that leaves where it stands, fading out without sliding.
    pub fn departing(position: f32, opacity_from: f32, duration: Duration, now: Instant) -> Self {
        Self {
            from: position,
            to: position,
            opacity_from,
            opacity_to: 0.0,
            started: now,
            duration,
        }
    }

    pub fn progress(self, now: Instant) -> (f32, bool) {
        let t = (now.duration_since(self.started).as_secs_f32() / self.duration.as_secs_f32()).clamp(0.0, 1.0);
        (crate::ease::out_cubic(t), t < 1.0)
    }

    pub fn value(self, now: Instant) -> (f32, f32, bool) {
        let (eased, active) = self.progress(now);
        (
            self.from + (self.to - self.from) * eased,
            self.opacity_from + (self.opacity_to - self.opacity_from) * eased,
            active,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transition_reaches_both_identity_position_and_opacity_endpoints() {
        let start = Instant::now();
        let motion = Motion {
            from: 3.0,
            to: 1.0,
            opacity_from: 0.0,
            opacity_to: 1.0,
            started: start,
            duration: Duration::from_millis(MOVE_MS),
        };
        assert_eq!(motion.value(start), (3.0, 0.0, true));
        assert_eq!(motion.value(start + Duration::from_millis(MOVE_MS)), (1.0, 1.0, false));
    }

    #[test]
    fn transition_midpoint_eases_toward_target_without_overshoot() {
        let start = Instant::now();
        let motion = Motion {
            from: 0.0,
            to: 2.0,
            opacity_from: 1.0,
            opacity_to: 0.0,
            started: start,
            duration: Duration::from_millis(MOVE_MS),
        };
        let (position, opacity, active) = motion.value(start + Duration::from_millis(MOVE_MS / 2));
        assert!(position > 1.0 && position < 2.0);
        assert!(opacity < 0.5 && opacity > 0.0);
        assert!(active);
    }

    #[test]
    fn flyout_settle_overshoots_then_rests_at_full_size() {
        assert!(flyout_settle(0.0) < 1.0);
        assert!(flyout_settle(0.65) > 1.0);
        assert_eq!(flyout_settle(1.0), 1.0);
    }

    #[test]
    fn zoom_follows_opacity_and_returns_to_full_size() {
        assert_eq!(zoom(0.0), ENTER_SCALE);
        assert!(zoom(0.5) > ENTER_SCALE && zoom(0.5) < 1.0);
        assert_eq!(zoom(1.0), 1.0);
    }
}
