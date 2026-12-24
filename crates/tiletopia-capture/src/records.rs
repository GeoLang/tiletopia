use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use bytemuck::Pod;
use memmap2::Mmap;

use crate::CaptureError;

const RECORDS_READ_AT_ONCE: usize = 16_384;
// sqlite and running tiling jobs write to the same disk as the scratch files
pub const LEAST_FREE_DISK_BYTES: u64 = 1024 * 1024 * 1024;
const BYTES_BETWEEN_DISK_CHECKS: u64 = 64 * 1024 * 1024;

fn refuse_full_disk(path: &Path) -> std::io::Result<()> {
    let free_disk_bytes = fs4::available_space(path)?;
    if free_disk_bytes < LEAST_FREE_DISK_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            format!(
                "the server has {free_disk_bytes} bytes of free disk, and tiling a capture stops under {LEAST_FREE_DISK_BYTES}"
            ),
        ));
    }
    Ok(())
}

pub struct RecordWriter<T> {
    writer: BufWriter<File>,
    path: PathBuf,
    count: u64,
    bytes_since_disk_check: u64,
    record: PhantomData<T>,
}

impl<T: Pod> RecordWriter<T> {
    pub fn create(path: PathBuf) -> Result<Self, CaptureError> {
        Ok(Self {
            writer: BufWriter::with_capacity(1 << 20, File::create(&path)?),
            path,
            count: 0,
            bytes_since_disk_check: 0,
            record: PhantomData,
        })
    }

    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn push(&mut self, record: &T) -> Result<(), CaptureError> {
        self.extend(std::slice::from_ref(record))
    }

    pub fn extend(&mut self, records: &[T]) -> Result<(), CaptureError> {
        self.writer.write_all(bytemuck::cast_slice(records))?;
        self.count += records.len() as u64;
        self.bytes_since_disk_check += size_of_val(records) as u64;
        if self.bytes_since_disk_check >= BYTES_BETWEEN_DISK_CHECKS {
            refuse_full_disk(&self.path)?;
            self.bytes_since_disk_check = 0;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<RecordFile<T>, CaptureError> {
        self.writer.flush()?;
        Ok(RecordFile {
            path: self.path,
            count: self.count,
            record: PhantomData,
        })
    }
}

pub struct RecordFile<T> {
    path: PathBuf,
    count: u64,
    record: PhantomData<T>,
}

impl<T: Pod> RecordFile<T> {
    pub fn count(&self) -> u64 {
        self.count
    }

    pub fn for_each_chunk(
        &self,
        mut on_chunk: impl FnMut(&mut [T]) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let mut file = File::open(&self.path)?;
        let mut chunk = Vec::new();
        chunk.resize(RECORDS_READ_AT_ONCE, T::zeroed());
        let mut left = self.count;
        while left > 0 {
            let taken = left.min(RECORDS_READ_AT_ONCE as u64) as usize;
            file.read_exact(bytemuck::cast_slice_mut(&mut chunk[..taken]))?;
            on_chunk(&mut chunk[..taken])?;
            left -= taken as u64;
        }
        Ok(())
    }

    pub fn map(&self) -> Result<MappedRecords<T>, CaptureError> {
        // mmap refuses an empty file
        let mapping = (self.count > 0).then(|| map_file(&self.path)).transpose()?;
        Ok(MappedRecords {
            mapping,
            record: PhantomData,
        })
    }
}

impl<T> Drop for RecordFile<T> {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            tracing::warn!("{} was not removed: {error}", self.path.display());
        }
    }
}

pub struct MappedRecords<T> {
    mapping: Option<Mmap>,
    record: PhantomData<T>,
}

impl<T: Pod> std::ops::Deref for MappedRecords<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        match &self.mapping {
            Some(mapping) => bytemuck::cast_slice(mapping),
            None => &[],
        }
    }
}

pub fn map_file(path: &Path) -> std::io::Result<Mmap> {
    let file = File::open(path)?;
    // SAFETY: the files mapped here belong to one tiling job, and nothing writes them while it runs
    unsafe { Mmap::map(&file) }
}
