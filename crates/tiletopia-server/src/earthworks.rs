use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::{Rgba, RgbaImage};
use parry3d_f64::math::Vector;
use parry3d_f64::query::PointQueryWithLocation;
use parry3d_f64::shape::{Polyline, SegmentPointLocation};
use serde::{Deserialize, Serialize};
use tiletopia_core::spatial::{WGS84_A, WGS84_F};

use crate::elevation::METERS_PER_DEG_LAT;
use crate::imagery::encode_png;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesignSide {
    Top,
    Bottom,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Volumes {
    pub cut_cubic_metres: f64,
    pub fill_cubic_metres: f64,
    pub net_cubic_metres: f64,
    pub square_metres: f64,
    pub square_metres_without_ground: f64,
}

impl Volumes {
    pub(crate) fn add_cell(&mut self, cell_square_metres: f64, design_above_ground: Option<f64>) {
        let Some(metres) = design_above_ground else {
            self.square_metres_without_ground += cell_square_metres;
            return;
        };
        self.square_metres += cell_square_metres;
        self.net_cubic_metres += metres * cell_square_metres;
        if metres < 0.0 {
            self.cut_cubic_metres -= metres * cell_square_metres;
        } else {
            self.fill_cubic_metres += metres * cell_square_metres;
        }
    }
}

pub type Triangle = [[f64; 3]; 3];

fn twice_plan_area([a, b, c]: &Triangle) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])
}

