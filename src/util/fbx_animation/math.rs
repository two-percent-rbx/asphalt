//! The little linear algebra the conversion needs, in f64.

use std::f64::consts::PI;

pub type Vec3 = [f64; 3];
/// A 3x3 matrix by rows, for column vectors.
pub type Mat3 = [[f64; 3]; 3];
/// A unit quaternion, `[w, x, y, z]`.
pub type Quat = [f64; 4];

pub const IDENTITY: Mat3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
/// The quaternion of no rotation.
pub const NO_TURN: Quat = [1.0, 0.0, 0.0, 0.0];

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

/// The rotation vector, the axis times the angle, that Roblox's normal path
/// reads a key's matrix as. `m` holds the CFrame's float32 entries. The read
/// is G3D's `Matrix3::toAxisAngle` in single precision: the angle is from the
/// trace alone, so it's coarse where the cosine is flat (near no turn and near
/// half a turn), and the axis is from the differences across the diagonal.
/// At half a turn the axis is from the diagonal instead and isn't made unit.
pub fn axis_angle(m: &Mat3) -> Vec3 {
    let cosine = trace_cosine(m);
    if cosine >= 1.0 {
        return [0.0; 3];
    }
    if cosine > -1.0 {
        let axis = [m[2][1] - m[1][2], m[0][2] - m[2][0], m[1][0] - m[0][1]];
        let length = length(&axis);
        if length == 0.0 {
            return [0.0; 3];
        }
        let angle = f64::from(cosine).acos();
        return axis.map(|value| value / length * angle);
    }
    let half = |larger: f64, others: f64| 0.5 * (larger - others + 1.0).max(0.0).sqrt();
    let axis = if m[0][0] >= m[1][1] && m[0][0] >= m[2][2] {
        let x = half(m[0][0], m[1][1] + m[2][2]);
        [x, 0.5 * m[0][1] / x, 0.5 * m[0][2] / x]
    } else if m[1][1] >= m[2][2] {
        let y = half(m[1][1], m[0][0] + m[2][2]);
        [0.5 * m[0][1] / y, y, 0.5 * m[1][2] / y]
    } else {
        let z = half(m[2][2], m[0][0] + m[1][1]);
        [0.5 * m[0][2] / z, 0.5 * m[1][2] / z, z]
    };
    axis.map(|value| value * PI)
}

/// The cosine of the angle `axis_angle` reads from a matrix of float32
/// entries: half of its trace less one, worked out in single precision.
pub fn trace_cosine(m: &Mat3) -> f32 {
    let diagonal = [0, 1, 2].map(|index| m[index][index] as f32);
    0.5 * ((diagonal[0] + diagonal[1]) + diagonal[2] - 1.0)
}

/// A rotation vector, and the same rotation turned the other way round its
/// axis: its angle less a whole turn.
pub fn both_ways(vector: &Vec3) -> [Vec3; 2] {
    let angle = length(vector);
    if angle == 0.0 {
        return [*vector; 2];
    }
    [
        *vector,
        vector.map(|value| value / angle * (angle - 2.0 * PI)),
    ]
}

