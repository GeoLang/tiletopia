use image::RgbImage;
use rustc_hash::FxHashMap;

use crate::nearest::{Point, cross, dot, subtract};

pub struct Packing {
    pub corners: Vec<[u32; 2]>,
    pub width: u32,
    pub height: u32,
}

struct Shelf {
    top: u32,
    used: u32,
}

fn pack_shelves(sizes: &[[u32; 2]], order: &[usize], width: u32) -> (Vec<[u32; 2]>, u32) {
    let mut corners = vec![[0; 2]; sizes.len()];
    let mut shelves: Vec<Shelf> = Vec::new();
    let mut first_open = 0;
    let mut bottom = 0;
    for &index in order {
        let [rect_width, rect_height] = sizes[index];
        // tallest first, so every open shelf is high enough
        let shelf = match shelves[first_open..]
            .iter()
            .position(|shelf| shelf.used + rect_width <= width)
        {
            Some(offset) => first_open + offset,
            None => {
                shelves.push(Shelf {
                    top: bottom,
                    used: 0,
                });
                bottom += rect_height;
                shelves.len() - 1
            }
        };
        corners[index] = [shelves[shelf].used, shelves[shelf].top];
        shelves[shelf].used += rect_width;
        while shelves
            .get(first_open)
            .is_some_and(|shelf| shelf.used + 1 > width)
        {
            first_open += 1;
        }
    }
    (corners, bottom)
}

pub fn pack(sizes: &[[u32; 2]], most_side: u32) -> Option<Packing> {
    let area: u64 = sizes
        .iter()
        .map(|&[width, height]| u64::from(width) * u64::from(height))
        .sum();
    let widest = sizes.iter().map(|size| size[0]).max()?;
    if area > u64::from(most_side).pow(2) || widest > most_side {
        return None;
    }
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&index| {
        let [width, height] = sizes[index];
        std::cmp::Reverse((height, width))
    });

    let mut width = ((area as f64).sqrt() * 1.05) as u32;
    loop {
        width = width.max(widest).next_multiple_of(4).min(most_side);
        let (corners, height) = pack_shelves(sizes, &order, width);
        let height = height.next_multiple_of(4);
        let is_squarish = height <= width + width / 4;
        if height <= most_side && (is_squarish || width == most_side) {
            return Some(Packing {
                corners,
                width,
                height,
            });
        }
        if width == most_side {
            return None;
        }
        width += width / 8 + 4;
    }
}

struct Joined {
    parent: Vec<u32>,
}

impl Joined {
    fn new(count: usize) -> Self {
        Self {
            parent: (0..count as u32).collect(),
        }
    }

    fn root(&mut self, mut item: u32) -> u32 {
        while self.parent[item as usize] != item {
            let grandparent = self.parent[self.parent[item as usize] as usize];
            self.parent[item as usize] = grandparent;
            item = grandparent;
        }
        item
    }

    fn join(&mut self, a: u32, b: u32) {
        let (a, b) = (self.root(a), self.root(b));
        self.parent[a.max(b) as usize] = a.min(b);
    }
}

// triangles that use the same corner id end up in one group
pub fn groups_by_shared_corner(triangles: &[[u32; 3]], corner_count: usize) -> Vec<Vec<u32>> {
    let mut joined = Joined::new(corner_count);
    for &[a, b, c] in triangles {
        joined.join(a, b);
        joined.join(a, c);
    }
    let mut group_of_root = FxHashMap::default();
    let mut groups: Vec<Vec<u32>> = Vec::new();
    for (index, &[a, _, _]) in triangles.iter().enumerate() {
        let group = *group_of_root.entry(joined.root(a)).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[group].push(index as u32);
    }
    groups
}

// a chart is seen along one axis, and its texture plane has the two others
#[derive(Clone)]
pub struct Chart {
    pub axis: usize,
    pub triangles: Vec<u32>,
}

impl Chart {
    pub fn flatten(&self, point: Point) -> [f32; 2] {
        [point[(self.axis + 1) % 3], point[(self.axis + 2) % 3]]
    }
}

