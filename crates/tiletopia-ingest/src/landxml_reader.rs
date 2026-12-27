use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;

use encoding_rs::{Encoding, UTF_8};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use crate::ifc_reader::bytes_held_by_mesh;
use crate::mesh_section::{cross, sub, unit};
use crate::{BYTES_HELD_PER_VERTEX, IngestError, MeshData};

pub const TIN_SURFACE_CLASS: &str = "TinSurface";

pub struct LandXml {
    pub crs: Option<String>,
    pub vertical_datum: Option<String>,
    pub surfaces: Vec<MeshData>,
    pub surfaces_left_out: Vec<String>,
}

const METRES_PER_LINEAR_UNIT: [(&str, f64); 8] = [
    ("millimeter", 0.001),
    ("centimeter", 0.01),
    ("meter", 1.0),
    ("kilometer", 1000.0),
    ("foot", 0.3048),
    ("USSurveyFoot", 1200.0 / 3937.0),
    ("inch", 0.0254),
    ("mile", 1609.344),
];

type Xml<'a> = Reader<&'a [u8]>;

fn refused(reason: impl std::fmt::Display) -> IngestError {
    IngestError::ParseError(format!("LandXML: {reason}"))
}

fn declared_encoding(bytes: &[u8]) -> Result<&'static Encoding, IngestError> {
    let mut xml = Reader::from_reader(bytes);
    let Ok(Event::Decl(declaration)) = xml.read_event() else {
        return Ok(UTF_8);
    };
    let Some(label) = declaration.encoding() else {
        return Ok(UTF_8);
    };
    let label = label.map_err(refused)?;
    Encoding::for_label(&label).ok_or_else(|| {
        refused(format!(
            "the encoding {} is not known",
            String::from_utf8_lossy(&label)
        ))
    })
}

fn attribute(element: &BytesStart<'_>, name: &str) -> Result<Option<String>, IngestError> {
    let Some(found) = element.try_get_attribute(name).map_err(refused)? else {
        return Ok(None);
    };
    let value = found
        .normalized_value(XmlVersion::Implicit1_0)
        .map_err(refused)?;
    let value = value.trim();
    Ok((!value.is_empty()).then(|| value.to_string()))
}

fn skip(xml: &mut Xml<'_>, element: &BytesStart<'_>) -> Result<(), IngestError> {
    xml.read_to_end(element.name()).map_err(refused)?;
    Ok(())
}

fn text_of<'a>(xml: &mut Xml<'a>, element: &BytesStart<'_>) -> Result<String, IngestError> {
    let text = xml.read_text(element.name()).map_err(refused)?;
    Ok(text.decode().map_err(refused)?.into_owned())
}

fn for_each_child<'a>(
    xml: &mut Xml<'a>,
    parent: &str,
    mut read_child: impl FnMut(&mut Xml<'a>, &BytesStart<'a>) -> Result<(), IngestError>,
) -> Result<(), IngestError> {
    loop {
        match xml.read_event().map_err(refused)? {
            Event::Start(child) => read_child(xml, &child)?,
            Event::End(_) => return Ok(()),
            // quick-xml reports no error for elements still open at the end of a cut-off file
            Event::Eof => return Err(refused(format!("the file ends inside {parent}"))),
            _ => {}
        }
    }
}

fn metres_per_unit(units: &BytesStart<'_>) -> Result<f64, IngestError> {
    let name = attribute(units, "linearUnit")?
        .ok_or_else(|| refused("the Units element has no linearUnit"))?;
    METRES_PER_LINEAR_UNIT
        .iter()
        .find(|(unit, _)| *unit == name)
        .map(|(_, metres)| *metres)
        .ok_or_else(|| {
            let known = METRES_PER_LINEAR_UNIT.map(|(unit, _)| unit).join(", ");
            refused(format!("linearUnit {name:?} is none of {known}"))
        })
}

fn values_of<T: FromStr, const COUNT: usize>(text: &str) -> Option<[T; COUNT]> {
    let values: Option<Vec<T>> = text
        .split_whitespace()
        .map(|value| value.parse().ok())
        .collect();
    values?.try_into().ok()
}

fn doubled_area_vector(positions: &[[f64; 3]], corners: [u32; 3]) -> [f64; 3] {
    let [a, b, c] = corners.map(|corner| positions[corner as usize]);
    cross(sub(b, a), sub(c, a))
}

struct TinPoint {
    position: [f64; 3],
    vertex: Option<u32>,
}

struct Tin {
    name: String,
    most_points: u64,
    points: HashMap<u64, TinPoint>,
    positions: Vec<[f64; 3]>,
    indices: Vec<u32>,
}

