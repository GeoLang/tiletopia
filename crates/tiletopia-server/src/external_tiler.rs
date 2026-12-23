use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

use tiletopia_core::tiling_progress::TilingProgress;

use crate::asset_failure::AssetFailure;
use crate::db::ModelPlacement;
use crate::job_queue::{Tiler, tiler_for};
use crate::upload::lowercase_extension;

/// 3D Tiles version asked of the external tiler.
const TILES_VERSION: &str = "1.1";

/// How much of the external tiler's output a failed job reports.
const LINES_IN_ERROR: usize = 20;

const CANCELLATION_CHECK_INTERVAL: Duration = Duration::from_millis(100);

// java keeps threads, code and buffers outside its heap
const HEAP_SHARE_OF_MEMORY: f64 = 0.75;
const BYTES_PER_MEBIBYTE: f64 = 1024.0 * 1024.0;

const VECTOR_FILES_DIRECTORY: &str = "vector-files";

/// The command that turns `input_dir` into 3D Tiles under `output_dir`.
fn mago_command(
    jar: &Path,
    input_dir: &Path,
    output_dir: &Path,
    input_type: &str,
    placement: &ModelPlacement,
    memory_bytes: u64,
) -> Command {
    let heap_mebibytes = (memory_bytes as f64 * HEAP_SHARE_OF_MEMORY / BYTES_PER_MEBIBYTE) as u64;
    let mut command = Command::new("java");
    command
        .arg(format!("-Xmx{heap_mebibytes}m"))
        .arg("-jar")
        .arg(jar)
        .arg("-i")
        .arg(input_dir)
        .arg("-o")
        .arg(output_dir)
        .arg("-it")
        .arg(input_type)
        .arg("-tv")
        .arg(TILES_VERSION);
    if let Some(crs) = &placement.crs {
        command.arg("-c").arg(crs);
    }
    if let (Some(longitude), Some(latitude)) = (placement.longitude, placement.latitude) {
        command
            .arg("-lon")
            .arg(longitude.to_string())
            .arg("-lat")
            .arg(latitude.to_string());
    }
    command
}

struct LastLines(Mutex<VecDeque<String>>);

impl LastLines {
    fn push(&self, line: String) {
        let mut lines = self.0.lock().unwrap_or_else(|lines| lines.into_inner());
        if lines.len() == LINES_IN_ERROR {
            lines.pop_front();
        }
        lines.push_back(line);
    }

    fn joined(&self) -> String {
        let lines = self.0.lock().unwrap_or_else(|lines| lines.into_inner());
        lines.iter().cloned().collect::<Vec<_>>().join("\n")
    }
}

// mago 1.16.2 logs "[Pre][3/8] Loading file" and "[Post][3/8] post-process" once a file or tile, in any order
fn finished_share(line: &str, phase: &str, lines_seen: &mut usize) -> Option<f64> {
    let counted = line.split_once(phase)?.1;
    let (_, total) = counted.split_once(']')?.0.split_once('/')?;
    let total: usize = total.parse().ok().filter(|total| *total > 0)?;
    if counted.contains("][") {
        return None;
    }
    *lines_seen += 1;
    Some((*lines_seen as f64 / total as f64).min(1.0))
}

fn read_output(output: impl Read, last_lines: &LastLines, progress: &TilingProgress<'_>) {
    let mut files_loaded = 0;
    let mut tiles_finished = 0;
    for line in BufReader::new(output).split(b'\n') {
        let Ok(line) = line else {
            return;
        };
        let line = String::from_utf8_lossy(&line).trim_end().to_string();
        let reached = finished_share(&line, "[Pre][", &mut files_loaded)
            .map(|share| 0.5 * share)
            .or_else(|| {
                finished_share(&line, "[Post][", &mut tiles_finished).map(|share| 0.5 + 0.5 * share)
            });
        if let Some(fraction) = reached {
            // the loop that waits for the process answers a cancellation
            let _ = progress.reach(fraction);
        }
        last_lines.push(line);
    }
}

fn run_mago(mut command: Command, progress: &TilingProgress<'_>) -> Result<(), AssetFailure> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not run the external tiler: {error}"))?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let output_lines = LastLines(Mutex::default());
    let error_lines = LastLines(Mutex::default());
    let unreported = progress.part(0.0..0.0);
    let status = std::thread::scope(|scope| {
        scope.spawn(|| read_output(stdout, &output_lines, progress));
        scope.spawn(|| read_output(stderr, &error_lines, &unreported));
        loop {
            let exited = child
                .try_wait()
                .map_err(|error| format!("could not wait for the external tiler: {error}"))?;
            if let Some(status) = exited {
                return Ok(status);
            }
            if let Err(stopped) = progress.reach(0.0) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(AssetFailure::from(stopped));
            }
            std::thread::sleep(CANCELLATION_CHECK_INTERVAL);
        }
    })?;
    if status.success() {
        return Ok(());
    }
    let errors = error_lines.joined();
    let reason = if errors.is_empty() {
        output_lines.joined()
    } else {
        errors
    };
    Err(AssetFailure::Server(format!(
        "the external tiler {status}: {reason}"
    )))
}

