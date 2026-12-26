use std::collections::BTreeMap;

use parry3d_f64::bounding_volume::{Aabb, BoundingVolume};
use parry3d_f64::math::{Pose, Real, Vector};
use parry3d_f64::partitioning::{Bvh, BvhBuildStrategy, BvhNode};
use parry3d_f64::query::closest_points::closest_points_segment_segment_with_locations;
use parry3d_f64::query::{PointQuery, Ray, RayCast};
use parry3d_f64::shape::{Segment, Triangle};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

// an axis-aligned ray runs along the walls and floors of most buildings and meets them edge on
const INSIDE_TEST_DIRECTIONS: [[f64; 3]; 3] = [
    [0.5377, 0.3189, 0.7805],
    [-0.4336, 0.8426, 0.3192],
    [0.2588, -0.6137, 0.7460],
];
const TOUCHING_WITHIN_METRES: f64 = 1e-3;
const INSIDE_VOTES: usize = 4;
// the shapes of the duplex and clinic models leave either under 4e-6 of their area or over 5e-3
const CLOSED_SURFACE_AREA_ERROR: f64 = 1e-4;
const JOINED_VERTICES_PER_METRE: f64 = 1e5;
const LEAST_FOLD_DEGREES: f64 = 45.0;

pub struct ElementShape {
    triangles: Vec<Triangle>,
    edges: Vec<Segment>,
    rims_and_folds: Vec<Segment>,
    tree: Bvh,
    bounds: Aabb,
    is_closed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClashKind {
    Overlap,
    Clearance,
}

#[derive(Debug, Clone, Copy)]
pub struct Clearance {
    pub metres: f64,
    pub includes_touching: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ClashLimits {
    pub overlap_tolerance_metres: f64,
    pub clearance: Option<Clearance>,
}

#[derive(Debug, Clone, Copy)]
pub struct Clash {
    pub kind: ClashKind,
    pub metres: f64,
    pub point: [f64; 3],
}

#[derive(Debug, Clone, Copy)]
pub struct ClashingPair {
    pub first: usize,
    pub second: usize,
    pub clash: Clash,
}

#[derive(Clone, Copy)]
struct Reach {
    metres: Real,
    point: Vector,
}

fn vector([x, y, z]: [f64; 3]) -> Vector {
    Vector::new(x, y, z)
}

fn bounds_of(points: &[Vector]) -> Aabb {
    Aabb::from_points(points.iter().copied())
}

fn distance_between(first: &Aabb, second: &Aabb) -> Real {
    let gap = (first.mins - second.maxs)
        .max(second.mins - first.maxs)
        .max(Vector::ZERO);
    gap.length()
}

fn crossing(edge: &Segment, triangle: &Triangle) -> Option<Real> {
    let ray = Ray::new(edge.a, edge.b - edge.a);
    triangle.cast_local_ray(&ray, 1.0, false)
}

fn closest_points_of_triangles(first: &Triangle, second: &Triangle) -> [Vector; 2] {
    let first_edges = first.edges();
    let second_edges = second.edges();
    for (edges, triangle) in [(&first_edges, second), (&second_edges, first)] {
        for edge in edges {
            if let Some(along) = crossing(edge, triangle) {
                let shared = edge.a + (edge.b - edge.a) * along;
                return [shared, shared];
            }
        }
    }

    let from_first = first
        .vertices()
        .map(|vertex| [vertex, second.project_local_point(vertex, false).point]);
    let from_second = second
        .vertices()
        .map(|vertex| [first.project_local_point(vertex, false).point, vertex]);
    let between_edges = first_edges.iter().flat_map(|first_edge| {
        second_edges.iter().map(move |second_edge| {
            let (on_first, on_second) = closest_points_segment_segment_with_locations(
                &Pose::IDENTITY,
                first_edge,
                second_edge,
            );
            [
                first_edge.point_at(&on_first),
                second_edge.point_at(&on_second),
            ]
        })
    });
    from_first
        .into_iter()
        .chain(from_second)
        .chain(between_edges)
        .min_by(|one, other| {
            let length = |[start, end]: &[Vector; 2]| start.distance_squared(*end);
            length(one).total_cmp(&length(other))
        })
        .expect("two triangles have fifteen candidate pairs")
}

impl ElementShape {
    pub fn new(triangles: impl IntoIterator<Item = [[f64; 3]; 3]>) -> Option<Self> {
        let triangles: Vec<Triangle> = triangles
            .into_iter()
            .map(|[a, b, c]| Triangle::new(vector(a), vector(b), vector(c)))
            .filter(|triangle| triangle.area() > 0.0)
            .collect();
        if triangles.is_empty() {
            return None;
        }

        let mut normals_at_edge: BTreeMap<[[i64; 3]; 2], (Segment, Vec<Vector>)> = BTreeMap::new();
        for triangle in &triangles {
            let Some(normal) = triangle.normal() else {
                continue;
            };
            for edge in triangle.edges() {
                let mut ends = [edge.a, edge.b].map(|end| {
                    end.to_array()
                        .map(|value| (value * JOINED_VERTICES_PER_METRE).round() as i64)
                });
                ends.sort_unstable();
                let (_, normals) = normals_at_edge
                    .entry(ends)
                    .or_insert_with(|| (edge, Vec::new()));
                normals.push(normal);
            }
        }
        let least_fold_cosine = LEAST_FOLD_DEGREES.to_radians().cos();
        let is_smooth = |normals: &[Vector]| matches!(normals, [one, other] if one.dot(*other).abs() > least_fold_cosine);
        let rims_and_folds = normals_at_edge
            .values()
            .filter(|(_, normals)| !is_smooth(normals))
            .map(|(edge, _)| *edge)
            .collect();
        let edges = normals_at_edge.values().map(|(edge, _)| *edge).collect();

        let boxes: Vec<Aabb> = triangles
            .iter()
            .map(|triangle| bounds_of(triangle.vertices()))
            .collect();
        let tree = Bvh::from_leaves(BvhBuildStrategy::Binned, &boxes);
        let twice_area: Real = triangles
            .iter()
            .map(|triangle| triangle.scaled_normal().length())
            .sum();
        let normal_sum: Vector = triangles.iter().map(Triangle::scaled_normal).sum();
        Some(ElementShape {
            bounds: tree.root_aabb(),
            is_closed: normal_sum.length() <= CLOSED_SURFACE_AREA_ERROR * twice_area,
            triangles,
            edges,
            rims_and_folds,
            tree,
        })
    }

