use std::path::Path;
use std::sync::Arc;

use futures::executor::block_on;
use geoplumb::caps::ValueKind;
use geoplumb::elements::projected_envelope;
use geoplumb::window::{Bbox, WindowReq};
use geoplumb::{Crs, Source};
use rayon::prelude::*;
use tiletopia_core::colorize::{OrthoImage, colorize_from_ortho};
use tiletopia_core::crs::{Coord3D, CrsDef, Route, Transformer};
use tiletopia_ingest::crs_detect::parse_crs_definition;

use crate::imagery;

const MOST_PIXELS: f64 = 64_000_000.0;
const BYTES_PER_PIXEL: u64 = 3;
const PIXELS_A_READ_SIDE: usize = 1024;
// four bands of 1024 x 1024 cells as 64 bit numbers, read and then averaged
const BYTES_OF_A_READ: u64 = 128 << 20;
pub(crate) const MOST_BYTES_OF_A_PHOTO: u64 =
    MOST_PIXELS as u64 * BYTES_PER_PIXEL + BYTES_OF_A_READ;

// the part of a photo that covers a scan, in the photo's coordinates
pub(crate) struct PhotoOfScan {
    source: Arc<dyn Source>,
    area: Bbox,
    resolution: f64,
    columns: usize,
    rows: usize,
    from_scan: Route,
}

impl PhotoOfScan {
    pub(crate) fn open(
        asset_dir: &Path,
        scan_crs: &str,
        scan_extent: Bbox,
    ) -> Result<Self, String> {
        let source = imagery::raster_source(asset_dir, ValueKind::Continuous)
            .map_err(|reason| format!("the photo cannot be used: {reason}"))?;
        let photo_crs = source_crs(source.as_ref())?;
        let failed = |error: &dyn std::fmt::Display| {
            format!("the scan cannot be laid over the photo: {error}")
        };
        let crs = Crs::parse(scan_crs).map_err(|error| failed(&error))?;
        let wanted =
            projected_envelope(&crs, &photo_crs, &scan_extent).map_err(|error| failed(&error))?;
        let photo_extent = source.extent().ok_or("the photo has no extent")?;
        if !photo_extent.intersects(&wanted) {
            return Err("the photo does not cover the scan".to_string());
        }
        let covered = Bbox::new(
            wanted.min_x.max(photo_extent.min_x),
            wanted.min_y.max(photo_extent.min_y),
            wanted.max_x.min(photo_extent.max_x),
            wanted.max_y.min(photo_extent.max_y),
        );
        let grid = source.grid();
        let own_pixels =
            covered.width() / grid.base_resolution * (covered.height() / grid.base_resolution);
        let resolution = grid.base_resolution * (own_pixels / MOST_PIXELS).sqrt().ceil().max(1.0);
        let first = |distance: f64| (distance / resolution).floor();
        let count = |distance: f64, first: f64| ((distance / resolution).ceil() - first).max(1.0);
        let (first_column, first_row) = (
            first(covered.min_x - grid.origin_x),
            first(grid.origin_y - covered.max_y),
        );
        let columns = count(covered.max_x - grid.origin_x, first_column);
        let rows = count(grid.origin_y - covered.min_y, first_row);
        let (west, north) = (
            grid.origin_x + first_column * resolution,
            grid.origin_y - first_row * resolution,
        );
        let photo_definition = photo_crs
            .epsg()
            .map(CrsDef::Epsg)
            .ok_or("the photo's coordinate system has no EPSG code")?;
        let from_scan = Transformer::new(parse_crs_definition(scan_crs)?, photo_definition)
            .route()
            .map_err(|error| failed(&error))?;
        Ok(Self {
            source,
            area: Bbox::new(
                west,
                north - rows * resolution,
                west + columns * resolution,
                north,
            ),
            resolution,
            columns: columns as usize,
            rows: rows as usize,
            from_scan,
        })
    }

