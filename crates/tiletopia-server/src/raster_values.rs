mod cells;
mod statistics;
mod turns;
mod zones;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex as BlockingMutex};
use std::time::Instant;

use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::post;
use geoplumb::Bbox;
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::auth::Claims;
use crate::elevation::{DemFile, ElevationSources};
use crate::raster_ops::{
    BusyUsers, InputRaster, MOST_DOWNLOADED_TILES, OnlyTurnOfUser, Refusal, StoredInput,
    asset_input, check_heights_can_be_read, download_missing_heights,
};
use crate::{AppState, users};
use cells::{BlockCache, CellRaster, LonLat};
use statistics::{BandOfZone, MedianSearch, Statistic};
use turns::{LONGEST_REQUEST, Turns, Work, out_of_time};
use zones::{AreaGeometry, Zone, is_on_the_globe, rings_in_cells};

const MOST_POINTS: usize = 10_000;
const MOST_POLYGONS: usize = 1_000;
const MOST_POSITIONS: usize = 200_000;
const MOST_BODY_BYTES: usize = 8 << 20;
// one processor reads this many deflated 32 bit values in 9 seconds, and four such requests at once end after 42
const MOST_VALUES_READ: u64 = 1 << 27;
const MOST_ROW_SPANS: usize = 2_000_000;
const MOST_VALUES_KEPT: u64 = 1 << 20;
// a click runs beside a table of the same user
const POINTS_OF_A_CLICK: usize = 20;
const MOST_TABLES_AT_ONCE: usize = 4;

static USERS_WITH_A_TABLE: BusyUsers = BlockingMutex::new(BTreeSet::new());
// a table of a raster in blocks of 2048 by 2048 cells takes 110 MiB
static TABLES: Semaphore = Semaphore::const_new(MOST_TABLES_AT_ONCE);

pub(crate) fn raster_value_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/v1/raster-values", post(values_at_points))
        .route("/api/v1/raster-statistics", post(statistics_of_polygons))
        .layer(DefaultBodyLimit::max(MOST_BODY_BYTES))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PointsBody {
    raster: InputRaster,
    points: Vec<LonLat>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolygonsBody {
    raster: InputRaster,
    polygons: Vec<AreaGeometry>,
    statistics: Vec<Statistic>,
}

#[derive(Serialize)]
struct ValuesAtPoints {
    // counted from 1
    bands: Vec<usize>,
    // null for a point outside the raster, and for a band without a value there
    values: Vec<Option<Vec<Option<f64>>>>,
}

type StatisticsOfBand = BTreeMap<Statistic, Option<f64>>;

#[derive(Serialize)]
struct StatisticsOfPolygons {
    bands: Vec<usize>,
    polygons: Vec<Vec<StatisticsOfBand>>,
}

fn invalid(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::BAD_REQUEST, reason)
}

fn too_much(reason: impl Into<String>) -> Refusal {
    Refusal::new(StatusCode::PAYLOAD_TOO_LARGE, reason)
}

fn unusable(reason: String) -> Refusal {
    invalid(format!("the raster cannot be read: {reason}"))
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, Refusal> {
    body.map(|Json(body)| body)
        .map_err(|rejection| match rejection.status() {
            StatusCode::PAYLOAD_TOO_LARGE => too_much(format!(
                "one request takes {} MiB, send fewer places at once",
                MOST_BODY_BYTES >> 20
            )),
            _ => invalid(rejection.body_text()),
        })
}

async fn readable_input(
    state: &AppState,
    raster: InputRaster,
    claims: &Claims,
    areas: impl Iterator<Item = Bbox>,
) -> Result<StoredInput, Refusal> {
    match raster {
        InputRaster::Asset(id) => Ok(asset_input(state, id, claims).await?.stored),
        InputRaster::Terrain => {
            let elevation = state.elevation_sources();
            let files = height_files(&elevation, areas)?;
            download_missing_heights(&elevation, &files, &claims.sub).await?;
            Ok(StoredInput::Terrain { files })
        }
    }
}

// a grid of 45 by 45 one-degree cells
const MOST_HEIGHT_FILES: usize = 2_025;

fn height_files(
    elevation: &ElevationSources,
    areas: impl Iterator<Item = Bbox>,
) -> Result<Vec<DemFile>, Refusal> {
    // a place on a whole degree is in the files on both sides
    const PAST_THE_EDGE: f64 = 1e-6;
    let mut degree_cells = BTreeSet::new();
    for area in areas {
        let area = area.expand(PAST_THE_EDGE);
        let whole = |degrees: f64| degrees.floor() as i32;
        for south in whole(area.min_y)..=whole(area.max_y) {
            for west in whole(area.min_x)..=whole(area.max_x) {
                degree_cells.insert((south, west));
            }
        }
        if degree_cells.len() > MOST_HEIGHT_FILES {
            return Err(too_much(format!(
                "the places are in more than {MOST_HEIGHT_FILES} square degrees of terrain, send fewer at once"
            )));
        }
    }
    let files: Vec<DemFile> = degree_cells
        .into_iter()
        .flat_map(|(south, west)| {
            let (south, west) = (f64::from(south), f64::from(west));
            elevation.dem_files(&Bbox::new(west, south, west + 1.0, south + 1.0))
        })
        .collect();
    check_heights_can_be_read(elevation, &files, MOST_DOWNLOADED_TILES)?;
    Ok(files)
}

fn turn_for_a_table(user: &str) -> Result<OnlyTurnOfUser, Refusal> {
    OnlyTurnOfUser::take(&USERS_WITH_A_TABLE, user).ok_or_else(|| {
        Refusal::new(
            StatusCode::TOO_MANY_REQUESTS,
            "values for another table of yours are being read, run this one after that",
        )
    })
}

async fn off_the_async_threads<T: Send + 'static, W>(
    work: impl FnOnce(CancellationToken) -> W + Send + 'static,
) -> Result<T, Refusal>
where
    W: Future<Output = Result<T, Refusal>>,
{
    let client_left = CancellationToken::new();
    let _on_return = client_left.clone().drop_guard();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || runtime.block_on(work(client_left)))
        .await
        .map_err(|error| Refusal::server("the values could not be read", error))?
}

