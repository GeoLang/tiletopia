use serde_json::Value;
use std::collections::HashSet;
use tiletopia_core::crs::{CrsDef, PointCloudRoute};
use tiletopia_core::point_cloud_tiler::{
    LocatedPointCloud, PointCloud, PointCompression, tile_point_cloud,
};
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_core::{BoundingVolume, Tile, Tileset};

const EARTH_POSITION: [f64; 3] = [4_009_269.671, 260_673.222, 4_937_078.674];
const MOST_POINTS_IN_A_TILE: usize = 20_000;

fn numbered_attributes(number: usize) -> ([u8; 3], u8, u16) {
    let [low, middle, high, _] = (number as u32).to_le_bytes();
    ([low, middle, high], low ^ 0x5a, number as u16 ^ 0x1234)
}

fn numbered_cloud(count: usize, position: impl Fn(usize) -> [f64; 3]) -> PointCloud {
    let mut cloud = PointCloud::default();
    for number in 0..count {
        let (color, classification, intensity) = numbered_attributes(number);
        cloud.push(position(number), color, classification, intensity);
    }
    cloud
}

fn hill(number: usize) -> [f64; 3] {
    let east = (number % 400) as f64 * 0.5;
    let north = (number / 400) as f64 * 0.5;
    let up = 20.0 * (east / 40.0).sin() * (north / 30.0).cos();
    [
        EARTH_POSITION[0] + east,
        EARTH_POSITION[1] + north,
        EARTH_POSITION[2] + up,
    ]
}

fn decoded_views(document: &Value, bin: &[u8]) -> Vec<u8> {
    fn decode<const WORDS: usize>(encoded: &[u8], count: usize, filter: &str) -> Vec<u8>
    where
        [u32; WORDS]: Default,
    {
        let mut values: Vec<[u32; WORDS]> = meshopt::decode_vertex_buffer(encoded, count).unwrap();
        if filter == "EXPONENTIAL" {
            meshopt::decode_filter_exp(&mut values);
        }
        values
            .iter()
            .flatten()
            .flat_map(|word| word.to_le_bytes())
            .collect()
    }

    let mut decoded = Vec::new();
    for view in document["bufferViews"].as_array().unwrap() {
        let extension = &view["extensions"]["EXT_meshopt_compression"];
        if extension.is_null() {
            return bin.to_vec();
        }
        let number = |name: &str| extension[name].as_u64().unwrap() as usize;
        let encoded = &bin[number("byteOffset")..number("byteOffset") + number("byteLength")];
        let filter = extension["filter"].as_str().unwrap();
        assert_eq!(view["byteOffset"].as_u64().unwrap() as usize, decoded.len());
        decoded.extend(match number("byteStride") {
            4 => decode::<1>(encoded, number("count"), filter),
            8 => decode::<2>(encoded, number("count"), filter),
            12 => decode::<3>(encoded, number("count"), filter),
            other => panic!("a view has stride {other}"),
        });
    }
    decoded
}

struct PointTile {
    document: Value,
    bin: Vec<u8>,
}

impl PointTile {
    fn read(dir: &tempfile::TempDir, tile: &Tile) -> PointTile {
        let path = dir.path().join(&tile.content.as_ref().unwrap().uri);
        let bytes = std::fs::read(path).unwrap();
        let glb = gltf::Glb::from_slice(&bytes).unwrap();
        let document: Value = serde_json::from_slice(&glb.json).unwrap();
        let bin = decoded_views(&document, &glb.bin.unwrap());
        PointTile { document, bin }
    }

    fn attributes(&self) -> &Value {
        &self.document["meshes"][0]["primitives"][0]["attributes"]
    }

    fn at<const BYTES: usize>(&self, attribute: &str, index: usize) -> [u8; BYTES] {
        let accessor =
            &self.document["accessors"][self.attributes()[attribute].as_u64().unwrap() as usize];
        let view = &self.document["bufferViews"][accessor["bufferView"].as_u64().unwrap() as usize];
        let stride = view["byteStride"].as_u64().unwrap() as usize;
        assert_eq!(stride % 4, 0);
        let start = view["byteOffset"].as_u64().unwrap() as usize + index * stride;
        self.bin[start..start + BYTES].try_into().unwrap()
    }

    fn property(&self, name: &str, index: usize) -> f32 {
        let metadata = &self.document["extensions"]["EXT_structural_metadata"];
        assert_eq!(
            metadata["schema"]["classes"]["point"]["properties"][name]["componentType"],
            "FLOAT32"
        );
        let attribute = &metadata["propertyAttributes"][0]["properties"][name]["attribute"];
        f32::from_le_bytes(self.at(attribute.as_str().unwrap(), index))
    }

    fn color(&self, index: usize) -> [u8; 3] {
        let bytes: [u8; 6] = self.at("COLOR_0", index);
        std::array::from_fn(|channel| {
            let linear = f64::from(u16::from_le_bytes([
                bytes[channel * 2],
                bytes[channel * 2 + 1],
            ])) / 65535.0;
            let encoded = if linear <= 0.003_130_8 {
                linear * 12.92
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            };
            (encoded * 255.0).round() as u8
        })
    }

    fn earth_position(&self, index: usize) -> [f64; 3] {
        let bytes: [u8; 12] = self.at("POSITION", index);
        let [x, y, z] = std::array::from_fn(|axis| {
            f64::from(f32::from_le_bytes(
                bytes[axis * 4..axis * 4 + 4].try_into().unwrap(),
            ))
        });
        let matrix: [f64; 16] =
            serde_json::from_value(self.document["nodes"][0]["matrix"].clone()).unwrap();
        let [east, up, south] = std::array::from_fn(|row| {
            matrix[row] * x + matrix[4 + row] * y + matrix[8 + row] * z + matrix[12 + row]
        });
        // 3d tiles turns y up gltf content to z up
        [east, -south, up]
    }

