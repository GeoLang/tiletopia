use std::cmp::Ordering;

use nubis_core::{PointCloud, VariogramBin, VariogramModel, empirical_variogram};
use rayon::prelude::*;
use serde::Serialize;

const LAGS: usize = 15;
// a variogram model has three unknowns
const FEWEST_LAGS: usize = 3;
const LINE_STEPS: usize = 60;

#[derive(Debug, Clone, Copy, Serialize)]
pub(crate) struct VariogramLag {
    distance: f64,
    semivariance: f64,
    pairs: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct VariogramSummary {
    model: &'static str,
    nugget: f64,
    sill: f64,
    range: f64,
    lags: Vec<VariogramLag>,
    line: Vec<[f64; 2]>,
}

#[derive(Clone)]
pub(crate) struct Variogram {
    lags: Vec<VariogramBin>,
    longest_lag: f64,
    model: VariogramModel,
}

struct ModelParts {
    name: &'static str,
    nugget: f64,
    // nubis calls the part above the nugget the sill
    rise: f64,
    range: f64,
}

fn parts(model: &VariogramModel) -> ModelParts {
    let (name, nugget, rise, range) = match *model {
        VariogramModel::Spherical {
            nugget,
            sill,
            range,
        } => ("spherical", nugget, sill, range),
        VariogramModel::Exponential {
            nugget,
            sill,
            range,
        } => ("exponential", nugget, sill, range),
        VariogramModel::Gaussian {
            nugget,
            sill,
            range,
        } => ("gaussian", nugget, sill, range),
    };
    ModelParts {
        name,
        nugget,
        rise,
        range,
    }
}

fn squared_error(lags: &[VariogramBin], model: &VariogramModel) -> f64 {
    lags.iter()
        .map(|lag| {
            let error = lag.semivariance - model.evaluate(lag.lag);
            lag.count as f64 / lag.lag.powi(2) * error.powi(2)
        })
        .sum()
}

impl Variogram {
    pub(crate) fn fitted_to(points: &PointCloud) -> Result<Variogram, String> {
        let (low, high) = points.bounds().ok_or("there are no points")?;
        // pairs further apart than a third of the diagonal come from the edges only
        let longest_lag = low.distance_2d(&high) / 3.0;
        let lags = empirical_variogram(points, LAGS, longest_lag);
        if lags.len() < FEWEST_LAGS {
            return Err(format!(
                "Kriging compares points that are close to each other, and too few are closer than {longest_lag:.0} m. Use inverse distance or the spline."
            ));
        }
        if lags.iter().all(|lag| lag.semivariance == 0.0) {
            return Err(format!(
                "All points closer than {longest_lag:.0} m to each other have equal values, so kriging finds no change over distance. Use inverse distance or the spline."
            ));
        }
        // a gaussian model without a nugget has a kriging matrix that is numerically singular
        let model = [
            VariogramModel::fit_spherical(&lags),
            VariogramModel::fit_exponential(&lags),
        ]
        .into_iter()
        .min_by(|a, b| {
            squared_error(&lags, a)
                .partial_cmp(&squared_error(&lags, b))
                .unwrap_or(Ordering::Equal)
        })
        .expect("two models are fitted");
        Ok(Variogram {
            lags,
            longest_lag,
            model,
        })
    }

    // the limit towards distance 0 at a sample, so a cell on top of one is no spike
    fn covariance(&self, distance: f64) -> f64 {
        let ModelParts { nugget, rise, .. } = parts(&self.model);
        if distance == 0.0 {
            rise
        } else {
            nugget + rise - self.model.evaluate(distance)
        }
    }

    fn sill(&self) -> f64 {
        let ModelParts { nugget, rise, .. } = parts(&self.model);
        nugget + rise
    }

    pub(crate) fn summary(&self) -> VariogramSummary {
        let ModelParts {
            name,
            nugget,
            range,
            ..
        } = parts(&self.model);
        let line = (0..=LINE_STEPS)
            .map(|step| self.longest_lag * step as f64 / LINE_STEPS as f64)
            .map(|distance| [distance, self.sill() - self.covariance(distance)])
            .collect();
        VariogramSummary {
            model: name,
            nugget,
            sill: self.sill(),
            range,
            lags: self
                .lags
                .iter()
                .map(|lag| VariogramLag {
                    distance: lag.lag,
                    semivariance: lag.semivariance,
                    pairs: lag.count,
                })
                .collect(),
            line,
        }
    }
}

fn dot(a: &[f64], b: &[f64]) -> f64 {
    const LANES: usize = 8;
    let (a_lanes, a_rest) = a.as_chunks::<LANES>();
    let (b_lanes, b_rest) = b.as_chunks::<LANES>();
    let mut sums = [0.0; LANES];
    for (a, b) in a_lanes.iter().zip(b_lanes) {
        for lane in 0..LANES {
            sums[lane] += a[lane] * b[lane];
        }
    }
    let rest: f64 = a_rest.iter().zip(b_rest).map(|(a, b)| a * b).sum();
    sums.iter().sum::<f64>() + rest
}

// columns solved at once, wider than any vector register
pub(crate) const BATCH: usize = 16;

struct Cholesky {
    entries: Vec<f64>,
    size: usize,
}

impl Cholesky {
    fn factor(mut entries: Vec<f64>, size: usize) -> Option<Cholesky> {
        for row in 0..size {
            let (above, below) = entries.split_at_mut(row * size);
            let current = &mut below[..size];
            for column in 0..row {
                let pivot_row = &above[column * size..(column + 1) * size];
                let product = dot(&current[..column], &pivot_row[..column]);
                current[column] = (current[column] - product) / pivot_row[column];
            }
            let pivot = current[row] - dot(&current[..row], &current[..row]);
            if pivot.is_nan() || pivot <= 0.0 {
                return None;
            }
            current[row] = pivot.sqrt();
        }
        Some(Cholesky { entries, size })
    }

