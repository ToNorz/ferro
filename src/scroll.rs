//! Convert precise trackpad deltas into the discrete wheel steps a Linux
//! guest receives. Carry fractions across events, including momentum.
use objc2_app_kit::{NSEvent, NSEventPhase};

const POINTS_PER_NOTCH: f64 = 24.0;

#[derive(Clone, Copy, Default)]
pub struct Scroll {
    x: f64,
    y: f64,
}

impl Scroll {
    pub fn steps(&mut self, event: &NSEvent) -> (i32, i32) {
        if event.phase().intersects(NSEventPhase::Began | NSEventPhase::Cancelled) {
            *self = Self::default();
        }
        (axis(&mut self.x, event.scrollingDeltaX()), axis(&mut self.y, event.scrollingDeltaY()))
    }
}

fn axis(rest: &mut f64, delta: f64) -> i32 {
    // A reversal should respond immediately, without paying off the old direction.
    if delta * *rest < 0.0 {
        *rest = 0.0;
    }
    let points = *rest + delta;
    *rest = points % POINTS_PER_NOTCH;
    (points / POINTS_PER_NOTCH) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_fractional_motion_without_crossing_axes() {
        let mut scroll = Scroll::default();
        assert_eq!(axis(&mut scroll.x, 11.5), 0);
        assert_eq!(axis(&mut scroll.y, -48.5), -2);
        assert_eq!(axis(&mut scroll.x, 12.5), 1);
        assert_eq!(axis(&mut scroll.y, -23.5), -1);
        assert_eq!(axis(&mut scroll.x, 23.), 0);
        assert_eq!(axis(&mut scroll.x, -24.), -1);
    }
}
