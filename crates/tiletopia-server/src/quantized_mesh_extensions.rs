use axum::http::{HeaderMap, header};
use serde::Deserialize;
use tiletopia_terrain::global_dem::TerrainTileCoord;

pub(crate) const VERTEX_NORMALS: &str = "octvertexnormals";
pub(crate) const WATER_MASK: &str = "watermask";

// extension ids of the quantized-mesh-1.0 format
const VERTEX_NORMALS_ID: u8 = 1;
const WATER_MASK_ID: u8 = 2;

const HEADER_BYTES: usize = 88;
const EXTENSION_HEADER_BYTES: usize = 5;

#[derive(Deserialize)]
pub(crate) struct ExtensionQuery {
    extensions: Option<String>,
}

pub(crate) struct RequestedExtensions {
    vertex_normals: bool,
    water_mask: bool,
}

impl RequestedExtensions {
    // cesium lists them in the query for an ion asset and in the Accept header for any other url
    pub(crate) fn new(headers: &HeaderMap, query: &ExtensionQuery) -> Self {
        let accepted = headers
            .get_all(header::ACCEPT)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split([',', ';']))
            .filter_map(|parameter| parameter.trim().strip_prefix("extensions="));
        let names: Vec<&str> = accepted
            .chain(query.extensions.as_deref())
            .flat_map(|list| list.split('-'))
            .collect();
        RequestedExtensions {
            vertex_normals: names.contains(&VERTEX_NORMALS),
            water_mask: names.contains(&WATER_MASK),
        }
    }

    pub(crate) fn drop_others(&self, tile: Vec<u8>) -> Vec<u8> {
        let Some(extensions) = extension_ranges(&tile) else {
            return tile;
        };
        let is_dropped = |id: u8| {
            (id == VERTEX_NORMALS_ID && !self.vertex_normals)
                || (id == WATER_MASK_ID && !self.water_mask)
        };
        if !extensions.iter().any(|(id, _)| is_dropped(*id)) {
            return tile;
        }
        let mesh_end = extensions[0].1.start;
        let mut kept = tile[..mesh_end].to_vec();
        for (id, range) in extensions {
            if !is_dropped(id) {
                kept.extend_from_slice(&tile[range]);
            }
        }
        kept
    }
}

fn u32_at(bytes: &[u8], at: usize) -> Option<usize> {
    let word = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes(word.try_into().ok()?) as usize)
}

// prebuilt bundles come from other tilers, so every length read from a tile is checked
fn extension_ranges(tile: &[u8]) -> Option<Vec<(u8, std::ops::Range<usize>)>> {
    let vertex_count = u32_at(tile, HEADER_BYTES)?;
    let mut at = (HEADER_BYTES + 4).checked_add(vertex_count.checked_mul(6)?)?;
    let mut index_bytes = 2;
    // indices are four bytes wide and aligned to four past 65536 vertices
    if vertex_count > 65536 {
        index_bytes = 4;
        at = at.next_multiple_of(4);
    }
    let triangle_count = u32_at(tile, at)?;
    at = (at + 4).checked_add(triangle_count.checked_mul(3 * index_bytes)?)?;
    for _edge in 0..4 {
        let edge_vertices = u32_at(tile, at)?;
        at = (at + 4).checked_add(edge_vertices.checked_mul(index_bytes)?)?;
    }

    let mut extensions = Vec::new();
    while at < tile.len() {
        let length = u32_at(tile, at + 1)?;
        let end = (at + EXTENSION_HEADER_BYTES).checked_add(length)?;
        if end > tile.len() {
            return None;
        }
        extensions.push((tile[at], at..end));
        at = end;
    }
    Some(extensions)
}

fn append_extension(tile: &mut Vec<u8>, id: u8, content: &[u8]) {
    tile.push(id);
    tile.extend_from_slice(&(content.len() as u32).to_le_bytes());
    tile.extend_from_slice(content);
}