async fn values_at_points(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<PointsBody>, JsonRejection>,
) -> Result<Json<ValuesAtPoints>, Refusal> {
    let request_started = Instant::now();
    let claims = users::claims_from_headers(&headers)?;
    let PointsBody { raster, points } = json_body(body)?;
    if points.is_empty() {
        return Err(invalid("send at least one point"));
    }
    if points.len() > MOST_POINTS {
        return Err(too_much(format!(
            "{} points were sent, and one request takes {MOST_POINTS}",
            points.len()
        )));
    }
    if let Some(index) = points.iter().position(|point| !is_on_the_globe(*point)) {
        return Err(invalid(format!(
            "point {} is not a longitude from -180 to 180 and a latitude from -90 to 90",
            index + 1
        )));
    }
    let work = match points.len() > POINTS_OF_A_CLICK {
        true => Work::Table,
        false => Work::Click,
    };
    let table = match work {
        Work::Table => Some(turn_for_a_table(&claims.sub)?),
        Work::Click => None,
    };
    let places = points.iter().map(|[x, y]| Bbox::new(*x, *y, *x, *y));
    let input = readable_input(&state, raster, &claims, places).await?;
    let data_dir = state.data_dir.clone();
    off_the_async_threads(move |client_left| async move {
        let _table = table;
        let mut turns = Turns::begin(work, client_left, request_started).await;
        let raster = CellRaster::open(&data_dir, &input).map_err(unusable)?;
        let values = match raster.is_terrain() {
            true => heights_at(&raster, &points, &mut turns).await?,
            false => cells_at(&raster, &points, &mut turns).await?,
        };
        Ok(Json(ValuesAtPoints {
            bands: raster.bands.iter().map(|band| band + 1).collect(),
            values,
        }))
    })
    .await
}

async fn heights_at(
    raster: &CellRaster,
    points: &[LonLat],
    turns: &mut Turns,
) -> Result<Vec<Option<Vec<Option<f64>>>>, Refusal> {
    let mut heights = Vec::with_capacity(points.len());
    for point in points {
        turns.give_way().await?;
        let height = raster.height_at(*point).await.map_err(unusable)?;
        heights.push(Some(vec![(!height.is_nan()).then(|| raster.shown(height))]));
    }
    Ok(heights)
}

struct CellOfPoint {
    point: usize,
    column: usize,
    row: usize,
}

