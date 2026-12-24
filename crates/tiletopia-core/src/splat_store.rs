use crate::bounding_volume::Aabb;
use crate::splat_record::{PackedSplat, check_degree, record_bytes};
use crate::tiling_progress::{TilingProgress, TilingSteps};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

pub(crate) const MAXIMUM_DEPTH: u32 = 20;
const SPLATS_SORTED_IN_MEMORY: usize = 1 << 19;
const RUN_BUFFER_BYTES: usize = 1 << 17;
const SPLATS_PER_PROGRESS_REPORT: u64 = 1 << 16;

struct WorkDirectory(PathBuf);

impl WorkDirectory {
    fn new(path: PathBuf) -> io::Result<Self> {
        // a killed server leaves the directory behind
        if path.exists() {
            std::fs::remove_dir_all(&path)?;
        }
        std::fs::create_dir_all(&path)?;
        Ok(Self(path))
    }

    fn create(&self, name: &str) -> io::Result<File> {
        File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(self.0.join(name))
    }
}

impl Drop for WorkDirectory {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!("removing {} failed: {error}", self.0.display());
        }
    }
}

#[derive(Clone, Copy)]
struct CaptureShape {
    degree: u8,
    bounds: Aabb,
    count: u64,
}

pub struct SplatCollector {
    directory: WorkDirectory,
    shape: CaptureShape,
    record: Vec<u8>,
    collected: BufWriter<File>,
}

const COLLECTED_FILE: &str = "collected";
const KEPT_FILE: &str = "kept";
const RUNS_FILE: &str = "runs";
const SORTED_FILE: &str = "sorted";

impl SplatCollector {
    pub fn new(output_dir: &Path, degree: u8) -> io::Result<Self> {
        check_degree(degree)?;
        let directory = WorkDirectory::new(output_dir.join("splat_work"))?;
        let collected = BufWriter::new(directory.create(COLLECTED_FILE)?);
        Ok(Self {
            directory,
            shape: CaptureShape {
                degree,
                bounds: Aabb::empty(),
                count: 0,
            },
            record: Vec::new(),
            collected,
        })
    }

    pub fn work_directory(&self) -> &Path {
        &self.directory.0
    }

    pub fn push(&mut self, splat: &PackedSplat) -> io::Result<()> {
        self.shape
            .bounds
            .expand_point(splat.position.map(f64::from));
        self.shape.count += 1;
        self.record.clear();
        splat.write_to(self.shape.degree, &mut self.record);
        self.collected.write_all(&self.record)
    }

    pub fn is_empty(&self) -> bool {
        self.shape.count == 0
    }

    pub fn retain(self, keeps: impl Fn([f64; 3]) -> bool) -> io::Result<Self> {
        let Self {
            directory,
            shape,
            collected,
            mut record,
        } = self;
        let mut collected = collected.into_inner().map_err(|error| error.into_error())?;
        collected.rewind()?;
        let mut reader = BufReader::with_capacity(RUN_BUFFER_BYTES, collected);
        let mut kept = Self {
            collected: BufWriter::new(directory.create(KEPT_FILE)?),
            directory,
            shape: CaptureShape {
                bounds: Aabb::empty(),
                count: 0,
                ..shape
            },
            record: Vec::new(),
        };
        record.resize(record_bytes(shape.degree), 0);
        for _ in 0..shape.count {
            reader.read_exact(&mut record)?;
            let splat = PackedSplat::read_from(&record);
            if keeps(splat.position.map(f64::from)) {
                kept.push(&splat)?;
            }
        }
        drop(reader);
        std::fs::remove_file(kept.directory.0.join(COLLECTED_FILE))?;
        std::fs::rename(
            kept.directory.0.join(KEPT_FILE),
            kept.directory.0.join(COLLECTED_FILE),
        )?;
        Ok(kept)
    }

    pub fn sort(self, progress: &TilingProgress<'_>) -> io::Result<SortedSplats> {
        let Self {
            directory,
            shape,
            collected,
            ..
        } = self;
        if shape.count == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the capture holds no splats",
            ));
        }
        let mut collected = collected.into_inner().map_err(|error| error.into_error())?;
        collected.rewind()?;
        let runs = write_sorted_runs(&directory, collected, shape, &progress.part(0.0..0.5))?;
        std::fs::remove_file(directory.0.join(COLLECTED_FILE))?;
        let sorted = merge_runs(&directory, runs, shape, &progress.part(0.5..1.0))?;
        std::fs::remove_file(directory.0.join(RUNS_FILE))?;
        Ok(SortedSplats {
            directory,
            shape,
            sorted,
        })
    }
}

pub fn report_every_few_splats(steps: &TilingSteps<'_>, splat_index: u64) -> io::Result<()> {
    if splat_index % SPLATS_PER_PROGRESS_REPORT == SPLATS_PER_PROGRESS_REPORT - 1 {
        steps.finish(SPLATS_PER_PROGRESS_REPORT as usize)?;
    }
    Ok(())
}

