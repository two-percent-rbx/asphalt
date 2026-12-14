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

fn dot(a: &Quat, b: &Quat) -> f64 {
    (0..4).map(|i| a[i] * b[i]).sum()
}

/// Blends two rotations along the shorter arc.
pub fn slerp(a: &Quat, b: &Quat, alpha: f64) -> Quat {
    let mut cos = dot(a, b);
    let mut b = *b;
    if cos < 0.0 {
        cos = -cos;
        b = b.map(|x| -x);
    }

    if cos > 0.9995 {
        return normalize(&[0, 1, 2, 3].map(|i| a[i] + (b[i] - a[i]) * alpha));
    }

    let angle = cos.acos();
    let sin = angle.sin();
    let weight_a = ((1.0 - alpha) * angle).sin() / sin;
    let weight_b = (alpha * angle).sin() / sin;
    [0, 1, 2, 3].map(|i| a[i] * weight_a + b[i] * weight_b)
}

/// The angle in radians of the turn from one rotation to the other.
pub fn angle_between(a: &Quat, b: &Quat) -> f64 {
    2.0 * dot(a, b).abs().min(1.0).acos()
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

        let half = slerp(&a, &b, 0.5);
        let expected = quat_from_mat(&axis_rotation(1, 45.0));
        assert!(angle_between(&half, &expected) < 1e-7);
    }
}