    fn nearest_on_surface(&self, point: Vector) -> Vector {
        let (_, (_, nearest)) = self
            .tree
            .project_point(point, Real::MAX, |leaf, _| {
                Some(self.triangles[leaf as usize].project_local_point(point, false))
            })
            .expect("a shape has at least one triangle");
        nearest.point
    }

    fn has_inside(&self, point: Vector) -> bool {
        let votes = INSIDE_TEST_DIRECTIONS
            .iter()
            .flat_map(|direction| [vector(*direction), -vector(*direction)])
            .filter(|direction| self.surrounds_along(&Ray::new(point, *direction)))
            .count();
        votes >= INSIDE_VOTES
    }

    fn surrounds_along(&self, ray: &Ray) -> bool {
        let crossed: Vec<Real> = self
            .tree
            .leaves(|node: &BvhNode| node.cast_ray(ray, Real::MAX) < Real::MAX)
            .map(|leaf| &self.triangles[leaf as usize])
            .filter(|triangle| triangle.cast_local_ray(ray, Real::MAX, false).is_some())
            .map(|triangle| triangle.scaled_normal().dot(ray.dir).signum())
            .collect();
        if self.is_closed {
            crossed.iter().sum::<Real>() != 0.0
        } else {
            crossed.len() % 2 == 1
        }
    }

