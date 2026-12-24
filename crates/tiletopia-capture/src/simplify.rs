use meshopt::SimplifyOptions;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::nearest::Point;

// a coarser tile is about a thousand pixels across when it is replaced, so a loose piece it leaves out is about 8 pixels
const LOOSE_PIECE_PER_EXTENT: f32 = 1.0 / 256.0;
// blocks of one export end in open edges that no other block has, so a moved edge opens a gap of its own size
const OPEN_EDGE_ERROR_PER_EXTENT: f32 = 1.0 / 1024.0;

fn edges_between_locked(
    triangle: &[u32; 3],
    is_locked: &[bool],
) -> impl Iterator<Item = (u32, u32)> {
    let [a, b, c] = *triangle;
    [(a, b), (b, c), (c, a)]
        .into_iter()
        .filter(|&(from, to)| is_locked[from as usize] && is_locked[to as usize])
        .map(|(from, to)| (from.min(to), from.max(to)))
}

// meshopt keeps a locked vertex in place, but still drops the last triangle on an edge between two of them
fn restore_locked_edges(
    simplified: &mut Vec<[u32; 3]>,
    triangles: &[[u32; 3]],
    is_locked: &[bool],
) {
    let mut users: FxHashMap<(u32, u32), (u32, u32)> = FxHashMap::default();
    for (index, triangle) in triangles.iter().enumerate() {
        for edge in edges_between_locked(triangle, is_locked) {
            let (count, _) = users.entry(edge).or_insert((0, index as u32));
            *count += 1;
        }
    }
    let kept: FxHashSet<(u32, u32)> = simplified
        .iter()
        .flat_map(|triangle| edges_between_locked(triangle, is_locked))
        .collect();
    let mut restored: Vec<u32> = users
        .into_iter()
        // an edge two triangles of this tile share is inside it
        .filter(|(edge, (count, _))| count % 2 == 1 && !kept.contains(edge))
        .map(|(_, (_, triangle))| triangle)
        .collect();
    restored.sort_unstable();
    restored.dedup();
    simplified.extend(restored.iter().map(|&index| triangles[index as usize]));
}

