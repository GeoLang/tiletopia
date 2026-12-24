mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use common::decode_tile;
use terrano_core::{
    BandedRaster, CogParams, Compression, GeoKeyDirectory, Predictor, Raster, SampleFormat,
    write_cog_bands,
};
use tiletopia_core::spatial::geodetic_to_ecef;
use tiletopia_server::global_terrain::{GlobalTerrain, GlobalTerrainSettings};
use tiletopia_server::osm_buildings::{OsmBuildings, OsmBuildingsSettings};
use tiletopia_server::{AppState, router};
use tiletopia_terrain::global_dem::TerrainTileCoord;
use tower::ServiceExt;

const CELL: &str = "Copernicus_DSM_COG_10_N46_00_E007_00_DEM";
const CELL_PIXELS: usize = 480;
const QUANTIZED_MAX: f64 = 32767.0;
// quantizing truncates, so a decoded vertex sits up to one step off the position its height was sampled at
const POSITION_SLACK_METRES: f64 = 0.01;

fn cell_path() -> String {
    format!("/{CELL}/{CELL}.tif")
}

fn water_body_mask_path() -> String {
    format!("/{CELL}/AUXFILES/{}_WBM.tif", CELL.trim_end_matches("_DEM"))
}

// inside the longitudes of INSIDE_CELL
const LAKE_WEST_SHORE: f64 = 7.1;

fn water_body_mask() -> Vec<u8> {
    let pixel = 1.0 / CELL_PIXELS as f64;
    let half_pixel = pixel / 2.0;
    let origin = (7.0 - half_pixel, 47.0 + half_pixel);
    float_cog(CELL_PIXELS, CELL_PIXELS, origin, pixel, 0, |_, column| {
        let longitude = 7.0 + column as f64 * pixel;
        // copernicus water body masks have 2 for a lake
        if longitude > LAKE_WEST_SHORE {
            2.0
        } else {
            0.0
        }
    })
}

fn dem_height(latitude: f64, longitude: f64) -> f64 {
    500.0 + 1000.0 * (latitude - 46.0) + 300.0 * (longitude - 7.0)
}

fn geoid_undulation(latitude: f64) -> f64 {
    20.0 + 0.5 * latitude
}

fn float_cog(
    width: usize,
    height: usize,
    origin: (f64, f64),
    pixel: f64,
    overview_levels: u32,
    value_at: impl Fn(usize, usize) -> f64,
) -> Vec<u8> {
    banded_float_cog(
        width,
        height,
        origin,
        pixel,
        overview_levels,
        |row, column| [value_at(row, column)],
    )
}

fn banded_float_cog<const BANDS: usize>(
    width: usize,
    height: usize,
    origin: (f64, f64),
    pixel: f64,
    overview_levels: u32,
    values_at: impl Fn(usize, usize) -> [f64; BANDS],
) -> Vec<u8> {
    let bands = (0..BANDS)
        .map(|band| {
            let data = (0..height * width)
                .map(|at| values_at(at / width, at % width)[band])
                .collect();
            Raster::from_vec(width, height, data, pixel, f64::NAN).unwrap()
        })
        .collect();
    let raster = BandedRaster::new(bands).unwrap();
    let params = CogParams {
        tile_width: 128,
        tile_height: 128,
        overview_levels,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: origin.0,
        origin_y: origin.1,
        pixel_width: pixel,
        pixel_height: pixel,
        compression: Compression::Deflate,
        predictor: Predictor::None,
        striped: false,
        nodata: None,
        format: SampleFormat::F32,
        palette: None,
        mask: false,
    };
    let mut bytes = Vec::new();
    write_cog_bands(&raster, &params, &mut bytes).unwrap();
    bytes
}

fn dem_samples(origin: (f64, f64)) -> Vec<u8> {
    let pixel = 1.0 / CELL_PIXELS as f64;
    float_cog(CELL_PIXELS, CELL_PIXELS, origin, pixel, 2, |row, column| {
        dem_height(47.0 - row as f64 * pixel, 7.0 + column as f64 * pixel)
    })
}

fn geoid_samples(origin: (f64, f64)) -> Vec<u8> {
    float_cog(360, 181, origin, 1.0, 0, |row, _| {
        geoid_undulation(90.0 - row as f64)
    })
}

fn dem_cell() -> Vec<u8> {
    let half_pixel = 0.5 / CELL_PIXELS as f64;
    // terrano's write_cog tags PixelIsArea, whose origin is the corner of the first pixel
    dem_samples((7.0 - half_pixel, 47.0 + half_pixel))
}

fn geoid_grid() -> Vec<u8> {
    // terrano's write_cog tags PixelIsArea, whose origin is the corner of the first pixel
    geoid_samples((-180.5, 90.5))
}

const SEA_FLOOR_BELOW_SURFACE: f64 = 4000.0;

fn coarse_dem(surface_at: impl Fn(f64, f64) -> f64) -> Vec<u8> {
    banded_float_cog(360, 181, (-180.5, 90.5), 1.0, 0, |row, column| {
        let (latitude, longitude) = (90.0 - row as f64, -180.0 + column as f64);
        let surface = surface_at(latitude, longitude);
        let water_percent = if longitude < 0.0 { 100.0 } else { 0.0 };
        [surface, surface - SEA_FLOOR_BELOW_SURFACE, water_percent]
    })
}

const RASTER_TYPE_GEO_KEY: u16 = 1025;
const GEO_KEY_DIRECTORY_TAG: u16 = 34735;

