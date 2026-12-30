mod sliced_file;

use js_sys::{Function, Uint8Array};
use serde::Serialize;
use sliced_file::SlicedFile;
use std::collections::BTreeMap;
use tiletopia_core::Tileset;
use tiletopia_core::bounding_volume::Aabb;
use tiletopia_core::crs::{
    AxisUnits, Coord3D, CrsDef, PointCloudRoute, ReprojError, Transformer, projected_systems_near,
};
use tiletopia_core::point_cloud_tiler::{
    CloudPoint, PlacedTile, PointCloud, PointCompression, TiledPointCloud,
};
use tiletopia_core::spatial::enu_to_ecef_matrix;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::crs_detect::{
    DetectedCrs, detect_crs_from_las_header, point_cloud_route_to_ecef,
};
use tiletopia_ingest::{IngestError, las_reader};
use wasm_bindgen::prelude::*;

struct ScanFile {
    name: String,
    reader: las::Reader,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
    point_count: usize,
    points_in_files: u64,
    one_point_in: u64,
    files_left_out: Vec<String>,
    coordinate_system: Option<String>,
    coordinate_system_problem: Option<String>,
    has_color: bool,
    common_heights: [f64; 2],
    common_intensities: [f64; 2],
    points_by_class: BTreeMap<u8, u64>,
}

type Position = [f64; 3];

struct Placement {
    earth: Option<EarthPlacement>,
    ground: Position,
    metres_per_unit: Position,
    root_transform: [f64; 16],
}

struct EarthPlacement {
    to_earth: PointCloudRoute,
    frame_at_ground: [f64; 16],
}

impl EarthPlacement {
    fn metres_per_unit_along(&self, axis: usize, position: Position) -> Result<f64, ReprojError> {
        const STEP: f64 = 1e-4;
        let mut beside = position;
        beside[axis] += STEP;
        let step_in_metres =
            distance_between(self.to_earth.apply(position)?, self.to_earth.apply(beside)?);
        Ok(step_in_metres / STEP)
    }
}

fn into_frame(frame: &[f64; 16], earth_position: Position) -> Position {
    std::array::from_fn(|column| {
        (0..3)
            .map(|axis| frame[4 * column + axis] * (earth_position[axis] - frame[12 + axis]))
            .sum()
    })
}

fn out_of_frame(frame: &[f64; 16], position: Position) -> Position {
    std::array::from_fn(|axis| {
        let rotated: f64 = (0..3)
            .map(|column| frame[4 * column + axis] * position[column])
            .sum();
        rotated + frame[12 + axis]
    })
}

impl Placement {
    fn on_earth(source: CrsDef, ground: Position) -> Result<Self, ReprojError> {
        let AxisUnits {
            metres_per_projected_unit: horizontal,
            metres_per_height_unit: vertical,
        } = source.axis_units()?;
        let metres_per_height_unit = vertical.or(horizontal).unwrap_or(1.0);
        let mut earth = EarthPlacement {
            to_earth: point_cloud_route_to_ecef(source)?,
            frame_at_ground: [0.0; 16],
        };
        let [x, y, z] = earth.to_earth.apply(ground)?;
        let geodetic = Transformer::new(CrsDef::Epsg(4978), CrsDef::Epsg(4979))
            .transform(Coord3D { x, y, z })?;
        let frame_at_height = |height: f64| {
            enu_to_ecef_matrix(geodetic.y.to_radians(), geodetic.x.to_radians(), height)
        };
        earth.frame_at_ground = frame_at_height(geodetic.z);
        let horizontal = match horizontal {
            Some(horizontal) => [horizontal; 2],
            None => [
                earth.metres_per_unit_along(0, ground)?,
                earth.metres_per_unit_along(1, ground)?,
            ],
        };
        let [metres_per_x, metres_per_y] = horizontal;
        Ok(Self {
            metres_per_unit: [metres_per_x, metres_per_y, metres_per_height_unit],
            earth: Some(earth),
            ground,
            root_transform: frame_at_height(0.0),
        })
    }

