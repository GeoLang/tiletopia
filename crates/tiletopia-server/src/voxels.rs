use std::fs::File;
use std::path::Path;

use memmap2::MmapMut;
use serde::{Deserialize, Serialize};
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_core::voxel_tiler::{VoxelVolume, average_level};

use crate::asset_failure::AssetFailure;
use crate::db::ModelPlacement;
use crate::netcdf_grid::NetcdfGrid;

pub(crate) const VOXEL_EXTENSIONS: &[&str] = &["nc", "nc4"];
const OPTIONS_FILE: &str = "voxel_options.json";
// 4 GiB of f32 for the finest level, and a seventh more for the coarser ones
const MOST_VALUES: usize = 1 << 30;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoxelOptions {
    pub variables: Option<Vec<String>>,
    pub time_step: usize,
}

impl VoxelOptions {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub(crate) fn write_beside(&self, input_path: &Path) -> std::io::Result<()> {
        std::fs::write(
            input_path.with_file_name(OPTIONS_FILE),
            serde_json::to_vec(self)?,
        )
    }

    fn read_beside(input_path: &Path) -> Result<Self, AssetFailure> {
        match std::fs::read(input_path.with_file_name(OPTIONS_FILE)) {
            Ok(options) => serde_json::from_slice(&options)
                .map_err(|error| AssetFailure::Server(format!("{OPTIONS_FILE}: {error}"))),
            // ion's upload flow has no such options
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(AssetFailure::Server(format!("{OPTIONS_FILE}: {error}"))),
        }
    }
}

pub(crate) fn check_file(
    input_path: &Path,
    options: &VoxelOptions,
    placement: &ModelPlacement,
) -> Result<(), String> {
    NetcdfGrid::open(input_path, options, placement).map(|_| ())
}

fn mapped_values(directory: &Path, name: &str, value_count: usize) -> std::io::Result<MmapMut> {
    let bytes = (value_count * size_of::<f32>()) as u64;
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(directory.join(name))?;
    // linux kills a process that writes to a mapped page the disk has no room for
    fs4::FileExt::allocate(&file, bytes)?;
    // SAFETY: the file is new, in a directory only this job has the name of
    unsafe { MmapMut::map_mut(&file) }
}

pub(crate) fn tile(
    input_path: &Path,
    output_dir: &Path,
    placement: &ModelPlacement,
    progress: &TilingProgress<'_>,
) -> Result<u64, AssetFailure> {
    let grid = NetcdfGrid::open(
        input_path,
        &VoxelOptions::read_beside(input_path)?,
        placement,
    )
    .map_err(AssetFailure::UploadedData)?;
    let (layout, shape) = grid
        .layout(MOST_VALUES)
        .map_err(AssetFailure::UploadedData)?;

    progress.reach(0.1)?;

    std::fs::create_dir_all(output_dir)?;
    let scratch = tempfile::TempDir::new_in(output_dir)?;
    let mut levels: Vec<Vec<MmapMut>> = (0..layout.level_count)
        .map(|level| {
            let value_count = layout.voxel_counts(level).iter().product();
            (0..grid.properties.len())
                .map(|property| {
                    mapped_values(scratch.path(), &format!("{level}_{property}"), value_count)
                })
                .collect()
        })
        .collect::<std::io::Result<_>>()
        .map_err(|error| AssetFailure::Server(format!("voxel scratch files: {error}")))?;

    let finest = levels.last_mut().expect("a layout has a level");
    let mut finest_values: Vec<&mut [f32]> = finest
        .iter_mut()
        .map(|map| bytemuck::cast_slice_mut(&mut map[..]))
        .collect();
    grid.fill(&layout, &shape, &mut finest_values)
        .map_err(AssetFailure::UploadedData)?;
    progress.reach(0.6)?;
    for level in (1..layout.level_count).rev() {
        let (coarser_levels, finer_levels) = levels.split_at_mut(level as usize);
        let coarser = coarser_levels
            .last_mut()
            .expect("level 0 is not averaged into");
        for (finer, coarser) in finer_levels[0].iter().zip(coarser) {
            average_level(
                bytemuck::cast_slice(&finer[..]),
                layout.voxel_counts(level),
                bytemuck::cast_slice_mut(&mut coarser[..]),
            );
        }
    }

    progress.reach(0.7)?;
    let tiles = VoxelVolume {
        layout,
        shape,
        properties: &grid.properties,
        time: grid.time.as_deref(),
        levels: levels
            .iter()
            .map(|maps| {
                maps.iter()
                    .map(|map| bytemuck::cast_slice(&map[..]))
                    .collect()
            })
            .collect(),
    }
    .write(output_dir)?;
    Ok(tiles as u64)
}
