use std::f64::consts::{FRAC_PI_2, PI};

use bmux_cpu_dispatch::testing::for_each_tier;
#[cfg(not(feature = "simulator"))]
use bmux_cpu_dispatch::testing::{report_header, report_throughput};
use proptest::prelude::*;

use super::*;

/// Relative closeness: `tolerance` scaled by the larger magnitude (at least 1).
fn close(a: [f64; 2], b: [f64; 2], tolerance: f64) -> bool {
    (0..2).all(|axis| {
        let scale = a[axis].abs().max(b[axis].abs()).max(1.0);
        (a[axis] - b[axis]).abs() <= tolerance * scale
    })
}

fn matrix_close(a: &[f64; 9], b: &[f64; 9], tolerance: f64) -> bool {
    a.iter()
        .zip(b)
        .all(|(a, b)| (a - b).abs() <= tolerance * a.abs().max(b.abs()).max(1.0))
}

fn integer_translate() -> impl Strategy<Value = Projection> {
    (-10_000_i32..10_000, -10_000_i32..10_000)
        .prop_map(|(dx, dy)| Projection::translate(f64::from(dx), f64::from(dy)).unwrap())
}

fn uniform_scale() -> impl Strategy<Value = Projection> {
    (0.125_f64..8.0, -1.0e4_f64..1.0e4, -1.0e4_f64..1.0e4).prop_map(|(scale, dx, dy)| {
        Projection::scale(scale)
            .unwrap()
            .then(&Projection::translate(dx, dy).unwrap())
            .unwrap()
    })
}

fn affine() -> impl Strategy<Value = Projection> {
    (
        -PI..PI,
        0.25_f64..4.0,
        0.25_f64..4.0,
        -0.9_f64..0.9,
        -1.0e3_f64..1.0e3,
        -1.0e3_f64..1.0e3,
    )
        .prop_map(|(angle, sx, sy, kx, dx, dy)| {
            Projection::rotate(angle)
                .unwrap()
                .then(&Projection::scale_xy(sx, -sy).unwrap())
                .unwrap()
                .then(&Projection::skew(kx, 0.0).unwrap())
                .unwrap()
                .then(&Projection::translate(dx, dy).unwrap())
                .unwrap()
        })
}

/// A rectangle mapped to a perturbed copy of itself (a perspective view of it).
fn projective() -> impl Strategy<Value = (Projection, Quad)> {
    (
        1.0_f64..100.0,
        1.0_f64..100.0,
        prop::array::uniform8(-0.2_f64..0.2),
        -50.0_f64..50.0,
    )
        .prop_filter_map("folded or degenerate", |(width, height, jitter, shift)| {
            let from = Quad::from_rect([0.0, 0.0], [width, height]);
            let mut to = from;
            for (index, corner) in to.corners.iter_mut().enumerate() {
                corner[0] += jitter[index * 2].mul_add(width, shift);
                corner[1] = jitter[index * 2 + 1].mul_add(height, corner[1]);
            }
            let projection = Projection::quad_to_quad(from, to).ok()?;
            (projection.class() == ProjectionClass::Projective).then_some((projection, from))
        })
}

fn any_projection() -> impl Strategy<Value = Projection> {
    prop_oneof![
        integer_translate(),
        uniform_scale(),
        affine(),
        projective().prop_map(|(projection, _)| projection),
    ]
}

/// Budgets that refuse only what `f64` cannot hold.
const UNBOUNDED: ProjectionLimits = ProjectionLimits {
    max_translation: f64::MAX,
    max_linear: f64::MAX,
    max_perspective: f64::MAX,
    min_determinant: f64::MIN_POSITIVE,
};

/// The inverse of any projection. When the preimage of the root origin lies near the horizon,
/// its coefficients exceed the default budget, and then [`Projection::inverse`] must refuse it
/// for exactly that.
fn inverse_of(projection: &Projection) -> Projection {
    let inverse = projection.inverse_within(&UNBOUNDED).unwrap();
    let within = inverse.validate(&ProjectionLimits::DEFAULT);
    assert_eq!(projection.inverse(), within.map(|()| inverse));
    inverse
}

/// Forward `w` at a local point (1 for affine classes).
fn forward_w(projection: &Projection, local: [f64; 2]) -> f64 {
    let m = projection.matrix();
    m[6].mul_add(local[0], m[7].mul_add(local[1], m[8]))
}

