use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bytemuck::{Pod, Zeroable};
use rustc_hash::FxHashSet;
use tiletopia_core::tiling_progress::TilingSteps;

use crate::CaptureError;
use crate::records::{RecordFile, RecordWriter};

pub type GridPoint = [i32; 3];

// 16.8 MB of 64-byte records
const TRIANGLES_IN_MEMORY: usize = 1 << 18;
const SPLIT_BINS: i64 = 4096;

#[repr(C)]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct Triangle {
    pub positions: [GridPoint; 3],
    pub texcoords: [[f32; 2]; 3],
    pub material: u32,
}

pub fn cross_product([a, b, c]: [GridPoint; 3]) -> [i64; 3] {
    let edge = |to: GridPoint| -> [i64; 3] {
        std::array::from_fn(|axis| i64::from(to[axis]) - i64::from(a[axis]))
    };
    let (first, second) = (edge(b), edge(c));
    [
        first[1] * second[2] - first[2] * second[1],
        first[2] * second[0] - first[0] * second[2],
        first[0] * second[1] - first[1] * second[0],
    ]
}

pub fn grid_area(corners: [GridPoint; 3]) -> f64 {
    let cross = cross_product(corners).map(|value| value as f64);
    (cross[0] * cross[0] + cross[1] * cross[1] + cross[2] * cross[2]).sqrt() / 2.0
}

impl Triangle {
    // three times the centre, so it stays a whole number
    fn corner_sum(&self) -> [i64; 3] {
        std::array::from_fn(|axis| {
            self.positions
                .iter()
                .map(|position| i64::from(position[axis]))
                .sum()
        })
    }
}

enum Storage {
    Memory(Vec<Triangle>),
    Disk(RecordFile<Triangle>),
}

pub struct TriangleSet {
    storage: Storage,
    pub count: u64,
    pub texels: f64,
    lowest_corner_sum: [i64; 3],
    highest_corner_sum: [i64; 3],
}

pub struct TriangleSetFiles {
    directory: PathBuf,
    next: AtomicU64,
}

impl TriangleSetFiles {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.to_path_buf(),
            next: AtomicU64::new(0),
        }
    }

    fn next_path(&self) -> PathBuf {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        self.directory.join(format!("triangles-{index}"))
    }
}

pub struct TriangleSetWriter<'a> {
    files: &'a TriangleSetFiles,
    in_memory: Vec<Triangle>,
    on_disk: Option<RecordWriter<Triangle>>,
    count: u64,
    texels: f64,
    lowest_corner_sum: [i64; 3],
    highest_corner_sum: [i64; 3],
}

impl<'a> TriangleSetWriter<'a> {
    pub fn new(files: &'a TriangleSetFiles) -> Self {
        Self {
            files,
            in_memory: Vec::new(),
            on_disk: None,
            count: 0,
            texels: 0.0,
            lowest_corner_sum: [i64::MAX; 3],
            highest_corner_sum: [i64::MIN; 3],
        }
    }

    pub fn push(&mut self, triangle: &Triangle, texels: f64) -> Result<(), CaptureError> {
        let corner_sum = triangle.corner_sum();
        for (axis, sum) in corner_sum.into_iter().enumerate() {
            self.lowest_corner_sum[axis] = self.lowest_corner_sum[axis].min(sum);
            self.highest_corner_sum[axis] = self.highest_corner_sum[axis].max(sum);
        }
        self.count += 1;
        self.texels += texels;
        if let Some(on_disk) = &mut self.on_disk {
            return on_disk.push(triangle);
        }
        self.in_memory.push(*triangle);
        if self.in_memory.len() > TRIANGLES_IN_MEMORY {
            let mut on_disk = RecordWriter::create(self.files.next_path())?;
            on_disk.extend(&self.in_memory)?;
            self.in_memory = Vec::new();
            self.on_disk = Some(on_disk);
        }
        Ok(())
    }

    pub fn finish(self) -> Result<TriangleSet, CaptureError> {
        let storage = match self.on_disk {
            Some(on_disk) => Storage::Disk(on_disk.finish()?),
            None => Storage::Memory(self.in_memory),
        };
        Ok(TriangleSet {
            storage,
            count: self.count,
            texels: self.texels,
            lowest_corner_sum: self.lowest_corner_sum,
            highest_corner_sum: self.highest_corner_sum,
        })
    }
}

impl TriangleSet {
    pub fn for_each(
        &self,
        mut on_triangle: impl FnMut(&Triangle) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        match &self.storage {
            Storage::Memory(triangles) => triangles.iter().try_for_each(on_triangle),
            Storage::Disk(file) => {
                file.for_each_chunk(|chunk| chunk.iter().try_for_each(&mut on_triangle))
            }
        }
    }