fn height_on(triangle: &Triangle, x: f64, y: f64) -> Option<f64> {
    // rounding leaves a center on a shared edge outside both triangles
    const LEAST_WEIGHT: f64 = -1e-9;
    let [a, b, c] = triangle;
    let twice_area = twice_plan_area(triangle);
    let of_b = ((x - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (y - a[1])) / twice_area;
    let of_c = ((b[0] - a[0]) * (y - a[1]) - (x - a[0]) * (b[1] - a[1])) / twice_area;
    let of_a = 1.0 - of_b - of_c;
    (of_a.min(of_b).min(of_c) >= LEAST_WEIGHT).then(|| of_a * a[2] + of_b * b[2] + of_c * c[2])
}

const MOST_CELLS: f64 = 2_000_000.0;
const LEAST_CELL_METRES: f64 = 0.1;

pub struct SurfaceCells {
    pub cell_metres: f64,
    height_of_row_and_column: BTreeMap<(i64, i64), f64>,
}

impl SurfaceCells {
    pub fn of(triangles: &[Triangle], side: DesignSide) -> Self {
        let plan_square_metres: f64 = triangles
            .iter()
            .map(|triangle| twice_plan_area(triangle).abs() / 2.0)
            .sum();
        let cell_metres = (plan_square_metres / MOST_CELLS)
            .sqrt()
            .max(LEAST_CELL_METRES);
        let mut cells = Self {
            cell_metres,
            height_of_row_and_column: BTreeMap::new(),
        };
        for triangle in triangles {
            cells.add(triangle, side);
        }
        cells
    }

    fn centre(&self, index: i64) -> f64 {
        (index as f64 + 0.5) * self.cell_metres
    }

    fn indices_between(&self, metres: impl Iterator<Item = f64>) -> RangeInclusive<i64> {
        let [first, last] = metres.fold([f64::INFINITY, f64::NEG_INFINITY], |[low, high], at| {
            [low.min(at), high.max(at)]
        });
        let index_of = |metres: f64| metres / self.cell_metres - 0.5;
        index_of(first).ceil() as i64..=index_of(last).floor() as i64
    }

    fn rows_of(&self, triangle: &Triangle) -> RangeInclusive<i64> {
        self.indices_between(triangle.iter().map(|corner| corner[1]))
    }

    fn columns_of(&self, triangle: &Triangle, y: f64) -> RangeInclusive<i64> {
        let crossings = (0..3).filter_map(|index| {
            let [from, to] = [triangle[index], triangle[(index + 1) % 3]];
            let along = (y - from[1]) / (to[1] - from[1]);
            (0.0..=1.0)
                .contains(&along)
                .then(|| from[0] + along * (to[0] - from[0]))
        });
        let columns = self.indices_between(crossings);
        // rounding of a crossing can move the first or last column by one, and height_on checks each
        columns.start() - 1..=columns.end() + 1
    }

    fn add(&mut self, triangle: &Triangle, side: DesignSide) {
        if twice_plan_area(triangle) == 0.0 {
            return;
        }
        for row in self.rows_of(triangle) {
            let y = self.centre(row);
            for column in self.columns_of(triangle, y) {
                let Some(height) = height_on(triangle, self.centre(column), y) else {
                    continue;
                };
                self.height_of_row_and_column
                    .entry((row, column))
                    .and_modify(|kept| {
                        *kept = match side {
                            DesignSide::Top => kept.max(height),
                            DesignSide::Bottom => kept.min(height),
                        }
                    })
                    .or_insert(height);
            }
        }
    }

    pub(crate) fn covers(&self, x: f64, y: f64) -> bool {
        let [row, column] = [y, x].map(|metres| (metres / self.cell_metres).floor() as i64);
        self.height_of_row_and_column.contains_key(&(row, column))
    }

    pub fn metres_above(&self, ground: &[Triangle]) -> Vec<Option<f64>> {
        let cells = &self.height_of_row_and_column;
        let (Some((&(first_row, _), _)), Some((&(last_row, _), _))) =
            (cells.first_key_value(), cells.last_key_value())
        else {
            return Vec::new();
        };
        let mut ground_of_cell: BTreeMap<(i64, i64), f64> = BTreeMap::new();
        for triangle in ground {
            if twice_plan_area(triangle) == 0.0 {
                continue;
            }
            let rows = self.rows_of(triangle);
            for row in first_row.max(*rows.start())..=last_row.min(*rows.end()) {
                let y = self.centre(row);
                let columns = self.columns_of(triangle, y);
                if columns.is_empty() {
                    continue;
                }
                for &(_, column) in cells
                    .range((row, *columns.start())..=(row, *columns.end()))
                    .map(|(cell, _)| cell)
                {
                    if let Some(height) = height_on(triangle, self.centre(column), y) {
                        ground_of_cell.insert((row, column), height);
                    }
                }
            }
        }
        cells
            .iter()
            .map(|(cell, height)| Some(height - ground_of_cell.get(cell)?))
            .collect()
    }

    pub fn points(&self) -> impl Iterator<Item = [f64; 3]> + '_ {
        self.height_of_row_and_column
            .iter()
            .map(|(&(row, column), &height)| [self.centre(column), self.centre(row), height])
    }
}

pub(crate) struct CellsBetweenDegrees {
    pub(crate) cell_metres: f64,
    step_degrees: [f64; 2],
    pub(crate) longitudes_and_latitudes: Vec<[f64; 2]>,
}

