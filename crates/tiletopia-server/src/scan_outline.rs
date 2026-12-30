use geoplumb::Crs;
use projicio_core::{Coord3d, Transform};
use serde::{Deserialize, Serialize};

const MOST_CORNERS: usize = 100_000;

type Polygons = Vec<Vec<Vec<[f64; 2]>>>;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Polygons", into = "Polygons")]
pub(crate) struct ScanOutline(Polygons);

impl From<ScanOutline> for Polygons {
    fn from(outline: ScanOutline) -> Self {
        outline.0
    }
}

impl TryFrom<Polygons> for ScanOutline {
    type Error = String;

    fn try_from(polygons: Polygons) -> Result<Self, String> {
        const FEWEST_POSITIONS: usize = 4;
        if polygons.is_empty() || polygons.iter().any(Vec::is_empty) {
            return Err("the outline has no polygon".to_string());
        }
        let is_open =
            |ring: &Vec<[f64; 2]>| ring.len() < FEWEST_POSITIONS || ring.first() != ring.last();
        if polygons.iter().flatten().any(is_open) {
            return Err(
                "a ring of the outline takes at least four positions, and the last one is the first again"
                    .to_string(),
            );
        }
        let corners: usize = polygons.iter().flatten().map(Vec::len).sum();
        if corners > MOST_CORNERS {
            return Err(format!(
                "the outline has {corners} corners, and {MOST_CORNERS} are the most: simplify it or use fewer polygons"
            ));
        }
        if let Some([x, y]) = polygons
            .iter()
            .flatten()
            .flatten()
            .find(|[x, y]| !(x.abs() <= 180.0 && y.abs() <= 90.0))
        {
            return Err(format!(
                "[{x}, {y}] of the outline is not a longitude from -180 to 180 and a latitude from -90 to 90"
            ));
        }
        // UTM and other systems of one country place corners further away wrong or not at all
        const WIDEST_DEGREES: f64 = 60.0;
        let width_along = |axis: usize| {
            let values = polygons
                .iter()
                .flatten()
                .flatten()
                .map(|corner| corner[axis]);
            let (low, high) = values
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), value| {
                    (low.min(value), high.max(value))
                });
            high - low
        };
        if width_along(0).max(width_along(1)) > WIDEST_DEGREES {
            return Err(format!(
                "the outline is more than {WIDEST_DEGREES} degrees wide or high: draw a smaller one around the scan"
            ));
        }
        Ok(Self(polygons))
    }
}

fn degrees_between([from, to]: [[f64; 2]; 2]) -> f64 {
    (to[0] - from[0]).hypot(to[1] - from[1])
}

fn sides(ring: &[[f64; 2]]) -> impl Iterator<Item = [[f64; 2]; 2]> {
    ring.windows(2).map(|side| [side[0], side[1]])
}

impl ScanOutline {
    pub(crate) fn in_crs(&self, crs: &Crs) -> Result<Polygons, String> {
        // sides are straight in longitude and latitude, and 0.001 degrees of one bend by less than a millimetre in another crs
        const LONGEST_SIDE_DEGREES: f64 = 0.001;
        let failed = |error: &dyn std::fmt::Display| {
            format!("the outline cannot be laid over the scan: {error}")
        };
        let transform = Transform::new(&Crs::wgs84().transform_input(), &crs.transform_input())
            .map_err(|error| failed(&error))?;
        let all_degrees: f64 = self
            .0
            .iter()
            .flatten()
            .flat_map(|ring| sides(ring))
            .map(degrees_between)
            .sum();
        let longest_side = LONGEST_SIDE_DEGREES.max(all_degrees / MOST_CORNERS as f64);
        let place = |[longitude, latitude]: [f64; 2]| {
            let placed = transform
                .convert(Coord3d::new(longitude, latitude, 0.0))
                .map_err(|error| failed(&error))?;
            Ok([placed.x, placed.y])
        };
        let ring_in_crs = |ring: &Vec<[f64; 2]>| {
            sides(ring)
                .flat_map(|[from, to]| {
                    let parts = (degrees_between([from, to]) / longest_side).ceil().max(1.0);
                    (0..parts as usize).map(move |part| {
                        let share = part as f64 / parts;
                        [0, 1].map(|axis| from[axis] + share * (to[axis] - from[axis]))
                    })
                })
                .map(place)
                .collect::<Result<Vec<_>, String>>()
        };
        self.0
            .iter()
            .map(|rings| rings.iter().map(ring_in_crs).collect())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_sides_follow_the_parallel() {
        let ring = vec![[7.0, 47.0], [8.0, 47.0], [8.0, 47.5], [7.0, 47.0]];
        let outline = ScanOutline::try_from(vec![vec![ring]]).unwrap();
        let placed = outline.in_crs(&Crs::from_epsg(32632).unwrap()).unwrap();
        let ring = &placed[0][0];
        let halfway = Transform::new("EPSG:4326", "EPSG:32632")
            .unwrap()
            .convert(Coord3d::new(7.5, 47.0, 0.0))
            .unwrap();
        // the straight line between the two corners is 160 metres away
        let nearest = ring
            .iter()
            .map(|[x, y]| (x - halfway.x).hypot(y - halfway.y))
            .fold(f64::INFINITY, f64::min);
        assert!(nearest < 0.001, "{nearest}");
    }

    #[test]
    fn an_outline_that_is_no_area_on_the_earth_is_refused() {
        let reason = |json: &str| {
            serde_json::from_str::<ScanOutline>(json)
                .unwrap_err()
                .to_string()
        };
        assert!(reason("[]").contains("no polygon"));
        assert!(reason("[[[[0,0],[1,0],[1,1],[0,1]]]]").contains("the first again"));
        assert!(reason("[[[[0,0],[1,0],[2600000,1],[0,0]]]]").contains("not a longitude"));
    }
}
