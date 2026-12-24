pub type Point = [f32; 3];

const TRIANGLES_PER_LEAF: usize = 4;
const OPPOSITE_SIDE_PENALTY: f32 = 16.0;

struct Node {
    low: Point,
    high: Point,
    // a leaf has a triangle count, and an inner node has 0 and its second child in first
    first: u32,
    count: u32,
}

pub struct TriangleTree {
    nodes: Vec<Node>,
    order: Vec<u32>,
    corners: Vec<[Point; 3]>,
}

#[derive(Clone, Copy, Debug)]
pub struct Nearest {
    pub triangle: u32,
    pub weights: [f32; 3],
    pub squared_distance: f32,
}

pub fn subtract(a: Point, b: Point) -> Point {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub fn dot(a: Point, b: Point) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

// Ericson, Real-Time Collision Detection, 5.1.5
fn closest_weights(point: Point, [a, b, c]: [Point; 3]) -> [f32; 3] {
    let ab = subtract(b, a);
    let ac = subtract(c, a);
    let ap = subtract(point, a);
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return [1.0, 0.0, 0.0];
    }
    let bp = subtract(point, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return [0.0, 1.0, 0.0];
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let along = d1 / (d1 - d3);
        return [1.0 - along, along, 0.0];
    }
    let cp = subtract(point, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return [0.0, 0.0, 1.0];
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let along = d2 / (d2 - d6);
        return [1.0 - along, 0.0, along];
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        let along = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        return [0.0, 1.0 - along, along];
    }
    let total = va + vb + vc;
    if total <= 0.0 {
        return [1.0, 0.0, 0.0];
    }
    [va / total, vb / total, vc / total]
}

pub fn weighted([a, b, c]: [Point; 3], weights: [f32; 3]) -> Point {
    std::array::from_fn(|axis| a[axis] * weights[0] + b[axis] * weights[1] + c[axis] * weights[2])
}

fn squared_distance_to_box(point: Point, node: &Node) -> f32 {
    (0..3)
        .map(|axis| {
            let outside = (node.low[axis] - point[axis])
                .max(point[axis] - node.high[axis])
                .max(0.0);
            outside * outside
        })
        .sum()
}

impl TriangleTree {
    pub fn new(corners: Vec<[Point; 3]>) -> Self {
        let mut tree = Self {
            nodes: Vec::with_capacity(corners.len()),
            order: (0..corners.len() as u32).collect(),
            corners,
        };
        if !tree.corners.is_empty() {
            tree.add_node(0, tree.corners.len());
        }
        tree
    }

    fn add_node(&mut self, start: usize, end: usize) {
        let mut low = [f32::INFINITY; 3];
        let mut high = [f32::NEG_INFINITY; 3];
        let mut low_center = low;
        let mut high_center = high;
        for &triangle in &self.order[start..end] {
            let corners = &self.corners[triangle as usize];
            for axis in 0..3 {
                for corner in corners {
                    low[axis] = low[axis].min(corner[axis]);
                    high[axis] = high[axis].max(corner[axis]);
                }
                let center = corners[0][axis] + corners[1][axis] + corners[2][axis];
                low_center[axis] = low_center[axis].min(center);
                high_center[axis] = high_center[axis].max(center);
            }
        }
        let node = self.nodes.len();
        let is_leaf = end - start <= TRIANGLES_PER_LEAF;
        self.nodes.push(Node {
            low,
            high,
            first: start as u32,
            count: if is_leaf { (end - start) as u32 } else { 0 },
        });
        if is_leaf {
            return;
        }
        let axis = (0..3)
            .max_by(|&a, &b| {
                (high_center[a] - low_center[a]).total_cmp(&(high_center[b] - low_center[b]))
            })
            .expect("three axes");
        let middle = (end - start) / 2;
        let corners = &self.corners;
        let center = |triangle: u32| {
            let corners = &corners[triangle as usize];
            corners[0][axis] + corners[1][axis] + corners[2][axis]
        };
        self.order[start..end]
            .select_nth_unstable_by(middle, |&a, &b| center(a).total_cmp(&center(b)));
        self.add_node(start, start + middle);
        self.nodes[node].first = self.nodes.len() as u32;
        self.add_node(start + middle, end);
    }

    // facing makes a surface that faces the other way count as four times as far
    pub fn nearest(&self, point: Point, facing: Option<Point>, hint: Option<u32>) -> Nearest {
        let mut best = Nearest {
            triangle: 0,
            weights: [1.0, 0.0, 0.0],
            squared_distance: f32::INFINITY,
        };
        let mut best_score = f32::INFINITY;
        let mut consider = |triangle: u32, best_score: &mut f32| {
            let corners = self.corners[triangle as usize];
            let weights = closest_weights(point, corners);
            let offset = subtract(weighted(corners, weights), point);
            let squared_distance = dot(offset, offset);
            let faces_away = facing.is_some_and(|facing| {
                let normal = cross(
                    subtract(corners[1], corners[0]),
                    subtract(corners[2], corners[0]),
                );
                dot(normal, facing) < 0.0
            });
            let score = if faces_away {
                squared_distance * OPPOSITE_SIDE_PENALTY
            } else {
                squared_distance
            };
            if score < *best_score {
                *best_score = score;
                best = Nearest {
                    triangle,
                    weights,
                    squared_distance,
                };
            }
        };
        if let Some(hint) = hint {
            consider(hint, &mut best_score);
        }
        if self.nodes.is_empty() {
            return best;
        }
        let mut pending = [(0u32, 0.0f32); 64];
        let mut pending_count = 1;
        while pending_count > 0 {
            pending_count -= 1;
            let (index, distance) = pending[pending_count];
            if distance >= best_score {
                continue;
            }
            let node = &self.nodes[index as usize];
            if node.count > 0 {
                let leaf = node.first as usize..(node.first + node.count) as usize;
                for &triangle in &self.order[leaf] {
                    consider(triangle, &mut best_score);
                }
                continue;
            }
            let children = [index + 1, node.first].map(|child| {
                (
                    child,
                    squared_distance_to_box(point, &self.nodes[child as usize]),
                )
            });
            let [near, far] = if children[0].1 <= children[1].1 {
                children
            } else {
                [children[1], children[0]]
            };
            for child in [far, near] {
                if child.1 < best_score {
                    pending[pending_count] = child;
                    pending_count += 1;
                }
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tree_finds_the_triangle_a_full_scan_finds() {
        let mut state = 7u32;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1 << 24) as f32
        };
        let corners: Vec<[Point; 3]> = (0..500)
            .map(|_| {
                let origin = [random() * 10.0, random() * 10.0, random() * 3.0];
                std::array::from_fn(|_| origin.map(|value| value + random()))
            })
            .collect();
        let tree = TriangleTree::new(corners.clone());
        for _ in 0..500 {
            let point = [random() * 12.0, random() * 12.0, random() * 5.0];
            let scanned = corners
                .iter()
                .map(|&corners| {
                    let closest = weighted(corners, closest_weights(point, corners));
                    let offset = subtract(closest, point);
                    dot(offset, offset)
                })
                .fold(f32::INFINITY, f32::min);
            let found = tree.nearest(point, None, None);
            assert!((found.squared_distance - scanned).abs() < 1e-5);
        }
    }
}