impl CellsBetweenDegrees {
    pub(crate) fn new([west, south, east, north]: [f64; 4]) -> Self {
        let sides_degrees = [east - west, north - south];
        let sides_metres = [
            sides_degrees[0] * METERS_PER_DEG_LAT * ((south + north) / 2.0).to_radians().cos(),
            sides_degrees[1] * METERS_PER_DEG_LAT,
        ];
        let cell_metres = (sides_metres[0] * sides_metres[1] / MOST_CELLS)
            .sqrt()
            .max(sides_metres[0].max(sides_metres[1]) / MOST_CELLS)
            .max(LEAST_CELL_METRES);
        let [columns, rows] =
            sides_metres.map(|metres| (metres / cell_metres).ceil().max(1.0) as u32);
        let step_degrees = [
            sides_degrees[0] / f64::from(columns),
            sides_degrees[1] / f64::from(rows),
        ];
        let longitudes_and_latitudes = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| [column, row]))
            .map(|[column, row]| {
                [
                    west + (f64::from(column) + 0.5) * step_degrees[0],
                    south + (f64::from(row) + 0.5) * step_degrees[1],
                ]
            })
            .collect();
        Self {
            cell_metres,
            step_degrees,
            longitudes_and_latitudes,
        }
    }

    pub(crate) fn square_metres_at(&self, latitude: f64, height: f64) -> f64 {
        const ECCENTRICITY_SQUARED: f64 = WGS84_F * (2.0 - WGS84_F);
        let (sine, cosine) = latitude.to_radians().sin_cos();
        let under_root = 1.0 - ECCENTRICITY_SQUARED * sine * sine;
        let east_radius = WGS84_A / under_root.sqrt();
        let north_radius = east_radius * (1.0 - ECCENTRICITY_SQUARED) / under_root;
        let [east, north] = self.step_degrees.map(f64::to_radians);
        (east_radius + height) * cosine * east * (north_radius + height) * north
    }
}

pub struct Road {
    line: Polyline,
    distances: Vec<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlaceAlongRoad {
    At(f64),
    PastAnEnd,
}

impl Road {
    pub fn new(plan: &[[f64; 2]], distances: Vec<f64>) -> Option<Self> {
        if plan.len() < 2 || plan.len() != distances.len() {
            return None;
        }
        let vertices = plan.iter().map(|[x, y]| Vector::new(*x, *y, 0.0)).collect();
        Some(Self {
            line: Polyline::new(vertices, None),
            distances,
        })
    }

    pub fn length(&self) -> f64 {
        self.distances[self.distances.len() - 1]
    }

