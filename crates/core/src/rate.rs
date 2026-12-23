pub struct RateController {
    floor: u32,
    ceiling: u32,
    target: u32,
}

impl RateController {
    pub fn new(floor: u32, ceiling: u32) -> Self {
        let ceiling = ceiling.max(1);
        let floor = floor.min(ceiling);
        Self {
            floor,
            ceiling,
            target: ceiling,
        }
    }

    pub fn target(&self) -> u32 {
        self.target
    }

    pub fn on_feedback(&mut self, loss_permille: u32, received_kbps: u32) -> Option<u32> {
        let raw = if loss_permille > 20 {
            self.target.saturating_mul(85) / 100
        } else if loss_permille < 5
            && received_kbps.saturating_mul(10) >= self.target.saturating_mul(9)
        {
            self.target.saturating_mul(105) / 100 + 1
        } else {
            self.target
        };
        let next = raw.clamp(self.floor, self.ceiling);
        let at_bound = next == self.floor || next == self.ceiling;
        if next != self.target && (at_bound || next.abs_diff(self.target) * 20 >= self.target) {
            self.target = next;
            Some(next)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loss_lowers_the_target_and_clamps_to_the_floor() {
        let mut rate = RateController::new(1000, 4000);
        assert_eq!(rate.on_feedback(50, 3900), Some(3400));
        assert_eq!(rate.on_feedback(50, 3900), Some(2890));
        for _ in 0..20 {
            rate.on_feedback(100, 0);
        }
        assert_eq!(rate.target(), 1000);
    }

    #[test]
    fn a_clean_link_raises_the_target_up_to_the_ceiling() {
        let mut rate = RateController::new(1000, 4000);
        rate.on_feedback(50, 3900);
        assert_eq!(rate.on_feedback(0, 3300), Some(3571));
        for _ in 0..40 {
            rate.on_feedback(0, 4000);
        }
        assert_eq!(rate.target(), 4000);
    }

    #[test]
    fn small_changes_are_not_reported() {
        let mut rate = RateController::new(1000, 4000);
        assert_eq!(rate.on_feedback(0, 0), None);
        assert_eq!(rate.target(), 4000);
    }
}
