use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::asset_failure::AssetFailure;
use crate::ion_upload::named_files;
use crate::job_queue::{MERGED_FILES_LIST, list_main_files};
use crate::upload::lowercase_extension;
use crate::user_storage::StorageClaim;
use crate::zip_unpack::{open_zip, unpack_zip};

const RASTER_EXTENSIONS: [&str; 3] = ["asc", "flt", "img"];
const VECTOR_EXTENSIONS: [&str; 2] = ["shp", "gdb"];

pub(crate) fn needs_its_other_files(extension: &str) -> Option<&'static str> {
    match extension {
        "shp" => Some("a shapefile is read with its .shx, .dbf and .prj"),
        "flt" => Some("a floating point raster is read with its .hdr"),
        "gdb" => Some("a file geodatabase is a directory"),
        _ => None,
    }
}

fn geodatabase_directory(path: &Path) -> Option<PathBuf> {
    path.ancestors()
        .skip(1)
        .filter(|directory| lowercase_extension(directory) == "gdb")
        .last()
        .map(Path::to_path_buf)
}

pub(crate) fn with_geodatabases_as_one_file(relative_paths: Vec<PathBuf>) -> Vec<PathBuf> {
    relative_paths
        .into_iter()
        .map(|path| geodatabase_directory(&path).unwrap_or(path))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn main_files(relative_paths: Vec<PathBuf>) -> Vec<PathBuf> {
    let paths = with_geodatabases_as_one_file(relative_paths);
    let having = |extensions: &[&str]| -> Vec<PathBuf> {
        paths
            .iter()
            .filter(|path| extensions.contains(&lowercase_extension(path).as_str()))
            .cloned()
            .collect()
    };
    // usgs zips an elevation raster together with shapefiles of its footprint
    match having(&RASTER_EXTENSIONS) {
        rasters if rasters.is_empty() => having(&VECTOR_EXTENSIONS),
        rasters => rasters,
    }
}

pub(crate) fn zipped_source_extension(zip_path: &Path) -> Result<Option<String>, String> {
    let mut archive = open_zip(zip_path)?.archive;
    let mut names = Vec::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index_raw(index)
            .map_err(|error| format!("zip entry {index}: {error}"))?;
        let name = entry
            .name()
            .map_err(|error| format!("zip entry {index}: {error}"))?;
        names.push(PathBuf::from(name.replace('\\', "/")));
    }
    Ok(main_files(names)
        .first()
        .map(|path| lowercase_extension(path)))
}

pub(crate) fn unpack_sources(
    zip_path: &Path,
    scratch_dir: &Path,
    claim: &StorageClaim,
) -> Result<PathBuf, AssetFailure> {
    let unpacked = unpack_zip(zip_path, scratch_dir, |bytes| {
        Ok(claim.make_room_for_more_blocking(bytes)?)
    })?;
    let main_files = main_files(unpacked.relative_paths);
    let main_path = match main_files.as_slice() {
        [main_file] => scratch_dir.join(main_file),
        several => {
            if several
                .iter()
                .any(|path| RASTER_EXTENSIONS.contains(&lowercase_extension(path).as_str()))
            {
                return Err(AssetFailure::UploadedData(format!(
                    "a zip holds one raster, this one holds {}: {}",
                    several.len(),
                    named_files(several)
                )));
            }
            let names: Vec<&Path> = several.iter().map(PathBuf::as_path).collect();
            list_main_files(scratch_dir, MERGED_FILES_LIST, &names)?;
            scratch_dir.join(MERGED_FILES_LIST)
        }
    };
    let main_dir = main_path
        .parent()
        .expect("an unpacked file is inside the scratch directory");
    let main_name = main_path
        .file_name()
        .expect("a main file has an extension, so it has a name");
    let input_dir = zip_path
        .parent()
        .expect("the zip is inside the input directory");
    std::fs::remove_dir_all(input_dir)
        .and_then(|()| std::fs::rename(main_dir, input_dir))
        .map_err(|error| format!("could not move the unpacked files: {error}"))?;
    if scratch_dir.exists() {
        std::fs::remove_dir_all(scratch_dir)
            .map_err(|error| format!("could not remove {}: {error}", scratch_dir.display()))?;
    }
    Ok(input_dir.join(main_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn the_files_of_a_geodatabase_count_as_one_main_file() {
        assert_eq!(
            main_files(paths(&[
                "data/roads.gdb/a00000001.gdbtable",
                "data/roads.gdb/a00000001.gdbtablx",
                "data/readme.txt",
            ])),
            paths(&["data/roads.gdb"])
        );
    }

    #[test]
    fn an_elevation_raster_goes_before_the_shapefiles_beside_it() {
        assert_eq!(
            main_files(paths(&["n40w106.img", "footprint.shp", "footprint.dbf"])),
            paths(&["n40w106.img"])
        );
        assert_eq!(
            main_files(paths(&["roads.SHP", "roads.dbf"])),
            paths(&["roads.SHP"])
        );
        assert!(main_files(paths(&["IMG_0001.jpg"])).is_empty());
    }
}