    pub fn place_of(&self, [x, y]: [f64; 2]) -> PlaceAlongRoad {
        let (_, (segment, location)) = self
            .line
            .project_local_point_and_get_location(Vector::new(x, y, 0.0), false);
        let segment = segment as usize;
        let last_segment = self.distances.len() - 2;
        let along = match location {
            SegmentPointLocation::OnVertex(0) if segment == 0 => return PlaceAlongRoad::PastAnEnd,
            SegmentPointLocation::OnVertex(1) if segment == last_segment => {
                return PlaceAlongRoad::PastAnEnd;
            }
            SegmentPointLocation::OnVertex(vertex) => f64::from(vertex),
            SegmentPointLocation::OnEdge([_, of_second]) => of_second,
        };
        let [from, to] = [self.distances[segment], self.distances[segment + 1]];
        PlaceAlongRoad::At(from + along * (to - from))
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Interval {
    pub from: f64,
    pub to: f64,
    #[serde(flatten)]
    pub volumes: Volumes,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Earthworks {
    pub cell_metres: f64,
    pub total: Volumes,
    pub intervals: Vec<Interval>,
    pub past_the_ends: Volumes,
}

pub struct Intervals<'a> {
    pub road: &'a Road,
    pub metres: f64,
}

pub fn earthworks_of(
    design: &SurfaceCells,
    design_above_ground: &[Option<f64>],
    along: Option<Intervals<'_>>,
) -> Earthworks {
    let cell_square_metres = design.cell_metres * design.cell_metres;
    let mut intervals: Vec<Interval> = along.as_ref().map_or_else(Vec::new, |along| {
        let length = along.road.length();
        (0..(length / along.metres).ceil() as usize)
            .map(|index| Interval {
                from: index as f64 * along.metres,
                to: ((index + 1) as f64 * along.metres).min(length),
                volumes: Volumes::default(),
            })
            .collect()
    });
    let mut total = Volumes::default();
    let mut past_the_ends = Volumes::default();
    for ([x, y, _], &metres) in design.points().zip(design_above_ground) {
        total.add_cell(cell_square_metres, metres);
        let Some(along) = &along else {
            continue;
        };
        let volumes = match along.road.place_of([x, y]) {
            PlaceAlongRoad::PastAnEnd => &mut past_the_ends,
            PlaceAlongRoad::At(distance) => {
                let last = intervals.len() - 1;
                let index = ((distance / along.metres) as usize).min(last);
                &mut intervals[index].volumes
            }
        };
        volumes.add_cell(cell_square_metres, metres);
    }
    Earthworks {
        cell_metres: design.cell_metres,
        total,
        intervals,
        past_the_ends,
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CutAndFillImage {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
    pub darkest_metres: f64,
    pub png_base64: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EarthworksAnswer {
    #[serde(flatten)]
    pub earthworks: Earthworks,
    pub ground_square_metres_without_design: Option<f64>,
    pub vertical_crs_warning: Option<String>,
    pub image: CutAndFillImage,
}

pub(crate) fn cut_or_fill_color(share_of_darkest: f64) -> Rgba<u8> {
    let faded = (255.0 * (1.0 - share_of_darkest.abs())).round() as u8;
    if share_of_darkest < 0.0 {
        Rgba([255, faded, faded, 255])
    } else {
        Rgba([faded, faded, 255, 255])
    }
}

const MOST_IMAGE_PIXELS_A_SIDE: f64 = 4096.0;

pub fn cut_and_fill_image(
    longitudes_and_latitudes: &[[f64; 2]],
    design_above_ground: &[Option<f64>],
    cell_metres: f64,
) -> CutAndFillImage {
    let bounds = |axis: usize| {
        (longitudes_and_latitudes.iter().map(|place| place[axis])).fold(
            [f64::INFINITY, f64::NEG_INFINITY],
            |[low, high], degrees| [low.min(degrees), high.max(degrees)],
        )
    };
    let [[west, east], [south, north]] = [bounds(0), bounds(1)];
    let metres_per_degree = [
        METERS_PER_DEG_LAT * ((south + north) / 2.0).to_radians().cos(),
        METERS_PER_DEG_LAT,
    ];
    let longest_side_metres =
        ((east - west) * metres_per_degree[0]).max((north - south) * metres_per_degree[1]);
    // a square narrower than the diagonal of a cell can lie between the cell centers
    let pixel_metres = (cell_metres * std::f64::consts::SQRT_2)
        .max(longest_side_metres / (MOST_IMAGE_PIXELS_A_SIDE - 1.0));
    let pixel_degrees = metres_per_degree.map(|metres| pixel_metres / metres);
    let [west, north] = [
        west - pixel_degrees[0] / 2.0,
        north + pixel_degrees[1] / 2.0,
    ];
    let pixel_of = |[longitude, latitude]: [f64; 2]| {
        (
            ((longitude - west) / pixel_degrees[0]) as u32,
            ((north - latitude) / pixel_degrees[1]) as u32,
        )
    };

    let mut sum_and_count_of_pixel: BTreeMap<(u32, u32), (f64, f64)> = BTreeMap::new();
    for (&place, metres) in longitudes_and_latitudes.iter().zip(design_above_ground) {
        if let Some(metres) = metres {
            let (sum, count) = sum_and_count_of_pixel.entry(pixel_of(place)).or_default();
            *sum += metres;
            *count += 1.0;
        }
    }
    let darkest_metres = (sum_and_count_of_pixel.values())
        .map(|(sum, count)| (sum / count).abs())
        .fold(0.0, f64::max);

    let (last_column, last_row) = pixel_of([east, south]);
    let mut image = RgbaImage::new(last_column + 1, last_row + 1);
    for ((column, row), (sum, count)) in sum_and_count_of_pixel {
        let share_of_darkest = if darkest_metres > 0.0 {
            sum / count / darkest_metres
        } else {
            0.0
        };
        image.put_pixel(column, row, cut_or_fill_color(share_of_darkest));
    }
    CutAndFillImage {
        west,
        south: north - f64::from(image.height()) * pixel_degrees[1],
        east: west + f64::from(image.width()) * pixel_degrees[0],
        north,
        darkest_metres,
        png_base64: STANDARD.encode(encode_png(&image)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plate(
        [west, east]: [f64; 2],
        [south, north]: [f64; 2],
        height: impl Fn(f64) -> f64,
    ) -> [Triangle; 2] {
        let corner = |x: f64, y: f64| [x, y, height(x)];
        let [a, b, c, d] = [
            corner(west, south),
            corner(east, south),
            corner(east, north),
            corner(west, north),
        ];
        [[a, b, c], [a, c, d]]
    }

    fn above_level_ground(design: &SurfaceCells) -> Vec<Option<f64>> {
        design.points().map(|[_, _, z]| Some(z)).collect()
    }

    fn near(found: f64, expected: f64) {
        assert!(
            (found - expected).abs() <= 0.002 * expected.abs().max(1.0),
            "{found} is not {expected}"
        );
    }

    fn straight_road() -> Road {
        Road::new(
            &[[0.0, 0.0], [30.0, 0.0], [60.0, 0.0]],
            vec![0.0, 30.0, 60.0],
        )
        .unwrap()
    }

    #[test]
    fn a_ramp_through_level_ground_is_half_cut_and_half_fill() {
        let ramp = plate([0.0, 60.0], [-5.0, 5.0], |x| (x - 30.0) / 10.0);
        let design = SurfaceCells::of(&ramp, DesignSide::Top);
        let road = straight_road();
        let along = Intervals {
            road: &road,
            metres: 20.0,
        };
        let found = earthworks_of(&design, &above_level_ground(&design), Some(along));

        // each half is a wedge 30 m long, 10 m wide and 3 m high at its end
        near(found.total.cut_cubic_metres, 450.0);
        near(found.total.fill_cubic_metres, 450.0);
        near(found.total.net_cubic_metres, 0.0);
        near(found.intervals[0].volumes.net_cubic_metres, -400.0);
        near(found.total.square_metres, 600.0);
        let of_intervals: Vec<[f64; 2]> = found
            .intervals
            .iter()
            .map(|interval| {
                [
                    interval.volumes.cut_cubic_metres,
                    interval.volumes.fill_cubic_metres,
                ]
            })
            .collect();
        for (found, expected) in of_intervals
            .iter()
            .zip([[400.0, 0.0], [50.0, 50.0], [0.0, 400.0]])
        {
            near(found[0], expected[0]);
            near(found[1], expected[1]);
        }
        assert_eq!(found.past_the_ends, Volumes::default());
    }

    #[test]
    fn a_slab_counts_from_the_side_that_is_asked_for() {
        let slab: Vec<Triangle> = [1.0, 3.0]
            .into_iter()
            .flat_map(|height| plate([0.0, 10.0], [0.0, 10.0], move |_| height))
            .collect();
        for (side, cubic_metres) in [(DesignSide::Bottom, 100.0), (DesignSide::Top, 300.0)] {
            let design = SurfaceCells::of(&slab, side);
            let found = earthworks_of(&design, &above_level_ground(&design), None);
            near(found.total.fill_cubic_metres, cubic_metres);
        }
    }

    #[test]
    fn design_without_ground_below_adds_area_and_no_volume() {
        let design = SurfaceCells::of(
            &plate([0.0, 10.0], [0.0, 10.0], |_| 2.0),
            DesignSide::Bottom,
        );
        let ground_in_the_west: Vec<Option<f64>> = design
            .points()
            .map(|[x, _, z]| (x < 4.0).then_some(z))
            .collect();
        let found = earthworks_of(&design, &ground_in_the_west, None);
        near(found.total.fill_cubic_metres, 80.0);
        near(found.total.square_metres, 40.0);
        near(found.total.square_metres_without_ground, 60.0);
    }

    #[test]
    fn a_plate_is_cut_and_filled_against_a_ground_that_is_triangles() {
        let design = SurfaceCells::of(&plate([0.0, 60.0], [-5.0, 5.0], |_| 2.0), DesignSide::Top);
        // the ground rises from 0 at x = 0 to 4 at x = 40, and ends there
        let ground = plate([-1000.0, 40.0], [-900.0, 1100.0], |x| x / 10.0);

        let above_ground = design.metres_above(&ground);

        let found = earthworks_of(&design, &above_ground, None).total;
        // each wedge is 20 m long, 10 m wide and 2 m high at its end
        near(found.fill_cubic_metres, 200.0);
        near(found.cut_cubic_metres, 200.0);
        near(found.square_metres, 400.0);
        near(found.square_metres_without_ground, 200.0);
    }

    #[test]
    fn a_thin_diagonal_triangle_has_the_area_of_its_cells() {
        let sliver: Triangle = [[0.0, 0.0, 1.0], [300.0, 200.0, 1.0], [300.0, 202.0, 1.0]];
        let design = SurfaceCells::of(&[sliver], DesignSide::Top);
        let found = earthworks_of(&design, &above_level_ground(&design), None).total;
        near(found.square_metres, 300.0);
    }

    #[test]
    fn design_past_the_end_of_the_road_is_in_no_interval() {
        let design = SurfaceCells::of(
            &plate([50.0, 70.0], [-5.0, 5.0], |_| 1.0),
            DesignSide::Bottom,
        );
        let road = straight_road();
        let along = Intervals {
            road: &road,
            metres: 25.0,
        };
        let found = earthworks_of(&design, &above_level_ground(&design), Some(along));
        near(found.intervals[2].volumes.fill_cubic_metres, 100.0);
        assert_eq!(found.intervals[2].to, 60.0);
        near(found.past_the_ends.fill_cubic_metres, 100.0);
    }

    #[test]
    fn the_image_is_red_in_the_west_where_the_ramp_cuts_and_blue_where_it_fills() {
        let ramp = plate([0.0, 60.0], [-5.0, 5.0], |x| (x - 30.0) / 10.0);
        let design = SurfaceCells::of(&ramp, DesignSide::Top);
        let degrees: Vec<[f64; 2]> = design
            .points()
            .map(|[x, y, _]| [10.0 + x / METERS_PER_DEG_LAT, y / METERS_PER_DEG_LAT])
            .collect();
        let mut above_ground = above_level_ground(&design);
        let without_ground = 40.0..45.0;
        for ([x, _, _], metres) in design.points().zip(&mut above_ground) {
            if without_ground.contains(&x) {
                *metres = None;
            }
        }

        let found = cut_and_fill_image(&degrees, &above_ground, design.cell_metres);

        near(found.darkest_metres, 3.0);
        let pixel_metres = design.cell_metres * std::f64::consts::SQRT_2;
        for (degrees, metres) in [
            (found.east - found.west, 60.0),
            (found.north - found.south, 10.0),
        ] {
            let difference = degrees * METERS_PER_DEG_LAT - metres;
            assert!(difference.abs() <= pixel_metres, "{difference}");
        }
        let png = STANDARD.decode(&found.png_base64).unwrap();
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        let middle_row = image.height() / 2;
        let at = |x: f64| {
            let column = (x / 60.0 * f64::from(image.width())) as u32;
            image.get_pixel(column, middle_row).0
        };
        let [red, faded, _, alpha] = at(15.0);
        assert_eq!([red, alpha], [255, 255]);
        assert!((125..=130).contains(&faded), "{faded}");
        assert_eq!(at(59.8)[2..], [255, 255]);
        assert!(at(59.8)[0] < 5);
        assert_eq!(at(42.0)[3], 0);
        let transparent = (image.enumerate_pixels())
            .filter(|(column, _, pixel)| {
                let x = f64::from(*column) / f64::from(image.width()) * 60.0;
                pixel.0[3] == 0 && !(39.5..45.5).contains(&x)
            })
            .count();
        assert_eq!(transparent, 0);
    }
}