// mago takes one format a run and no topojson, so the files of a merge are gathered in one directory
fn gather_vector_files(
    vector_files: &[PathBuf],
    directory: &Path,
) -> Result<&'static str, AssetFailure> {
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    let mut shared_type: Option<&'static str> = None;
    for (index, path) in vector_files.iter().enumerate() {
        let extension = lowercase_extension(path);
        let Ok(Tiler::External(input_type)) = tiler_for(&extension) else {
            return Err(AssetFailure::UploadedData(format!(
                "{}: not a vector file",
                path.display()
            )));
        };
        if shared_type.is_some_and(|shared| shared != input_type) {
            return Err(AssetFailure::UploadedData(format!(
                "{input_type} and {} files cannot share an asset: the vector tiler reads one format a run, so convert them to one",
                shared_type.unwrap_or_default()
            )));
        }
        shared_type = Some(input_type);
        let name = path.file_stem().unwrap_or_default().display();
        if extension == "topojson" {
            let decoded = directory.join(format!("{index}-{name}.geojson"));
            crate::topojson::write_geojson(path, &decoded)?;
            continue;
        }
        let linked = directory.join(format!("{index}-{name}.{extension}"));
        std::fs::hard_link(path, &linked)
            .map_err(|error| format!("could not link {}: {error}", linked.display()))?;
    }
    shared_type.ok_or_else(|| AssetFailure::Server("no vector file to tile".to_string()))
}

pub(crate) fn tile_vector_files(
    vector_files: &[PathBuf],
    output_dir: &Path,
    placement: &ModelPlacement,
    jar: Option<&Path>,
    memory_bytes: u64,
    progress: &TilingProgress<'_>,
) -> Result<u64, AssetFailure> {
    let jar = jar.ok_or_else(|| {
        "TILETOPIA_MAGO_JAR is not set, so there is no external tiler to run".to_string()
    })?;
    let gathered_dir = output_dir.join(VECTOR_FILES_DIRECTORY);
    let input_type = gather_vector_files(vector_files, &gathered_dir)?;
    let input_dir = match vector_files {
        // a kml's overlays and models are beside it
        [only_file] if lowercase_extension(only_file) != "topojson" => {
            only_file.parent().unwrap_or(only_file)
        }
        _ => &gathered_dir,
    };
    let command = mago_command(
        jar,
        input_dir,
        output_dir,
        input_type,
        placement,
        memory_bytes,
    );
    run_mago(command, progress)?;

    // mago writes a scratch directory beside the tiles and usually clears it
    let _ = std::fs::remove_dir_all(output_dir.join("temp"));
    std::fs::remove_dir_all(&gathered_dir)
        .map_err(|error| format!("could not remove {}: {error}", gathered_dir.display()))?;
    if !output_dir.join("tileset.json").exists() {
        return Err("tiler exited 0 but wrote no tileset.json"
            .to_string()
            .into());
    }
    let tiles = std::fs::read_dir(output_dir.join("data"))
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.path().is_file())
                .count() as u64
        })
        .unwrap_or(0);
    Ok(tiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const MEMORY_BYTES: u64 = 400 * 1024 * 1024;

    fn argv(command: &Command) -> Vec<&OsStr> {
        command.get_args().collect()
    }

    #[test]
    fn mago_command_carries_the_heap_crs_and_placement() {
        let placement = ModelPlacement {
            longitude: Some(10.0),
            latitude: Some(20.0),
            crs: Some("3857".to_string()),
            units: None,
        };
        let command = mago_command(
            Path::new("/opt/mago/mago-3d-tiler.jar"),
            Path::new("/data/asset/input"),
            Path::new("/data/asset"),
            "geojson",
            &placement,
            MEMORY_BYTES,
        );

        assert_eq!(command.get_program(), OsStr::new("java"));
        assert_eq!(
            argv(&command),
            [
                "-Xmx300m",
                "-jar",
                "/opt/mago/mago-3d-tiler.jar",
                "-i",
                "/data/asset/input",
                "-o",
                "/data/asset",
                "-it",
                "geojson",
                "-tv",
                "1.1",
                "-c",
                "3857",
                "-lon",
                "10",
                "-lat",
                "20",
            ]
        );
    }

    #[test]
    fn mago_log_lines_move_the_progress_by_files_and_tiles() {
        let reported = Mutex::new(Vec::new());
        let report = |fraction: f64| {
            reported.lock().unwrap().push(fraction);
            Ok(())
        };
        let log = "[Load] Finished loading 2 files.\n\
            [Pre][2/2] Loading file : b.geojson\n\
            [Pre][2/2][1/1] Processing tile info.\n\
            [Pre][1/2] Loading file : a.geojson\n\
            [Tile][ContentNode][RC0][LOD3][OBJECT1]\n\
            [Post][1/2] post-process in progress : RC0\n\
            [Post][2/2] post-process in progress : RC1\n";

        read_output(
            log.as_bytes(),
            &LastLines(Mutex::default()),
            &TilingProgress::new(&report),
        );

        assert_eq!(*reported.lock().unwrap(), [0.25, 0.5, 0.75, 1.0]);
    }

    #[test]
    fn two_vector_formats_in_one_asset_are_refused_naming_both() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["roads.geojson", "parcels.gpkg"].map(|name| dir.path().join(name));
        for file in &files {
            std::fs::write(file, "{}").unwrap();
        }
        let error = gather_vector_files(&files, &dir.path().join("gathered")).unwrap_err();
        assert!(matches!(error, AssetFailure::UploadedData(_)), "{error:?}");
        let error = error.to_string();
        assert!(
            error.contains("geojson") && error.contains("gpkg"),
            "{error}"
        );
    }
}