const FACINGS: [(usize, f32); 6] = [
    (0, 1.0),
    (0, -1.0),
    (1, 1.0),
    (1, -1.0),
    (2, 1.0),
    (2, -1.0),
];
const NORMAL_SMOOTHING_ROUNDS: usize = 3;
// a triangle steeper than this to its chart's plane is stretched over four times
const LEAST_FACING_COSINE: f32 = 0.25;

fn nearest_facing(normal: Point) -> usize {
    (0..FACINGS.len())
        .max_by(|&a, &b| {
            let along = |facing: usize| normal[FACINGS[facing].0] * FACINGS[facing].1;
            along(a).total_cmp(&along(b))
        })
        .expect("six facings")
}

fn neighbours(triangles: &[[u32; 3]]) -> Vec<[u32; 3]> {
    const NONE: u32 = u32::MAX;
    let mut first_user: FxHashMap<(u32, u32), (u32, usize)> = FxHashMap::default();
    let mut neighbours = vec![[NONE; 3]; triangles.len()];
    for (index, corners) in triangles.iter().enumerate() {
        for side in 0..3 {
            let (from, to) = (corners[side], corners[(side + 1) % 3]);
            let edge = (from.min(to), from.max(to));
            match first_user.get(&edge) {
                Some(&(other, other_side)) => {
                    neighbours[index][side] = other;
                    neighbours[other as usize][other_side] = index as u32;
                }
                None => {
                    first_user.insert(edge, (index as u32, side));
                }
            }
        }
    }
    neighbours
}

pub fn charts(positions: &[Point], triangles: &[[u32; 3]]) -> Vec<Chart> {
    let neighbours = neighbours(triangles);
    let normals: Vec<Point> = triangles
        .iter()
        .map(|corners| {
            let [a, b, c] = corners.map(|corner| positions[corner as usize]);
            cross(subtract(b, a), subtract(c, a))
        })
        .collect();
    let mut smoothed = normals.clone();
    for _ in 0..NORMAL_SMOOTHING_ROUNDS {
        smoothed = (0..triangles.len())
            .map(|index| {
                let mut sum = smoothed[index];
                for &neighbour in &neighbours[index] {
                    if let Some(normal) = smoothed.get(neighbour as usize) {
                        sum = std::array::from_fn(|axis| sum[axis] + normal[axis]);
                    }
                }
                sum
            })
            .collect();
    }
    let facings: Vec<usize> = normals
        .iter()
        .zip(&smoothed)
        .map(|(&normal, &smooth)| {
            let facing = nearest_facing(smooth);
            let (axis, sign) = FACINGS[facing];
            let length = dot(normal, normal).sqrt();
            if normal[axis] * sign >= LEAST_FACING_COSINE * length {
                facing
            } else {
                nearest_facing(normal)
            }
        })
        .collect();

    let mut joined = Joined::new(triangles.len());
    for (index, sides) in neighbours.iter().enumerate() {
        for &neighbour in sides {
            if facings.get(neighbour as usize) == Some(&facings[index]) {
                joined.join(index as u32, neighbour);
            }
        }
    }
    let mut chart_of_root = FxHashMap::default();
    let mut charts: Vec<Chart> = Vec::new();
    for (index, &facing) in facings.iter().enumerate() {
        let chart = *chart_of_root
            .entry(joined.root(index as u32))
            .or_insert_with(|| {
                charts.push(Chart {
                    axis: FACINGS[facing].0,
                    triangles: Vec::new(),
                });
                charts.len() - 1
            });
        charts[chart].triangles.push(index as u32);
    }
    charts
}

