mod common;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tiletopia_core::spatial::geodetic_to_ecef;
use tiletopia_server::global_terrain::{GlobalTerrain, GlobalTerrainSettings};
use tiletopia_server::osm_buildings::{OsmBuildings, OsmBuildingsSettings, TILESET_PATH};
use tiletopia_server::{AppState, router};
use tower::ServiceExt;

const LEAF_LEVEL: u32 = 15;
// f32 vertices within a kilometre of the tile centre round to well under a millimetre
const POSITION_SLACK_METRES: f64 = 0.01;
const PART_MARGIN: f64 = 0.002;

struct Served {
    state: Arc<AppState>,
    queries: common::OverpassQueries,
    _cache: tempfile::TempDir,
}

async fn serve(
    failures_first: Vec<StatusCode>,
    answer: Value,
    global_terrain: GlobalTerrain,
    ion_asset_id: Option<i64>,
) -> Served {
    let (overpass_url, queries) = common::serve_overpass(failures_first, answer).await;
    let cache = tempfile::tempdir().unwrap();
    let osm_buildings = OsmBuildings::new(
        OsmBuildingsSettings {
            overpass_url: Some(overpass_url),
            extract: None,
            cache_dir: Some(cache.path().to_path_buf()),
            cache_bytes: 1 << 30,
            ion_asset_id,
        },
        &global_terrain,
    )
    .unwrap();
    Served {
        state: common::test_state_with_global_layers(global_terrain, osm_buildings).await,
        queries,
        _cache: cache,
    }
}

async fn get(state: &Arc<AppState>, uri: &str) -> (StatusCode, Option<String>, Vec<u8>) {
    let response = router(Arc::clone(state))
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap().to_string());
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, content_type, body.to_vec())
}

struct Leaf {
    x: u32,
    y: u32,
    west: f64,
    south: f64,
    east: f64,
    north: f64,
}

fn leaf_containing(longitude: f64, latitude: f64) -> Leaf {
    let tiles = f64::from(1u32 << LEAF_LEVEL);
    let (width, height) = (360.0 / tiles, 180.0 / tiles);
    let x = ((longitude + 180.0) / width).floor() as u32;
    let y = ((latitude + 90.0) / height).floor() as u32;
    let west = -180.0 + f64::from(x) * width;
    let south = -90.0 + f64::from(y) * height;
    Leaf {
        x,
        y,
        west,
        south,
        east: west + width,
        north: south + height,
    }
}

fn square_around(longitude: f64, latitude: f64) -> Vec<[f64; 2]> {
    let half = 0.0001;
    vec![
        [longitude - half, latitude - half],
        [longitude - half, latitude + half],
        [longitude + half, latitude + half],
        [longitude + half, latitude - half],
    ]
}

fn assert_has_corner(positions: &[[f64; 3]], [longitude, latitude]: [f64; 2], height: f64) {
    let expected = geodetic_to_ecef(latitude.to_radians(), longitude.to_radians(), height);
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
        nearest < POSITION_SLACK_METRES,
        "no vertex at {longitude}, {latitude}, {height} m: nearest is {nearest} m away"
    );
}

