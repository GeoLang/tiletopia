use std::collections::VecDeque;
use std::fs::File;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::chunk::Chunk;
use geoplumb::elements::{CogSrc, projected_envelope};
use geoplumb::window::WindowReq;
use geoplumb::{Bbox, Caps, CapsSet, Crs, Source};
use projicio_core::{Coord3d, Transform};
use terrano_core::CogReader;

use crate::elevation::DemSource;
use crate::imagery::{self, CellSize};
use crate::raster_ops::StoredInput;

const FEWEST_CELLS_IN_A_BLOCK: usize = 256 * 256;
const MOST_VALUES_IN_A_BLOCK: usize = 4 << 20;
const TERRAIN_BLOCK: (usize, usize) = (256, 256);

pub(super) type LonLat = [f64; 2];

// columns and rows from the upper left corner of the raster
pub(super) type CellPosition = [f64; 2];

// nan where a band has no value
pub(super) struct ReadCells {
    pub(super) columns: usize,
    pub(super) bands: Vec<Vec<f64>>,
}

#[derive(Clone, Copy)]
struct SourceCells {
    per_column: f64,
    per_row: f64,
}

pub(super) struct CellRaster {
    source: Arc<dyn Source>,
    source_cells: SourceCells,
    from_degrees: Option<Transform>,
    // west, south, east and north of everything the raster can cover
    degrees: Bbox,
    origin_x: f64,
    origin_y: f64,
    cell_width: f64,
    cell_height: f64,
    pub(super) columns: usize,
    pub(super) rows: usize,
    pub(super) block_columns: usize,
    pub(super) block_rows: usize,
    // counted from 0, without the alpha band
    pub(super) bands: Vec<usize>,
    alpha_band: Option<usize>,
    pub(super) is_f32: bool,
    is_terrain: bool,
}

struct OpenedCells {
    source: Arc<dyn Source>,
    source_cells: SourceCells,
    origin: (f64, f64),
    size: CellSize,
    alpha_band: Option<usize>,
    block: (usize, usize),
}

impl OpenedCells {
    fn square(source: Arc<dyn Source>, block: (usize, usize)) -> Result<OpenedCells, String> {
        let grid = source.grid();
        let extent = source.extent().ok_or("the raster has no extent")?;
        let cells = |length: f64| (length / grid.base_resolution).round() as usize;
        Ok(OpenedCells {
            source_cells: SourceCells {
                per_column: 1.0,
                per_row: 1.0,
            },
            origin: (grid.origin_x, grid.origin_y),
            size: CellSize {
                width: grid.base_resolution,
                height: grid.base_resolution,
                columns: cells(extent.width()),
                rows: cells(extent.height()),
            },
            alpha_band: None,
            block,
            source,
        })
    }

    fn of_imagery(asset_dir: &Path) -> Result<OpenedCells, String> {
        let stored = imagery::stored_cells(asset_dir)?;
        let square = OpenedCells {
            alpha_band: stored.alpha_band,
            ..OpenedCells::square(stored.source, stored.block)?
        };
        Ok(match stored.uploaded {
            None => square,
            Some(uploaded) => OpenedCells {
                source_cells: SourceCells {
                    per_column: uploaded.width / square.size.width,
                    per_row: uploaded.height / square.size.height,
                },
                size: uploaded,
                ..square
            },
        })
    }

    fn of_terrain_upload(path: &Path) -> Result<OpenedCells, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        let reader = CogReader::open(file).map_err(|e| e.to_string())?;
        let block = (
            reader.levels()[0].tile_width,
            reader.levels()[0].tile_height,
        );
        let source: Arc<dyn Source> = CogSrc::open_file_cells(path, ValueKind::Continuous, None)
            .and_then(|raster| raster.on_square_grid())
            .map(Arc::from)
            .map_err(|error| error.to_string())?;
        let Some(stored) = source.stored_cells() else {
            return OpenedCells::square(source, block);
        };
        let [west, width, row_rotation, north, column_rotation, height] = stored.geotransform;
        if row_rotation != 0.0 || column_rotation != 0.0 || width <= 0.0 || height >= 0.0 {
            return Err(
                "it is not north up: upload it again after gdalwarp has turned it".to_string(),
            );
        }
        let in_cells = OpenedCells::square(stored.source, block)?;
        Ok(OpenedCells {
            origin: (west, north),
            size: CellSize {
                width,
                height: -height,
                ..in_cells.size
            },
            ..in_cells
        })
    }
}

fn whole_globe() -> Bbox {
    Bbox::new(-180.0, -90.0, 180.0, 90.0)
}

// far from its area a projection gives places that can lie inside it, so only what is near the raster is converted
fn degrees_around(crs: &Crs, extent: &Bbox) -> Result<Bbox, String> {
    let degrees = projected_envelope(crs, &Crs::wgs84(), extent)
        .map_err(|error| format!("its extent has no longitude and latitude: {error}"))?;
    // the envelope of a raster around a pole has the latitudes of its edges only
    if degrees.width() > 180.0 {
        return Ok(whole_globe());
    }
    let margin = 0.01 + 0.01 * degrees.width().max(degrees.height());
    Ok(degrees
        .expand(margin)
        .intersection(&whole_globe())
        .unwrap_or_else(whole_globe))
}