// texel centres inside a triangle, where two triangles that share an edge never both have one
pub fn for_each_texel(
    corners: [[f32; 2]; 3],
    [width, height]: [u32; 2],
    mut on_texel: impl FnMut(u32, u32, [f32; 3]),
) {
    let corners = corners.map(|corner| corner.map(f64::from));
    let edge = |a: [f64; 2], b: [f64; 2], point: [f64; 2]| {
        // the same end goes first for both triangles of an edge, so both get the same rounding
        let (from, to, sign) = if a <= b { (a, b, 1.0) } else { (b, a, -1.0) };
        sign * ((to[0] - from[0]) * (point[1] - from[1]) - (to[1] - from[1]) * (point[0] - from[0]))
    };
    let [a, mut b, mut c] = corners;
    let area = edge(a, b, c);
    if area == 0.0 || !area.is_finite() {
        return;
    }
    let is_flipped = area < 0.0;
    if is_flipped {
        std::mem::swap(&mut b, &mut c);
    }
    let owns_edge =
        |from: [f64; 2], to: [f64; 2]| to[1] < from[1] || (to[1] == from[1] && to[0] > from[0]);
    let edges = [(b, c), (c, a), (a, b)];
    let owned = edges.map(|(from, to)| owns_edge(from, to));
    let range = |axis: usize, size: u32| {
        let low = a[axis].min(b[axis]).min(c[axis]);
        let high = a[axis].max(b[axis]).max(c[axis]);
        let first = (low - 0.5).ceil().max(0.0) as u32;
        let end = ((high - 0.5).floor() + 1.0).clamp(0.0, f64::from(size)) as u32;
        first..end
    };
    for y in range(1, height) {
        for x in range(0, width) {
            let point = [f64::from(x) + 0.5, f64::from(y) + 0.5];
            let distances = edges.map(|(from, to)| edge(from, to, point));
            let is_inside = distances
                .iter()
                .zip(owned)
                .all(|(&distance, owned)| distance > 0.0 || (distance == 0.0 && owned));
            if !is_inside {
                continue;
            }
            let total: f64 = distances.iter().sum();
            let [first, mut second, mut third] = distances.map(|value| (value / total) as f32);
            if is_flipped {
                std::mem::swap(&mut second, &mut third);
            }
            on_texel(x, y, [first, second, third]);
        }
    }
}

fn chart_bounds(chart: &Chart, positions: &[Point], triangles: &[[u32; 3]]) -> [[f32; 2]; 2] {
    let mut low = [f32::INFINITY; 2];
    let mut high = [f32::NEG_INFINITY; 2];
    for &triangle in &chart.triangles {
        for corner in triangles[triangle as usize] {
            let flat = chart.flatten(positions[corner as usize]);
            for axis in 0..2 {
                low[axis] = low[axis].min(flat[axis]);
                high[axis] = high[axis].max(flat[axis]);
            }
        }
    }
    [low, high]
}

// moves triangles that land on top of others of their chart to charts of their own
pub fn without_overlaps(
    charts: Vec<Chart>,
    positions: &[Point],
    triangles: &[[u32; 3]],
    texel_size: f32,
) -> Vec<Chart> {
    const MOST_ROUNDS: usize = 8;
    let mut settled = Vec::new();
    let mut pending = charts;
    for round in 0..MOST_ROUNDS {
        let mut overlapping: Vec<Chart> = Vec::new();
        for chart in pending {
            if chart.triangles.len() < 2 || round + 1 == MOST_ROUNDS {
                settled.push(chart);
                continue;
            }
            let [low, high] = chart_bounds(&chart, positions, triangles);
            let size: [u32; 2] =
                std::array::from_fn(|axis| ((high[axis] - low[axis]) / texel_size) as u32 + 1);
            let mut is_taken = vec![false; size[0] as usize * size[1] as usize];
            let (mut kept, mut moved) = (Vec::new(), Vec::new());
            let mut texels = Vec::new();
            for &triangle in &chart.triangles {
                let corners = triangles[triangle as usize].map(|corner| {
                    let flat = chart.flatten(positions[corner as usize]);
                    std::array::from_fn(|axis| (flat[axis] - low[axis]) / texel_size)
                });
                texels.clear();
                for_each_texel(corners, size, |x, y, _| {
                    texels.push((y * size[0] + x) as usize)
                });
                if texels.iter().any(|&texel| is_taken[texel]) {
                    moved.push(triangle);
                    continue;
                }
                for &texel in &texels {
                    is_taken[texel] = true;
                }
                kept.push(triangle);
            }
            settled.push(Chart {
                axis: chart.axis,
                triangles: kept,
            });
            if moved.is_empty() {
                continue;
            }
            let mut corner_ids = FxHashMap::default();
            let moved_corners: Vec<[u32; 3]> = moved
                .iter()
                .map(|&triangle| {
                    triangles[triangle as usize].map(|corner| {
                        let next = corner_ids.len() as u32;
                        *corner_ids.entry(corner).or_insert(next)
                    })
                })
                .collect();
            for group in groups_by_shared_corner(&moved_corners, corner_ids.len()) {
                overlapping.push(Chart {
                    axis: chart.axis,
                    triangles: group.iter().map(|&index| moved[index as usize]).collect(),
                });
            }
        }
        if overlapping.is_empty() {
            break;
        }
        pending = overlapping;
    }
    settled
}

