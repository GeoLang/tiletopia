use std::ops::Range;
use std::sync::Arc;

use futures::future::BoxFuture;
use geoplumb::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, SetField,
    ValueKind,
};
use geoplumb::chunk::{Chunk, RasterChunk};
use geoplumb::element::{CellsHeldByRead, Source};
use geoplumb::window::{Bbox, GridSpec, WindowReq};
use geoplumb::{Caps, Crs, RasterBands};
use terrano_core::{Raster, TypedBand};

use crate::cell_types::{as_cell_type, cell_type};

const MOST_CELLS_READ_A_SIDE: usize = 512;

pub(crate) struct ClassRaster {
    raster: Arc<dyn Source>,
    bands: usize,
    cell_type: Dtype,
    crs: Crs,
}

struct PickedCells {
    step: f64,
    count: usize,
}

impl PickedCells {
    fn index(&self, pixel: usize) -> usize {
        // a step that is a whole number can come out a hair below it
        const PART_OF_A_CELL: f64 = 1e-6;
        // gdal's nearest overview takes the upper left cell of each block
        (pixel as f64 * self.step + PART_OF_A_CELL) as usize
    }

    fn reads(&self) -> impl Iterator<Item = Range<usize>> {
        let pixels = ((MOST_CELLS_READ_A_SIDE as f64 / self.step) as usize).max(1);
        (0..self.count)
            .step_by(pixels)
            .map(move |first| first..(first + pixels).min(self.count))
    }

    fn cells(&self, pixels: &Range<usize>) -> Range<usize> {
        self.index(pixels.start)..self.index(pixels.end - 1) + 1
    }
}

fn absent_cells(mask: Option<&TypedBand>) -> geoplumb::Result<Option<Vec<bool>>> {
    let Some(mask) = mask else {
        return Ok(None);
    };
    let valid = mask.to_raster()?;
    Ok(Some(
        valid.data().iter().map(|value| *value == 0.0).collect(),
    ))
}

impl ClassRaster {
    pub(crate) fn new(raster: Arc<dyn Source>) -> geoplumb::Result<ClassRaster> {
        let caps = raster.constraint().output_set(&CapsSet::any()).fixate();
        let Some(Caps::Raster(caps)) = caps else {
            return Err(geoplumb::Error::Kind("raster"));
        };
        Ok(ClassRaster {
            raster,
            bands: usize::from(caps.bands),
            cell_type: cell_type(caps.dtypes.band(0).format(), ValueKind::Categorical),
            crs: caps.crs,
        })
    }

    async fn picked(&self, req: &WindowReq) -> geoplumb::Result<RasterChunk> {
        let GridSpec {
            origin_x,
            origin_y,
            base_resolution: cell,
            ..
        } = self.raster.grid();
        let picked = |length: f64| PickedCells {
            step: req.resolution / cell,
            count: (length / req.resolution).round() as usize,
        };
        let (columns, rows) = (picked(req.bbox.width()), picked(req.bbox.height()));
        let first_column = ((req.bbox.min_x - origin_x) / cell).round();
        let first_row = ((origin_y - req.bbox.max_y) / cell).round();
        let mut bands = vec![vec![f64::NAN; columns.count * rows.count]; self.bands];
        for row_pixels in rows.reads() {
            for column_pixels in columns.reads() {
                let read_rows = rows.cells(&row_pixels);
                let read_columns = columns.cells(&column_pixels);
                let bbox = Bbox::new(
                    origin_x + (first_column + read_columns.start as f64) * cell,
                    origin_y - (first_row + read_rows.end as f64) * cell,
                    origin_x + (first_column + read_columns.end as f64) * cell,
                    origin_y - (first_row + read_rows.start as f64) * cell,
                );
                let is_outside = |extent: Bbox| !extent.intersects(&bbox);
                if self.raster.extent().is_some_and(is_outside) {
                    continue;
                }
                let window = WindowReq {
                    bbox,
                    // gdal averages overviews by default, and the average of two codes is another code
                    resolution: cell,
                    time: req.time,
                };
                let read = self.raster.read(&window).await?.into_raster()?;
                let absent = absent_cells(read.bands.mask())?;
                for (band, codes) in bands.iter_mut().zip(read.bands.bands()) {
                    let codes = codes.to_raster()?;
                    for row in row_pixels.clone() {
                        for column in column_pixels.clone() {
                            let index = (rows.index(row) - read_rows.start) * read_columns.len()
                                + columns.index(column)
                                - read_columns.start;
                            if absent.as_ref().is_none_or(|absent| !absent[index]) {
                                band[row * columns.count + column] = codes.data()[index];
                            }
                        }
                    }
                }
            }
        }
        let bands = bands
            .into_iter()
            .map(|codes| {
                Raster::from_vec(columns.count, rows.count, codes, req.resolution, f64::NAN)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RasterChunk {
            bands: as_cell_type(RasterBands::from_rasters(bands)?, self.cell_type)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }
}

impl Source for ClassRaster {
    fn identity(&self) -> String {
        format!("ClassRaster of {}", self.raster.identity())
    }

    fn constraint(&self) -> Constraint {
        let Constraint::Produces(produced) = self.raster.constraint() else {
            unreachable!("a source constraint is Constraint::Produces")
        };
        let of_classes = |pattern| match pattern {
            CapsPattern::Raster(pattern) => CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(self.cell_type)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Categorical)),
                masked: SetField::one(false),
                ..pattern
            }),
            other => other,
        };
        Constraint::Produces(CapsSet {
            alternatives: produced.alternatives.into_iter().map(of_classes).collect(),
        })
    }

    fn grid(&self) -> GridSpec {
        self.raster.grid()
    }

    fn extent(&self) -> Option<Bbox> {
        self.raster.extent()
    }

    fn data_bounds(&self) -> Option<Bbox> {
        self.raster.data_bounds()
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        let cell = self.raster.grid().base_resolution;
        let side = (side_px * resolution / cell).min(MOST_CELLS_READ_A_SIDE as f64);
        self.raster.cells_held_by_read(cell, side)
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        let cell = self.raster.grid().base_resolution;
        let step = resolution / cell;
        self.raster
            .cells_decoded_by_read(cell, columns_px * step, rows_px * step)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(async move { self.picked(req).await.map(Chunk::Raster) })
    }
}

