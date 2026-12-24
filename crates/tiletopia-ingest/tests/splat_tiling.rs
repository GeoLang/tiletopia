use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use tiletopia_core::spatial::GeodeticPosition;
use tiletopia_core::splat_tiler::MAXIMUM_SPLATS_PER_TILE;
use tiletopia_core::tiling_progress::{TilingProgress, TilingStopped};
use tiletopia_ingest::splat_reader;

const GRID: [usize; 3] = [40, 40, 25];
const SPACING_METRES: f64 = 0.25;
const ORIGIN: [f64; 3] = [100.0, -50.0, 20.0];
const MAXIMUM_SPLATS: u64 = 50_000;
// KHR_gaussian_splatting: diffuse colour is the dc coefficient times this plus 0.5
const SPHERICAL_HARMONIC_DEGREE_0: f64 = 0.282_094_791_773_878;
// spz stores 0.15 times the dc coefficient
const SPZ_COLOR_SCALE: f64 = 0.15;
const SPZ_MAGIC: u32 = 0x5053_474e;

// spz keeps positions to 12 fractional bits and f32 input adds a little more
const POSITION_TOLERANCE_METRES: f64 = 5e-4;
// spz stores log scale in steps of one sixteenth, so linear scale is within e^(1/32) - 1
const RELATIVE_SCALE_TOLERANCE: f64 = 0.032;
// spz rotations keep 9 bits over 0 to one over root two, and the largest component adds up their error
const ROTATION_TOLERANCE: f64 = 3e-3;
const OPACITY_TOLERANCE: f64 = 0.5 / 255.0 + 1e-6;
const COLOR_TOLERANCE: f64 = SPHERICAL_HARMONIC_DEGREE_0 * 0.5 / (SPZ_COLOR_SCALE * 255.0) + 1e-6;
const HIGHER_DEGREE_TOLERANCE: f64 = 0.5 / 128.0 + 1e-6;
const BOX_TOLERANCE_METRES: f64 = 1e-9;
// KHR_gaussian_splatting cuts the ellipse kernel off at a Mahalanobis distance of 3
const KERNEL_CUTOFF_SIGMAS: f64 = 3.0;

const PLY_PROPERTIES: [&str; 26] = [
    "x", "y", "z", "nx", "ny", "nz", "f_dc_0", "f_dc_1", "f_dc_2", "f_rest_0", "f_rest_1",
    "f_rest_2", "f_rest_3", "f_rest_4", "f_rest_5", "f_rest_6", "f_rest_7", "f_rest_8", "opacity",
    "scale_0", "scale_1", "scale_2", "rot_0", "rot_1", "rot_2", "rot_3",
];

const NICE: GeodeticPosition = GeodeticPosition {
    longitude_degrees: 7.4,
    latitude_degrees: 43.7,
    ellipsoid_height: 0.0,
};

struct InputSplat {
    position: [f32; 3],
    color_dc: [f32; 3],
    // channel major, as 3dgs writes f_rest
    higher_degree: [f32; 9],
    opacity_logit: f32,
    log_scale: [f32; 3],
    rotation_wxyz: [f32; 4],
}

impl InputSplat {
    fn ply_row(&self) -> Vec<f32> {
        let mut row = self.position.to_vec();
        row.extend([0.0; 3]);
        row.extend(self.color_dc);
        row.extend(self.higher_degree);
        row.push(self.opacity_logit);
        row.extend(self.log_scale);
        row.extend(self.rotation_wxyz);
        row
    }
}

struct NumberSequence(u64);

impl NumberSequence {
    fn between(&mut self, low: f32, high: f32) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let unit = (self.0 >> 40) as f32 / (1u64 << 24) as f32;
        low + (high - low) * unit
    }
}

fn input_splats() -> Vec<InputSplat> {
    let mut numbers = NumberSequence(7);
    let mut splats = Vec::new();
    for i in 0..GRID[0] {
        for j in 0..GRID[1] {
            for k in 0..GRID[2] {
                let jitter = SPACING_METRES as f32 / 5.0;
                let cell = [i, j, k];
                let position = [0, 1, 2].map(|axis| {
                    (ORIGIN[axis] + cell[axis] as f64 * SPACING_METRES) as f32
                        + numbers.between(-jitter, jitter)
                });
                splats.push(InputSplat {
                    position,
                    color_dc: [0; 3].map(|_| numbers.between(-1.5, 1.5)),
                    higher_degree: [0; 9].map(|_| numbers.between(-0.9, 0.9)),
                    opacity_logit: numbers.between(-5.0, 5.0),
                    log_scale: [0; 3].map(|_| numbers.between(-6.0, -1.0)),
                    rotation_wxyz: [0; 4].map(|_| numbers.between(-2.0, 2.0)),
                });
            }
        }
    }
    splats
}

