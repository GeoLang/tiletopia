use std::path::Path;
use std::sync::Arc;

use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::post;
use axum::{Extension, Router, middleware};
use geoplumb::export::{COG_TILE_PX, overview_levels};
use nubis_surfaces::{ComputedSurface, Method, Samples, Surface};
use serde::Deserialize;
use serde_json::Value;
use terrano_core::{CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog};
use tiletopia_core::crs::{Coord3D, CrsDef, Transformer};

use crate::audit::AuditedResource;
use crate::db::ModelPlacement;
use crate::past_disconnect::run_past_disconnect;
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

fn most_points(method: Method) -> usize {
    if method.is_kriging() { 2_000 } else { 10_000 }
}

fn cost(method: Method, points: usize) -> Cost {
    let count = points as f64;
    let factor = 1.5e-10 * count.powi(3);
    let errors_of_all = 1.5e-10 * count.powi(3);
    match method {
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

const MOST_CELLS: f64 = 16_777_216.0;

fn refuse(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, reason)
}

impl From<nubis_surfaces::Refusal> for Refusal {
    fn from(refusal: nubis_surfaces::Refusal) -> Refusal {
        Refusal {
            finest_cell_size: refusal.finest_cell_size,
            ..refuse(refusal.reason)
        }
    }
}

fn planned(
    points: &[[f64; 3]],
    method: Method,
    cell_size: Option<f64>,
) -> Result<Surface, Refusal> {
    let most = most_points(method);
    if points.len() > most {
        let other_methods = match method.is_kriging() {
            true => ", inverse distance and the spline take 10000",
            false => "",
        };
        return Err(refuse(format!(
            "{} takes at most {most} points{other_methods}, and there are {}. Use a layer with fewer points.",
            method.title(),
            points.len()
        )));
    }
    let samples = Samples::checked(points, method)?;
    let unprojected = |_| refuse("The points could not be converted to metres.");
    let to_utm = Transformer::new(CrsDef::Epsg(4326), CrsDef::Epsg(samples.epsg()))
        .route()
        .map_err(unprojected)?;
    let utm_places = samples
        .places()
        .map(|[x, y]| {
            let placed = to_utm
                .apply(Coord3D { x, y, z: 0.0 })
                .map_err(unprojected)?;
            Ok([placed.x, placed.y])
        })
        .collect::<Result<Vec<_>, Refusal>>()?;
    let most_cells = cost(method, samples.count()).most_cells().min(MOST_CELLS);
    Ok(Surface::planned(
        &samples,
        &utm_places,
        cell_size,
        most_cells,
    )?)
}

pub(crate) fn crs_of(surface: &Surface) -> String {
    format!("EPSG:{}", surface.epsg)
}

pub(crate) fn write(surface: &Surface, file: &Path) -> Result<Value, String> {
    let ComputedSurface { cells, summary } = surface.compute()?;
    let not_written =
        |error: &dyn std::fmt::Display| format!("the surface could not be written: {error}");
    let raster = Raster::from_vec(
        surface.columns,
        surface.rows,
        cells,
        surface.cell_size,
        f64::NAN,
    )
    .map_err(|error| not_written(&error))?;
    let params = CogParams {
        tile_width: COG_TILE_PX as u32,
        tile_height: COG_TILE_PX as u32,
        overview_levels: overview_levels(surface.columns, surface.rows),
        geo_keys: GeoKeyDirectory::projected(surface.epsg as u16),
        origin_x: surface.west,
        origin_y: surface.north(),
        pixel_width: surface.cell_size,
        pixel_height: surface.cell_size,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let mut output =
        std::io::BufWriter::new(std::fs::File::create(file).map_err(|error| not_written(&error))?);
    write_cog(&raster, &params, &mut output).map_err(|error| not_written(&error))?;
    std::io::Write::flush(&mut output).map_err(|error| not_written(&error))?;
    Ok(summary)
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
        tokio::task::spawn_blocking(move || planned(&body.points, method, body.cell_size))
            .await
            .map_err(|error| Refusal::server("the points could not be checked", error))??;
    let result = NewResult {
        name,
        description,
        asset_type: AssetType::Imagery,
        grid: Some(ResultGrid {
            crs: crs_of(&surface),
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
        let refusal = planned(points, method, cell_size).unwrap_err();
        refusal.reason
    }

    #[test]
    fn a_surface_is_planned_in_the_utm_zone_of_the_points() {
        let surface = planned(&slope(300), Method::Spline, None).unwrap();
        assert_eq!(crs_of(&surface), "EPSG:32632");
        assert_eq!(surface.cell_size, 2.0);
        assert!((surface.west - 500_000.0).abs() <= surface.cell_size);
        // the meridian arc to 47 degrees north times 0.9996
        let south = surface.north() - surface.rows as f64 * surface.cell_size;
        assert!((south - 5_205_164.0).abs() <= surface.cell_size, "{south}");
    }

    #[test]
    fn more_points_than_a_method_takes_are_refused() {
        let refused = reason(&slope(2001), Method::Kriging, None);
        assert!(
            refused.contains("at most 2000 points, inverse distance"),
            "{refused}"
        );
        assert!(reason(&slope(10_001), Method::Spline, None).contains("at most 10000 points"));
        assert!(reason(&slope(9), Method::Kriging, None).contains("at least 10 points"));
    }

    #[test]
    fn a_cell_size_that_takes_too_long_names_one_that_fits() {
        let points = slope(1000);
        let refusal = planned(&points, Method::KrigingVariance, Some(0.05)).unwrap_err();
        let finest = refusal.finest_cell_size.unwrap();
        assert!(finest > 0.05);
        assert!(planned(&points, Method::KrigingVariance, Some(finest)).is_ok());
    }
}