async fn cells_at(
    raster: &CellRaster,
    points: &[LonLat],
    turns: &mut Turns,
) -> Result<Vec<Option<Vec<Option<f64>>>>, Refusal> {
    let mut cells_of_blocks: BTreeMap<(usize, usize), Vec<CellOfPoint>> = BTreeMap::new();
    for (index, point) in points.iter().enumerate() {
        if let Some((column, row)) = raster.cell_at(*point) {
            cells_of_blocks
                .entry((row / raster.block_rows, column / raster.block_columns))
                .or_default()
                .push(CellOfPoint {
                    point: index,
                    column,
                    row,
                });
        }
    }
    let mut values = vec![None; points.len()];
    for cells in cells_of_blocks.values() {
        turns.give_way().await?;
        let span = |of: fn(&CellOfPoint) -> usize| {
            let positions = cells.iter().map(of);
            let first = positions.clone().min().expect("a block has a point");
            first..positions.max().expect("a block has a point") + 1
        };
        let (columns, rows) = (span(|cell| cell.column), span(|cell| cell.row));
        let (first_column, first_row) = (columns.start, rows.start);
        let read = raster.read(columns, rows).await.map_err(unusable)?;
        for CellOfPoint { point, column, row } in cells {
            let cell = (row - first_row) * read.columns + column - first_column;
            let of_bands = read.bands.iter().map(|band| {
                let value = band[cell];
                (!value.is_nan()).then(|| raster.shown(value))
            });
            values[*point] = Some(of_bands.collect());
        }
    }
    Ok(values)
}

fn check_polygons(polygons: &[AreaGeometry]) -> Result<(), Refusal> {
    if polygons.is_empty() {
        return Err(invalid("send at least one polygon"));
    }
    if polygons.len() > MOST_POLYGONS {
        return Err(too_much(format!(
            "{} polygons were sent, and one request takes {MOST_POLYGONS}",
            polygons.len()
        )));
    }
    let positions: usize = polygons.iter().map(AreaGeometry::positions).sum();
    if positions > MOST_POSITIONS {
        return Err(too_much(format!(
            "the polygons have {positions} corners, and one request takes {MOST_POSITIONS}: send fewer at once or simplify them"
        )));
    }
    let outside = |polygon: &AreaGeometry| !polygon.is_on_the_globe();
    if let Some(index) = polygons.iter().position(outside) {
        return Err(invalid(format!(
            "polygon {} has a corner that is not a longitude from -180 to 180 and a latitude from -90 to 90",
            index + 1
        )));
    }
    Ok(())
}

async fn statistics_of_polygons(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Result<Json<PolygonsBody>, JsonRejection>,
) -> Result<Json<StatisticsOfPolygons>, Refusal> {
    let request_started = Instant::now();
    let claims = users::claims_from_headers(&headers)?;
    let PolygonsBody {
        raster,
        polygons,
        statistics,
    } = json_body(body)?;
    check_polygons(&polygons)?;
    if statistics.is_empty() {
        return Err(invalid("name at least one of the statistics"));
    }
    let turn = turn_for_a_table(&claims.sub)?;
    let areas = polygons.iter().filter_map(AreaGeometry::bounds);
    let input = readable_input(&state, raster, &claims, areas).await?;
    let data_dir = state.data_dir.clone();
    let place = tokio::time::timeout(LONGEST_REQUEST, TABLES.acquire())
        .await
        .map_err(|_| out_of_time())?
        .map_err(|error| Refusal::server("the values could not be read", error))?;
    off_the_async_threads(move |client_left| async move {
        let (_turn, _place) = (turn, place);
        let mut turns = Turns::begin(Work::Table, client_left, request_started).await;
        let raster = CellRaster::open(&data_dir, &input).map_err(unusable)?;
        let zones = zones_of(&polygons, &raster, &mut turns).await?;
        drop(polygons);
        let zones = ZonesOnRaster {
            cache: BlockCache::new(&raster),
            raster: &raster,
            statistics: &statistics,
        }
        .read(&zones, &mut turns)
        .await?;
        Ok(Json(StatisticsOfPolygons {
            bands: raster.bands.iter().map(|band| band + 1).collect(),
            polygons: zones,
        }))
    })
    .await
}

async fn zones_of(
    polygons: &[AreaGeometry],
    raster: &CellRaster,
    turns: &mut Turns,
) -> Result<Vec<Zone>, Refusal> {
    let mut zones = Vec::with_capacity(polygons.len());
    let mut row_spans = 0;
    for (index, polygon) in polygons.iter().enumerate() {
        let refuse = |reason: String| invalid(format!("polygon {}: {reason}", index + 1));
        let rings = rings_in_cells(polygon, raster, turns, refuse).await?;
        turns.give_way().await?;
        let zone = Zone::new(&rings, raster).map_err(refuse)?;
        row_spans += zone.row_spans();
        if row_spans > MOST_ROW_SPANS {
            return Err(too_much(format!(
                "the outlines of polygons 1 to {} cross the rows of the raster too often. Send fewer polygons at once or simplify them",
                index + 1
            )));
        }
        zones.push(zone);
    }
    Ok(zones)
}

struct ZonesOnRaster<'a> {
    raster: &'a CellRaster,
    cache: BlockCache,
    statistics: &'a [Statistic],
}

