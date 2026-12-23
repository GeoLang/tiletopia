use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const SPLAT_ROW: [(&str, f32); 14] = [
    ("x", 1.0),
    ("y", 2.0),
    ("z", 3.0),
    ("f_dc_0", 0.1),
    ("f_dc_1", 0.2),
    ("f_dc_2", 0.3),
    ("opacity", 1.0),
    ("scale_0", -3.0),
    ("scale_1", -3.0),
    ("scale_2", -3.0),
    ("rot_0", 1.0),
    ("rot_1", 0.0),
    ("rot_2", 0.0),
    ("rot_3", 0.0),
];

fn directory(name: &str) -> PathBuf {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    if directory.exists() {
        std::fs::remove_dir_all(&directory).unwrap();
    }
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn write_binary_ply(path: &Path, vertex: &[(&str, f32)]) {
    let properties: String = vertex
        .iter()
        .map(|(name, _)| format!("property float {name}\n"))
        .collect();
    let mut bytes =
        format!("ply\nformat binary_little_endian 1.0\nelement vertex 1\n{properties}end_header\n")
            .into_bytes();
    for (_, value) in vertex {
        bytes.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

fn tile(input: &Path, output: &Path, placement: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tiletopia"))
        .arg("tile")
        .arg("--input")
        .arg(input)
        .arg("--output")
        .arg(output)
        .args(placement)
        .output()
        .unwrap()
}

#[test]
fn a_splat_ply_is_tiled_as_splats_at_its_longitude_and_latitude() {
    let directory = directory("placed_splats");
    let input = directory.join("capture.ply");
    write_binary_ply(&input, &SPLAT_ROW);
    let output = directory.join("tiles");

    let run = tile(
        &input,
        &output,
        &["--longitude", "-7.4", "--latitude", "43.7"],
    );

    assert!(run.status.success(), "{run:?}");
    assert!(output.join("tiles/root.glb").exists());
    assert!(!output.join("tiles/root.pnts").exists());
    let tileset: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output.join("tileset.json")).unwrap()).unwrap();
    let transform: Vec<f64> = serde_json::from_value(tileset["root"]["transform"].clone()).unwrap();
    let expected = tiletopia_core::spatial::enu_to_ecef_matrix(
        43.7f64.to_radians(),
        (-7.4f64).to_radians(),
        0.0,
    );
    assert_eq!(transform, expected.to_vec());
}

#[test]
fn a_splat_ply_without_a_longitude_and_latitude_is_refused_naming_them() {
    let directory = directory("unplaced_splats");
    let input = directory.join("capture.ply");
    write_binary_ply(&input, &SPLAT_ROW);
    let output = directory.join("tiles");

    let run = tile(&input, &output, &["--crs", "EPSG:4978"]);

    assert!(!run.status.success());
    let message = String::from_utf8(run.stderr).unwrap();
    assert!(message.contains("--longitude and --latitude"), "{message}");
    assert!(!output.exists());
}

#[test]
fn a_longitude_and_latitude_for_a_point_cloud_are_refused() {
    let directory = directory("placed_point_cloud");
    let input = directory.join("scan.ply");
    write_binary_ply(&input, &SPLAT_ROW[..3]);

    let run = tile(
        &input,
        &directory.join("tiles"),
        &["--longitude", "7.4", "--latitude", "43.7"],
    );

    assert!(!run.status.success());
    let message = String::from_utf8(run.stderr).unwrap();
    assert!(message.contains("--crs places a point cloud"), "{message}");
}
