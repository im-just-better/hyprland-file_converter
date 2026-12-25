//! Keeps the program from needing a newer C library than it has to.
//!
//! glibc 2.43 gave `acosf` and `atan2f` new versions of their own, so a program
//! that is linked on a system with 2.43 or newer does not start on Debian 13,
//! Ubuntu 24.04 or any other with an older one ("version `GLIBC_2.43' not
//! found"). Everything else that the program uses is in 2.35 or older. These two
//! are defined here, through the 64-bit functions, whose versions are old, and
//! the linker takes them for the calls of the standard library and of egui.
//!
//! To see that it works: `LC_ALL=C readelf -W -V target/release/hyprland_converter_gui`
//! must not list `GLIBC_2.43` (`build-appimage.sh` looks at it after a build).
//! The results are those of the 64-bit functions, rounded to 32 bits.

#[unsafe(no_mangle)]
pub extern "C" fn atan2f(y: f32, x: f32) -> f32 {
    // No endless loop: LLVM would only turn this into a call of `atan2f` again if it
    // were allowed to change the result.
    f64::atan2(f64::from(y), f64::from(x)) as f32
}

#[unsafe(no_mangle)]
pub extern "C" fn acosf(x: f32) -> f32 {
    f64::acos(f64::from(x)) as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::{FRAC_PI_2, FRAC_PI_4, PI};

    #[test]
    fn atan2_has_the_exact_cases() {
        assert_eq!(atan2f(0.0, 1.0), 0.0);
        assert_eq!(atan2f(-0.0, 1.0).to_bits(), (-0.0_f32).to_bits());
        assert_eq!(atan2f(0.0, -1.0), PI);
        assert_eq!(atan2f(-0.0, -1.0), -PI);
        assert_eq!(atan2f(0.0, 0.0), 0.0);
        assert_eq!(atan2f(0.0, -0.0), PI);
        assert_eq!(atan2f(1.0, 0.0), FRAC_PI_2);
        assert_eq!(atan2f(-1.0, 0.0), -FRAC_PI_2);
        // The four quadrants.
        assert_eq!(atan2f(1.0, 1.0), FRAC_PI_4);
        assert_eq!(atan2f(1.0, -1.0), 3.0 * FRAC_PI_4);
        assert_eq!(atan2f(-1.0, -1.0), -3.0 * FRAC_PI_4);
        assert_eq!(atan2f(-1.0, 1.0), -FRAC_PI_4);
        // Infinities.
        let inf = f32::INFINITY;
        assert_eq!(atan2f(inf, inf), FRAC_PI_4);
        assert_eq!(atan2f(inf, -inf), 3.0 * FRAC_PI_4);
        assert_eq!(atan2f(inf, 1.0), FRAC_PI_2);
        assert_eq!(atan2f(1.0, inf), 0.0);
        assert_eq!(atan2f(1.0, -inf), PI);
        assert_eq!(atan2f(-1.0, inf).to_bits(), (-0.0_f32).to_bits());
        // Not a number in, not a number out.
        assert!(atan2f(f32::NAN, 1.0).is_nan());
        assert!(atan2f(1.0, f32::NAN).is_nan());
    }

    #[test]
    fn acos_has_the_exact_cases() {
        assert_eq!(acosf(1.0), 0.0);
        assert_eq!(acosf(-1.0), PI);
        assert_eq!(acosf(0.0), FRAC_PI_2);
        assert_eq!(acosf(-0.0), FRAC_PI_2);
        assert_eq!(acosf(0.5), PI / 3.0);
        assert_eq!(acosf(-0.5), 2.0 * PI / 3.0);
        // Outside -1..1 there is no angle.
        for x in [
            1.000_000_1,
            -1.000_000_1,
            2.0,
            -7.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
        ] {
            assert!(acosf(x).is_nan(), "{x}");
        }
    }

    /// A few hundred values, from a fixed sequence.
    fn values(count: usize) -> impl Iterator<Item = f32> {
        let mut state = 12_345_u32;
        (0..count).map(move |_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state as f32 / u32::MAX as f32 - 0.5) * 2000.0
        })
    }

    #[test]
    fn atan2_is_the_angle_of_the_point() {
        let mut inputs: Vec<f32> = values(600).collect();
        inputs.extend([1e-30, -1e-30, 1e30, -1e30, 3.0e-45]);
        for &[y, x] in inputs.as_chunks::<2>().0 {
            let angle = atan2f(y, x);
            assert!((-PI..=PI).contains(&angle), "{y} {x}: {angle}");
            // What the math says: it is the 64-bit result, rounded.
            let wide = f64::from(y).atan2(f64::from(x));
            assert_eq!(angle, wide as f32, "{y} {x}");
            // And the point is in the direction of the angle.
            let (sin, cos) = (f64::from(angle).sin(), f64::from(angle).cos());
            let length = f64::from(y).hypot(f64::from(x));
            assert!(
                (f64::from(y) - length * sin).abs() <= length * 1e-6,
                "{y} {x}"
            );
            assert!(
                (f64::from(x) - length * cos).abs() <= length * 1e-6,
                "{y} {x}"
            );
            // What the standard library gives is ours.
            assert_eq!(y.atan2(x).to_bits(), angle.to_bits(), "{y} {x}");
        }
    }

    #[test]
    fn acos_is_the_angle_of_the_cosine() {
        let mut inputs: Vec<f32> = (0..=400).map(|i| i as f32 / 200.0 - 1.0).collect();
        inputs.extend(values(300).map(|v| v / 1000.0));
        for x in inputs {
            let angle = acosf(x);
            assert!((0.0..=PI).contains(&angle), "{x}: {angle}");
            assert_eq!(angle, f64::from(x).acos() as f32, "{x}");
            assert!((f64::from(angle).cos() - f64::from(x)).abs() <= 1e-6, "{x}");
            assert_eq!(x.acos().to_bits(), angle.to_bits(), "{x}");
        }
        // The cosine of an angle is taken back to the angle.
        for angle in values(200).map(|v| (v / 2000.0 + 0.5) * PI) {
            let back = acosf(angle.cos());
            assert!((back - angle).abs() <= 1e-3, "{angle}: {back}");
        }
    }
}