/// The rotation vectors Roblox's normal path lerps between two keys, each
/// given both ways. The key that turns further goes the other way when that
/// brings the two nearer, so a turn past half a turn keeps going.
pub fn nearer_ways(from: &[Vec3; 2], to: &[Vec3; 2]) -> (Vec3, Vec3) {
    let apart = |a: &Vec3, b: &Vec3| length(&sub(a, b));
    let squared = |v: &Vec3| v.iter().map(|x| x * x).sum::<f64>();
    let [from, from_other] = *from;
    let [to, to_other] = *to;
    if squared(&from) >= squared(&to) {
        if apart(&from_other, &to) < apart(&from, &to) {
            return (from_other, to);
        }
    } else if apart(&from, &to_other) < apart(&from, &to) {
        return (from, to_other);
    }
    (from, to)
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
        return NO_TURN;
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
    use std::f64::consts::FRAC_PI_2;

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
        assert!((angle_between(&a, &b) - FRAC_PI_2).abs() < 1e-12);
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
        assert!((short + long - 2.0 * PI).abs() < 1e-12);
    }

    /// Matrices of float32 entries beside the rotation vector Roblox reads
    /// each as, worked out by omni-forge's `keyframe_sequence.py`, which
    /// plays a sequence as measured in Studio.
    #[rustfmt::skip]
    const READS: [([[f32; 3]; 3], Vec3); 10] = [
        // Entries at four places, as old clips hold them: the trace is 3, so
        // it reads as no turn, where its quaternion turns 0.58 degrees.
        (
            [[1.0, -7.7e-3, 3.8e-3], [7.7e-3, 1.0, -5.2e-3], [-3.8e-3, 5.2e-3, 1.0]],
            [0.0, 0.0, 0.0],
        ),
        // 0.03 degrees reads as 0.028, the smallest turn there is.
        (
            [[0.99999994, -0.00025127476, 0.0003351427], [0.00025138003, 0.99999994, -0.00031411715], [-0.00033506373, 0.00031420137, 0.9999999]],
            [0.00029296875855565585, 0.00031250000460257717, 0.00023437499327415743],
        ),
        // 0.1 degrees reads as 0.1009.
        (
            [[0.99999905, -0.00083717273, 0.0011174488], [0.0008383425, 0.9999991, -0.0010467292], [-0.0011165715, 0.0010476649, 0.9999988]],
            [0.0010563140054382118, 0.0011267349078197344, 0.0008450511808648009],
        ),
        // 0.5 degrees reads as 0.50046, by the trace summed in single
        // precision: summed in double it would read 0.50007.
        (
            [[0.9999756, -0.0041741156, 0.005595949], [0.0042033587, 0.9999775, -0.005224224], [-0.0055740164, 0.0052476185, 0.9999707]],
            [0.005240801004785386, 0.0055901876452186935, 0.004192640850437836],
        ),
        // 100 degrees.
        (
            [[0.24886517, -0.022026822, 0.96828765], [0.9233886, 0.30707812, -0.23033993], [-0.29226628, 0.95142937, 0.09676036]],
            [1.047197552173859, 1.1170107311216628, 0.8377580285347677],
        ),
        // 179.9 degrees reads as 179.8991.
        (
            [[-0.27999902, 0.76716167, 0.57711655], [0.76883715, -0.1807991, 0.61335236], [0.57488257, 0.61544675, -0.5391988]],
            [1.8839164348555706, 2.0094822692921275, 1.5071117019690956],
        ),
        // 179.995 degrees reads as 179.9929.
        (
            [[-0.28, 0.7679581, 0.5760558], [0.7680419, -0.18079999, 0.61434764], [0.5759441, 0.61445236, -0.5392]],
            [1.884852754920007, 2.0106193094741616, 1.5078359464665962],
        ),
        // Half a turn, with each entry of the diagonal the largest in turn:
        // the axis is from that entry, and isn't unit.
        (
            [[-0.28, 0.768, 0.576], [0.768, -0.1808, 0.6144], [0.576, 0.6144, -0.5392]],
            [1.8849556066321933, 2.0106193003309234, 1.5079645438224778],
        ),
        (
            [[-0.5392, -0.6144, 0.576], [-0.6144, -0.1808, -0.768], [0.576, -0.768, -0.28]],
            [-1.5079645438224778, 2.0106193003309234, -1.8849556066321933],
        ),
        (
            [[-0.5392, -0.576, -0.6144], [-0.576, -0.28, 0.768], [-0.6144, 0.768, -0.1808]],
            [-1.5079645438224778, 1.8849556066321933, 2.0106193003309234],
        ),
    ];

    #[test]
    fn a_key_is_read_from_its_trace_in_float32() {
        for (rows, expected) in READS {
            let read = axis_angle(&rows.map(|row| row.map(f64::from)));
            assert!(
                length(&sub(&read, &expected)) < 1e-12,
                "{read:?} != {expected:?}"
            );
        }
        // The first turns 0.58 degrees by its quaternion.
        let four_places = READS[0].0.map(|row| row.map(f64::from));
        let turned = angle_between(&quat_from_mat(&four_places), &[1.0, 0.0, 0.0, 0.0]);
        assert!(turned.to_degrees() > 0.5);
    }

    #[test]
    fn the_other_way_is_a_whole_turn_less() {
        let [way, other] = both_ways(&[0.0, 2.0, 0.0]);
        assert_eq!(way, [0.0, 2.0, 0.0]);
        assert!(length(&sub(&other, &[0.0, 2.0 - 2.0 * PI, 0.0])) < 1e-12);
        assert!(angle_between(&from_rotation_vector(&way), &from_rotation_vector(&other)) < 1e-7);
        assert_eq!(both_ways(&[0.0; 3]), [[0.0; 3]; 2]);
    }

    /// Two keys' rotation vectors, how far between them, and the quaternion
    /// Roblox blends there, worked out by `keyframe_sequence.py`.
    #[rustfmt::skip]
    const BLENDS: [(Vec3, Vec3, f64, Quat); 11] = [
        // A roll from 140 degrees to 215, which a matrix holds as 145 the
        // other way, keeps going: the second key goes the other way.
        ([2.443460952792061, 0.0, 0.0], [-2.530727415391778, 0.0, 0.0], 0.5, [0.02181488503456116, 0.9997620270799091, 0.0, 0.0]),
        // From 170 degrees to 230: the first key goes the other way.
        ([2.9670597283903604, 0.0, 0.0], [-2.2689280275926285, 0.0, 0.0], 0.25, [0.04361938736533601, -0.9990482215818578, 0.0, 0.0]),
        // 170 degrees about each of two axes 100 degrees apart: the second
        // goes the other way.
        ([2.9670597283903604, 0.0, 0.0], [-0.5152245148639234, 2.9219834241691234, 0.0], 0.5, [0.3580604493953391, 0.6865310248087197, -0.6328253049253773, 0.0]),
        ([2.9670597283903604, 0.0, 0.0], [-0.5152245148639234, 2.9219834241691234, 0.0], 0.25, [0.31248347693750095, 0.898095697883245, -0.309480522948792, 0.0]),
        // 130 and 125 degrees about those axes, either first: neither goes
        // the other way.
        ([2.2689280275926285, 0.0, 0.0], [-0.37884155504700245, 2.148517223653767, 0.0], 0.5, [0.7548367050624675, 0.4332356312740044, 0.4924717621194665, 0.0]),
        ([2.181661564992912, 0.0, 0.0], [-0.39399521724888253, 2.2344579125999178, 0.0], 0.5, [0.7548367050624675, 0.40975943160372147, 0.5121706326042451, 0.0]),
        // Under a third of a turn.
        ([1.9198621771937625, 0.0, 0.0], [-0.34853423064324224, 1.9766358457614657, 0.0], 0.5, [0.8072747931477758, 0.36725571324671663, 0.46198555111157014, 0.0]),
        // 179 degrees to 181 passes half a turn.
        ([0.0, 0.0, 3.12413936106985], [0.0, 0.0, -3.12413936106985], 0.5, [0.0, 0.0, 0.0, -1.0]),
        // Half a turn, read either way round its axis, to a quarter turn
        // about another: it stays as it was read.
        ([0.0, PI, 0.0], [FRAC_PI_2, 0.0, 0.0], 0.5, [0.6386129801373381, 0.34414341824306555, 0.6882868364861311, 0.0]),
        ([0.0, -PI, 0.0], [FRAC_PI_2, 0.0, 0.0], 0.5, [0.6386129801373381, 0.34414341824306555, -0.6882868364861311, 0.0]),
        // Rest to 170 degrees.
        ([0.0, 0.0, 0.0], [1.7802358370342162, 1.8989182261698307, 1.424188669627373], 0.75, [0.44228869021900125, 0.538123644919613, 0.5739985545809206, 0.4304989159356903]),
    ];

    #[test]
    fn the_key_that_turns_further_goes_the_other_way_when_nearer() {
        for (from, to, alpha, expected) in BLENDS {
            let (from, to) = nearer_ways(&both_ways(&from), &both_ways(&to));
            let blended = from_rotation_vector(&lerp(&from, &to, alpha));
            assert!(
                angle_between(&blended, &expected) < 1e-7,
                "{blended:?} != {expected:?}"
            );
        }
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