fn marked_pixel_is_point(mut cog: Vec<u8>) -> Vec<u8> {
    let u16_at = |at: usize| usize::from(u16::from_le_bytes([cog[at], cog[at + 1]]));
    let u32_at = |at: usize| u32::from_le_bytes(cog[at..at + 4].try_into().unwrap()) as usize;
    let first_ifd = u32_at(4);
    let directory_entry = (0..u16_at(first_ifd))
        .map(|entry| first_ifd + 2 + entry * 12)
        .find(|&at| u16_at(at) == usize::from(GEO_KEY_DIRECTORY_TAG))
        .unwrap();
    let keys = u32_at(directory_entry + 8);
    let raster_type_key = (0..u16_at(keys + 6))
        .map(|key| keys + 8 + key * 8)
        .find(|&at| u16_at(at) == usize::from(RASTER_TYPE_GEO_KEY))
        .unwrap();
    // geotiff RasterPixelIsPoint is value 2 of GTRasterTypeGeoKey
    cog[raster_type_key + 6..raster_type_key + 8].copy_from_slice(&2u16.to_le_bytes());
    cog
}

type ServedRequests = Arc<Mutex<Vec<(String, u64)>>>;

fn requested_range(headers: &HeaderMap) -> (u64, u64) {
    let value = headers[header::RANGE].to_str().unwrap();
    let (first, last) = value
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    (first.parse().unwrap(), last.parse().unwrap())
}

async fn serve_files(files: HashMap<String, Vec<u8>>) -> (String, ServedRequests) {
    let requests: ServedRequests = Arc::default();
    let recorder = Arc::clone(&requests);
    let files = Arc::new(files);
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let files = Arc::clone(&files);
        let recorder = Arc::clone(&recorder);
        async move {
            let path = uri.path().to_string();
            let (first, last) = requested_range(&headers);
            let Some(bytes) = files.get(&path) else {
                recorder.lock().unwrap().push((path, 0));
                return (StatusCode::NOT_FOUND, HeaderMap::new(), Vec::new());
            };
            let last = last.min(bytes.len() as u64 - 1);
            recorder.lock().unwrap().push((path, last - first + 1));
            let mut answer = HeaderMap::new();
            answer.insert(
                header::CONTENT_RANGE,
                format!("bytes {first}-{last}/{}", bytes.len())
                    .parse()
                    .unwrap(),
            );
            (
                StatusCode::PARTIAL_CONTENT,
                answer,
                bytes[first as usize..=last as usize].to_vec(),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), requests)
}

struct Harness {
    state: Arc<AppState>,
    requests: ServedRequests,
    dem_cell_bytes: usize,
    cache: tempfile::TempDir,
}

impl Harness {
    async fn new(cache_bytes: u64, ion_asset_id: Option<i64>) -> Harness {
        Harness::serving(dem_cell(), geoid_grid(), cache_bytes, ion_asset_id).await
    }

    async fn serving(
        dem_cell: Vec<u8>,
        geoid_grid: Vec<u8>,
        cache_bytes: u64,
        ion_asset_id: Option<i64>,
    ) -> Harness {
        Self::open(dem_cell, geoid_grid, None, cache_bytes, ion_asset_id).await
    }

    async fn open(
        dem_cell: Vec<u8>,
        geoid_grid: Vec<u8>,
        coarse: Option<Vec<u8>>,
        cache_bytes: u64,
        ion_asset_id: Option<i64>,
    ) -> Harness {
        let dem_cell_bytes = dem_cell.len();
        let mut files = HashMap::from([
            (cell_path(), dem_cell),
            (water_body_mask_path(), water_body_mask()),
            ("/geoid.tif".to_string(), geoid_grid),
        ]);
        let coarse_is_set = coarse.is_some();
        if let Some(bytes) = coarse {
            files.insert("/coarse.tif".to_string(), bytes);
        }
        let (base, requests) = serve_files(files).await;
        let cache = tempfile::tempdir().unwrap();
        let global_terrain = GlobalTerrain::new(GlobalTerrainSettings {
            dem_url: Some(base.clone()),
            geoid_url: Some(format!("{base}/geoid.tif")),
            coarse_url: coarse_is_set.then(|| format!("{base}/coarse.tif")),
            cache_dir: Some(cache.path().to_path_buf()),
            cache_bytes,
            ion_asset_id,
            bathymetry_ion_asset_id: None,
        });
        Harness {
            state: common::test_state_with_global_terrain(global_terrain).await,
            requests,
            dem_cell_bytes,
            cache,
        }
    }

    fn requests_for(&self, path: &str) -> Vec<u64> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(requested, _)| requested == path)
            .map(|(_, length)| *length)
            .collect()
    }

    fn cached_tile(&self, relative_path: &str) -> std::path::PathBuf {
        let source_directories: Vec<_> = std::fs::read_dir(self.cache.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(source_directories.len(), 1, "{source_directories:?}");
        source_directories[0].join(relative_path)
    }

    fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    async fn get(&self, uri: &str) -> (StatusCode, Vec<u8>) {
        let response = router(Arc::clone(&self.state))
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, body.to_vec())
    }

    async fn refusal(&self, coord: &TerrainTileCoord) -> String {
        let (status, body) = self
            .get(&format!(
                "/api/v1/terrain/global/{}/{}/{}.terrain",
                coord.zoom, coord.x, coord.y
            ))
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        String::from_utf8_lossy(&body).into_owned()
    }

    async fn extended_tile(&self, layer: &str, coord: &TerrainTileCoord) -> common::DecodedTile {
        let uri = format!(
            "/api/v1/terrain/{layer}/{}/{}/{}.terrain?extensions=octvertexnormals-watermask",
            coord.zoom, coord.x, coord.y
        );
        let (status, body) = self.get(&uri).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        decode_tile(&body)
    }

    async fn tile(&self, coord: &TerrainTileCoord) -> Vec<u8> {
        let uri = format!(
            "/api/v1/terrain/global/{}/{}/{}.terrain",
            coord.zoom, coord.x, coord.y
        );
        let (status, body) = self.get(&uri).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{uri}: {}",
            String::from_utf8_lossy(&body)
        );
        body
    }
}

