use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, Path as RoutePath, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Json, Response};
use axum::routing::{get, post};
use axum::{Extension, Router, middleware};
use geoplumb::Crs;
use geoplumb::export::{COG_TILE_PX, overview_levels};
use geoplumb::window::Bbox;
use nubis_core::{
    CellGrid, CellStatistic, CleanedScan, ComputedScanRaster, GroundPoints, KeptSide,
    MetresPerUnit, Outline, PmfParams, Scan, ScanCleaning, ScanCut, ScanRaster, ScanRasterContent,
    StrayPoints,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use terrano_core::{CogParams, Compression, Raster, SampleFormat, write_cog};
use tiletopia_core::crs::CrsDef;
use tiletopia_core::height_axis::HeightAxis;
use tiletopia_ingest::crs_detect::{
    DetectedCrs, detect_crs_from_las_header, height_axis_of_las_keys, parse_crs_definition,
};
use tiletopia_ingest::las_reader;
use uuid::Uuid;

use crate::audit::AuditedResource;
use crate::auth::Claims;
use crate::db::ModelPlacement;
use crate::job_queue::{
    MERGED_FILES_LIST, main_files, point_cloud_upload_reference, stored_input_path,
};
use crate::past_disconnect::run_past_disconnect;
use crate::raster_ops::{
    LONGEST_ESTIMATED_RUN, MOST_REQUEST_BYTES, NewResult, RASTER_FILE, RASTER_OP_FORMAT, Refusal,
    ResultGrid, StartedOp, StoredJob, StoredWork, checked_name, create_directory_of,
    describe_raster, described_op, not_written, refuse_other_systems, served_download, submit,
};
use crate::scan_outline::ScanOutline;
use crate::scan_photo::{MOST_BYTES_OF_A_PHOTO, PhotoOfScan};
use crate::upload::lowercase_extension;
use crate::{AppState, Asset, AssetStatus, AssetType, users, viewable_asset};

const CLEANING_SUMMARY: &str = "cleaned-scan.json";

pub fn scan_op_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/assets/{id}/scan", get(describe_scan))
        .route("/api/v1/assets/{id}/scan.laz", get(download_scan))
        .merge(
            Router::new()
                .route("/api/v1/scan-ops", post(run_scan_op))
                .layer(DefaultBodyLimit::max(MOST_REQUEST_BYTES))
                .layer(middleware::from_fn(users::require_editor)),
        )
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GroundSettings {
    #[serde(default = "GroundSettings::widest_object")]
    widest_object: f64,
    #[serde(default = "GroundSettings::steepest_slope_percent")]
    steepest_slope_percent: f64,
}

impl GroundSettings {
    fn widest_object() -> f64 {
        33.0
    }

    fn steepest_slope_percent() -> f64 {
        15.0
    }

    fn filter(&self) -> PmfParams {
        // the filter's windows are 3, 5, 9, 17 metres and so on, and only a wider one removes an object
        let mut window = 3.0;
        while window < self.widest_object {
            window = 2.0 * window - 1.0;
        }
        let usual = PmfParams::default();
        let slope = self.steepest_slope_percent / 100.0;
        PmfParams {
            max_window_size: window,
            slope,
            // the usual one leaves out the ground of a slope steeper than the usual one
            max_distance: usual.max_distance * (slope / usual.slope).max(1.0),
            ..usual
        }
    }
}

impl Default for GroundSettings {
    fn default() -> Self {
        Self {
            widest_object: Self::widest_object(),
            steepest_slope_percent: Self::steepest_slope_percent(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Statistic {
    Points,
    Lowest,
    Highest,
    Mean,
    StandardDeviation,
    Percentile(f64),
}

impl From<Statistic> for CellStatistic {
    fn from(statistic: Statistic) -> Self {
        match statistic {
            Statistic::Points => Self::Points,
            Statistic::Lowest => Self::Lowest,
            Statistic::Highest => Self::Highest,
            Statistic::Mean => Self::Mean,
            Statistic::StandardDeviation => Self::StandardDeviation,
            Statistic::Percentile(percent) => Self::Percentile(percent),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Side {
    #[default]
    Inside,
    Outside,
}

const MOST_JOINED_SCANS: usize = 50;

fn default_largest_gap() -> f64 {
    50.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum ScanProduct {
    TerrainModel {
        #[serde(default)]
        ground: GroundSettings,
        #[serde(default = "default_largest_gap")]
        largest_gap: f64,
    },
    SurfaceModel {
        #[serde(default = "default_largest_gap")]
        largest_gap: f64,
    },
    Heights {
        statistic: Statistic,
        #[serde(default)]
        above_ground: bool,
        #[serde(default)]
        ground: GroundSettings,
        #[serde(default = "default_largest_gap")]
        largest_gap: f64,
    },
    CleanedScan {
        stray_beyond_deviations: Option<f64>,
        ground: Option<GroundSettings>,
        #[serde(default)]
        kept_classes: Vec<u8>,
        spacing: Option<f64>,
        colors_from: Option<Uuid>,
    },
    CutScan {
        #[serde(default)]
        joined_with: Vec<Uuid>,
        outline: Option<ScanOutline>,
        #[serde(default)]
        keep: Side,
    },
}

impl ScanProduct {
    fn title(&self) -> &'static str {
        match self {
            Self::TerrainModel { .. } => "Terrain model",
            Self::SurfaceModel { .. } => "Surface model",
            Self::Heights {
                above_ground: true, ..
            } => "Height above ground",
            Self::Heights { .. } => "Heights per cell",
            Self::CleanedScan { .. } => "Cleaned scan",
            Self::CutScan { outline: None, .. } => "Joined scan",
            Self::CutScan { .. } => "Cut scan",
        }
    }

    fn check(&self) -> Result<(), String> {
        let within = |name: &str, value: f64, lowest: f64, highest: f64| match (lowest..=highest)
            .contains(&value)
        {
            true => Ok(()),
            false => Err(format!("{name} takes {lowest} to {highest}")),
        };
        let check_ground = |ground: &GroundSettings| {
            within("widest_object", ground.widest_object, 3.0, 200.0)?;
            within(
                "steepest_slope_percent",
                ground.steepest_slope_percent,
                1.0,
                300.0,
            )
        };
        let check_gap = |largest_gap: f64| within("largest_gap", largest_gap, 0.0, 200.0);
        match self {
            Self::TerrainModel {
                ground,
                largest_gap,
            } => {
                check_ground(ground)?;
                check_gap(*largest_gap)
            }
            Self::SurfaceModel { largest_gap } => check_gap(*largest_gap),
            Self::Heights {
                statistic,
                ground,
                largest_gap,
                ..
            } => {
                if let Statistic::Percentile(percent) = statistic {
                    within("percentile", *percent, 0.0, 100.0)?;
                }
                check_ground(ground)?;
                check_gap(*largest_gap)
            }
            Self::CleanedScan {
                stray_beyond_deviations,
                ground,
                kept_classes,
                spacing,
                colors_from,
            } => {
                if stray_beyond_deviations.is_none()
                    && ground.is_none()
                    && kept_classes.is_empty()
                    && spacing.is_none()
                    && colors_from.is_none()
                {
                    return Err("choose at least one step for the cleaned scan".to_string());
                }
                if let Some(deviations) = stray_beyond_deviations {
                    within("stray_beyond_deviations", *deviations, 0.5, 20.0)?;
                }
                if let Some(ground) = ground {
                    check_ground(ground)?;
                }
                spacing.map_or(Ok(()), |spacing| within("spacing", spacing, 0.01, 100.0))
            }
            Self::CutScan {
                joined_with,
                outline,
                ..
            } => {
                if joined_with.is_empty() && outline.is_none() {
                    return Err(
                        "give an outline to cut the scan to, or scans to join it with".to_string(),
                    );
                }
                if joined_with.len() >= MOST_JOINED_SCANS {
                    return Err(format!(
                        "at most {MOST_JOINED_SCANS} scans can be joined at once"
                    ));
                }
                Ok(())
            }
        }
    }

    fn photo(&self) -> Option<Uuid> {
        match self {
            Self::CleanedScan { colors_from, .. } => *colors_from,
            _ => None,
        }
    }

    fn joined_with(&self) -> &[Uuid] {
        match self {
            Self::CutScan { joined_with, .. } => joined_with,
            _ => &[],
        }
    }

    fn gives_a_scan(&self) -> bool {
        matches!(self, Self::CleanedScan { .. } | Self::CutScan { .. })
    }

    fn work(&self, cell_size: f64, scan_crs: Option<&str>) -> Result<Work, String> {
        let raster = |content, ground: &GroundSettings, largest_gap: f64| {
            Work::Raster(ScanRaster {
                content,
                cell_size,
                ground_filter: ground.filter(),
                largest_gap,
            })
        };
        Ok(match self {
            Self::TerrainModel {
                ground,
                largest_gap,
            } => raster(ScanRasterContent::TerrainModel, ground, *largest_gap),
            Self::SurfaceModel { largest_gap } => raster(
                ScanRasterContent::SurfaceModel,
                &GroundSettings::default(),
                *largest_gap,
            ),
            Self::Heights {
                statistic,
                above_ground,
                ground,
                largest_gap,
            } => raster(
                ScanRasterContent::Heights {
                    statistic: (*statistic).into(),
                    above_ground: *above_ground,
                },
                ground,
                match above_ground {
                    true => *largest_gap,
                    false => 0.0,
                },
            ),
            Self::CleanedScan {
                stray_beyond_deviations,
                ground,
                kept_classes,
                spacing,
                ..
            } => Work::Cleaning(ScanCleaning {
                stray_points: stray_beyond_deviations.map(|standard_deviations| StrayPoints {
                    neighbours: STRAY_POINT_NEIGHBOURS,
                    standard_deviations,
                }),
                ground: ground.as_ref().map(GroundSettings::filter),
                kept_classes: kept_classes.clone(),
                spacing: *spacing,
            }),
            Self::CutScan { outline, keep, .. } => {
                let cut = |outline: &ScanOutline| {
                    let crs = scan_crs.ok_or(
                        "the scan has no coordinate system, so an outline cannot be laid over it",
                    )?;
                    let crs = Crs::parse(crs).map_err(|error| error.to_string())?;
                    let polygons = outline.in_crs(&crs)?;
                    Ok::<_, String>(ScanCut {
                        outline_in_file_coordinates: Outline::new(&polygons)
                            .map_err(|error| error.to_string())?,
                        kept: match keep {
                            Side::Inside => KeptSide::Inside,
                            Side::Outside => KeptSide::Outside,
                        },
                    })
                };
                Work::Cutting(outline.as_ref().map(cut).transpose()?)
            }
        })
    }
}

const STRAY_POINT_NEIGHBOURS: usize = 8;

enum Work {
    Raster(ScanRaster),
    Cleaning(ScanCleaning),
    Cutting(Option<ScanCut>),
}

#[derive(Clone, Copy)]
struct Reading {
    is_compressed: bool,
    has_ground_class: bool,
}

// a raster, its overviews and its tiles before they are compressed
const BYTES_PER_WRITTEN_CELL: u64 = 22;
const PROGRAM_BYTES: u64 = 64 << 20;

impl Work {
    fn memory_bytes(&self, scan: &Scan) -> u64 {
        let bytes = match self {
            Self::Raster(raster) => raster.memory_bytes(scan).max(
                CellGrid::covering(scan, raster.cell_size)
                    .cells()
                    .saturating_mul(BYTES_PER_WRITTEN_CELL),
            ),
            Self::Cleaning(cleaning) => cleaning.memory_bytes(scan),
            Self::Cutting(cut) => Scan::cutting_memory_bytes(cut.as_ref()),
        };
        bytes.saturating_add(PROGRAM_BYTES)
    }

    fn estimated_seconds(&self, scan: &Scan, reading: Reading) -> f64 {
        // a scan of 150 million points, 11 in a square metre, on 4 of 20 busy cores
        const SECONDS_PER_POINT_DECODED: f64 = 0.35e-6;
        const SECONDS_PER_POINT_VISITED: f64 = 0.1e-6;
        const SECONDS_PER_POINT_ENCODED: f64 = 0.7e-6;
        const SECONDS_PER_POINT_SEARCHED: f64 = 3e-6;
        const SECONDS_PER_SIDE_OF_AN_OUTLINE_TESTED: f64 = 3e-9;
        const SECONDS_PER_CELL_WRITTEN: f64 = 0.3e-6;
        const SECONDS_PER_CELL_FILLED: f64 = 3e-6;
        let processors = std::thread::available_parallelism().map_or(1, |count| count.get()) as f64;
        let points = scan.point_count() as f64;
        let decoding = match reading.is_compressed {
            true => SECONDS_PER_POINT_DECODED / processors,
            false => 0.0,
        };
        let pass = points * (decoding + SECONDS_PER_POINT_VISITED);
        match self {
            Self::Raster(raster) => {
                let cells = CellGrid::covering(scan, raster.cell_size).cells() as f64;
                let filling = match raster.largest_gap > 0.0 {
                    true => SECONDS_PER_CELL_FILLED / processors,
                    false => 0.0,
                };
                raster.passes(reading.has_ground_class) as f64 * pass
                    + cells * (SECONDS_PER_CELL_WRITTEN + filling)
            }
            Self::Cleaning(cleaning) => {
                let searching = match cleaning.stray_points {
                    Some(_) => points * SECONDS_PER_POINT_SEARCHED / processors,
                    None => 0.0,
                };
                cleaning.passes() as f64 * pass
                    + searching
                    + points * SECONDS_PER_POINT_ENCODED / processors
            }
            Self::Cutting(cut) => {
                let sides = cut.as_ref().map_or(0.0, |cut| {
                    cut.outline_in_file_coordinates.sides_tested_per_point()
                });
                pass + points
                    * (SECONDS_PER_POINT_ENCODED + sides * SECONDS_PER_SIDE_OF_AN_OUTLINE_TESTED)
                    / processors
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ScanWork {
    files_in_data_dir: Vec<PathBuf>,
    metres_per_horizontal_unit: f64,
    metres_per_height_unit: f64,
    // horizontal, WKT or a PROJ string when it has no code
    crs: Option<String>,
    epsg: Option<u32>,
    product: ScanProduct,
    cell_size: f64,
    notes: Vec<String>,
}

fn warning_about_coarser_steps(sources: &[las::Header], written: &las::Header) -> Option<String> {
    let steps = |header: &las::Header| {
        let las::Vector { x, y, z } = header.transforms();
        [x.scale, y.scale, z.scale]
    };
    let written = steps(written);
    let finest = |axis: usize| {
        sources
            .iter()
            .map(|source| steps(source)[axis])
            .fold(f64::INFINITY, f64::min)
    };
    let axis = (0..3).find(|&axis| written[axis] > 1.5 * finest(axis))?;
    Some(format!(
        "Coordinates are rounded to steps of {} instead of {}, because the headers of the scans say that they cover a very wide area. If they lie close together, one header is wrong: write that file again with a program that corrects the header, for example lasinfo -repair or pdal translate, and upload and join the result.",
        written[axis],
        finest(axis)
    ))
}

const CUT_SCAN: &str = "scan.laz";

fn nothing_kept(cut: Option<&ScanCut>) -> String {
    match cut.map(|cut| cut.kept) {
        Some(KeptSide::Inside) => "no point of the scan is inside the outline",
        Some(KeptSide::Outside) => {
            "every point of the scan is inside the outline, so nothing is left outside"
        }
        None => "the scan has no points",
    }
    .to_string()
}

fn crs_read_from(header: &las::Header, is_extended_format: bool) -> DetectedCrs {
    // LAS 1.4 takes only WKT for the formats from 6 on, and PDAL reads no GeoTIFF keys there
    match is_extended_format && header.get_wkt_crs_bytes().is_none() {
        true => DetectedCrs::Unknown,
        false => detect_crs_from_las_header(header),
    }
}

fn las_header(file: &Path) -> Result<las::Header, String> {
    las_reader::open(file)
        .map(|reader| reader.header().clone())
        .map_err(|error| error.to_string())
}

impl ScanWork {
    fn steps(&self, cell_size: f64) -> Result<Work, String> {
        self.product.work(cell_size, self.crs.as_deref())
    }

    fn memory_bytes(&self, steps: &Work, scan: &Scan) -> u64 {
        let photo = self.product.photo().map_or(0, |_| MOST_BYTES_OF_A_PHOTO);
        photo.saturating_add(steps.memory_bytes(scan))
    }

    fn notes_about_cut_scan(&self, data_dir: &Path, laz: &Path) -> Result<Vec<String>, String> {
        let written = las_header(laz)?;
        let paths = self.paths(data_dir);
        let sources = paths
            .iter()
            .map(|path| las_header(path))
            .collect::<Result<Vec<_>, _>>()?;
        let mut notes = self.notes.clone();
        notes.extend(self.warning_about_crs_in(&written)?);
        notes.extend(warning_about_coarser_steps(&sources, &written));
        if written.point_format().has_color {
            let without_colors: Vec<_> = paths
                .iter()
                .zip(&sources)
                .filter(|(_, source)| !source.point_format().has_color)
                .filter_map(|(path, _)| Some(path.file_name()?.to_string_lossy()))
                .collect();
            if !without_colors.is_empty() {
                notes.push(format!(
                    "Points of files without colors are black: {}.",
                    without_colors.join(", ")
                ));
            }
        }
        Ok(notes)
    }

    fn wkt_for_the_laz(&self, data_dir: &Path) -> Result<Option<String>, String> {
        let Some(crs) = &self.crs else {
            return Ok(None);
        };
        let paths = self.paths(data_dir);
        let headers = paths
            .iter()
            .map(|path| las_header(path))
            .collect::<Result<Vec<_>, _>>()?;
        let is_extended_format = headers
            .iter()
            .any(|header| header.point_format().is_extended);
        let definition = parse_crs_definition(crs)?;
        let used = DetectedCrs::from(definition.clone());
        let mut is_named_in_all = true;
        for header in &headers {
            let in_file = crs_read_from(header, is_extended_format);
            is_named_in_all &= same_horizontal_system(&used, &in_file)?;
        }
        if is_named_in_all {
            return Ok(None);
        }

        let has_height_axis = HeightAxis::of(&definition)
            .map_err(|error| error.to_string())?
            .is_some();
        let axis_of_keys = match has_height_axis {
            true => None,
            false => height_axis_of_las_keys(&paths[0]).map_err(|error| error.to_string())?,
        };
        let written = match axis_of_keys {
            None => definition.to_wkt1(),
            // WKT1 has no ellipsoidal heights for a projected system
            Some(axis) if axis.is_above_ellipsoid() => return Ok(None),
            Some(axis) => axis
                .crs_with(&definition)
                .and_then(|compound| CrsDef::Wkt(compound).to_wkt1()),
        };
        Ok(written
            .inspect_err(|error| tracing::warn!("{crs} is not written to the LAZ file: {error}"))
            .ok())
    }

    fn warning_about_crs_in(&self, written: &las::Header) -> Result<Option<String>, String> {
        let Some(crs) = &self.crs else {
            return Ok(None);
        };
        let used = DetectedCrs::from(parse_crs_definition(crs)?);
        let in_file = crs_read_from(written, written.point_format().is_extended);
        if same_horizontal_system(&used, &in_file)? {
            return Ok(None);
        }
        let named = match in_file {
            DetectedCrs::Unknown => "does not name its coordinate system".to_string(),
            other => format!("names another coordinate system, {}", crs_name(&other)),
        };
        Ok(Some(format!(
            "The LAZ file {named}. Its coordinates are in {}, so say that to whoever gets the file.",
            crs_name(&used)
        )))
    }

    fn paths(&self, data_dir: &Path) -> Vec<PathBuf> {
        self.files_in_data_dir
            .iter()
            .map(|file| data_dir.join(file))
            .collect()
    }

    fn open(&self, data_dir: &Path) -> Result<Scan, String> {
        let metres_per_unit = MetresPerUnit {
            horizontal: self.metres_per_horizontal_unit,
            vertical: self.metres_per_height_unit,
        };
        Scan::open(&self.paths(data_dir), metres_per_unit)
            .map_err(|error| format!("the scan cannot be read: {error}"))
    }

    fn photo(&self, data_dir: &Path, photo: Uuid, scan: &Scan) -> Result<PhotoOfScan, String> {
        let crs = self
            .crs
            .as_deref()
            .ok_or("the scan has no coordinate system, so a photo cannot be laid over it")?;
        let [west, south, east, north] = scan
            .horizontal_extent()
            .map(|metres| metres / self.metres_per_horizontal_unit);
        PhotoOfScan::open(
            &data_dir.join(photo.to_string()),
            crs,
            Bbox::new(west, south, east, north),
        )
    }

    pub(crate) fn run(&self, data_dir: &Path, output_dir: &Path) -> Result<(), String> {
        let scan = self.open(data_dir)?;
        let failed = |error: nubis_core::Error| match error {
            nubis_core::Error::EmptyCloud => "no point is left with these settings".to_string(),
            error => error.to_string(),
        };
        match self.steps(self.cell_size)? {
            Work::Raster(raster) => {
                let computed = raster.compute(&scan).map_err(failed)?;
                self.write_raster(computed, output_dir)
            }
            Work::Cleaning(cleaning) => {
                std::fs::create_dir_all(output_dir).map_err(not_written)?;
                let photo = self
                    .product
                    .photo()
                    .map(|photo| self.photo(data_dir, photo, &scan)?.read())
                    .transpose()?;
                let mut colors_at = |places: &[[f64; 2]]| {
                    let photo = photo
                        .as_ref()
                        .expect("colors are asked for with a photo only");
                    photo
                        .colors_at(places)
                        .map_err(nubis_core::Error::InvalidParameter)
                };
                let colors_at: Option<nubis_core::ColorsAt<'_>> = match photo.is_some() {
                    true => Some(&mut colors_at),
                    false => None,
                };
                let cleaned = cleaning
                    .write(
                        &scan,
                        output_dir,
                        colors_at,
                        self.wkt_for_the_laz(data_dir)?.as_deref(),
                    )
                    .map_err(failed)?;
                let warning = self.warning_about_crs_in(&las_header(&cleaned.files[0])?)?;
                write_scan_summary(output_dir, &cleaned, warning.as_slice())
            }
            Work::Cutting(cut) => {
                std::fs::create_dir_all(output_dir).map_err(not_written)?;
                let file = output_dir.join(CUT_SCAN);
                let crs_wkt = self.wkt_for_the_laz(data_dir)?;
                let points_written = scan
                    .write_as_one_laz(&file, cut.as_ref(), crs_wkt.as_deref())
                    .map_err(|error| match error {
                        nubis_core::Error::EmptyCloud => nothing_kept(cut.as_ref()),
                        nubis_core::Error::InvalidParameter(reason) => reason,
                        error => format!("the LAZ file could not be written: {error}"),
                    })?;
                let written = CleanedScan {
                    files: vec![file],
                    points_read: scan.point_count(),
                    points_written,
                    stray_points: None,
                    ground_points: None,
                    colored_points: None,
                };
                let notes = self.notes_about_cut_scan(data_dir, &written.files[0])?;
                write_scan_summary(output_dir, &written, &notes)
            }
        }
    }

    fn write_raster(&self, computed: ComputedScanRaster, output_dir: &Path) -> Result<(), String> {
        let ComputedScanRaster {
            grid,
            cells,
            ground_points,
        } = computed;
        let epsg = self.epsg.ok_or("the scan has no EPSG code")?;
        let geo_keys = Crs::from_epsg(epsg)
            .and_then(|crs| crs.geo_keys())
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("EPSG:{epsg} cannot be written to a GeoTIFF"))?;
        let mut band = BandSummary::default();
        cells.iter().for_each(|&cell| band.add(f64::from(cell)));
        let mut summary = json!({ "kind": "values", "bands": [band.finished()] });
        if let Some(GroundPoints {
            count,
            found_by_the_filter,
        }) = ground_points
        {
            summary["ground"] =
                json!({ "points": count, "found_by_the_filter": found_by_the_filter });
        }

        let (columns, rows) = (grid.columns as usize, grid.rows as usize);
        let to_file_units = |metres: f64| metres / self.metres_per_horizontal_unit;
        let cell_size = to_file_units(grid.cell_size);
        let cells = cells.into_iter().map(f64::from).collect();
        let raster =
            Raster::from_vec(columns, rows, cells, cell_size, f64::NAN).map_err(not_written)?;
        let params = CogParams {
            tile_width: COG_TILE_PX as u32,
            tile_height: COG_TILE_PX as u32,
            overview_levels: overview_levels(columns, rows),
            geo_keys,
            origin_x: to_file_units(grid.west),
            origin_y: to_file_units(grid.north),
            pixel_width: cell_size,
            pixel_height: cell_size,
            compression: Compression::Deflate,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let file = output_dir.join(RASTER_FILE);
        create_directory_of(&file)?;
        let mut output =
            std::io::BufWriter::new(std::fs::File::create(&file).map_err(not_written)?);
        write_cog(&raster, &params, &mut output).map_err(not_written)?;
        output.flush().map_err(not_written)?;
        drop(raster);
        describe_raster(
            &file,
            output_dir,
            Some(format!("EPSG:{epsg}")),
            false,
            None,
            summary,
        )
    }
}

#[derive(Default)]
struct BandSummary {
    range: Option<(f64, f64)>,
    sum: f64,
    count: u64,
}

impl BandSummary {
    fn add(&mut self, value: f64) {
        if value.is_nan() {
            return;
        }
        let (lowest, highest) = self.range.unwrap_or((value, value));
        self.range = Some((lowest.min(value), highest.max(value)));
        self.sum += value;
        self.count += 1;
    }

    // a band without any value is null
    fn finished(&self) -> Option<Value> {
        self.range.map(|(lowest, highest)| {
            json!({ "lowest": lowest, "highest": highest, "mean": self.sum / self.count as f64 })
        })
    }
}

fn write_scan_summary(
    output_dir: &Path,
    cleaned: &CleanedScan,
    notes: &[String],
) -> Result<(), String> {
    let summary = json!({
        "points_read": cleaned.points_read,
        "points_written": cleaned.points_written,
        "stray_points": cleaned.stray_points,
        "ground_points": cleaned.ground_points,
        "colored_points": cleaned.colored_points,
        "notes": notes,
        "files": cleaned.files.iter().map(|file| file.file_name().map(|name| name.to_string_lossy())).collect::<Vec<_>>(),
    });
    std::fs::write(output_dir.join(CLEANING_SUMMARY), summary.to_string()).map_err(not_written)
}

// moves the files next to the uploads of the asset, and gives the input path of the job that tiles them
pub(crate) fn keep_cleaned_scan(output_dir: &Path, asset_dir: &Path) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("the cleaned scan could not be stored: {error}");
    let summary = std::fs::read(output_dir.join(CLEANING_SUMMARY)).map_err(failed)?;
    #[derive(Deserialize)]
    struct Written {
        files: Vec<String>,
    }
    let Written { files } = serde_json::from_slice(&summary).map_err(|error| error.to_string())?;
    let input_dir = asset_dir.join("input");
    for file in &files {
        std::fs::rename(output_dir.join(file), input_dir.join(file)).map_err(failed)?;
    }
    std::fs::rename(
        output_dir.join(CLEANING_SUMMARY),
        asset_dir.join(CLEANING_SUMMARY),
    )
    .map_err(failed)?;
    std::fs::remove_dir_all(output_dir).map_err(failed)?;
    let [file] = files.as_slice() else {
        let list = serde_json::to_vec(&files).map_err(|error| error.to_string())?;
        std::fs::write(input_dir.join(MERGED_FILES_LIST), list).map_err(failed)?;
        return Ok(stored_input_path(MERGED_FILES_LIST.as_ref()));
    };
    Ok(stored_input_path(file.as_ref()))
}

struct StoredScan {
    asset: Asset,
    input_path: String,
    placement: ModelPlacement,
}

async fn stored_scan(state: &AppState, id: Uuid, claims: &Claims) -> Result<StoredScan, Refusal> {
    let asset = viewable_asset(state, id, claims)
        .await
        .map_err(|status| match status {
            StatusCode::NOT_FOUND => Refusal::new(status, format!("no asset {id}")),
            status => status.into(),
        })?;
    if asset.asset_type != AssetType::PointCloud {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "the input is not a point cloud",
        ));
    }
    let job = state
        .db
        .list_jobs_for_asset(asset.id)
        .await
        .map_err(|error| Refusal::server("the scan's source could not be read", error))?
        .into_iter()
        .next()
        // the file of an upload is stored before its job is, and a scan too large for tiling can still be thinned
        .filter(|job| job.output_format != RASTER_OP_FORMAT);
    let job = job.ok_or_else(|| match asset.status {
        AssetStatus::Uploading | AssetStatus::Tiling => {
            Refusal::new(StatusCode::CONFLICT, "the input is not ready yet")
        }
        _ => Refusal::new(StatusCode::BAD_REQUEST, "the scan has no source file"),
    })?;
    Ok(StoredScan {
        asset,
        input_path: job.input_path,
        placement: job.placement,
    })
}

struct ReadableScan {
    files_in_data_dir: Vec<PathBuf>,
    crs: DetectedCrs,
    metres_per_unit: MetresPerUnit,
}

fn readable_scan(data_dir: &Path, scan: &StoredScan) -> Result<ReadableScan, String> {
    let input = data_dir
        .join(scan.asset.id.to_string())
        .join(&scan.input_path);
    let paths = main_files(&input).map_err(|error| error.to_string())?;
    if let Some(other) = paths
        .iter()
        .map(|path| lowercase_extension(path))
        .find(|extension| !matches!(extension.as_str(), "las" | "laz"))
    {
        return Err(format!(
            "lidar tools read LAS and LAZ, and this point cloud is {other}: convert it and upload the result"
        ));
    }
    let upload = point_cloud_upload_reference(&scan.placement)?;
    let mut systems = paths
        .iter()
        .map(|path| tiletopia_ingest::point_cloud_crs(path, upload.crs.as_ref()));
    let crs = systems.next().ok_or("the scan has no files")?;
    if systems.any(|other| other != crs) {
        return Err(
            "the files of the scan are in several coordinate systems, upload them one by one"
                .to_string(),
        );
    }
    let metres_per_unit = metres_per_unit(&crs)?;
    let files = paths
        .iter()
        .map(|path| path.strip_prefix(data_dir).map(Path::to_path_buf))
        .collect::<Result<_, _>>()
        .map_err(|_| "the scan's files are not stored with it".to_string())?;
    Ok(ReadableScan {
        files_in_data_dir: files,
        crs,
        metres_per_unit,
    })
}

fn metres_per_unit(crs: &DetectedCrs) -> Result<MetresPerUnit, String> {
    let Some(definition) = crs.definition() else {
        // without a coordinate system a scan is in metres around its position
        return Ok(MetresPerUnit {
            horizontal: 1.0,
            vertical: 1.0,
        });
    };
    let units = definition.axis_units().map_err(|error| error.to_string())?;
    let horizontal = units.metres_per_projected_unit.ok_or(
        "the scan's coordinates are longitude and latitude or measured from the centre of the earth: convert it to a projected coordinate system in metres or feet and upload the result",
    )?;
    Ok(MetresPerUnit {
        horizontal,
        // heights without a vertical system are in the unit of the coordinates
        vertical: units.metres_per_height_unit.unwrap_or(horizontal),
    })
}

struct Heights {
    metres_per_unit: f64,
    known_reference: Option<String>,
}

fn heights_of(path: &Path, scan: &ReadableScan) -> Result<Heights, String> {
    let of_definition = match scan.crs.definition() {
        Some(definition) => HeightAxis::of(&definition).map_err(|error| error.to_string())?,
        None => None,
    };
    let axis = match of_definition {
        Some(axis) => Some(axis),
        None => height_axis_of_las_keys(path).map_err(|error| error.to_string())?,
    };
    Ok(Heights {
        metres_per_unit: axis
            .as_ref()
            .map_or(scan.metres_per_unit.vertical, |axis| axis.metres_per_unit),
        known_reference: axis.filter(|axis| axis.names_a_datum).map(|axis| {
            axis.vertical_crs_name()
                .unwrap_or("the ellipsoid")
                .to_string()
        }),
    })
}

fn crs_name(crs: &DetectedCrs) -> String {
    crs.definition()
        .and_then(|definition| definition.name().ok())
        .unwrap_or_else(|| "coordinates around its position".to_string())
}

fn same_horizontal_system(one: &DetectedCrs, other: &DetectedCrs) -> Result<bool, String> {
    let horizontal = |crs: &DetectedCrs| {
        definition_text(crs)
            .map(|definition| Crs::parse(&definition).map_err(|error| error.to_string()))
            .transpose()
    };
    Ok(match (horizontal(one)?, horizontal(other)?) {
        (Some(one), Some(other)) => one == other,
        (None, None) => one == other,
        _ => false,
    })
}

fn warnings_about_joining(
    data_dir: &Path,
    sources: &[StoredScan],
    readable: &[ReadableScan],
) -> Result<Vec<String>, String> {
    let [first, others @ ..] = readable else {
        return Err("there is no scan".to_string());
    };
    if others.is_empty() {
        return Ok(Vec::new());
    }
    let names = || sources.iter().map(|source| source.asset.name.as_str());
    if let Some((scan, name)) = readable
        .iter()
        .zip(names())
        .find(|(scan, _)| scan.crs == DetectedCrs::Unknown)
    {
        for file in &scan.files_in_data_dir {
            las_reader::open(&data_dir.join(file))
                .map_err(|error| format!("{name} cannot be read: {error}"))?;
        }
        return Err(format!(
            "{name} has no coordinate system, so it is not known where it lies beside the others: upload it again with a crs such as EPSG:25832"
        ));
    }
    let first_name = sources[0].asset.name.as_str();
    for (scan, name) in others.iter().zip(names().skip(1)) {
        if same_horizontal_system(&first.crs, &scan.crs)? {
            continue;
        }
        let (first_system, system) = (crs_name(&first.crs), crs_name(&scan.crs));
        let systems = match first_system == system {
            true => format!("{first_name} and {name} define {system} in different ways"),
            false => format!("{first_name} is in {first_system} and {name} is in {system}"),
        };
        return Err(format!(
            "{systems}: scans can be joined in one coordinate system only, so convert one of them and upload the result"
        ));
    }

    let mut heights = Vec::new();
    for (scan, name) in readable.iter().zip(names()) {
        for file in &scan.files_in_data_dir {
            let heights_of_file = heights_of(&data_dir.join(file), scan)
                .map_err(|error| format!("{name} cannot be read: {error}"))?;
            heights.push((name, heights_of_file));
        }
    }
    let (_, first_heights) = &heights[0];
    if let Some((name, other)) = heights
        .iter()
        .find(|(_, other)| (other.metres_per_unit - first_heights.metres_per_unit).abs() > 1e-9)
    {
        return Err(format!(
            "a unit of height is {} m in {first_name} and {} m in {name}: convert one of them and upload the result. Heights of a scan that does not name their unit count in the unit of its coordinates, and a crs with two codes such as EPSG:2992+6360 names both",
            first_heights.metres_per_unit, other.metres_per_unit
        ));
    }
    let mut known = heights
        .iter()
        .filter_map(|(name, heights)| Some((name, heights.known_reference.as_ref()?)));
    let Some((known_name, measured_from)) = known.next() else {
        return Ok(Vec::new());
    };
    if let Some((name, other)) = known.find(|(_, other)| *other != measured_from) {
        return Err(format!(
            "the heights of {known_name} are measured from {measured_from} and those of {name} from {other}: convert one of them and upload the result"
        ));
    }
    let unknown = heights
        .iter()
        .find(|(_, heights)| heights.known_reference.is_none());
    Ok(unknown
        .map(|(name, _)| {
            format!(
                "The heights of {known_name} are measured from {measured_from}, and {name} does not say what its heights are measured from. Check that the scans fit in height."
            )
        })
        .into_iter()
        .collect())
}

fn definition_text(crs: &DetectedCrs) -> Option<String> {
    crs.definition().map(|definition| match definition {
        CrsDef::Epsg(code) => format!("EPSG:{code}"),
        CrsDef::Proj(text) | CrsDef::Wkt(text) => text,
    })
}

fn epsg_of_rasters(crs: &DetectedCrs) -> Result<u32, String> {
    let advice = "upload it again with a crs such as EPSG:25832";
    let definition = definition_text(crs).ok_or_else(|| {
        format!("the scan has no coordinate system, and a raster needs one: {advice}")
    })?;
    let crs = Crs::parse(&definition).map_err(|error| error.to_string())?;
    if crs == Crs::web_mercator() {
        return Err(
            "a metre in Web Mercator is not a metre on the ground: convert the scan to another projected coordinate system and upload the result".to_string(),
        );
    }
    crs.epsg().ok_or_else(|| {
        format!("the scan's coordinate system has no EPSG code, and a raster needs one: {advice}")
    })
}

const SUGGESTED_CELL_SIZES: [f64; 14] = [
    0.05, 0.1, 0.2, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 50.0, 100.0, 200.0, 500.0,
];

fn spacing(scan: &Scan) -> f64 {
    let [width, depth, _] = scan.metres_across();
    (width * depth / scan.point_count() as f64).sqrt()
}

fn suggested_cell_size(scan: &Scan) -> f64 {
    let points_apart = spacing(scan);
    SUGGESTED_CELL_SIZES
        .into_iter()
        .find(|&cell_size| cell_size >= 2.0 * points_apart)
        .unwrap_or(500.0)
}

async fn describe_scan(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    let stored = stored_scan(&state, id, &claims).await?;
    let data_dir = state.data_dir.clone();
    tokio::task::spawn_blocking(move || {
        let ReadableScan {
            files_in_data_dir,
            crs,
            metres_per_unit,
        } = readable_scan(&data_dir, &stored)?;
        let paths: Vec<PathBuf> = files_in_data_dir
            .iter()
            .map(|file| data_dir.join(file))
            .collect();
        let scan = Scan::open(&paths, metres_per_unit).map_err(|error| error.to_string())?;
        let [width, depth, _] = scan.metres_across();
        let epsg = epsg_of_rasters(&crs);
        let cleaned = std::fs::read(
            data_dir
                .join(stored.asset.id.to_string())
                .join(CLEANING_SUMMARY),
        )
        .ok()
        .and_then(|summary| serde_json::from_slice::<Value>(&summary).ok());
        Ok(json!({
            "points": scan.point_count(),
            "width_metres": width,
            "depth_metres": depth,
            "spacing_metres": spacing(&scan),
            "suggested_cell_size": suggested_cell_size(&scan),
            "crs": epsg.as_ref().ok().map(|code| format!("EPSG:{code}")),
            "no_rasters_because": epsg.err(),
            "cleaned": cleaned,
        }))
    })
    .await
    .map_err(|error| Refusal::server("the scan could not be read", error))?
    .map(Json)
    .map_err(|reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunBody {
    input: Uuid,
    product: ScanProduct,
    cell_size: Option<f64>,
    name: Option<String>,
}

async fn run_scan_op(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<RunBody>, JsonRejection>,
) -> Result<(StatusCode, Extension<AuditedResource>, Json<StartedOp>), Refusal> {
    let claims = users::claims_from_headers(&headers)?;
    refuse_other_systems()?;
    let bad_request = |reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason);
    let Json(body) = body.map_err(|rejection| bad_request(rejection.body_text()))?;
    let name = body.name.map(checked_name).transpose()?;
    body.product.check().map_err(bad_request)?;
    if let Some(cell_size) = body.cell_size
        && !(0.01..=1000.0).contains(&cell_size)
    {
        return Err(bad_request("cell_size takes 0.01 to 1000".to_string()));
    }
    let mut sources = vec![stored_scan(&state, body.input, &claims).await?];
    for &id in body.product.joined_with() {
        if sources.iter().any(|source| source.asset.id == id) {
            return Err(bad_request(format!("the scan {id} is listed twice")));
        }
        sources.push(stored_scan(&state, id, &claims).await?);
    }
    if let Some(photo) = body.product.photo() {
        refuse_unusable_photo(&state, photo, &claims).await?;
    }
    let started = run_past_disconnect(async move {
        let server = ServerLimits {
            memory_bytes: state.job_queue.most_bytes_of_a_job(),
            data_dir: state.data_dir.clone(),
        };
        let result = tokio::task::spawn_blocking(move || {
            checked_result(&server, &sources, body.product, body.cell_size, name)
        })
        .await
        .map_err(|error| Refusal::server("the scan could not be checked", error))??;
        submit(state, claims.sub, result).await
    })
    .await?;
    let audited = AuditedResource(started.asset.id.to_string());
    Ok((StatusCode::ACCEPTED, Extension(audited), Json(started)))
}

async fn refuse_unusable_photo(
    state: &AppState,
    photo: Uuid,
    claims: &Claims,
) -> Result<(), Refusal> {
    let asset = viewable_asset(state, photo, claims)
        .await
        .map_err(|status| match status {
            StatusCode::NOT_FOUND => Refusal::new(status, format!("no asset {photo}")),
            status => status.into(),
        })?;
    match (asset.asset_type, asset.status) {
        (AssetType::Imagery, AssetStatus::Ready) => Ok(()),
        (AssetType::Imagery, _) => Err(Refusal::new(
            StatusCode::CONFLICT,
            "the photo is not ready yet",
        )),
        _ => Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            "colors_from is not an image",
        )),
    }
}

struct ServerLimits {
    memory_bytes: u64,
    data_dir: PathBuf,
}

// the most cells of any other raster op
const MOST_CELLS: u64 = 16384 * 16384;

fn mebibytes(bytes: u64) -> u64 {
    bytes >> 20
}

fn checked_result(
    server: &ServerLimits,
    sources: &[StoredScan],
    product: ScanProduct,
    cell_size: Option<f64>,
    name: Option<String>,
) -> Result<NewResult, Refusal> {
    let refuse = |reason: String| Refusal::new(StatusCode::BAD_REQUEST, reason);
    let readable = sources
        .iter()
        .map(|source| readable_scan(&server.data_dir, source))
        .collect::<Result<Vec<_>, _>>()
        .map_err(refuse)?;
    let notes = warnings_about_joining(&server.data_dir, sources, &readable).map_err(refuse)?;
    let (
        source,
        ReadableScan {
            crs,
            metres_per_unit,
            ..
        },
    ) = (&sources[0], &readable[0]);
    let gives_a_scan = product.gives_a_scan();
    let mut work = ScanWork {
        metres_per_horizontal_unit: metres_per_unit.horizontal,
        metres_per_height_unit: metres_per_unit.vertical,
        epsg: match gives_a_scan {
            true => None,
            false => Some(epsg_of_rasters(crs).map_err(refuse)?),
        },
        crs: definition_text(crs),
        files_in_data_dir: readable
            .iter()
            .flat_map(|scan| scan.files_in_data_dir.clone())
            .collect(),
        product,
        cell_size: 0.0,
        notes,
    };
    let scan = work.open(&server.data_dir).map_err(refuse)?;
    work.cell_size = cell_size.unwrap_or_else(|| suggested_cell_size(&scan));
    let reading = Reading {
        is_compressed: work
            .files_in_data_dir
            .iter()
            .any(|file| lowercase_extension(file) == "laz"),
        has_ground_class: scan
            .starts_with_ground_points()
            .map_err(|error| refuse(format!("the scan cannot be read: {error}")))?,
    };
    let excess = |steps: &Work, cell_size: f64| {
        let bytes = work.memory_bytes(steps, &scan);
        let seconds = steps.estimated_seconds(&scan, reading);
        let grid = CellGrid::covering(&scan, cell_size);
        if matches!(steps, Work::Raster(_)) && grid.cells() > MOST_CELLS {
            Some(format!(
                "Cells of {cell_size} m give a raster of {} x {}, and the largest is as many as 16384 x 16384",
                grid.columns, grid.rows
            ))
        } else if bytes > server.memory_bytes {
            Some(format!(
                "A scan of {} points needs {} MiB of memory for this, and a job on this server has {} MiB",
                scan.point_count(),
                mebibytes(bytes),
                mebibytes(server.memory_bytes)
            ))
        } else if seconds > LONGEST_ESTIMATED_RUN.as_secs_f64() {
            Some(format!(
                "A scan of {} points takes about {seconds:.0} seconds for this, and at most {} are allowed",
                scan.point_count(),
                LONGEST_ESTIMATED_RUN.as_secs()
            ))
        } else {
            None
        }
    };
    let steps = work.steps(work.cell_size).map_err(refuse)?;
    if let Some(reason) = excess(&steps, work.cell_size) {
        match steps {
            Work::Raster(_) => {}
            Work::Cleaning(_) => {
                return Err(refuse(format!(
                    "{reason}. Choose fewer steps, or split the scan. Removing stray points takes the most."
                )));
            }
            Work::Cutting(_) => {
                return Err(refuse(format!(
                    "{reason}. Join fewer scans, split the scan, or simplify the outline."
                )));
            }
        }
        let fits = |cell_size: f64| {
            work.steps(cell_size)
                .is_ok_and(|steps| excess(&steps, cell_size).is_none())
        };
        let finest = SUGGESTED_CELL_SIZES
            .into_iter()
            .find(|&larger| larger > work.cell_size && fits(larger));
        return Err(Refusal {
            finest_cell_size: finest,
            ..refuse(match finest {
                Some(finest) => format!("{reason}. Cells of {finest} m fit."),
                None => format!("{reason}. No cell size fits, so split the scan."),
            })
        });
    }
    refuse_untileable(server, &work, &scan).map_err(refuse)?;
    if let Some(photo) = work.product.photo() {
        work.photo(&server.data_dir, photo, &scan).map_err(refuse)?;
    }
    if let Work::Cutting(Some(cut)) = &steps {
        let [west, south, east, north] = cut.outline_in_file_coordinates.west_south_east_north();
        let [scan_west, scan_south, scan_east, scan_north] = scan
            .horizontal_extent()
            .map(|metres| metres / work.metres_per_horizontal_unit);
        if west > scan_east || east < scan_west || south > scan_north || north < scan_south {
            return Err(refuse("the outline does not touch the scan".to_string()));
        }
    }

    let grid = work.epsg.map(|epsg| {
        let grid = CellGrid::covering(&scan, work.cell_size);
        ResultGrid {
            crs: format!("EPSG:{epsg}"),
            cell_size: grid.cell_size,
            columns: grid.columns as usize,
            rows: grid.rows as usize,
        }
    });
    let settings = serde_json::to_value(&work.product)
        .map_err(|error| Refusal::server("the settings could not be stored", error))?;
    Ok(NewResult {
        name: name.unwrap_or_else(|| format!("{} of {}", work.product.title(), source.asset.name)),
        description: format!("{} of asset {}", described_op(&settings), source.asset.id),
        asset_type: match gives_a_scan {
            true => AssetType::PointCloud,
            false => AssetType::Imagery,
        },
        grid,
        placement: placement_of_result(sources, crs),
        stored: StoredJob {
            memory_bytes: work.memory_bytes(&steps, &scan),
            work: StoredWork::Scan(work),
        },
    })
}

fn placement_of_result(sources: &[StoredScan], crs: &DetectedCrs) -> ModelPlacement {
    let mut placement = sources[0].placement.clone();
    if sources.len() > 1
        && let Some(definition) = definition_text(crs)
    {
        placement.crs = Some(definition);
        placement.source_options.crs_overrides_the_files = true;
    }
    placement
}

fn refuse_untileable(server: &ServerLimits, work: &ScanWork, scan: &Scan) -> Result<(), String> {
    let ScanProduct::CleanedScan {
        kept_classes,
        spacing: None,
        ..
    } = &work.product
    else {
        return Ok(());
    };
    let tiling_bytes =
        tiletopia_ingest::bytes_held_by_point_cloud_tiling(&work.paths(&server.data_dir))
            .map_err(|error| error.to_string())?;
    if kept_classes.is_empty() && tiling_bytes > server.memory_bytes {
        return Err(format!(
            "the result would have up to {} points, too many to draw on this server: also thin the scan, or keep only some classes",
            scan.point_count()
        ));
    }
    Ok(())
}

async fn download_scan(
    State(state): State<Arc<AppState>>,
    RoutePath(id): RoutePath<Uuid>,
    request: Request,
) -> Result<Response, Refusal> {
    let claims = users::claims_from_headers(request.headers())?;
    let StoredScan {
        asset, input_path, ..
    } = stored_scan(&state, id, &claims).await?;
    let path = state.data_dir.join(asset.id.to_string()).join(input_path);
    if lowercase_extension(&path) != "laz" {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "only a scan stored as one LAZ file can be downloaded here",
        ));
    }
    served_download(
        &path,
        request,
        "application/vnd.laszip",
        &format!("scan-{id}.laz"),
    )
    .await
}

#[cfg(test)]
mod tests {
    use projicio_core::iso19111::{WktDialect, WktLayout};

    use super::*;

    #[test]
    fn the_filter_has_a_window_as_wide_as_the_widest_object() {
        let widest_window = |widest_object| {
            let ground = GroundSettings {
                widest_object,
                ..GroundSettings::default()
            };
            ground.filter().max_window_size
        };
        assert_eq!(
            [3.0, 33.0, 34.0, 200.0].map(widest_window),
            [3.0, 33.0, 65.0, 257.0]
        );
    }

    #[test]
    fn units_and_codes_come_from_the_horizontal_system() {
        let of = |definition: CrsDef| {
            let crs = DetectedCrs::from(definition);
            (
                metres_per_unit(&crs).map(|metres| [metres.horizontal, metres.vertical]),
                epsg_of_rasters(&crs),
            )
        };
        assert_eq!(of(CrsDef::Epsg(25832)), (Ok([1.0, 1.0]), Ok(25832)));
        let compound = CrsDef::Proj("EPSG:25832+7837".to_string());
        assert_eq!(of(compound), (Ok([1.0, 1.0]), Ok(25832)));
        // Oregon in international feet, heights in feet too
        assert_eq!(of(CrsDef::Epsg(2992)), (Ok([0.3048, 0.3048]), Ok(2992)));
        assert!(of(CrsDef::Epsg(4326)).0.is_err());
        assert!(of(CrsDef::Epsg(3857)).1.is_err());
    }

    #[test]
    fn an_outline_with_many_sides_at_one_height_takes_longer() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("scan.las");
        let mut writer = las::Writer::from_path(&file, las::Header::default()).unwrap();
        writer.write_point(las::Point::default()).unwrap();
        writer.close().unwrap();
        let metres = MetresPerUnit {
            horizontal: 1.0,
            vertical: 1.0,
        };
        let scan = Scan::open(&[file], metres).unwrap();
        let seconds = |corners: Vec<[f64; 2]>| {
            let cut = ScanCut {
                outline_in_file_coordinates: Outline::new(&[vec![corners]]).unwrap(),
                kept: KeptSide::Inside,
            };
            let reading = Reading {
                is_compressed: true,
                has_ground_class: false,
            };
            Work::Cutting(Some(cut)).estimated_seconds(&scan, reading)
        };
        let comb = (0..100_000).map(|corner| [f64::from(corner), f64::from(corner % 2)]);
        let triangle = vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]];
        assert!(seconds(comb.collect()) > 20.0 * seconds(triangle));
    }

    #[test]
    fn geotiff_keys_count_as_a_named_system_only_in_the_old_formats() {
        let work = ScanWork {
            files_in_data_dir: Vec::new(),
            metres_per_horizontal_unit: 1.0,
            metres_per_height_unit: 1.0,
            crs: Some("EPSG:25832".to_string()),
            epsg: None,
            product: ScanProduct::CutScan {
                joined_with: Vec::new(),
                outline: None,
                keep: Side::Inside,
            },
            cell_size: 1.0,
            notes: Vec::new(),
        };
        let warning = |format: u8| {
            let mut builder = las::Builder::from((1, 4));
            builder.point_format = las::point::Format::new(format).unwrap();
            let projected_crs_key = [1u16, 1, 0, 1, 3072, 0, 1, 25832];
            builder.vlrs.push(las::Vlr {
                user_id: "LASF_Projection".to_string(),
                record_id: 34735,
                description: String::new(),
                data: projected_crs_key
                    .iter()
                    .flat_map(|key| key.to_le_bytes())
                    .collect(),
            });
            work.warning_about_crs_in(&builder.into_header().unwrap())
                .unwrap()
        };
        assert_eq!(warning(3), None);
        let warning = warning(7).unwrap();
        assert!(warning.contains("does not name"), "{warning}");
    }

    #[test]
    fn systems_are_the_same_whether_named_by_code_or_by_text() {
        let utm = || DetectedCrs::from(CrsDef::Epsg(32632));
        let same = |crs: &str| {
            let other = parse_crs_definition(crs).unwrap().into();
            same_horizontal_system(&utm(), &other).unwrap()
        };
        assert!(same("EPSG:32632+5773"));
        assert!(!same("EPSG:32633"));
        assert!(!same_horizontal_system(&utm(), &DetectedCrs::Unknown).unwrap());
        let text = projicio_core::iso19111::Crs::from_user_input("EPSG:32632")
            .and_then(|crs| crs.to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine))
            .unwrap();
        assert!(same(&text));
    }
}