    fn row(&self, row: usize) -> &[f64] {
        &self.entries[row * self.size..][..=row]
    }

    fn solve(&self, mut values: Vec<f64>) -> Vec<f64> {
        for row in 0..self.size {
            let (diagonal, factors) = self.row(row).split_last().expect("a row has its diagonal");
            values[row] = (values[row] - dot(factors, &values[..row])) / diagonal;
        }
        for row in (0..self.size).rev() {
            let (diagonal, factors) = self.row(row).split_last().expect("a row has its diagonal");
            let solved = values[row] / diagonal;
            values[row] = solved;
            for (value, factor) in values[..row].iter_mut().zip(factors) {
                *value -= solved * factor;
            }
        }
        values
    }

    // the squared lengths of the solutions of L y = b, b being a column of the batch
    fn squared_lengths(&self, mut batch: Vec<[f64; BATCH]>) -> [f64; BATCH] {
        let mut lengths = [0.0; BATCH];
        for row in 0..self.size {
            let (diagonal, factors) = self.row(row).split_last().expect("a row has its diagonal");
            let (solved, rest) = batch.split_at_mut(row);
            let mut values = rest[0];
            for (factor, solved) in factors.iter().zip(solved) {
                for lane in 0..BATCH {
                    values[lane] -= factor * solved[lane];
                }
            }
            for lane in 0..BATCH {
                values[lane] /= diagonal;
                lengths[lane] += values[lane] * values[lane];
            }
            rest[0] = values;
        }
        lengths
    }
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

pub(crate) struct Kriging {
    pub(crate) variogram: Variogram,
    places: Vec<[f64; 2]>,
    factor: Cholesky,
    mean: f64,
    weights: Vec<f64>,
    // the solution for a right hand side of ones, and its sum
    ones: Vec<f64>,
    ones_sum: f64,
}

impl Kriging {
    pub(crate) fn of(points: &PointCloud) -> Result<Kriging, String> {
        Kriging::with_variogram(points, Variogram::fitted_to(points)?)
    }

    fn with_variogram(points: &PointCloud, variogram: Variogram) -> Result<Kriging, String> {
        let places: Vec<[f64; 2]> = points.points().iter().map(|p| [p.x, p.y]).collect();
        let size = places.len();
        let mut entries = vec![0.0; size * size];
        for row in 0..size {
            for column in 0..row {
                entries[row * size + column] =
                    variogram.covariance(distance(places[row], places[column]));
            }
            entries[row * size + row] = variogram.sill();
        }
        let factor = Cholesky::factor(entries, size).ok_or(
            "The kriging equations have no stable solution for these points. Use inverse distance or the spline.",
        )?;
        let ones = factor.solve(vec![1.0; size]);
        let ones_sum: f64 = ones.iter().sum();
        let values: Vec<f64> = points.points().iter().map(|point| point.z).collect();
        let mean = dot(&ones, &values) / ones_sum;
        let weights = factor.solve(values.iter().map(|value| value - mean).collect());
        Ok(Kriging {
            variogram,
            places,
            factor,
            mean,
            weights,
            ones,
            ones_sum,
        })
    }

    pub(crate) fn estimate(&self, place: [f64; 2]) -> f64 {
        self.places
            .iter()
            .zip(&self.weights)
            .fold(self.mean, |sum, (sample, weight)| {
                sum + weight * self.variogram.covariance(distance(*sample, place))
            })
    }

    pub(crate) fn variances(&self, places: &[[f64; 2]; BATCH]) -> [f64; BATCH] {
        let covariances: Vec<[f64; BATCH]> = self
            .places
            .iter()
            .map(|sample| places.map(|place| self.variogram.covariance(distance(*sample, place))))
            .collect();
        let mut missing = [1.0; BATCH];
        for (one, covariances) in self.ones.iter().zip(&covariances) {
            for lane in 0..BATCH {
                missing[lane] -= one * covariances[lane];
            }
        }
        let explained = self.factor.squared_lengths(covariances);
        std::array::from_fn(|lane| {
            self.variogram.sill() - explained[lane] + missing[lane].powi(2) / self.ones_sum
        })
    }

