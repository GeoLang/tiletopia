use std::collections::BTreeSet;
use std::ops::Range;

use geoplumb::Bbox;
use serde::de::{self, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};

use super::cells::{CellPosition, CellRaster, LonLat};
use super::turns::Turns;
use crate::raster_ops::Refusal;

#[derive(Clone, Copy)]
pub(super) struct Position(LonLat);

impl<'de> Deserialize<'de> for Position {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Position, D::Error> {
        struct LonLatVisitor;

        impl<'de> Visitor<'de> for LonLatVisitor {
            type Value = Position;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a position [longitude, latitude]")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<Position, A::Error> {
                let missing = |length| de::Error::invalid_length(length, &self);
                let longitude = values.next_element()?.ok_or_else(|| missing(0))?;
                let latitude = values.next_element()?.ok_or_else(|| missing(1))?;
                // a position can have a height too
                while values.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Position([longitude, latitude]))
            }
        }

        deserializer.deserialize_seq(LonLatVisitor)
    }
}

pub(super) type Ring = Vec<Position>;

#[derive(Deserialize)]
#[serde(tag = "type", content = "coordinates")]
pub(super) enum AreaGeometry {
    Polygon(Vec<Ring>),
    MultiPolygon(Vec<Vec<Ring>>),
}

pub(super) fn is_on_the_globe([longitude, latitude]: LonLat) -> bool {
    longitude.abs() <= 180.0 && latitude.abs() <= 90.0
}

impl AreaGeometry {
    fn rings(&self) -> impl Iterator<Item = &Ring> {
        match self {
            AreaGeometry::Polygon(rings) => std::slice::from_ref(rings),
            AreaGeometry::MultiPolygon(polygons) => polygons.as_slice(),
        }
        .iter()
        .flatten()
    }

    pub(super) fn positions(&self) -> usize {
        self.rings().map(Vec::len).sum()
    }

    pub(super) fn is_on_the_globe(&self) -> bool {
        self.rings()
            .flatten()
            .all(|position| is_on_the_globe(position.0))
    }

    pub(super) fn bounds(&self) -> Option<Bbox> {
        self.rings()
            .flatten()
            .map(|Position([x, y])| Bbox::new(*x, *y, *x, *y))
            .reduce(|left, right| left.union(&right))
    }
}

fn clipped(ring: Vec<LonLat>, axis: usize, limit: f64, keeps_larger: bool) -> Vec<LonLat> {
    let is_inside = |place: &LonLat| match keeps_larger {
        true => place[axis] >= limit,
        false => place[axis] <= limit,
    };
    let mut kept = Vec::with_capacity(ring.len());
    for (index, end) in ring.iter().enumerate() {
        let start = ring[(index + ring.len() - 1) % ring.len()];
        if is_inside(&start) != is_inside(end) {
            let part = (limit - start[axis]) / (end[axis] - start[axis]);
            let mut crossing = [0, 1].map(|axis| start[axis] + part * (end[axis] - start[axis]));
            crossing[axis] = limit;
            kept.push(crossing);
        }
        if is_inside(end) {
            kept.push(*end);
        }
    }
    kept
}

// a straight line in degrees is a curve in metres, by 3 mm over this length
const LONGEST_STRAIGHT_DEGREES: f64 = 0.005;
const MOST_CORNERS_IN_CELLS: usize = 1_000_000;

// cells of one row, from the first column up to but without the last
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct RowSpan {
    pub(super) row: u32,
    pub(super) start: u32,
    pub(super) end: u32,
}

const TOO_DETAILED: &str = "its outline is too detailed for this raster: simplify it";

