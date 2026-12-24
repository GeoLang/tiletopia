use opendwg::object::{EntityCommon, Line};
use std::path::Path;
use std::process::{Command, Output};

fn write_unitless_wall(path: &Path) {
    let mut drawing = opendwg::Drawing::new();
    drawing.header.insunits = 0;
    let mut wall = Line::new([0.0; 3], [1000.0, 0.0, 0.0]);
    wall.thickness = 2500.0;
    let (layer, model_space) = (drawing.header.clayer, drawing.model_space());
    drawing
        .add_entity(model_space, EntityCommon::new(layer), wall.into())
        .unwrap();
    std::fs::write(path, drawing.to_bytes().unwrap()).unwrap();
}

fn tile(input: &Path, output: &Path, options: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tiletopia"))
        .arg("tile")
        .arg("--input")
        .arg(input)
        .arg("--output")
        .arg(output)
        .args(options)
        .output()
        .unwrap()
}

#[test]
fn a_dwg_is_tiled_at_its_place_in_the_unit_named_for_it() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("drawing");
    std::fs::create_dir_all(&directory).unwrap();
    let input = directory.join("wall.dwg");
    write_unitless_wall(&input);
    let output = directory.join("tiles");
    let place = ["--longitude", "7.4", "--latitude", "43.7"];

    let unitless = tile(&input, &output, &place);
    assert!(!unitless.status.success());
    let error = String::from_utf8_lossy(&unitless.stderr);
    assert!(error.contains("$INSUNITS"), "{error}");
    let unplaced = tile(&input, &output, &["--units", "millimetres"]);
    assert!(!unplaced.status.success());

    let run = tile(
        &input,
        &output,
        &[&place[..], &["--units", "millimetres"]].concat(),
    );
    assert!(run.status.success(), "{run:?}");
    let tileset: serde_json::Value =
        serde_json::from_slice(&std::fs::read(output.join("tileset.json")).unwrap()).unwrap();
    assert!(tileset["root"]["transform"].is_array());
    // the wall is 1 metre long and 2.5 metres high
    let half_axes = &tileset["root"]["boundingVolume"]["box"];
    assert!((half_axes[3].as_f64().unwrap() - 0.5).abs() < 1e-6);
    assert!((half_axes[11].as_f64().unwrap() - 1.25).abs() < 1e-6);
}

fn tiles_contain(output: &Path, extension_name: &str) -> bool {
    let mut directories = vec![output.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                directories.push(path);
            } else if std::fs::read(&path)
                .unwrap()
                .windows(extension_name.len())
                .any(|window| window == extension_name.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn a_drawing_is_compressed_as_named() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("compressed_drawing");
    std::fs::create_dir_all(&directory).unwrap();
    let input = directory.join("wall.dwg");
    write_unitless_wall(&input);

    for (compression, has_draco) in [("draco", true), ("none", false)] {
        let output = directory.join(compression);
        let run = tile(
            &input,
            &output,
            &[
                "--longitude",
                "7.4",
                "--latitude",
                "43.7",
                "--units",
                "millimetres",
                "--mesh-compression",
                compression,
            ],
        );
        assert!(run.status.success(), "{run:?}");
        assert_eq!(
            tiles_contain(&output, "KHR_draco_mesh_compression"),
            has_draco,
            "{compression}"
        );
    }
}

#[test]
fn units_are_refused_for_a_folder_of_meshes() {
    let directory = Path::new(env!("CARGO_TARGET_TMPDIR")).join("folder_with_units");
    std::fs::create_dir_all(&directory).unwrap();

    let run = tile(
        &directory,
        &directory.join("tiles"),
        &["--units", "millimetres"],
    );

    assert!(!run.status.success());
    let error = String::from_utf8_lossy(&run.stderr);
    assert!(error.contains("--units"), "{error}");
}