    fn count(&self) -> usize {
        let accessor = self.attributes()["POSITION"].as_u64().unwrap() as usize;
        self.document["accessors"][accessor]["count"]
            .as_u64()
            .unwrap() as usize
    }
}

fn with_descendants(tile: &Tile) -> Vec<&Tile> {
    let below = tile.children.iter().flat_map(with_descendants);
    std::iter::once(tile).chain(below).collect()
}

fn in_earth_coordinates(cloud: PointCloud) -> LocatedPointCloud {
    let geocentric = CrsDef::Epsg(4978);
    LocatedPointCloud {
        cloud,
        to_earth: PointCloudRoute::new(geocentric.clone(), geocentric).unwrap(),
        source_points: Vec::new(),
    }
}

fn write(cloud: PointCloud, compression: PointCompression) -> (tempfile::TempDir, Tileset) {
    let dir = tempfile::tempdir().unwrap();
    let tiles_written = tile_point_cloud(
        in_earth_coordinates(cloud),
        dir.path(),
        compression,
        &TilingProgress::unreported(),
    )
    .unwrap();
    let text = std::fs::read_to_string(dir.path().join("tileset.json")).unwrap();
    let tileset: Tileset = serde_json::from_str(&text).unwrap();
    assert_eq!(with_descendants(&tileset.root).len(), tiles_written);
    (dir, tileset)
}

#[test]
fn every_point_is_in_one_tile_at_its_place_with_its_attributes() {
    assert_every_point_is_in_one_tile(PointCompression::None, 1e-4);
    assert_every_point_is_in_one_tile(PointCompression::Meshopt, 2e-4);
}

fn assert_every_point_is_in_one_tile(compression: PointCompression, farthest_moved: f64) {
    const POINTS: usize = 160_000;
    let (dir, tileset) = write(numbered_cloud(POINTS, hill), compression);
    assert!(!tileset.root.children.is_empty());

    let mut seen = HashSet::new();
    for tile in with_descendants(&tileset.root) {
        let BoundingVolume::Box { r#box } = tile.bounding_volume else {
            panic!("point tiles have boxes");
        };
        assert!(tile.geometric_error > 0.0);
        let content = PointTile::read(&dir, tile);
        let count = content.count();
        assert!(
            count > 0 && count <= MOST_POINTS_IN_A_TILE,
            "{count} points"
        );
        for index in 0..count {
            let [red, green, blue] = content.color(index);
            let number = u32::from_le_bytes([red, green, blue, 0]) as usize;
            assert!(seen.insert(number), "point {number} is in two tiles");

            let (_, classification, intensity) = numbered_attributes(number);
            assert_eq!(
                content.property("Classification", index),
                f32::from(classification)
            );
            assert_eq!(content.property("Intensity", index), f32::from(intensity));

            let earth_position = content.earth_position(index);
            let expected = hill(number);
            for axis in 0..3 {
                let position = earth_position[axis];
                assert!(
                    (position - expected[axis]).abs() < farthest_moved,
                    "point {number} moved"
                );
                let half_width = r#box[3 + axis * 4];
                assert!((position - r#box[axis]).abs() < half_width + farthest_moved);
            }
        }
    }
    assert_eq!(seen.len(), POINTS);
}

#[test]
fn a_cloud_with_only_black_points_has_no_colors_in_its_tiles() {
    let mut cloud = PointCloud::default();
    for number in 0..10 {
        cloud.push(hill(number), [0; 3], 2, 700);
    }
    let (dir, tileset) = write(cloud, PointCompression::None);
    let content = PointTile::read(&dir, &tileset.root);
    assert!(content.attributes().get("COLOR_0").is_none());
    assert_eq!(content.property("Classification", 9), 2.0);
}

#[test]
fn meshopt_tiles_take_under_half_the_bytes() {
    let bytes = |compression| -> u64 {
        let (dir, tileset) = write(numbered_cloud(160_000, hill), compression);
        with_descendants(&tileset.root)
            .into_iter()
            .map(|tile| dir.path().join(&tile.content.as_ref().unwrap().uri))
            .map(|path| std::fs::metadata(path).unwrap().len())
            .sum()
    };
    assert!(bytes(PointCompression::Meshopt) * 2 < bytes(PointCompression::None));
}

#[test]
fn points_of_a_tile_wider_than_the_finest_steps_reach_stay_in_place() {
    let far_east = |number: usize| {
        [
            EARTH_POSITION[0] + number as f64 * 1_000.0,
            EARTH_POSITION[1],
            EARTH_POSITION[2],
        ]
    };
    let (dir, tileset) = write(numbered_cloud(10, far_east), PointCompression::Meshopt);
    let content = PointTile::read(&dir, &tileset.root);
    for index in 0..10 {
        let [red, green, blue] = content.color(index);
        let number = u32::from_le_bytes([red, green, blue, 0]) as usize;
        assert!((content.earth_position(index)[0] - far_east(number)[0]).abs() < 1e-3);
    }
}

#[test]
fn points_at_one_place_are_all_written() {
    const POINTS: usize = 50_000;
    let (dir, tileset) = write(
        numbered_cloud(POINTS, |_| EARTH_POSITION),
        PointCompression::Meshopt,
    );
    let written: usize = with_descendants(&tileset.root)
        .into_iter()
        .map(|tile| PointTile::read(&dir, tile).count())
        .sum();
    assert_eq!(written, POINTS);
}

#[test]
fn a_cloud_with_no_points_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        tile_point_cloud(
            in_earth_coordinates(PointCloud::default()),
            dir.path(),
            PointCompression::None,
            &TilingProgress::unreported(),
        )
        .is_err()
    );
}