/// Near the horizon coordinates blow up and round trips lose digits; the
/// property tests stay where a rendered plane would.
fn well_conditioned(projection: &Projection, local: [f64; 2]) -> bool {
    forward_w(projection, local) >= 1e-2
}

/// The homography formula with plain operations, as a reference.
// Deliberately unfused: it checks the fused class-specific formulas.
#[allow(clippy::suboptimal_flops)]
fn textbook(projection: &Projection, local: [f64; 2]) -> [f64; 2] {
    let m = projection.matrix();
    let w = m[6] * local[0] + m[7] * local[1] + m[8];
    [
        (m[0] * local[0] + m[1] * local[1] + m[2]) / w,
        (m[3] * local[0] + m[4] * local[1] + m[5]) / w,
    ]
}

fn point() -> impl Strategy<Value = [f64; 2]> {
    (-200.0_f64..200.0, -200.0_f64..200.0).prop_map(<[f64; 2]>::from)
}

/// The defining shape of each class, checked on the matrix itself.
// Class shapes are exact by definition.
#[allow(clippy::float_cmp)]
fn shape_matches(projection: &Projection) -> bool {
    let m = projection.matrix();
    match projection.class() {
        ProjectionClass::IntegerTranslate => {
            m[..2] == [1.0, 0.0]
                && m[3..5] == [0.0, 1.0]
                && m[6..] == [0.0, 0.0, 1.0]
                && m[2].fract() == 0.0
                && m[5].fract() == 0.0
        }
        ProjectionClass::UniformScale => {
            m[0] > 0.0
                && m[0] == m[4]
                && m[1] == 0.0
                && m[3] == 0.0
                && m[6..] == [0.0, 0.0, 1.0]
                && (m[0] != 1.0 || m[2].fract() != 0.0 || m[5].fract() != 0.0)
        }
        ProjectionClass::Affine => {
            m[6..] == [0.0, 0.0, 1.0] && (m[1] != 0.0 || m[3] != 0.0 || m[0] != m[4] || m[0] <= 0.0)
        }
        ProjectionClass::Projective => m[6] != 0.0 || m[7] != 0.0,
    }
}

