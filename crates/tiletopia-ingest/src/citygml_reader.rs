//! CityGML mesh reader.

use crate::{IngestError, MeshData};
use quick_xml::Reader;
use quick_xml::events::Event;
use std::path::Path;

#[derive(Default)]
struct CityPolygon {
    level_of_detail: Option<u8>,
    rings: Vec<Vec<[f64; 3]>>,
}

#[derive(Clone, Copy, PartialEq)]
enum ElementKind {
    Member,
    CityObject,
    Other,
}

fn element_kind(name: &[u8], parent: Option<ElementKind>) -> ElementKind {
    match name {
        b"BuildingPart" | b"BridgePart" | b"TunnelPart" => ElementKind::CityObject,
        b"cityObjectMember" | b"featureMember" | b"featureMembers" => ElementKind::Member,
        _ if parent == Some(ElementKind::Member) => ElementKind::CityObject,
        _ => ElementKind::Other,
    }
}

#[derive(Default)]
struct Triangles {
    positions: Vec<[f64; 3]>,
    indices: Vec<u32>,
    skipped_polygons: usize,
}

fn level_of_detail(element: &[u8]) -> Option<u8> {
    // CityGML names geometry properties lod0FootPrint, lod2Solid and lod3MultiSurface
    let digit = element.strip_prefix(b"lod")?.first()?;
    digit.is_ascii_digit().then(|| digit - b'0')
}

fn ring_corners(text: &str) -> Result<Vec<[f64; 3]>, IngestError> {
    let numbers = text
        .split_whitespace()
        .map(|number| {
            let value = number.parse::<f64>().ok().filter(|value| value.is_finite());
            value.ok_or_else(|| {
                IngestError::ParseError(format!("CityGML: {number} is not a coordinate"))
            })
        })
        .collect::<Result<Vec<f64>, IngestError>>()?;
    let (corners, rest) = numbers.as_chunks::<3>();
    if !rest.is_empty() {
        return Err(IngestError::ParseError(format!(
            "CityGML: a ring has {} numbers, which are not x y z corners",
            numbers.len()
        )));
    }
    let mut corners = corners.to_vec();
    // a GML ring ends with its first corner again
    if corners.len() > 1 && corners.first() == corners.last() {
        corners.pop();
    }
    Ok(corners)
}

fn ring_normal(corners: &[[f64; 3]]) -> [f64; 3] {
    let origin = corners[0];
    let mut normal = [0.0; 3];
    for (index, corner) in corners.iter().enumerate() {
        let next = corners[(index + 1) % corners.len()];
        let here: [f64; 3] = std::array::from_fn(|axis| corner[axis] - origin[axis]);
        let there: [f64; 3] = std::array::from_fn(|axis| next[axis] - origin[axis]);
        for (axis, component) in normal.iter_mut().enumerate() {
            let (second, third) = ((axis + 1) % 3, (axis + 2) % 3);
            *component += (here[second] - there[second]) * (here[third] + there[third]);
        }
    }
    normal
}

impl Triangles {
    fn add_highest_level(&mut self, city_object: Vec<CityPolygon>) {
        let highest = city_object
            .iter()
            .map(|polygon| polygon.level_of_detail)
            .max()
            .flatten();
        for polygon in city_object {
            if polygon.level_of_detail == highest {
                self.add_polygon(polygon.rings);
            }
        }
    }

    fn add_polygon(&mut self, mut rings: Vec<Vec<[f64; 3]>>) {
        const FEWEST_CORNERS: usize = 3;
        let Some(exterior) = rings.first().filter(|ring| ring.len() >= FEWEST_CORNERS) else {
            self.skipped_polygons += 1;
            return;
        };
        let origin = exterior[0];
        let normal = ring_normal(exterior);
        let steepest = [1, 2].into_iter().fold(0usize, |steepest, axis| {
            match normal[axis].abs() > normal[steepest].abs() {
                true => axis,
                false => steepest,
            }
        });
        if normal[steepest] == 0.0 {
            self.skipped_polygons += 1;
            return;
        }
        rings.retain(|ring| ring.len() >= FEWEST_CORNERS);

        let (across, along) = ((steepest + 1) % 3, (steepest + 2) % 3);
        let corners = rings.concat();
        let plan: Vec<[f64; 2]> = corners
            .iter()
            .map(|corner| {
                [
                    corner[across] - origin[across],
                    corner[along] - origin[along],
                ]
            })
            .collect();
        let mut next_ring_start = 0;
        let mut hole_starts: Vec<usize> = Vec::new();
        for ring in &rings[..rings.len() - 1] {
            next_ring_start += ring.len();
            hole_starts.push(next_ring_start);
        }
        let flat: Vec<f64> = plan.iter().flatten().copied().collect();
        let triangles =
            earcutr::earcut(&flat, &hole_starts, 2).expect("earcut takes finite flat rings");

        let base = self.positions.len() as u32;
        self.positions.extend(corners);
        for &[a, b, c] in triangles.as_chunks::<3>().0 {
            let turn = (plan[b][0] - plan[a][0]) * (plan[c][1] - plan[a][1])
                - (plan[b][1] - plan[a][1]) * (plan[c][0] - plan[a][0]);
            let faces_the_other_way = turn * normal[steepest] < 0.0;
            let (b, c) = if faces_the_other_way { (c, b) } else { (b, c) };
            self.indices
                .extend([a, b, c].map(|corner| base + corner as u32));
        }
    }
}

