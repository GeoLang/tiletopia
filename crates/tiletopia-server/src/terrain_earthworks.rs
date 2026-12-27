use std::path::Path;

use crate::asset_failure::AssetFailure;
use crate::base_terrain::TerrainAccess;
use crate::db::JobRecord;
use crate::earthworks::{
    CellsBetweenDegrees, Earthworks, EarthworksAnswer, Volumes, cut_and_fill_image,
};
use crate::elevation::JOB_BUDGET_BYTES;
use crate::job_queue::main_files;
use crate::raster_files::readable_dems;
use crate::source_options::SourceOptions;
use crate::terrain_mosaic::{DemMeaning, MergedDems};
use crate::vertical_crs_warning::vertical_crs_warning;

pub(crate) struct Survey {
    pub(crate) job: JobRecord,
    pub(crate) options: SourceOptions,
    pub(crate) access: TerrainAccess,
}

impl Survey {
    pub(crate) fn dems(&self, scratch: &Path) -> Result<MergedDems<'_>, AssetFailure> {
        let files = readable_dems(
            main_files(Path::new(&self.job.input_path))?,
            scratch,
            JOB_BUDGET_BYTES,
        )?;
        MergedDems::open(
            &files,
            self.job.placement.crs.as_deref(),
            DemMeaning::of(&self.options, &self.access)?,
            JOB_BUDGET_BYTES,
        )
    }
}

fn overlap(
    [west, south, east, north]: [f64; 4],
    [other_west, other_south, other_east, other_north]: [f64; 4],
) -> Option<[f64; 4]> {
    let shared = [
        west.max(other_west),
        south.max(other_south),
        east.min(other_east),
        north.min(other_north),
    ];
    (shared[0] < shared[2] && shared[1] < shared[3]).then_some(shared)
}

fn strips_around(inner: [f64; 4], outer: [f64; 4]) -> impl Iterator<Item = [f64; 4]> {
    let [west, south, east, north] = outer;
    let [inner_west, inner_south, inner_east, inner_north] = inner;
    [
        [west, south, inner_west, north],
        [inner_east, south, east, north],
        [inner_west, south, inner_east, inner_south],
        [inner_west, inner_north, inner_east, north],
    ]
    .into_iter()
    .filter(|[west, south, east, north]| west < east && south < north)
}

fn measured_square_metres(
    dems: &MergedDems<'_>,
    bounds: [f64; 4],
    counts: impl Fn([f64; 2], f64) -> bool,
) -> Result<f64, AssetFailure> {
    let cells = CellsBetweenDegrees::new(bounds);
    let heights = dems.measured_elevations(&cells.longitudes_and_latitudes)?;
    let mut square_metres = 0.0;
    for (&place, height) in cells.longitudes_and_latitudes.iter().zip(heights) {
        if let Some(height) = height
            && counts(place, height)
        {
            square_metres += cells.square_metres_at(place[1], height);
        }
    }
    Ok(square_metres)
}

fn square_metres_outside(dems: &MergedDems<'_>, inner: [f64; 4]) -> Result<f64, AssetFailure> {
    let mut square_metres = 0.0;
    for strip in strips_around(inner, dems.reached_bounds()) {
        square_metres += measured_square_metres(dems, strip, |_, _| true)?;
    }
    Ok(square_metres)
}

pub(crate) fn square_metres_not_covered(
    dems: &MergedDems<'_>,
    bounds_of_cover: [f64; 4],
    is_covered: impl Fn([f64; 2], f64) -> bool,
) -> Result<f64, AssetFailure> {
    let Some(shared) = overlap(dems.reached_bounds(), bounds_of_cover) else {
        return measured_square_metres(dems, dems.reached_bounds(), |_, _| true);
    };
    let inside = measured_square_metres(dems, shared, |place, height| !is_covered(place, height))?;
    Ok(inside + square_metres_outside(dems, shared)?)
}

pub(crate) fn earthworks_between(
    design: &MergedDems<'_>,
    ground: &MergedDems<'_>,
) -> Result<Option<EarthworksAnswer>, AssetFailure> {
    let Some(shared) = overlap(design.reached_bounds(), ground.reached_bounds()) else {
        return Ok(None);
    };
    let cells = CellsBetweenDegrees::new(shared);
    let places = &cells.longitudes_and_latitudes;
    let design_heights = design.measured_elevations(places)?;
    let ground_heights = ground.measured_elevations(places)?;

    let mut total = Volumes::default();
    let mut ground_without_design = 0.0;
    let mut design_above_ground = Vec::with_capacity(places.len());
    for ((place, design), ground) in places.iter().zip(design_heights).zip(ground_heights) {
        let above_ground = design.zip(ground).map(|(design, ground)| design - ground);
        design_above_ground.push(above_ground);
        match (design, ground) {
            (Some(design), ground) => {
                let height = ground.map_or(design, |ground| design.midpoint(ground));
                total.add_cell(cells.square_metres_at(place[1], height), above_ground);
            }
            (None, Some(ground)) => {
                ground_without_design += cells.square_metres_at(place[1], ground);
            }
            (None, None) => {}
        }
    }
    if total.square_metres == 0.0 {
        return Ok(None);
    }
    total.square_metres_without_ground += square_metres_outside(design, shared)?;
    ground_without_design += square_metres_outside(ground, shared)?;
    Ok(Some(EarthworksAnswer {
        image: cut_and_fill_image(places, &design_above_ground, cells.cell_metres),
        earthworks: Earthworks {
            cell_metres: cells.cell_metres,
            total,
            intervals: Vec::new(),
            past_the_ends: Volumes::default(),
        },
        ground_square_metres_without_design: Some(ground_without_design),
        vertical_crs_warning: vertical_crs_warning(
            Some(&design.vertical_crs()?),
            Some(&ground.vertical_crs()?),
        ),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_and_the_inner_bounds_fill_the_outer_bounds() {
        let area = |[west, south, east, north]: [f64; 4]| (east - west) * (north - south);
        let outer = [0.0, 0.0, 10.0, 8.0];
        for inner in [[2.0, 3.0, 5.0, 4.0], [0.0, 0.0, 5.0, 8.0], outer] {
            let strips: Vec<[f64; 4]> = strips_around(inner, outer).collect();
            assert_eq!(
                strips.iter().copied().map(area).sum::<f64>(),
                80.0 - area(inner)
            );
            for (index, strip) in strips.iter().enumerate() {
                assert_eq!(overlap(*strip, inner), None);
                for other in &strips[index + 1..] {
                    assert_eq!(overlap(*strip, *other), None);
                }
            }
        }
    }
}
