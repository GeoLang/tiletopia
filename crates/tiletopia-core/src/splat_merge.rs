use crate::splat_record::{GaussianSplat, MAXIMUM_HIGHER_DEGREE_COEFFICIENTS, PackedSplat};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::ops::Range;

type Matrix3 = [[f64; 3]; 3];

// a colour variance of this much doubles the error of merging a group
const COLOR_VARIANCE_EQUAL_TO_POSITION: f64 = 0.01;
const JACOBI_SWEEPS: usize = 16;

struct Member {
    position: [f64; 3],
    color: [f32; 3],
    weight: f64,
    splat: u32,
}

struct Group {
    merge_error: f64,
    members: Range<usize>,
    widest_axis: usize,
    center: f64,
}

impl PartialEq for Group {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Group {}

impl PartialOrd for Group {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Group {
    fn cmp(&self, other: &Self) -> Ordering {
        self.merge_error
            .total_cmp(&other.merge_error)
            .then_with(|| other.members.start.cmp(&self.members.start))
    }
}

// projected area of the ellipsoid over all directions, up to a constant
fn projected_area(linear_scale: [f64; 3]) -> f64 {
    let [a, b, c] = linear_scale;
    a * b + b * c + c * a
}

fn measure(members: &[Member], range: Range<usize>) -> Group {
    let group = &members[range.clone()];
    let mut weight = 0.0;
    let mut position_sum = [0.0; 3];
    let mut color_sum = [0.0; 3];
    for member in group {
        weight += member.weight;
        for axis in 0..3 {
            position_sum[axis] += member.weight * member.position[axis];
            color_sum[axis] += member.weight * f64::from(member.color[axis]);
        }
    }
    let center = position_sum.map(|sum| sum / weight);
    let mean_color = color_sum.map(|sum| sum / weight);
    let mut spread = [0.0; 3];
    let mut color_spread = 0.0;
    for member in group {
        for axis in 0..3 {
            spread[axis] += member.weight * (member.position[axis] - center[axis]).powi(2);
            color_spread +=
                member.weight * (f64::from(member.color[axis]) - mean_color[axis]).powi(2);
        }
    }
    let widest_axis = (0..3)
        .max_by(|&a, &b| spread[a].total_cmp(&spread[b]))
        .expect("three axes");
    let color_variance = color_spread / weight;
    // the weighted mean of one position can differ from it in the last bit
    let merge_error = if group.len() == 1 {
        0.0
    } else {
        spread.iter().sum::<f64>() * (1.0 + color_variance / COLOR_VARIANCE_EQUAL_TO_POSITION)
    };
    Group {
        merge_error,
        members: range,
        widest_axis,
        center: center[widest_axis],
    }
}

pub(crate) fn merge_splats(splats: &[PackedSplat], most_splats: usize) -> Vec<PackedSplat> {
    let mut members: Vec<Member> = splats
        .iter()
        .enumerate()
        .filter(|(_, splat)| splat.alpha() > 0)
        .map(|(index, splat)| Member {
            position: splat.position.map(f64::from),
            color: splat.display_color(),
            weight: f64::from(splat.opacity()) * projected_area(splat.linear_scale()),
            splat: index as u32,
        })
        .collect();
    if members.is_empty() {
        // cesiumjs loads no tile without splats
        return splats[..1].to_vec();
    }

    let mut groups = BinaryHeap::with_capacity(most_splats);
    groups.push(measure(&members, 0..members.len()));
    while groups.len() < most_splats {
        let group = groups.pop().expect("the members are in groups");
        if group.merge_error == 0.0 {
            groups.push(group);
            break;
        }
        let range = group.members;
        let slice = &mut members[range.clone()];
        let mut low_count = 0;
        for member in 0..slice.len() {
            if slice[member].position[group.widest_axis] < group.center {
                slice.swap(low_count, member);
                low_count += 1;
            }
        }
        // the weighted mean of nearly equal positions can round onto the lowest one
        let middle = range.start + low_count.clamp(1, slice.len() - 1);
        groups.push(measure(&members, range.start..middle));
        groups.push(measure(&members, middle..range.end));
    }

    let mut groups = groups.into_vec();
    groups.sort_unstable_by_key(|group| group.members.start);
    groups
        .into_iter()
        .map(|group| match &members[group.members] {
            [single] => splats[single.splat as usize],
            group => merged_splat(splats, group),
        })
        .collect()
}

fn merged_splat(splats: &[PackedSplat], group: &[Member]) -> PackedSplat {
    let weight: f64 = group.iter().map(|member| member.weight).sum();
    let center = [0, 1, 2].map(|axis| {
        group
            .iter()
            .map(|member| member.weight * member.position[axis])
            .sum::<f64>()
            / weight
    });
    let mut covariance = [[0.0; 3]; 3];
    let mut color_dc = [0.0f64; 3];
    let mut higher_degree = [0.0f64; MAXIMUM_HIGHER_DEGREE_COEFFICIENTS];
    for member in group {
        let splat = &splats[member.splat as usize];
        let share = member.weight / weight;
        let axes = rotation_matrix(splat.rotation_xyzw());
        let variance = splat.linear_scale().map(|scale| scale * scale);
        let offset = [0, 1, 2].map(|axis| member.position[axis] - center[axis]);
        for row in 0..3 {
            for column in 0..3 {
                let own: f64 = (0..3)
                    .map(|axis| axes[row][axis] * axes[column][axis] * variance[axis])
                    .sum();
                covariance[row][column] += share * (own + offset[row] * offset[column]);
            }
        }
        for (sum, dc) in color_dc.iter_mut().zip(splat.color_dc()) {
            *sum += share * f64::from(dc);
        }
        for (sum, coefficient) in higher_degree
            .iter_mut()
            .zip(splat.higher_degree_coefficients())
        {
            *sum += share * f64::from(coefficient);
        }
    }

    let (variance, axes) = principal_axes(covariance);
    let linear_scale = variance.map(|variance| variance.max(f64::MIN_POSITIVE).sqrt());
    let merged = GaussianSplat {
        position: center.map(|coordinate| coordinate as f32),
        log_scale: linear_scale.map(|scale| scale.ln() as f32),
        rotation_xyzw: quaternion(axes),
        opacity: (weight / projected_area(linear_scale)).min(1.0) as f32,
        color_dc: color_dc.map(|dc| dc as f32),
        higher_degree_coefficients: higher_degree.map(|coefficient| coefficient as f32),
    };
    PackedSplat::pack(&merged).expect("principal axes make a unit quaternion")
}

fn rotation_matrix([x, y, z, w]: [f64; 4]) -> Matrix3 {
    [
        [
            1.0 - 2.0 * (y * y + z * z),
            2.0 * (x * y - w * z),
            2.0 * (x * z + w * y),
        ],
        [
            2.0 * (x * y + w * z),
            1.0 - 2.0 * (x * x + z * z),
            2.0 * (y * z - w * x),
        ],
        [
            2.0 * (x * z - w * y),
            2.0 * (y * z + w * x),
            1.0 - 2.0 * (x * x + y * y),
        ],
    ]
}

// jacobi rotations, the returned matrix has the axes as columns and no reflection
fn principal_axes(mut matrix: Matrix3) -> ([f64; 3], Matrix3) {
    let mut axes = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..JACOBI_SWEEPS {
        for (p, q) in [(0, 1), (0, 2), (1, 2)] {
            let off_diagonal = matrix[p][q];
            if off_diagonal == 0.0 {
                continue;
            }
            let tau = (matrix[q][q] - matrix[p][p]) / (2.0 * off_diagonal);
            let tangent = tau.signum() / (tau.abs() + (1.0 + tau * tau).sqrt());
            let cosine = 1.0 / (1.0 + tangent * tangent).sqrt();
            let sine = tangent * cosine;
            for row in &mut matrix {
                (row[p], row[q]) = (
                    cosine * row[p] - sine * row[q],
                    sine * row[p] + cosine * row[q],
                );
            }
            let (upper_rows, lower_rows) = matrix.split_at_mut(q);
            for (upper, lower) in upper_rows[p].iter_mut().zip(&mut lower_rows[0]) {
                (*upper, *lower) = (
                    cosine * *upper - sine * *lower,
                    sine * *upper + cosine * *lower,
                );
            }
            for row in &mut axes {
                (row[p], row[q]) = (
                    cosine * row[p] - sine * row[q],
                    sine * row[p] + cosine * row[q],
                );
            }
        }
    }
    ([matrix[0][0], matrix[1][1], matrix[2][2]], axes)
}

fn quaternion(axes: Matrix3) -> [f32; 4] {
    let [[xx, xy, xz], [yx, yy, yz], [zx, zy, zz]] = axes;
    let squares = [
        1.0 + xx - yy - zz,
        1.0 - xx + yy - zz,
        1.0 - xx - yy + zz,
        1.0 + xx + yy + zz,
    ];
    let largest = (0..4)
        .max_by(|&a, &b| squares[a].total_cmp(&squares[b]))
        .expect("four components");
    // each row is the quaternion times four times its largest component
    let scaled = match largest {
        0 => [squares[0], xy + yx, xz + zx, zy - yz],
        1 => [xy + yx, squares[1], yz + zy, xz - zx],
        2 => [xz + zx, yz + zy, squares[2], yx - xy],
        _ => [zy - yz, xz - zx, yx - xy, squares[3]],
    };
    scaled.map(|component| component as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG_SCALE_STEP: f64 = 1.0 / 16.0;

    fn packed(position: [f32; 3], log_scale: [f32; 3], opacity: f32) -> PackedSplat {
        PackedSplat::pack(&GaussianSplat {
            position,
            log_scale,
            rotation_xyzw: [0.3, -0.2, 0.5, 0.8],
            opacity,
            color_dc: [0.4, -0.4, 0.0],
            higher_degree_coefficients: [0.25; MAXIMUM_HIGHER_DEGREE_COEFFICIENTS],
        })
        .unwrap()
    }

    fn covariance(splat: &PackedSplat) -> Matrix3 {
        let axes = rotation_matrix(splat.rotation_xyzw());
        let variance = splat.linear_scale().map(|scale| scale * scale);
        std::array::from_fn(|row| {
            std::array::from_fn(|column| {
                (0..3)
                    .map(|axis| axes[row][axis] * axes[column][axis] * variance[axis])
                    .sum()
            })
        })
    }

    #[test]
    fn two_equal_splats_merge_to_their_mean_and_joint_covariance() {
        let splats = [
            packed([-0.5, 0.0, 2.0], [-1.0, -2.0, -4.0], 0.6),
            packed([0.5, 1.0, 2.0], [-1.0, -2.0, -4.0], 0.6),
        ];

        let merged = merge_splats(&splats, 1);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].position, [0.0, 0.5, 2.0]);
        let own = covariance(&splats[0]);
        let half_offset = [0.5, 0.5, 0.0];
        for (row, values) in covariance(&merged[0]).iter().enumerate() {
            for (column, value) in values.iter().enumerate() {
                let expected = own[row][column] + half_offset[row] * half_offset[column];
                // a scale is off by half a step at most, so a variance is off by one
                assert!(
                    (value - expected).abs() < 0.6 * LOG_SCALE_STEP,
                    "{value} {expected}"
                );
            }
        }
        assert_eq!(merged[0].color_dc(), splats[0].color_dc());
        assert!(
            merged[0]
                .higher_degree_coefficients()
                .all(|coefficient| coefficient == 0.25)
        );
    }

