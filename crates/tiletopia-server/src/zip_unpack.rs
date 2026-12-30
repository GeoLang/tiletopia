use std::fs::{File, OpenOptions};
use std::io::{BufReader, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::asset_failure::AssetFailure;
use tiletopia_capture::LEAST_FREE_DISK_BYTES;

use crate::upload::MAX_UPLOAD_BYTES;

// zip holds every central directory record in memory, a few hundred bytes each
const CENTRAL_DIRECTORY_READ_BYTES: u64 = 8 * 1024 * 1024;
const BYTES_BETWEEN_DISK_CHECKS: u64 = 64 * 1024 * 1024;
pub(crate) const MOST_ZIP_ENTRIES: usize = 10_000;
// macos archive utility writes resource forks under this directory
const MACOS_RESOURCE_FORK_DIR: &str = "__MACOSX";

struct ReadAllowance<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for ReadAllowance<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 && !buffer.is_empty() {
            return Err(std::io::Error::other(format!(
                "the zip's central directory reads past {CENTRAL_DIRECTORY_READ_BYTES} bytes"
            )));
        }
        let most = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        let read = self.inner.read(&mut buffer[..most])?;
        self.remaining -= read as u64;
        Ok(read)
    }
}

impl<R: Seek> Seek for ReadAllowance<R> {
    fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(position)
    }
}

fn open(zip_path: &Path) -> Result<File, String> {
    File::open(zip_path).map_err(|e| format!("could not open {}: {e}", zip_path.display()))
}

fn refuse_large_central_directory(zip_path: &Path) -> Result<(), String> {
    let capped = ReadAllowance {
        inner: open(zip_path)?,
        remaining: CENTRAL_DIRECTORY_READ_BYTES,
    };
    zip::ZipArchive::new(capped)
        .map(drop)
        .map_err(|e| format!("not a readable zip: {e}"))
}

pub(crate) struct OpenedZip {
    pub(crate) archive: zip::ZipArchive<BufReader<File>>,
    pub(crate) zip_bytes: u64,
}

pub(crate) fn open_zip(zip_path: &Path) -> Result<OpenedZip, String> {
    refuse_large_central_directory(zip_path)?;
    let file = open(zip_path)?;
    let zip_bytes = file
        .metadata()
        .map_err(|e| format!("could not read {}: {e}", zip_path.display()))?
        .len();
    let archive = zip::ZipArchive::new(BufReader::new(file))
        .map_err(|e| format!("not a readable zip: {e}"))?;
    Ok(OpenedZip { archive, zip_bytes })
}

pub(crate) fn enclosed_entry_path(
    entry: &zip::read::ZipFile<'_, BufReader<File>>,
) -> Result<PathBuf, String> {
    let entry_name = entry.name().map_err(|e| format!("a zip entry name: {e}"))?;
    if entry.is_symlink() {
        return Err(format!(
            "{entry_name}: a symbolic link, which a zip upload may not hold"
        ));
    }
    let leaves = || format!("{entry_name}: a path that leaves the zip's own directory");
    // zip's enclosed_name drops a leading slash or drive letter and resolves a/../b
    let name = entry_name.replace('\\', "/");
    if name.starts_with('/') || name.contains(':') || name.split('/').any(|step| step == "..") {
        return Err(leaves());
    }
    entry.enclosed_name().ok_or_else(leaves)
}

pub(crate) fn is_macos_resource_fork(relative_path: &Path) -> bool {
    relative_path
        .components()
        .any(|component| component.as_os_str() == MACOS_RESOURCE_FORK_DIR)
}

pub(crate) struct UnpackedZip {
    pub(crate) relative_paths: Vec<PathBuf>,
    pub(crate) total_bytes: u64,
}

struct UnpackLimits {
    most_bytes: u64,
    least_free_disk_bytes: u64,
}

pub(crate) fn unpack_zip(
    zip_path: &Path,
    destination: &Path,
    on_bytes_unpacked: impl FnMut(u64) -> Result<(), AssetFailure>,
) -> Result<UnpackedZip, AssetFailure> {
    unpack_within(
        zip_path,
        destination,
        &UnpackLimits {
            most_bytes: MAX_UPLOAD_BYTES as u64,
            least_free_disk_bytes: LEAST_FREE_DISK_BYTES,
        },
        on_bytes_unpacked,
    )
}