pub const GUTTER_TEXELS: u32 = 2;

pub struct ChartLayout {
    pub charts: Vec<PlacedChart>,
    pub width: u32,
    pub height: u32,
    pub texel_size: f32,
}

pub struct PlacedChart {
    pub chart: Chart,
    pub low: [f32; 2],
    pub corner: [u32; 2],
    pub size: [u32; 2],
}

impl PlacedChart {
    pub fn texel_of(&self, point: Point, texel_size: f32) -> [f32; 2] {
        let flat = self.chart.flatten(point);
        std::array::from_fn(|axis| {
            (self.corner[axis] + GUTTER_TEXELS) as f32 + (flat[axis] - self.low[axis]) / texel_size
        })
    }
}

pub fn lay_out(
    charts: Vec<Chart>,
    positions: &[Point],
    triangles: &[[u32; 3]],
    least_texel_size: f32,
    most_side: u32,
) -> ChartLayout {
    let bounds: Vec<[[f32; 2]; 2]> = charts
        .iter()
        .map(|chart| chart_bounds(chart, positions, triangles))
        .collect();
    let mut texel_size = least_texel_size;
    loop {
        let sizes: Vec<[u32; 2]> = bounds
            .iter()
            .map(|[low, high]| {
                std::array::from_fn(|axis| {
                    ((high[axis] - low[axis]) / texel_size).ceil() as u32 + 2 * GUTTER_TEXELS
                })
            })
            .collect();
        if let Some(packing) = pack(&sizes, most_side) {
            let charts = charts
                .into_iter()
                .zip(&bounds)
                .zip(packing.corners.iter().zip(&sizes))
                .map(|((chart, bounds), (&corner, &size))| PlacedChart {
                    chart,
                    low: bounds[0],
                    corner,
                    size,
                })
                .collect();
            return ChartLayout {
                charts,
                width: packing.width,
                height: packing.height,
                texel_size,
            };
        }
        texel_size *= 1.06;
    }
}

pub fn grown(is_filled: &[bool], width: u32, texels: u32) -> Vec<bool> {
    let width = width as usize;
    let mut grown = is_filled.to_vec();
    for _ in 0..texels {
        let before = grown.clone();
        for (index, is_filled) in grown.iter_mut().enumerate() {
            let column = index % width;
            *is_filled = before[index]
                || (column > 0 && before[index - 1])
                || (column + 1 < width && before[index + 1])
                || (index >= width && before[index - width])
                || before.get(index + width) == Some(&true);
        }
    }
    grown
}

struct ColorLevel {
    width: usize,
    height: usize,
    // the last channel is 0 where no texel under it is filled
    colors: Vec<[u8; 4]>,
}

