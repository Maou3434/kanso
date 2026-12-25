//! Pure Rust spring physics for silky-smooth pop-out / reveal transitions.

/// Second-order damped harmonic oscillator (spring) for UI animations.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spring {
    pub value: f32,
    pub velocity: f32,
    pub target: f32,
    pub stiffness: f32,
    pub damping: f32,
}

impl Spring {
    /// Critically damped exit parameters (`zeta ≈ 1.0`) for crisp, zero-overshoot hide glides.
    pub const EXIT_STIFFNESS: f32 = 340.0;
    pub const EXIT_DAMPING: f32 = 36.9;

    /// Snappy iOS-style spring with a subtle organic pop-out settle.
    #[must_use]
    pub const fn snappy(initial: f32) -> Self {
        Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            stiffness: 340.0,
            damping: 26.0,
        }
    }

    /// Configures target and directional damping for reveal (`true` -> snappy pop-out) vs
    /// hide (`false` -> critically-damped zero-overshoot exit).
    pub fn set_reveal_target(&mut self, revealed: bool) {
        if revealed {
            self.stiffness = 340.0;
            self.damping = 26.0;
            self.target = 1.0;
        } else {
            self.stiffness = Self::EXIT_STIFFNESS;
            self.damping = Self::EXIT_DAMPING;
            self.target = 0.0;
        }
    }

    /// Sets the target value without resetting current position or velocity.
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// Returns `true` while the spring is still moving toward `target`.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        (self.target - self.value).abs() > 0.001 || self.velocity.abs() > 0.002
    }

    /// Advances the spring by `dt_sec` seconds (clamped for stability) and returns `true` if still active.
    pub fn step(&mut self, dt_sec: f32) -> bool {
        if !self.is_animating() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        let dt = if dt_sec.is_finite() {
            dt_sec.clamp(0.001, 0.033)
        } else {
            0.016
        };
        // Semi-implicit Euler integration (two substeps for crisp high-stiffness stability).
        let sub_dt = dt * 0.5;
        for _ in 0..2 {
            let force = (self.target - self.value) * self.stiffness;
            let damping = self.velocity * self.damping;
            self.velocity += (force - damping) * sub_dt;
            self.value += self.velocity * sub_dt;
        }
        if !self.is_animating() {
            self.value = self.target;
            self.velocity = 0.0;
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snappy_spring_converges_cleanly_to_target() {
        let mut s = Spring::snappy(0.0);
        assert!(!s.is_animating());

        s.set_target(1.0);
        assert!(s.is_animating());

        for _ in 0..90 {
            s.step(1.0 / 60.0);
        }
        assert!(!s.is_animating());
        assert!((s.value - 1.0).abs() < 1e-4);
    }

    #[test]
    fn reveal_and_critically_damped_hide_have_symmetric_duration_and_no_hide_overshoot() {
        let mut reveal = Spring::snappy(0.0);
        reveal.set_reveal_target(true);
        let mut reveal_frames = 0usize;
        while reveal.step(1.0 / 60.0) && reveal_frames < 240 {
            reveal_frames += 1;
        }
        assert!(!reveal.is_animating());

        let mut hide = Spring::snappy(1.0);
        hide.set_reveal_target(false);
        let mut hide_frames = 0usize;
        let mut min_val = 1.0f32;
        while hide.step(1.0 / 60.0) && hide_frames < 240 {
            min_val = min_val.min(hide.value);
            hide_frames += 1;
        }
        assert!(!hide.is_animating());
        assert!(
            min_val >= -0.002,
            "critically-damped hide must not overshoot below 0, min_val={min_val}"
        );
        // Both directions should settle smoothly within comparable frame counts (~15..45 frames).
        assert!(
            (12..=50).contains(&reveal_frames),
            "reveal_frames={reveal_frames}"
        );
        assert!(
            (12..=50).contains(&hide_frames),
            "hide_frames={hide_frames}"
        );
    }

    #[test]
    fn spring_step_handles_nan_and_infinity_dt_safely() {
        let mut s = Spring::snappy(0.0);
        s.set_target(1.0);
        for dt in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 0.0] {
            let _ = s.step(dt);
            assert!(s.value.is_finite(), "spring value poisoned by dt={dt}");
            assert!(
                s.velocity.is_finite(),
                "spring velocity poisoned by dt={dt}"
            );
        }
        for _ in 0..120 {
            s.step(1.0 / 60.0);
        }
        assert!((s.value - 1.0).abs() < 1e-3);
    }
}
