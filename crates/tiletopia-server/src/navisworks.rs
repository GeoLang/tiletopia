use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::asset_failure::AssetFailure;
use crate::elevation::JOB_BUDGET_BYTES;
use crate::limited_process::{ProcessFailure, ProcessLimits, run_limited};

pub(crate) const NAVISWORKS_EXTENSIONS: [&str; 2] = ["nwc", "nwd"];
// a converted file was up to 15 times the size of its source, and tiling an IFC takes ten times its size
pub(crate) const NAVISWORKS_PEAK_PER_SOURCE_BYTE: u64 = 150;

const CONVERTER_VAR: &str = "TILETOPIA_NAVISWORKS_CONVERTER";
const MOST_NAVISWORKS_BYTES: u64 = 50_000_000;
const MOST_IFC_BYTES: u64 = 2_000_000_000;
const UNUSABLE_FILE: i32 = 2;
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

pub(crate) async fn check_file(path: &Path, units: Option<&str>) -> Result<(), AssetFailure> {
    let bytes = tokio::fs::metadata(path).await?.len();
    if bytes > MOST_NAVISWORKS_BYTES {
        return Err(AssetFailure::UploadedData(format!(
            "a Navisworks file can have up to {} MB, this one has {} MB",
            MOST_NAVISWORKS_BYTES / 1_000_000,
            bytes.div_ceil(1_000_000)
        )));
    }
    let limits = ProcessLimits {
        timeout: CHECK_TIMEOUT,
        memory_bytes: JOB_BUDGET_BYTES,
        file_bytes: 0,
    };
    run_converter("check", &[path], units, limits, &CancellationToken::new()).await
}

pub(crate) async fn units_of_version(
    path: &Path,
    earlier_units: Option<&str>,
) -> Result<Option<String>, AssetFailure> {
    match (check_file(path, None).await, earlier_units) {
        (Err(AssetFailure::UploadedData(_)), Some(units)) => {
            check_file(path, Some(units)).await?;
            Ok(Some(units.to_string()))
        }
        (checked, _) => checked.map(|()| None),
    }
}

pub(crate) async fn write_ifc(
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
    let paths = [navisworks_path, ifc_path, &notes_path];
    run_converter("convert", &paths, units, limits, cancellation).await?;
    let notes = tokio::fs::read_to_string(&notes_path).await?;
    tokio::fs::remove_file(&notes_path).await?;
    Ok(notes.lines().map(str::to_string).collect())
}
