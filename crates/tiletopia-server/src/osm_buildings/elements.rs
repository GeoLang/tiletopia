use std::collections::{BTreeMap, HashMap, HashSet};

use geo::{Area, BooleanOps, BoundingRect, Contains, InteriorPoint, LineString, Polygon};
use serde::{Deserialize, Serialize};

pub(super) type Tags = BTreeMap<String, String>;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum ElementType {
    Way,
    Relation,
}

impl ElementType {
    pub(super) fn name(self) -> &'static str {
        match self {
            ElementType::Way => "way",
            ElementType::Relation => "relation",
        }
    }
}

#[derive(Default)]
pub(super) struct OsmWay {
    pub nodes: Vec<i64>,
    pub tags: Tags,
}

pub(super) struct WayMember {
    pub way_id: i64,
    pub is_inner: bool,
}

pub(super) struct OsmRelation {
    pub id: i64,
    pub members: Vec<WayMember>,
    pub tags: Tags,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Footprint {
    // longitude and latitude, first corner not repeated, outer rings counter-clockwise and holes clockwise
    pub outer: Vec<[f64; 2]>,
    pub holes: Vec<Vec<[f64; 2]>>,
}

impl Footprint {
    fn polygon(&self) -> Polygon<f64> {
        let line = |ring: &Vec<[f64; 2]>| LineString::from(ring.clone());
        Polygon::new(line(&self.outer), self.holes.iter().map(line).collect())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AreaElement {
    pub element_type: ElementType,
    pub id: i64,
    pub tags: Tags,
    pub footprints: Vec<Footprint>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Building {
    pub outline: AreaElement,
    pub outline_is_drawn: bool,
    pub parts: Vec<AreaElement>,
}

impl Building {
    pub(super) fn outer_corners(&self) -> impl Iterator<Item = [f64; 2]> {
        self.outline
            .footprints
            .iter()
            .flat_map(|footprint| footprint.outer.iter().copied())
    }

    pub(super) fn centre(&self) -> [f64; 2] {
        let [longitudes, latitudes, count] = self
            .outer_corners()
            .fold([0.0, 0.0, 0.0], |sum, [longitude, latitude]| {
                [sum[0] + longitude, sum[1] + latitude, sum[2] + 1.0]
            });
        [longitudes / count, latitudes / count]
    }
}

fn has_value(tags: &Tags, key: &str) -> bool {
    tags.get(key).is_some_and(|value| value != "no")
}

pub(super) fn is_building_area(tags: &Tags) -> bool {
    has_value(tags, "building") || has_value(tags, "building:part")
}

pub(super) struct AreaElements {
    pub elements: Vec<AreaElement>,
    // an extract cut to a box has relations whose member ways, and ways whose nodes, lie outside it
    pub missing_references: usize,
}

pub(super) fn area_elements(
    ways: &HashMap<i64, OsmWay>,
    relations: &[OsmRelation],
    position: impl Fn(i64) -> Option<[f64; 2]>,
) -> AreaElements {
    let positions =
        |nodes: &[i64]| -> Option<Vec<[f64; 2]>> { nodes.iter().map(|&id| position(id)).collect() };
    let mut elements = Vec::new();
    let mut missing_references = 0;
    let mut outer_ways_of_relations = HashSet::new();
    for relation in relations {
        let mut outers = Vec::new();
        let mut inners = Vec::new();
        let mut is_whole = true;
        for member in &relation.members {
            match ways.get(&member.way_id) {
                Some(way) if member.is_inner => inners.push(way.nodes.as_slice()),
                Some(way) => outers.push(way.nodes.as_slice()),
                None => is_whole = false,
            }
        }
        let read_rings = |segments| -> Option<Vec<Vec<[f64; 2]>>> {
            closed_rings(segments)
                .iter()
                .map(|ring| positions(ring))
                .collect()
        };
        let (true, Some(outer_rings), Some(inner_rings)) =
            (is_whole, read_rings(outers), read_rings(inners))
        else {
            missing_references += 1;
            continue;
        };
        let footprints = footprints(outer_rings, inner_rings);
        if footprints.is_empty() {
            continue;
        }
        // older multipolygons repeat the building tag on their outer ways
        if has_value(&relation.tags, "building") {
            outer_ways_of_relations.extend(
                relation
                    .members
                    .iter()
                    .filter(|member| !member.is_inner)
                    .map(|member| member.way_id),
            );
        }
        elements.push(AreaElement {
            element_type: ElementType::Relation,
            id: relation.id,
            tags: relation.tags.clone(),
            footprints,
        });
    }
    let mut way_ids: Vec<i64> = ways.keys().copied().collect();
    way_ids.sort_unstable();
    for id in way_ids {
        let way = &ways[&id];
        // openstreetmap has unclosed building ways, which are not areas
        let is_closed = way.nodes.len() >= 4 && way.nodes.first() == way.nodes.last();
        let repeats_relation =
            has_value(&way.tags, "building") && outer_ways_of_relations.contains(&id);
        if !is_closed || !is_building_area(&way.tags) || repeats_relation {
            continue;
        }
        let Some(ring) = positions(&way.nodes[1..]) else {
            missing_references += 1;
            continue;
        };
        let footprints = footprints(vec![ring], Vec::new());
        if footprints.is_empty() {
            continue;
        }
        elements.push(AreaElement {
            element_type: ElementType::Way,
            id,
            tags: way.tags.clone(),
            footprints,
        });
    }
    AreaElements {
        elements,
        missing_references,
    }
}

fn closed_rings(mut segments: Vec<&[i64]>) -> Vec<Vec<i64>> {
    let mut rings = Vec::new();
    while let Some(first) = segments.pop() {
        let mut ring = first.to_vec();
        while ring.len() < 2 || ring.first() != ring.last() {
            let Some(end) = ring.last().copied() else {
                break;
            };
            let Some(next) = segments
                .iter()
                .position(|segment| segment.first() == Some(&end) || segment.last() == Some(&end))
            else {
                break;
            };
            let segment = segments.swap_remove(next);
            if segment.first() == Some(&end) {
                ring.extend(&segment[1..]);
            } else {
                ring.extend(segment.iter().rev().skip(1));
            }
        }
        if ring.len() >= 4 && ring.first() == ring.last() {
            ring.pop();
            rings.push(ring);
        }
    }
    rings
}

fn signed_area(ring: &[[f64; 2]]) -> f64 {
    let [origin_x, origin_y] = ring[0];
    let twice_area: f64 = ring
        .iter()
        .zip(ring.iter().cycle().skip(1))
        .map(|(here, next)| {
            (here[0] - origin_x) * (next[1] - origin_y)
                - (next[0] - origin_x) * (here[1] - origin_y)
        })
        .sum();
    twice_area * 0.5
}

fn footprints(outer_rings: Vec<Vec<[f64; 2]>>, inner_rings: Vec<Vec<[f64; 2]>>) -> Vec<Footprint> {
    let wound = |mut ring: Vec<[f64; 2]>, counter_clockwise: bool| {
        let area = signed_area(&ring);
        if (area > 0.0) != counter_clockwise {
            ring.reverse();
        }
        (area != 0.0).then_some(ring)
    };
    let mut footprints: Vec<Footprint> = outer_rings
        .into_iter()
        .filter_map(|ring| wound(ring, true))
        .map(|outer| Footprint {
            outer,
            holes: Vec::new(),
        })
        .collect();
    let outlines: Vec<Polygon<f64>> = footprints.iter().map(Footprint::polygon).collect();
    for hole in inner_rings
        .into_iter()
        .filter_map(|ring| wound(ring, false))
    {
        let Some(inside) =
            Polygon::new(LineString::from(hole.clone()), Vec::new()).interior_point()
        else {
            continue;
        };
        if let Some(holder) = outlines
            .iter()
            .position(|outline| outline.contains(&inside))
        {
            footprints[holder].holes.push(hole);
        }
    }
    footprints
}

const GRID_CELLS_PER_DEGREE: f64 = 200.0;

fn grid_cell([longitude, latitude]: [f64; 2]) -> [i32; 2] {
    [longitude, latitude].map(|degrees| (degrees * GRID_CELLS_PER_DEGREE).floor() as i32)
}

pub(super) fn buildings(elements: Vec<AreaElement>) -> Vec<Building> {
    let (outlines, parts): (Vec<AreaElement>, Vec<AreaElement>) = elements
        .into_iter()
        .partition(|element| has_value(&element.tags, "building"));
    let part_points: Vec<_> = parts
        .iter()
        .map(|part| part.footprints[0].polygon().interior_point())
        .collect();
    let cells_with_parts: HashSet<[i32; 2]> = part_points
        .iter()
        .flatten()
        .map(|point| grid_cell([point.x(), point.y()]))
        .collect();
    let mut outlines_by_cell = HashMap::<[i32; 2], Vec<(usize, Polygon<f64>)>>::new();
    for (index, outline) in outlines.iter().enumerate() {
        for polygon in outline.footprints.iter().map(Footprint::polygon) {
            let bounds = polygon.bounding_rect().expect("a footprint has corners");
            let [west, south] = grid_cell([bounds.min().x, bounds.min().y]);
            let [east, north] = grid_cell([bounds.max().x, bounds.max().y]);
            for cell in (west..=east).flat_map(|x| (south..=north).map(move |y| [x, y])) {
                if cells_with_parts.contains(&cell) {
                    outlines_by_cell
                        .entry(cell)
                        .or_default()
                        .push((index, polygon.clone()));
                }
            }
        }
    }
    let mut buildings: Vec<Building> = outlines
        .into_iter()
        .map(|outline| Building {
            outline,
            outline_is_drawn: true,
            parts: Vec::new(),
        })
        .collect();
    let mut with_parts = HashSet::new();
    for (part, point) in parts.into_iter().zip(part_points) {
        let smallest_holder = point.and_then(|point| {
            outlines_by_cell
                .get(&grid_cell([point.x(), point.y()]))?
                .iter()
                .filter(|(_, outline)| outline.contains(&point))
                .min_by(|(_, a), (_, b)| a.unsigned_area().total_cmp(&b.unsigned_area()))
                .map(|(index, _)| *index)
        });
        match smallest_holder {
            Some(index) => {
                buildings[index].parts.push(part);
                with_parts.insert(index);
            }
            None => buildings.push(Building {
                outline: part,
                outline_is_drawn: true,
                parts: Vec::new(),
            }),
        }
    }
    for index in with_parts {
        let building = &mut buildings[index];
        building.outline_is_drawn = !parts_replace_outline(building);
    }
    buildings
}

// 16 % of the Berlin buildings with parts have parts over less than half of their outline, such as one chimney
const REPLACING_SHARE: f64 = 0.5;

fn parts_replace_outline(building: &Building) -> bool {
    let polygons = |element: &AreaElement| -> Vec<Polygon<f64>> {
        element.footprints.iter().map(Footprint::polygon).collect()
    };
    let outline = geo::unary_union(&polygons(&building.outline));
    let parts: Vec<Polygon<f64>> = building.parts.iter().flat_map(polygons).collect();
    let covered = geo::unary_union(&parts).intersection(&outline);
    covered.unsigned_area() >= REPLACING_SHARE * outline.unsigned_area()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    // node ids 1 to 99 sit on a 10 by 10 grid of 0.0001 degrees
    fn grid_position(id: i64) -> Option<[f64; 2]> {
        (id < 100).then_some({
            [
                7.0 + (id % 10) as f64 * 1e-4,
                46.0 + (id / 10) as f64 * 1e-4,
            ]
        })
    }

    fn way(nodes: &[i64], pairs: &[(&str, &str)]) -> OsmWay {
        OsmWay {
            nodes: nodes.to_vec(),
            tags: tags(pairs),
        }
    }

    fn courtyard_relation() -> OsmRelation {
        let member = |way_id, is_inner| WayMember { way_id, is_inner };
        OsmRelation {
            id: 9,
            members: vec![member(1, false), member(2, false), member(3, true)],
            tags: tags(&[("type", "multipolygon"), ("building", "yes")]),
        }
    }

    #[test]
    fn a_relation_joins_its_outer_ways_and_keeps_its_courtyard() {
        let ways = HashMap::from([
            (1, way(&[11, 18, 88], &[("building", "yes")])),
            (2, way(&[11, 81, 88], &[])),
            (3, way(&[33, 36, 66, 63, 33], &[])),
        ]);
        let read = area_elements(&ways, &[courtyard_relation()], grid_position);
        assert_eq!(read.missing_references, 0);
        assert_eq!(read.elements.len(), 1);
        let element = &read.elements[0];
        assert_eq!(
            (element.element_type, element.id),
            (ElementType::Relation, 9)
        );
        let footprint = &element.footprints[0];
        assert_eq!(footprint.outer.len(), 4);
        assert!((signed_area(&footprint.outer) - 49e-8).abs() < 1e-12);
        assert_eq!(footprint.holes.len(), 1);
        assert!((signed_area(&footprint.holes[0]) + 9e-8).abs() < 1e-12);
    }

    #[test]
    fn a_part_that_is_also_the_outer_way_of_its_building_is_kept() {
        let ways = HashMap::from([(1, way(&[11, 18, 88, 11], &[("building:part", "yes")]))]);
        let relation = OsmRelation {
            members: vec![WayMember {
                way_id: 1,
                is_inner: false,
            }],
            ..courtyard_relation()
        };
        let read = buildings(area_elements(&ways, &[relation], grid_position).elements);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].outline.id, 9);
        assert_eq!(read[0].parts[0].id, 1);
    }

    #[test]
    fn an_area_naming_an_absent_way_or_node_is_counted_and_left_out() {
        let ways = HashMap::from([
            (1, way(&[11, 18, 88], &[])),
            (4, way(&[11, 12, 500, 11], &[("building", "yes")])),
        ]);
        let read = area_elements(&ways, &[courtyard_relation()], grid_position);
        assert!(read.elements.is_empty());
        assert_eq!(read.missing_references, 2);
    }

    fn building_with_part(part_nodes: &[i64]) -> Vec<Building> {
        let ways = HashMap::from([
            (1, way(&[11, 18, 88, 81, 11], &[("building", "yes")])),
            (2, way(part_nodes, &[("building:part", "yes")])),
        ]);
        buildings(area_elements(&ways, &[], grid_position).elements)
    }

    #[test]
    fn parts_replace_the_outline_they_mostly_cover() {
        let covered = building_with_part(&[11, 18, 68, 61, 11]);
        assert_eq!(covered.len(), 1);
        assert_eq!(covered[0].parts.len(), 1);
        assert!(!covered[0].outline_is_drawn);

        let chimney = building_with_part(&[33, 34, 44, 43, 33]);
        assert_eq!(chimney.len(), 1);
        assert_eq!(chimney[0].parts.len(), 1);
        assert!(chimney[0].outline_is_drawn);
    }

    #[test]
    fn a_part_outside_every_building_stands_alone() {
        let apart = building_with_part(&[90, 80, 91, 90]);
        let ids: Vec<i64> = apart.iter().map(|building| building.outline.id).collect();
        assert_eq!(ids, [1, 2]);
        assert!(apart[1].outline_is_drawn);
    }
}