    // shared collects each vertex that triangles of both halves can use
    pub fn split(
        self,
        files: &TriangleSetFiles,
        texels_of: impl Fn(&Triangle) -> f64,
        shared: &mut FxHashSet<GridPoint>,
        steps: &TilingSteps<'_>,
    ) -> Result<[TriangleSet; 2], CaptureError> {
        let axis = (0..3)
            .max_by_key(|&axis| self.highest_corner_sum[axis] - self.lowest_corner_sum[axis])
            .expect("three axes");
        let lowest = self.lowest_corner_sum[axis];
        let extent = self.highest_corner_sum[axis] - lowest + 1;
        if extent == 1 {
            return Err(CaptureError::Input(format!(
                "{} triangles have the same centre, so they fit no tile",
                self.count
            )));
        }
        const TRIANGLES_PER_STOP_CHECK: u64 = 1 << 20;
        let mut read = 0u64;
        let mut check_for_stop = || {
            read += 1;
            if read.is_multiple_of(TRIANGLES_PER_STOP_CHECK) {
                steps.finish(0)?;
            }
            Ok::<(), CaptureError>(())
        };
        let mut bins = vec![0u64; SPLIT_BINS as usize];
        self.for_each(|triangle| {
            check_for_stop()?;
            let bin = (triangle.corner_sum()[axis] - lowest) * SPLIT_BINS / extent;
            bins[bin as usize] += 1;
            Ok(())
        })?;
        let mut below = 0u64;
        let mut best = (u64::MAX, 0);
        for (bin, in_bin) in bins.iter().enumerate() {
            let from_half = (2 * below).abs_diff(self.count);
            if below > 0 && below < self.count && from_half < best.0 {
                best = (from_half, bin as i64);
            }
            below += in_bin;
        }
        let first_of_high_half = lowest + (best.1 * extent + SPLIT_BINS - 1) / SPLIT_BINS;

        let mut halves = [TriangleSetWriter::new(files), TriangleSetWriter::new(files)];
        self.for_each(|triangle| {
            check_for_stop()?;
            let is_high = triangle.corner_sum()[axis] >= first_of_high_half;
            for position in &triangle.positions {
                // a vertex both halves use is on or past the plane in one of them
                let from_plane = 3 * i64::from(position[axis]) - first_of_high_half;
                let reaches_the_other_half = if is_high {
                    from_plane <= 0
                } else {
                    from_plane >= 0
                };
                if reaches_the_other_half {
                    shared.insert(*position);
                }
            }
            halves[usize::from(is_high)].push(triangle, texels_of(triangle))
        })?;
        let [low, high] = halves;
        Ok([low.finish()?, high.finish()?])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiletopia_core::tiling_progress::TilingProgress;

    #[test]
    fn a_split_records_every_vertex_both_halves_use() {
        let directory = tempfile::tempdir().unwrap();
        let files = TriangleSetFiles::new(directory.path());
        let mut writer = TriangleSetWriter::new(&files);
        let side = 40;
        let point = |x: i32, y: i32| [x * 10, y * 10 + (x * 7) % 9, (x * y) % 13];
        for y in 0..side {
            for x in 0..side {
                for positions in [
                    [point(x, y), point(x + 1, y), point(x, y + 1)],
                    [point(x + 1, y), point(x + 1, y + 1), point(x, y + 1)],
                ] {
                    let triangle = Triangle {
                        positions,
                        texcoords: [[0.0; 2]; 3],
                        material: 0,
                    };
                    writer.push(&triangle, 1.0).unwrap();
                }
            }
        }
        let mut shared = FxHashSet::default();
        let halves = writer
            .finish()
            .unwrap()
            .split(
                &files,
                |_| 1.0,
                &mut shared,
                &TilingProgress::unreported().steps(1),
            )
            .unwrap();
        let [low, high] = halves.each_ref().map(|half| {
            let mut vertices = FxHashSet::default();
            half.for_each(|triangle| {
                vertices.extend(triangle.positions);
                Ok(())
            })
            .unwrap();
            vertices
        });

        let in_both: Vec<_> = low.intersection(&high).collect();
        assert!(in_both.len() >= side as usize);
        assert!(in_both.iter().all(|vertex| shared.contains(*vertex)));
        assert!(shared.len() < low.len() / 4);
        assert_eq!(halves[0].count + halves[1].count, 2 * (side * side) as u64);
    }
}