fn grid_cell(position: [f64; 3]) -> [i64; 3] {
    [0, 1, 2].map(|axis| ((position[axis] - ORIGIN[axis]) / SPACING_METRES).round() as i64)
}

fn write_binary_ply(path: &Path, properties: &[&str], rows: &[Vec<f32>]) {
    let mut bytes = format!(
        "ply\nformat binary_little_endian 1.0\nelement vertex {}\n",
        rows.len()
    )
    .into_bytes();
    for property in properties {
        bytes.extend_from_slice(format!("property float {property}\n").as_bytes());
    }
    bytes.extend_from_slice(b"end_header\n");
    for row in rows {
        for value in row {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    std::fs::write(path, bytes).unwrap();
}

struct DecodedSplat {
    position: [f64; 3],
    linear_scale: [f64; 3],
    rotation_xyzw: [f64; 4],
    opacity: f64,
    color: [f64; 3],
    higher_degree: Vec<f64>,
}

fn sign_extended(bytes: &[u8]) -> i32 {
    let fill = if bytes[2] & 0x80 == 0 { 0 } else { 0xff };
    i32::from_le_bytes([bytes[0], bytes[1], bytes[2], fill])
}

fn smallest_three_rotation(bytes: &[u8]) -> [f64; 4] {
    let mut packed = u32::from_le_bytes(bytes.try_into().unwrap());
    let largest = (packed >> 30) as usize;
    let mut rotation = [0.0; 4];
    let mut sum_of_squares = 0.0;
    for component in (0..4).rev() {
        if component == largest {
            continue;
        }
        let magnitude = f64::from(packed & 511) / 511.0 * std::f64::consts::FRAC_1_SQRT_2;
        let negative = (packed >> 9) & 1 == 1;
        packed >>= 10;
        rotation[component] = if negative { -magnitude } else { magnitude };
        sum_of_squares += rotation[component] * rotation[component];
    }
    rotation[largest] = (1.0 - sum_of_squares).max(0.0).sqrt();
    rotation
}

struct DecodedTile {
    gltf: serde_json::Value,
    splats: Vec<DecodedSplat>,
}

fn decode_tile(path: &Path) -> DecodedTile {
    let glb = std::fs::read(path).unwrap();
    let json_length = u32::from_le_bytes(glb[12..16].try_into().unwrap()) as usize;
    let gltf: serde_json::Value = serde_json::from_slice(&glb[20..20 + json_length]).unwrap();
    let bin = &glb[20 + json_length + 8..];
    let primitive = &gltf["meshes"][0]["primitives"][0];
    let view_index = primitive["extensions"]["KHR_gaussian_splatting"]["extensions"]
        ["KHR_gaussian_splatting_compression_spz_2"]["bufferView"]
        .as_u64()
        .unwrap() as usize;
    let view_length = gltf["bufferViews"][view_index]["byteLength"]
        .as_u64()
        .unwrap() as usize;
    let mut spz = Vec::new();
    flate2::read::GzDecoder::new(&bin[..view_length])
        .read_to_end(&mut spz)
        .unwrap();

    let word = |offset: usize| u32::from_le_bytes(spz[offset..offset + 4].try_into().unwrap());
    assert_eq!(word(0), SPZ_MAGIC);
    assert_eq!(word(4), 3);
    let count = word(8) as usize;
    let degree = spz[12] as usize;
    let fixed_point_scale = f64::from(1u32 << spz[13]);
    let higher_degree_count = [0, 9, 24, 45][degree];
    let positions = 16;
    let alphas = positions + count * 9;
    let colors = alphas + count;
    let scales = colors + count * 3;
    let rotations = scales + count * 3;
    let higher_degrees = rotations + count * 4;
    assert_eq!(spz.len(), higher_degrees + count * higher_degree_count);

    let matrix: Vec<f64> = serde_json::from_value(gltf["nodes"][0]["matrix"].clone()).unwrap();
    let splats = (0..count)
        .map(|splat| {
            let local = [0, 1, 2].map(|axis| {
                let start = positions + splat * 9 + axis * 3;
                f64::from(sign_extended(&spz[start..start + 3])) / fixed_point_scale
            });
            let y_up = [0, 1, 2].map(|row| {
                matrix[row] * local[0]
                    + matrix[4 + row] * local[1]
                    + matrix[8 + row] * local[2]
                    + matrix[12 + row]
            });
            DecodedSplat {
                position: [y_up[0], -y_up[2], y_up[1]],
                linear_scale: [0, 1, 2]
                    .map(|axis| (f64::from(spz[scales + splat * 3 + axis]) / 16.0 - 10.0).exp()),
                rotation_xyzw: smallest_three_rotation(
                    &spz[rotations + splat * 4..rotations + splat * 4 + 4],
                ),
                opacity: f64::from(spz[alphas + splat]) / 255.0,
                color: [0, 1, 2].map(|channel| {
                    let dc = (f64::from(spz[colors + splat * 3 + channel]) / 255.0 - 0.5)
                        / SPZ_COLOR_SCALE;
                    0.5 + SPHERICAL_HARMONIC_DEGREE_0 * dc
                }),
                higher_degree: (0..higher_degree_count)
                    .map(|value| {
                        (f64::from(spz[higher_degrees + splat * higher_degree_count + value])
                            - 128.0)
                            / 128.0
                    })
                    .collect(),
            }
        })
        .collect();
    DecodedTile { gltf, splats }
}

struct TileVisit {
    box_values: [f64; 12],
    geometric_error: f64,
    uri: String,
}

fn collect_tiles(tile: &serde_json::Value, visits: &mut Vec<TileVisit>) {
    visits.push(TileVisit {
        box_values: serde_json::from_value(tile["boundingVolume"]["box"].clone()).unwrap(),
        geometric_error: tile["geometricError"].as_f64().unwrap(),
        uri: tile["content"]["uri"].as_str().unwrap().to_string(),
    });
    let parent_box = visits.last().unwrap().box_values;
    if let Some(children) = tile["children"].as_array() {
        for child in children {
            let child_box: [f64; 12] =
                serde_json::from_value(child["boundingVolume"]["box"].clone()).unwrap();
            assert!(
                (0..3).all(|axis| {
                    (child_box[axis] - parent_box[axis]).abs() + child_box[3 + axis * 4]
                        <= parent_box[3 + axis * 4] + BOX_TOLERANCE_METRES
                }),
                "{child_box:?} reaches outside its parent {parent_box:?}"
            );
            collect_tiles(child, visits);
        }
    }
}

fn box_contains_splat(
    box_values: &[f64; 12],
    center: [f64; 3],
    radius: f64,
    tolerance: f64,
) -> bool {
    (0..3).all(|axis| {
        let half_extent = box_values[3 + axis * 4];
        (center[axis] - box_values[axis]).abs() + radius <= half_extent + tolerance
    })
}

fn extent_radius(splat: &DecodedSplat) -> f64 {
    KERNEL_CUTOFF_SIGMAS * splat.linear_scale.into_iter().fold(0.0, f64::max)
}

#[test]
fn a_splat_ply_round_trips_through_spz_tiles() {
    let dir = tempfile::tempdir().unwrap();
    let ply = dir.path().join("capture.ply");
    let inputs = input_splats();
    let rows: Vec<Vec<f32>> = inputs.iter().map(InputSplat::ply_row).collect();
    write_binary_ply(&ply, &PLY_PROPERTIES, &rows);
    let input_by_cell: HashMap<[i64; 3], &InputSplat> = inputs
        .iter()
        .map(|splat| (grid_cell(splat.position.map(f64::from)), splat))
        .collect();
    assert_eq!(input_by_cell.len(), inputs.len());

    assert!(splat_reader::is_splat_capture(&ply).unwrap());
    let output = dir.path().join("tiles");
    tile(&ply, &output).unwrap();
    let written: Vec<_> = std::fs::read_dir(&output)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(written.len(), 2, "{written:?}");

    let tileset: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(output.join("tileset.json")).unwrap())
            .unwrap();
    assert_eq!(
        tileset["extensionsUsed"],
        serde_json::json!(["3DTILES_content_gltf"])
    );
    let mut visits = Vec::new();
    collect_tiles(&tileset["root"], &mut visits);

    let mut found_cells: HashMap<[i64; 3], usize> = HashMap::new();
    let mut root_splats = Vec::new();
    for visit in &visits {
        let tile = decode_tile(&output.join(&visit.uri));
        let gltf = &tile.gltf;
        let splat_extensions = serde_json::json!([
            "KHR_gaussian_splatting",
            "KHR_gaussian_splatting_compression_spz_2"
        ]);
        assert_eq!(gltf["extensionsUsed"], splat_extensions);
        assert_eq!(gltf["extensionsRequired"], splat_extensions);
        let primitive = &gltf["meshes"][0]["primitives"][0];
        assert_eq!(primitive["mode"], 0);
        for semantic in [
            "POSITION",
            "COLOR_0",
            "KHR_gaussian_splatting:SCALE",
            "KHR_gaussian_splatting:ROTATION",
            "KHR_gaussian_splatting:SH_DEGREE_1_COEF_0",
            "KHR_gaussian_splatting:SH_DEGREE_1_COEF_1",
            "KHR_gaussian_splatting:SH_DEGREE_1_COEF_2",
        ] {
            let accessor = primitive["attributes"][semantic].as_u64().unwrap() as usize;
            assert_eq!(
                gltf["accessors"][accessor]["count"].as_u64().unwrap() as usize,
                tile.splats.len(),
                "{semantic}"
            );
        }
        assert!(primitive["attributes"]["KHR_gaussian_splatting:SH_DEGREE_2_COEF_0"].is_null());

        for splat in &tile.splats {
            assert!(
                box_contains_splat(
                    &visit.box_values,
                    splat.position,
                    extent_radius(splat),
                    POSITION_TOLERANCE_METRES
                ),
                "{:?} sits outside tile {}",
                splat.position,
                visit.uri
            );
            if visit.geometric_error > 0.0 {
                continue;
            }
            let cell = grid_cell(splat.position);
            let input = input_by_cell[&cell];
            let input_position = input.position.map(f64::from);
            let radius = extent_radius(splat);
            assert!(box_contains_splat(
                &visit.box_values,
                input_position,
                radius,
                BOX_TOLERANCE_METRES
            ));
            assert!(box_contains_splat(
                &visits[0].box_values,
                input_position,
                radius,
                BOX_TOLERANCE_METRES
            ));
            *found_cells.entry(cell).or_default() += 1;

            for (axis, input_coordinate) in input_position.iter().enumerate() {
                assert!(
                    (splat.position[axis] - input_coordinate).abs() < POSITION_TOLERANCE_METRES
                );
                let expected_scale = f64::from(input.log_scale[axis]).exp();
                assert!(
                    (splat.linear_scale[axis] / expected_scale - 1.0).abs()
                        < RELATIVE_SCALE_TOLERANCE
                );
                let expected_color =
                    0.5 + SPHERICAL_HARMONIC_DEGREE_0 * f64::from(input.color_dc[axis]);
                assert!((splat.color[axis] - expected_color).abs() < COLOR_TOLERANCE);
            }
            let expected_opacity = 1.0 / (1.0 + (-f64::from(input.opacity_logit)).exp());
            assert!((splat.opacity - expected_opacity).abs() < OPACITY_TOLERANCE);

            let [w, x, y, z] = input.rotation_wxyz.map(f64::from);
            let length = (w * w + x * x + y * y + z * z).sqrt();
            let expected_rotation = [x / length, y / length, z / length, w / length];
            let alignment: f64 = (0..4)
                .map(|c| expected_rotation[c] * splat.rotation_xyzw[c])
                .sum();
            for (component, expected) in expected_rotation.iter().enumerate() {
                let decoded = splat.rotation_xyzw[component] * alignment.signum();
                assert!((decoded - expected).abs() < ROTATION_TOLERANCE);
            }

            for coefficient in 0..3 {
                for channel in 0..3 {
                    let expected = f64::from(input.higher_degree[channel * 3 + coefficient]);
                    let decoded = splat.higher_degree[coefficient * 3 + channel];
                    assert!((decoded - expected).abs() < HIGHER_DEGREE_TOLERANCE);
                }
            }
        }
        if visit.uri == visits[0].uri {
            root_splats = tile.splats;
        }
    }

    assert_eq!(found_cells.len(), inputs.len());
    assert!(found_cells.values().all(|&count| count == 1));

    assert!(
        visits[0].geometric_error > 0.0,
        "the root is not a coarser level"
    );
    assert_eq!(root_splats.len(), MAXIMUM_SPLATS_PER_TILE);
    let mean_position = |positions: &[[f64; 3]]| {
        [0, 1, 2].map(|axis| {
            positions.iter().map(|position| position[axis]).sum::<f64>() / positions.len() as f64
        })
    };
    let input_positions: Vec<_> = inputs
        .iter()
        .map(|splat| splat.position.map(f64::from))
        .collect();
    let root_positions: Vec<_> = root_splats.iter().map(|splat| splat.position).collect();
    for (merged, input) in mean_position(&root_positions)
        .into_iter()
        .zip(mean_position(&input_positions))
    {
        assert!((merged - input).abs() < SPACING_METRES, "{merged} {input}");
    }
}

fn tile(capture: &Path, output: &Path) -> Result<usize, tiletopia_ingest::IngestError> {
    splat_reader::tile(
        capture,
        Some(&NICE),
        MAXIMUM_SPLATS,
        output,
        &TilingProgress::unreported(),
    )
}

#[test]
fn a_stopped_tiling_ends_at_its_next_report_and_leaves_no_work_files() {
    let dir = tempfile::tempdir().unwrap();
    let ply = dir.path().join("capture.ply");
    let rows: Vec<Vec<f32>> = input_splats().iter().map(InputSplat::ply_row).collect();
    write_binary_ply(&ply, &PLY_PROPERTIES, &rows);
    let output = dir.path().join("tiles");
    let reports = std::sync::Mutex::new(Vec::new());
    let report = |fraction: f64| {
        reports.lock().unwrap().push(fraction);
        if fraction > 0.5 {
            Err(TilingStopped)
        } else {
            Ok(())
        }
    };

    let error = splat_reader::tile(
        &ply,
        Some(&NICE),
        MAXIMUM_SPLATS,
        &output,
        &TilingProgress::new(&report),
    )
    .unwrap_err();

    assert!(error.to_string().contains("stopped"), "{error}");
    let reports = reports.into_inner().unwrap();
    assert!(reports.is_sorted(), "{reports:?}");
    assert_eq!(
        reports.iter().filter(|fraction| **fraction > 0.5).count(),
        1
    );
    assert!(!output.join("splat_work").exists());
    assert!(!output.join("tileset.json").exists());
}

#[test]
fn an_infinite_opacity_is_an_opaque_splat() {
    let dir = tempfile::tempdir().unwrap();
    let ply = dir.path().join("capture.ply");
    let mut splat = input_splats().swap_remove(0);
    splat.opacity_logit = f32::INFINITY;
    write_binary_ply(&ply, &PLY_PROPERTIES, &[splat.ply_row()]);
    assert_eq!(tile_one_leaf(&ply).splats[0].opacity, 1.0);

    splat.opacity_logit = f32::NAN;
    write_binary_ply(&ply, &PLY_PROPERTIES, &[splat.ply_row()]);
    let error = tile_error(&ply);
    assert!(error.contains("opacity is NaN"), "{error}");
}

fn tile_error(capture: &Path) -> String {
    tile(capture, &capture.with_extension("out"))
        .unwrap_err()
        .to_string()
}

struct TiledCapture {
    root_transform: Vec<f64>,
    splats: Vec<DecodedSplat>,
}

fn tile_one_leaf(capture: &Path) -> TiledCapture {
    let output = capture.with_extension("out");
    tile(capture, &output).unwrap();
    let tileset: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output.join("tileset.json")).unwrap()).unwrap();
    let mut splats = decode_tile(&output.join("tiles/root.glb")).splats;
    splats.sort_by(|a, b| a.position[0].total_cmp(&b.position[0]));
    TiledCapture {
        root_transform: serde_json::from_value(tileset["root"]["transform"].clone()).unwrap(),
        splats,
    }
}