proptest! {
    #[test]
    fn project_then_unproject_round_trips(projection in any_projection(), local in point()) {
        let Some(root) = projection.project(local) else {
            prop_assert_eq!(projection.class(), ProjectionClass::Projective);
            return Ok(());
        };
        if !well_conditioned(&projection, local) {
            return Ok(());
        }
        let back = projection.unproject(root).unwrap();
        prop_assert!(close(back, local, 1e-7), "{local:?} -> {root:?} -> {back:?}");
    }

    #[test]
    fn unproject_then_project_round_trips(projection in any_projection(), root in point()) {
        let Some(local) = projection.unproject(root) else {
            prop_assert_eq!(projection.class(), ProjectionClass::Projective);
            return Ok(());
        };
        if !well_conditioned(&projection, local) {
            return Ok(());
        }
        let again = projection.project(local).unwrap();
        prop_assert!(close(again, root, 1e-7), "{root:?} -> {local:?} -> {again:?}");
    }

    #[test]
    fn projective_maps_its_source_rect_in_front((projection, from) in projective(), u in 0.0_f64..=1.0, v in 0.0_f64..=1.0) {
        let [[x0, y0], _, [x1, y1], _] = from.corners;
        let local = [u.mul_add(x1 - x0, x0), v.mul_add(y1 - y0, y0)];
        let root = projection.project(local);
        prop_assert!(root.is_some());
        let quad = projection.project_quad(from).unwrap();
        let bounds = quad.bounds();
        let [x, y] = root.unwrap();
        let slack = 1e-9 * bounds.max[0].abs().max(bounds.max[1].abs()).max(1.0);
        prop_assert!(x >= bounds.min[0] - slack && x <= bounds.max[0] + slack);
        prop_assert!(y >= bounds.min[1] - slack && y <= bounds.max[1] + slack);
    }

    #[test]
    fn quad_to_quad_sends_corners_to_corners((projection, from) in projective()) {
        let to = projection.project_quad(from).unwrap();
        let rebuilt = Projection::quad_to_quad(from, to).unwrap();
        prop_assert!(matrix_close(&rebuilt.matrix(), &projection.matrix(), 1e-6));
    }

    #[test]
    fn composition_applies_in_order(a in any_projection(), b in any_projection(), local in point()) {
        let Ok(composed) = a.then(&b) else { return Ok(()); };
        if !well_conditioned(&a, local)
            || a.project(local).is_none_or(|mid| !well_conditioned(&b, mid))
        {
            return Ok(());
        }
        let (Some(direct), Some(stepwise)) = (composed.project(local), a.project(local).and_then(|p| b.project(p))) else {
            return Ok(());
        };
        prop_assert!(close(direct, stepwise, 1e-6), "{direct:?} vs {stepwise:?}");
    }

    #[test]
    fn composition_is_associative(a in any_projection(), b in any_projection(), c in any_projection()) {
        let (Ok(left), Ok(right)) = (
            a.then(&b).and_then(|ab| ab.then(&c)),
            b.then(&c).and_then(|bc| a.then(&bc)),
        ) else {
            return Ok(());
        };
        prop_assert!(matrix_close(&left.matrix(), &right.matrix(), 1e-6));
    }

    #[test]
    fn exact_classes_compose_associatively_and_exactly(
        translations in prop::array::uniform3((-1000_i32..1000, -1000_i32..1000)),
        scales in prop::array::uniform3(prop::sample::select(vec![0.125, 0.25, 0.5, 1.0, 2.0, 4.0, 8.0])),
    ) {
        // Integer offsets and power-of-two scales compose without rounding.
        let parts: Vec<Projection> = translations
            .iter()
            .zip(scales)
            .map(|(&(dx, dy), scale)| {
                Projection::scale(scale)
                    .unwrap()
                    .then(&Projection::translate(f64::from(dx), f64::from(dy)).unwrap())
                    .unwrap()
            })
            .collect();
        let left = parts[0].then(&parts[1]).unwrap().then(&parts[2]).unwrap();
        let right = parts[0].then(&parts[1].then(&parts[2]).unwrap()).unwrap();
        prop_assert_eq!(left, right);
        let undone = left.then(&left.inverse().unwrap()).unwrap();
        prop_assert_eq!(undone, Projection::IDENTITY);
    }

    #[test]
    fn inverse_composes_to_identity(projection in any_projection(), local in point()) {
        let inverse = inverse_of(&projection);
        let identity = projection.then_within(&inverse, &UNBOUNDED).unwrap();
        prop_assert!(matrix_close(&identity.matrix(), &Projection::IDENTITY.matrix(), 1e-6));
        if let Some(root) = projection.project(local)
            && well_conditioned(&projection, local)
        {
            prop_assert!(close(inverse.project(root).unwrap(), local, 1e-7));
        }
    }

    #[test]
    fn class_matches_matrix_shape(projection in any_projection(), other in any_projection()) {
        prop_assert!(shape_matches(&projection));
        if let Ok(composed) = projection.then(&other) {
            prop_assert!(shape_matches(&composed));
            // Exact composition never needs a more general class than its parts.
            if projection.class() < ProjectionClass::Affine && other.class() < ProjectionClass::Affine {
                prop_assert!(composed.class() <= ProjectionClass::UniformScale);
            }
            if projection.class() <= ProjectionClass::Affine && other.class() <= ProjectionClass::Affine {
                prop_assert!(composed.class() <= ProjectionClass::Affine);
            }
        }
        if let Ok(inverse) = projection.inverse() {
            prop_assert!(shape_matches(&inverse));
            if projection.class() <= ProjectionClass::Affine {
                prop_assert!(inverse.class() <= ProjectionClass::Affine);
            }
        }
    }

    #[test]
    fn specialised_formulas_agree_with_the_general_one(projection in any_projection(), local in point()) {
        if !well_conditioned(&projection, local) {
            return Ok(());
        }
        prop_assert!(close(projection.apply(local), textbook(&projection, local), 1e-9));
    }
}