fn cells_inside(
    rings: &[Vec<CellPosition>],
    columns: usize,
    rows: usize,
) -> Result<Vec<RowSpan>, String> {
    let mut crossings: Vec<(u32, f64)> = Vec::new();
    for ring in rings {
        for (index, end) in ring.iter().enumerate() {
            let start = ring[(index + ring.len() - 1) % ring.len()];
            let (upper, lower) = match start[1] <= end[1] {
                true => (start, *end),
                false => (*end, start),
            };
            // rows whose centre is at or below the upper end and above the lower end
            let centre_from = |position: f64| (position - 0.5).ceil().clamp(0.0, rows as f64);
            let (first, last) = (centre_from(upper[1]), centre_from(lower[1]));
            if crossings.len() + (last - first) as usize > MOST_CORNERS_IN_CELLS {
                return Err(TOO_DETAILED.to_string());
            }
            for row in first as u32..last as u32 {
                let part = (f64::from(row) + 0.5 - upper[1]) / (lower[1] - upper[1]);
                crossings.push((row, upper[0] + part * (lower[0] - upper[0])));
            }
        }
    }
    crossings.sort_by(|left, right| left.0.cmp(&right.0).then(left.1.total_cmp(&right.1)));
    let first_centre_from =
        |position: f64| (position - 0.5).ceil().clamp(0.0, columns as f64) as u32;
    let spans = crossings.as_chunks::<2>().0.iter().map(|[enter, leave]| {
        debug_assert_eq!(enter.0, leave.0);
        RowSpan {
            row: enter.0,
            start: first_centre_from(enter.1),
            end: first_centre_from(leave.1),
        }
    });
    Ok(spans.filter(|span| span.start < span.end).collect())
}

pub(super) async fn rings_in_cells(
    area: &AreaGeometry,
    raster: &CellRaster,
    turns: &mut Turns,
    refuse: impl Fn(String) -> Refusal,
) -> Result<Vec<Vec<CellPosition>>, Refusal> {
    let around = raster.degrees();
    let mut corners = 0;
    let mut rings = Vec::new();
    for ring in area.rings() {
        let mut ring: Vec<LonLat> = ring.iter().map(|position| position.0).collect();
        for (axis, least, most) in [
            (0, around.min_x, around.max_x),
            (1, around.min_y, around.max_y),
        ] {
            ring = clipped(ring, axis, least, true);
            ring = clipped(ring, axis, most, false);
        }
        let mut in_cells = Vec::with_capacity(ring.len());
        for (index, end) in ring.iter().enumerate() {
            turns.give_way().await?;
            let start = ring[(index + ring.len() - 1) % ring.len()];
            let length = (end[0] - start[0]).abs().max((end[1] - start[1]).abs());
            let pieces = (length / LONGEST_STRAIGHT_DEGREES).ceil().max(1.0) as usize;
            corners += pieces;
            if corners > MOST_CORNERS_IN_CELLS {
                return Err(refuse(TOO_DETAILED.to_string()));
            }
            for piece in 1..=pieces {
                let part = piece as f64 / pieces as f64;
                let place = [0, 1].map(|axis| start[axis] + part * (end[axis] - start[axis]));
                in_cells.push(raster.position(place).map_err(&refuse)?);
            }
        }
        rings.push(in_cells);
    }
    Ok(rings)
}

pub(super) struct Zone {
    // by row and then by column
    spans: Vec<RowSpan>,
}

pub(super) struct SpansOfBlock<'a> {
    spans: &'a [RowSpan],
    columns: Range<usize>,
    first_row: usize,
    width: usize,
}

impl SpansOfBlock<'_> {
    // indexes into the cells of the block
    pub(super) fn runs(&self) -> impl Iterator<Item = Range<usize>> {
        self.spans.iter().filter_map(|span| {
            let start = (span.start as usize).max(self.columns.start);
            let end = (span.end as usize).min(self.columns.end);
            let row_start = (span.row as usize - self.first_row) * self.width;
            (start < end).then(|| {
                row_start + start - self.columns.start..row_start + end - self.columns.start
            })
        })
    }
}

impl Zone {
    pub(super) fn new(rings: &[Vec<CellPosition>], raster: &CellRaster) -> Result<Zone, String> {
        Ok(Zone {
            spans: cells_inside(rings, raster.columns, raster.rows)?,
        })
    }

    pub(super) fn row_spans(&self) -> usize {
        self.spans.len()
    }

