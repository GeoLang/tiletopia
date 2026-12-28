use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::cells::CellRaster;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Statistic {
    Count,
    Mean,
    Minimum,
    Maximum,
    Sum,
    StandardDeviation,
    Median,
    MostCommon,
}

const DIGIT_BITS: u32 = 16;
const MOST_CLASSES: usize = 1 << 16;

// sorts like the values themselves
fn sort_key(value: f64, is_f32: bool) -> u64 {
    match is_f32 {
        true => {
            let bits = (value as f32).to_bits();
            u64::from(if value < 0.0 { !bits } else { bits | 1 << 31 })
        }
        false => {
            let bits = value.to_bits();
            if value < 0.0 { !bits } else { bits | 1 << 63 }
        }
    }
}

fn value_of_key(key: u64, is_f32: bool) -> f64 {
    match is_f32 {
        true => {
            let key = key as u32;
            let bits = if key >> 31 == 1 {
                key & !(1 << 31)
            } else {
                !key
            };
            f64::from(f32::from_bits(bits))
        }
        false => {
            let bits = if key >> 63 == 1 {
                key & !(1 << 63)
            } else {
                !key
            };
            f64::from_bits(bits)
        }
    }
}

// finds the value at a rank with one more look at all values for each 16 bits of their type
struct RankSearch {
    rank: u64,
    key: u64,
    bits_left: u32,
    counts: Vec<u32>,
}

impl RankSearch {
    fn new(rank: u64, is_f32: bool) -> RankSearch {
        RankSearch {
            rank,
            key: 0,
            bits_left: if is_f32 { 32 } else { 64 },
            counts: vec![0; 1 << DIGIT_BITS],
        }
    }

    fn add(&mut self, key: u64) {
        let above_known_digits = key.checked_shr(self.bits_left).unwrap_or(0);
        if above_known_digits == self.key {
            let digit = key >> (self.bits_left - DIGIT_BITS) & ((1 << DIGIT_BITS) - 1);
            self.counts[digit as usize] += 1;
        }
    }

    fn end_look(&mut self) {
        let mut digit = 0;
        while u64::from(self.counts[digit]) <= self.rank {
            self.rank -= u64::from(self.counts[digit]);
            digit += 1;
        }
        self.key = self.key << DIGIT_BITS | digit as u64;
        self.bits_left -= DIGIT_BITS;
        self.counts.fill(0);
    }
}

pub(super) struct MedianSearch {
    middle: [RankSearch; 2],
    is_f32: bool,
}

impl MedianSearch {
    fn new(count: u64, is_f32: bool) -> MedianSearch {
        MedianSearch {
            middle: [(count - 1) / 2, count / 2].map(|rank| RankSearch::new(rank, is_f32)),
            is_f32,
        }
    }

    pub(super) fn looks(is_f32: bool) -> u64 {
        if is_f32 { 2 } else { 4 }
    }

    pub(super) fn add(&mut self, values: &[f64]) {
        for value in values.iter().filter(|value| !value.is_nan()) {
            let key = sort_key(*value, self.is_f32);
            for search in &mut self.middle {
                search.add(key);
            }
        }
    }

    pub(super) fn end_look(&mut self) {
        for search in &mut self.middle {
            search.end_look();
        }
    }

    pub(super) fn median(&self) -> f64 {
        let [lower, upper] = self
            .middle
            .each_ref()
            .map(|search| value_of_key(search.key, self.is_f32));
        lower + (upper - lower) / 2.0
    }
}

fn median_of(mut values: Vec<f64>) -> f64 {
    let has_one_middle = values.len() % 2 == 1;
    let middle = values.len() / 2;
    let (below, upper, _) = values.select_nth_unstable_by(middle, f64::total_cmp);
    let upper = *upper;
    if has_one_middle {
        return upper;
    }
    let lower = below.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    lower + (upper - lower) / 2.0
}

pub(super) struct BandOfZone {
    count: u64,
    sum: f64,
    mean: f64,
    squared_distances: f64,
    minimum: f64,
    maximum: f64,
    kept: Option<Vec<f64>>,
    classes: Option<HashMap<u64, u64>>,
    median: Option<f64>,
}

impl BandOfZone {
    pub(super) fn new(keeps_values: bool, counts_classes: bool) -> BandOfZone {
        BandOfZone {
            count: 0,
            sum: 0.0,
            mean: 0.0,
            squared_distances: 0.0,
            minimum: f64::INFINITY,
            maximum: f64::NEG_INFINITY,
            kept: keeps_values.then(Vec::new),
            classes: counts_classes.then(HashMap::new),
            median: None,
        }
    }

