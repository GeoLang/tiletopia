use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::post;
use axum::{Extension, Router, middleware};
use geoplumb::export::{COG_TILE_PX, overview_levels};
use nubis_core::{GridWindow, Point3, PointCloud, SplineSettings, idw_window, spline_with_tension};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use terrano_core::{CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog};
use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};

use crate::audit::AuditedResource;
use crate::db::ModelPlacement;
use crate::elevation::on_the_globe;
use crate::kriging::{BATCH, Kriging, Variogram, VariogramSummary};
use crate::past_disconnect::run_past_disconnect;
use crate::photogrammetry::placement::utm_epsg_at;
use crate::raster_ops::{
    LONGEST_ESTIMATED_RUN, NewResult, Refusal, ResultGrid, StartedOp, StoredJob, StoredWork,
    checked_name, refuse_other_systems, submit,
};
use crate::{AppState, AssetType, users};

pub fn surface_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/surfaces", post(make_surface))
        .layer(middleware::from_fn(users::require_editor))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Method {
    Kriging,
    KrigingVariance,
    InverseDistance,
    Spline,
}

const DISTANCE_POWER: f64 = 2.0;
// the spline refits for each point left out, from the points that shape it there
const MOST_REFITS: usize = 200;
const REFIT_POINTS: usize = 300;

impl Method {
    fn title(self) -> &'static str {
        match self {
            Method::Kriging => "Kriging",
            Method::KrigingVariance => "Kriging variance",
            Method::InverseDistance => "Inverse distance",
            Method::Spline => "Spline",
        }
    }

    fn is_kriging(self) -> bool {
        matches!(self, Method::Kriging | Method::KrigingVariance)
    }

    fn fewest_points(self) -> usize {
        if self.is_kriging() { 10 } else { 3 }
    }

    fn most_points(self) -> usize {
        if self.is_kriging() { 2_000 } else { 10_000 }
    }

    fn cost(self, points: usize) -> Cost {
        let count = points as f64;
        let factor = 1.5e-10 * count.powi(3);
        let errors_of_all = 1.5e-10 * count.powi(3);
        match self {
            Method::Kriging => Cost {
                one_processor: factor,
                shared: errors_of_all,
                shared_per_cell: 1.8e-8 * count,
            },
            Method::KrigingVariance => Cost {
                one_processor: factor,
                shared: errors_of_all,
                shared_per_cell: 2.4e-8 * count + 1.6e-10 * count.powi(2),
            },
            Method::InverseDistance => Cost {
                one_processor: 0.0,
                shared: 7e-8 * count.powi(2),
                shared_per_cell: 2.6e-8 * count,
            },
            Method::Spline => Cost {
                one_processor: 5.0,
                shared: 4e-4 * count,
                shared_per_cell: 8e-6,
            },
        }
    }
}

// seconds on one of the slower processors of a DGX Spark
struct Cost {
    one_processor: f64,
    shared: f64,
    shared_per_cell: f64,
}