pub fn simplified(
    positions: &[Point],
    triangles: &[[u32; 3]],
    is_locked: &[bool],
    target_triangles: usize,
    most_triangles: usize,
    extent: f32,
) -> Vec<[u32; 3]> {
    let adapter =
        meshopt::VertexDataAdapter::new(bytemuck::cast_slice(positions), size_of::<Point>(), 0)
            .expect("positions are 12 bytes apart");
    let collapse = |indices: &[u32], largest_error: f32, options: SimplifyOptions| {
        // meshopt's own Prune option removes pieces of any size once nothing else is left to collapse
        meshopt::simplify_with_locks(
            indices,
            &adapter,
            is_locked,
            // meshopt aborts on a target above the input
            indices.len().min(target_triangles * 3),
            largest_error,
            options | SimplifyOptions::ErrorAbsolute,
            None,
        )
    };
    let without_loose_pieces = |indices: Vec<u32>, loose_piece: f32| {
        let pruned = meshopt::simplify_prune(&indices, &adapter, loose_piece);
        // a tile can have nothing but small pieces
        if pruned.is_empty() { indices } else { pruned }
    };
    let mut loose_piece = LOOSE_PIECE_PER_EXTENT;
    let mut kept = without_loose_pieces(triangles.as_flattened().to_vec(), loose_piece);
    let open_edge_error = extent * OPEN_EDGE_ERROR_PER_EXTENT;
    kept = collapse(&kept, open_edge_error, SimplifyOptions::None);
    kept = collapse(&kept, extent, SimplifyOptions::LockBorder);
    while kept.len() > most_triangles * 3 && loose_piece < 1.0 {
        kept = without_loose_pieces(kept, loose_piece);
        kept = collapse(&kept, extent, SimplifyOptions::None);
        loose_piece *= 2.0;
    }
    if kept.len() > most_triangles * 3 {
        kept = meshopt::simplify_sloppy_with_locks(
            &kept,
            &adapter,
            is_locked,
            target_triangles * 3,
            1.0,
            None,
        );
    }
    let mut simplified = kept.as_chunks::<3>().0.to_vec();
    restore_locked_edges(&mut simplified, triangles, is_locked);
    simplified
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nearest::TriangleTree;

    #[test]
    fn a_loose_piece_on_the_border_keeps_its_border_edge() {
        // a large sheet, and one small triangle whose locked edge a neighbour also has
        let side = 30u32;
        let mut positions: Vec<Point> = (0..=side)
            .flat_map(|y| (0..=side).map(move |x| [x as f32, y as f32, 0.0]))
            .collect();
        let stride = side + 1;
        let mut triangles: Vec<[u32; 3]> = (0..side)
            .flat_map(|y| (0..side).map(move |x| y * stride + x))
            .flat_map(|near| {
                let far = near + stride;
                [[near, near + 1, far], [near + 1, far + 1, far]]
            })
            .collect();
        let loose = positions.len() as u32;
        positions.extend([[40.0, 0.0, 0.0], [40.0, 0.1, 0.0], [39.9, 0.0, 0.0]]);
        triangles.push([loose, loose + 1, loose + 2]);
        let mut is_locked = vec![false; positions.len()];
        is_locked[loose as usize] = true;
        is_locked[loose as usize + 1] = true;

        let kept = simplified(&positions, &triangles, &is_locked, 10, 100, 40.0);

        assert!(kept.len() < 100, "{}", kept.len());
        assert!(kept.contains(&[loose, loose + 1, loose + 2]));
    }

    #[test]
    fn an_open_edge_moves_less_than_a_pixel_of_the_coarser_tile() {
        let side = 80u32;
        let stride = side + 1;
        let positions: Vec<Point> = (0..=side)
            .flat_map(|y| (0..=side).map(move |x| [x as f32, y as f32]))
            .map(|[x, y]| {
                let uneven_edge = if y == 0.0 { (x * 0.9).sin() * 0.4 } else { 0.0 };
                [x, y + uneven_edge, (x * 0.4).sin() + (y * 0.3).cos()]
            })
            .collect();
        let triangles: Vec<[u32; 3]> = (0..side)
            .flat_map(|y| (0..side).map(move |x| y * stride + x))
            .flat_map(|near| {
                let far = near + stride;
                [[near, near + 1, far], [near + 1, far + 1, far]]
            })
            .collect();
        let is_locked = vec![false; positions.len()];
        let extent = side as f32;

        let kept = simplified(&positions, &triangles, &is_locked, 200, 5000, extent);

        assert!(kept.len() < triangles.len() / 4, "{}", kept.len());
        let tree = TriangleTree::new(
            kept.iter()
                .map(|triangle| triangle.map(|corner| positions[corner as usize]))
                .collect(),
        );
        for corner in &positions[..=side as usize] {
            let distance = tree.nearest(*corner, None, None).squared_distance.sqrt();
            assert!(distance < extent / 512.0, "{distance} at {corner:?}");
        }
    }

    #[test]
    fn a_cloud_of_small_pieces_stays_under_the_tile_limit_and_is_not_emptied() {
        let mut positions: Vec<Point> = Vec::new();
        let mut triangles = Vec::new();
        for index in 0..5000u32 {
            let corner = [(index % 71) as f32, (index / 71) as f32, 0.0];
            positions.extend([
                corner,
                [corner[0] + 0.1, corner[1], 0.0],
                [corner[0], corner[1] + 0.1, 0.0],
            ]);
            triangles.push([3 * index, 3 * index + 1, 3 * index + 2]);
        }
        let is_locked = vec![false; positions.len()];

        let kept = simplified(&positions, &triangles, &is_locked, 1000, 1500, 71.0);

        assert!(!kept.is_empty() && kept.len() <= 1500, "{}", kept.len());
    }
}