fn coarser_colors(width: usize, height: usize, color: impl Fn(usize) -> [u8; 4]) -> ColorLevel {
    let (half_width, half_height) = (width.div_ceil(2), height.div_ceil(2));
    let colors = (0..half_width * half_height)
        .map(|index| {
            let (left, top) = (index % half_width * 2, index / half_width * 2);
            let mut sum = [0u32; 3];
            let mut count = 0;
            for row in top..(top + 2).min(height) {
                for column in left..(left + 2).min(width) {
                    let [red, green, blue, is_filled] = color(row * width + column);
                    if is_filled > 0 {
                        count += 1;
                        for (total, value) in sum.iter_mut().zip([red, green, blue]) {
                            *total += u32::from(value);
                        }
                    }
                }
            }
            if count == 0 {
                return [0; 4];
            }
            let [red, green, blue] = sum.map(|total| ((total + count / 2) / count) as u8);
            [red, green, blue, 1]
        })
        .collect();
    ColorLevel {
        width: half_width,
        height: half_height,
        colors,
    }
}

impl ColorLevel {
    fn under(&self, index: usize, finer_width: usize) -> [u8; 4] {
        let (x, y) = (index % finer_width / 2, index / finer_width / 2);
        self.colors[y * self.width + x]
    }
}

// each empty texel takes the average colour of the smallest filled square around it
pub fn fill_empty_texels(image: &mut RgbImage, is_filled: &[bool]) {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let pixels = image.as_raw().as_chunks::<3>().0;
    let mut levels = vec![coarser_colors(width, height, |index| {
        let [red, green, blue] = pixels[index];
        [red, green, blue, u8::from(is_filled[index])]
    })];
    while let Some(last) = levels.last()
        && last.width * last.height > 1
    {
        levels.push(coarser_colors(last.width, last.height, |index| {
            last.colors[index]
        }));
    }
    for coarse in (1..levels.len()).rev() {
        let (finer, coarser) = levels.split_at_mut(coarse);
        let finer = &mut finer[coarse - 1];
        for index in 0..finer.colors.len() {
            if finer.colors[index][3] == 0 {
                finer.colors[index] = coarser[0].under(index, finer.width);
            }
        }
    }
    let pixels = image.as_mut().as_chunks_mut::<3>().0;
    for (index, pixel) in pixels.iter_mut().enumerate() {
        if !is_filled[index] {
            let [red, green, blue, _] = levels[0].under(index, width);
            *pixel = [red, green, blue];
        }
    }
}

pub fn halved(image: &RgbImage) -> RgbImage {
    let (width, height) = (image.width().div_ceil(2), image.height().div_ceil(2));
    let row_bytes = image.width() as usize * 3;
    let source = image.as_raw();
    let mut pixels = vec![0u8; width as usize * height as usize * 3];
    pixels
        .chunks_exact_mut(width as usize * 3)
        .enumerate()
        .for_each(|(y, row)| {
            let top = 2 * y * row_bytes;
            let bottom = (2 * y + 1).min(image.height() as usize - 1) * row_bytes;
            for (x, pixel) in row.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                let left = 2 * x * 3;
                let right = (2 * x + 1).min(image.width() as usize - 1) * 3;
                for channel in 0..3 {
                    let sum: u32 = [top + left, top + right, bottom + left, bottom + right]
                        .iter()
                        .map(|&corner| u32::from(source[corner + channel]))
                        .sum();
                    pixel[channel] = ((sum + 2) / 4) as u8;
                }
            }
        });
    RgbImage::from_raw(width, height, pixels).expect("a full image")
}