#[cfg(test)]
mod tests {
    use geoplumb::elements::CogSrc;
    use terrano_core::{CogParams, Nodata, SampleFormat, write_cog};

    use super::*;

    const SIDE: usize = 1200;

    fn code(row: usize, column: usize) -> f64 {
        (row * 7 + column * 3) as f64 % 200.0
    }

    fn file_of_codes(directory: &std::path::Path) -> std::path::PathBuf {
        let codes = (0..SIDE * SIDE)
            .map(|index| code(index / SIDE, index % SIDE))
            .collect();
        let raster = Raster::from_vec(SIDE, SIDE, codes, 10.0, f64::NAN).unwrap();
        let params = CogParams {
            tile_width: 256,
            tile_height: 256,
            overview_levels: 3,
            origin_x: 400_000.0,
            origin_y: 5_200_000.0,
            pixel_width: 10.0,
            pixel_height: 10.0,
            nodata: Some(Nodata::F64(0.0)),
            format: SampleFormat::U8,
            ..CogParams::default()
        };
        let path = directory.join("codes.tif");
        let mut file = std::fs::File::create(&path).unwrap();
        write_cog(&raster, &params, &mut file).unwrap();
        path
    }

    #[tokio::test]
    async fn every_resolution_has_codes_of_the_file_and_no_averages() {
        let directory = tempfile::tempdir().unwrap();
        let path = file_of_codes(directory.path());
        let raster = CogSrc::open_file(&path, ValueKind::Categorical, None).unwrap();
        let classes = ClassRaster::new(Arc::new(raster)).unwrap();
        for step in [1, 2, 8, 64] {
            let resolution = 10.0 * step as f64;
            let columns = 40;
            let (first_row, first_column) = (step * 3, step * 5);
            let west = 400_000.0 + first_column as f64 * 10.0;
            let north = 5_200_000.0 - first_row as f64 * 10.0;
            let size = columns as f64 * resolution;
            let window = WindowReq {
                bbox: Bbox::new(west, north - size, west + size, north),
                resolution,
                time: None,
            };
            let chunk = classes.read(&window).await.unwrap().into_raster().unwrap();
            let codes = chunk.bands.band(0).unwrap().to_raster().unwrap();
            for (index, found) in codes.data().iter().enumerate() {
                let row = first_row + index / columns * step;
                let column = first_column + index % columns * step;
                let is_inside = row < SIDE && column < SIDE;
                let expected = is_inside.then(|| code(row, column));
                let expected = expected.filter(|code| *code != 0.0);
                match expected {
                    Some(code) => assert_eq!(*found, code, "{step} {row} {column}"),
                    None => assert!(found.is_nan(), "{step} {row} {column} {found}"),
                }
            }
        }
    }
}