    #[test]
    fn splats_on_top_of_each_other_add_their_opacity_up_to_opaque() {
        let merged_opacity = |opacity: f32| {
            let layers = [packed([1.0; 3], [-1.0, -1.0, -6.0], opacity); 4];
            f64::from(merge_splats(&layers, 1)[0].opacity())
        };

        assert!((merged_opacity(0.2) - 0.8).abs() < 0.05);
        assert_eq!(merged_opacity(0.6), 1.0);
    }

    #[test]
    fn distant_splats_keep_their_total_opacity_times_area() {
        let splats = [
            packed([-10.0, 0.0, 0.0], [-1.0; 3], 0.8),
            packed([10.0, 0.0, 0.0], [-1.0; 3], 0.8),
        ];

        let merged = merge_splats(&splats, 1);

        let coverage =
            |splat: &PackedSplat| f64::from(splat.opacity()) * projected_area(splat.linear_scale());
        let ratio = coverage(&merged[0]) / (2.0 * coverage(&splats[0]));
        assert!((ratio - 1.0).abs() < 0.1, "{ratio}");
    }

    #[test]
    fn splats_that_fit_are_unchanged_and_the_rest_merge_nearest_first() {
        let far = packed([100.0, 0.0, 0.0], [-3.0; 3], 0.9);
        let splats = [
            packed([0.0, 0.0, 0.0], [-3.0; 3], 0.9),
            far,
            packed([0.1, 0.0, 0.0], [-3.0; 3], 0.9),
        ];

        assert_eq!(merge_splats(&splats, 3).len(), 3);
        let merged = merge_splats(&splats, 2);

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[1], far);
        assert!((merged[0].position[0] - 0.05).abs() < 1e-6);
    }

    #[test]
    fn transparent_splats_are_left_out_of_a_merge_that_has_room() {
        let splats: Vec<PackedSplat> = (0..200u8)
            .map(|splat| {
                let step = f32::from(splat);
                let opacity = if splat % 2 == 0 { 0.7 } else { 0.0 };
                packed(
                    [0.1 * step, 0.7 * step, 0.3],
                    [-3.0 - 0.01 * step; 3],
                    opacity,
                )
            })
            .collect();

        assert_eq!(merge_splats(&splats, 150).len(), 100);
    }
}