impl Tin {
    fn refused(&self, reason: impl std::fmt::Display) -> IngestError {
        refused(format!("surface {:?} {reason}", self.name))
    }

    fn read_definition(&mut self, xml: &mut Xml<'_>) -> Result<(), IngestError> {
        for_each_child(xml, "Definition", |xml, list| {
            match list.local_name().as_ref() {
                b"Pnts" => for_each_child(xml, "Pnts", |xml, child| {
                    match child.local_name().as_ref() {
                        b"P" => self.read_point(xml, child),
                        _ => skip(xml, child),
                    }
                }),
                b"Faces" => for_each_child(xml, "Faces", |xml, child| {
                    match child.local_name().as_ref() {
                        b"F" => self.read_face(xml, child),
                        _ => skip(xml, child),
                    }
                }),
                _ => skip(xml, list),
            }
        })
    }

    fn read_point(&mut self, xml: &mut Xml<'_>, start: &BytesStart<'_>) -> Result<(), IngestError> {
        let id = attribute(start, "id")?.ok_or_else(|| self.refused("has a point with no id"))?;
        let id: u64 = id
            .parse()
            .map_err(|_| self.refused(format!("has the point id {id:?}, which is no number")))?;
        let text = text_of(xml, start)?;
        let [northing, easting, elevation] = values_of(&text)
            .filter(|values: &[f64; 3]| values.iter().all(|value| value.is_finite()))
            .ok_or_else(|| {
                self.refused(format!(
                    "has {text:?} at point {id} in place of a northing, an easting and an elevation"
                ))
            })?;
        let point = TinPoint {
            position: [easting, northing, elevation],
            vertex: None,
        };
        if self.points.insert(id, point).is_some() {
            return Err(self.refused(format!("has two points with the id {id}")));
        }
        if self.points.len() as u64 > self.most_points {
            return Err(IngestError::TooLarge(format!(
                "surface {:?} has more than {} points, the most this job has memory for",
                self.name, self.most_points
            )));
        }
        Ok(())
    }

    fn read_face(&mut self, xml: &mut Xml<'_>, start: &BytesStart<'_>) -> Result<(), IngestError> {
        let is_invisible = match attribute(start, "i")?.as_deref() {
            None | Some("0") => false,
            Some("1") => true,
            Some(other) => {
                return Err(self.refused(format!("has a face with i={other:?}, not 0 or 1")));
            }
        };
        let text = text_of(xml, start)?;
        let ids: [u64; 3] = values_of(&text)
            .ok_or_else(|| self.refused(format!("has the face {text:?}, not three point ids")))?;
        if is_invisible {
            return Ok(());
        }
        let mut corners = [0; 3];
        for (corner, id) in corners.iter_mut().zip(ids) {
            let Some(point) = self.points.get_mut(&id) else {
                return Err(self.refused(format!("has a face with point {id}, which it lacks")));
            };
            *corner = *point.vertex.get_or_insert_with(|| {
                self.positions.push(point.position);
                self.positions.len() as u32 - 1
            });
        }
        if doubled_area_vector(&self.positions, corners)[2] < 0.0 {
            corners.swap(1, 2);
        }
        self.indices.extend(corners);
        Ok(())
    }

    fn into_mesh(self) -> MeshData {
        let mut sums = vec![[0.0; 3]; self.positions.len()];
        for &corners in self.indices.as_chunks::<3>().0 {
            let normal = doubled_area_vector(&self.positions, corners);
            for corner in corners {
                let sum: &mut [f64; 3] = &mut sums[corner as usize];
                *sum = std::array::from_fn(|axis| sum[axis] + normal[axis]);
            }
        }
        let normals = sums
            .into_iter()
            .map(|sum| unit(sum).unwrap_or([0.0, 0.0, 1.0]).map(|part| part as f32))
            .collect();
        MeshData {
            positions: self.positions,
            normals,
            texcoords: Vec::new(),
            indices: self.indices,
            asset_id: Some(self.name.clone()),
            name: self.name,
            material: None,
            class: Some(TIN_SURFACE_CLASS.to_string()),
            storey: None,
            element_color: None,
            drawing: None,
            double_sided: true,
        }
    }
}

fn read_surface(
    xml: &mut Xml<'_>,
    start: &BytesStart<'_>,
    most_points: u64,
) -> Result<Tin, IngestError> {
    let name = attribute(start, "name")?.ok_or_else(|| refused("a Surface has no name"))?;
    let mut tin = Tin {
        name,
        most_points,
        points: HashMap::new(),
        positions: Vec::new(),
        indices: Vec::new(),
    };
    for_each_child(xml, "Surface", |xml, child| {
        if child.local_name().as_ref() != b"Definition" {
            return skip(xml, child);
        }
        match attribute(child, "surfType")?.as_deref() {
            Some("TIN") => tin.read_definition(xml),
            Some("grid") => skip(xml, child),
            other => Err(tin.refused(format!("has the surfType {other:?}, not TIN or grid"))),
        }
    })?;
    Ok(tin)
}