    fn on_empty_background(metres_per_unit: f64, ground: Position) -> Self {
        Self {
            earth: None,
            ground,
            metres_per_unit: [metres_per_unit; 3],
            root_transform: enu_to_ecef_matrix(0.0, 0.0, 0.0),
        }
    }

    fn metres_from_ground(&self, position: Position) -> Position {
        std::array::from_fn(|axis| {
            (position[axis] - self.ground[axis]) * self.metres_per_unit[axis]
        })
    }

    fn place(&self, position: Position) -> Result<Position, ReprojError> {
        match &self.earth {
            Some(earth) => Ok(into_frame(
                &earth.frame_at_ground,
                earth.to_earth.apply(position)?,
            )),
            None => Ok(self.metres_from_ground(position)),
        }
    }
}

struct PlacedScan {
    placement: Placement,
    bounds_in_tiles_order: Vec<Aabb>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PointReadout {
    position: Position,
    metres: Position,
    classification: u8,
    intensity: u16,
    color: Option<[u8; 3]>,
    metres_from_pick: f64,
    map_position: Position,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlacedTileset {
    tileset: Tileset,
    ground_height: f64,
    metres_per_height_unit: f64,
    true_height_transform: Option<[f64; 16]>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionChoice {
    projection: &'static str,
    longitude: f64,
    latitude: f64,
    kilometres_away: f64,
    systems: Vec<NamedSystem>,
}

#[derive(Debug, Serialize)]
struct NamedSystem {
    code: u32,
    name: &'static str,
}

const MOST_POINTS_IN_A_SLICE: usize = 3_000_000;

#[wasm_bindgen]
#[derive(Debug, Default)]
pub struct Slice {
    one_point_in: usize,
    places: Vec<f32>,
    colors: Vec<u8>,
    intensities: Vec<u16>,
    classifications: Vec<u8>,
}

#[wasm_bindgen]
impl Slice {
    #[wasm_bindgen(getter, js_name = onePointIn)]
    pub fn one_point_in(&self) -> usize {
        self.one_point_in
    }

    #[wasm_bindgen(getter)]
    pub fn places(&self) -> Vec<f32> {
        self.places.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn colors(&self) -> Vec<u8> {
        self.colors.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn intensities(&self) -> Vec<u16> {
        self.intensities.clone()
    }

    #[wasm_bindgen(getter)]
    pub fn classifications(&self) -> Vec<u8> {
        self.classifications.clone()
    }
}

#[wasm_bindgen]
pub struct Scan {
    tiled: TiledPointCloud,
    source: Option<CrsDef>,
    ground: Position,
    summary: Summary,
    placed: Option<PlacedScan>,
}

impl Scan {
    fn read(
        files: Vec<ScanFile>,
        most_points: u64,
        mut on_progress: impl FnMut(f64),
        mut on_preview: impl FnMut(PlacedPreview),
    ) -> Result<Self, String> {
        const POINTS_PER_PROGRESS: u64 = 1 << 18;
        const POINTS_PER_PREVIEW: u64 = 1 << 20;
        const ONE_PREVIEWED_IN: u64 = 1 << 6;
        let systems: Vec<DetectedCrs> = files
            .iter()
            .map(|file| detect_crs_from_las_header(file.reader.header()))
            .collect();
        let system = systems.first().cloned().ok_or("no files were opened")?;
        let (kept, left_out): (Vec<_>, Vec<_>) = files
            .into_iter()
            .zip(systems)
            .partition(|(_, file_system)| *file_system == system);

        let points_in_files: u64 = kept
            .iter()
            .map(|(file, _)| file.reader.header().number_of_points())
            .sum();
        let one_point_in = points_in_files.div_ceil(most_points).max(1);
        let mut cloud = PointCloud::default();
        cloud
            .try_reserve_exact(points_in_files.div_ceil(one_point_in) as usize)
            .map_err(|_| OUT_OF_MEMORY.to_string())?;
        let source = system.definition();
        let mut preview = Preview::new(source.clone());
        let mut points_read = 0;
        for (mut file, _) in kept {
            let in_file = |error: IngestError| format!("{}: {error}", file.name);
            for point in las_reader::points(&mut file.reader).map_err(in_file)? {
                let point = point.map_err(in_file)?;
                if points_read % ONE_PREVIEWED_IN == 0 {
                    point.push_to(&mut preview.points);
                }
                if points_read % one_point_in == 0 {
                    point.push_to(&mut cloud);
                }
                points_read += 1;
                if points_read % POINTS_PER_PROGRESS == 0 {
                    on_progress(points_read as f64 / points_in_files as f64);
                }
                if points_read % POINTS_PER_PREVIEW == 0
                    && let Some(placed) = preview.take_placed()
                {
                    on_preview(placed);
                }
            }
        }
        if cloud.points().is_empty() {
            return Err("the scan has no points".to_string());
        }

        let named = source.as_ref().map(|source| {
            point_cloud_route_to_ecef(source.clone())
                .and_then(|_| source.name())
                .map_err(|error| error.to_string())
        });
        let (coordinate_system, coordinate_system_problem) = match named {
            Some(Ok(name)) => (Some(name), None),
            Some(Err(problem)) => (None, Some(problem)),
            None => (None, None),
        };

        let tiled = TiledPointCloud::new(cloud, &TilingProgress::unreported())
            .expect("unreported progress never stops the tiling");
        let mut points_by_class = BTreeMap::new();
        for point in tiled.cloud().points() {
            *points_by_class.entry(point.classification).or_default() += 1;
        }
        let common_heights = common_range(&tiled, |point| tiled.cloud().position(point)[2]);
        Ok(Self {
            ground: ground_of(&tiled),
            source: source.filter(|_| coordinate_system.is_some()),
            summary: Summary {
                point_count: tiled.cloud().points().len(),
                points_in_files,
                one_point_in,
                files_left_out: left_out.into_iter().map(|(file, _)| file.name).collect(),
                coordinate_system,
                coordinate_system_problem,
                has_color: tiled.has_color(),
                common_heights,
                common_intensities: common_range(&tiled, |point| f64::from(point.intensity)),
                points_by_class,
            },
            tiled,
            placed: None,
        })
    }

    fn place(
        &mut self,
        placement: Placement,
        mut on_tile: impl FnMut(&str, &[u8]),
    ) -> Result<String, String> {
        let mut bounds_in_tiles_order = Vec::new();
        for tile in self.tiled.tiles() {
            let PlacedTile { bounds, content } = self
                .tiled
                .placed(
                    tile,
                    |position| placement.place(position),
                    at_ground_height,
                    PointCompression::None,
                )
                .map_err(|error| error.to_string())?;
            on_tile(&tile.file_name(), &content);
            bounds_in_tiles_order.push(bounds);
        }
        let placed_tileset = PlacedTileset {
            tileset: self.tiled.tileset(
                bounds_in_tiles_order.clone(),
                "",
                Some(placement.root_transform),
            ),
            ground_height: placement.ground[2],
            metres_per_height_unit: placement.metres_per_unit[2],
            true_height_transform: placement.earth.as_ref().map(|earth| earth.frame_at_ground),
        };
        self.placed = Some(PlacedScan {
            placement,
            bounds_in_tiles_order,
        });
        serde_json::to_string(&placed_tileset).map_err(|error| error.to_string())
    }

    fn earth_placement(&self, epsg_code: Option<u32>) -> Result<Placement, String> {
        let source = epsg_code.map(CrsDef::Epsg).or(self.source.clone());
        let source = source.ok_or("the scan has no coordinate system")?;
        Placement::on_earth(source, self.ground).map_err(|error| error.to_string())
    }

    fn nearest_point(&self, earth_position: Position) -> Result<Option<PointReadout>, String> {
        let PlacedScan {
            placement,
            bounds_in_tiles_order,
        } = self.placed.as_ref().ok_or("the scan is not placed yet")?;
        let pick = into_frame(&placement.root_transform, earth_position);
        let mut tiles: Vec<(f64, _)> = bounds_in_tiles_order
            .iter()
            .map(|bounds| distance_to_box(pick, bounds))
            .zip(self.tiled.tiles())
            .collect();
        tiles.sort_by(|(a, _), (b, _)| a.total_cmp(b));

        let mut nearest: Option<(f64, Position, &CloudPoint)> = None;
        for (distance_to_tile, tile) in tiles {
            if nearest.is_some_and(|(distance, ..)| distance <= distance_to_tile) {
                break;
            }
            for point in self.tiled.points_of(tile) {
                let placed = placement
                    .place(self.tiled.cloud().position(point))
                    .map_err(|error| error.to_string())?;
                let distance = distance_between(pick, placed);
                if nearest.is_none_or(|(least, ..)| distance < least) {
                    nearest = Some((distance, placed, point));
                }
            }
        }
        Ok(nearest.map(|(metres_from_pick, placed, point)| {
            let position = self.tiled.cloud().position(point);
            PointReadout {
                position,
                metres: placement.metres_from_ground(position),
                classification: point.classification,
                intensity: point.intensity,
                color: self.tiled.has_color().then_some(point.color),
                metres_from_pick,
                map_position: out_of_frame(&placement.root_transform, placed),
            }
        }))
    }

    fn slice(&self, from: Position, to: Position, width_metres: f64) -> Result<Slice, String> {
        let placed = self.placed.as_ref().ok_or("the scan is not placed yet")?;
        let placement = &placed.placement;
        let [from_x, from_y, _] = placement.metres_from_ground(from);
        let [to_x, to_y, _] = placement.metres_from_ground(to);
        let length = (to_x - from_x).hypot(to_y - from_y);
        if length == 0.0 {
            return Err("the two ends of the slice are at one place".to_string());
        }
        let [along_x, along_y] = [(to_x - from_x) / length, (to_y - from_y) / length];
        let place_in_slice = |point: &CloudPoint| {
            let [x, y, height] = placement.metres_from_ground(self.tiled.cloud().position(point));
            let [x, y] = [x - from_x, y - from_y];
            let along = x * along_x + y * along_y;
            let across = y * along_x - x * along_y;
            let inside = (0.0..=length).contains(&along) && across.abs() <= width_metres / 2.0;
            inside.then_some([along as f32, height as f32])
        };
        let points = self.tiled.cloud().points();
        let inside_count = points.iter().filter_map(place_in_slice).count();
        let one_point_in = inside_count.div_ceil(MOST_POINTS_IN_A_SLICE).max(1);

        let mut slice = Slice {
            one_point_in,
            ..Slice::default()
        };
        let inside = points
            .iter()
            .filter_map(|point| Some((point, place_in_slice(point)?)));
        for (point, place) in inside.step_by(one_point_in) {
            slice.places.extend(place);
            slice.colors.extend(point.color);
            slice.intensities.push(point.intensity);
            slice.classifications.push(point.classification);
        }
        Ok(slice)
    }

    fn projections_near(&self, longitude: f64, latitude: f64) -> Vec<ProjectionChoice> {
        const SAME_PLACE_KILOMETRES: f64 = 0.5;
        const MOST_CHOICES: usize = 10;
        let [x, y, _] = self.ground;
        let mut choices: Vec<ProjectionChoice> = Vec::new();
        for system in projected_systems_near(longitude, latitude, [x, y]) {
            let named = NamedSystem {
                code: system.code,
                name: system.name,
            };
            let same_place = choices.last_mut().filter(|choice| {
                system.kilometres_away - choice.kilometres_away < SAME_PLACE_KILOMETRES
            });
            if let Some(choice) = same_place {
                choice.systems.push(named);
                continue;
            }
            if choices.len() == MOST_CHOICES {
                break;
            }
            choices.push(ProjectionChoice {
                // EPSG names a projected system as "datum / projection"
                projection: system
                    .name
                    .split_once(" / ")
                    .map_or(system.name, |(_, projection)| projection),
                longitude: system.longitude,
                latitude: system.latitude,
                kilometres_away: system.kilometres_away,
                systems: vec![named],
            });
        }
        choices
    }
}

fn at_ground_height(bounds: &Aabb) -> Position {
    // ${POSITION} in a CesiumJS style is measured from a tile's origin, so its z is the height above ground
    let [x, y, _] = bounds.center();
    [x, y, 0.0]
}

struct PlacedPreview {
    tileset: Tileset,
    content: Vec<u8>,
}

struct Preview {
    source: Option<CrsDef>,
    placement: Option<Placement>,
    points: PointCloud,
}

impl Preview {
    fn new(source: Option<CrsDef>) -> Self {
        Self {
            source,
            placement: None,
            points: PointCloud::default(),
        }
    }

    fn take_placed(&mut self) -> Option<PlacedPreview> {
        let tiled = TiledPointCloud::new(
            std::mem::take(&mut self.points),
            &TilingProgress::unreported(),
        )
        .expect("unreported progress never stops the tiling");
        let placement = self.placement.get_or_insert_with(|| {
            let ground = ground_of(&tiled);
            self.source
                .take()
                .and_then(|source| Placement::on_earth(source, ground).ok())
                .unwrap_or_else(|| Placement::on_empty_background(1.0, ground))
        });
        let [tile] = tiled.tiles()[..] else {
            panic!("a preview has fewer points than one tile takes");
        };
        // points outside the system's reach fail again when the scan is placed, with the reason
        let PlacedTile { bounds, content } = tiled
            .placed(
                tile,
                |position| placement.place(position),
                at_ground_height,
                PointCompression::None,
            )
            .ok()?;
        Some(PlacedPreview {
            tileset: tiled.tileset(vec![bounds], "", Some(placement.root_transform)),
            content,
        })
    }
}

fn ground_of(tiled: &TiledPointCloud) -> Position {
    let mut bounds = Aabb::empty();
    for point in tiled.cloud().points() {
        bounds.expand_point(tiled.cloud().position(point));
    }
    let [x, y, _] = bounds.center();
    let [ground_height, _] = common_range(tiled, |point| tiled.cloud().position(point)[2]);
    [x, y, ground_height]
}

const OUT_OF_MEMORY: &str = "out of memory";

fn common_range(tiled: &TiledPointCloud, value: impl Fn(&CloudPoint) -> f64) -> [f64; 2] {
    const MOST_SAMPLES: usize = 1_000_000;
    let points = tiled.cloud().points();
    let stride = points.len().div_ceil(MOST_SAMPLES);
    let mut values: Vec<f64> = points.iter().step_by(stride).map(value).collect();
    values.sort_by(f64::total_cmp);
    let last = values.len() - 1;
    // scans have stray points far above and below
    [last / 100, last - last / 100].map(|index| values[index])
}

fn distance_between(a: Position, b: Position) -> f64 {
    let [x, y, z] = std::array::from_fn(|axis| a[axis] - b[axis]);
    f64::hypot(f64::hypot(x, y), z)
}

fn distance_to_box(position: Position, bounds: &Aabb) -> f64 {
    let nearest_in_box =
        std::array::from_fn(|axis| position[axis].clamp(bounds.min[axis], bounds.max[axis]));
    distance_between(position, nearest_in_box)
}

fn failed(reason: String) -> JsError {
    JsError::new(&reason)
}

fn emit_to(on_tile: &Function) -> impl FnMut(&str, &[u8]) {
    |name, content| {
        on_tile
            .call2(&JsValue::NULL, &name.into(), &Uint8Array::from(content))
            .expect("the tile callback does not throw");
    }
}

#[wasm_bindgen(js_name = openScan)]
pub fn open_scan(
    names: Vec<String>,
    lengths: Vec<f64>,
    read_slices: Vec<Function>,
    most_points: f64,
    on_progress: &Function,
    on_preview: &Function,
) -> Result<Scan, JsError> {
    let files = names
        .into_iter()
        .zip(lengths)
        .zip(read_slices)
        .map(|((name, length), read_slice)| {
            match las_reader::checked_reader(SlicedFile::new(read_slice, length as u64)) {
                Ok(reader) => Ok(ScanFile { name, reader }),
                Err(error) => Err(failed(format!("{name}: {error}"))),
            }
        })
        .collect::<Result<Vec<ScanFile>, JsError>>()?;
    let report_progress = |fraction_read: f64| {
        on_progress
            .call1(&JsValue::NULL, &fraction_read.into())
            .expect("the progress callback does not throw");
    };
    let show_preview = |PlacedPreview { tileset, content }: PlacedPreview| {
        let tileset = serde_json::to_string(&tileset).expect("a tileset is plain JSON");
        on_preview
            .call2(
                &JsValue::NULL,
                &tileset.into(),
                &Uint8Array::from(content.as_slice()),
            )
            .expect("the preview callback does not throw");
    };
    Scan::read(files, most_points as u64, report_progress, show_preview).map_err(failed)
}

#[wasm_bindgen]
impl Scan {
    #[wasm_bindgen(getter, js_name = summary)]
    pub fn summary_json(&self) -> Result<String, JsError> {
        Ok(serde_json::to_string(&self.summary)?)
    }

    #[wasm_bindgen(js_name = placeOnEarth)]
    pub fn place_on_earth(
        &mut self,
        epsg_code: Option<u32>,
        on_tile: &Function,
    ) -> Result<String, JsError> {
        let placement = self.earth_placement(epsg_code).map_err(failed)?;
        self.place(placement, emit_to(on_tile)).map_err(failed)
    }

    #[wasm_bindgen(js_name = placeOnEmptyBackground)]
    pub fn place_on_empty_background(
        &mut self,
        metres_per_unit: f64,
        on_tile: &Function,
    ) -> Result<String, JsError> {
        let placement = Placement::on_empty_background(metres_per_unit, self.ground);
        self.place(placement, emit_to(on_tile)).map_err(failed)
    }

    #[wasm_bindgen(js_name = nearestPoint)]
    pub fn nearest_point_json(&self, x: f64, y: f64, z: f64) -> Result<Option<String>, JsError> {
        let nearest = self.nearest_point([x, y, z]).map_err(failed)?;
        Ok(nearest
            .map(|readout| serde_json::to_string(&readout))
            .transpose()?)
    }

    #[wasm_bindgen(js_name = slice)]
    pub fn slice_between(
        &self,
        from: Vec<f64>,
        to: Vec<f64>,
        width_metres: f64,
    ) -> Result<Slice, JsError> {
        let position = |values: Vec<f64>| {
            Position::try_from(values).map_err(|_| JsError::new("a position is an x, a y and a z"))
        };
        self.slice(position(from)?, position(to)?, width_metres)
            .map_err(failed)
    }

    #[wasm_bindgen(js_name = projectionsNear)]
    pub fn projections_near_json(&self, longitude: f64, latitude: f64) -> Result<String, JsError> {
        Ok(serde_json::to_string(
            &self.projections_near(longitude, latitude),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::{Placement, Scan, ScanFile};
    use serde_json::Value;
    use std::io::Cursor;

    const OREGON_FEET_EPSG: u16 = 2992;
    const FOOT: f64 = 0.3048;
    const CORNER: [f64; 3] = [637_290.0, 851_209.0, 400.0];

    fn las_file(name: &str, epsg_code: Option<u16>, positions: &[[f64; 3]]) -> ScanFile {
        let mut builder = las::Builder::from((1, 2));
        builder.point_format = las::point::Format::new(2).unwrap();
        let hundredths = las::Transform {
            scale: 0.01,
            offset: 0.0,
        };
        builder.transforms = las::Vector {
            x: hundredths,
            y: hundredths,
            z: hundredths,
        };
        if let Some(epsg_code) = epsg_code {
            let projected_crs_key = [1, 1, 0, 1, 3072, 0, 1, epsg_code];
            builder.vlrs.push(las::Vlr {
                user_id: "LASF_Projection".to_string(),
                record_id: 34735,
                description: String::new(),
                data: projected_crs_key
                    .iter()
                    .flat_map(|key: &u16| key.to_le_bytes())
                    .collect(),
            });
        }
        let path = tempfile::NamedTempFile::with_suffix(".las")
            .unwrap()
            .into_temp_path();
        let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
        for (index, [x, y, z]) in positions.iter().enumerate() {
            writer
                .write_point(las::Point {
                    x: *x,
                    y: *y,
                    z: *z,
                    intensity: index as u16,
                    color: Some(las::Color::new(0xff00, 0x8000, 0)),
                    ..Default::default()
                })
                .unwrap();
        }
        writer.close().unwrap();
        ScanFile {
            name: name.to_string(),
            reader: las::Reader::new(Cursor::new(std::fs::read(&path).unwrap())).unwrap(),
        }
    }

    fn slope() -> Vec<[f64; 3]> {
        (0..40_000)
            .map(|index| {
                let [east, north] = [index % 200, index / 200].map(f64::from);
                [CORNER[0] + east, CORNER[1] + north, CORNER[2] + east / 10.0]
            })
            .collect()
    }

    fn read(files: Vec<ScanFile>, most_points: u64) -> Scan {
        Scan::read(files, most_points, |_| {}, |_| {}).unwrap()
    }

    fn world(root_transform: &Value, local: [f64; 3]) -> [f64; 3] {
        let cell = |index: usize| root_transform[index].as_f64().unwrap();
        std::array::from_fn(|axis| {
            (0..3)
                .map(|column| cell(4 * column + axis) * local[column])
                .sum::<f64>()
                + cell(12 + axis)
        })
    }

    #[test]
    fn a_pick_on_a_lowered_scan_reads_the_height_in_the_file() {
        let positions = slope();
        let mut scan = read(
            vec![las_file("slope.las", Some(OREGON_FEET_EPSG), &positions)],
            100_000,
        );
        assert_eq!(scan.ground[2], scan.summary.common_heights[0]);

        let placement = scan.earth_placement(None).unwrap();
        let picked = positions[12_345];
        let local = placement.place(picked).unwrap();
        let mut tile_count = 0;
        let tileset = scan.place(placement, |_, _| tile_count += 1).unwrap();
        assert!(tile_count > 1);
        let placed: Value = serde_json::from_str(&tileset).unwrap();
        let tileset = &placed["tileset"];
        assert_eq!(placed["groundHeight"], scan.ground[2]);
        assert_eq!(placed["metresPerHeightUnit"], FOOT);

        let height_above_ground = (picked[2] - scan.ground[2]) * FOOT;
        assert!((local[2] - height_above_ground).abs() < 0.01, "{local:?}");
        let beside = world(
            &tileset["root"]["transform"],
            [local[0] + 0.02, local[1], local[2]],
        );
        let readout = scan.nearest_point(beside).unwrap().unwrap();
        assert_eq!(readout.intensity, 12_345);
        assert_eq!(readout.color, Some([255, 128, 0]));
        for (read, written) in readout.position.iter().zip(picked) {
            assert!((read - written).abs() < 1e-3, "{readout:?}");
        }
        assert!(
            (readout.metres_from_pick - 0.02).abs() < 1e-3,
            "{readout:?}"
        );
        assert!(
            (readout.metres[2] - height_above_ground).abs() < 1e-3,
            "{readout:?}"
        );
    }

    #[test]
    fn a_scan_with_no_system_is_placed_by_a_map_click_without_reading_it_again() {
        let mut scan = read(vec![las_file("slope.las", None, &slope())], 100_000);
        assert_eq!(scan.summary.coordinate_system, None);
        assert!(scan.earth_placement(None).is_err());
        let flat = Placement::on_empty_background(1.0, scan.ground);
        scan.place(flat, |_, _| {}).unwrap();

        let choices = scan.projections_near(-123.1, 44.1);
        assert_eq!(choices[0].projection, "Oregon GIC Lambert (ft)");
        let mut codes: Vec<u32> = choices[0]
            .systems
            .iter()
            .map(|system| system.code)
            .collect();
        codes.sort();
        assert_eq!(codes, [2992, 2994, 3644, 6557, 6868]);
        assert!(choices[1].kilometres_away > 100.0, "{choices:?}");

        let placement = scan.earth_placement(Some(codes[0])).unwrap();
        scan.place(placement, |_, _| {}).unwrap();
    }

    #[test]
    fn a_file_in_another_system_is_left_out_by_name() {
        let corner = [CORNER];
        let files = vec![
            las_file("east.las", Some(OREGON_FEET_EPSG), &corner),
            las_file(
                "munich.las",
                Some(25832),
                &[[691_600.0, 5_334_760.0, 500.0]],
            ),
            las_file("west.las", Some(OREGON_FEET_EPSG), &corner),
        ];
        let scan = read(files, 100);
        assert_eq!(scan.summary.files_left_out, ["munich.las"]);
        assert_eq!(scan.summary.point_count, 2);
    }

    #[test]
    fn a_scan_past_the_limit_keeps_evenly_spaced_points_across_its_files() {
        let positions = slope();
        let (first, second) = positions.split_at(15_001);
        let files = vec![
            las_file("a.las", None, first),
            las_file("b.las", None, second),
        ];
        let scan = read(files, 15_000);
        assert_eq!(scan.summary.one_point_in, 3);
        assert_eq!(scan.summary.points_in_files, 40_000);
        assert_eq!(scan.summary.point_count, 13_334);
    }

    #[test]
    fn a_slice_has_every_point_within_its_width_and_between_its_ends() {
        let mut scan = read(
            vec![las_file("slope.las", Some(OREGON_FEET_EPSG), &slope())],
            100_000,
        );
        let placement = scan.earth_placement(None).unwrap();
        scan.place(placement, |_, _| {}).unwrap();
        let along_row_50 = |east: f64| [CORNER[0] + east, CORNER[1] + 50.0, CORNER[2]];

        let slice = scan
            .slice(along_row_50(20.0), along_row_50(120.0), 2.1 * FOOT)
            .unwrap();

        let rows_within_width = 3;
        assert_eq!(slice.one_point_in, 1);
        assert_eq!(slice.intensities.len(), rows_within_width * 101);
        assert_eq!(slice.places.len(), 2 * slice.intensities.len());
        for ([along, height], intensity) in slice
            .places
            .as_chunks::<2>()
            .0
            .iter()
            .zip(&slice.intensities)
        {
            let east = f64::from(intensity % 200);
            let expected_height = (CORNER[2] + east / 10.0 - scan.ground[2]) * FOOT;
            assert!(
                (f64::from(*along) - (east - 20.0) * FOOT).abs() < 1e-2,
                "{along}"
            );
            assert!(
                (f64::from(*height) - expected_height).abs() < 1e-2,
                "{height}"
            );
        }
    }

    #[test]
    fn a_scan_in_degrees_is_measured_in_metres() {
        let placement =
            Placement::on_earth(tiletopia_core::crs::CrsDef::Epsg(4326), [11.5, 48.0, 500.0])
                .unwrap();
        // pyproj.Geod(ellps="WGS84").inv over 0.001 degrees at 48 north gives 74.625354 m east and 111.190332 m north
        let [east, north, up] = placement.metres_from_ground([11.501, 48.001, 503.0]);
        assert!((east - 74.625_354).abs() < 0.01, "{east}");
        assert!((north - 111.190_332).abs() < 0.01, "{north}");
        assert_eq!(up, 3.0);
    }

    #[test]
    fn stray_points_do_not_set_the_ground() {
        let mut positions = slope();
        positions.push([CORNER[0], CORNER[1], -9_000.0]);
        let scan = read(vec![las_file("slope.las", None, &positions)], 100_000);
        assert!(scan.ground[2] >= CORNER[2], "{:?}", scan.ground);
    }

    #[test]
    fn previews_arrive_while_a_scan_is_read_at_the_place_the_scan_gets() {
        let positions: Vec<[f64; 3]> = slope().into_iter().cycle().take(1_100_000).collect();
        let file = las_file("slope.las", Some(OREGON_FEET_EPSG), &positions);
        let mut previews = Vec::new();
        let keep = |preview| previews.push(preview);
        let scan = Scan::read(vec![file], 100_000, |_| {}, keep).unwrap();

        let [preview] = &previews[..] else {
            panic!("{} previews", previews.len());
        };
        assert!(preview.content.starts_with(b"glTF"));
        let full = scan.earth_placement(None).unwrap().root_transform;
        let previewed = preview.tileset.root.transform.unwrap();
        for (previewed, full) in previewed.iter().zip(full) {
            assert!((previewed - full).abs() < 1.0, "{previewed} {full}");
        }
    }
}
