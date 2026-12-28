use std::collections::HashMap;

use geo::{LineString, Simplify};

const EMPTY: u8 = 0;
const COVERED: u8 = 1;
const OUTSIDE: u8 = 2;

// parts under a thousandth of the largest one are stray points and specks
const SMALLEST_PART_FRACTION: f64 = 1e-3;

pub(crate) struct FootprintGrid {
    low: [f64; 2],
    cell: f64,
    // one empty cell surrounds the covered ones, so an outline never reaches the grid's edge
    columns: usize,
    rows: usize,
    cells: Vec<u8>,
}

impl FootprintGrid {
    pub(crate) fn new(
        low: [f64; 2],
        high: [f64; 2],
        cell: f64,
        most_cells: u64,
    ) -> Result<Self, String> {
        let [columns, rows] = [0, 1].map(|axis| ((high[axis] - low[axis]) / cell).floor() + 3.0);
        if columns * rows > most_cells as f64 {
            return Err(format!(
                "a {cell} metre grid over the asset has {columns} by {rows} cells, and {most_cells} is the most: send a larger resolution"
            ));
        }
        let (columns, rows) = (columns as usize, rows as usize);
        Ok(FootprintGrid {
            low,
            cell,
            columns,
            rows,
            cells: vec![EMPTY; columns * rows],
        })
    }

    fn column_of(&self, x: f64) -> usize {
        let column = ((x - self.low[0]) / self.cell).floor() + 1.0;
        column.clamp(1.0, (self.columns - 2) as f64) as usize
    }

    fn row_of(&self, y: f64) -> usize {
        let row = ((y - self.low[1]) / self.cell).floor() + 1.0;
        row.clamp(1.0, (self.rows - 2) as f64) as usize
    }

    pub(crate) fn cover_point(&mut self, [x, y]: [f64; 2]) {
        let index = self.row_of(y) * self.columns + self.column_of(x);
        self.cells[index] = COVERED;
    }

    pub(crate) fn cover_triangle(&mut self, triangle: [[f64; 2]; 3]) {
        let low_y = triangle
            .iter()
            .fold(f64::INFINITY, |low, corner| low.min(corner[1]));
        let high_y = triangle
            .iter()
            .fold(f64::NEG_INFINITY, |high, corner| high.max(corner[1]));
        for row in self.row_of(low_y)..=self.row_of(high_y) {
            let band_low = self.low[1] + (row as f64 - 1.0) * self.cell;
            let band_high = band_low + self.cell;
            let (mut low_x, mut high_x) = (f64::INFINITY, f64::NEG_INFINITY);
            for index in 0..3 {
                let (from, to) = (triangle[index], triangle[(index + 1) % 3]);
                if from[1].max(to[1]) < band_low || from[1].min(to[1]) > band_high {
                    continue;
                }
                let x_at = |y: f64| {
                    if from[1] == to[1] {
                        return [from[0], to[0]];
                    }
                    let along = ((y - from[1]) / (to[1] - from[1])).clamp(0.0, 1.0);
                    [from[0] + along * (to[0] - from[0]); 2]
                };
                for x in x_at(band_low).into_iter().chain(x_at(band_high)) {
                    low_x = low_x.min(x);
                    high_x = high_x.max(x);
                }
            }
            if low_x > high_x {
                continue;
            }
            let first = row * self.columns + self.column_of(low_x);
            let last = row * self.columns + self.column_of(high_x);
            self.cells[first..=last].fill(COVERED);
        }
    }

    // a scan leaves empty cells between its points, which a dilation and an erosion close
    pub(crate) fn close_gaps(&mut self) {
        for (from, to) in [(COVERED, EMPTY), (EMPTY, COVERED)] {
            let before = self.cells.clone();
            for row in 1..self.rows - 1 {
                for column in 1..self.columns - 1 {
                    let index = row * self.columns + column;
                    if before[index] != to {
                        continue;
                    }
                    let is_beside = [
                        index - self.columns - 1,
                        index - self.columns,
                        index - self.columns + 1,
                        index - 1,
                        index + 1,
                        index + self.columns - 1,
                        index + self.columns,
                        index + self.columns + 1,
                    ]
                    .iter()
                    .any(|&neighbour| before[neighbour] == from);
                    if is_beside {
                        self.cells[index] = from;
                    }
                }
            }
        }
    }

    pub(crate) fn cell(&self) -> f64 {
        self.cell
    }

