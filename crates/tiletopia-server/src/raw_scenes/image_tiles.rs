use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use geoplumb::elements::cog::in_stored_row_order;
use terrano_core::{CogParams, CogReader, Compression, typed_tile_bytes, write_cog_tiles};

const TILE_SIDE: u32 = 512;

// geotiff-reader decodes a strip across the whole image for each window that touches it
pub(super) fn store_in_tiles(path: &Path) -> Result<(), String> {
    let text = |error: &dyn std::fmt::Display| error.to_string();
    let reader = CogReader::open(File::open(path).map_err(|e| text(&e))?).map_err(|e| text(&e))?;
    let reader = in_stored_row_order(reader);
    let image = &reader.levels()[0];
    let rows_at_once = TILE_SIDE as usize;
    if image.tiled() || image.tile_height > rows_at_once {
        return Ok(());
    }
    let (columns, rows) = (image.width, image.height);
    let params = CogParams {
        tile_width: TILE_SIDE,
        tile_height: TILE_SIDE,
        overview_levels: 0,
        compression: Compression::None,
        nodata: image.nodata(),
        format: image.sample_format(),
        ..CogParams::default()
    };
    let in_tiles = path.with_extension("tiles");
    let mut writer = BufWriter::new(File::create(&in_tiles).map_err(|e| text(&e))?);
    let mut row_of_tiles = Vec::new();
    write_cog_tiles(
        columns,
        rows,
        image.samples,
        &params,
        |_, tile_column, tile_row| {
            if tile_column == 0 {
                let first_row = tile_row * rows_at_once;
                let height = rows_at_once.min(rows - first_row);
                row_of_tiles = reader.read_window_typed(0, 0, first_row, columns, height)?;
            }
            typed_tile_bytes(&row_of_tiles, tile_column, 0, &params)
        },
        &mut writer,
    )
    .map_err(|e| text(&e))?;
    writer.into_inner().map_err(|e| text(&e))?;
    std::fs::rename(&in_tiles, path).map_err(|e| text(&e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use terrano_core::{Nodata, Raster, SampleFormat, write_cog};

    #[test]
    fn an_image_in_strips_has_the_same_pixels_in_tiles() {
        let (columns, rows) = (700, 520);
        let values = (0..columns * rows)
            .map(|index| (index % 60_000) as f64)
            .collect();
        let raster = Raster::from_vec(columns, rows, values, 1.0, f64::NAN).unwrap();
        let params = CogParams {
            tile_width: columns as u32,
            tile_height: 1,
            striped: true,
            overview_levels: 0,
            nodata: Some(Nodata::F64(0.0)),
            format: SampleFormat::U16,
            ..CogParams::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("s1a-iw-grd-vv.tiff");
        write_cog(&raster, &params, &mut File::create(&path).unwrap()).unwrap();
        let pixels = || {
            let reader = CogReader::open(File::open(&path).unwrap()).unwrap();
            let level = &reader.levels()[0];
            assert_eq!((level.width, level.height), (columns, rows));
            let read = reader.read_window_typed(0, 0, 0, columns, rows).unwrap();
            (level.tiled(), read[0].to_raster().unwrap().into_owned())
        };
        let (was_tiled, before) = pixels();
        store_in_tiles(&path).unwrap();
        let (is_tiled, after) = pixels();
        assert_eq!((was_tiled, is_tiled), (false, true));
        assert_eq!(after.data()[701..704], [701.0, 702.0, 703.0]);
        let same = |(a, b): (&f64, &f64)| a == b || (a.is_nan() && b.is_nan());
        assert!(before.data().iter().zip(after.data()).all(same));
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