    fn distance_to_rim_or_fold(&self, point: Vector) -> Real {
        self.rims_and_folds
            .iter()
            .map(|edge| edge.distance_to_local_point(point, false))
            .fold(Real::MAX, Real::min)
    }

    fn deepest_edge_inside(&self, other: &ElementShape, more_than_metres: Real) -> Option<Reach> {
        let mut deepest = None;
        let mut limit = more_than_metres;
        for edge in &self.edges {
            let edge_bounds = bounds_of(&[edge.a, edge.b]);
            if !edge_bounds.intersects(&other.bounds) {
                continue;
            }
            let span = edge.b - edge.a;
            let mut cuts = vec![0.0, 1.0];
            for leaf in other.tree.intersect_aabb(&edge_bounds) {
                let triangle = &other.triangles[leaf as usize];
                let Some(along) = crossing(edge, triangle) else {
                    continue;
                };
                cuts.push(along);
                if !other.is_closed
                    && let Some(normal) = triangle.normal()
                {
                    let point = edge.a + span * along;
                    let passed = |end: Vector| (end - triangle.a).dot(normal).abs();
                    let past_surface = passed(edge.a).min(passed(edge.b));
                    if past_surface <= limit {
                        continue;
                    }
                    let metres = past_surface.min(other.distance_to_rim_or_fold(point));
                    if metres > limit {
                        limit = metres;
                        deepest = Some(Reach { metres, point });
                    }
                }
            }
            cuts.sort_by(Real::total_cmp);
            let ends = [(0.0, 0.0), (1.0, 0.0)];
            let middles = cuts
                .windows(2)
                .map(|piece| ((piece[0] + piece[1]) / 2.0, piece[1] - piece[0]));
            for (along, piece_length) in ends.into_iter().chain(middles) {
                let point = edge.a + span * along;
                if !other.bounds.contains_local_point(point) {
                    continue;
                }
                let to_surface = other.nearest_on_surface(point) - point;
                let distance = to_surface.length();
                if distance == 0.0 {
                    continue;
                }
                let thickness = (span * piece_length).dot(to_surface / distance).abs();
                let metres = distance.max(thickness.min(2.0 * distance));
                if metres > limit && other.has_inside(point) {
                    limit = metres;
                    deepest = Some(Reach { metres, point });
                }
            }
        }
        deepest
    }

    fn overlap_with(&self, other: &ElementShape, more_than_metres: Real) -> Option<Reach> {
        let in_other = self.deepest_edge_inside(other, more_than_metres);
        let limit = in_other.map_or(more_than_metres, |reach| reach.metres);
        other
            .deepest_edge_inside(self, limit)
            .or(in_other)
            .or_else(|| self.core_shared_with(other, more_than_metres))
            .or_else(|| other.core_shared_with(self, more_than_metres))
    }

    fn core_shared_with(&self, other: &ElementShape, more_than_metres: Real) -> Option<Reach> {
        // every edge of an element lies on the surface of its duplicate, so no edge is inside
        let largest = self
            .triangles
            .iter()
            .max_by(|one, another| one.area().total_cmp(&another.area()))?;
        let start = largest.center();
        let inwards = Ray::new(start, -largest.normal()?);
        let thickness = self
            .tree
            .leaves(|node: &BvhNode| node.cast_ray(&inwards, Real::MAX) < Real::MAX)
            .filter_map(|leaf| {
                self.triangles[leaf as usize].cast_local_ray(&inwards, Real::MAX, false)
            })
            .filter(|distance| *distance > more_than_metres)
            .min_by(Real::total_cmp)?;
        let point = inwards.point_at(thickness / 2.0);
        if !other.bounds.contains_local_point(point) {
            return None;
        }
        let to_surface = |shape: &ElementShape| shape.nearest_on_surface(point).distance(point);
        let metres = 2.0 * to_surface(self).min(to_surface(other));
        (metres > more_than_metres && self.has_inside(point) && other.has_inside(point))
            .then_some(Reach { metres, point })
    }

