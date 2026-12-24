use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode, Uri, header};
use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, Predictor, Raster, SampleFormat, write_cog,
};
use tiletopia_server::coarse_dem::{CoarseDemSources, build};

const PIXELS_PER_DEGREE: usize = 4;
const WIDTH: usize = 360 * PIXELS_PER_DEGREE;
const HEIGHT: usize = 180 * PIXELS_PER_DEGREE;

const LAND: f64 = 0.0;
const OCEAN: f64 = 1.0;
const LAKE: f64 = 2.0;

const LAKE_SURFACE: f64 = 183.0;
const SEA_BED: f64 = -3000.0;
const YEREVAN: f64 = 1000.0;
// no copernicus height here is near this, so any trace of it in the output is etopo land
const ETOPO_LAND: f64 = 7000.0;

const GEBCO: f64 = 1.0;
const SHALLOW_BATHYMETRY_EVERYWHERE: f64 = 6.0;
const FABDEM: f64 = 10.0;
const GEBCO_LAKES: f64 = 11.0;

fn cog(
    (width, height): (usize, usize),
    origin: (f64, f64),
    pixel: f64,
    value_at: impl Fn(usize, usize) -> f64,
) -> Vec<u8> {
    let data = (0..width * height)
        .map(|at| value_at(at / width, at % width))
        .collect();
    let raster = Raster::from_vec(width, height, data, pixel, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 128,
        tile_height: 128,
        overview_levels: 0,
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
    write_cog(&raster, &params, &mut bytes).unwrap();
    bytes
}

fn cell(latitude: i32, longitude: i32, value_at: impl Fn(usize, usize) -> f64) -> Vec<u8> {
    let origin = (f64::from(longitude), f64::from(latitude + 1));
    cog((40, 40), origin, 1.0 / 40.0, value_at)
}

async fn serve_files(files: HashMap<String, Vec<u8>>) -> String {
    let files = Arc::new(files);
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        let files = Arc::clone(&files);
        async move {
            let Some(bytes) = files.get(uri.path()) else {
                return (StatusCode::NOT_FOUND, Vec::new());
            };
            let Some(range) = headers.get(header::RANGE) else {
                return (StatusCode::OK, bytes.clone());
            };
            let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
            let (first, last) = range.split_once('-').unwrap();
            let first: usize = first.parse().unwrap();
            let last = last.parse::<usize>().unwrap().min(bytes.len() - 1);
            (StatusCode::PARTIAL_CONTENT, bytes[first..=last].to_vec())
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn copernicus_files(cells: &[(&str, Vec<u8>, Vec<u8>)]) -> HashMap<String, Vec<u8>> {
    let mut files = HashMap::new();
    let mut list = String::new();
    for (corner, water, heights) in cells {
        let stem = format!("Copernicus_DSM_COG_30_{corner}");
        list.push_str(&format!("{stem}_DEM\r\n"));
        files.insert(
            format!("/{stem}_DEM/AUXFILES/{stem}_WBM.tif"),
            water.clone(),
        );
        files.insert(format!("/{stem}_DEM/{stem}_DEM.tif"), heights.clone());
    }
    files.insert("/tileList.txt".to_string(), list.into_bytes());
    files
}

type Degree = (i32, i32);

const SUPERIOR: Degree = (47, -88);
const FLAT_LAKE: Degree = (58, -110);
const YEREVAN_CELL: Degree = (40, 44);
const DEAD_SEA_SHORE: Degree = (31, 35);
const SICILY: Degree = (36, 14);
const SEA_FROM_FABDEM: Degree = (30, -40);
const SEA_WITH_NO_LICENCE: Degree = (20, -40);

fn etopo() -> Vec<u8> {
    let pixel = 1.0 / PIXELS_PER_DEGREE as f64;
    cog((WIDTH, HEIGHT), (-180.0, 90.0), pixel, |row, column| {
        let latitude = 90.0 - (row as f64 + 0.5) * pixel;
        let longitude = -180.0 + (column as f64 + 0.5) * pixel;
        match (latitude.floor() as i32, longitude.floor() as i32) {
            // a lake bed that falls 40 metres per pixel to the east
            SUPERIOR => 100.0 - (longitude + 88.0) / pixel * 40.0,
            FLAT_LAKE | YEREVAN_CELL | DEAD_SEA_SHORE | SICILY | SEA_FROM_FABDEM
            | SEA_WITH_NO_LICENCE => ETOPO_LAND,
            _ => SEA_BED,
        }
    })
}

fn source_id_tiles() -> HashMap<String, Vec<u8>> {
    let pixel = 1.0 / PIXELS_PER_DEGREE as f64;
    let side = 15 * PIXELS_PER_DEGREE;
    let mut files = HashMap::new();
    for north in (-75..=90i32).step_by(15) {
        for west in (-180..180i32).step_by(15) {
            let origin = (f64::from(west), f64::from(north));
            let ids = cog((side, side), origin, pixel, |row, column| {
                let latitude = origin.1 - (row as f64 + 0.5) * pixel;
                let longitude = origin.0 + (column as f64 + 0.5) * pixel;
                match (latitude.floor() as i32, longitude.floor() as i32) {
                    SUPERIOR => GEBCO_LAKES,
                    SEA_WITH_NO_LICENCE => SHALLOW_BATHYMETRY_EVERYWHERE,
                    FLAT_LAKE | YEREVAN_CELL | DEAD_SEA_SHORE | SICILY | SEA_FROM_FABDEM => FABDEM,
                    _ => GEBCO,
                }
            });
            let name = format!(
                "/ETOPO_2022_v1_15s_{}{:02}{}{:03}_surface_sid.tif",
                if north < 0 { 'S' } else { 'N' },
                north.abs(),
                if west < 0 { 'W' } else { 'E' },
                west.abs()
            );
            files.insert(name, ids);
        }
    }
    files
}

struct Built {
    reader: CogReader<std::fs::File>,
}

impl Built {
    fn open(path: &Path) -> Built {
        Built {
            reader: CogReader::open(std::fs::File::open(path).unwrap()).unwrap(),
        }
    }

    fn at(&self, level: usize, latitude: f64, longitude: f64) -> [f64; 3] {
        let pixels_per_degree = PIXELS_PER_DEGREE as f64 / 2f64.powi(level as i32);
        let row = ((90.0 - latitude) * pixels_per_degree) as usize;
        let column = ((longitude + 180.0) * pixels_per_degree) as usize;
        let bands = self
            .reader
            .read_window_bands(level, column, row, 1, 1)
            .unwrap();
        [0, 1, 2].map(|band| bands.bands()[band].data()[0])
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn land_is_copernicus_and_only_the_open_sources_of_etopo_give_a_floor() {
    let whole_cell = |(latitude, longitude): Degree, class: f64, height: f64| {
        (
            cell(latitude, longitude, |_, _| class),
            cell(latitude, longitude, |_, _| height),
        )
    };
    let (superior_water, superior) = whole_cell(SUPERIOR, LAKE, LAKE_SURFACE);
    let is_in_the_middle = |at: usize| (10..30).contains(&at);
    let flat_water = cell(58, -110, |row, column| {
        if is_in_the_middle(row) && is_in_the_middle(column) {
            LAKE
        } else {
            LAND
        }
    });
    let flat = cell(58, -110, |_, _| LAKE_SURFACE);
    let (shore_water, shore) = whole_cell(DEAD_SEA_SHORE, LAND, -430.0);
    let (yerevan_water, yerevan) = whole_cell(YEREVAN_CELL, LAND, YEREVAN);
    // the sea is the west 16 of 40 columns, six of the ten in its last pixel
    let sicily_water = cell(36, 14, |_, column| if column < 16 { OCEAN } else { LAND });
    let sicily = cell(36, 14, |_, column| if column < 16 { 0.0 } else { 200.0 });
    let glo90 = serve_files(copernicus_files(&[
        ("N47_00_W088_00", superior_water, superior),
        ("N58_00_W110_00", flat_water, flat),
        ("N31_00_E035_00", shore_water, shore),
        ("N40_00_E044_00", yerevan_water, yerevan),
        ("N36_00_E014_00", sicily_water, sicily),
    ]))
    .await;
    let source_ids = serve_files(source_id_tiles()).await;
    let directory = tempfile::tempdir().unwrap();
    let etopo_path = directory.path().join("etopo.tif");
    std::fs::write(&etopo_path, etopo()).unwrap();
    let output = directory.path().join("coarse.tif");
    let built_path = output.clone();
    tokio::task::spawn_blocking(move || {
        build(
            &CoarseDemSources {
                etopo: etopo_path,
                etopo_source_ids_url: source_ids,
                glo90_url: glo90,
            },
            &built_path,
        )
    })
    .await
    .unwrap()
    .unwrap();

    let built = Built::open(&output);
    assert_eq!(built.at(0, 30.1, -45.1), [0.0, SEA_BED, 100.0]);
    assert_eq!(built.at(0, 40.4, 44.4), [YEREVAN, YEREVAN, 0.0]);
    assert_eq!(built.at(0, 31.5, 35.5), [-430.0, -430.0, 0.0]);
    let [surface, floor, water] = built.at(0, 47.4, -87.4);
    assert_eq!((surface, water), (LAKE_SURFACE, 100.0));
    assert!(floor < 60.0, "{floor}");
    // a lake with no bed in etopo keeps its surface
    assert_eq!(
        built.at(0, 58.4, -109.4),
        [LAKE_SURFACE, LAKE_SURFACE, 100.0]
    );
    // sea floor from a source that is not open rises from the sea floor around it to the middle of the gap
    for corner in [SEA_FROM_FABDEM, SEA_WITH_NO_LICENCE] {
        let (south, west) = (f64::from(corner.0), f64::from(corner.1));
        let floor = |latitude: f64, longitude: f64| built.at(0, latitude, longitude)[1];
        let at_the_edge = floor(south + 0.1, west + 0.4);
        let in_the_middle = floor(south + 0.4, west + 0.4);
        assert!(
            SEA_BED < at_the_edge && at_the_edge < in_the_middle && in_the_middle < 0.0,
            "{at_the_edge} {in_the_middle}"
        );
    }
    // the shore pixel is between the sea floor beside it and the land
    let [surface, floor, water] = built.at(0, 36.6, 14.3);
    assert_eq!((surface, water), (80.0, 60.0));
    assert!(SEA_BED < floor && floor < surface, "{floor}");
    assert_eq!(built.at(0, 36.6, 14.9), [200.0, 200.0, 0.0]);

    let level = &built.reader.levels()[0];
    let bands = built
        .reader
        .read_window_bands(0, 0, 0, level.width, level.height)
        .unwrap();
    let highest = bands.bands()[..2]
        .iter()
        .flat_map(|band| band.data())
        .fold(f64::MIN, |highest, &height| highest.max(height));
    assert_eq!(highest, YEREVAN, "etopo land is at {ETOPO_LAND}");

    // 720 rows halve to 45
    assert_eq!(built.reader.levels().len(), 5);
    assert_eq!(built.at(1, 40.4, 44.4), [YEREVAN, YEREVAN, 0.0]);
}