    // Dubrule 1983, Cross validation of kriging in a unique neighborhood
    pub(crate) fn leave_one_out_errors(&self) -> Vec<f64> {
        let size = self.places.len();
        let first_points: Vec<usize> = (0..size).step_by(BATCH).collect();
        let inverse_diagonal: Vec<f64> = first_points
            .into_par_iter()
            .flat_map_iter(|first| {
                let mut units = vec![[0.0; BATCH]; size];
                let count = BATCH.min(size - first);
                for lane in 0..count {
                    units[first + lane][lane] = 1.0;
                }
                self.factor.squared_lengths(units).into_iter().take(count)
            })
            .collect();
        (0..size)
            .map(|point| {
                let constrained =
                    inverse_diagonal[point] - self.ones[point].powi(2) / self.ones_sum;
                -self.weights[point] / constrained
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use nubis_core::Point3;

    use super::*;

    fn spherical(nugget: f64, sill: f64, range: f64) -> Variogram {
        Variogram {
            lags: Vec::new(),
            longest_lag: range,
            model: VariogramModel::Spherical {
                nugget,
                sill,
                range,
            },
        }
    }

    fn kriged(points: &[Point3], variogram: Variogram) -> Kriging {
        let points = PointCloud::from_points(points.to_vec());
        Kriging::with_variogram(&points, variogram).unwrap()
    }

    fn hills(count: usize) -> Vec<Point3> {
        (0..count)
            .map(|index| {
                let x = (index * 377 % 1000) as f64;
                let y = (index * 611 % 991) as f64;
                Point3::new(x, y, 50.0 + 20.0 * (x / 150.0).sin() + 0.02 * y)
            })
            .collect()
    }

    #[test]
    fn the_middle_of_two_samples_has_their_mean_and_the_variance_worked_out_by_hand() {
        let samples = [Point3::new(0.0, 0.0, 10.0), Point3::new(10.0, 0.0, 20.0)];
        let kriging = kriged(&samples, spherical(0.0, 1.0, 20.0));
        assert!((kriging.estimate([5.0, 0.0]) - 15.0).abs() < 1e-12);
        assert!((kriging.estimate([10.0, 0.0]) - 20.0).abs() < 1e-12);
        // semivariances of 0.3671875 over 5 m and 0.6875 over 10 m
        let variance = 2.0 * 0.367_187_5 - 0.5 * 0.6875;
        let mut places = [[5.0, 0.0]; BATCH];
        places[1] = [0.0, 0.0];
        let variances = kriging.variances(&places);
        assert!((variances[0] - variance).abs() < 1e-12, "{variances:?}");
        assert!(variances[1].abs() < 1e-12, "{variances:?}");
        let errors = kriging.leave_one_out_errors();
        assert!((errors[0] - 10.0).abs() < 1e-12, "{errors:?}");
        assert!((errors[1] + 10.0).abs() < 1e-12, "{errors:?}");
    }

    #[test]
    fn a_leave_one_out_error_is_that_of_kriging_without_the_point() {
        let samples = hills(41);
        let variogram = spherical(3.0, 200.0, 600.0);
        let errors = kriged(&samples, variogram.clone()).leave_one_out_errors();
        assert_eq!(errors.len(), samples.len());
        for (left_out, error) in errors.iter().enumerate() {
            let mut others = samples.clone();
            let sample = others.remove(left_out);
            let estimate = kriged(&others, variogram.clone()).estimate([sample.x, sample.y]);
            assert!((estimate - sample.z - error).abs() < 1e-8, "{left_out}");
        }
    }

    #[test]
    fn the_fitted_line_starts_at_the_nugget_and_ends_near_the_last_lags() {
        let mut samples = hills(300);
        // values spread evenly over 20 add 33 to the semivariance of any two points
        for (index, sample) in samples.iter_mut().enumerate() {
            sample.z = 0.2 * sample.z + (index * index * 7919 % 101) as f64 / 5.0;
        }
        let variogram = Variogram::fitted_to(&PointCloud::from_points(samples)).unwrap();
        let summary = variogram.summary();
        assert!((20.0..45.0).contains(&summary.nugget), "{}", summary.nugget);
        let [start, semivariance_at_start] = summary.line[0];
        assert_eq!(start, 0.0);
        assert!((semivariance_at_start - summary.nugget).abs() < 1e-9);
        let [distance, semivariance] = summary.line[LINE_STEPS];
        let last = summary.lags.last().unwrap();
        assert!(distance > last.distance);
        assert!((semivariance / last.semivariance - 1.0).abs() < 0.3);
    }

    #[test]
    fn values_that_change_only_between_groups_are_refused() {
        let refusal = |spacing: f64| {
            let group = |x: f64, value: f64| {
                (0..6).map(move |step| {
                    Point3::new(x + spacing * step as f64, (step * step) as f64, value)
                })
            };
            let samples = group(0.0, 1.0).chain(group(1000.0, 5.0)).collect();
            Variogram::fitted_to(&PointCloud::from_points(samples)).err()
        };
        assert!(refusal(1.0).is_some_and(|reason| reason.contains("too few are closer")));
        assert!(refusal(20.0).is_some_and(|reason| reason.contains("have equal values")));
    }
}