const SPZ_POSITION_STEP: f64 = 1.0 / 4096.0;
const SPZ_FIXED_POSITIONS: [[i32; 3]; 2] = [[-4096, 8192, 1], [4097, -2, 12288]];
const SPZ_ALPHAS: [u8; 2] = [255, 51];
const SPZ_SCALES: [u8; 6] = [80, 96, 112, 100, 101, 102];
const COORDINATE_SYSTEM_EXTENSION: u32 = 0xadbe_0003;
const SPZ_DEGREE_4_COEFFICIENTS: usize = 72;

fn spz_columns(version: u32) -> Vec<Vec<u8>> {
    let positions = SPZ_FIXED_POSITIONS
        .iter()
        .flatten()
        .flat_map(|fixed| fixed.to_le_bytes()[..3].to_vec())
        .collect();
    // a quarter turn about x, then no turn
    let rotations = if version == 2 {
        vec![218, 128, 128, 128, 128, 128]
    } else {
        let quarter_turn = (3u32 << 30) | (511 << 20);
        let no_turn = 3u32 << 30;
        [quarter_turn, no_turn]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect()
    };
    let coefficients = (0..2 * SPZ_DEGREE_4_COEFFICIENTS)
        .map(|value| value as u8)
        .collect();
    vec![
        positions,
        SPZ_ALPHAS.to_vec(),
        vec![128; 6],
        SPZ_SCALES.to_vec(),
        rotations,
        coefficients,
    ]
}