    pub(super) fn add(&mut self, values: &[f64]) -> Result<(), String> {
        for value in values.iter().copied().filter(|value| !value.is_nan()) {
            self.count += 1;
            self.sum += value;
            // welford's method, since the sum of the squares of large values loses the digits of small differences
            let distance = value - self.mean;
            self.mean += distance / self.count as f64;
            self.squared_distances += distance * (value - self.mean);
            self.minimum = self.minimum.min(value);
            self.maximum = self.maximum.max(value);
            if let Some(kept) = &mut self.kept {
                kept.push(value);
            }
            if let Some(classes) = &mut self.classes {
                *classes.entry(value.to_bits()).or_default() += 1;
                if classes.len() > MOST_CLASSES {
                    return Err(format!(
                        "it has more than {MOST_CLASSES} different values in one polygon, so it is no raster of classes: leave out most_common"
                    ));
                }
            }
        }
        Ok(())
    }

    pub(super) fn median_search(&self, is_f32: bool) -> Option<MedianSearch> {
        (self.count > 0).then(|| MedianSearch::new(self.count, is_f32))
    }

    pub(super) fn set_median(&mut self, median: f64) {
        self.median = Some(median);
    }

    pub(super) fn finish(&mut self) {
        if self.count > 0
            && let Some(kept) = self.kept.take()
        {
            self.median = Some(median_of(kept));
        }
    }

    fn most_common(&self) -> Option<f64> {
        self.classes
            .as_ref()?
            .iter()
            .map(|(bits, count)| (*count, f64::from_bits(*bits)))
            // the lowest of the values that are equally common
            .max_by(|left, right| left.0.cmp(&right.0).then(right.1.total_cmp(&left.1)))
            .map(|(_, value)| value)
    }

    pub(super) fn value(&self, statistic: Statistic, raster: &CellRaster) -> Option<f64> {
        if statistic == Statistic::Count {
            return Some(self.count as f64);
        }
        if self.count == 0 {
            return None;
        }
        match statistic {
            Statistic::Count => unreachable!("answered above"),
            Statistic::Mean => Some(self.mean),
            Statistic::Minimum => Some(raster.shown(self.minimum)),
            Statistic::Maximum => Some(raster.shown(self.maximum)),
            Statistic::Sum => Some(self.sum),
            Statistic::StandardDeviation => {
                Some((self.squared_distances / self.count as f64).sqrt())
            }
            Statistic::Median => self.median.map(|median| raster.shown(median)),
            Statistic::MostCommon => self.most_common().map(|value| raster.shown(value)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn searched_median(values: &[f64], is_f32: bool) -> f64 {
        let mut search = MedianSearch::new(values.len() as u64, is_f32);
        for _ in 0..MedianSearch::looks(is_f32) {
            search.add(values);
            search.end_look();
        }
        search.median()
    }

    #[test]
    fn both_ways_to_a_median_give_the_middle_value() {
        let odd = [7.5, -3.0, 0.0, 1e30, -1e-30];
        let even = [4.0, -8.0, 2.5, 2.0];
        for (values, median) in [(&odd[..], 0.0), (&even[..], 2.25), (&[9.0][..], 9.0)] {
            assert_eq!(median_of(values.to_vec()), median);
            assert_eq!(searched_median(values, true), median);
            assert_eq!(searched_median(values, false), median);
        }
    }

    #[test]
    fn a_zone_is_summed_up_without_its_missing_cells() {
        let mut band = BandOfZone::new(true, true);
        band.add(&[2.0, 4.0, f64::NAN, 4.0, 4.0]).unwrap();
        band.add(&[5.0, 5.0, 7.0, 9.0]).unwrap();
        band.finish();
        // the textbook example of a population standard deviation of 2
        let deviation = (band.squared_distances / band.count as f64).sqrt();
        assert!((deviation - 2.0).abs() < 1e-12);
        assert_eq!((band.count, band.sum, band.mean), (8, 40.0, 5.0));
        assert_eq!((band.minimum, band.maximum), (2.0, 9.0));
        assert_eq!(band.median, Some(4.5));
        assert_eq!(band.most_common(), Some(4.0));
    }

    #[test]
    fn the_lowest_of_equally_common_classes_is_named() {
        let mut band = BandOfZone::new(false, true);
        band.add(&[3.0, 1.0, 3.0, 1.0, 2.0]).unwrap();
        assert_eq!(band.most_common(), Some(1.0));
    }
}