fn write_sorted_runs(
    directory: &WorkDirectory,
    collected: File,
    shape: CaptureShape,
    progress: &TilingProgress<'_>,
) -> io::Result<File> {
    let mut reader = BufReader::with_capacity(RUN_BUFFER_BYTES, collected);
    let mut writer = BufWriter::with_capacity(RUN_BUFFER_BYTES, directory.create(RUNS_FILE)?);
    let mut record = vec![0; record_bytes(shape.degree)];
    let mut run = Vec::new();
    let sorted_splats = progress.steps(shape.count as usize);
    for splat in 0..shape.count {
        report_every_few_splats(&sorted_splats, splat)?;
        reader.read_exact(&mut record)?;
        run.push(PackedSplat::read_from(&record));
        if run.len() < SPLATS_SORTED_IN_MEMORY && splat + 1 < shape.count {
            continue;
        }
        run.sort_by_cached_key(|splat| cell_key(splat.position, &shape.bounds));
        for splat in run.drain(..) {
            record.clear();
            splat.write_to(shape.degree, &mut record);
            writer.write_all(&record)?;
        }
    }
    writer.into_inner().map_err(|error| error.into_error())
}

struct SortedRun {
    unread: Range<u64>,
    buffer: Vec<u8>,
    position: usize,
}

impl SortedRun {
    fn next_record(&mut self, mut runs: &File, record_bytes: usize) -> io::Result<Option<&[u8]>> {
        if self.position == self.buffer.len() {
            if self.unread.is_empty() {
                return Ok(None);
            }
            let records = (RUN_BUFFER_BYTES / record_bytes) as u64;
            let end = self.unread.end.min(self.unread.start + records);
            self.buffer
                .resize((end - self.unread.start) as usize * record_bytes, 0);
            runs.seek(SeekFrom::Start(self.unread.start * record_bytes as u64))?;
            runs.read_exact(&mut self.buffer)?;
            self.unread.start = end;
            self.position = 0;
        }
        let record = &self.buffer[self.position..self.position + record_bytes];
        self.position += record_bytes;
        Ok(Some(record))
    }
}

fn merge_runs(
    directory: &WorkDirectory,
    runs_file: File,
    shape: CaptureShape,
    progress: &TilingProgress<'_>,
) -> io::Result<File> {
    let record_bytes = record_bytes(shape.degree);
    let mut runs: Vec<SortedRun> = (0..shape.count)
        .step_by(SPLATS_SORTED_IN_MEMORY)
        .map(|start| SortedRun {
            unread: start..shape.count.min(start + SPLATS_SORTED_IN_MEMORY as u64),
            buffer: Vec::new(),
            position: 0,
        })
        .collect();
    let mut smallest = BinaryHeap::with_capacity(runs.len());
    let mut heads = Vec::with_capacity(runs.len());
    let key_of = |record: &[u8]| cell_key(PackedSplat::read_from(record).position, &shape.bounds);
    for (run_index, run) in runs.iter_mut().enumerate() {
        let head = run
            .next_record(&runs_file, record_bytes)?
            .expect("every run has a splat")
            .to_vec();
        smallest.push(Reverse((key_of(&head), run_index)));
        heads.push(head);
    }

    let mut writer = BufWriter::with_capacity(RUN_BUFFER_BYTES, directory.create(SORTED_FILE)?);
    let merged_splats = progress.steps(shape.count as usize);
    let mut written = 0;
    while let Some(Reverse((_, run_index))) = smallest.pop() {
        report_every_few_splats(&merged_splats, written)?;
        written += 1;
        writer.write_all(&heads[run_index])?;
        if let Some(record) = runs[run_index].next_record(&runs_file, record_bytes)? {
            heads[run_index].copy_from_slice(record);
            smallest.push(Reverse((key_of(record), run_index)));
        }
    }
    writer.into_inner().map_err(|error| error.into_error())
}

fn cell_key(position: [f32; 3], bounds: &Aabb) -> u64 {
    let mut key = 0;
    for (axis, coordinate) in position.into_iter().enumerate() {
        let extent = bounds.max[axis] - bounds.min[axis];
        if extent == 0.0 {
            continue;
        }
        let fraction = (f64::from(coordinate) - bounds.min[axis]) / extent;
        let cells = f64::from(1u32 << MAXIMUM_DEPTH);
        let cell = (fraction * cells).min(cells - 1.0) as u64;
        for bit in 0..MAXIMUM_DEPTH {
            key |= ((cell >> bit) & 1) << (3 * bit as usize + axis);
        }
    }
    key
}

pub struct SortedSplats {
    directory: WorkDirectory,
    shape: CaptureShape,
    sorted: File,
}

pub(crate) enum StoredSplats {
    Source(Range<u64>),
    Merged(PathBuf),
}

impl SortedSplats {
    pub(crate) fn degree(&self) -> u8 {
        self.shape.degree
    }