fn coordinate_system_record(number: u32) -> Vec<u8> {
    [COORDINATE_SYSTEM_EXTENSION, 4, number]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
}

fn write_spz(path: &Path, version: u32, splat_count: u32, extensions: &[u8]) {
    let mut header: Vec<u8> = [SPZ_MAGIC, version, splat_count]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
    let columns = spz_columns(version);
    let flags = if extensions.is_empty() { 0 } else { 2 };
    header.extend([4, 12, flags, 0]);
    if version < 4 {
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = flate2::write::GzEncoder::new(file, flate2::Compression::default());
        encoder.write_all(&header).unwrap();
        encoder.write_all(&columns.concat()).unwrap();
        encoder.write_all(extensions).unwrap();
        encoder.finish().unwrap();
        return;
    }
    header[15] = columns.len() as u8;
    header.extend((32 + extensions.len() as u32).to_le_bytes());
    header.extend([0; 12]);
    header.extend(extensions);
    let streams: Vec<Vec<u8>> = columns
        .iter()
        .map(|column| {
            ruzstd::encoding::compress_to_vec(
                column.as_slice(),
                ruzstd::encoding::CompressionLevel::Fastest,
            )
        })
        .collect();
    for (stream, column) in streams.iter().zip(&columns) {
        header.extend((stream.len() as u64).to_le_bytes());
        header.extend((column.len() as u64).to_le_bytes());
    }
    header.extend(streams.concat());
    std::fs::write(path, header).unwrap();
}

