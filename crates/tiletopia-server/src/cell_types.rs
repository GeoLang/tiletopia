use geoplumb::RasterBands;
use geoplumb::caps::{Dtype, ValueKind};
use terrano_core::{SampleFormat, SampleGrid, TypedBand};

// some raster ops have their whole area in memory, where an f64 cell takes twice as much
pub(crate) fn cell_type(stored: SampleFormat, value_kind: ValueKind) -> Dtype {
    match (stored, value_kind) {
        (
            SampleFormat::U8
            | SampleFormat::I8
            | SampleFormat::U16
            | SampleFormat::I16
            | SampleFormat::I32,
            ValueKind::Categorical,
        ) => Dtype::I32 {
            nodata: Some(i32::MIN),
        },
        (
            SampleFormat::U8
            | SampleFormat::I8
            | SampleFormat::U16
            | SampleFormat::I16
            | SampleFormat::F32,
            _,
        ) => Dtype::F32,
        _ => Dtype::F64,
    }
}

pub(crate) fn as_cell_type(bands: RasterBands, cell_type: Dtype) -> geoplumb::Result<RasterBands> {
    if cell_type == Dtype::F64 {
        return RasterBands::from_rasters(bands.into_rasters()?);
    }
    let bands = bands
        .into_rasters()?
        .into_iter()
        .map(|cells| {
            let (width, height, cell_size) = (cells.width(), cells.height(), cells.cell_size);
            let values = cells.data().iter();
            Ok(match cell_type {
                Dtype::I32 { nodata } => {
                    let absent = nodata.unwrap_or_default();
                    let codes = values.map(|code| match code.is_nan() {
                        true => absent,
                        false => *code as i32,
                    });
                    TypedBand::I32 {
                        samples: SampleGrid::new(width, height, cell_size, codes.collect())?,
                        nodata,
                    }
                }
                _ => {
                    let values = values.map(|value| *value as f32).collect();
                    TypedBand::F32(SampleGrid::new(width, height, cell_size, values)?)
                }
            })
        })
        .collect::<geoplumb::Result<Vec<_>>>()?;
    RasterBands::new(bands)
}