/// Read meshes from a CityGML (GML) file.
pub fn read(path: &Path) -> Result<Vec<MeshData>, IngestError> {
    let data = std::fs::read_to_string(path)?;
    let mut reader = Reader::from_str(&data);

    let mut triangles = Triangles::default();
    let mut open_elements: Vec<ElementKind> = Vec::new();
    let mut outside_city_objects: Vec<CityPolygon> = Vec::new();
    let mut open_city_objects: Vec<Vec<CityPolygon>> = Vec::new();
    let mut polygon = CityPolygon::default();
    let mut current_level_of_detail = None;
    let mut in_position = false;
    let mut ring_text = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(ref e)) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                let kind = element_kind(name, open_elements.last().copied());
                open_elements.push(kind);
                if kind == ElementKind::CityObject {
                    open_city_objects.push(Vec::new());
                }
                match name {
                    b"Polygon" | b"PolygonPatch" | b"Triangle" | b"Rectangle" => {
                        polygon = CityPolygon {
                            level_of_detail: current_level_of_detail,
                            rings: Vec::new(),
                        };
                    }
                    b"LinearRing" => ring_text.clear(),
                    b"posList" | b"pos" => {
                        in_position = true;
                        ring_text.push(' ');
                    }
                    element => {
                        if let Some(level) = level_of_detail(element) {
                            current_level_of_detail = Some(level);
                        }
                    }
                }
            }
            Ok(Event::Text(ref e)) if in_position => {
                ring_text.push_str(&e.decode().unwrap_or_default());
            }
            Ok(Event::End(ref e)) => {
                let qname = e.name();
                match local_name(qname.as_ref()) {
                    b"posList" | b"pos" => in_position = false,
                    b"LinearRing" => polygon.rings.push(ring_corners(&ring_text)?),
                    b"Polygon" | b"PolygonPatch" | b"Triangle" | b"Rectangle" => {
                        open_city_objects
                            .last_mut()
                            .unwrap_or(&mut outside_city_objects)
                            .push(std::mem::take(&mut polygon));
                    }
                    element => {
                        if level_of_detail(element).is_some() {
                            current_level_of_detail = None;
                        }
                    }
                }
                if open_elements.pop() == Some(ElementKind::CityObject) {
                    triangles.add_highest_level(
                        open_city_objects
                            .pop()
                            .expect("each open city object has a polygon list"),
                    );
                }
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(IngestError::ParseError(format!(
                    "CityGML XML parse error: {e}"
                )));
            }
            _ => {}
        }
    }
    // quick-xml reports no error for elements still open at the end of a cut-off file
    for city_object in open_city_objects {
        triangles.add_highest_level(city_object);
    }
    triangles.add_highest_level(outside_city_objects);
    if triangles.skipped_polygons > 0 {
        tracing::warn!(
            "{}: skipped {} polygons whose outer ring has no area",
            path.display(),
            triangles.skipped_polygons
        );
    }

    let mut meshes: Vec<MeshData> = Vec::new();
    if !triangles.positions.is_empty() {
        meshes.push(MeshData {
            positions: triangles.positions,
            normals: Vec::new(),
            texcoords: Vec::new(),
            indices: triangles.indices,
            name: path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("citygml")
                .to_string(),
            material: None,
            asset_id: None,
            class: None,
            storey: None,
            element_color: None,
            drawing: None,
        });
    }

    tracing::info!(
        "Read {} meshes from {} ({} total vertices)",
        meshes.len(),
        path.display(),
        meshes.iter().map(|m| m.positions.len()).sum::<usize>(),
    );

    Ok(meshes)
}