    pub(crate) fn bounds(&self) -> Aabb {
        self.shape.bounds
    }

    pub(crate) fn count(&self) -> u64 {
        self.shape.count
    }

    fn octant(&self, index: u64, depth: u32) -> io::Result<u64> {
        let mut record = vec![0; record_bytes(self.shape.degree)];
        (&self.sorted).seek(SeekFrom::Start(index * record.len() as u64))?;
        (&self.sorted).read_exact(&mut record)?;
        let key = cell_key(PackedSplat::read_from(&record).position, &self.shape.bounds);
        Ok((key >> (3 * (MAXIMUM_DEPTH - 1 - depth))) & 7)
    }

    pub(crate) fn octant_ranges(
        &self,
        cell: Range<u64>,
        depth: u32,
    ) -> io::Result<[Range<u64>; 8]> {
        let mut ranges = std::array::from_fn(|_| cell.end..cell.end);
        let mut start = cell.start;
        for (octant, range) in ranges.iter_mut().enumerate() {
            let (mut low, mut high) = (start, cell.end);
            while low < high {
                let middle = low + (high - low) / 2;
                if self.octant(middle, depth)? <= octant as u64 {
                    low = middle + 1;
                } else {
                    high = middle;
                }
            }
            *range = start..low;
            start = low;
        }
        Ok(ranges)
    }

    pub(crate) fn store_merged(
        &self,
        name: &str,
        splats: &[PackedSplat],
    ) -> io::Result<StoredSplats> {
        let mut records = Vec::with_capacity(splats.len() * record_bytes(self.shape.degree));
        for splat in splats {
            splat.write_to(self.shape.degree, &mut records);
        }
        let path = self.directory.0.join(name);
        std::fs::write(&path, records)?;
        Ok(StoredSplats::Merged(path))
    }

    pub(crate) fn read(&self, stored: &StoredSplats) -> io::Result<Vec<PackedSplat>> {
        let record_bytes = record_bytes(self.shape.degree);
        let records = match stored {
            StoredSplats::Source(range) => {
                let mut records = vec![0; (range.end - range.start) as usize * record_bytes];
                (&self.sorted).seek(SeekFrom::Start(range.start * record_bytes as u64))?;
                (&self.sorted).read_exact(&mut records)?;
                records
            }
            StoredSplats::Merged(path) => std::fs::read(path)?,
        };
        Ok(records
            .chunks_exact(record_bytes)
            .map(PackedSplat::read_from)
            .collect())
    }

    pub(crate) fn take(&self, stored: StoredSplats) -> io::Result<Vec<PackedSplat>> {
        let splats = self.read(&stored)?;
        if let StoredSplats::Merged(path) = stored {
            std::fs::remove_file(path)?;
        }
        Ok(splats)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::splat_record::SpzAttributes;

    #[test]
    fn splats_past_one_run_come_back_in_octree_order_with_none_lost() {
        let count = SPLATS_SORTED_IN_MEMORY as u32 + 1000;
        let dir = tempfile::tempdir().unwrap();
        let mut collector = SplatCollector::new(dir.path(), 0).unwrap();
        for splat in 0..count {
            let scattered = splat.wrapping_mul(2_654_435_761);
            let position = [scattered >> 21, (scattered >> 10) & 0x7ff, splat % 1021];
            collector
                .push(&PackedSplat::from_spz(
                    position.map(|coordinate| coordinate as f32),
                    SpzAttributes {
                        alpha: 0,
                        color: [0; 3],
                        scale: [0; 3],
                        rotation: splat.to_le_bytes(),
                        higher_degree_coefficients: &[],
                    },
                ))
                .unwrap();
        }
        let sorted = collector.sort(&TilingProgress::unreported()).unwrap();

        let splats = sorted
            .read(&StoredSplats::Source(0..u64::from(count)))
            .unwrap();
        assert!(splats.is_sorted_by_key(|splat| cell_key(splat.position, &sorted.shape.bounds)));
        let mut numbers: Vec<u32> = splats
            .iter()
            .map(|splat| {
                let mut record = Vec::new();
                splat.write_to(0, &mut record);
                u32::from_le_bytes(record[record.len() - 4..].try_into().unwrap())
            })
            .collect();
        numbers.sort_unstable();
        assert!(numbers.into_iter().eq(0..count));

        let center = sorted.shape.bounds.center();
        let octants = sorted.octant_ranges(0..u64::from(count), 0).unwrap();
        assert_eq!(octants[7].end, u64::from(count));
        for (octant, range) in octants.into_iter().enumerate() {
            for splat in sorted.read(&StoredSplats::Source(range)).unwrap() {
                let side = [0, 1, 2]
                    .map(|axis| usize::from(f64::from(splat.position[axis]) >= center[axis]));
                assert_eq!(side[2] * 4 + side[1] * 2 + side[0], octant);
            }
        }
    }
}