pub(crate) fn append_vertex_normals(tile: &mut Vec<u8>, normals: &[[f64; 3]]) {
    let encoded: Vec<u8> = normals.iter().copied().flat_map(oct_encoded).collect();
    append_extension(tile, VERTEX_NORMALS_ID, &encoded);
}

fn oct_encoded([x, y, z]: [f64; 3]) -> [u8; 2] {
    let sum = x.abs() + y.abs() + z.abs();
    let (x, y) = (x / sum, y / sum);
    let folded = if z < 0.0 {
        [
            (1.0 - y.abs()) * 1f64.copysign(x),
            (1.0 - x.abs()) * 1f64.copysign(y),
        ]
    } else {
        [x, y]
    };
    folded.map(|part| ((part.clamp(-1.0, 1.0) * 0.5 + 0.5) * 255.0).round() as u8)
}

pub(crate) const WATER_MASK_SIDE: usize = 256;
pub(crate) const LAND: u8 = 0;
pub(crate) const WATER: u8 = 255;

pub(crate) struct WaterMask(Vec<u8>);

impl WaterMask {
    pub(crate) fn sampled(
        coord: &TerrainTileCoord,
        water_fraction_at: impl Fn(f64, f64) -> f64,
    ) -> Self {
        let [west, _, _, north] = coord.bounds();
        let step = water_mask_spacing(coord);
        let mut texels = Vec::with_capacity(WATER_MASK_SIDE * WATER_MASK_SIDE);
        for row in 0..WATER_MASK_SIDE {
            let latitude = north - (row as f64 + 0.5) * step;
            for column in 0..WATER_MASK_SIDE {
                let longitude = west + (column as f64 + 0.5) * step;
                let fraction = water_fraction_at(latitude, longitude);
                texels.push((fraction * f64::from(WATER)).round() as u8);
            }
        }
        Self::from_texels(texels)
    }

    // rows from the north west corner, WATER_MASK_SIDE texels each
    pub(crate) fn from_texels(mut texels: Vec<u8>) -> Self {
        // quantized-mesh has a one byte mask for a tile that is all land or all water
        for uniform in [LAND, WATER] {
            if texels.iter().all(|&texel| texel == uniform) {
                texels.truncate(1);
            }
        }
        WaterMask(texels)
    }

    pub(crate) fn of_encoded_tile(tile: &[u8]) -> Option<Self> {
        let (_, range) = extension_ranges(tile)?
            .into_iter()
            .find(|(id, _)| *id == WATER_MASK_ID)?;
        let texels = &tile[range.start + EXTENSION_HEADER_BYTES..range.end];
        let is_whole = [1, WATER_MASK_SIDE * WATER_MASK_SIDE].contains(&texels.len());
        is_whole.then(|| WaterMask(texels.to_vec()))
    }

    pub(crate) fn texel(&self, row: usize, column: usize) -> u8 {
        match self.0.as_slice() {
            [uniform] => *uniform,
            texels => texels[row * WATER_MASK_SIDE + column],
        }
    }

    pub(crate) fn append_to(&self, tile: &mut Vec<u8>) {
        append_extension(tile, WATER_MASK_ID, &self.0);
    }
}