// gdallocationinfo counts a point this part of a cell past the edge as inside
const EDGE_TOLERANCE: f64 = 1e-5;

fn whole_tiles(tile: (usize, usize)) -> (usize, usize) {
    let tiles = FEWEST_CELLS_IN_A_BLOCK.div_ceil(tile.0 * tile.1);
    // rows first, since the tiles of a striped file are as wide as the file
    let down = tiles.min((256_usize).div_ceil(tile.1));
    (tile.0 * tiles.div_ceil(down), tile.1 * down)
}

impl CellRaster {
    pub(super) fn open(data_dir: &Path, input: &StoredInput) -> Result<CellRaster, String> {
        let opened = match input {
            StoredInput::Imagery(asset) => {
                OpenedCells::of_imagery(&data_dir.join(asset.to_string()))?
            }
            StoredInput::TerrainUpload { asset, file } => {
                OpenedCells::of_terrain_upload(&data_dir.join(asset.to_string()).join(file))?
            }
            StoredInput::Terrain { files } => OpenedCells::square(
                Arc::new(DemSource::of_files(data_dir.to_path_buf(), files.clone())),
                TERRAIN_BLOCK,
            )?,
        };
        let caps = opened
            .source
            .constraint()
            .output_set(&CapsSet::any())
            .fixate();
        let Some(Caps::Raster(caps)) = caps else {
            return Err("it is not a raster".to_string());
        };
        let bands: Vec<usize> = (0..usize::from(caps.bands))
            .filter(|band| Some(*band) != opened.alpha_band)
            .collect();
        let (block_columns, block_rows) = whole_tiles(opened.block);
        if block_columns * block_rows * usize::from(caps.bands) > MOST_VALUES_IN_A_BLOCK {
            return Err(format!(
                "its cells are stored in blocks of {} x {}, and one block is read at a time. Convert it with gdal_translate -of COG -co COMPRESS=DEFLATE, and upload the result",
                opened.block.0, opened.block.1
            ));
        }
        let CellSize {
            width,
            height,
            columns,
            rows,
        } = opened.size;
        let (origin_x, origin_y) = opened.origin;
        let extent = Bbox::new(
            origin_x,
            origin_y - rows as f64 * height,
            origin_x + columns as f64 * width,
            origin_y,
        );
        let from_degrees = match caps.crs == Crs::wgs84() {
            true => None,
            false => Some(
                Transform::new(&Crs::wgs84().transform_input(), &caps.crs.transform_input())
                    .map_err(|error| format!("its coordinate system cannot be used: {error}"))?,
            ),
        };
        Ok(CellRaster {
            degrees: degrees_around(&caps.crs, &extent)?,
            from_degrees,
            source_cells: opened.source_cells,
            origin_x,
            origin_y,
            cell_width: width,
            cell_height: height,
            columns,
            rows,
            block_columns,
            block_rows,
            bands,
            alpha_band: opened.alpha_band,
            is_f32: caps.dtypes.band(0) == Dtype::F32,
            is_terrain: matches!(input, StoredInput::Terrain { .. }),
            source: opened.source,
        })
    }

    pub(super) fn degrees(&self) -> &Bbox {
        &self.degrees
    }

    pub(super) fn position(&self, [longitude, latitude]: LonLat) -> Result<CellPosition, String> {
        let (x, y) = match &self.from_degrees {
            None => (longitude, latitude),
            Some(transform) => {
                let projected = transform
                    .convert(Coord3d::new(longitude, latitude, 0.0))
                    .map_err(|error| error.to_string())?;
                (projected.x, projected.y)
            }
        };
        let position = [
            (x - self.origin_x) / self.cell_width,
            (self.origin_y - y) / self.cell_height,
        ];
        match position.iter().all(|value| value.is_finite()) {
            true => Ok(position),
            false => Err("it has no place in the raster's coordinate system".to_string()),
        }
    }

    pub(super) fn cell_at(&self, place: LonLat) -> Option<(usize, usize)> {
        let [longitude, latitude] = place;
        let around = &self.degrees;
        if !(around.min_x..=around.max_x).contains(&longitude)
            || !(around.min_y..=around.max_y).contains(&latitude)
        {
            return None;
        }
        let [column, row] = self.position(place).ok()?;
        let inside = |position: f64, cells: usize| {
            (-EDGE_TOLERANCE..=cells as f64 + EDGE_TOLERANCE)
                .contains(&position)
                .then(|| (position as usize).min(cells - 1))
        };
        Some((inside(column, self.columns)?, inside(row, self.rows)?))
    }