#[test]
fn spz_versions_2_3_and_4_keep_their_splats_and_point_y_up() {
    let dir = tempfile::tempdir().unwrap();
    for version in [2, 3, 4] {
        let capture = dir.path().join(format!("version{version}.spz"));
        write_spz(&capture, version, 2, &[]);
        assert!(splat_reader::is_splat_capture(&capture).unwrap());

        let tiled = tile_one_leaf(&capture);

        assert_eq!(tiled.splats.len(), 2);
        for (index, splat) in tiled.splats.iter().enumerate() {
            let expected =
                SPZ_FIXED_POSITIONS[index].map(|fixed| f64::from(fixed) * SPZ_POSITION_STEP);
            assert_eq!(splat.position, expected, "version {version}");
            assert_eq!(splat.opacity, f64::from(SPZ_ALPHAS[index]) / 255.0);
            for axis in 0..3 {
                let expected = (f64::from(SPZ_SCALES[index * 3 + axis]) / 16.0 - 10.0).exp();
                assert_eq!(splat.linear_scale[axis], expected);
            }
            let turn = if index == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                0.0
            };
            // spz 2 stores a component in steps of 1/127.5
            assert!(
                (splat.rotation_xyzw[0] - turn).abs() < 0.005,
                "version {version}"
            );
            let expected: Vec<f64> = (0..45)
                .map(|value| {
                    let stored = (index * SPZ_DEGREE_4_COEFFICIENTS + value) as f64;
                    (stored - 128.0) / 128.0
                })
                .collect();
            assert_eq!(splat.higher_degree, expected, "version {version}");
        }
        let east_north_up = tiletopia_core::spatial::enu_to_ecef_matrix(
            43.7f64.to_radians(),
            7.4f64.to_radians(),
            0.0,
        );
        for row in 0..3 {
            let [east, north, up] = [0, 4, 8].map(|column| east_north_up[column + row]);
            assert_eq!(tiled.root_transform[row], east);
            assert_eq!(tiled.root_transform[4 + row], up);
            assert_eq!(tiled.root_transform[8 + row], -north);
        }
    }
}

