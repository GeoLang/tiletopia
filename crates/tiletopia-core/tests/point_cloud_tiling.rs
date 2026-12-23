use serde_json::Value;
use std::collections::HashSet;
use tiletopia_core::crs::{CrsDef, PointCloudRoute};
use tiletopia_core::point_cloud_tiler::{LocatedPointCloud, PointCloud, tile_point_cloud};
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

struct Section<'a> {
    table: Value,
    binary: &'a [u8],
}

impl Section<'_> {
    fn at<const BYTES: usize>(&self, name: &str, index: usize) -> [u8; BYTES] {
        let start = self.table[name]["byteOffset"].as_u64().unwrap() as usize + index * BYTES;
        self.binary[start..start + BYTES].try_into().unwrap()
    }
}

fn sections(tile: &[u8]) -> [Section<'_>; 2] {
    let number = |at: usize| u32::from_le_bytes(tile[at..at + 4].try_into().unwrap()) as usize;
    assert_eq!(&tile[..4], b"pnts");
    assert_eq!(number(8), tile.len());
    let mut start = 28;
    [12, 20].map(|lengths| {
        let binary_start = start + number(lengths);
        let end = binary_start + number(lengths + 4);
        assert_eq!((binary_start % 8, end % 8), (0, 0));
        let table = serde_json::from_slice(&tile[start..binary_start]).unwrap();
        start = end;
        Section {
            table,
            binary: &tile[binary_start..end],
        }
    })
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
    }
}

fn write(cloud: PointCloud) -> (tempfile::TempDir, Tileset) {
    let dir = tempfile::tempdir().unwrap();
    let tiles_written = tile_point_cloud(
        in_earth_coordinates(cloud),
        dir.path(),
        &TilingProgress::unreported(),
    )
    .unwrap();
    let text = std::fs::read_to_string(dir.path().join("tileset.json")).unwrap();
    let tileset: Tileset = serde_json::from_str(&text).unwrap();
    assert_eq!(with_descendants(&tileset.root).len(), tiles_written);
    (dir, tileset)
}

fn read_content(dir: &tempfile::TempDir, tile: &Tile) -> Vec<u8> {
    std::fs::read(dir.path().join(&tile.content.as_ref().unwrap().uri)).unwrap()
}

#[test]
fn every_point_is_in_one_tile_at_its_place_with_its_attributes() {
    const POINTS: usize = 160_000;
    let (dir, tileset) = write(numbered_cloud(POINTS, hill));
    assert!(!tileset.root.children.is_empty());

    let mut seen = HashSet::new();
    for tile in with_descendants(&tileset.root) {
        let BoundingVolume::Box { r#box } = tile.bounding_volume else {
            panic!("point tiles have boxes");
        };
        let content = read_content(&dir, tile);
        let [features, attributes] = sections(&content);
        let count = features.table["POINTS_LENGTH"].as_u64().unwrap() as usize;
        assert!(
            count > 0 && count <= MOST_POINTS_IN_A_TILE,
            "{count} points"
        );
        let center: [f64; 3] =
            serde_json::from_value(features.table["RTC_CENTER"].clone()).unwrap();
        for index in 0..count {
            let [red, green, blue] = features.at("RGB", index);
            let number = u32::from_le_bytes([red, green, blue, 0]) as usize;
            assert!(seen.insert(number), "point {number} is in two tiles");

            let (_, classification, intensity) = numbered_attributes(number);
            assert_eq!(attributes.at("Classification", index), [classification]);
            assert_eq!(attributes.at("Intensity", index), intensity.to_le_bytes());

            let bytes: [u8; 12] = features.at("POSITION", index);
            let expected = hill(number);
            for axis in 0..3 {
                let offset = f32::from_le_bytes(bytes[axis * 4..axis * 4 + 4].try_into().unwrap());
                let position = center[axis] + f64::from(offset);
                assert!(
                    (position - expected[axis]).abs() < 1e-4,
                    "point {number} moved"
                );
                let half_width = r#box[3 + axis * 4];
                assert!((position - r#box[axis]).abs() < half_width + 1e-4);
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
    let (dir, tileset) = write(cloud);
    let content = read_content(&dir, &tileset.root);
    let [features, attributes] = sections(&content);
    assert!(features.table.get("RGB").is_none());
    assert_eq!(attributes.at("Classification", 9), [2]);
}

#[test]
fn points_at_one_place_are_all_written() {
    const POINTS: usize = 50_000;
    let (dir, tileset) = write(numbered_cloud(POINTS, |_| EARTH_POSITION));
    let written: u64 = with_descendants(&tileset.root)
        .into_iter()
        .map(|tile| {
            let content = read_content(&dir, tile);
            sections(&content)[0].table["POINTS_LENGTH"]
                .as_u64()
                .unwrap()
        })
        .sum();
    assert_eq!(written, POINTS as u64);
}

#[test]
fn a_cloud_with_no_points_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert!(
        tile_point_cloud(
            in_earth_coordinates(PointCloud::default()),
            dir.path(),
            &TilingProgress::unreported(),
        )
        .is_err()
    );
}