pub(crate) fn water_mask_spacing(coord: &TerrainTileCoord) -> f64 {
    let [_, south, _, north] = coord.bounds();
    (north - south) / WATER_MASK_SIDE as f64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terrain_api::encode_quantized_mesh;
    use tiletopia_terrain::vertex_normals::terrain_tile_with_normals;

    const COORD: TerrainTileCoord = TerrainTileCoord {
        zoom: 3,
        x: 9,
        y: 5,
    };

    fn requested(accept: &str, query: Option<&str>) -> RequestedExtensions {
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, accept.parse().unwrap());
        RequestedExtensions::new(
            &headers,
            &ExtensionQuery {
                extensions: query.map(str::to_string),
            },
        )
    }

    fn extension_ids(tile: &[u8]) -> Vec<u8> {
        extension_ranges(tile)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    #[test]
    fn a_tile_has_only_the_extensions_the_client_lists() {
        let mesh = terrain_tile_with_normals(&COORD, 5, |latitude, _| latitude);
        let mut tile = encode_quantized_mesh(&mesh, &COORD);
        WaterMask::sampled(&COORD, |_, _| 1.0).append_to(&mut tile);
        append_extension(&mut tile, 4, b"metadata of another tiler");

        // the Accept value and the query of the cesium 1.148 terrain provider
        let cesium_accept = "application/vnd.quantized-mesh;extensions=octvertexnormals-watermask-metadata,application/octet-stream;q=0.9,*/*;q=0.01";
        let all = requested(cesium_accept, None).drop_others(tile.clone());
        assert_eq!(all, tile);
        let ion = requested("*/*", Some("octvertexnormals-watermask")).drop_others(tile.clone());
        assert_eq!(ion, tile);
        let normals = requested(
            "application/vnd.quantized-mesh;extensions=octvertexnormals",
            None,
        )
        .drop_others(tile.clone());
        assert_eq!(extension_ids(&normals), [1, 4]);
        let mask = requested("*/*", Some("watermask")).drop_others(tile.clone());
        assert_eq!(extension_ids(&mask), [2, 4]);
        let none = requested("*/*", None).drop_others(tile);
        assert_eq!(extension_ids(&none), [4]);
    }

    #[test]
    fn a_tile_cut_short_is_left_as_it_is() {
        let mesh = terrain_tile_with_normals(&COORD, 5, |_, _| 0.0);
        let tile = encode_quantized_mesh(&mesh, &COORD);
        let nothing = requested("*/*", None);
        for length in [0, 40, 90, 200, tile.len() - 1] {
            let cut = tile[..length].to_vec();
            assert_eq!(nothing.drop_others(cut.clone()), cut);
        }
        let mut huge = tile;
        huge[88..92].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(nothing.drop_others(huge.clone()), huge);
    }

    #[test]
    fn normals_decode_the_way_cesium_decodes_them() {
        let half = 0.5f64.sqrt();
        for normal in [
            [1.0, 0.0, 0.0],
            [0.0, -1.0, 0.0],
            [0.0, 0.0, 1.0],
            [0.0, 0.0, -1.0],
            [half, 0.0, -half],
            [-0.6, 0.48, -0.64],
        ] {
            let [x, y] = oct_encoded(normal).map(|byte| f64::from(byte) / 255.0 * 2.0 - 1.0);
            let z = 1.0 - x.abs() - y.abs();
            let decoded = if z < 0.0 {
                [
                    (1.0 - y.abs()) * 1f64.copysign(x),
                    (1.0 - x.abs()) * 1f64.copysign(y),
                    z,
                ]
            } else {
                [x, y, z]
            };
            let length = decoded.iter().map(|part| part * part).sum::<f64>().sqrt();
            for axis in 0..3 {
                assert!(
                    (decoded[axis] / length - normal[axis]).abs() < 0.02,
                    "{normal:?} decodes to {decoded:?}"
                );
            }
        }
    }

    #[test]
    fn a_water_mask_starts_at_the_north_west_and_shrinks_when_uniform() {
        let [west, south, _, _] = COORD.bounds();
        let half = 180.0 / 8.0 / 2.0;
        let north_west = WaterMask::sampled(&COORD, |latitude, longitude| {
            f64::from(u8::from(latitude > south + half && longitude < west + half))
        });
        assert_eq!(north_west.0.len(), 256 * 256);
        assert_eq!(north_west.0[0], 255);
        assert_eq!(north_west.0[255], 0);
        assert_eq!(north_west.0[255 * 256], 0);
        assert_eq!(WaterMask::sampled(&COORD, |_, _| 0.0).0, [0]);
        assert_eq!(WaterMask::sampled(&COORD, |_, _| 1.0).0, [255]);
    }
}
