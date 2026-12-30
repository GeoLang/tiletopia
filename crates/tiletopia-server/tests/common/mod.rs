// every test binary compiles this module on its own, and none of them use all of it
#![allow(dead_code)]

use std::sync::Arc;
use tiletopia_server::AppState;

const JWT_SECRET_ENV: &str = "TILETOPIA_JWT_SECRET";
const TEST_SECRET: &str = "0123456789abcdef0123456789abcdef";
pub const TEST_ION_BASE_URL: &str = "http://tiletopia.test:3000";

/// Put the auth middleware into its enforcing state, once for the binary.
pub fn signing_secret() -> &'static str {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // safe: the only writer in this test binary, before any request runs
        unsafe {
            std::env::set_var(JWT_SECRET_ENV, TEST_SECRET);
            std::env::remove_var("TILETOPIA_AUTH_DISABLED");
        }
    });
    TEST_SECRET
}

pub fn geotiff(
    side: u32,
    tiepoint: [f64; 2],
    pixel_scale: f64,
    geo_keys: &[(u16, u16)],
    elevation: impl Fn(u32, u32) -> f32,
) -> Vec<u8> {
    use tiff::encoder::{TiffEncoder, colortype};
    use tiff::tags::Tag;

    let mut samples = Vec::with_capacity((side * side) as usize);
    for row in 0..side {
        for column in 0..side {
            samples.push(elevation(row, column));
        }
    }

    let mut bytes = std::io::Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
        let mut image = encoder
            .new_image::<colortype::Gray32Float>(side, side)
            .unwrap();
        let tags = image.encoder();
        tags.write_tag(
            Tag::ModelPixelScaleTag,
            &[pixel_scale, pixel_scale, 0.0][..],
        )
        .unwrap();
        tags.write_tag(
            Tag::ModelTiepointTag,
            &[0.0, 0.0, 0.0, tiepoint[0], tiepoint[1], 0.0][..],
        )
        .unwrap();
        if !geo_keys.is_empty() {
            let mut directory = vec![1u16, 1, 0, geo_keys.len() as u16];
            for (key, code) in geo_keys {
                directory.extend([*key, 0, 1, *code]);
            }
            tags.write_tag(Tag::GeoKeyDirectoryTag, &directory[..])
                .unwrap();
        }
        image.write_data(&samples).unwrap();
    }
    bytes.into_inner()
}

pub fn token(subject: &str, role: &str) -> String {
    use jsonwebtoken::{EncodingKey, Header, encode};
    let claims = serde_json::json!({
        "sub": subject,
        "exp": jiff::Timestamp::now().as_second() + 300,
        "role": role,
    });
    encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(signing_secret().as_bytes()).unwrap(),
    )
    .unwrap()
}

pub async fn live_tileset_dir(state: &AppState, asset_id: uuid::Uuid) -> std::path::PathBuf {
    tiletopia_server::tilings::live_tiling(&state.db, &state.data_dir, asset_id)
        .await
        .unwrap()
        .expect("the asset has a live tiling")
        .directory
}

