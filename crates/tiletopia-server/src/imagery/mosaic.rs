use std::path::{Path, PathBuf};

use tiletopia_core::tiling_progress::TilingProgress;

use super::{
    ImageryForm, ImageryManifest, MANIFEST_FILE, PlacedCog, open_layer, prepare_upload,
    store_manifest,
};
use crate::AssetType;
use crate::asset_failure::AssetFailure;
use crate::raster_files;
use crate::upload::{lowercase_extension, slash_separated};

// a tile of the whole mosaic reads every file, and every file of an open mosaic stays open
pub(crate) const MOST_MERGED_RASTERS: usize = 256;

pub(super) fn cogs_by_crs(cogs: &[PlacedCog]) -> Vec<Vec<&PlacedCog>> {
    let mut groups: Vec<Vec<&PlacedCog>> = Vec::new();
    for cog in cogs {
        match groups.iter_mut().find(|group| group[0].epsg == cog.epsg) {
            Some(group) => group.push(cog),
            None => groups.push(vec![cog]),
        }
    }
    groups
}

fn prepare_one(input: &Path, asset_dir: &Path, index: usize) -> Result<ImageryManifest, String> {
    let directory = PathBuf::from("imagery").join(index.to_string());
    let raster_dir = asset_dir.join(&directory);
    std::fs::create_dir_all(&raster_dir).map_err(|e| e.to_string())?;
    let linked = raster_dir.join(format!("source.{}", lowercase_extension(input)));
    std::fs::hard_link(input, &linked).map_err(|e| format!("{}: {e}", linked.display()))?;
    raster_files::link_sidecars(input, &linked)?;
    let form = ImageryForm {
        asset_type: Some("imagery".to_string()),
        ..ImageryForm::default()
    };
    prepare_upload(&linked, &raster_dir, AssetType::Imagery, &form)?;

    let manifest_path = raster_dir.join(MANIFEST_FILE);
    let json = std::fs::read(&manifest_path).map_err(|e| e.to_string())?;
    let mut manifest: ImageryManifest = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
    std::fs::remove_file(&manifest_path).map_err(|e| e.to_string())?;
    let serves_the_upload = manifest
        .cogs
        .iter()
        .any(|cog| raster_dir.join(&cog.cog_file) == linked);
    if !serves_the_upload {
        std::fs::remove_file(&linked).map_err(|e| e.to_string())?;
    }
    for cog in &mut manifest.cogs {
        cog.cog_file = slash_separated(&directory.join(&cog.cog_file));
        if let Some(cells) = &mut cog.uploaded_cells {
            cells.file = None;
        }
    }
    Ok(manifest)
}

fn merge(mosaic: &mut ImageryManifest, raster: ImageryManifest) -> Result<(), String> {
    if raster.bands != mosaic.bands || raster.sample_format != mosaic.sample_format {
        return Err(format!(
            "its bands are {:?} of {}, and the files before it have {:?} of {}: rasters of one asset share their bands and sample type",
            raster.bands, raster.sample_format, mosaic.bands, mosaic.sample_format
        ));
    }
    if raster.colors != mosaic.colors {
        return Err(
            "its colour table is not that of the files before it: rasters of one asset share one"
                .to_string(),
        );
    }
    let [west, south, east, north] = raster.bounds_degrees;
    let bounds = &mut mosaic.bounds_degrees;
    *bounds = [
        bounds[0].min(west),
        bounds[1].min(south),
        bounds[2].max(east),
        bounds[3].max(north),
    ];
    mosaic.value_low = mosaic.value_low.min(raster.value_low);
    mosaic.value_high = mosaic.value_high.max(raster.value_high);
    mosaic.max_zoom = mosaic.max_zoom.max(raster.max_zoom);
    mosaic.cogs.extend(raster.cogs);
    Ok(())
}

pub(crate) fn merge_rasters(
    inputs: &[PathBuf],
    asset_dir: &Path,
    progress: &TilingProgress<'_>,
) -> Result<(), AssetFailure> {
    let prepared_files = progress.steps(inputs.len());
    let mut mosaic: Option<ImageryManifest> = None;
    for (index, input) in inputs.iter().enumerate() {
        let name = input.file_name().unwrap_or_default().display();
        let refuse = |reason: String| AssetFailure::UploadedData(format!("{name}: {reason}"));
        let raster = prepare_one(input, asset_dir, index).map_err(refuse)?;
        match &mut mosaic {
            None => mosaic = Some(raster),
            Some(mosaic) => merge(mosaic, raster).map_err(refuse)?,
        }
        prepared_files.finish(1)?;
    }
    let mut mosaic =
        mosaic.ok_or_else(|| AssetFailure::Server("no raster to merge".to_string()))?;
    // a stable sort, so files of one resolution keep the order of their names
    mosaic.cogs.sort_by(|left, right| {
        left.mercator_resolution
            .total_cmp(&right.mercator_resolution)
    });
    open_layer(asset_dir, mosaic.clone())
        .map_err(|error| AssetFailure::Server(format!("the mosaic cannot be opened: {error}")))?;
    store_manifest(asset_dir, &mosaic).map_err(AssetFailure::Server)
}