    fn gap_to(&self, other: &ElementShape, most_metres: Real) -> Option<Reach> {
        let mut limit = most_metres;
        let mut closest = None;
        for triangle in &self.triangles {
            let bounds = bounds_of(triangle.vertices());
            if distance_between(&bounds, &other.bounds) >= limit {
                continue;
            }
            let closest_to =
                |leaf: u32| closest_points_of_triangles(triangle, &other.triangles[leaf as usize]);
            let nearest = other.tree.find_best(
                limit,
                |node: &BvhNode, _| distance_between(&bounds, &node.aabb()),
                |leaf, _| {
                    let [start, end] = closest_to(leaf);
                    Some(start.distance(end))
                },
            );
            if let Some((leaf, metres)) = nearest {
                let [start, end] = closest_to(leaf);
                limit = metres;
                closest = Some(Reach {
                    metres,
                    point: (start + end) / 2.0,
                });
            }
            if limit == 0.0 {
                break;
            }
        }
        closest
    }

    pub fn clash_with(&self, other: &ElementShape, limits: &ClashLimits) -> Option<Clash> {
        if self.bounds.intersects(&other.bounds)
            && let Some(overlap) = self.overlap_with(other, limits.overlap_tolerance_metres)
        {
            return Some(Clash {
                kind: ClashKind::Overlap,
                metres: overlap.metres,
                point: overlap.point.to_array(),
            });
        }
        let clearance = limits.clearance?;
        let gap = self.gap_to(other, clearance.metres)?;
        if gap.metres < TOUCHING_WITHIN_METRES && !clearance.includes_touching {
            return None;
        }
        Some(Clash {
            kind: ClashKind::Clearance,
            metres: gap.metres,
            point: gap.point.to_array(),
        })
    }
}

pub struct ModelBounds(Aabb);

impl Default for ModelBounds {
    fn default() -> Self {
        ModelBounds(Aabb::new_invalid())
    }
}

impl ModelBounds {
    pub fn include(&mut self, positions: &[[f64; 3]]) {
        for position in positions {
            self.0.take_point(vector(*position));
        }
    }