    pub(crate) fn read(self) -> Result<Photo, String> {
        let mut data = vec![0u8; self.columns * self.rows * BYTES_PER_PIXEL as usize];
        for first_row in (0..self.rows).step_by(PIXELS_A_READ_SIDE) {
            for first_column in (0..self.columns).step_by(PIXELS_A_READ_SIDE) {
                self.read_part(first_column, first_row, &mut data)
                    .map_err(|reason| format!("the photo cannot be read: {reason}"))?;
            }
        }
        let Bbox {
            min_x,
            min_y,
            max_x,
            max_y,
        } = self.area;
        Ok(Photo {
            image: OrthoImage {
                bounds: [min_x, min_y, max_x, max_y],
                width: self.columns as u32,
                height: self.rows as u32,
                data,
            },
            from_scan: self.from_scan,
        })
    }

    fn read_part(
        &self,
        first_column: usize,
        first_row: usize,
        data: &mut [u8],
    ) -> Result<(), String> {
        let columns = (self.columns - first_column).min(PIXELS_A_READ_SIDE);
        let rows = (self.rows - first_row).min(PIXELS_A_READ_SIDE);
        let west = self.area.min_x + first_column as f64 * self.resolution;
        let north = self.area.max_y - first_row as f64 * self.resolution;
        let request = WindowReq {
            bbox: Bbox::new(
                west,
                north - rows as f64 * self.resolution,
                west + columns as f64 * self.resolution,
                north,
            ),
            resolution: self.resolution,
            time: None,
        };
        let chunk = block_on(self.source.read(&request))
            .and_then(|chunk| chunk.into_raster())
            .map_err(|error| error.to_string())?;
        let bands = chunk
            .bands
            .bands()
            .iter()
            .map(|band| band.to_raster())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| error.to_string())?;
        // one band is grey, and a second one or a fourth is opacity
        let channels = match bands.as_slice() {
            [grey] | [grey, _] => [grey, grey, grey],
            [red, green, blue, ..] => [red, green, blue],
            [] => return Err("it has no bands".to_string()),
        };
        for (channel, band) in channels.into_iter().enumerate() {
            for (place, &value) in band.data().iter().enumerate() {
                if value > f64::from(u8::MAX) {
                    return Err(
                        "its colors have more than 8 bits, convert it with gdal_translate -ot Byte -scale"
                            .to_string(),
                    );
                }
                let column = first_column + place % columns;
                let row = first_row + place / columns;
                // a pixel without a value is black
                data[(row * self.columns + column) * 3 + channel] = value as u8;
            }
        }
        Ok(())
    }
}

fn source_crs(source: &dyn Source) -> Result<Crs, String> {
    use geoplumb::{Caps, CapsSet};
    match source.constraint().output_set(&CapsSet::any()).fixate() {
        Some(Caps::Raster(caps)) => Ok(caps.crs),
        _ => Err("the photo is not a raster".to_string()),
    }
}

pub(crate) struct Photo {
    image: OrthoImage,
    from_scan: Route,
}

impl Photo {
    pub(crate) fn colors_at(&self, places: &[[f64; 2]]) -> Result<Vec<Option<[u8; 3]>>, String> {
        const PLACES_AT_ONCE: usize = 16_384;
        let colors = places
            .par_chunks(PLACES_AT_ONCE)
            .map(|places| {
                let in_photo = places
                    .iter()
                    .map(|&[x, y]| {
                        let placed = self.from_scan.apply(Coord3D { x, y, z: 0.0 })?;
                        Ok([placed.x, placed.y, 0.0])
                    })
                    .collect::<Result<Vec<_>, tiletopia_core::crs::ReprojError>>()
                    .map_err(|error| error.to_string())?;
                Ok(colorize_from_ortho(&in_photo, &self.image)
                    .into_iter()
                    .map(|color| (color.confidence > 0.0).then_some([color.r, color.g, color.b]))
                    .collect())
            })
            .collect::<Result<Vec<Vec<_>>, String>>()?;
        Ok(colors.concat())
    }
}