    pub(crate) fn fill_courtyards(&mut self) {
        // u32 halves a list that can name half the cells of the grid
        let mut pending: Vec<u32> = vec![0];
        self.cells[0] = OUTSIDE;
        while let Some(index) = pending.pop() {
            let index = index as usize;
            let (row, column) = (index / self.columns, index % self.columns);
            let neighbours = [
                (row > 0).then(|| index - self.columns),
                (row + 1 < self.rows).then(|| index + self.columns),
                (column > 0).then(|| index - 1),
                (column + 1 < self.columns).then(|| index + 1),
            ];
            for neighbour in neighbours.into_iter().flatten() {
                if self.cells[neighbour] == EMPTY {
                    self.cells[neighbour] = OUTSIDE;
                    pending.push(neighbour as u32);
                }
            }
        }
    }

    fn is_inside(&self, column: usize, row: usize) -> bool {
        self.cells[row * self.columns + column] != OUTSIDE
    }

    pub(crate) fn outline_edges(&self) -> usize {
        let mut edges = 0;
        for row in 1..self.rows {
            for column in 1..self.columns {
                let inside = self.is_inside(column, row);
                edges += usize::from(inside != self.is_inside(column - 1, row));
                edges += usize::from(inside != self.is_inside(column, row - 1));
            }
        }
        edges
    }

    pub(crate) fn with_cells_twice_as_large(&self) -> Self {
        let [columns, rows] = [self.columns, self.rows].map(|cells| (cells - 2).div_ceil(2) + 2);
        let mut larger = FootprintGrid {
            low: self.low,
            cell: self.cell * 2.0,
            columns,
            rows,
            cells: vec![EMPTY; columns * rows],
        };
        for row in 1..self.rows - 1 {
            for column in 1..self.columns - 1 {
                if self.is_inside(column, row) {
                    let index = row.div_ceil(2) * columns + column.div_ceil(2);
                    larger.cells[index] = COVERED;
                }
            }
        }
        larger.fill_courtyards();
        larger
    }

    pub(crate) fn outlines(self, simplification_tolerance: f64) -> Vec<Vec<[f64; 2]>> {
        // each edge runs with the inside on its left, so rings come out counter-clockwise
        let mut edges: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
        let mut add = |from: (usize, usize), to: (usize, usize)| {
            edges.entry(from).or_default().push(to);
        };
        for row in 1..self.rows - 1 {
            for column in 1..self.columns - 1 {
                if !self.is_inside(column, row) {
                    continue;
                }
                if !self.is_inside(column, row - 1) {
                    add((column, row), (column + 1, row));
                }
                if !self.is_inside(column + 1, row) {
                    add((column + 1, row), (column + 1, row + 1));
                }
                if !self.is_inside(column, row + 1) {
                    add((column + 1, row + 1), (column, row + 1));
                }
                if !self.is_inside(column - 1, row) {
                    add((column, row + 1), (column, row));
                }
            }
        }

        let mut starts: Vec<(usize, usize)> = edges.keys().copied().collect();
        starts.sort_unstable();
        let mut parts: Vec<(f64, Vec<[f64; 2]>)> = Vec::new();
        for start in starts {
            while let Some(mut next) = edges.get_mut(&start).and_then(Vec::pop) {
                let mut ring = vec![start];
                let mut current = start;
                while next != start {
                    ring.push(next);
                    let heading = (
                        next.0 as i64 - current.0 as i64,
                        next.1 as i64 - current.1 as i64,
                    );
                    let onward = edges
                        .get_mut(&next)
                        .expect("every outline corner has an edge out");
                    // where two cells touch at a corner, the left turn stays on this part
                    let left = (next.0 as i64 - heading.1, next.1 as i64 + heading.0);
                    let index = onward
                        .iter()
                        .position(|to| (to.0 as i64, to.1 as i64) == left)
                        .unwrap_or(0);
                    current = next;
                    next = onward.swap_remove(index);
                }
                let corners: Vec<[f64; 2]> = ring
                    .iter()
                    .map(|&(column, row)| {
                        [
                            self.low[0] + (column as f64 - 1.0) * self.cell,
                            self.low[1] + (row as f64 - 1.0) * self.cell,
                        ]
                    })
                    .collect();
                parts.push((ring_area(&corners), corners));
            }
        }
        let largest = parts
            .iter()
            .fold(0.0, |largest: f64, (area, _)| largest.max(*area));
        parts.sort_by(|(first, _), (second, _)| second.total_cmp(first));
        parts
            .into_iter()
            .filter(|(area, _)| *area >= largest * SMALLEST_PART_FRACTION)
            .map(|(_, corners)| simplified(corners, simplification_tolerance))
            .collect()
    }
}