pub fn sample(image: &RgbImage, [u, v]: [f32; 2]) -> [u8; 3] {
    let x = (u * image.width() as f32 - 0.5).clamp(0.0, (image.width() - 1) as f32);
    let y = (v * image.height() as f32 - 0.5).clamp(0.0, (image.height() - 1) as f32);
    let (left, top) = (x as u32, y as u32);
    let (right, bottom) = (
        (left + 1).min(image.width() - 1),
        (top + 1).min(image.height() - 1),
    );
    let (across, down) = (x - left as f32, y - top as f32);
    let pixel = |x: u32, y: u32| image.get_pixel(x, y).0;
    let corners = [
        (pixel(left, top), (1.0 - across) * (1.0 - down)),
        (pixel(right, top), across * (1.0 - down)),
        (pixel(left, bottom), (1.0 - across) * down),
        (pixel(right, bottom), across * down),
    ];
    std::array::from_fn(|channel| {
        corners
            .iter()
            .map(|(pixel, weight)| f32::from(pixel[channel]) * weight)
            .sum::<f32>()
            .round() as u8
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ktx2AtlasSide;
    use crate::tile::AtlasLimits;
    use tiletopia_core::mesh_tiler::TextureCompression;

    #[test]
    fn packed_rectangles_stay_inside_and_never_overlap() {
        let sizes: Vec<[u32; 2]> = (0..300u32)
            .map(|index| [5 + index * 37 % 60, 5 + index * 53 % 41])
            .collect();
        let packing = pack(&sizes, 1024).unwrap();
        let mut is_taken = vec![false; (packing.width * packing.height) as usize];
        for (&[left, top], &[width, height]) in packing.corners.iter().zip(&sizes) {
            assert!(left + width <= packing.width && top + height <= packing.height);
            for y in top..top + height {
                for x in left..left + width {
                    let texel = &mut is_taken[(y * packing.width + x) as usize];
                    assert!(!std::mem::replace(texel, true));
                }
            }
        }
        assert!(pack(&sizes, 128).is_none());
    }

    #[test]
    fn triangles_around_a_point_cover_each_texel_once() {
        let center = [17.5, 13.5];
        let ring: Vec<[f32; 2]> = (0..12)
            .map(|step| {
                let angle = step as f32 * std::f32::consts::TAU / 12.0;
                [17.5 + 13.0 * angle.cos(), 13.5 + 11.0 * angle.sin()]
            })
            .collect();
        let mut covered = vec![0; 40 * 30];
        for step in 0..12 {
            let mut corners = [center, ring[step], ring[(step + 1) % 12]];
            if step % 2 == 0 {
                corners.swap(0, 1);
            }
            for_each_texel(corners, [40, 30], |x, y, weights| {
                covered[(y * 40 + x) as usize] += 1;
                for (axis, center) in [x as f32 + 0.5, y as f32 + 0.5].into_iter().enumerate() {
                    let weighted: f32 = (0..3).map(|c| corners[c][axis] * weights[c]).sum();
                    assert!((weighted - center).abs() < 1e-3);
                }
            });
        }
        assert!(covered.iter().all(|&count| count <= 1));
        assert!(covered.iter().sum::<i32>() > 400);
    }

    #[test]
    fn a_sheet_folded_over_itself_gets_a_chart_per_layer() {
        // both layers face up, joined at x = 10 by an edge
        let positions = vec![
            [0.0, 0.0, 0.0],
            [10.0, 0.0, 1.0],
            [10.0, 10.0, 1.0],
            [0.0, 10.0, 0.0],
            [0.0, 0.0, 2.0],
            [0.0, 10.0, 2.0],
        ];
        let triangles = vec![[0, 1, 2], [0, 2, 3], [4, 1, 2], [4, 2, 5]];
        let folded = vec![Chart {
            axis: 2,
            triangles: vec![0, 1, 2, 3],
        }];
        let separated = without_overlaps(folded, &positions, &triangles, 0.5);
        let mut layers: Vec<Vec<u32>> = separated.into_iter().map(|c| c.triangles).collect();
        layers.sort();
        assert_eq!(layers, vec![vec![0, 1], vec![2, 3]]);
    }

    #[test]
    fn a_ktx2_atlas_holds_a_tile_of_loose_triangles() {
        for side in [Ktx2AtlasSide::Texels1024, Ktx2AtlasSide::Texels2048] {
            let limits = AtlasLimits::of(TextureCompression::Ktx2, side);
            let loose_triangles = vec![[5, 5]; limits.most_parent_triangles];
            assert!(pack(&loose_triangles, limits.most_parent_side).is_some());
            let loose_triangles = vec![[5, 5]; limits.most_leaf_triangles as usize];
            assert!(pack(&loose_triangles, limits.most_leaf_side).is_some());
        }
    }
}