#[test]
fn an_spz_coordinate_system_turns_the_tileset_or_is_refused_when_left_handed() {
    const Z_UP: u32 = 12;
    const LEFT_HANDED_UNITY: u32 = 8;
    let dir = tempfile::tempdir().unwrap();
    for version in [3, 4] {
        let z_up = dir.path().join(format!("z_up{version}.spz"));
        write_spz(&z_up, version, 2, &coordinate_system_record(Z_UP));
        let expected = tiletopia_core::spatial::enu_to_ecef_matrix(
            43.7f64.to_radians(),
            7.4f64.to_radians(),
            0.0,
        );
        assert_eq!(tile_one_leaf(&z_up).root_transform, expected);

        let mirrored = dir.path().join(format!("mirrored{version}.spz"));
        write_spz(
            &mirrored,
            version,
            2,
            &coordinate_system_record(LEFT_HANDED_UNITY),
        );
        let error = tile_error(&mirrored);
        assert!(error.contains("RUF is left handed"), "{error}");
    }
}

struct GeoreferenceRecord {
    crs: &'static str,
    origin: [f64; 3],
    rotation_xyzw: [f64; 4],
    scale: f64,
}

impl GeoreferenceRecord {
    fn bytes(&self) -> Vec<u8> {
        const GEOREFERENCE_EXTENSION: u32 = 0x4e53_0001;
        let mut payload = vec![1, 0];
        payload.extend((self.crs.len() as u16).to_le_bytes());
        let numbers = self.origin.iter().chain(&self.rotation_xyzw);
        for number in numbers.chain([&self.scale, &f64::NAN]) {
            payload.extend(number.to_le_bytes());
        }
        payload.extend(self.crs.as_bytes());
        let mut record = GEOREFERENCE_EXTENSION.to_le_bytes().to_vec();
        record.extend((payload.len() as u32).to_le_bytes());
        record.extend(payload);
        record
    }
}

const QUARTER_TURN_ABOUT_Z: GeoreferenceRecord = GeoreferenceRecord {
    crs: "EPSG:4978",
    origin: [4_194_304.5, -555_555.25, 4_713_930.125],
    rotation_xyzw: [
        0.0,
        0.0,
        std::f64::consts::FRAC_1_SQRT_2,
        std::f64::consts::FRAC_1_SQRT_2,
    ],
    scale: 2.5,
};

fn tile_without_position(capture: &Path) -> Result<Vec<f64>, String> {
    let output = capture.with_extension("out");
    splat_reader::tile(
        capture,
        None,
        MAXIMUM_SPLATS,
        &output,
        &TilingProgress::unreported(),
    )
    .map_err(|error| error.to_string())?;
    let tileset: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output.join("tileset.json")).unwrap()).unwrap();
    Ok(serde_json::from_value(tileset["root"]["transform"].clone()).unwrap())
}