fn ring_area(ring: &[[f64; 2]]) -> f64 {
    (0..ring.len())
        .map(|index| {
            let ([x, y], [next_x, next_y]) = (ring[index], ring[(index + 1) % ring.len()]);
            (x * next_y - next_x * y) / 2.0
        })
        .sum()
}

fn simplified(corners: Vec<[f64; 2]>, tolerance: f64) -> Vec<[f64; 2]> {
    let mut line: LineString = corners.iter().map(|&[x, y]| (x, y)).collect();
    line.close();
    let simple = line.simplify(tolerance);
    // a closed ring of three corners has four points
    if simple.0.len() < 4 {
        return corners;
    }
    simple.0[..simple.0.len() - 1]
        .iter()
        .map(|point| [point.x, point.y])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outlines(triangles: &[[[f64; 2]; 3]], cell: f64) -> Vec<Vec<[f64; 2]>> {
        let mut grid = FootprintGrid::new([0.0, 0.0], [20.0, 20.0], cell, 1 << 24).unwrap();
        for triangle in triangles {
            grid.cover_triangle(*triangle);
        }
        grid.fill_courtyards();
        grid.outlines(cell)
    }

    fn rectangle(low: [f64; 2], high: [f64; 2]) -> [[[f64; 2]; 3]; 2] {
        [
            [low, [high[0], low[1]], high],
            [low, high, [low[0], high[1]]],
        ]
    }

    #[test]
    fn an_l_shape_is_outlined_and_its_courtyard_is_filled() {
        let cell = 0.01;
        let ring_of_walls: Vec<_> = [
            rectangle([0.0, 0.0], [10.0, 1.0]),
            rectangle([0.0, 9.0], [10.0, 10.0]),
            rectangle([0.0, 1.0], [1.0, 9.0]),
            rectangle([9.0, 1.0], [10.0, 9.0]),
            rectangle([10.0, 0.0], [20.0, 1.0]),
        ]
        .concat();

        let parts = outlines(&ring_of_walls, cell);

        assert_eq!(parts.len(), 1);
        let area = ring_area(&parts[0]);
        assert!((area - 110.0).abs() < 60.0 * 2.0 * cell, "{area}");
        assert_eq!(parts[0].len(), 6, "{:?}", parts[0]);
    }

    #[test]
    fn separate_parts_keep_their_own_outlines_when_they_touch_at_a_corner() {
        let parts = outlines(
            &[
                rectangle([1.0, 1.0], [4.5, 4.5]),
                rectangle([5.5, 5.5], [9.5, 9.5]),
            ]
            .concat(),
            1.0,
        );
        assert_eq!(parts.len(), 2);
        assert!(parts.iter().all(|part| ring_area(part) > 0.0));
    }

    #[test]
    fn a_grid_with_larger_cells_keeps_every_covered_part() {
        let mut grid = FootprintGrid::new([0.0; 2], [20.0; 2], 1.0, 1 << 24).unwrap();
        for corner in 0..10 {
            grid.cover_point([2.0 * corner as f64 + 0.5, 2.0 * corner as f64 + 0.5]);
        }
        grid.cover_point([20.0, 0.5]);
        grid.fill_courtyards();
        assert_eq!(grid.outline_edges(), 11 * 4);

        let larger = grid.with_cells_twice_as_large();

        assert_eq!(larger.cell(), 2.0);
        assert_eq!(larger.outline_edges(), 11 * 4);
        let parts = larger.outlines(0.0);
        assert_eq!(parts.len(), 11);
        assert!(parts.iter().all(|part| ring_area(part) == 4.0));
        assert!(parts.contains(&vec![[20.0, 0.0], [22.0, 0.0], [22.0, 2.0], [20.0, 2.0]]));
    }

    #[test]
    fn a_grid_past_the_cell_limit_is_refused() {
        let refusal = FootprintGrid::new([0.0; 2], [1000.0; 2], 0.001, 1 << 26)
            .err()
            .unwrap();
        assert!(refusal.contains("larger resolution"), "{refusal}");
    }
}