fn tile_containing(zoom: u32, longitude: f64, latitude: f64) -> TerrainTileCoord {
    let span = 180.0 / 2f64.powi(zoom as i32);
    TerrainTileCoord {
        zoom,
        x: ((longitude + 180.0) / span) as u32,
        y: ((latitude + 90.0) / span) as u32,
    }
}

fn assert_heights(bytes: &[u8], coord: &TerrainTileCoord, expected: impl Fn(f64, f64) -> f64) {
    let tile = decode_tile(bytes);
    let tolerance = (tile.max_height - tile.min_height) / QUANTIZED_MAX + POSITION_SLACK_METRES;
    for [longitude, latitude, height] in tile.vertices(coord) {
        let want = expected(latitude, longitude);
        assert!(
            (height - want).abs() <= tolerance,
            "height {height} at ({longitude}, {latitude}), expected {want} within {tolerance}"
        );
    }
}

// rows 31 to 117 and columns 15 to 100 of the cell, inside its first 128-pixel tile
const INSIDE_CELL: TerrainTileCoord = TerrainTileCoord {
    zoom: 10,
    x: 1064,
    y: 778,
};

#[tokio::test(flavor = "multi_thread")]
async fn a_tile_reads_one_window_and_lands_on_the_ellipsoid() {
    let harness = Harness::new(1 << 30, None).await;
    let bytes = harness.tile(&INSIDE_CELL).await;

    let cell_reads = harness.requests_for(&cell_path());
    assert_eq!(
        cell_reads.len(),
        2,
        "a header read and one window read: {cell_reads:?}"
    );
    assert!(
        (cell_reads[1] as usize) < harness.dem_cell_bytes / 4,
        "the window read {} of {} bytes",
        cell_reads[1],
        harness.dem_cell_bytes
    );
    assert!(harness.requests_for("/geoid.tif").len() <= 2);

    assert_heights(&bytes, &INSIDE_CELL, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn pixel_is_point_files_keep_their_samples_on_the_tiepoint() {
    let harness = Harness::serving(
        marked_pixel_is_point(dem_samples((7.0, 47.0))),
        marked_pixel_is_point(geoid_samples((-180.0, 90.0))),
        1 << 30,
        None,
    )
    .await;
    let bytes = harness.tile(&INSIDE_CELL).await;
    assert_heights(&bytes, &INSIDE_CELL, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_request_is_served_from_the_disk_cache() {
    let harness = Harness::new(1 << 30, None).await;
    let first = harness.tile(&INSIDE_CELL).await;
    let reads_after_first = harness.request_count();

    let second = harness.tile(&INSIDE_CELL).await;
    assert_eq!(harness.request_count(), reads_after_first);
    assert_eq!(first, second);
    assert!(harness.cached_tile("10/1064/778.terrain").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn ground_with_no_cell_is_sea_level_on_the_geoid() {
    let harness = Harness::new(1 << 30, None).await;
    let ocean =
        "/Copernicus_DSM_COG_10_N46_00_E010_00_DEM/Copernicus_DSM_COG_10_N46_00_E010_00_DEM.tif";

    let coord = tile_containing(10, 10.1, 46.8);
    let bytes = harness.tile(&coord).await;
    assert_heights(&bytes, &coord, |latitude, _| geoid_undulation(latitude));
    assert_eq!(harness.requests_for(ocean).len(), 1);

    let neighbour = TerrainTileCoord {
        x: coord.x + 1,
        ..coord
    };
    harness.tile(&neighbour).await;
    assert_eq!(
        harness.requests_for(ocean).len(),
        1,
        "a missing cell is asked for once"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn layer_json_advertises_the_levels_served_and_the_copernicus_notice() {
    let harness = Harness::new(1 << 30, None).await;
    let (status, body) = harness.get("/api/v1/terrain/global/layer.json").await;
    assert_eq!(status, StatusCode::OK);
    let layer: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert!(
        layer["attribution"]
            .as_str()
            .unwrap()
            .contains("produced using Copernicus WorldDEM-30")
    );
    let available = layer["available"].as_array().unwrap();
    for (level, ranges) in available.iter().enumerate() {
        let (x_tiles, y_tiles) = TerrainTileCoord::grid_at_zoom(level as u32);
        assert_eq!(ranges[0]["endX"], x_tiles - 1);
        assert_eq!(ranges[0]["endY"], y_tiles - 1);
    }

    let deepest = (available.len() - 1) as u32;
    assert_eq!(layer["maxzoom"], deepest);
    harness.tile(&tile_containing(deepest, 7.1, 46.85)).await;
    let past = tile_containing(deepest + 1, 7.1, 46.85);
    let (status, _) = harness
        .get(&format!(
            "/api/v1/terrain/global/{}/{}/{}.terrain",
            past.zoom, past.x, past.y
        ))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn levels_below_seven_carry_the_geoid_alone() {
    let harness = Harness::new(1 << 30, None).await;
    let coord = tile_containing(3, 7.5, 46.5);
    let bytes = harness.tile(&coord).await;
    assert_heights(&bytes, &coord, |latitude, _| geoid_undulation(latitude));
    assert!(harness.requests_for(&cell_path()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn levels_below_seven_read_the_coarse_dem() {
    let harness = Harness::open(
        dem_cell(),
        geoid_grid(),
        Some(coarse_dem(dem_height)),
        1 << 30,
        None,
    )
    .await;
    let coord = tile_containing(3, 7.5, 46.5);
    let bytes = harness.tile(&coord).await;
    assert_heights(&bytes, &coord, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });
    assert!(
        harness.requests_for(&cell_path()).is_empty(),
        "a coarse tile does not open one-degree cells"
    );
    assert!(!harness.requests_for("/coarse.tif").is_empty());

    let (status, body) = harness.get("/api/v1/terrain/global/layer.json").await;
    assert_eq!(status, StatusCode::OK);
    let layer: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        layer["description"]
            .as_str()
            .unwrap()
            .contains("configured coarse DEM"),
        "{}",
        layer["description"]
    );

    let detailed = harness.tile(&INSIDE_CELL).await;
    assert_heights(&detailed, &INSIDE_CELL, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });
    assert_eq!(harness.requests_for(&cell_path()).len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_gap_in_the_coarse_dem_names_the_file() {
    let harness = Harness::open(
        dem_cell(),
        geoid_grid(),
        Some(coarse_dem(|_, _| f64::NAN)),
        1 << 30,
        None,
    )
    .await;
    let coord = tile_containing(3, 7.5, 46.5);
    let refusal = harness.refusal(&coord).await;
    assert!(refusal.contains("/coarse.tif"), "{refusal}");
    assert!(refusal.contains("no value"), "{refusal}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coarse_dem_with_one_band_names_the_command_that_builds_one() {
    let one_band = float_cog(360, 181, (-180.5, 90.5), 1.0, 0, |_, _| 10.0);
    let harness = Harness::open(dem_cell(), geoid_grid(), Some(one_band), 1 << 30, None).await;
    let refusal = harness.refusal(&tile_containing(3, 7.5, 46.5)).await;
    assert!(refusal.contains("tiletopia build-coarse-dem"), "{refusal}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coarse_dem_that_does_not_cover_the_globe_names_the_file() {
    let local = float_cog(8, 8, (7.0, 47.0), 0.01, 0, |_, _| 10.0);
    let harness = Harness::open(dem_cell(), geoid_grid(), Some(local), 1 << 30, None).await;
    let coord = tile_containing(3, 7.5, 46.5);
    let (status, body) = harness
        .get(&format!(
            "/api/v1/terrain/global/{}/{}/{}.terrain",
            coord.zoom, coord.x, coord.y
        ))
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = String::from_utf8_lossy(&body);
    assert!(message.contains("/coarse.tif"), "{message}");
    assert!(message.contains("does not cover the globe"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_coarse_dem_with_no_overviews_too_fine_for_a_tile_names_the_file() {
    let pixel = 0.125;
    let fine = banded_float_cog(
        2880,
        1441,
        (-180.0 - pixel / 2.0, 90.0 + pixel / 2.0),
        pixel,
        0,
        |_, _| [10.0, 10.0, 0.0],
    );
    let harness = Harness::open(dem_cell(), geoid_grid(), Some(fine), 1 << 30, None).await;
    let (status, body) = harness.get("/api/v1/terrain/global/0/0/0.terrain").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = String::from_utf8_lossy(&body);
    assert!(message.contains("/coarse.tif"), "{message}");
    assert!(message.contains("overviews"), "{message}");

    let coord = tile_containing(3, 7.5, 46.5);
    let bytes = harness.tile(&coord).await;
    assert_heights(&bytes, &coord, |latitude, _| {
        10.0 + geoid_undulation(latitude)
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn coarse_tiles_on_either_side_of_the_antimeridian_meet_at_one_height() {
    let harness = Harness::open(
        dem_cell(),
        geoid_grid(),
        Some(coarse_dem(|_, longitude| longitude)),
        1 << 30,
        None,
    )
    .await;
    let (columns, _) = TerrainTileCoord::grid_at_zoom(3);
    for x in [0, columns - 1] {
        let coord = TerrainTileCoord { zoom: 3, x, y: 4 };
        let tile = decode_tile(&harness.tile(&coord).await);
        let tolerance = (tile.max_height - tile.min_height) / QUANTIZED_MAX + POSITION_SLACK_METRES;
        let seam: Vec<[f64; 3]> = tile
            .vertices(&coord)
            .into_iter()
            .filter(|[longitude, _, _]| longitude.abs() == 180.0)
            .collect();
        assert!(
            !seam.is_empty(),
            "tile {x} has no vertex on the antimeridian"
        );
        for [longitude, latitude, height] in seam {
            let want = -180.0 + geoid_undulation(latitude);
            assert!(
                (height - want).abs() <= tolerance,
                "tile {x}: height {height} at ({longitude}, {latitude}), expected {want}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_coarse_url_is_not_answered_from_tiles_cached_before_it() {
    let (base, _) = serve_files(HashMap::from([
        (cell_path(), dem_cell()),
        ("/geoid.tif".to_string(), geoid_grid()),
        ("/coarse.tif".to_string(), coarse_dem(dem_height)),
    ]))
    .await;
    let cache = tempfile::tempdir().unwrap();
    let coord = tile_containing(3, 7.5, 46.5);
    let uri = format!(
        "/api/v1/terrain/global/{}/{}/{}.terrain",
        coord.zoom, coord.x, coord.y
    );
    let mut served = Vec::new();
    for coarse_url in [None, Some(format!("{base}/coarse.tif"))] {
        let state =
            common::test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
                dem_url: Some(base.clone()),
                geoid_url: Some(format!("{base}/geoid.tif")),
                coarse_url,
                cache_dir: Some(cache.path().to_path_buf()),
                cache_bytes: 1 << 30,
                ion_asset_id: None,
                bathymetry_ion_asset_id: None,
            }))
            .await;
        let response = router(state)
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        served.push(
            axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        );
    }

    assert_heights(&served[0], &coord, |latitude, _| geoid_undulation(latitude));
    assert_heights(&served[1], &coord, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_drops_the_oldest_tile_past_its_cap() {
    let first = TerrainTileCoord {
        zoom: 2,
        x: 0,
        y: 0,
    };
    let second = TerrainTileCoord {
        zoom: 2,
        x: 1,
        y: 0,
    };
    let tile_bytes = Harness::new(1 << 30, None).await.tile(&first).await.len() as u64;

    let harness = Harness::new(tile_bytes + tile_bytes / 2, None).await;
    harness.tile(&first).await;
    harness.tile(&second).await;
    assert!(!harness.cached_tile("2/0/0.terrain").exists());
    assert!(harness.cached_tile("2/1/0.terrain").is_file());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfigured_layer_names_what_is_missing() {
    const DEM_URL: &str = "TILETOPIA_GLOBAL_TERRAIN_DEM_URL";
    const GEOID_URL: &str = "TILETOPIA_GLOBAL_TERRAIN_GEOID_URL";
    const CACHE_DIR: &str = "TILETOPIA_GLOBAL_TERRAIN_CACHE_DIR";

    let layer_refusal = |state: Arc<AppState>| async move {
        let response = router(state)
            .oneshot(
                Request::builder()
                    .uri("/api/v1/terrain/global/layer.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8_lossy(&body).into_owned()
    };

    let message = layer_refusal(common::test_state().await).await;
    for variable in [DEM_URL, GEOID_URL, CACHE_DIR] {
        assert!(message.contains(variable), "{variable} in {message}");
    }

    let partly_configured = GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some("http://dem.test".to_string()),
        geoid_url: None,
        coarse_url: None,
        cache_dir: None,
        cache_bytes: 1 << 30,
        ion_asset_id: None,
        bathymetry_ion_asset_id: None,
    });
    let message =
        layer_refusal(common::test_state_with_global_terrain(partly_configured).await).await;
    assert!(!message.contains(DEM_URL), "{message}");
    assert!(message.contains(GEOID_URL), "{message}");
    assert!(message.contains(CACHE_DIR), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_configured_ion_id_resolves_to_the_global_layer() {
    let harness = Harness::new(1 << 30, Some(4242)).await;
    let (status, body) = harness.get("/v1/assets/4242/endpoint").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let endpoint: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(endpoint["type"], "TERRAIN");
    assert!(
        endpoint["url"]
            .as_str()
            .unwrap()
            .ends_with("/api/v1/terrain/global/")
    );
    assert!(
        endpoint["url"]
            .as_str()
            .unwrap()
            .starts_with(common::TEST_ION_BASE_URL)
    );
    let attribution = &endpoint["attributions"][0];
    assert!(
        attribution["html"]
            .as_str()
            .unwrap()
            .contains("Copernicus WorldDEM-30")
    );
    assert_eq!(attribution["collapsible"], false);

    // cesium appends layer.json to the endpoint url
    let url = endpoint["url"].as_str().unwrap();
    let root = url.strip_prefix(common::TEST_ION_BASE_URL).unwrap();
    let (status, body) = harness.get(&format!("{root}layer.json")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let layer: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layer["format"], "quantized-mesh-1.0");
    let tile_template = layer["tiles"][0].as_str().unwrap();
    let tile_path = tile_template
        .replace("{z}", &INSIDE_CELL.zoom.to_string())
        .replace("{x}", &INSIDE_CELL.x.to_string())
        .replace("{y}", &INSIDE_CELL.y.to_string())
        .replace("{version}", layer["version"].as_str().unwrap());
    let (status, tile) = harness.get(&format!("{root}{tile_path}")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tile));
    assert_heights(&tile, &INSIDE_CELL, |latitude, longitude| {
        dem_height(latitude, longitude) + geoid_undulation(latitude)
    });

    let (status, _) = harness.get("/v1/assets/4243/endpoint").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test(flavor = "multi_thread")]
async fn ion_id_one_stays_the_global_layer_after_the_first_upload() {
    let harness = Harness::new(1 << 30, Some(1)).await;

    assert_eq!(common::uploaded_ion_id(&harness.state).await, 5);
    assert_eq!(common::uploaded_ion_id(&harness.state).await, 6);

    let (status, body) = harness.get("/v1/assets/1/endpoint").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let endpoint: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(endpoint["type"], "TERRAIN");
    assert!(
        endpoint["url"]
            .as_str()
            .unwrap()
            .ends_with("/api/v1/terrain/global/")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_id_counter_steps_over_a_reserved_id_it_reaches_later() {
    let harness = Harness::new(1 << 30, Some(6)).await;

    assert_eq!(common::uploaded_ion_id(&harness.state).await, 5);
    assert_eq!(common::uploaded_ion_id(&harness.state).await, 7);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_ion_id_an_asset_already_holds() {
    let state = common::test_state().await;
    assert_eq!(common::uploaded_ion_id(&state).await, 5);
    let holder = state.db.get_asset_by_ion_id(5).await.unwrap().unwrap().0;

    let global_terrain = GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: None,
        geoid_url: None,
        coarse_url: None,
        cache_dir: None,
        cache_bytes: 1 << 30,
        ion_asset_id: Some(5),
        bathymetry_ion_asset_id: None,
    });
    let refusal = tiletopia_server::ion_compat::reserve_ion_ids(
        &state.db,
        &tiletopia_server::ion_compat::fixed_ion_ids(
            &global_terrain,
            &common::unconfigured_osm_buildings(),
            None,
        ),
    )
    .await
    .unwrap_err();

    assert!(
        refusal.contains("TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID"),
        "{refusal}"
    );
    assert!(refusal.contains(&holder.id.to_string()), "{refusal}");
    assert!(refusal.contains("cloud.ply"), "{refusal}");
}

#[tokio::test(flavor = "multi_thread")]
async fn buildings_stand_on_the_lowest_terrain_under_their_corners() {
    let (base, _) = serve_files(HashMap::from([
        (cell_path(), dem_cell()),
        ("/geoid.tif".to_string(), geoid_grid()),
    ]))
    .await;
    let terrain_cache = tempfile::tempdir().unwrap();
    let global_terrain = GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some(base.clone()),
        geoid_url: Some(format!("{base}/geoid.tif")),
        coarse_url: None,
        cache_dir: Some(terrain_cache.path().to_path_buf()),
        cache_bytes: 1 << 30,
        ion_asset_id: None,
        bathymetry_ion_asset_id: None,
    });
    let tiles = f64::from(1u32 << 15);
    let x = ((7.45 + 180.0) / 360.0 * tiles).floor();
    let y = ((46.55 + 90.0) / 180.0 * tiles).floor();
    let longitude = -180.0 + (x + 0.5) * 360.0 / tiles;
    let latitude = -90.0 + (y + 0.5) * 180.0 / tiles;
    let half = 0.0001;
    let ring = [
        [longitude - half, latitude - half],
        [longitude + half, latitude - half],
        [longitude + half, latitude + half],
        [longitude - half, latitude + half],
    ];
    let (overpass_url, _) = common::serve_overpass(
        Vec::new(),
        common::overpass_buildings(&[(
            &ring,
            serde_json::json!({ "building": "yes", "building:levels": "2" }),
        )]),
    )
    .await;
    let buildings_cache = tempfile::tempdir().unwrap();
    let osm_buildings = OsmBuildings::new(
        OsmBuildingsSettings {
            overpass_url: Some(overpass_url),
            extract: None,
            cache_dir: Some(buildings_cache.path().to_path_buf()),
            cache_bytes: 1 << 30,
            ion_asset_id: None,
        },
        &global_terrain,
    )
    .unwrap();
    let state = common::test_state_with_global_layers(global_terrain, osm_buildings).await;
    let get = |uri: String| {
        let state = Arc::clone(&state);
        async move {
            let response = router(state)
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (status, body.to_vec())
        }
    };

    let (status, body) = get(format!("/api/v1/buildings/osm/content/15/{x}/{y}.glb")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let positions = common::glb_earth_centred_positions(&body);
    let ground = ring
        .iter()
        .map(|&[corner_longitude, corner_latitude]| {
            dem_height(corner_latitude, corner_longitude) + geoid_undulation(corner_latitude)
        })
        .fold(f64::INFINITY, f64::min);
    for &[corner_longitude, corner_latitude] in &ring {
        for height in [ground, ground + 2.0 * 3.0] {
            let expected = geodetic_to_ecef(
                corner_latitude.to_radians(),
                corner_longitude.to_radians(),
                height,
            );
            let nearest = positions
                .iter()
                .map(|position| {
                    ((position[0] - expected[0]).powi(2)
                        + (position[1] - expected[1]).powi(2)
                        + (position[2] - expected[2]).powi(2))
                    .sqrt()
                })
                .fold(f64::INFINITY, f64::min);
            assert!(
                nearest < 0.05,
                "no vertex at {corner_longitude}, {corner_latitude}, {height} m: nearest is {nearest} m away"
            );
        }
    }

    let (status, body) = get("/api/v1/buildings/osm/tileset.json".to_string()).await;
    assert_eq!(status, StatusCode::OK);
    let tileset: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        tileset["extras"]["ground"]
            .as_str()
            .unwrap()
            .contains("global terrain")
    );
}

fn edge_normals(
    tile: &common::DecodedTile,
    along: impl Fn(&common::DecodedTile, usize) -> Option<u16>,
) -> Vec<(u16, [u8; 2])> {
    let normals = tile.octahedral_normals.as_ref().unwrap();
    let mut edge: Vec<(u16, [u8; 2])> = (0..normals.len())
        .filter_map(|vertex| Some((along(tile, vertex)?, normals[vertex])))
        .collect();
    edge.sort();
    edge
}

#[tokio::test(flavor = "multi_thread")]
async fn neighbouring_tiles_have_the_same_normals_on_their_shared_edge() {
    let rough = |latitude: f64, longitude: f64| {
        ((latitude * 5.0).floor() * 7919.0 + (longitude * 3.0).floor() * 104729.0)
            .rem_euclid(3000.0)
    };
    let harness = Harness::open(
        dem_cell(),
        geoid_grid(),
        Some(coarse_dem(rough)),
        1 << 30,
        None,
    )
    .await;
    let east_edge = |tile: &common::DecodedTile, vertex: usize| {
        (f64::from(tile.u[vertex]) == QUANTIZED_MAX).then(|| tile.v[vertex])
    };
    let west_edge =
        |tile: &common::DecodedTile, vertex: usize| (tile.u[vertex] == 0).then(|| tile.v[vertex]);
    let last_column = TerrainTileCoord::grid_at_zoom(4).0 - 1;
    // the third pair meets on the antimeridian and the last one inside the copernicus cell
    for (zoom, west, east, y) in [
        (4, 16, 17, 12),
        (6, 66, 67, 48),
        (4, last_column, 0, 12),
        (10, 1064, 1065, 778),
    ] {
        let west_tile = harness
            .extended_tile("global", &TerrainTileCoord { zoom, x: west, y })
            .await;
        let east_tile = harness
            .extended_tile("global", &TerrainTileCoord { zoom, x: east, y })
            .await;
        let shared = edge_normals(&west_tile, east_edge);
        assert_eq!(shared.len(), 65);
        assert_eq!(shared, edge_normals(&east_tile, west_edge), "level {zoom}");
        let distinct: std::collections::HashSet<_> = shared.iter().map(|(_, n)| n).collect();
        assert!(zoom > 6 || distinct.len() > 5, "{distinct:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gets_the_extensions_its_accept_header_lists() {
    let harness = Harness::new(1 << 30, None).await;
    let (_, layer) = harness.get("/api/v1/terrain/global/layer.json").await;
    let layer: serde_json::Value = serde_json::from_slice(&layer).unwrap();
    assert_eq!(
        layer["extensions"],
        serde_json::json!(["octvertexnormals", "watermask"])
    );

    let uri = "/api/v1/terrain/global/10/1064/778.terrain";
    for (accept, has_normals, has_mask) in [
        ("*/*", false, false),
        (
            "application/vnd.quantized-mesh;extensions=octvertexnormals,*/*;q=0.01",
            true,
            false,
        ),
        (
            "application/vnd.quantized-mesh;extensions=octvertexnormals-watermask,*/*;q=0.01",
            true,
            true,
        ),
    ] {
        let response = router(Arc::clone(&harness.state))
            .oneshot(
                Request::builder()
                    .uri(uri)
                    .header(header::ACCEPT, accept)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let varies_on_accept = response
            .headers()
            .get_all(header::VARY)
            .iter()
            .any(|value| value == "accept");
        assert!(varies_on_accept, "{:?}", response.headers());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let tile = decode_tile(&body);
        assert_eq!(tile.octahedral_normals.is_some(), has_normals, "{accept}");
        assert_eq!(tile.water_mask.is_some(), has_mask, "{accept}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_water_mask_follows_the_copernicus_water_bodies() {
    let harness = Harness::new(1 << 30, None).await;
    let mask = harness
        .extended_tile("global", &INSIDE_CELL)
        .await
        .water_mask
        .unwrap();
    assert_eq!(mask.len(), 256 * 256);
    let [west, _, east, _] = INSIDE_CELL.bounds();
    let shore = ((LAKE_WEST_SHORE - west) / (east - west) * 256.0) as usize;
    for row in [0, 100, 255] {
        assert_eq!(mask[row * 256 + shore - 5], 0);
        assert_eq!(mask[row * 256 + shore + 5], 255);
    }

    let ocean = harness
        .extended_tile("global", &tile_containing(10, 10.1, 46.8))
        .await;
    assert_eq!(ocean.water_mask.unwrap(), [255]);
    // without a coarse dem there is nothing to say where water is
    let low = harness
        .extended_tile("global", &tile_containing(3, 7.5, 46.5))
        .await;
    assert_eq!(low.water_mask, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_copernicus_has_not_released_reads_the_coarse_dem() {
    let harness = Harness::open(
        dem_cell(),
        geoid_grid(),
        Some(coarse_dem(|latitude, longitude| {
            if latitude == 41.0 && longitude == 44.0 {
                1000.0
            } else {
                0.0
            }
        })),
        1 << 30,
        None,
    )
    .await;
    let coord = tile_containing(10, 44.5, 40.5);
    let tile = harness.extended_tile("global", &coord).await;
    assert_eq!(tile.water_mask.as_deref(), Some(&[0][..]));
    // the cell has one coarse sample, which is its north west corner
    assert_heights(&harness.tile(&coord).await, &coord, |latitude, _| {
        1000.0 + geoid_undulation(latitude)
    });
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cell_with_heights_and_no_water_body_mask_names_the_missing_file() {
    let (base, _) = serve_files(HashMap::from([
        (cell_path(), dem_cell()),
        ("/geoid.tif".to_string(), geoid_grid()),
    ]))
    .await;
    let cache = tempfile::tempdir().unwrap();
    let state = common::test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some(base.clone()),
        geoid_url: Some(format!("{base}/geoid.tif")),
        coarse_url: None,
        cache_dir: Some(cache.path().to_path_buf()),
        cache_bytes: 1 << 30,
        ion_asset_id: None,
        bathymetry_ion_asset_id: None,
    }))
    .await;
    let response = router(state)
        .oneshot(
            Request::builder()
                .uri("/api/v1/terrain/global/10/1064/778.terrain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let message = String::from_utf8_lossy(&body);
    assert!(message.contains("_WBM.tif answered 404"), "{message}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bathymetry_serves_the_sea_floor_of_a_coarse_dem_on_disk() {
    let (base, _) = serve_files(HashMap::from([
        (cell_path(), dem_cell()),
        ("/geoid.tif".to_string(), geoid_grid()),
    ]))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let coarse = directory.path().join("coarse.tif");
    std::fs::write(&coarse, coarse_dem(|_, _| 0.0)).unwrap();
    let state = common::test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some(base.clone()),
        geoid_url: Some(format!("{base}/geoid.tif")),
        coarse_url: Some(format!("file://{}", coarse.display())),
        cache_dir: Some(directory.path().join("cache")),
        cache_bytes: 1 << 30,
        ion_asset_id: None,
        bathymetry_ion_asset_id: Some(2426648),
    }))
    .await;
    let harness = Harness {
        state,
        requests: Arc::default(),
        dem_cell_bytes: 0,
        cache: directory,
    };

    let (status, body) = harness.get("/v1/assets/2426648/endpoint").await;
    assert_eq!(status, StatusCode::OK);
    let endpoint: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        endpoint["url"]
            .as_str()
            .unwrap()
            .ends_with("/api/v1/terrain/bathymetry/")
    );
    let (status, body) = harness.get("/api/v1/terrain/bathymetry/layer.json").await;
    assert_eq!(status, StatusCode::OK);
    let layer: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layer["extensions"], serde_json::json!(["octvertexnormals"]));
    assert!(
        layer["attribution"]
            .as_str()
            .unwrap()
            .contains("ETOPO 2022")
    );

    let coord = tile_containing(8, -40.0, 30.0);
    let floor = harness.extended_tile("bathymetry", &coord).await;
    assert!(floor.octahedral_normals.is_some());
    assert_eq!(floor.water_mask, None);
    for [_, latitude, height] in floor.vertices(&coord) {
        let want = geoid_undulation(latitude) - SEA_FLOOR_BELOW_SURFACE;
        assert!((height - want).abs() < 0.1, "{height}, expected {want}");
    }
    // the same tile of the terrain layer is the sea surface
    let surface = harness.extended_tile("global", &coord).await;
    assert!(surface.min_height > 0.0, "{}", surface.min_height);

    let (status, _) = harness
        .get("/api/v1/terrain/bathymetry/9/0/0.terrain")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let without_coarse = Harness::new(1 << 30, None).await;
    let (status, body) = without_coarse
        .get("/api/v1/terrain/bathymetry/layer.json")
        .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = String::from_utf8_lossy(&body);
    assert!(
        message.contains("TILETOPIA_GLOBAL_TERRAIN_COARSE_URL"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tile_wider_than_the_overviews_averages_the_ground_between_its_vertices() {
    // columns alternate between 1000 metres and zero, so a vertex that takes one pixel is far from 500
    let pixel = 1.0 / CELL_PIXELS as f64;
    let origin = (7.0 - pixel / 2.0, 47.0 + pixel / 2.0);
    let ridges = float_cog(CELL_PIXELS, CELL_PIXELS, origin, pixel, 0, |_, column| {
        if column % 2 == 0 { 1000.0 } else { 0.0 }
    });
    let harness = Harness::serving(ridges, geoid_grid(), 1 << 30, None).await;
    let coord = tile_containing(7, 7.5, 46.5);
    let tile = harness.extended_tile("global", &coord).await;
    let mut inside = 0;
    for [longitude, latitude, height] in tile.vertices(&coord) {
        if (7.01..7.99).contains(&longitude) && (46.01..46.99).contains(&latitude) {
            inside += 1;
            let above_geoid = height - geoid_undulation(latitude);
            assert!((above_geoid - 500.0).abs() < 1.0, "{above_geoid}");
        }
    }
    assert!(inside > 1000, "{inside}");
}

async fn serve_after_failures(
    file: Vec<u8>,
    failures: Vec<StatusCode>,
) -> (String, Arc<Mutex<usize>>) {
    let requests: Arc<Mutex<usize>> = Arc::default();
    let counter = Arc::clone(&requests);
    let app = axum::Router::new().fallback(move |headers: HeaderMap| {
        let (file, failures, counter) = (file.clone(), failures.clone(), Arc::clone(&counter));
        async move {
            let mut requests = counter.lock().unwrap();
            *requests += 1;
            if let Some(&failure) = failures.get(*requests - 1) {
                return (failure, Vec::new());
            }
            let (first, last) = requested_range(&headers);
            let last = last.min(file.len() as u64 - 1);
            (
                StatusCode::PARTIAL_CONTENT,
                file[first as usize..=last as usize].to_vec(),
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/geoid.tif"), requests)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_that_fails_in_passing_is_repeated_once() {
    const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;
    const TOO_MANY: StatusCode = StatusCode::TOO_MANY_REQUESTS;
    let (geoid_url, requests) = serve_after_failures(geoid_grid(), Vec::new()).await;
    assert_eq!(geoid_only_status(geoid_url).await, StatusCode::OK);
    let whole_file_requests = *requests.lock().unwrap();
    for (failures, status, expected_requests) in [
        (vec![UNAVAILABLE], StatusCode::OK, whole_file_requests + 1),
        (vec![TOO_MANY], StatusCode::OK, whole_file_requests + 1),
        (vec![UNAVAILABLE, UNAVAILABLE], UNAVAILABLE, 2),
        (vec![StatusCode::FORBIDDEN], UNAVAILABLE, 1),
        (vec![StatusCode::NOT_FOUND], UNAVAILABLE, 1),
    ] {
        let (geoid_url, requests) = serve_after_failures(geoid_grid(), failures.clone()).await;
        assert_eq!(geoid_only_status(geoid_url).await, status, "{failures:?}");
        assert_eq!(*requests.lock().unwrap(), expected_requests, "{failures:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_whose_connection_drops_is_repeated_once() {
    let (geoid_url, _) = serve_after_failures(geoid_grid(), Vec::new()).await;
    let upstream = geoid_url
        .trim_start_matches("http://")
        .trim_end_matches("/geoid.tif")
        .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (dropped, _) = listener.accept().await.unwrap();
        drop(dropped);
        loop {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut server = tokio::net::TcpStream::connect(&upstream).await.unwrap();
            tokio::spawn(async move {
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    let status = geoid_only_status(format!("http://{address}/geoid.tif")).await;
    assert_eq!(status, StatusCode::OK);
}

// a level 3 tile with no coarse dem reads the geoid and nothing else
async fn geoid_only_status(geoid_url: String) -> StatusCode {
    let cache = tempfile::tempdir().unwrap();
    let state = common::test_state_with_global_terrain(GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: Some("http://127.0.0.1:9".to_string()),
        geoid_url: Some(geoid_url),
        coarse_url: None,
        cache_dir: Some(cache.path().to_path_buf()),
        cache_bytes: 1 << 30,
        ion_asset_id: None,
        bathymetry_ion_asset_id: None,
    }))
    .await;
    router(state)
        .oneshot(
            Request::builder()
                .uri("/api/v1/terrain/global/3/8/6.terrain")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}