#[test]
fn constructors_report_their_simplest_class() {
    use ProjectionClass::{Affine, IntegerTranslate, Projective, UniformScale};
    let class = |projection: Result<Projection, ProjectionError>| projection.unwrap().class();
    assert_eq!(Projection::IDENTITY.class(), IntegerTranslate);
    assert_eq!(class(Projection::translate(3.0, -4.0)), IntegerTranslate);
    assert_eq!(class(Projection::translate(0.5, 0.0)), UniformScale);
    assert_eq!(class(Projection::scale(1.0)), IntegerTranslate);
    assert_eq!(class(Projection::scale(2.0)), UniformScale);
    assert_eq!(
        class(Projection::scale_about(2.0, [3.0, 5.0])),
        UniformScale
    );
    assert_eq!(class(Projection::scale(-1.0)), Affine);
    assert_eq!(class(Projection::scale_xy(2.0, 3.0)), Affine);
    assert_eq!(class(Projection::skew(0.5, 0.0)), Affine);
    assert_eq!(class(Projection::rotate(0.0)), IntegerTranslate);
    assert_eq!(class(Projection::rotate(FRAC_PI_2)), Affine);
    assert_eq!(
        class(Projection::from_matrix([
            2.0, 0.0, 2.0, 0.0, 2.0, 4.0, 0.0, 0.0, 2.0
        ])),
        IntegerTranslate
    );
    assert_eq!(
        class(Projection::from_matrix([
            1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.01, 0.0, 1.0
        ])),
        Projective
    );

    let from = Quad::from_rect([0.0, 0.0], [10.0, 10.0]);
    let zoomed = Quad::from_rect([4.0, 6.0], [20.0, 20.0]);
    assert_eq!(class(Projection::quad_to_quad(from, zoomed)), UniformScale);
    let moved = Quad::from_rect([4.0, 6.0], [10.0, 10.0]);
    assert_eq!(
        class(Projection::quad_to_quad(from, moved)),
        IntegerTranslate
    );
    let parallelogram = Quad {
        corners: [[0.0, 0.0], [10.0, 0.0], [15.0, 10.0], [5.0, 10.0]],
    };
    assert_eq!(class(Projection::quad_to_quad(from, parallelogram)), Affine);
    let trapezoid = Quad {
        corners: [[2.0, 0.0], [8.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
    };
    assert_eq!(class(Projection::quad_to_quad(from, trapezoid)), Projective);
}

#[test]
fn compositions_report_their_simplest_exact_class() {
    use ProjectionClass::{IntegerTranslate, UniformScale};
    let half = Projection::scale(0.5).unwrap();
    let double = Projection::scale(2.0).unwrap();
    let step = Projection::translate(0.5, 0.5).unwrap();
    assert_eq!(double.then(&half).unwrap(), Projection::IDENTITY);
    assert_eq!(step.then(&step).unwrap().class(), IntegerTranslate);
    assert_eq!(step.then(&double).unwrap().class(), UniformScale);
    assert_eq!(double.then(&step).unwrap().class(), UniformScale);
    let center = [3.0, 5.0];
    let zoom_in = Projection::scale_about(2.0, center).unwrap();
    let zoom_out = Projection::scale_about(0.5, center).unwrap();
    assert_eq!(zoom_in.then(&zoom_out).unwrap(), Projection::IDENTITY);
    let flip = Projection::scale(-1.0).unwrap();
    assert_eq!(flip.then(&flip).unwrap(), Projection::IDENTITY);
    let trapezoid = Projection::quad_to_quad(
        Quad::from_rect([0.0, 0.0], [10.0, 10.0]),
        Quad {
            corners: [[2.0, 0.0], [8.0, 0.0], [10.0, 10.0], [0.0, 10.0]],
        },
    )
    .unwrap();
    let back = trapezoid.then(&trapezoid.inverse().unwrap()).unwrap();
    assert!(matrix_close(
        &back.matrix(),
        &Projection::IDENTITY.matrix(),
        1e-12
    ));
}

#[test]
fn rotation_uses_deterministic_libm() {
    let m = Projection::rotate(1.0).unwrap().matrix();
    assert_eq!(m[0].to_bits(), 0.540_302_305_868_139_8_f64.to_bits());
    assert_eq!(m[3].to_bits(), 0.841_470_984_807_896_5_f64.to_bits());
    assert_eq!(m[1], -m[3]);
    assert!(close(
        Projection::rotate(FRAC_PI_2)
            .unwrap()
            .project([1.0, 0.0])
            .unwrap(),
        [0.0, 1.0],
        1e-15
    ));
}

#[test]
fn degenerate_inputs_are_refused() {
    use ProjectionError::{
        DegenerateQuad, InvalidLimits, LinearOutOfRange, NonFinite, NotInvertible,
        PerspectiveOutOfRange, TranslationOutOfRange,
    };
    assert_eq!(Projection::scale(0.0), Err(NotInvertible));
    assert_eq!(Projection::scale(1.0e-7), Err(NotInvertible));
    assert_eq!(Projection::scale(2.0e6), Err(LinearOutOfRange));
    assert_eq!(Projection::skew(1.0, 1.0), Err(NotInvertible));
    assert_eq!(Projection::from_matrix([0.0; 9]), Err(NotInvertible));
    assert_eq!(Projection::translate(f64::NAN, 0.0), Err(NonFinite));
    assert_eq!(Projection::translate(f64::INFINITY, 0.0), Err(NonFinite));
    assert_eq!(
        Projection::translate(2.0e9, 0.0),
        Err(TranslationOutOfRange)
    );
    assert_eq!(Projection::rotate(f64::NAN), Err(NonFinite));
    assert_eq!(
        Projection::from_matrix([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0e4, 0.0, 1.0]),
        Err(PerspectiveOutOfRange)
    );
    // Normalising by a tiny `i` overflows rather than producing infinities.
    assert_eq!(
        Projection::from_matrix([f64::MAX, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.5]),
        Err(NonFinite)
    );
    let limits = ProjectionLimits {
        max_linear: 4.0,
        ..ProjectionLimits::DEFAULT
    };
    let big = Projection::scale(8.0).unwrap();
    assert_eq!(big.validate(&limits), Err(LinearOutOfRange));
    assert_eq!(
        big.then_within(&Projection::scale(0.25).unwrap(), &limits)
            .map(|p| p.class()),
        Ok(ProjectionClass::UniformScale)
    );
    assert_eq!(
        big.inverse_within(&limits).unwrap().validate(&limits),
        Ok(())
    );
    assert_eq!(
        Projection::scale(2.0).unwrap().then_within(&big, &limits),
        Err(LinearOutOfRange)
    );
    for broken in [
        ProjectionLimits {
            max_translation: f64::NAN,
            ..ProjectionLimits::DEFAULT
        },
        ProjectionLimits {
            min_determinant: 0.0,
            ..ProjectionLimits::DEFAULT
        },
        ProjectionLimits {
            max_perspective: -1.0,
            ..ProjectionLimits::DEFAULT
        },
    ] {
        assert_eq!(Projection::IDENTITY.validate(&broken), Err(InvalidLimits));
    }
    // A composition can leave the budget its parts fit.
    let far = Projection::translate(9.0e8, 0.0).unwrap();
    assert_eq!(far.then(&far), Err(TranslationOutOfRange));

    let square = Quad::from_rect([0.0, 0.0], [1.0, 1.0]);
    let line = Quad {
        corners: [[0.0, 0.0], [1.0, 0.0], [2.0, 0.0], [3.0, 0.0]],
    };
    assert_eq!(Projection::quad_to_quad(square, line), Err(DegenerateQuad));
    assert_eq!(Projection::quad_to_quad(line, square), Err(DegenerateQuad));
    let point = Quad {
        corners: [[1.0, 1.0]; 4],
    };
    assert_eq!(Projection::quad_to_quad(square, point), Err(DegenerateQuad));
    let nan = Quad {
        corners: [[f64::NAN, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
    };
    assert_eq!(Projection::quad_to_quad(nan, square), Err(NonFinite));
}

#[test]
fn quad_mapping_through_the_horizon_is_folded() {
    // Swapping two corners twists the square: some of it must pass the horizon.
    let square = Quad::from_rect([0.0, 0.0], [1.0, 1.0]);
    let bowtie = Quad {
        corners: [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [1.0, 1.0]],
    };
    let result = Projection::quad_to_quad(square, bowtie);
    assert!(
        matches!(
            result,
            Err(ProjectionError::Folded | ProjectionError::DegenerateQuad)
        ),
        "{result:?}"
    );
    let concave = Quad {
        corners: [[0.0, 0.0], [4.0, 0.0], [1.0, 1.0], [0.0, 4.0]],
    };
    assert_eq!(
        Projection::quad_to_quad(square, concave),
        Err(ProjectionError::Folded)
    );
}

#[test]
fn horizon_hides_points_behind_it() {
    // w = x + 1: the horizon is the line x = -1, visible for x > -1.
    let projection =
        Projection::from_matrix([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 1.0, 0.0, 1.0]).unwrap();
    assert_eq!(projection.project([0.0, 3.0]), Some([0.0, 3.0]));
    assert_eq!(projection.project([1.0, 4.0]), Some([0.5, 2.0]));
    assert_eq!(projection.project([-1.0, 0.0]), None);
    assert_eq!(projection.project([-2.0, 0.0]), None);
    assert_eq!(projection.project([f64::NAN, 0.0]), None);
    // Visible points map to x < 1; x = 2 comes from x = -2, which is hidden.
    assert_eq!(projection.unproject([0.5, 2.0]), Some([1.0, 4.0]));
    assert_eq!(projection.unproject([2.0, 0.0]), None);
    assert_eq!(projection.unproject([1.0, 0.0]), None);
    assert_eq!(projection.unproject([f64::INFINITY, 0.0]), None);
    // The raw formula still divides, for callers that check themselves.
    assert_eq!(projection.apply([-2.0, 0.0]), [2.0, 0.0]);
    // The inverse sees exactly the image of the visible side.
    let inverse = projection.inverse().unwrap();
    assert!(close(
        inverse.project([0.5, 2.0]).unwrap(),
        [1.0, 4.0],
        1e-15
    ));
    assert_eq!(inverse.project([2.0, 0.0]), None);
    assert_eq!(projection.project_rect([-2.0, 0.0], [4.0, 1.0]), None);
    // Negating the matrix shows the other side.
    let flipped =
        Projection::from_matrix([-1.0, 0.0, 0.0, 0.0, -1.0, 0.0, -1.0, 0.0, -1.0]).unwrap();
    assert_eq!(flipped.project([0.0, 3.0]), None);
    assert_eq!(flipped.project([-2.0, 2.0]), Some([2.0, -2.0]));
}

#[test]
fn overflowing_results_are_refused_but_raw_formulas_are_not() {
    let projection = Projection::scale(1.0e6).unwrap();
    assert_eq!(projection.project([f64::MAX, 0.0]), None);
    assert_eq!(projection.apply([f64::MAX, 0.0])[0], f64::INFINITY);
    let shrink = Projection::scale(1.0e-5).unwrap();
    assert_eq!(shrink.unproject([f64::MAX, 0.0]), None);
    assert_eq!(shrink.apply_inverse([f64::MAX, 0.0])[0], f64::INFINITY);
}

#[test]
fn rects_project_to_quads_with_cell_covers() {
    let projection = Projection::scale(0.5)
        .unwrap()
        .then(&Projection::translate(3.0, 4.0).unwrap())
        .unwrap();
    let quad = projection.project_cell_rect(Rect::new(1, 2, 3, 5)).unwrap();
    assert_eq!(
        quad.corners,
        [[3.5, 5.0], [5.0, 5.0], [5.0, 7.5], [3.5, 7.5]]
    );
    let bounds = quad.bounds();
    assert_eq!((bounds.min, bounds.max), ([3.5, 5.0], [5.0, 7.5]));
    assert_eq!(bounds.cell_cover(), Rect::new(3, 5, 2, 3));

    let rotated = Projection::rotate(FRAC_PI_2)
        .unwrap()
        .project_rect([0.0, 0.0], [2.0, 1.0])
        .unwrap()
        .bounds();
    assert!(close(rotated.min, [-1.0, 0.0], 1e-15));
    assert!(close(rotated.max, [0.0, 2.0], 1e-15));
}

/// A projection with exact parts: whole-cell offsets on either side, and sometimes a
/// pivot.
fn with_parts() -> impl Strategy<Value = Projection> {
    (
        any_projection(),
        -500_i64..500,
        -500_i64..500,
        -500_i64..500,
        -500_i64..500,
    )
        .prop_map(|(projection, ax, ay, bx, by)| projection.child(ax, ay).offset_by(bx, by))
}

proptest! {
    #[test]
    fn whole_cell_offsets_evaluate_as_the_legacy_origin_arithmetic(
        projection in any_projection(),
        origin in (-2_000_i64..2_000, -2_000_i64..2_000),
        local in point(),
        terminal in point(),
    ) {
        // `PictureMapping` added a context's origin by hand before F2.
        let placed = projection.offset_by(origin.0, origin.1);
        #[allow(clippy::cast_precision_loss)] // Small whole numbers.
        let (ox, oy) = (origin.0 as f64, origin.1 as f64);
        let forward = projection.apply(local);
        let expected = [forward[0] + ox, forward[1] + oy];
        prop_assert_eq!(placed.apply(local).map(f64::to_bits), expected.map(f64::to_bits));
        prop_assert_eq!(
            placed.unproject(terminal).map(|p| p.map(f64::to_bits)),
            projection.unproject([terminal[0] - ox, terminal[1] - oy]).map(|p| p.map(f64::to_bits))
        );
        prop_assert_eq!(placed.class(), projection.class());
    }

    #[test]
    fn parts_compose_as_their_matrix(projection in with_parts(), local in point()) {
        prop_assert!(shape_matches(&projection));
        let combined = Projection::from_matrix(projection.matrix()).unwrap();
        prop_assert_eq!(combined.class(), projection.class());
        if well_conditioned(&combined, local) {
            prop_assert!(close(projection.apply(local), combined.apply(local), 1e-9));
            let root = projection.apply(local);
            prop_assert!(close(projection.apply_inverse(root), local, 1e-6));
            let inverse = inverse_of(&projection);
            prop_assert!(close(inverse.apply(root), local, 1e-6));
        }
    }

    #[test]
    fn a_pivot_scale_evaluates_as_a_camera(
        scale in 0.01_f64..8.0,
        from in point(),
        to in point(),
        world in point(),
        screen in point(),
    ) {
        let projection = Projection::scale_from(scale, from, to).unwrap();
        let camera = [
            (world[0] - from[0]).mul_add(scale, to[0]),
            (world[1] - from[1]).mul_add(scale, to[1]),
        ];
        prop_assert_eq!(projection.apply(world).map(f64::to_bits), camera.map(f64::to_bits));
        let back = [
            (screen[0] - to[0]) / scale + from[0],
            (screen[1] - to[1]) / scale + from[1],
        ];
        prop_assert_eq!(projection.apply_inverse(screen).map(f64::to_bits), back.map(f64::to_bits));
    }
}

#[test]
fn whole_cell_offsets_are_the_integer_fast_path() {
    let offset = Projection::offset(3, -4);
    assert_eq!(offset.class(), ProjectionClass::IntegerTranslate);
    assert_eq!(offset.translation(), Some([3, -4]));
    assert_eq!(
        offset.matrix(),
        Projection::translate(3.0, -4.0).unwrap().matrix()
    );
    assert_eq!(offset.apply([1.5, 2.0]), [4.5, -2.0]);
    assert_eq!(offset.offset_by(-3, 4), Projection::IDENTITY);
    assert_eq!(offset.child(2, 1).translation(), Some([5, -3]));
    assert_eq!(Projection::IDENTITY.translation(), Some([0, 0]));
    let scaled = Projection::scale(2.0).unwrap();
    assert_eq!(scaled.translation(), None);
    assert_eq!(
        scaled.offset_by(1, 1).class(),
        ProjectionClass::UniformScale
    );
    assert_eq!(scaled.child(1, 0).apply([0.0, 0.0]), [2.0, 0.0]);
    // A pivot at zoom 1 with whole cells between pivot and target is a translation.
    let camera = Projection::scale_from(1.0, [2.0, 3.0], [10.0, 10.0]).unwrap();
    assert_eq!(camera.translation(), Some([8, 7]));
    assert_eq!(
        Projection::scale_from(1.0, [0.5, 0.0], [0.0, 0.0])
            .unwrap()
            .class(),
        ProjectionClass::UniformScale
    );
    assert_eq!(
        Projection::scale_from(2.0, [f64::NAN, 0.0], [0.0, 0.0]),
        Err(ProjectionError::NonFinite)
    );
}

#[test]
fn parts_keep_a_projective_horizon() {
    let projection = Projection::from_matrix([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.0, 1.0])
        .unwrap()
        .child(2, 0)
        .offset_by(1, 1);
    // `w` is evaluated after the pivot: local x = -2 maps to x = 0 of the kernel.
    assert_eq!(projection.project([-2.0, 0.0]), Some([1.0, 1.0]));
    assert_eq!(projection.project([-4.0, 0.0]), None);
    assert_eq!(projection.unproject([1.0, 1.0]), Some([-2.0, 0.0]));
}

/// The root origin lies near this homography's horizon seen from the other side, so its inverse
/// has large coefficients there, and small ones once an offset moves the origin away.
#[test]
fn an_inverse_is_refused_by_the_budget_of_the_whole_map() {
    let projection = Projection::from_matrix([
        0.018_000_909_954_266_09,
        0.108_282_305_916_572_36,
        -3.860_755_424_266_772,
        0.198_073_408_402_040_46,
        1.194_126_742_081_017_3,
        -0.147_692_317_555_737_14,
        0.390_680_749_821_142_9,
        -0.025_849_709_967_648_68,
        1.0,
    ])
    .unwrap();
    assert_eq!(
        projection.inverse(),
        Err(ProjectionError::PerspectiveOutOfRange)
    );
    // Points still go both ways.
    let local = [90.0, 3.0];
    let root = projection.project(local).unwrap();
    assert!(close(projection.unproject(root).unwrap(), local, 1e-9));

    let moved = projection.offset_by(0, -1);
    let inverse = moved.inverse().unwrap();
    assert_eq!(
        inverse.class(),
        Projection::from_matrix(moved.matrix())
            .unwrap()
            .inverse()
            .unwrap()
            .class()
    );
    let root = moved.project(local).unwrap();
    assert!(close(inverse.project(root).unwrap(), local, 1e-9));
}

#[test]
fn equality_compares_the_map_not_its_encoding() {
    // The same whole-cell translation, held as an offset or in the matrix.
    for (dx, dy) in [(0, 0), (3, 4), (-7, 2), (1 << 20, -(1 << 20))] {
        #[allow(clippy::cast_precision_loss)] // Small whole numbers convert exactly.
        let translate = Projection::translate(dx as f64, dy as f64).unwrap();
        assert_eq!(Projection::offset(dx, dy), translate);
        assert_eq!(Projection::IDENTITY.offset_by(dx, dy), translate);
        assert_eq!(Projection::IDENTITY.child(dx, dy), translate);
    }
    // The same camera, pivoted or plain.
    let camera = Projection::scale_from(2.0, [3.0, 4.0], [10.0, 10.0]).unwrap();
    let plain = Projection::from_affine([2.0, 0.0, 4.0, 0.0, 2.0, 2.0]).unwrap();
    assert_eq!(camera, plain);
    assert_eq!(
        Projection::scale(2.0).unwrap().child(1, 1),
        Projection::from_affine([2.0, 0.0, 2.0, 0.0, 2.0, 2.0]).unwrap()
    );
    // Different maps stay different.
    assert_ne!(Projection::offset(3, 4), Projection::offset(4, 3));
    assert_ne!(camera, Projection::scale(2.0).unwrap());
}

/// One of each kind, the last two with a horizon and parts.
fn row_projections() -> [(&'static str, Projection); 5] {
    let tilted = Projection::from_matrix([1.1, 0.2, 3.0, -0.1, 0.9, 5.0, 0.004, -0.02, 1.0]);
    let tilted = tilted.unwrap();
    [
        ("translate", Projection::translate(3.0, -7.0).unwrap()),
        ("scale", Projection::scale(1.7).unwrap()),
        (
            "affine",
            Projection::from_matrix([1.1, 0.4, 3.0, -0.3, 0.9, 5.0, 0.0, 0.0, 1.0]).unwrap(),
        ),
        ("projective", tilted),
        ("projective inverse", tilted.inverse().unwrap()),
    ]
}

#[test]
fn every_tier_unprojects_a_row_as_its_points() {
    for (name, projection) in row_projections() {
        let mut lost = 0;
        for_each_tier(|tier| {
            for y in (-60..90).step_by(7).map(f64::from).chain([f64::NAN]) {
                let x = |i: usize| f64::from(u32::try_from(i).unwrap()).mul_add(1.5, -40.25);
                let mut row = [None; 131];
                projection.unproject_row(x, y, &mut row);
                for (i, actual) in row.into_iter().enumerate() {
                    let expected = projection.unproject([x(i), y]);
                    lost += usize::from(expected.is_none());
                    assert_eq!(
                        actual.map(|p| p.map(f64::to_bits)),
                        expected.map(|p| p.map(f64::to_bits)),
                        "{tier} {name} at {}, {y}",
                        x(i)
                    );
                }
            }
        });
        assert!(lost > 0, "{name}: every point has a preimage");
    }
}

/// For `scripts/bench-kernels.sh`. A simulated clock times nothing.
#[cfg(not(feature = "simulator"))]
#[test]
#[ignore = "benchmark"]
fn bench_kernels() {
    report_header();
    let mut row = [None; 200];
    for (name, projection) in row_projections() {
        report_throughput(
            &format!("unproject {name}, 200x60 cells"),
            200 * 60 * 16,
            || {
                for y in 0..60 {
                    let x = |i: usize| f64::from(u32::try_from(i).unwrap_or(0)) + 0.5;
                    projection.unproject_row(x, f64::from(y) + 0.5, &mut row);
                    std::hint::black_box(&mut row);
                }
            },
        );
    }
}