pub async fn seed_live_tiling(state: &AppState, asset_id: uuid::Uuid) -> std::path::PathBuf {
    let tiling_id = uuid::Uuid::new_v4().to_string();
    sqlx::query("INSERT INTO tilings (id, asset_id, bytes, is_settled) VALUES (?, ?, 0, 1)")
        .bind(&tiling_id)
        .bind(asset_id.to_string())
        .execute(&state.db.pool)
        .await
        .unwrap();
    let named = sqlx::query("UPDATE assets SET tiling_id = ? WHERE id = ?")
        .bind(&tiling_id)
        .bind(asset_id.to_string())
        .execute(&state.db.pool)
        .await
        .unwrap();
    assert_eq!(named.rows_affected(), 1);
    let directory = live_tileset_dir(state, asset_id).await;
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

pub type ReceivedJobEvents = Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

pub async fn subscribe_to_job_events(state: &Arc<AppState>) -> ReceivedJobEvents {
    use tiletopia_server::webhooks::{WebhookEvent, WebhookSubscription, generate_secret};

    let subscriber = stored_admin(state).await;

    let received: ReceivedJobEvents = Arc::default();
    let recorder = Arc::clone(&received);
    let app = axum::Router::new().route(
        "/hook",
        axum::routing::post(move |body: axum::body::Bytes| {
            let recorder = Arc::clone(&recorder);
            async move {
                let event = serde_json::from_slice(&body).unwrap();
                recorder.lock().unwrap().push(event);
                axum::http::StatusCode::OK
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    state
        .db
        .create_webhook_subscription(&WebhookSubscription {
            id: uuid::Uuid::new_v4(),
            url: format!("http://{address}/hook"),
            events: vec![WebhookEvent::JobCompleted, WebhookEvent::JobFailed],
            secret: generate_secret(),
            created_by: subscriber.to_string(),
            active: true,
            created_at: jiff::Timestamp::now(),
        })
        .await
        .unwrap();
    Arc::clone(&state.webhooks).start();
    received
}

pub async fn first_job_event(received: &ReceivedJobEvents) -> serde_json::Value {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    loop {
        if let Some(event) = received.lock().unwrap().first() {
            return event.clone();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no job event was delivered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

pub async fn stored_admin(state: &Arc<AppState>) -> uuid::Uuid {
    stored_account(state, tiletopia_server::users::UserRole::Admin).await
}

pub async fn stored_account(
    state: &Arc<AppState>,
    role: tiletopia_server::users::UserRole,
) -> uuid::Uuid {
    use tiletopia_server::users::User;
    let id = uuid::Uuid::new_v4();
    let user = User {
        id,
        email: format!("{id}@example.com"),
        name: "stored account".to_string(),
        role,
        org_id: None,
        created_at: jiff::Timestamp::now(),
        last_login: None,
    };
    state.db.create_user(&user, "not-a-hash").await.unwrap();
    id
}

pub async fn stored_admin_token(state: &Arc<AppState>) -> String {
    token(&stored_admin(state).await.to_string(), "admin")
}

pub async fn create_token(
    state: &Arc<AppState>,
    bearer: &str,
    body: serde_json::Value,
) -> (axum::http::StatusCode, serde_json::Value) {
    use tower::ServiceExt;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v2/tokens")
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = tiletopia_server::router(Arc::clone(state))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
    )
}

pub const PLY_FIXTURE: &str = "\
ply\nformat ascii 1.0\nelement vertex 4\nproperty float x\nproperty float y\n\
property float z\nproperty uchar red\nproperty uchar green\nproperty uchar blue\n\
end_header\n0.0 0.0 0.0 255 0 0\n1.0 0.0 0.0 0 255 0\n0.0 1.0 0.0 0 0 255\n\
1.0 1.0 1.0 255 255 255\n";

pub fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
    use std::io::Write;

    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, bytes) in entries {
        writer.start_file(*name, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

pub fn texture_png() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(8, 8, image::Rgb([90, 140, 60]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

pub async fn test_state() -> Arc<AppState> {
    signing_secret();
    build_state(None).await
}

/// Delay before a failed webhook delivery's second attempt in the test state.
pub const WEBHOOK_RETRY_BASE: std::time::Duration = std::time::Duration::from_millis(20);

/// The one-degree cell the terrain and analysis cases query, off Monaco.
const FIXTURE_TILE: (i32, i32) = (43, 7);

/// Samples per axis in the staged tile. 121 across a degree is about 900 m,
/// coarse for terrain but enough structure for the analysis cases to read.
const FIXTURE_SAMPLES: usize = 121;

/// Elevation of the staged fixture tile at a point inside it: ground climbing a
/// kilometre from south to north, with four north-south ridges 400 m tall
/// across it. Steep enough for slope, hillshade and a viewshed to have
/// something to read, and monotone northwards so a profile up a meridian only
/// climbs.
pub fn fixture_elevation_m(lat: f64, lon: f64) -> f64 {
    let (tile_lat, tile_lon) = FIXTURE_TILE;
    let north = lat - tile_lat as f64;
    let east = lon - tile_lon as f64;
    1000.0 * north + 400.0 * (8.0 * std::f64::consts::PI * east).sin()
}

/// Stage one degree of DEM the way an operator would: south-up f32 samples in
/// `<data-dir>/dem/{lat}_{lon}.bin`, which is where every elevation query looks
/// first.
///
/// Staging it here keeps the cases off the network: with nothing on disk the
/// elevation lookups would reach for the SRTM bucket.
fn stage_fixture_dem(data_dir: &std::path::Path) {
    let (lat, lon) = FIXTURE_TILE;
    let dir = data_dir.join("dem");
    std::fs::create_dir_all(&dir).ok();

    let last = (FIXTURE_SAMPLES - 1) as f64;
    let mut bytes = Vec::with_capacity(FIXTURE_SAMPLES * FIXTURE_SAMPLES * 4);
    for row in 0..FIXTURE_SAMPLES {
        for col in 0..FIXTURE_SAMPLES {
            let elevation = fixture_elevation_m(
                lat as f64 + row as f64 / last,
                lon as f64 + col as f64 / last,
            );
            bytes.extend_from_slice(&(elevation as f32).to_le_bytes());
        }
    }
    std::fs::write(dir.join(format!("{lat}_{lon}.bin")), bytes).unwrap();
}

/// An `AppState` backed by a per-test temp directory and a private in-memory
/// database, so cases running in parallel cannot see each other's rows.
pub async fn build_state(external_tiler_jar: Option<std::path::PathBuf>) -> Arc<AppState> {
    build_state_with_limits(
        external_tiler_jar,
        None,
        TestLimits::default(),
        unconfigured_global_terrain(),
        unconfigured_osm_buildings(),
        None,
    )
    .await
}

pub async fn test_state_with_storage_limit(storage_bytes: u64) -> Arc<AppState> {
    signing_secret();
    build_state_with_limits(
        None,
        None,
        TestLimits {
            storage_bytes,
            ..TestLimits::default()
        },
        unconfigured_global_terrain(),
        unconfigured_osm_buildings(),
        None,
    )
    .await
}

pub async fn state_with_node_odm(
    node_odm: tiletopia_server::photogrammetry::NodeOdm,
) -> Arc<AppState> {
    signing_secret();
    build_state_with_limits(
        None,
        Some(node_odm),
        TestLimits::default(),
        unconfigured_global_terrain(),
        unconfigured_osm_buildings(),
        None,
    )
    .await
}

pub async fn test_state_with_account_limits(
    account_limits: tiletopia_server::users::AccountLimits,
) -> Arc<AppState> {
    build_state_with_limits(
        None,
        None,
        TestLimits {
            accounts: account_limits,
            ..TestLimits::default()
        },
        unconfigured_global_terrain(),
        unconfigured_osm_buildings(),
        None,
    )
    .await
}

pub async fn test_state_with_global_terrain(
    global_terrain: tiletopia_server::global_terrain::GlobalTerrain,
) -> Arc<AppState> {
    test_state_with_global_layers(global_terrain, unconfigured_osm_buildings()).await
}

pub async fn test_state_with_global_layers(
    global_terrain: tiletopia_server::global_terrain::GlobalTerrain,
    osm_buildings: tiletopia_server::osm_buildings::OsmBuildings,
) -> Arc<AppState> {
    signing_secret();
    build_state_with_limits(
        None,
        None,
        TestLimits::default(),
        global_terrain,
        osm_buildings,
        None,
    )
    .await
}

pub async fn test_state_with_ids_check(
    sidecar: tiletopia_server::ids_check::IdsCheckSidecar,
) -> Arc<AppState> {
    signing_secret();
    build_state_with_limits(
        None,
        None,
        TestLimits::default(),
        unconfigured_global_terrain(),
        unconfigured_osm_buildings(),
        Some(sidecar),
    )
    .await
}

pub fn unconfigured_osm_buildings() -> tiletopia_server::osm_buildings::OsmBuildings {
    tiletopia_server::osm_buildings::OsmBuildings::new(
        tiletopia_server::osm_buildings::OsmBuildingsSettings {
            overpass_url: None,
            extract: None,
            cache_dir: None,
            cache_bytes: 1 << 30,
            ion_asset_id: None,
        },
        &unconfigured_global_terrain(),
    )
    .unwrap()
}

pub const GEOID_METRES: f64 = 48.0;

pub async fn test_state_with_a_flat_geoid() -> Arc<AppState> {
    use terrano_core::{CogParams, Compression, GeoKeyDirectory, Predictor, Raster, SampleFormat};

    const WIDTH: usize = 36;
    const HEIGHT: usize = 18;
    let undulations = vec![GEOID_METRES; WIDTH * HEIGHT];
    let raster = Raster::from_vec(WIDTH, HEIGHT, undulations, 10.0, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 128,
        tile_height: 128,
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: -180.0,
        origin_y: 90.0,
        pixel_width: 10.0,
        pixel_height: 10.0,
        compression: Compression::Deflate,
        predictor: Predictor::None,
        striped: false,
        nodata: None,
        format: SampleFormat::F32,
        palette: None,
        mask: false,
    };
    let mut geoid = Vec::new();
    let raster = terrano_core::BandedRaster::new(vec![raster]).unwrap();
    terrano_core::write_cog_bands(&raster, &params, &mut geoid).unwrap();
    let directory = tempfile::tempdir().unwrap().keep();
    let geoid_path = directory.join("geoid.tif");
    std::fs::write(&geoid_path, geoid).unwrap();

    // no copernicus cell answers here, which copernicus documents as ocean
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dem_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await.unwrap() });
    test_state_with_global_terrain(tiletopia_server::global_terrain::GlobalTerrain::new(
        tiletopia_server::global_terrain::GlobalTerrainSettings {
            dem_url: Some(dem_url),
            geoid_url: Some(format!("file://{}", geoid_path.display())),
            coarse_url: None,
            cache_dir: Some(directory.join("cache")),
            cache_bytes: 1 << 20,
            ion_asset_id: None,
            bathymetry_ion_asset_id: None,
        },
    ))
    .await
}

pub fn unconfigured_global_terrain() -> tiletopia_server::global_terrain::GlobalTerrain {
    tiletopia_server::global_terrain::GlobalTerrain::new(
        tiletopia_server::global_terrain::GlobalTerrainSettings {
            dem_url: None,
            geoid_url: None,
            coarse_url: None,
            cache_dir: None,
            cache_bytes: 1 << 30,
            ion_asset_id: None,
            bathymetry_ion_asset_id: None,
        },
    )
}

// what a server has for its tiling jobs by default
const TILING_MEMORY_BYTES: u64 = 4 * (1024 * 1024 * 1024 / 3);

struct TestLimits {
    accounts: tiletopia_server::users::AccountLimits,
    storage_bytes: u64,
}

impl Default for TestLimits {
    fn default() -> Self {
        Self {
            accounts: Default::default(),
            storage_bytes: tiletopia_server::user_storage::DEFAULT_STORAGE_LIMIT_BYTES,
        }
    }
}

async fn build_state_with_limits(
    external_tiler_jar: Option<std::path::PathBuf>,
    node_odm: Option<tiletopia_server::photogrammetry::NodeOdm>,
    limits: TestLimits,
    global_terrain: tiletopia_server::global_terrain::GlobalTerrain,
    osm_buildings: tiletopia_server::osm_buildings::OsmBuildings,
    ids_check: Option<tiletopia_server::ids_check::IdsCheckSidecar>,
) -> Arc<AppState> {
    let dir = tempfile::Builder::new()
        .prefix("tiletopia_server_test_")
        .tempdir()
        .unwrap()
        .keep();
    stage_fixture_dem(&dir);

    // sqlite shared-cache memory databases answer concurrent writers with table locks
    let db_url = format!("sqlite://{}?mode=rwc", dir.join("tiletopia.db").display());
    let db = Arc::new(tiletopia_server::db::Database::new(&db_url).await.unwrap());
    db.migrate().await.unwrap();
    tiletopia_server::ion_compat::reserve_ion_ids(
        &db,
        &tiletopia_server::ion_compat::fixed_ion_ids(&global_terrain, &osm_buildings, None),
    )
    .await
    .unwrap();

    // per-test, so a case that builds an archive cannot see another's, and so
    // TILETOPIA_TILESET_DIR is left out of it
    #[cfg(feature = "martin")]
    let tileset_dir = dir.join("tilesets");
    #[cfg(feature = "martin")]
    std::fs::create_dir_all(&tileset_dir).ok();

    // a short retry base, so a case that exhausts the delivery retries takes
    // milliseconds rather than minutes
    let webhooks = Arc::new(tiletopia_server::webhooks::WebhookQueue::with_retry_base(
        Arc::clone(&db),
        WEBHOOK_RETRY_BASE,
        platform_webhook::PrivateHosts::AllowedForTestReceiver,
    ));

    let build_slots = tiletopia_server::elevation::BuildSlots::default();

    let storage = Arc::new(tiletopia_server::user_storage::UserStorage::new(
        Arc::clone(&db),
        dir.clone(),
        limits.storage_bytes,
    ));

    let job_queue = Arc::new(tiletopia_server::job_queue::JobQueue::new(
        Arc::clone(&db),
        dir.clone(),
        Arc::clone(&storage),
        external_tiler_jar,
        node_odm,
        Arc::clone(&webhooks),
        build_slots.clone(),
        ids_check.clone(),
        TILING_MEMORY_BYTES,
        global_terrain.ground(),
    ));

    let export_engine = Arc::new(tiletopia_server::export::ExportEngine::new());

    let scheduler = Arc::new(tiletopia_server::scheduler::Scheduler::new(
        Arc::clone(&db),
        dir.clone(),
        Arc::clone(&job_queue),
        Arc::clone(&export_engine),
    ));

    // no sweep task: a case that wants one runs it itself, so nothing deletes
    // rows under a case that is still reading them
    let audit_log = Arc::new(tiletopia_server::audit::AuditLog::new(Arc::clone(&db)));

    Arc::new(AppState {
        db,
        data_dir: dir,
        storage,
        // empty turns the SRTM download fallback off: a case reads the staged
        // fixture or gets an explicit gap, never the network
        srtm_base_url: String::new(),
        image_collections: Default::default(),
        ion_base_url: TEST_ION_BASE_URL.to_string(),
        s3_private_hosts: platform_webhook::PrivateHosts::AllowedForTestReceiver,
        staged_upload_ledgers: Default::default(),
        job_queue,
        realtime: tiletopia_server::realtime::RealtimeState::new(),
        audit_log,
        catalog: tiletopia_server::catalog::OpenDataCatalog::new(),
        started_at: std::time::Instant::now(),
        api_key_rate_limiter: tiletopia_server::api_keys::RateLimiter::new(),
        key_usage: Default::default(),
        geocoder: None,
        account_limits: limits.accounts,
        sign_in: Default::default(),
        webhooks,
        export_engine,
        scheduler,
        build_slots,
        render_slots: Default::default(),
        imagery_layers: tiletopia_server::imagery::ImageryLayers::new(),
        global_terrain,
        osm_buildings,
        world_imagery: None,
        ids_check,
        #[cfg(feature = "martin")]
        martin_backend: tiletopia_server::map_tiles::martin_backend::MartinTileBackend::new(),
        #[cfg(feature = "martin")]
        tileset_dir: tileset_dir.clone(),
        #[cfg(feature = "martin")]
        current_tileset_build: tiletopia_server::tilesets::CurrentBuild::new(),
    })
}

const QUANTIZED_MAX: f64 = 32767.0;

pub struct DecodedTile {
    pub min_height: f64,
    pub max_height: f64,
    pub u: Vec<u16>,
    pub v: Vec<u16>,
    pub heights: Vec<u16>,
    pub edge_vertex_counts: Vec<usize>,
    pub octahedral_normals: Option<Vec<[u8; 2]>>,
    pub water_mask: Option<Vec<u8>>,
}

impl DecodedTile {
    pub fn vertices(
        &self,
        coord: &tiletopia_terrain::global_dem::TerrainTileCoord,
    ) -> Vec<[f64; 3]> {
        let [west, south, east, north] = coord.bounds();
        (0..self.u.len())
            .map(|index| {
                [
                    west + self.u[index] as f64 / QUANTIZED_MAX * (east - west),
                    south + self.v[index] as f64 / QUANTIZED_MAX * (north - south),
                    self.min_height
                        + self.heights[index] as f64 / QUANTIZED_MAX
                            * (self.max_height - self.min_height),
                ]
            })
            .collect()
    }
}

pub fn decode_tile(bytes: &[u8]) -> DecodedTile {
    let u32_at = |pos: usize| u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    let u16_at = |pos: usize| u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap());
    let f32_at = |pos: usize| f32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as f64;

    let min_height = f32_at(24);
    let max_height = f32_at(28);
    let mut pos = 88;
    let vertex_count = u32_at(pos);
    pos += 4;

    let mut channels = Vec::new();
    for _ in 0..3 {
        let mut channel = Vec::with_capacity(vertex_count);
        let mut running: i32 = 0;
        for _ in 0..vertex_count {
            let code = u16_at(pos) as i32;
            running += (code >> 1) ^ -(code & 1);
            channel.push(running as u16);
            pos += 2;
        }
        channels.push(channel);
    }

    let triangle_count = u32_at(pos);
    pos += 4;
    let mut highest = 0usize;
    for _ in 0..triangle_count * 3 {
        let code = u16_at(pos) as usize;
        assert!(
            code <= highest,
            "high water mark code {code} over {highest}"
        );
        assert!(highest - code < vertex_count);
        if code == 0 {
            highest += 1;
        }
        pos += 2;
    }

    let mut edge_vertex_counts = Vec::new();
    for _ in 0..4 {
        let count = u32_at(pos);
        pos += 4 + count * 2;
        edge_vertex_counts.push(count);
    }
    let (mut octahedral_normals, mut water_mask) = (None, None);
    while pos < bytes.len() {
        let length = u32_at(pos + 1);
        let content = &bytes[pos + 5..pos + 5 + length];
        match bytes[pos] {
            1 => {
                assert_eq!(length, vertex_count * 2);
                octahedral_normals = Some(content.chunks(2).map(|c| [c[0], c[1]]).collect());
            }
            2 => water_mask = Some(content.to_vec()),
            other => panic!("extension {other}"),
        }
        pos += 5 + length;
    }

    let heights = channels.pop().unwrap();
    let v = channels.pop().unwrap();
    let u = channels.pop().unwrap();
    DecodedTile {
        min_height,
        max_height,
        u,
        v,
        heights,
        edge_vertex_counts,
        octahedral_normals,
        water_mask,
    }
}

pub type OverpassQueries = Arc<std::sync::Mutex<Vec<String>>>;

pub async fn serve_overpass(
    failures_first: Vec<axum::http::StatusCode>,
    answer: serde_json::Value,
) -> (String, OverpassQueries) {
    use axum::response::IntoResponse;
    let queries: OverpassQueries = Arc::default();
    let recorder = Arc::clone(&queries);
    let app = axum::Router::new().route(
        "/api/interpreter",
        axum::routing::post(move |body: String| {
            let recorder = Arc::clone(&recorder);
            let answer = answer.clone();
            let failures_first = failures_first.clone();
            async move {
                let query = body.strip_prefix("data=").unwrap();
                let query = percent_encoding::percent_decode_str(query)
                    .decode_utf8()
                    .unwrap()
                    .into_owned();
                let mut queries = recorder.lock().unwrap();
                queries.push(query);
                match failures_first.get(queries.len() - 1) {
                    Some(status) => status.into_response(),
                    None => axum::Json(answer).into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/api/interpreter"), queries)
}

// overpass answers each way with its node ids, then every node once
pub fn overpass_buildings(ways: &[(&[[f64; 2]], serde_json::Value)]) -> serde_json::Value {
    let mut elements = Vec::new();
    let mut next_node_id = 1;
    for (index, (ring, tags)) in ways.iter().enumerate() {
        let first_node_id = next_node_id;
        let mut node_ids = Vec::new();
        for &[longitude, latitude] in ring.iter() {
            elements.push(serde_json::json!({
                "type": "node", "id": next_node_id, "lat": latitude, "lon": longitude,
            }));
            node_ids.push(next_node_id);
            next_node_id += 1;
        }
        node_ids.push(first_node_id);
        elements.push(serde_json::json!({
            "type": "way", "id": 1000 + index, "nodes": node_ids, "tags": tags,
        }));
    }
    serde_json::json!({ "version": 0.6, "elements": elements })
}

// cesium reads a gltf (x, y, z) as (x, -z, y), and the node translation moves the vertices to earth-centred coordinates
pub fn glb_earth_centred_positions(bytes: &[u8]) -> Vec<[f64; 3]> {
    // the gltf crate refuses the _FEATURE_ID_0 attribute name, which gltf allows
    let gltf = gltf::Gltf::from_slice_without_validation(bytes).unwrap();
    let blob = gltf.blob.as_deref().unwrap();
    // the gltf crate reads translations as f32, which is half a metre coarse this far from the earth's centre
    let json_length = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    let json: serde_json::Value = serde_json::from_slice(&bytes[20..20 + json_length]).unwrap();
    let translation: [f64; 3] =
        serde_json::from_value(json["nodes"][0]["translation"].clone()).unwrap();
    let node = gltf.nodes().next().unwrap();
    let primitive = node.mesh().unwrap().primitives().next().unwrap();
    let reader = primitive.reader(|_| Some(blob));
    reader
        .read_positions()
        .unwrap()
        .map(|[x, y, z]| {
            let gltf_position = [
                f64::from(x) + translation[0],
                f64::from(y) + translation[1],
                f64::from(z) + translation[2],
            ];
            [gltf_position[0], -gltf_position[2], gltf_position[1]]
        })
        .collect()
}

pub async fn uploaded_ion_id(state: &Arc<AppState>) -> i64 {
    use tower::ServiceExt;
    let boundary = "tiletopiaglobalterrainboundary";
    let body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"cloud.ply\"\r\n\r\n{}\r\n--{boundary}--\r\n",
        PLY_FIXTURE
    );
    let response = tiletopia_server::router(Arc::clone(state))
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/assets")
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .header(
                    "authorization",
                    format!("Bearer {}", token("terrain-uploader", "editor")),
                )
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let uploaded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let response = tiletopia_server::router(Arc::clone(state))
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/v1/assets/{}", uploaded["id"].as_str().unwrap()))
                .header(
                    "authorization",
                    format!("Bearer {}", token("terrain-uploader", "editor")),
                )
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let ion_asset: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    ion_asset["id"].as_i64().unwrap()
}

pub const EGM2008_METRES: f32 = 47.0;

pub fn register_flat_egm2008() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        const NODES: i32 = 3;
        // gtx files start with the south west node, the steps in degrees, and the rows and columns
        let mut gtx: Vec<u8> = [44.0f64, 6.0, 1.0, 1.0].map(f64::to_be_bytes).concat();
        gtx.extend([NODES, NODES].map(i32::to_be_bytes).concat());
        gtx.extend(EGM2008_METRES.to_be_bytes().repeat(9));
        projicio_core::horizontal_shift_grid::register_bytes("egm08_25.gtx", &gtx).unwrap();
    });
}