/// Extract local name from a potentially namespace-prefixed XML name.
fn local_name(name: &[u8]) -> &[u8] {
    match name.iter().rposition(|&b| b == b':') {
        Some(pos) => &name[pos + 1..],
        None => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_minimal_citygml() {
        let dir = std::env::temp_dir().join("tiletopia_citygml_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.gml");

        let citygml = r#"<?xml version="1.0" encoding="UTF-8"?>
<CityModel xmlns="http://www.opengis.net/citygml/2.0"
           xmlns:gml="http://www.opengis.net/gml">
  <cityObjectMember>
    <Building>
      <lod2Solid>
        <gml:Solid>
          <gml:exterior>
            <gml:CompositeSurface>
              <gml:surfaceMember>
                <gml:Polygon>
                  <gml:exterior>
                    <gml:LinearRing>
                      <gml:posList>0 0 0 1 0 0 1 1 0 0 1 0 0 0 0</gml:posList>
                    </gml:LinearRing>
                  </gml:exterior>
                </gml:Polygon>
              </gml:surfaceMember>
            </gml:CompositeSurface>
          </gml:exterior>
        </gml:Solid>
      </lod2Solid>
    </Building>
  </cityObjectMember>
</CityModel>"#;
        std::fs::write(&path, citygml).unwrap();

        let meshes = read(&path).unwrap();
        assert_eq!(meshes.len(), 1);
        // the closing corner of the ring is the first one again
        assert_eq!(meshes[0].positions.len(), 4);
        assert_eq!(meshes[0].indices.len(), 6);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn projected_coordinates_keep_their_fractional_metres() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("far.gml");
        let citygml = r#"<CityModel xmlns:gml="http://www.opengis.net/gml"><gml:Polygon><gml:exterior><gml:LinearRing><gml:posList>
            500000.125 5800000.375 12.5 500001.125 5800000.375 12.5 500001.125 5800001.375 12.5
        </gml:posList></gml:LinearRing></gml:exterior></gml:Polygon></CityModel>"#;
        std::fs::write(&path, citygml).unwrap();

        let meshes = read(&path).unwrap();
        assert_eq!(meshes[0].positions[0], [500000.125, 5800000.375, 12.5]);
    }

    fn pos_list(corners: &str) -> String {
        format!("<gml:posList>{corners}</gml:posList>")
    }

    fn polygon(exterior: &str, interiors: &[&str]) -> String {
        let holes: String = interiors
            .iter()
            .map(|ring| {
                format!("<gml:interior><gml:LinearRing>{ring}</gml:LinearRing></gml:interior>")
            })
            .collect();
        format!(
            "<gml:Polygon><gml:exterior><gml:LinearRing>{exterior}</gml:LinearRing>\
             </gml:exterior>{holes}</gml:Polygon>"
        )
    }

    fn read_city_objects(city_objects: &[String]) -> MeshData {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("city.gml");
        let members: String = city_objects
            .iter()
            .map(|object| format!("<cityObjectMember>{object}</cityObjectMember>"))
            .collect();
        std::fs::write(
            &path,
            format!("<CityModel xmlns:gml=\"http://www.opengis.net/gml\">{members}</CityModel>"),
        )
        .unwrap();
        read(&path).unwrap().swap_remove(0)
    }

    struct Facet {
        center: [f64; 3],
        area_vector: [f64; 3],
    }

    fn facets(mesh: &MeshData) -> Vec<Facet> {
        let (triangles, _) = mesh.indices.as_chunks::<3>();
        triangles
            .iter()
            .map(|corners| {
                let [a, b, c] = corners.map(|index| mesh.positions[index as usize]);
                let along = |axis: usize| b[axis] - a[axis];
                let across = |axis: usize| c[axis] - a[axis];
                Facet {
                    center: std::array::from_fn(|axis| (a[axis] + b[axis] + c[axis]) / 3.0),
                    area_vector: std::array::from_fn(|axis| {
                        let (second, third) = ((axis + 1) % 3, (axis + 2) % 3);
                        (along(second) * across(third) - along(third) * across(second)) / 2.0
                    }),
                }
            })
            .collect()
    }

    fn area(mesh: &MeshData) -> f64 {
        facets(mesh)
            .iter()
            .map(|facet| {
                facet
                    .area_vector
                    .iter()
                    .map(|part| part * part)
                    .sum::<f64>()
            })
            .map(f64::sqrt)
            .sum()
    }

    #[test]
    fn a_window_in_a_wall_stays_open() {
        let wall = pos_list("0 7 0 4 7 0 4 7 3 0 7 3 0 7 0");
        let window = pos_list("1 7 1 1 7 2 2 7 2 2 7 1 1 7 1");
        let mesh = read_city_objects(&[polygon(&wall, &[&window])]);

        assert!((area(&mesh) - 11.0).abs() < 1e-9, "{}", area(&mesh));
        for Facet {
            center,
            area_vector,
        } in facets(&mesh)
        {
            let in_window = (1.0..2.0).contains(&center[0]) && (1.0..2.0).contains(&center[2]);
            assert!(!in_window, "{center:?}");
            // the outer ring runs counterclockwise seen from the south
            assert!(area_vector[1] < 0.0, "{area_vector:?}");
        }
    }

    #[test]
    fn an_l_shaped_roof_covers_only_the_l() {
        let roof = pos_list("2 0 5 2 1 5 1 1 5 1 2 5 0 2 5 0 0 5 2 0 5");
        let mesh = read_city_objects(&[polygon(&roof, &[])]);

        assert!((area(&mesh) - 3.0).abs() < 1e-9, "{}", area(&mesh));
        for Facet {
            center,
            area_vector,
        } in facets(&mesh)
        {
            assert!(center[0] < 1.0 || center[1] < 1.0, "{center:?}");
            assert!(area_vector[2] > 0.0, "{area_vector:?}");
        }
    }

    #[test]
    fn a_ring_of_separate_pos_elements_is_read() {
        let ring: String = ["0 0 0", "2 0 0", "2 3 0", "0 3 0", "0 0 0"]
            .map(|corner| format!("<gml:pos>{corner}</gml:pos>"))
            .concat();
        let mesh = read_city_objects(&[polygon(&ring, &[])]);

        assert!((area(&mesh) - 6.0).abs() < 1e-9, "{}", area(&mesh));
    }

    #[test]
    fn each_city_object_is_drawn_once_at_its_highest_level_of_detail() {
        let detailed = format!(
            "<Building><lod1Solid>{}</lod1Solid><boundedBy><RoofSurface><lod2MultiSurface>{}\
             </lod2MultiSurface></RoofSurface></boundedBy></Building>",
            square_at(10),
            square_at(20)
        );
        let block = format!(
            "<Building><lod1Solid>{}</lod1Solid></Building>",
            square_at(30)
        );
        let mesh = read_city_objects(&[detailed, block]);

        let mut heights: Vec<f64> = mesh.positions.iter().map(|corner| corner[2]).collect();
        heights.dedup();
        assert_eq!(heights, [20.0, 30.0]);
    }

    fn square_at(height: u32) -> String {
        let corners = format!("0 0 {height} 1 0 {height} 1 1 {height} 0 1 {height} 0 0 {height}");
        polygon(&pos_list(&corners), &[])
    }

    fn solid(level_of_detail: u8, height: u32) -> String {
        format!(
            "<lod{level_of_detail}Solid>{}</lod{level_of_detail}Solid>",
            square_at(height)
        )
    }

    fn square_heights(mesh: &MeshData) -> Vec<f64> {
        let (squares, rest) = mesh.positions.as_chunks::<4>();
        assert!(rest.is_empty());
        let mut heights: Vec<f64> = squares.iter().map(|square| square[0][2]).collect();
        heights.sort_by(f64::total_cmp);
        heights
    }

    #[test]
    fn each_building_part_is_drawn_once_at_its_own_highest_level_of_detail() {
        let part = |geometry: String| {
            format!(
                "<consistsOfBuildingPart><BuildingPart>{geometry}</BuildingPart>\
                 </consistsOfBuildingPart>"
            )
        };
        let building = format!(
            "<Building>{}{}{}{}{}</Building>",
            solid(1, 10),
            solid(2, 20),
            part(solid(1, 30)),
            part(solid(1, 40) + &solid(2, 50)),
            solid(2, 60),
        );
        let mesh = read_city_objects(&[building]);

        assert_eq!(square_heights(&mesh), [20.0, 30.0, 50.0, 60.0]);
    }

    #[test]
    fn buildings_in_one_plural_member_element_keep_their_own_levels_of_detail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("city.gml");
        std::fs::write(
            &path,
            format!(
                "<CityModel xmlns:gml=\"http://www.opengis.net/gml\"><gml:featureMembers>\
                 <Building>{}</Building><Building>{}{}</Building>\
                 </gml:featureMembers></CityModel>",
                solid(1, 10),
                solid(1, 20),
                solid(2, 30),
            ),
        )
        .unwrap();
        let mesh = read(&path).unwrap().swap_remove(0);

        assert_eq!(square_heights(&mesh), [10.0, 30.0]);
    }

    #[test]
    fn a_ring_that_is_not_x_y_z_corners_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.gml");
        for (corners, expected) in [("0 0 1 0 1 1 0 0", "8 numbers"), ("0 0 up", "up")] {
            std::fs::write(&path, polygon(&pos_list(corners), &[])).unwrap();
            let message = read(&path).unwrap_err().to_string();
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn test_read_invalid_xml() {
        let dir = std::env::temp_dir().join("tiletopia_citygml_bad_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bad.gml");
        std::fs::write(&path, "<not closed").unwrap();

        // quick-xml may or may not error on this; either way should not panic
        let _ = read(&path);

        std::fs::remove_dir_all(&dir).ok();
    }
}