fn unpack_within(
    zip_path: &Path,
    destination: &Path,
    limits: &UnpackLimits,
    mut on_bytes_unpacked: impl FnMut(u64) -> Result<(), AssetFailure>,
) -> Result<UnpackedZip, AssetFailure> {
    let mut archive = open_zip(zip_path)
        .map_err(AssetFailure::UploadedData)?
        .archive;
    let entry_count = archive.len();
    if entry_count > MOST_ZIP_ENTRIES {
        return Err(AssetFailure::UploadedData(format!(
            "the zip holds {entry_count} entries, more than the {MOST_ZIP_ENTRIES} allowed"
        )));
    }
    let mut relative_paths = Vec::new();
    let mut total_bytes = 0u64;
    for index in 0..entry_count {
        let mut entry = archive
            .by_index(index)
            .map_err(|e| AssetFailure::UploadedData(format!("zip entry {index}: {e}")))?;
        let relative_path = enclosed_entry_path(&entry).map_err(AssetFailure::UploadedData)?;
        if entry.is_dir() || is_macos_resource_fork(&relative_path) {
            continue;
        }

        let entry_name = entry
            .name()
            .map_err(|e| AssetFailure::UploadedData(format!("zip entry {index}: {e}")))?
            .into_owned();
        let path = destination.join(&relative_path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{entry_name}: {e}"))?;
        }
        // create_new refuses a second entry that normalizes to the same path
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|e| match e.kind() {
                ErrorKind::AlreadyExists => {
                    AssetFailure::UploadedData(format!("{entry_name}: {e}"))
                }
                _ => AssetFailure::Server(format!("{entry_name}: {e}")),
            })?;
        loop {
            let free_disk_bytes =
                fs4::available_space(destination).map_err(|e| format!("{entry_name}: {e}"))?;
            if free_disk_bytes < limits.least_free_disk_bytes {
                return Err(AssetFailure::Server(format!(
                    "the server has {free_disk_bytes} bytes of free disk, and unpacking stops under {}",
                    limits.least_free_disk_bytes
                )));
            }
            let room_left = limits.most_bytes - total_bytes;
            let piece_bytes = BYTES_BETWEEN_DISK_CHECKS.min(room_left + 1);
            let copied = std::io::copy(&mut (&mut entry).take(piece_bytes), &mut file)
                .map_err(|e| AssetFailure::from(e).prefixed(&entry_name))?;
            total_bytes += copied;
            if total_bytes > limits.most_bytes {
                return Err(AssetFailure::UploadedData(format!(
                    "the zip unpacks to more than {} bytes",
                    limits.most_bytes
                )));
            }
            on_bytes_unpacked(copied)?;
            if copied == 0 {
                break;
            }
        }
        relative_paths.push(relative_path);
    }
    Ok(UnpackedZip {
        relative_paths,
        total_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of_zeros(directory: &Path, unpacked_bytes: usize) -> PathBuf {
        let path = directory.join("zeros.zip");
        let mut writer = zip::ZipWriter::new(File::create(&path).unwrap());
        writer
            .start_file("zeros.tif", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(&vec![0u8; unpacked_bytes]).unwrap();
        writer.finish().unwrap();
        path
    }

    fn limits_of(most_bytes: u64) -> UnpackLimits {
        UnpackLimits {
            most_bytes,
            least_free_disk_bytes: 0,
        }
    }

    #[test]
    fn a_constant_file_unpacks_up_to_the_byte_limit_and_no_further() {
        let directory = tempfile::tempdir().unwrap();
        let unpacked_bytes = 8 * 1024 * 1024;
        let zip_path = zip_of_zeros(directory.path(), unpacked_bytes);
        assert!(zip_path.metadata().unwrap().len() * 900 < unpacked_bytes as u64);

        let within = directory.path().join("within");
        let unpacked = unpack_within(
            &zip_path,
            &within,
            &limits_of(unpacked_bytes as u64),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(unpacked.total_bytes, unpacked_bytes as u64);
        assert_eq!(
            std::fs::read(within.join("zeros.tif")).unwrap(),
            vec![0u8; unpacked_bytes]
        );

        let past = directory.path().join("past");
        let refusal = unpack_within(
            &zip_path,
            &past,
            &limits_of(unpacked_bytes as u64 - 1),
            |_| Ok(()),
        )
        .err()
        .unwrap()
        .to_string();
        assert!(refusal.contains("unpacks to more than"), "{refusal}");
    }

    #[test]
    fn a_header_that_understates_the_unpacked_size_does_not_get_past_the_limit() {
        let directory = tempfile::tempdir().unwrap();
        let unpacked_bytes: u32 = 1024 * 1024;
        let zip_path = zip_of_zeros(directory.path(), unpacked_bytes as usize);
        let mut bytes = std::fs::read(&zip_path).unwrap();
        let true_size = unpacked_bytes.to_le_bytes();
        let mut forged_fields = 0;
        for start in 0..bytes.len() - 4 {
            if bytes[start..start + 4] == true_size {
                bytes[start..start + 4].copy_from_slice(&10u32.to_le_bytes());
                forged_fields += 1;
            }
        }
        assert_eq!(forged_fields, 2);
        std::fs::write(&zip_path, bytes).unwrap();

        let destination = directory.path().join("unpacked");
        assert!(unpack_within(&zip_path, &destination, &limits_of(1000), |_| Ok(())).is_err());
        let written = destination.join("zeros.tif").metadata().unwrap().len();
        assert!(written <= 1001, "{written}");
    }

    #[test]
    fn a_disk_with_less_free_space_than_the_floor_stops_the_unpack() {
        let directory = tempfile::tempdir().unwrap();
        let zip_path = zip_of_zeros(directory.path(), 1000);
        let destination = directory.path().join("unpacked");

        let refusal = unpack_within(
            &zip_path,
            &destination,
            &UnpackLimits {
                most_bytes: 1000,
                least_free_disk_bytes: u64::MAX,
            },
            |_| Ok(()),
        )
        .err()
        .unwrap();

        assert!(refusal.to_string().contains("free disk"), "{refusal}");
        assert!(matches!(refusal, AssetFailure::Server(_)));
        assert_eq!(destination.join("zeros.tif").metadata().unwrap().len(), 0);
    }
}