    pub(super) fn cells(&self) -> u64 {
        self.spans
            .iter()
            .map(|span| u64::from(span.end - span.start))
            .sum()
    }

    pub(super) fn first_cell(&self) -> Option<(u32, u32)> {
        self.spans.first().map(|span| (span.row, span.start))
    }

    // column and row of each block with a cell of the zone, the upper blocks first
    pub(super) fn blocks(&self, raster: &CellRaster) -> Vec<(usize, usize)> {
        let mut blocks = Vec::new();
        for spans in self.spans.chunk_by(|left, right| {
            left.row as usize / raster.block_rows == right.row as usize / raster.block_rows
        }) {
            let row = spans[0].row as usize / raster.block_rows;
            let columns: BTreeSet<usize> = spans
                .iter()
                .flat_map(|span| {
                    span.start as usize / raster.block_columns
                        ..=(span.end as usize - 1) / raster.block_columns
                })
                .collect();
            blocks.extend(columns.into_iter().map(|column| (column, row)));
        }
        blocks
    }

    pub(super) fn spans_of_block(
        &self,
        raster: &CellRaster,
        (column, row): (usize, usize),
    ) -> SpansOfBlock<'_> {
        let first_row = row * raster.block_rows;
        let first_column = column * raster.block_columns;
        let columns = first_column..(first_column + raster.block_columns).min(raster.columns);
        let start = self
            .spans
            .partition_point(|span| (span.row as usize) < first_row);
        let end = self
            .spans
            .partition_point(|span| (span.row as usize) < first_row + raster.block_rows);
        SpansOfBlock {
            spans: &self.spans[start..end],
            width: columns.len(),
            columns,
            first_row,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(rings: &[Vec<CellPosition>]) -> Vec<(u32, u32, u32)> {
        cells_inside(rings, 6, 4)
            .unwrap()
            .iter()
            .map(|span| (span.row, span.start, span.end))
            .collect()
    }

    fn rectangle(left: f64, top: f64, right: f64, bottom: f64) -> Vec<CellPosition> {
        vec![[left, top], [right, top], [right, bottom], [left, bottom]]
    }

    #[test]
    fn a_cell_belongs_to_a_polygon_when_its_centre_is_inside() {
        assert_eq!(spans(&[rectangle(0.6, 0.4, 3.6, 1.4)]), [(0, 1, 4)]);
        // a centre on the edge of two neighbours is in one of them
        let left = spans(&[rectangle(0.0, 0.5, 2.5, 2.5)]);
        let right = spans(&[rectangle(2.5, 0.5, 9.0, 2.5)]);
        assert_eq!(left, [(0, 0, 2), (1, 0, 2)]);
        assert_eq!(right, [(0, 2, 6), (1, 2, 6)]);
        assert_eq!(spans(&[rectangle(1.6, 1.6, 2.4, 2.4)]), []);
    }

    #[test]
    fn a_hole_is_left_out() {
        let rings = [rectangle(0.0, 0.0, 6.0, 3.0), rectangle(2.0, 1.0, 4.0, 2.0)];
        assert_eq!(spans(&rings), [(0, 0, 6), (1, 0, 2), (1, 4, 6), (2, 0, 6)]);
    }

    #[test]
    fn clipping_keeps_the_part_on_the_named_side() {
        let square = vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]];
        let right = clipped(square, 0, 3.0, true);
        assert_eq!(right, [[3.0, 0.0], [4.0, 0.0], [4.0, 4.0], [3.0, 4.0]]);
        assert!(clipped(right, 1, -1.0, false).is_empty());
    }

    #[test]
    fn positions_with_heights_are_read_and_other_geometries_are_not() {
        let area: AreaGeometry = serde_json::from_str(
            r#"{"type": "Polygon", "coordinates": [[[1, 2, 300], [3, 4], [5, 6]]]}"#,
        )
        .unwrap();
        assert_eq!(area.positions(), 3);
        let point = r#"{"type": "Point", "coordinates": [1, 2]}"#;
        assert!(serde_json::from_str::<AreaGeometry>(point).is_err());
    }
}