impl ZonesOnRaster<'_> {
    fn asks_for(&self, statistic: Statistic) -> bool {
        self.statistics.contains(&statistic)
    }

    fn searches_median(&self, zone: &Zone) -> bool {
        self.asks_for(Statistic::Median)
            && zone.cells() * self.raster.bands.len() as u64 > MOST_VALUES_KEPT
    }

    fn check_size(&self, zones: &[Zone]) -> Result<(), Refusal> {
        let raster = self.raster;
        let bands = raster.bands.len() as u64;
        let values_of_a_block = (raster.block_columns * raster.block_rows) as u64 * bands;
        let mut blocks = HashSet::new();
        let mut in_zones = 0;
        let mut read_again = 0;
        for (index, zone) in zones.iter().enumerate() {
            let looks = match self.searches_median(zone) {
                true => MedianSearch::looks(raster.is_f32),
                false => 0,
            };
            let blocks_of_zone = zone.blocks(raster);
            read_again += looks * blocks_of_zone.len() as u64 * values_of_a_block;
            in_zones += (1 + looks) * zone.cells() * bands;
            blocks.extend(blocks_of_zone);
            let values = in_zones.max(blocks.len() as u64 * values_of_a_block + read_again);
            if values > MOST_VALUES_READ {
                let without_median = match looks {
                    0 => "",
                    _ => ", leave out the median, which reads a large polygon several times",
                };
                let polygons = match index {
                    0 => "polygon 1 needs".to_string(),
                    _ => format!("polygons 1 to {} need", index + 1),
                };
                return Err(too_much(format!(
                    "{polygons} {} million values of the raster, and one request reads {} million. Send fewer or smaller polygons at once{without_median}, or use a raster with larger cells",
                    values / 1_000_000,
                    MOST_VALUES_READ / 1_000_000
                )));
            }
        }
        Ok(())
    }

    async fn read(
        mut self,
        zones: &[Zone],
        turns: &mut Turns,
    ) -> Result<Vec<Vec<StatisticsOfBand>>, Refusal> {
        self.check_size(zones)?;
        let mut order: Vec<usize> = (0..zones.len()).collect();
        // neighbours after each other, so they find their blocks in the cache
        order.sort_by_key(|index| {
            zones[*index]
                .first_cell()
                .map(|(row, column)| (row as usize / self.raster.block_rows, column))
        });
        let mut answers = vec![Vec::new(); zones.len()];
        for index in order {
            answers[index] = self.statistics_of(&zones[index], turns).await?;
        }
        Ok(answers)
    }

    async fn visit(
        &mut self,
        zone: &Zone,
        turns: &mut Turns,
        mut add: impl FnMut(usize, &[f64]) -> Result<(), String>,
    ) -> Result<(), Refusal> {
        for index in zone.blocks(self.raster) {
            turns.give_way().await?;
            let block = self
                .cache
                .block(self.raster, index)
                .await
                .map_err(unusable)?;
            let spans = zone.spans_of_block(self.raster, index);
            for run in spans.runs() {
                for (band, values) in block.bands.iter().enumerate() {
                    add(band, &values[run.clone()]).map_err(unusable)?;
                }
            }
        }
        Ok(())
    }

    async fn statistics_of(
        &mut self,
        zone: &Zone,
        turns: &mut Turns,
    ) -> Result<Vec<StatisticsOfBand>, Refusal> {
        let searches_median = self.searches_median(zone);
        let keeps_values = self.asks_for(Statistic::Median) && !searches_median;
        let counts_classes = self.asks_for(Statistic::MostCommon);
        let mut bands: Vec<BandOfZone> = (0..self.raster.bands.len())
            .map(|_| BandOfZone::new(keeps_values, counts_classes))
            .collect();
        self.visit(zone, turns, |band, values| bands[band].add(values))
            .await?;
        if searches_median {
            let is_f32 = self.raster.is_f32;
            let mut searches: Vec<Option<MedianSearch>> = bands
                .iter()
                .map(|band| band.median_search(is_f32))
                .collect();
            for _ in 0..MedianSearch::looks(is_f32) {
                self.visit(zone, turns, |band, values| {
                    if let Some(search) = &mut searches[band] {
                        search.add(values);
                    }
                    Ok(())
                })
                .await?;
                searches
                    .iter_mut()
                    .flatten()
                    .for_each(MedianSearch::end_look);
            }
            for (band, search) in bands.iter_mut().zip(&searches) {
                if let Some(search) = search {
                    band.set_median(search.median());
                }
            }
        }
        Ok(bands
            .iter_mut()
            .map(|band| {
                band.finish();
                self.statistics
                    .iter()
                    .map(|statistic| (*statistic, band.value(*statistic, self.raster)))
                    .collect()
            })
            .collect())
    }
}