#[test]
fn an_spz_georeference_places_turns_and_scales_a_capture_sent_without_a_position() {
    const Z_UP: u32 = 12;
    let dir = tempfile::tempdir().unwrap();
    let record = QUARTER_TURN_ABOUT_Z.bytes();
    let [x, y, z] = QUARTER_TURN_ABOUT_Z.origin;
    for version in [3, 4] {
        let capture = dir.path().join(format!("placed{version}.spz"));
        write_spz(&capture, version, 2, &record);
        assert!(splat_reader::may_have_georeference(&capture).unwrap());
        // the capture's x points along earth-centred y, its y along minus x and its z along z
        let expected = [
            0.0, 2.5, 0.0, 0.0, -2.5, 0.0, 0.0, 0.0, 0.0, 0.0, 2.5, 0.0, x, y, z, 1.0,
        ];
        let transform = tile_without_position(&capture).unwrap();
        for (found, expected) in transform.iter().zip(expected) {
            assert!((found - expected).abs() < 1e-9, "{transform:?}");
        }

        // a record about right, up and back places the same splats stored with another axis order
        let z_up = dir.path().join(format!("z_up{version}.spz"));
        let records = [coordinate_system_record(Z_UP), record.clone()].concat();
        write_spz(&z_up, version, 2, &records);
        let expected = [
            0.0, 2.5, 0.0, 0.0, 0.0, 0.0, -2.5, 0.0, -2.5, 0.0, 0.0, 0.0, x, y, z, 1.0,
        ];
        let transform = tile_without_position(&z_up).unwrap();
        for (found, expected) in transform.iter().zip(expected) {
            assert!((found - expected).abs() < 1e-9, "{transform:?}");
        }

        // a position sent with the upload wins
        let root = tile_one_leaf(&capture).root_transform;
        let nice = NICE.east_north_up_to_ecef();
        assert_eq!(root[12..15], nice[12..15]);
    }
}

#[test]
fn a_georeference_that_cannot_place_a_capture_is_refused_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let capture = dir.path().join("capture.spz");
    write_spz(&capture, 4, 2, &[]);
    assert!(!splat_reader::may_have_georeference(&capture).unwrap());
    let error = tile_without_position(&capture).unwrap_err();
    assert!(error.contains("no georeference"), "{error}");

    let whole = QUARTER_TURN_ABOUT_Z.bytes();
    let mut newer_version = whole.clone();
    newer_version[8] = 2;
    let mut own_crs = whole.clone();
    own_crs[9] = 2;
    let mut long_crs = whole.clone();
    long_crs[10] = 200;
    let mut cut_off = whole[..60].to_vec();
    cut_off[4..8].copy_from_slice(&52u32.to_le_bytes());
    let changed = |change: fn(&mut GeoreferenceRecord)| {
        let mut record = QUARTER_TURN_ABOUT_Z;
        change(&mut record);
        record.bytes()
    };
    for (record, reason) in [
        (newer_version, "version 2"),
        (own_crs, "a CRS of its own"),
        (long_crs, "names no CRS"),
        (cut_off, "52 bytes"),
        (changed(|record| record.scale = 0.0), "no similarity"),
        (
            changed(|record| record.origin[1] = f64::NAN),
            "no similarity",
        ),
        (
            changed(|record| record.rotation_xyzw[0] = 0.5),
            "no similarity",
        ),
        (
            changed(|record| record.crs = "EPSG:32632"),
            "not geocentric",
        ),
        (
            changed(|record| record.crs = "IAU_2015:30100"),
            "no EPSG code",
        ),
    ] {
        write_spz(&capture, 4, 2, &record);
        let error = tile_without_position(&capture).unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn an_spz_that_names_more_splats_than_it_holds_or_a_job_takes_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let capture = dir.path().join("capture.spz");
    for version in [3, 4] {
        write_spz(&capture, version, 3, &[]);
        let error = tile_error(&capture);
        assert!(error.contains("bytes"), "{error}");
        assert!(!capture.with_extension("out").join("splat_work").exists());

        write_spz(&capture, version, u32::MAX, &[]);
        let error = tile_error(&capture);
        assert!(error.contains("4294967295 splats"), "{error}");
    }

    write_spz(&capture, 4, 2, &[]);
    let mut cut_off = std::fs::read(&capture).unwrap();
    cut_off.truncate(cut_off.len() - 20);
    std::fs::write(&capture, cut_off).unwrap();
    tile_error(&capture);
}