fn glb_json(bytes: &[u8]) -> Value {
    let json_length = u32::from_le_bytes(bytes[12..16].try_into().unwrap()) as usize;
    serde_json::from_slice(&bytes[20..20 + json_length]).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaf_extrudes_its_buildings_on_the_ellipsoid_and_reads_the_cache_after() {
    let leaf = leaf_containing(7.45, 46.95);
    let centre = [
        (leaf.west + leaf.east) * 0.5,
        (leaf.south + leaf.north) * 0.5,
    ];
    let ring = square_around(centre[0], centre[1]);
    let answer = common::overpass_buildings(&[(
        &ring,
        json!({ "building": "office", "height": "12 m", "building:colour": "#A0B0C0", "name": "Tower" }),
    )]);
    let served = serve(
        Vec::new(),
        answer,
        common::unconfigured_global_terrain(),
        None,
    )
    .await;
    let uri = format!(
        "/api/v1/buildings/osm/content/{LEAF_LEVEL}/{}/{}.glb",
        leaf.x, leaf.y
    );

    let (status, content_type, first) = get(&served.state, &uri).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&first)
    );
    assert_eq!(content_type.as_deref(), Some("model/gltf-binary"));
    let positions = common::glb_earth_centred_positions(&first);
    for &corner in &ring {
        assert_has_corner(&positions, corner, 0.0);
        assert_has_corner(&positions, corner, 12.0);
    }
    let metadata = &glb_json(&first)["extensions"]["EXT_structural_metadata"];
    assert_eq!(metadata["propertyTables"][0]["count"], 1);
    assert!(metadata["propertyTables"][0]["properties"]["cesium#color"].is_object());

    let queries = served.queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 1);
    assert!(
        queries[0].contains(&format!(
            "[bbox:{},{},{},{}]",
            leaf.south - PART_MARGIN,
            leaf.west - PART_MARGIN,
            leaf.north + PART_MARGIN,
            leaf.east + PART_MARGIN
        )),
        "{}",
        queries[0]
    );

    let (status, _, second) = get(&served.state, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second, first);
    assert_eq!(served.queries.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_leaf_with_no_buildings_is_a_gltf_with_no_meshes() {
    let served = serve(
        Vec::new(),
        common::overpass_buildings(&[]),
        common::unconfigured_global_terrain(),
        None,
    )
    .await;
    let (status, _, body) = get(
        &served.state,
        &format!("/api/v1/buildings/osm/content/{LEAF_LEVEL}/100/200.glb"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let gltf = gltf::Gltf::from_slice(&body).unwrap();
    assert_eq!(gltf.meshes().count(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_tileset_is_one_implicit_quadtree_over_the_globe() {
    let served = serve(
        Vec::new(),
        common::overpass_buildings(&[]),
        common::unconfigured_global_terrain(),
        None,
    )
    .await;
    let (status, _, body) = get(&served.state, TILESET_PATH).await;
    assert_eq!(status, StatusCode::OK);
    let tileset: Value = serde_json::from_slice(&body).unwrap();
    let root = &tileset["root"];
    let region: Vec<f64> =
        serde_json::from_value(root["boundingVolume"]["region"].clone()).unwrap();
    assert_eq!(
        region[..4],
        [
            -std::f64::consts::PI,
            -std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
            std::f64::consts::FRAC_PI_2
        ]
    );
    assert_eq!(root["implicitTiling"]["subdivisionScheme"], "QUADTREE");
    assert_eq!(root["implicitTiling"]["availableLevels"], LEAF_LEVEL + 1);
    assert_eq!(root["content"]["uri"], "content/{level}/{x}/{y}.glb");
    assert!(
        tileset["extras"]["ground"]
            .as_str()
            .unwrap()
            .contains("ellipsoid")
    );

    let subtree_levels = root["implicitTiling"]["subtreeLevels"].as_u64().unwrap() as u32;
    let mut level = 0;
    while level < LEAF_LEVEL {
        let (status, _, bytes) = get(
            &served.state,
            &format!("/api/v1/buildings/osm/subtrees/{level}/0/0.subtree"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "subtree at level {level}");
        assert_eq!(&bytes[..4], b"subt");
        level += subtree_levels;
    }
    for uri in [
        "/api/v1/buildings/osm/subtrees/3/0/0.subtree",
        "/api/v1/buildings/osm/subtrees/16/0/0.subtree",
        "/api/v1/buildings/osm/subtrees/4/16/0.subtree",
        "/api/v1/buildings/osm/content/14/0/0.glb",
    ] {
        assert_eq!(
            get(&served.state, uri).await.0,
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfigured_layer_names_what_is_missing() {
    let state = common::test_state().await;
    let (status, _, body) = get(&state, TILESET_PATH).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let message = String::from_utf8(body).unwrap();
    assert!(
        message.contains("TILETOPIA_OSM_BUILDINGS_OVERPASS_URL"),
        "{message}"
    );
    assert!(
        message.contains("TILETOPIA_OSM_BUILDINGS_CACHE_DIR"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_buildings_ion_id_resolves_without_a_token_and_new_assets_skip_both_reserved_ids() {
    let global_terrain = GlobalTerrain::new(GlobalTerrainSettings {
        dem_url: None,
        geoid_url: None,
        coarse_url: None,
        cache_dir: None,
        cache_bytes: 1 << 30,
        ion_asset_id: Some(5),
        bathymetry_ion_asset_id: None,
    });
    let served = serve(
        Vec::new(),
        common::overpass_buildings(&[]),
        global_terrain,
        Some(6),
    )
    .await;

    let (status, _, body) = get(&served.state, "/v1/assets/6/endpoint").await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let endpoint: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(endpoint["type"], "3DTILES");
    assert!(endpoint["url"].as_str().unwrap().ends_with(TILESET_PATH));
    assert!(
        endpoint["attributions"][0]["html"]
            .as_str()
            .unwrap()
            .contains("OpenStreetMap")
    );

    assert_eq!(common::uploaded_ion_id(&served.state).await, 7);
    assert_eq!(
        get(&served.state, "/v1/assets/7/endpoint").await.0,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_id_counter_steps_over_a_run_of_reserved_ids() {
    let state = common::test_state().await;
    tiletopia_server::ion_compat::reserve_ion_ids(&state.db, &[("FIRST", 6), ("SECOND", 7)])
        .await
        .unwrap();
    assert_eq!(common::uploaded_ion_id(&state).await, 5);
    assert_eq!(common::uploaded_ion_id(&state).await, 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_one_ion_id_for_both_layers() {
    let state = common::test_state().await;
    let refusal = tiletopia_server::ion_compat::reserve_ion_ids(
        &state.db,
        &[
            (tiletopia_server::global_terrain::ION_ASSET_ID_VAR, 7),
            (tiletopia_server::osm_buildings::ION_ASSET_ID_VAR, 7),
        ],
    )
    .await
    .unwrap_err();
    assert!(
        refusal.contains("TILETOPIA_GLOBAL_TERRAIN_ION_ASSET_ID"),
        "{refusal}"
    );
    assert!(
        refusal.contains("TILETOPIA_OSM_BUILDINGS_ION_ASSET_ID"),
        "{refusal}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_overpass_is_asked_again() {
    let leaf = leaf_containing(7.45, 46.95);
    let ring = square_around(
        (leaf.west + leaf.east) * 0.5,
        (leaf.south + leaf.north) * 0.5,
    );
    let served = serve(
        vec![StatusCode::BAD_GATEWAY],
        common::overpass_buildings(&[(&ring, json!({ "building": "yes" }))]),
        common::unconfigured_global_terrain(),
        None,
    )
    .await;
    let uri = format!(
        "/api/v1/buildings/osm/content/{LEAF_LEVEL}/{}/{}.glb",
        leaf.x, leaf.y
    );

    let (status, _, body) = get(&served.state, &uri).await;

    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(served.queries.lock().unwrap().len(), 2);
}

#[derive(Default)]
struct PbfExtract {
    strings: Vec<String>,
    group: Vec<u8>,
}

fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = Vec::new();
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn number_field(field: u64, value: u64) -> Vec<u8> {
    [varint(field << 3), varint(value)].concat()
}

fn bytes_field(field: u64, bytes: &[u8]) -> Vec<u8> {
    [
        varint(field << 3 | 2),
        varint(bytes.len() as u64),
        bytes.to_vec(),
    ]
    .concat()
}

fn packed_field(field: u64, values: impl IntoIterator<Item = u64>) -> Vec<u8> {
    let packed: Vec<u8> = values.into_iter().flat_map(varint).collect();
    bytes_field(field, &packed)
}

fn deltas(ids: &[i64]) -> Vec<u64> {
    let mut previous = 0;
    ids.iter()
        .map(|&id| zigzag(id - std::mem::replace(&mut previous, id)))
        .collect()
}

// the osm pbf format, https://wiki.openstreetmap.org/wiki/PBF_Format, with uncompressed blobs
impl PbfExtract {
    fn string(&mut self, text: &str) -> u64 {
        if self.strings.is_empty() {
            self.strings.push(String::new());
        }
        self.strings.push(text.to_string());
        self.strings.len() as u64 - 1
    }

    fn tag_fields(&mut self, tags: &[(&str, &str)]) -> Vec<u8> {
        let keys: Vec<u64> = tags.iter().map(|(key, _)| self.string(key)).collect();
        let values: Vec<u64> = tags.iter().map(|(_, value)| self.string(value)).collect();
        [packed_field(2, keys), packed_field(3, values)].concat()
    }

    fn node(&mut self, id: i64, [longitude, latitude]: [f64; 2]) {
        let decimicro = |degrees: f64| zigzag((degrees * 1e7).round() as i64);
        let node = [
            number_field(1, zigzag(id)),
            number_field(8, decimicro(latitude)),
            number_field(9, decimicro(longitude)),
        ];
        self.group.extend(bytes_field(1, &node.concat()));
    }

    // the ring's nodes take the ids after the way's id
    fn ring_way(&mut self, id: i64, ring: &[[f64; 2]], tags: &[(&str, &str)]) {
        let mut refs = Vec::new();
        for (index, &corner) in ring.iter().enumerate() {
            refs.push(id + 1 + index as i64);
            self.node(id + 1 + index as i64, corner);
        }
        refs.push(id + 1);
        let way = [
            number_field(1, id as u64),
            self.tag_fields(tags),
            packed_field(8, deltas(&refs)),
        ];
        self.group.extend(bytes_field(3, &way.concat()));
    }

    fn relation(&mut self, id: i64, members: &[(i64, &str)], tags: &[(&str, &str)]) {
        let roles: Vec<u64> = members.iter().map(|(_, role)| self.string(role)).collect();
        let ids: Vec<i64> = members.iter().map(|(id, _)| *id).collect();
        let relation = [
            number_field(1, id as u64),
            self.tag_fields(tags),
            packed_field(8, roles),
            packed_field(9, deltas(&ids)),
            packed_field(10, members.iter().map(|_| 1)),
        ];
        self.group.extend(bytes_field(4, &relation.concat()));
    }

    fn write(&self, path: &std::path::Path) {
        let table: Vec<u8> = self
            .strings
            .iter()
            .flat_map(|text| bytes_field(1, text.as_bytes()))
            .collect();
        let block = [bytes_field(1, &table), bytes_field(2, &self.group)].concat();
        let blob = [bytes_field(1, &block), number_field(2, block.len() as u64)].concat();
        let header = [
            bytes_field(1, b"OSMData"),
            number_field(3, blob.len() as u64),
        ]
        .concat();
        let file = [(header.len() as u32).to_be_bytes().to_vec(), header, blob].concat();
        std::fs::write(path, file).unwrap();
    }
}

fn rectangle([longitude, latitude]: [f64; 2], half_width: f64, half_height: f64) -> Vec<[f64; 2]> {
    vec![
        [longitude - half_width, latitude - half_height],
        [longitude + half_width, latitude - half_height],
        [longitude + half_width, latitude + half_height],
        [longitude - half_width, latitude + half_height],
    ]
}

const HOUSE: [f64; 2] = [7.4500, 46.9500];
const HANGAR: [f64; 2] = [7.4600, 46.9510];

fn write_town(path: &std::path::Path, house_height: &str) {
    let mut town = PbfExtract::default();
    town.ring_way(
        1000,
        &rectangle(HOUSE, 1e-4, 1e-4),
        &[
            ("building", "house"),
            ("addr:street", "Kramgasse"),
            ("height", "20"),
        ],
    );
    town.ring_way(
        2000,
        &rectangle(HOUSE, 1e-4, 1e-4),
        &[
            ("building:part", "yes"),
            ("height", house_height),
            ("min_height", "3"),
            ("roof:shape", "pyramidal"),
            ("roof:height", "2"),
            ("building:colour", "red"),
            ("roof:colour", "#000000"),
        ],
    );
    // 455 by 222 metres
    town.ring_way(3000, &rectangle(HANGAR, 3e-3, 1e-3), &[]);
    town.ring_way(4000, &rectangle(HANGAR, 1e-3, 5e-4), &[]);
    town.relation(
        5000,
        &[(3000, "outer"), (4000, "inner")],
        &[
            ("type", "multipolygon"),
            ("building", "hangar"),
            ("name", "Hall"),
        ],
    );
    town.write(path);
}

async fn serve_extract(
    extract: &std::path::Path,
    cache: &std::path::Path,
) -> Result<Arc<AppState>, String> {
    let global_terrain = common::unconfigured_global_terrain();
    let osm_buildings = OsmBuildings::new(
        OsmBuildingsSettings {
            overpass_url: None,
            extract: Some(extract.to_path_buf()),
            cache_dir: Some(cache.to_path_buf()),
            cache_bytes: 1 << 30,
            ion_asset_id: None,
        },
        &global_terrain,
    )?;
    Ok(common::test_state_with_global_layers(global_terrain, osm_buildings).await)
}

fn tile_uri(level: u32, [longitude, latitude]: [f64; 2]) -> String {
    let tiles = f64::from(1u32 << level);
    let x = ((longitude + 180.0) / 360.0 * tiles) as u32;
    let y = ((latitude + 90.0) / 180.0 * tiles) as u32;
    format!("/api/v1/buildings/osm/content/{level}/{x}/{y}.glb")
}

// EXT_structural_metadata strings are one run of bytes cut at u32 offsets
fn text_property(glb: &[u8], name: &str) -> Vec<String> {
    let json = glb_json(glb);
    let binary = &glb[28 + u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize..];
    let table = &json["extensions"]["EXT_structural_metadata"]["propertyTables"][0];
    let property = &table["properties"][name];
    let view = |key: &str| {
        let view = &json["bufferViews"][property[key].as_u64().unwrap() as usize];
        let start = view["byteOffset"].as_u64().unwrap() as usize;
        &binary[start..start + view["byteLength"].as_u64().unwrap() as usize]
    };
    let offsets: Vec<usize> = view("stringOffsets")
        .as_chunks::<4>()
        .0
        .iter()
        .take(table["count"].as_u64().unwrap() as usize + 1)
        .map(|&bytes| u32::from_le_bytes(bytes) as usize)
        .collect();
    offsets
        .windows(2)
        .map(|pair| String::from_utf8(view("values")[pair[0]..pair[1]].to_vec()).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extract_puts_a_large_building_in_a_coarser_tile_than_a_house() {
    let files = tempfile::tempdir().unwrap();
    let extract = files.path().join("town.osm.pbf");
    write_town(&extract, "15");
    let state = serve_extract(&extract, &files.path().join("cache"))
        .await
        .unwrap();

    // the hangar is 506 metres from corner to corner, between the 400 and 800 metre errors of levels 11 and 10
    let (status, _, hangar) = get(&state, &tile_uri(11, HANGAR)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&hangar)
    );
    let positions = common::glb_earth_centred_positions(&hangar);
    // one level, on the courtyard's corners as well
    assert_has_corner(&positions, rectangle(HANGAR, 3e-3, 1e-3)[0], 3.0);
    assert_has_corner(&positions, rectangle(HANGAR, 1e-3, 5e-4)[2], 3.0);
    assert_eq!(text_property(&hangar, "elementType"), ["relation"]);
    assert_eq!(text_property(&hangar, "name"), ["Hall"]);

    let (status, _, house) = get(&state, &tile_uri(LEAF_LEVEL, HOUSE)).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&house)
    );
    let positions = common::glb_earth_centred_positions(&house);
    let corner = rectangle(HOUSE, 1e-4, 1e-4)[0];
    assert_has_corner(&positions, corner, 3.0);
    assert_has_corner(&positions, corner, 13.0);
    assert_has_corner(&positions, HOUSE, 15.0);
    // only the part is drawn, and it has the address of its building
    assert_eq!(text_property(&house, "building"), ["house"]);
    assert_eq!(text_property(&house, "addr:street"), ["Kramgasse"]);
    assert_eq!(text_property(&house, "part#building:part"), ["yes"]);
    assert_eq!(text_property(&house, "cesium#color"), [""]);
    let primitive = &glb_json(&house)["meshes"][0]["primitives"][0];
    assert!(primitive["attributes"]["COLOR_0"].is_u64());

    for empty in [tile_uri(LEAF_LEVEL, HANGAR), tile_uri(11, [8.0, 47.0])] {
        assert_eq!(
            get(&state, &empty).await.0,
            StatusCode::NOT_FOUND,
            "{empty}"
        );
    }
    let subtree = |uri: &str| {
        uri.replace("content", "subtrees")
            .replace(".glb", ".subtree")
    };
    let (status, _, bytes) = get(&state, &subtree(&tile_uri(8, HANGAR))).await;
    assert_eq!(status, StatusCode::OK);
    let json_length = u64::from_le_bytes(bytes[8..16].try_into().unwrap()) as usize;
    let json: Value = serde_json::from_slice(&bytes[24..24 + json_length]).unwrap();
    assert_eq!(json["contentAvailability"][0]["availableCount"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_extract_is_read_again_when_it_changes_and_not_before() {
    let files = tempfile::tempdir().unwrap();
    let extract = files.path().join("town.osm.pbf");
    let cache = files.path().join("cache");
    let index = cache.join("extract/buildings.index");
    let house = tile_uri(LEAF_LEVEL, HOUSE);
    write_town(&extract, "15");
    let state = serve_extract(&extract, &cache).await.unwrap();
    assert_eq!(get(&state, &house).await.0, StatusCode::OK);
    let written = std::fs::metadata(&index).unwrap().modified().unwrap();
    serve_extract(&extract, &cache).await.unwrap();
    assert_eq!(
        std::fs::metadata(&index).unwrap().modified().unwrap(),
        written
    );

    write_town(&extract, "115");
    let state = serve_extract(&extract, &cache).await.unwrap();
    assert_eq!(get(&state, &house).await.0, StatusCode::NOT_FOUND);
    // 115 metres is over the 100 metre error of level 13
    let (status, _, tower) = get(&state, &tile_uri(13, HOUSE)).await;
    assert_eq!(status, StatusCode::OK);
    assert_has_corner(&common::glb_earth_centred_positions(&tower), HOUSE, 115.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_refuses_an_unreadable_extract_and_two_sources() {
    let files = tempfile::tempdir().unwrap();
    let extract = files.path().join("broken.osm.pbf");
    std::fs::write(&extract, b"not a pbf").unwrap();
    let refusal = serve_extract(&extract, files.path()).await.err().unwrap();
    assert!(refusal.contains("broken.osm.pbf"), "{refusal}");

    let both = OsmBuildings::new(
        OsmBuildingsSettings {
            overpass_url: Some("http://127.0.0.1:9/".to_string()),
            extract: Some(extract),
            cache_dir: Some(files.path().to_path_buf()),
            cache_bytes: 1 << 30,
            ion_asset_id: None,
        },
        &common::unconfigured_global_terrain(),
    );
    assert!(both.err().unwrap().contains("both set"));
}
