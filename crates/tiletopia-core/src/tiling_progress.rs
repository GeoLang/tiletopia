use std::fmt;
use std::io;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilingStopped;

impl fmt::Display for TilingStopped {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the tiling was stopped before it finished")
    }
}

impl std::error::Error for TilingStopped {}

impl From<TilingStopped> for io::Error {
    fn from(stopped: TilingStopped) -> Self {
        io::Error::other(stopped)
    }
}

pub type ReportTilingProgress<'a> = dyn Fn(f64) -> Result<(), TilingStopped> + Sync + 'a;

#[derive(Clone, Copy)]
pub struct TilingProgress<'a> {
    report: &'a ReportTilingProgress<'a>,
    start: f64,
    length: f64,
}

impl<'a> TilingProgress<'a> {
    pub fn new(report: &'a ReportTilingProgress<'a>) -> Self {
        Self {
            report,
            start: 0.0,
            length: 1.0,
        }
    }

    pub fn unreported() -> Self {
        Self::new(&|_fraction| Ok(()))
    }

    pub fn reach(&self, fraction: f64) -> Result<(), TilingStopped> {
        (self.report)(self.start + self.length * fraction)
    }

    pub fn part(&self, fractions: Range<f64>) -> TilingProgress<'a> {
        TilingProgress {
            report: self.report,
            start: self.start + self.length * fractions.start,
            length: self.length * (fractions.end - fractions.start),
        }
    }

    pub fn steps(&self, total: usize) -> TilingSteps<'a> {
        TilingSteps {
            progress: *self,
            total,
            finished: AtomicUsize::new(0),
        }
    }
}

pub struct TilingSteps<'a> {
    progress: TilingProgress<'a>,
    total: usize,
    finished: AtomicUsize,
}

impl TilingSteps<'_> {
    pub fn finish(&self, count: usize) -> Result<(), TilingStopped> {
        let finished = self.finished.fetch_add(count, Ordering::Relaxed) + count;
        self.progress.reach(finished as f64 / self.total as f64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn steps_of_nested_parts_report_fractions_of_the_whole() {
        let reported = Mutex::new(Vec::new());
        let report = |fraction: f64| {
            reported.lock().unwrap().push(fraction);
            Ok(())
        };
        let second_half = TilingProgress::new(&report).part(0.5..1.0);
        let steps = second_half.part(0.0..0.5).steps(4);

        steps.finish(1).unwrap();
        steps.finish(3).unwrap();
        second_half.reach(1.0).unwrap();

        assert_eq!(*reported.lock().unwrap(), [0.5625, 0.75, 1.0]);
    }
}