impl Cost {
    fn most_cells(&self) -> f64 {
        let processors = std::thread::available_parallelism().map_or(1, |count| count.get());
        let shared = (LONGEST_ESTIMATED_RUN.as_secs_f64() - self.one_processor) * processors as f64
            - self.shared;
        (shared / self.shared_per_cell).max(0.0)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SurfaceBody {
    points: Vec<[f64; 3]>,
    method: Method,
    cell_size: Option<f64>,
    name: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Surface {
    method: Method,
    // metres in the UTM zone from the grid's south-west corner, and the value
    points: Vec<[f64; 3]>,
    averaged_points: usize,
    epsg: u32,
    west: f64,
    south: f64,
    cell_size: f64,
    columns: usize,
    rows: usize,
}

const LONGEST_SIDE_METRES: f64 = 1_000_000.0;
const LATITUDES_OF_UTM: std::ops::RangeInclusive<f64> = -80.0..=84.0;
const CELLS_ALONG_THE_LONGEST_SIDE: f64 = 500.0;
const FEWEST_CELLS_ALONG_THE_SHORTEST_SIDE: f64 = 10.0;
const MOST_CELLS: f64 = 16_777_216.0;

struct DistinctPoints {
    points: Vec<[f64; 3]>,
    averaged: usize,
}

fn distinct(points: &[[f64; 3]]) -> DistinctPoints {
    // a tenth of a millimetre on the ground
    const PLACES_PER_DEGREE: f64 = 1e9;
    let mut index_of_place = HashMap::with_capacity(points.len());
    let mut sums: Vec<([f64; 2], f64, f64)> = Vec::with_capacity(points.len());
    for &[longitude, latitude, value] in points {
        let place = [longitude, latitude].map(|degrees| (degrees * PLACES_PER_DEGREE) as i64);
        let index = *index_of_place.entry(place).or_insert(sums.len());
        if index == sums.len() {
            sums.push(([longitude, latitude], 0.0, 0.0));
        }
        sums[index].1 += value;
        sums[index].2 += 1.0;
    }
    DistinctPoints {
        averaged: points.len() - sums.len(),
        points: sums
            .into_iter()
            .map(|([longitude, latitude], sum, count)| [longitude, latitude, sum / count])
            .collect(),
    }
}

fn bounds(points: &[[f64; 3]]) -> [[f64; 2]; 2] {
    [0, 1].map(|axis| {
        points
            .iter()
            .fold([f64::INFINITY, f64::NEG_INFINITY], |[low, high], point| {
                [low.min(point[axis]), high.max(point[axis])]
            })
    })
}

fn are_on_one_line(points: &[[f64; 3]]) -> bool {
    const NARROWEST_SHARE: f64 = 0.002;
    let count = points.len() as f64;
    let mean = |axis: usize| points.iter().map(|point| point[axis]).sum::<f64>() / count;
    let (mean_x, mean_y) = (mean(0), mean(1));
    let [xx, yy, xy] = points.iter().fold([0.0; 3], |[xx, yy, xy], [x, y, _]| {
        let (x, y) = (x - mean_x, y - mean_y);
        [xx + x * x, yy + y * y, xy + x * y]
    });
    let spread = (xx - yy).hypot(2.0 * xy);
    let (across, along) = ((xx + yy - spread).max(0.0), xx + yy + spread);
    across <= along * NARROWEST_SHARE.powi(2)
}

fn rounded_up(metres: f64) -> f64 {
    let step = 10f64.powi(metres.log10().floor() as i32 - 1);
    // dividing by a whole number keeps 0.0012 from being 0.0012000000000000001
    let steps = (metres / step - 1e-9).ceil();
    if step < 1.0 {
        steps / (1.0 / step).round()
    } else {
        steps * step
    }
}

fn refuse(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, reason)
}

impl Surface {
    fn checked(
        points: &[[f64; 3]],
        method: Method,
        cell_size: Option<f64>,
    ) -> Result<Surface, Refusal> {
        let (title, most) = (method.title(), method.most_points());
        if points.len() > most {
            let other_methods = match method.is_kriging() {
                true => ", inverse distance and the spline take 10000",
                false => "",
            };
            return Err(refuse(format!(
                "{title} takes at most {most} points{other_methods}, and there are {}. Use a layer with fewer points.",
                points.len()
            )));
        }
        if let Some([longitude, latitude, _]) = points
            .iter()
            .find(|[longitude, latitude, _]| !on_the_globe(*longitude, *latitude))
        {
            return Err(refuse(format!(
                "{longitude}, {latitude} is not a longitude and latitude."
            )));
        }
        let DistinctPoints { points, averaged } = distinct(points);
        if points.len() < method.fewest_points() {
            return Err(refuse(format!(
                "{title} needs at least {} points at different places with a number, and there are {}.",
                method.fewest_points(),
                points.len()
            )));
        }
        let first_value = points[0][2];
        if points.iter().all(|point| point[2] == first_value) {
            return Err(refuse(format!(
                "All {} points have the value {first_value}, so there is no surface to compute.",
                points.len()
            )));
        }

        let [[west, east], [south, north]] = bounds(&points);
        if east - west > 180.0 {
            return Err(refuse(
                "The points are on both sides of 180 degrees of longitude. Use the points of one side.",
            ));
        }
        if !LATITUDES_OF_UTM.contains(&south) || !LATITUDES_OF_UTM.contains(&north) {
            return Err(refuse(
                "A surface is computed in a UTM zone, and these end at 80 degrees south and 84 degrees north.",
            ));
        }
        let epsg = utm_epsg_at((west + east) / 2.0, (south + north) / 2.0);
        let unprojected = |_| refuse("The points could not be converted to metres.");
        let to_utm = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(epsg))
            .route()
            .map_err(unprojected)?;
        let mut points = points
            .into_iter()
            .map(|[x, y, value]| {
                let placed = to_utm
                    .apply(Coord3D { x, y, z: 0.0 })
                    .map_err(unprojected)?;
                Ok([placed.x, placed.y, value])
            })
            .collect::<Result<Vec<_>, Refusal>>()?;
        let [[west, east], [south, north]] = bounds(&points);
        let (longest, shortest) = (
            (east - west).max(north - south),
            (east - west).min(north - south),
        );
        if longest > LONGEST_SIDE_METRES {
            return Err(refuse(format!(
                "The points are {:.0} km apart, and the most for a surface is {:.0} km.",
                longest / 1000.0,
                LONGEST_SIDE_METRES / 1000.0
            )));
        }
        if are_on_one_line(&points) {
            return Err(refuse(
                "The points are on one line. A surface needs points that are spread over an area.",
            ));
        }

        let cells_at = |cell_size: f64| ((east - west) / cell_size) * ((north - south) / cell_size);
        let most_cells = method.cost(points.len()).most_cells().min(MOST_CELLS);
        let finest = rounded_up(((east - west) * (north - south) / most_cells).sqrt());
        let cell_size = cell_size.unwrap_or_else(|| {
            rounded_up(
                (longest / CELLS_ALONG_THE_LONGEST_SIDE)
                    .min(shortest / FEWEST_CELLS_ALONG_THE_SHORTEST_SIDE),
            )
            .max(finest)
        });
        if !(cell_size > 0.0 && cell_size < shortest) {
            return Err(refuse(format!(
                "The cell size has to be above 0 and below {shortest:.1} m, the shorter side of the area with the points."
            )));
        }
        if cells_at(cell_size) > most_cells * (1.0 + 1e-6) {
            return Err(Refusal {
                finest_cell_size: Some(finest),
                ..refuse(format!(
                    "{title} of {} points onto {:.1} million cells takes too long. The finest cell size that fits is {finest} m.",
                    points.len(),
                    cells_at(cell_size) / 1e6
                ))
            });
        }

        let [west, south] = [west, south].map(|edge| (edge / cell_size).floor() * cell_size);
        for point in &mut points {
            point[0] -= west;
            point[1] -= south;
        }
        let surface = Surface {
            method,
            points,
            averaged_points: averaged,
            epsg,
            west,
            south,
            cell_size,
            columns: ((east - west) / cell_size).ceil() as usize,
            rows: ((north - south) / cell_size).ceil() as usize,
        };
        if method.is_kriging() {
            Variogram::fitted_to(&surface.cloud()).map_err(refuse)?;
        }
        Ok(surface)
    }

    fn memory_bytes(&self) -> u64 {
        const PROGRAM: u64 = 64 << 20;
        let cells = (self.columns * self.rows) as u64;
        let matrix = if self.method.is_kriging() {
            8 * (self.points.len() as u64).pow(2)
        } else {
            0
        };
        // f64 cells, their overviews and the file in memory
        PROGRAM + matrix + 24 * cells
    }

    fn cloud(&self) -> PointCloud {
        let to_point = |&[x, y, value]: &[f64; 3]| Point3::new(x, y, value);
        PointCloud::from_points(self.points.iter().map(to_point).collect())
    }

    fn window(&self, row_from_north: usize, rows: usize) -> GridWindow {
        GridWindow {
            origin_x: 0.5 * self.cell_size,
            origin_y: ((self.rows - row_from_north - rows) as f64 + 0.5) * self.cell_size,
            width: self.columns,
            height: rows,
            cell_size: self.cell_size,
        }
    }

    fn fill_rows(&self, fill: impl Fn(usize, &mut [f64]) + Sync) -> Vec<f64> {
        let mut cells = vec![0.0; self.columns * self.rows];
        cells
            .par_chunks_mut(self.columns)
            .enumerate()
            .for_each(|(row, cells)| fill(row, cells));
        cells
    }

    fn place(&self, row: usize, column: usize) -> [f64; 2] {
        [
            (column as f64 + 0.5) * self.cell_size,
            ((self.rows - row) as f64 - 0.5) * self.cell_size,
        ]
    }

    fn computed(&self) -> Result<Computed, String> {
        let cloud = self.cloud();
        Ok(match self.method {
            Method::Kriging => {
                let kriging = Kriging::of(&cloud)?;
                let cells = self.fill_rows(|row, cells| {
                    for (column, cell) in cells.iter_mut().enumerate() {
                        *cell = kriging.estimate(self.place(row, column));
                    }
                });
                Computed::by_kriging(cells, &kriging)
            }
            Method::KrigingVariance => {
                let kriging = Kriging::of(&cloud)?;
                let cells = self.fill_rows(|row, cells| {
                    for (batch, cells) in cells.chunks_mut(BATCH).enumerate() {
                        let places =
                            std::array::from_fn(|lane| self.place(row, batch * BATCH + lane));
                        cells.copy_from_slice(&kriging.variances(&places)[..cells.len()]);
                    }
                });
                Computed::by_kriging(cells, &kriging)
            }
            Method::InverseDistance => Computed {
                cells: self.fill_rows(|row, cells| {
                    cells.copy_from_slice(&inverse_distance(&cloud, &self.window(row, 1)));
                }),
                errors: inverse_distance_errors(cloud.points()),
                variogram: None,
            },
            Method::Spline => {
                let south_to_north = spline(&cloud, &self.window(0, self.rows))?;
                Computed {
                    cells: south_to_north
                        .chunks(self.columns)
                        .rev()
                        .flatten()
                        .copied()
                        .collect(),
                    errors: spline_errors(cloud.points())?,
                    variogram: None,
                }
            }
        })
    }

    pub(crate) fn write(&self, file: &Path) -> Result<Value, String> {
        let Computed {
            cells,
            errors,
            variogram,
        } = self.computed()?;
        let (lowest, highest, sum) = cells.iter().fold(
            (f64::INFINITY, f64::NEG_INFINITY, 0.0),
            |(lowest, highest, sum), &cell| (cell.min(lowest), cell.max(highest), sum + cell),
        );
        let checked = errors.len() as f64;
        let summary = json!({
            "kind": "values",
            "bands": [{
                "lowest": lowest,
                "highest": highest,
                "mean": sum / cells.len() as f64,
            }],
            "surface": {
                "method": self.method,
                "points": self.points.len(),
                "averaged_points": self.averaged_points,
                "leave_one_out": {
                    "points": errors.len(),
                    "root_mean_square_error":
                        (errors.iter().map(|error| error * error).sum::<f64>() / checked).sqrt(),
                    "mean_error": errors.iter().sum::<f64>() / checked,
                },
                "variogram": variogram,
            },
        });
        let not_written =
            |error: &dyn std::fmt::Display| format!("the surface could not be written: {error}");
        let raster = Raster::from_vec(self.columns, self.rows, cells, self.cell_size, f64::NAN)
            .map_err(|error| not_written(&error))?;
        let params = CogParams {
            tile_width: COG_TILE_PX as u32,
            tile_height: COG_TILE_PX as u32,
            overview_levels: overview_levels(self.columns, self.rows),
            geo_keys: GeoKeyDirectory::projected(self.epsg as u16),
            origin_x: self.west,
            origin_y: self.south + self.rows as f64 * self.cell_size,
            pixel_width: self.cell_size,
            pixel_height: self.cell_size,
            compression: Compression::Deflate,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let mut output = std::io::BufWriter::new(
            std::fs::File::create(file).map_err(|error| not_written(&error))?,
        );
        write_cog(&raster, &params, &mut output).map_err(|error| not_written(&error))?;
        std::io::Write::flush(&mut output).map_err(|error| not_written(&error))?;
        Ok(summary)
    }

    pub(crate) fn crs(&self) -> String {
        format!("EPSG:{}", self.epsg)
    }
}

struct Computed {
    // rows from north to south
    cells: Vec<f64>,
    errors: Vec<f64>,
    variogram: Option<VariogramSummary>,
}

impl Computed {
    fn by_kriging(cells: Vec<f64>, kriging: &Kriging) -> Computed {
        Computed {
            cells,
            errors: kriging.leave_one_out_errors(),
            variogram: Some(kriging.variogram.summary()),
        }
    }
}

fn inverse_distance(cloud: &PointCloud, window: &GridWindow) -> Vec<f64> {
    idw_window(cloud, window, DISTANCE_POWER, 2.0 * LONGEST_SIDE_METRES, 1)
        .expect("the cell size and the radius are above zero")
        .data
}

fn spline(cloud: &PointCloud, window: &GridWindow) -> Result<Vec<f64>, String> {
    let settings = SplineSettings::new(
        SplineSettings::DEFAULT_TENSION,
        SplineSettings::DEFAULT_SMOOTHING,
    )
    .expect("the default settings are valid");
    spline_with_tension(cloud, &settings, window)
        .map(|grid| grid.data)
        .map_err(|error| error.to_string())
}

fn window_on(point: &Point3) -> GridWindow {
    GridWindow {
        origin_x: point.x,
        origin_y: point.y,
        width: 1,
        height: 1,
        cell_size: 1.0,
    }
}

fn inverse_distance_errors(points: &[Point3]) -> Vec<f64> {
    (0..points.len())
        .into_par_iter()
        .map(|left_out| {
            let others = [&points[..left_out], &points[left_out + 1..]].concat();
            let point = &points[left_out];
            inverse_distance(&PointCloud::from_points(others), &window_on(point))[0] - point.z
        })
        .collect()
}

fn spline_errors(points: &[Point3]) -> Result<Vec<f64>, String> {
    points
        .iter()
        .step_by(points.len().div_ceil(MOST_REFITS))
        .map(|point| {
            let mut nearest: Vec<Point3> = points.to_vec();
            nearest.sort_by(|a, b| point.distance_2d(a).total_cmp(&point.distance_2d(b)));
            // the nearest one is the point
            let others = nearest.drain(1..nearest.len().min(REFIT_POINTS + 1));
            let others = PointCloud::from_points(others.collect());
            Ok(spline(&others, &window_on(point))?[0] - point.z)
        })
        .collect()
}

async fn make_surface(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<SurfaceBody>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StartedOp>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    refuse_other_systems()?;
    let Json(body) = body.map_err(|rejection| refuse(rejection.body_text()))?;
    let method = body.method;
    let description = format!("{} of {} points", method.title(), body.points.len());
    let name = match body.name {
        Some(name) => checked_name(name)?,
        None => description.clone(),
    };
    let surface =
        tokio::task::spawn_blocking(move || Surface::checked(&body.points, method, body.cell_size))
            .await
            .map_err(|error| Refusal::server("the points could not be checked", error))??;
    let result = NewResult {
        name,
        description,
        asset_type: AssetType::Imagery,
        grid: Some(ResultGrid {
            crs: surface.crs(),
            cell_size: surface.cell_size,
            columns: surface.columns,
            rows: surface.rows,
        }),
        placement: ModelPlacement::default(),
        stored: StoredJob {
            memory_bytes: surface.memory_bytes(),
            work: StoredWork::Surface(surface),
        },
    };
    let started = run_past_disconnect(submit(state, claims.sub, result)).await?;
    let audited = AuditedResource(started.asset.id.to_string());
    Ok((StatusCode::ACCEPTED, Extension(audited), Json(started)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // near 9 degrees east, 47 degrees north
    const METRES_PER_DEGREE_EAST: f64 = 76_057.0;
    const METRES_PER_DEGREE_NORTH: f64 = 111_176.0;

    fn at(east: f64, north: f64, value: f64) -> [f64; 3] {
        [
            9.0 + east / METRES_PER_DEGREE_EAST,
            47.0 + north / METRES_PER_DEGREE_NORTH,
            value,
        ]
    }

    fn slope(count: usize) -> Vec<[f64; 3]> {
        (0..count)
            .map(|index| {
                let (east, north) = ((index * 377 % 1000) as f64, (index * 611 % 991) as f64);
                at(east, north, 100.0 + 0.05 * east + 0.03 * north)
            })
            .collect()
    }

    fn reason(points: &[[f64; 3]], method: Method, cell_size: Option<f64>) -> String {
        let refusal = Surface::checked(points, method, cell_size).unwrap_err();
        refusal.reason
    }

    #[test]
    fn the_middle_of_a_square_has_the_mean_of_its_corners_by_inverse_distance() {
        let corners = [
            at(0.0, 0.0, 10.0),
            at(1000.0, 0.0, 20.0),
            at(0.0, 1000.0, 30.0),
            at(1000.0, 1000.0, 60.0),
        ];
        let surface = Surface::checked(&corners, Method::InverseDistance, Some(20.0)).unwrap();
        let computed = surface.computed().unwrap();
        let cell = |row: usize, column: usize| computed.cells[row * surface.columns + column];
        let (middle_row, middle_column) = (surface.rows / 2, surface.columns / 2);
        assert!((cell(middle_row, middle_column) - 30.0).abs() < 1.0);
        // the first row is the northern one
        assert!((cell(0, 0) - 30.0).abs() < 1.0);
        assert!((cell(surface.rows - 1, surface.columns - 1) - 20.0).abs() < 1.0);
        // weights of 2, 2 and 1 for the sides and the diagonal: (2 * 20 + 2 * 30 + 60) / 5 - 10
        assert!((computed.errors[0] - 22.0).abs() < 0.1);
    }

    #[test]
    fn every_method_follows_a_slope_and_reports_a_small_error() {
        for method in [Method::Kriging, Method::Spline, Method::InverseDistance] {
            let surface = Surface::checked(&slope(250), method, Some(25.0)).unwrap();
            let computed = surface.computed().unwrap();
            let [[west, _], [south, _]] = bounds(&surface.points);
            let worst = (0..surface.rows * surface.columns)
                .map(|index| {
                    let [x, y] = surface.place(index / surface.columns, index % surface.columns);
                    (computed.cells[index] - 100.0 - 0.05 * (x - west) - 0.03 * (y - south)).abs()
                })
                .fold(0.0, f64::max);
            let most = if method == Method::InverseDistance {
                25.0
            } else {
                4.0
            };
            assert!(worst < most, "{method:?} {worst}");
            let checked = if method == Method::Spline { 125 } else { 250 };
            assert_eq!(computed.errors.len(), checked);
            let mean_square = computed
                .errors
                .iter()
                .map(|error| error * error)
                .sum::<f64>()
                / computed.errors.len() as f64;
            assert!(mean_square.sqrt() < 0.5 * most, "{method:?} {mean_square}");
        }
    }

    #[test]
    fn the_variance_is_low_near_samples_and_high_away_from_them() {
        let mut points = slope(100);
        points.retain(|point| (point[0] - 9.0) * METRES_PER_DEGREE_EAST < 500.0);
        points.push(at(1500.0, 500.0, 180.0));
        let surface = Surface::checked(&points, Method::KrigingVariance, Some(20.0)).unwrap();
        let cells = surface.computed().unwrap().cells;
        let middle = surface.rows / 2 * surface.columns;
        let (among, between) = (cells[middle + 12], cells[middle + 50]);
        assert!(among > 0.0 && between > 3.0 * among, "{among} {between}");
    }

    #[test]
    fn points_at_the_same_place_are_averaged() {
        let mut points = slope(40);
        let [longitude, latitude, value] = points[7];
        points.push([longitude, latitude, value + 9.0]);
        points.push([longitude, latitude, value + 3.0]);
        let surface = Surface::checked(&points, Method::Kriging, None).unwrap();
        assert_eq!((surface.points.len(), surface.averaged_points), (40, 2));
        assert!((surface.points[7][2] - value - 4.0).abs() < 1e-9);
    }

    #[test]
    fn a_grid_has_square_metres_and_covers_every_point() {
        let surface = Surface::checked(&slope(300), Method::Spline, None).unwrap();
        assert_eq!(surface.crs(), "EPSG:32632");
        assert_eq!(surface.cell_size, 2.0);
        assert!(
            (499..=502).contains(&surface.columns),
            "{}",
            surface.columns
        );
        let (width, height) = (
            surface.columns as f64 * surface.cell_size,
            surface.rows as f64 * surface.cell_size,
        );
        for [x, y, _] in &surface.points {
            assert!((0.0..=width).contains(x) && (0.0..=height).contains(y));
        }
    }

    #[test]
    fn points_that_make_no_surface_are_refused_with_the_reason() {
        let kriging = |points: &[[f64; 3]]| reason(points, Method::Kriging, None);
        assert!(kriging(&slope(9)).contains("at least 10 points at different places"));
        assert!(kriging(&slope(2001)).contains("at most 2000 points"));
        assert!(kriging(&[at(0.0, 0.0, 1.0); 30]).contains("there are 1"));
        let flat: Vec<_> = slope(30).iter().map(|[x, y, _]| [*x, *y, 7.5]).collect();
        assert!(kriging(&flat).contains("have the value 7.5"));
        let line: Vec<_> = (0..30)
            .map(|step| at(step as f64 * 10.0, step as f64 * 7.0, step as f64))
            .collect();
        assert!(kriging(&line).contains("on one line"));
        let moved = |by: [f64; 2]| -> Vec<_> {
            let mut points = slope(30);
            points[3] = [points[3][0] + by[0], points[3][1] + by[1], 1.0];
            points
        };
        assert!(kriging(&moved([200.0, 0.0])).contains("is not a longitude and latitude"));
        assert!(kriging(&moved([-185.0, 0.0])).contains("both sides of 180 degrees"));
        assert!(kriging(&moved([0.0, 40.0])).contains("84 degrees north"));
        assert!(kriging(&moved([40.0, 0.0])).contains("the most for a surface is 1000 km"));
    }

    #[test]
    fn a_cell_size_that_takes_too_long_names_one_that_fits() {
        let points = slope(1000);
        let refusal = Surface::checked(&points, Method::KrigingVariance, Some(0.05)).unwrap_err();
        let finest = refusal.finest_cell_size.unwrap();
        assert!(finest > 0.05);
        assert!(Surface::checked(&points, Method::KrigingVariance, Some(finest)).is_ok());
        assert!(reason(&points, Method::Kriging, Some(2000.0)).contains("below 9"));
        assert!(reason(&points, Method::Kriging, Some(0.0)).contains("above 0"));
    }

    #[test]
    fn sizes_are_rounded_up_to_two_digits() {
        for (size, rounded) in [
            (7.3412, 7.4),
            (0.0012, 0.0012),
            (1960.0, 2000.0),
            (2.0, 2.0),
        ] {
            assert_eq!(rounded_up(size), rounded);
        }
    }
}