    pub fn distance_to(&self, other: &ModelBounds) -> f64 {
        distance_between(&self.0, &other.0)
    }
}

pub fn clashing_pairs(
    first: &[ElementShape],
    second: &[ElementShape],
    limits: &ClashLimits,
) -> Vec<ClashingPair> {
    let reach = limits.clearance.map_or(0.0, |clearance| clearance.metres);
    let tree_of = |shapes: &[ElementShape]| {
        let boxes: Vec<Aabb> = shapes.iter().map(|shape| shape.bounds).collect();
        Bvh::from_leaves(BvhBuildStrategy::Binned, &boxes)
    };
    let (first_tree, second_tree) = (tree_of(first), tree_of(second));
    let near: Vec<(u32, u32)> = first_tree
        .leaf_pairs(&second_tree, |one, other| {
            distance_between(&one.aabb(), &other.aabb()) <= reach
        })
        .collect();
    let mut pairs: Vec<ClashingPair> = near
        .into_par_iter()
        .filter_map(|(first_index, second_index)| {
            let (first_index, second_index) = (first_index as usize, second_index as usize);
            let clash = first[first_index].clash_with(&second[second_index], limits)?;
            Some(ClashingPair {
                first: first_index,
                second: second_index,
                clash,
            })
        })
        .collect();
    pairs.sort_unstable_by_key(|pair| (pair.first, pair.second));
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    const OVERLAPS_ONLY: ClashLimits = ClashLimits {
        overlap_tolerance_metres: 0.01,
        clearance: None,
    };

    fn faces_of_box(low: [f64; 3], high: [f64; 3]) -> Vec<[[f64; 3]; 3]> {
        let corner = |index: usize| {
            std::array::from_fn(|axis| {
                if index >> axis & 1 == 1 {
                    high[axis]
                } else {
                    low[axis]
                }
            })
        };
        [
            [0, 2, 3, 1],
            [4, 5, 7, 6],
            [0, 1, 5, 4],
            [2, 6, 7, 3],
            [0, 4, 6, 2],
            [1, 3, 7, 5],
        ]
        .into_iter()
        .flat_map(|[a, b, c, d]| {
            let [a, b, c, d] = [a, b, c, d].map(corner);
            [[a, b, c], [a, c, d]]
        })
        .collect()
    }

    fn box_shape(low: [f64; 3], high: [f64; 3]) -> ElementShape {
        ElementShape::new(faces_of_box(low, high)).unwrap()
    }

    fn assert_clash(found: Option<Clash>, kind: ClashKind, metres: f64) {
        let clash = found.expect("a clash");
        assert_eq!(clash.kind, kind);
        assert!((clash.metres - metres).abs() < 1e-6, "{clash:?}");
    }

    fn wall() -> ElementShape {
        box_shape([0.0, 0.0, 0.0], [5.0, 0.2, 3.0])
    }

    #[test]
    fn a_duct_through_a_wall_overlaps_it_by_the_thickness_of_the_wall() {
        let duct = box_shape([1.0, -2.0, 1.0], [1.4, 2.0, 1.3]);
        for clash in [
            wall().clash_with(&duct, &OVERLAPS_ONLY),
            duct.clash_with(&wall(), &OVERLAPS_ONLY),
        ] {
            assert_clash(clash, ClashKind::Overlap, 0.2);
            assert!((clash.unwrap().point[1] - 0.1).abs() < 1e-6);
        }
    }

    #[test]
    fn a_touching_or_barely_sunk_slab_is_no_overlap_and_a_deeper_one_is() {
        let slab_to = |top: f64| box_shape([-1.0, -1.0, -0.3], [6.0, 1.0, top]);
        assert!(wall().clash_with(&slab_to(0.0), &OVERLAPS_ONLY).is_none());
        assert!(wall().clash_with(&slab_to(0.009), &OVERLAPS_ONLY).is_none());
        let sunk = wall().clash_with(&slab_to(0.02), &OVERLAPS_ONLY);
        assert_clash(sunk, ClashKind::Overlap, 0.02);
    }

    #[test]
    fn a_duplicate_in_the_same_place_overlaps_and_a_neighbour_does_not() {
        assert_clash(
            wall().clash_with(&wall(), &OVERLAPS_ONLY),
            ClashKind::Overlap,
            0.2,
        );
        let neighbour = box_shape([0.0, 0.2, 0.0], [5.0, 0.4, 3.0]);
        assert!(wall().clash_with(&neighbour, &OVERLAPS_ONLY).is_none());
    }

    #[test]
    fn a_thin_floor_finish_flush_with_the_bottom_of_a_wall_overlaps_it() {
        let finish = box_shape([-1.0, 0.0, 0.0], [6.0, 4.0, 0.013]);
        for clash in [
            wall().clash_with(&finish, &OVERLAPS_ONLY),
            finish.clash_with(&wall(), &OVERLAPS_ONLY),
        ] {
            assert_clash(clash, ClashKind::Overlap, 0.013);
        }
    }

    #[test]
    fn an_element_inside_another_overlaps_it_far_from_the_origin_too() {
        let far = [4_300_000.0, 610_000.0, 4_600_000.0];
        let moved = |corner: [f64; 3]| std::array::from_fn(|axis| corner[axis] + far[axis]);
        let block = box_shape(moved([0.0; 3]), moved([4.0; 3]));
        let sleeve = box_shape(moved([1.0; 3]), moved([1.5; 3]));
        assert_clash(
            block.clash_with(&sleeve, &OVERLAPS_ONLY),
            ClashKind::Overlap,
            1.5,
        );
    }

    #[test]
    fn a_pipe_through_a_sheet_without_thickness_overlaps_it() {
        let sheet = ElementShape::new([
            [[-2.0, -2.0, 0.0], [2.0, -2.0, 0.0], [2.0, 2.0, 0.0]],
            [[-2.0, -2.0, 0.0], [2.0, 2.0, 0.0], [-2.0, 2.0, 0.0]],
        ])
        .unwrap();
        let pipe = box_shape([-0.1, 0.0, -1.0], [0.1, 0.1, 0.5]);
        assert_clash(
            sheet.clash_with(&pipe, &OVERLAPS_ONLY),
            ClashKind::Overlap,
            0.5,
        );
        let resting = box_shape([-0.1, 0.0, 0.0], [0.1, 0.1, 0.5]);
        assert!(sheet.clash_with(&resting, &OVERLAPS_ONLY).is_none());
    }

    #[test]
    fn an_open_cabinet_on_a_slab_only_touches_it_and_a_sunk_one_overlaps() {
        let slab = box_shape([-3.0, -2.0, -0.3], [4.0, 5.0, 0.0]);
        let cabinet_from = |bottom: f64| {
            let mut faces = faces_of_box([0.0, 0.0, bottom], [1.0, 0.6, 0.9]);
            faces.drain(2..4);
            ElementShape::new(faces).unwrap()
        };
        assert!(
            slab.clash_with(&cabinet_from(0.0), &OVERLAPS_ONLY)
                .is_none()
        );
        let sunk = slab.clash_with(&cabinet_from(-0.05), &OVERLAPS_ONLY);
        assert_clash(sunk, ClashKind::Overlap, 0.05);
    }

    #[test]
    fn a_pipe_inside_a_block_with_faces_turned_both_ways_overlaps_it() {
        let mut faces = faces_of_box([0.0; 3], [4.0; 3]);
        for [_, second, third] in &mut faces[..5] {
            std::mem::swap(second, third);
        }
        let block = ElementShape::new(faces).unwrap();
        let pipe = box_shape([1.0, 1.0, 1.0], [1.2, 1.2, 3.0]);
        assert_clash(
            block.clash_with(&pipe, &OVERLAPS_ONLY),
            ClashKind::Overlap,
            1.2,
        );
    }

    #[test]
    fn a_gap_is_a_clash_only_below_the_clearance() {
        let pipe = box_shape([1.0, 0.23, 1.0], [4.0, 0.33, 1.1]);
        let limits = |metres: f64, includes_touching: bool| ClashLimits {
            clearance: Some(Clearance {
                metres,
                includes_touching,
            }),
            ..OVERLAPS_ONLY
        };
        let within = |metres: f64| limits(metres, false);
        assert_clash(
            wall().clash_with(&pipe, &within(0.05)),
            ClashKind::Clearance,
            0.03,
        );
        assert!(wall().clash_with(&pipe, &within(0.02)).is_none());
        assert!(wall().clash_with(&pipe, &OVERLAPS_ONLY).is_none());

        let slab = box_shape([-1.0, -1.0, -0.3], [6.0, 1.0, 0.005]);
        assert!(wall().clash_with(&slab, &within(0.05)).is_none());
        assert_clash(
            wall().clash_with(&slab, &limits(0.05, true)),
            ClashKind::Clearance,
            0.0,
        );
    }

    #[test]
    fn every_near_pair_is_checked_and_listed_once() {
        let walls: Vec<ElementShape> = (0..20)
            .map(|index| f64::from(index) * 3.0)
            .map(|x| box_shape([x, 0.0, 0.0], [x + 0.2, 5.0, 3.0]))
            .collect();
        let ducts = [
            box_shape([-1.0, 1.0, 1.0], [7.0, 1.3, 1.3]),
            box_shape([-1.0, 1.0, 4.0], [70.0, 1.3, 4.3]),
        ];
        let found: Vec<(usize, usize)> = clashing_pairs(&walls, &ducts, &OVERLAPS_ONLY)
            .iter()
            .map(|pair| (pair.first, pair.second))
            .collect();
        assert_eq!(found, [(0, 0), (1, 0), (2, 0)]);
    }
}
