//! The little linear algebra the conversion needs, in f64.

pub type Vec3 = [f64; 3];
/// A 3x3 matrix by rows, for column vectors.
pub type Mat3 = [[f64; 3]; 3];
/// A unit quaternion, `[w, x, y, z]`.
pub type Quat = [f64; 4];

pub const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

pub fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    let mut out = [[0.0; 3]; 3];
    for (row, out_row) in out.iter_mut().enumerate() {
        for (col, value) in out_row.iter_mut().enumerate() {
            *value = (0..3).map(|i| a[row][i] * b[i][col]).sum();
        }
    }
    out
}

pub fn mul_vec(a: &Mat3, v: &Vec3) -> Vec3 {
    [0, 1, 2].map(|row| (0..3).map(|i| a[row][i] * v[i]).sum())
}

pub fn transpose(a: &Mat3) -> Mat3 {
    [0, 1, 2].map(|row| [0, 1, 2].map(|col| a[col][row]))
}

pub fn sub(a: &Vec3, b: &Vec3) -> Vec3 {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn lerp(a: &Vec3, b: &Vec3, alpha: f64) -> Vec3 {
    [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * alpha)
}

pub fn length(v: &Vec3) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

/// The right-handed turn of `degrees` about the axis `axis` (0 X, 1 Y, 2 Z).
pub fn axis_rotation(axis: usize, degrees: f64) -> Mat3 {
    let (sin, cos) = degrees.to_radians().sin_cos();
    match axis {
        0 => [[1.0, 0.0, 0.0], [0.0, cos, -sin], [0.0, sin, cos]],
        1 => [[cos, 0.0, sin], [0.0, 1.0, 0.0], [-sin, 0.0, cos]],
        _ => [[cos, -sin, 0.0], [sin, cos, 0.0], [0.0, 0.0, 1.0]],
    }
}

/// Euler angles in degrees, applied in `order`, first axis first, so the
/// order `[0, 1, 2]` (XYZ) is `Rz * Ry * Rx`.
pub fn euler(order: [usize; 3], degrees: &Vec3) -> Mat3 {
    order.iter().fold(IDENTITY, |rotation, &axis| {
        mul(&axis_rotation(axis, degrees[axis]), &rotation)
    })
}

pub fn quat_from_mat(m: &Mat3) -> Quat {
    let trace = m[0][0] + m[1][1] + m[2][2];
    let q = if trace > 0.0 {
        let s = (trace + 1.0).sqrt() * 2.0;
        [
            0.25 * s,
            (m[2][1] - m[1][2]) / s,
            (m[0][2] - m[2][0]) / s,
            (m[1][0] - m[0][1]) / s,
        ]
    } else if m[0][0] > m[1][1] && m[0][0] > m[2][2] {
        let s = (1.0 + m[0][0] - m[1][1] - m[2][2]).sqrt() * 2.0;
        [
            (m[2][1] - m[1][2]) / s,
            0.25 * s,
            (m[0][1] + m[1][0]) / s,
            (m[0][2] + m[2][0]) / s,
        ]
    } else if m[1][1] > m[2][2] {
        let s = (1.0 + m[1][1] - m[0][0] - m[2][2]).sqrt() * 2.0;
        [
            (m[0][2] - m[2][0]) / s,
            (m[0][1] + m[1][0]) / s,
            0.25 * s,
            (m[1][2] + m[2][1]) / s,
        ]
    } else {
        let s = (1.0 + m[2][2] - m[0][0] - m[1][1]).sqrt() * 2.0;
        [
            (m[1][0] - m[0][1]) / s,
            (m[0][2] + m[2][0]) / s,
            (m[1][2] + m[2][1]) / s,
            0.25 * s,
        ]
    };
    normalize(&q)
}

fn normalize(q: &Quat) -> Quat {
    let len = q.iter().map(|x| x * x).sum::<f64>().sqrt();
    q.map(|x| x / len)
}

pub fn dot(a: &Quat, b: &Quat) -> f64 {
    (0..4).map(|i| a[i] * b[i]).sum()
}

/// `b`, or its negation, whichever is on `a`'s side (their dot product not
/// negative).
pub fn same_side(a: &Quat, b: &Quat) -> Quat {
    if dot(a, b) < 0.0 { b.map(|x| -x) } else { *b }
}

/// The rotation as its axis times its angle. The angle is `2 atan2(|xyz|, w)`,
/// so a quaternion with `w` below 0 gives an angle past 180 degrees.
pub fn rotation_vector(q: &Quat) -> Vec3 {
    let [w, x, y, z] = *q;
    let sin = (x * x + y * y + z * z).sqrt();
    if sin < 1e-12 {
        return [0.0; 3];
    }
    let scale = 2.0 * sin.atan2(w) / sin;
    [x * scale, y * scale, z * scale]
}

pub fn from_rotation_vector(v: &Vec3) -> Quat {
    let angle = length(v);
    if angle < 1e-12 {
        return [1.0, 0.0, 0.0, 0.0];
    }
    let (sin, cos) = (angle / 2.0).sin_cos();
    let scale = sin / angle;
    [cos, v[0] * scale, v[1] * scale, v[2] * scale]
}

/// Blends two quaternions straight, then normalises.
pub fn nlerp(a: &Quat, b: &Quat, alpha: f64) -> Quat {
    normalize(&[0, 1, 2, 3].map(|i| a[i] + (b[i] - a[i]) * alpha))
}

/// The angle in radians of the turn from one rotation to the other, NaN when
/// either holds one: `min` would drop it and measure no turn at all.
pub fn angle_between(a: &Quat, b: &Quat) -> f64 {
    let cosine = dot(a, b).abs();
    if cosine >= 1.0 {
        return 0.0;
    }
    2.0 * cosine.acos()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_mat_eq(a: &Mat3, b: &Mat3) {
        for row in 0..3 {
            for col in 0..3 {
                assert!((a[row][col] - b[row][col]).abs() < 1e-12, "{a:?} != {b:?}");
            }
        }
    }

    #[test]
    fn xyz_is_z_then_y_then_x() {
        let angles = [10.0, 20.0, 30.0];
        let expected = mul(
            &axis_rotation(2, 30.0),
            &mul(&axis_rotation(1, 20.0), &axis_rotation(0, 10.0)),
        );
        assert_mat_eq(&euler([0, 1, 2], &angles), &expected);
    }

    #[test]
    fn quaternion_round_trip_angle() {
        let a = quat_from_mat(&axis_rotation(1, 0.0));
        let b = quat_from_mat(&axis_rotation(1, 90.0));
        assert!((angle_between(&a, &b) - std::f64::consts::FRAC_PI_2).abs() < 1e-12);
    }

    #[test]
    fn a_nan_rotation_is_near_nothing() {
        let turn = quat_from_mat(&axis_rotation(1, 90.0));
        let nan = [f64::NAN; 4];
        assert!(angle_between(&turn, &nan).is_nan());
        assert!(angle_between(&nan, &turn).is_nan());
        assert_eq!(angle_between(&turn, &turn.map(|x| x * (1.0 + 1e-9))), 0.0);
    }

    #[test]
    fn rotation_vector_round_trip() {
        let q = quat_from_mat(&mul(&axis_rotation(0, 30.0), &axis_rotation(2, 70.0)));
        assert!(angle_between(&from_rotation_vector(&rotation_vector(&q)), &q) < 1e-7);

        // A negative w is the same turn the long way round.
        let negated = q.map(|x| -x);
        let short = length(&rotation_vector(&q));
        let long = length(&rotation_vector(&negated));
        assert!((short + long - 2.0 * std::f64::consts::PI).abs() < 1e-12);
    }

    #[test]
    fn halfway_about_one_axis() {
        let a = quat_from_mat(&axis_rotation(1, 0.0));
        let b = quat_from_mat(&axis_rotation(1, 90.0));
        let expected = quat_from_mat(&axis_rotation(1, 45.0));
        let vector = rotation_vector(&b).map(|x| x * 0.5);
        assert!(angle_between(&from_rotation_vector(&vector), &expected) < 1e-7);
        assert!(angle_between(&nlerp(&a, &b, 0.5), &expected) < 1e-7);
    }
}