pub fn read(path: &Path, max_bytes_held: u64) -> Result<LandXml, IngestError> {
    let file_bytes = path.metadata()?.len();
    let mut bytes_left = max_bytes_held.checked_sub(file_bytes).ok_or_else(|| {
        IngestError::TooLarge(format!(
            "the LandXML has {file_bytes} bytes, past the {max_bytes_held} byte limit"
        ))
    })?;
    let bytes = std::fs::read(path)?;
    let (text, encoding, has_malformed_bytes) = declared_encoding(&bytes)?.decode(&bytes);
    if has_malformed_bytes {
        return Err(refused(format!("the file is not {} text", encoding.name())));
    }

    let mut xml = Reader::from_str(&text);
    xml.config_mut().expand_empty_elements = true;
    loop {
        match xml.read_event().map_err(refused)? {
            Event::Start(root) if root.local_name().as_ref() == b"LandXML" => break,
            Event::Start(root) => {
                let name = root.name();
                let name = String::from_utf8_lossy(name.as_ref());
                return Err(refused(format!("the root element is {name}, not LandXML")));
            }
            Event::Eof => return Err(refused("the file has no root element")),
            _ => {}
        }
    }

    let mut metres = None;
    let mut crs = None;
    let mut vertical_datum = None;
    let mut surfaces: Vec<MeshData> = Vec::new();
    let mut surfaces_left_out = Vec::new();
    for_each_child(&mut xml, "LandXML", |xml, child| {
        match child.local_name().as_ref() {
            b"Units" => for_each_child(xml, "Units", |xml, units| {
                metres = Some(metres_per_unit(units)?);
                skip(xml, units)
            }),
            b"CoordinateSystem" => {
                crs = match attribute(child, "epsgCode")? {
                    Some(code) => Some(code),
                    None => attribute(child, "ogcWktCode")?,
                };
                vertical_datum = match attribute(child, "verticalDatum")? {
                    Some(datum) => Some(datum),
                    None => attribute(child, "verticalCoordinateSystemName")?,
                };
                skip(xml, child)
            }
            b"Surfaces" => for_each_child(xml, "Surfaces", |xml, child| {
                if child.local_name().as_ref() != b"Surface" {
                    return skip(xml, child);
                }
                let tin = read_surface(xml, child, bytes_left / BYTES_HELD_PER_VERTEX)?;
                if tin.indices.is_empty() {
                    surfaces_left_out.push(tin.name);
                    return Ok(());
                }
                if surfaces.iter().any(|surface| surface.name == tin.name) {
                    return Err(refused(format!("two surfaces are named {:?}", tin.name)));
                }
                let mesh = tin.into_mesh();
                bytes_left = bytes_left.checked_sub(bytes_held_by_mesh(&mesh)).ok_or_else(|| {
                    IngestError::TooLarge(format!(
                        "the surfaces up to {:?} take more than the {max_bytes_held} byte limit",
                        mesh.name
                    ))
                })?;
                surfaces.push(mesh);
                Ok(())
            }),
            _ => skip(xml, child),
        }
    })?;

    if surfaces.is_empty() {
        return Err(refused("the file has no TIN surface with a visible face"));
    }
    let metres = metres.ok_or_else(|| refused("the file has no Units element"))?;
    for position in surfaces
        .iter_mut()
        .flat_map(|surface| &mut surface.positions)
    {
        *position = position.map(|coordinate| coordinate * metres);
    }
    Ok(LandXml {
        crs,
        vertical_datum,
        surfaces,
        surfaces_left_out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_text(text: impl AsRef<[u8]>) -> Result<LandXml, IngestError> {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("surface.xml");
        std::fs::write(&path, text).unwrap();
        read(&path, u64::MAX)
    }

    const SQUARE: &str = r#"<?xml version="1.0"?>
<LandXML version="1.2"><Units><Metric linearUnit="meter"/></Units><Surfaces>
<Surface name="Square"><Definition surfType="TIN"><Pnts>
<P id="7">100. 20 5</P><P id="8">100 30 5</P><P id="9">110 30 6</P><P id="12">110 20 6</P>
</Pnts><Faces><F>7 8 9</F><F n="1 0 0">7 12 9</F><F i="1">7 8 12</F></Faces></Definition></Surface>
<Surface name="Contours"><SourceData><Contours/></SourceData></Surface>
</Surfaces></LandXML>"#;

    #[test]
    fn points_are_east_north_up_and_visible_faces_look_up() {
        let read = read_text(SQUARE).unwrap();

        assert_eq!(read.surfaces_left_out, ["Contours"]);
        let [square] = &read.surfaces[..] else {
            panic!("{} surfaces", read.surfaces.len());
        };
        assert_eq!(square.asset_id.as_deref(), Some("Square"));
        assert_eq!(
            square.positions,
            [
                [20.0, 100.0, 5.0],
                [30.0, 100.0, 5.0],
                [30.0, 110.0, 6.0],
                [20.0, 110.0, 6.0]
            ]
        );
        assert_eq!(square.indices, [0, 1, 2, 0, 2, 3]);
        for normal in &square.normals {
            // the square rises 1 m over 10 m to the north
            assert!((normal[1] / normal[2] + 0.1).abs() < 1e-6, "{normal:?}");
        }
    }

    #[test]
    fn each_linear_unit_is_converted_to_metres() {
        for (unit, easting) in [
            ("foot", 20.0 * 0.3048),
            ("USSurveyFoot", 20.0 * 0.304_800_609_601_219),
            ("millimeter", 0.02),
        ] {
            let read = read_text(SQUARE.replace("\"meter\"", &format!("\"{unit}\""))).unwrap();
            let found = read.surfaces[0].positions[0][0];
            assert!((found - easting).abs() < 1e-12, "{unit}: {found}");
        }
    }

    #[test]
    fn a_latin_1_file_keeps_its_surface_names() {
        let text = SQUARE
            .replace("1.0\"?>", "1.0\" encoding=\"ISO-8859-1\"?>")
            .replace("Square", "V\u{e4}yl\u{e4}");
        let latin_1: Vec<u8> = text.chars().map(|character| character as u8).collect();

        assert_eq!(
            read_text(latin_1).unwrap().surfaces[0].name,
            "V\u{e4}yl\u{e4}"
        );
        let undeclared = SQUARE.replace("Square", "V\u{e4}yl\u{e4}");
        let latin_1: Vec<u8> = undeclared
            .chars()
            .map(|character| character as u8)
            .collect();
        assert!(read_text(latin_1).is_err());
    }

    #[test]
    fn missing_and_invalid_values_are_refused_by_name() {
        let second = SQUARE.replace("\"Contours\"", "\"Square\"").replace(
            "<SourceData><Contours/></SourceData>",
            "<Definition surfType=\"TIN\"><Pnts><P id=\"1\">0 0 0</P><P id=\"2\">0 1 0</P><P id=\"3\">1 0 0</P></Pnts><Faces><F>1 2 3</F></Faces></Definition>",
        );
        for (text, named) in [
            (
                SQUARE.replace("<Units><Metric linearUnit=\"meter\"/></Units>", ""),
                "no Units",
            ),
            (SQUARE.replace(" linearUnit=\"meter\"", ""), "linearUnit"),
            (SQUARE.replace("\"meter\"", "\"cubit\""), "cubit"),
            (SQUARE.replace(" name=\"Square\"", ""), "no name"),
            (SQUARE.replace(" surfType=\"TIN\"", ""), "surfType"),
            (SQUARE.replace("100. 20 5", "100. 20"), "at point 7"),
            (SQUARE.replace("100. 20 5", "100. 20 NaN"), "at point 7"),
            (SQUARE.replace("id=\"12\"", "id=\"9\""), "id 9"),
            (SQUARE.replace(">7 8 9<", ">7 8 10<"), "point 10"),
            (SQUARE.replace(">7 8 9<", ">7 8 9 12<"), "7 8 9 12"),
            (SQUARE.replace("i=\"1\"", "i=\"2\""), "i=\"2\""),
            (second, "two surfaces are named"),
            (
                SQUARE.replace("surfType=\"TIN\"", "surfType=\"grid\""),
                "no TIN surface",
            ),
            (SQUARE.replace("</Surfaces></LandXML>", ""), "ends inside"),
            (SQUARE.replace("LandXML", "CityModel"), "CityModel"),
        ] {
            let error = read_text(text).err().expect(named).to_string();
            assert!(error.contains(named), "{named}: {error}");
        }
    }

    #[test]
    fn a_file_past_the_memory_limit_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("surface.xml");
        std::fs::write(&path, SQUARE).unwrap();
        for limit in [10, SQUARE.len() as u64 + 2 * BYTES_HELD_PER_VERTEX] {
            assert!(matches!(read(&path, limit), Err(IngestError::TooLarge(_))));
        }
    }
}