    async fn read_source(&self, window: &WindowReq) -> Result<ReadCells, String> {
        let chunk = self
            .source
            .read(window)
            .await
            .and_then(Chunk::into_raster)
            .map_err(|error| error.to_string())?;
        let mut bands = Vec::with_capacity(chunk.bands.band_count());
        for band in chunk.bands.bands() {
            let raster = band.to_raster().map_err(|error| error.to_string())?;
            let values = raster.data().iter().map(|value| {
                match value.is_finite() && !raster.is_nodata(*value) {
                    // adding 0 turns -0 into 0
                    true => *value + 0.0,
                    false => f64::NAN,
                }
            });
            bands.push(values.collect::<Vec<f64>>());
        }
        let columns = chunk.bands.width();
        let transparent = self.alpha_band.map(|band| bands[band].clone());
        let masked = match chunk.bands.mask() {
            Some(mask) => Some(mask.to_raster().map_err(|error| error.to_string())?),
            None => None,
        };
        let opacities = transparent
            .as_deref()
            .into_iter()
            .chain(masked.as_ref().map(|mask| mask.data()));
        for opacity in opacities {
            for band in &mut bands {
                for (value, opacity) in band.iter_mut().zip(opacity) {
                    if *opacity == 0.0 {
                        *value = f64::NAN;
                    }
                }
            }
        }
        if let Some(alpha) = self.alpha_band {
            bands.remove(alpha);
        }
        Ok(ReadCells { columns, bands })
    }

    pub(super) async fn read(
        &self,
        columns: Range<usize>,
        rows: Range<usize>,
    ) -> Result<ReadCells, String> {
        let grid = self.source.grid();
        let cell = grid.base_resolution;
        // the source cell at the centre of a cell
        let source_index = |index: usize, per_cell: f64| ((index as f64 + 0.5) * per_cell) as usize;
        let source_columns = source_index(columns.start, self.source_cells.per_column)
            ..source_index(columns.end - 1, self.source_cells.per_column) + 1;
        let source_rows = source_index(rows.start, self.source_cells.per_row)
            ..source_index(rows.end - 1, self.source_cells.per_row) + 1;
        let window = WindowReq {
            bbox: Bbox::new(
                grid.origin_x + source_columns.start as f64 * cell,
                grid.origin_y - source_rows.end as f64 * cell,
                grid.origin_x + source_columns.end as f64 * cell,
                grid.origin_y - source_rows.start as f64 * cell,
            ),
            resolution: cell,
            time: None,
        };
        let read = self.read_source(&window).await?;
        if source_columns.len() == columns.len() && source_rows.len() == rows.len() {
            return Ok(read);
        }
        let picked = |band: &Vec<f64>| {
            rows.clone()
                .flat_map(|row| {
                    let row = source_index(row, self.source_cells.per_row) - source_rows.start;
                    let source_start = source_columns.start;
                    columns.clone().map(move |column| {
                        let column =
                            source_index(column, self.source_cells.per_column) - source_start;
                        band[row * read.columns + column]
                    })
                })
                .collect()
        };
        Ok(ReadCells {
            columns: columns.len(),
            bands: read.bands.iter().map(picked).collect(),
        })
    }

    // the elevation routes interpolate between heights, so terrain does too
    pub(super) async fn height_at(&self, [longitude, latitude]: LonLat) -> Result<f64, String> {
        let cell = self.source.grid().base_resolution;
        let half = cell / 2.0;
        let window = WindowReq {
            bbox: Bbox::new(
                longitude - half,
                latitude - half,
                longitude + half,
                latitude + half,
            ),
            resolution: cell,
            time: None,
        };
        Ok(self.read_source(&window).await?.bands[0][0])
    }

    pub(super) fn is_terrain(&self) -> bool {
        self.is_terrain
    }

    pub(super) fn shown(&self, value: f64) -> f64 {
        match self.is_f32 {
            // the shortest digits of the stored number: 1.1 and not 1.10000002384
            true => (value as f32)
                .to_string()
                .parse()
                .expect("a number's own digits are a number"),
            false => value,
        }
    }
}

type BlockIndex = (usize, usize);

pub(super) struct BlockCache {
    blocks: VecDeque<(BlockIndex, Arc<ReadCells>)>,
    most_blocks: usize,
}

const CACHE_VALUES: usize = 2 << 20;

impl BlockCache {
    pub(super) fn new(raster: &CellRaster) -> BlockCache {
        let values = raster.block_columns * raster.block_rows * raster.bands.len();
        BlockCache {
            blocks: VecDeque::new(),
            most_blocks: (CACHE_VALUES / values).max(1),
        }
    }

    pub(super) async fn block(
        &mut self,
        raster: &CellRaster,
        index: BlockIndex,
    ) -> Result<Arc<ReadCells>, String> {
        if let Some((_, block)) = self.blocks.iter().find(|(known, _)| *known == index) {
            return Ok(Arc::clone(block));
        }
        if self.blocks.len() >= self.most_blocks {
            self.blocks.pop_front();
        }
        let (column, row) = (index.0 * raster.block_columns, index.1 * raster.block_rows);
        let columns = column..(column + raster.block_columns).min(raster.columns);
        let rows = row..(row + raster.block_rows).min(raster.rows);
        let block = Arc::new(raster.read(columns, rows).await?);
        self.blocks.push_back((index, Arc::clone(&block)));
        Ok(block)
    }
}