#[test]
fn a_compressed_ply_is_read_through_its_chunk_bounds() {
    const SPLATS: usize = 300;
    let mut bytes = String::from(
        "ply\nformat binary_little_endian 1.0\ncomment Generated by SuperSplat 2.5.0\nelement chunk 2\n",
    );
    for bound in ["min", "max"] {
        for name in [
            "x", "y", "z", "scale_x", "scale_y", "scale_z", "r", "g", "b",
        ] {
            bytes += &format!("property float {bound}_{name}\n");
        }
    }
    bytes += &format!("element vertex {SPLATS}\n");
    for name in ["position", "rotation", "scale", "color"] {
        bytes += &format!("property uint packed_{name}\n");
    }
    bytes += &format!("element sh {SPLATS}\n");
    for property in 0..9 {
        bytes += &format!("property uchar f_rest_{property}\n");
    }
    bytes += "end_header\n";
    let mut bytes = bytes.into_bytes();
    for chunk in 0..2 {
        let start = 1000.0 * chunk as f32;
        let min = [start, -10.0, 0.0, -8.0, -8.0, -8.0, 0.0, 0.0, 0.0];
        let max = [start + 2047.0, 10.0, 20.47, 0.0, 0.0, 0.0, 0.5, 1.0, 1.0];
        bytes.extend(
            min.iter()
                .chain(&max)
                .flat_map(|bound: &f32| bound.to_le_bytes()),
        );
    }
    for splat in 0..SPLATS as u32 {
        let position = (splat % 256 * 2) << 21 | 1023 << 11 | 100;
        let largest_is_the_scalar = 0;
        let quarter_turn_about_x = largest_is_the_scalar << 30 | 1023 << 20 | 512 << 10 | 512;
        let scale = 2047 << 21;
        let color = 0xff00_ff33u32;
        for packed in [position, quarter_turn_about_x, scale, color] {
            bytes.extend(packed.to_le_bytes());
        }
    }
    for _ in 0..SPLATS {
        bytes.extend([0, 255, 128, 100, 101, 102, 103, 104, 105]);
    }
    let dir = tempfile::tempdir().unwrap();
    let capture = dir.path().join("capture.compressed.ply");
    std::fs::write(&capture, &bytes).unwrap();
    assert!(splat_reader::is_splat_capture(&capture).unwrap());

    let splats = tile_one_leaf(&capture).splats;

    assert_eq!(splats.len(), SPLATS);
    let last = &splats[SPLATS - 1];
    let last_east = 1000.0 + 43.0 * 2.0;
    assert!(
        splats
            .iter()
            .any(|splat| (splat.position[0] - last_east).abs() < 1e-3)
    );
    assert!((last.position[1] - 10.0).abs() < 1e-3);
    assert!((last.position[2] - 1.0).abs() < 1e-3);
    assert_eq!(last.linear_scale[0], 1.0);
    assert!((last.linear_scale[1] - (-8f64).exp()).abs() < 1e-9);
    let half = std::f64::consts::FRAC_1_SQRT_2;
    assert!((last.rotation_xyzw[0] - half).abs() < 2e-3);
    assert!((last.rotation_xyzw[3] - half).abs() < 2e-3);
    assert!((last.color[0] - 0.5).abs() < COLOR_TOLERANCE);
    assert!(last.color[1].abs() < COLOR_TOLERANCE);
    assert!((last.color[2] - 1.0).abs() < COLOR_TOLERANCE);
    assert_eq!(last.opacity, 0.2);
    // f_rest is channel major, so the second coefficient's red is the second byte
    assert_eq!(last.higher_degree[0], -1.0);
    assert_eq!(last.higher_degree[3], 127.0 / 128.0);
    assert!((last.higher_degree[6] - 0.5 / 256.0 * 8.0).abs() < HIGHER_DEGREE_TOLERANCE);

    bytes.truncate(bytes.len() - 1);
    std::fs::write(&capture, &bytes).unwrap();
    let error = tile_error(&capture);
    assert!(error.contains("the file ends at splat 299"), "{error}");
}

#[test]
fn an_ordinary_ply_is_no_splat_capture() {
    let dir = tempfile::tempdir().unwrap();
    let ply = dir.path().join("scan.ply");
    write_binary_ply(&ply, &["x", "y", "z", "nx", "ny", "nz"], &[vec![1.0; 6]]);
    assert!(!splat_reader::is_splat_capture(&ply).unwrap());
}

#[test]
fn a_splat_ply_missing_a_property_fails_naming_it() {
    let dir = tempfile::tempdir().unwrap();
    let ply = dir.path().join("capture.ply");
    let properties: Vec<&str> = PLY_PROPERTIES
        .into_iter()
        .filter(|name| *name != "rot_2")
        .collect();
    write_binary_ply(&ply, &properties, &[vec![0.5; properties.len()]]);

    assert!(splat_reader::is_splat_capture(&ply).unwrap());
    let error = tile_error(&ply);
    assert!(error.contains("rot_2"), "{error}");
}
