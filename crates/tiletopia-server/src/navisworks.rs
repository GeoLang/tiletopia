use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::asset_failure::AssetFailure;
use crate::elevation::JOB_BUDGET_BYTES;
use crate::job_schedule::MEMORY_LIMIT_VAR;
use crate::limited_process::{ProcessFailure, ProcessLimits, run_limited};

pub(crate) const NAVISWORKS_EXTENSIONS: [&str; 2] = ["nwc", "nwd"];
// files of 14 and 41 MB were converted with 60 bytes a source byte, and one of them ran out with 50
pub(crate) const NAVISWORKS_PEAK_PER_SOURCE_BYTE: u64 = 60;

const VIEWPOINTS_FILE: &str = "navisworks_viewpoints.json";
const CONVERTER_VAR: &str = "TILETOPIA_NAVISWORKS_CONVERTER";
const MOST_NAVISWORKS_BYTES: u64 = 50_000_000;
const MOST_IFC_BYTES: u64 = 2_000_000_000;
const UNUSABLE_FILE: i32 = 2;
// files of 41 and 110 MB took up to 15 bytes a source byte
const CHECK_PEAK_PER_SOURCE_BYTE: u64 = 16;
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
const CONVERSION_TIMEOUT: Duration = Duration::from_secs(30 * 60);

fn converter_from_env() -> Result<Option<PathBuf>, String> {
    let Some(converter) = std::env::var_os(CONVERTER_VAR).map(PathBuf::from) else {
        return Ok(None);
    };
    if !converter.is_file() {
        return Err(format!(
            "{CONVERTER_VAR} is {converter:?}, which is not a file"
        ));
    }
    Ok(Some(converter))
}

pub fn check_converter_setting() -> Result<(), String> {
    converter_from_env().map(|_| ())
}

async fn run_converter(
    subcommand: &str,
    paths: &[&Path],
    units: Option<&str>,
    limits: ProcessLimits,
    cancellation: &CancellationToken,
) -> Result<(), AssetFailure> {
    let converter = converter_from_env()?.ok_or_else(|| {
        format!("{CONVERTER_VAR} is not set, so this server cannot read Navisworks files")
    })?;
    let mut command = Command::new(converter);
    command.arg(subcommand).args(paths).args(units);
    // .net keeps compiled code in a memory file, which RLIMIT_FSIZE stops from growing
    command.env("DOTNET_EnableWriteXorExecute", "0");
    run_limited(command, limits, cancellation)
        .await
        .map_err(|failure| match failure {
            ProcessFailure::Cancelled => AssetFailure::Cancelled,
            ProcessFailure::Exited { status, stderr } if status.code() == Some(UNUSABLE_FILE) => {
                AssetFailure::UploadedData(format!(
                    "{stderr}. The model can also be uploaded as an IFC"
                ))
            }
            ProcessFailure::Exited { status, stderr } => AssetFailure::Server(format!(
                "the Navisworks converter ended with {status}: {stderr}"
            )),
            ProcessFailure::TimedOut { .. } => AssetFailure::Server(format!(
                "the Navisworks converter was stopped after {} seconds",
                limits.timeout.as_secs()
            )),
            ProcessFailure::NotStarted(error) => {
                AssetFailure::Server(format!("the Navisworks converter did not start: {error}"))
            }
        })
}

fn check_size(bytes: u64, most_job_bytes: u64) -> Result<(), AssetFailure> {
    let megabytes = bytes.div_ceil(1_000_000);
    if bytes > MOST_NAVISWORKS_BYTES {
        return Err(AssetFailure::UploadedData(format!(
            "a Navisworks file can have up to {} MB, this one has {megabytes} MB",
            MOST_NAVISWORKS_BYTES / 1_000_000,
        )));
    }
    let most_bytes = most_job_bytes / NAVISWORKS_PEAK_PER_SOURCE_BYTE;
    if bytes > most_bytes {
        return Err(AssetFailure::UploadedData(format!(
            "this server has the memory to convert a Navisworks file of up to {} MB, this one has {megabytes} MB. A larger {MEMORY_LIMIT_VAR} raises it",
            most_bytes / 1_000_000,
        )));
    }
    Ok(())
}

pub(crate) async fn check_file(
    path: &Path,
    units: Option<&str>,
    most_job_bytes: u64,
) -> Result<(), AssetFailure> {
    let bytes = tokio::fs::metadata(path).await?.len();
    check_size(bytes, most_job_bytes)?;
    let limits = ProcessLimits {
        timeout: CHECK_TIMEOUT,
        memory_bytes: JOB_BUDGET_BYTES.max(bytes * CHECK_PEAK_PER_SOURCE_BYTE),
        file_bytes: 0,
    };
    run_converter("check", &[path], units, limits, &CancellationToken::new()).await
}

pub(crate) async fn units_of_version(
    path: &Path,
    earlier_units: Option<&str>,
    most_job_bytes: u64,
) -> Result<Option<String>, AssetFailure> {
    match (check_file(path, None, most_job_bytes).await, earlier_units) {
        (Err(AssetFailure::UploadedData(_)), Some(units)) => {
            check_file(path, Some(units), most_job_bytes).await?;
            Ok(Some(units.to_string()))
        }
        (checked, _) => checked.map(|()| None),
    }
}

pub(crate) async fn write_ifc(
    asset_dir: &Path,
    navisworks_path: &Path,
    ifc_path: &Path,
    units: Option<&str>,
    memory_bytes: u64,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, AssetFailure> {
    let notes_path = ifc_path.with_extension("notes");
    let limits = ProcessLimits {
        timeout: CONVERSION_TIMEOUT,
        memory_bytes,
        file_bytes: MOST_IFC_BYTES,
    };
    let viewpoints_path = asset_dir.join(VIEWPOINTS_FILE);
    let paths = [navisworks_path, ifc_path, &notes_path, &viewpoints_path];
    run_converter("convert", &paths, units, limits, cancellation).await?;
    let notes = tokio::fs::read_to_string(&notes_path).await?;
    tokio::fs::remove_file(&notes_path).await?;
    Ok(notes.lines().map(str::to_string).collect())
}

pub(crate) async fn saved_viewpoints(asset_dir: &Path) -> Result<serde_json::Value, String> {
    let path = asset_dir.join(VIEWPOINTS_FILE);
    let text = tokio::fs::read(&path)
        .await
        .map_err(|error| format!("could not read {}: {error}", path.display()))?;
    serde_json::from_slice(&text)
        .map_err(|error| format!("{} is not JSON: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_the_server_has_no_memory_to_convert_is_refused_with_the_size_it_takes() {
        let most_job_bytes = 1024 * 1024 * 1024;
        assert!(check_size(17_000_000, most_job_bytes).is_ok());
        let refusal = check_size(18_000_000, most_job_bytes)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("up to 17 MB, this one has 18 MB"),
            "{refusal}"
        );
        assert!(refusal.contains(MEMORY_LIMIT_VAR), "{refusal}");
        assert!(check_size(18_000_000, 2 * most_job_bytes).is_ok());
    }
}
