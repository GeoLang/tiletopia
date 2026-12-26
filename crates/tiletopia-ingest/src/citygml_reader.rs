//! CityGML mesh reader.

use crate::{BYTES_HELD_PER_VERTEX, IngestError, Material, MeshData, texture_image};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct IgnoredAppearance {
    pub colors: bool,
    pub textures: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GroundContact {
    StandsOnGroundSurface,
    StandsOnLowestCorners,
    Lies,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct VertexOfCityObject {
    pub city_object: u32,
    pub is_of_ground_surface: bool,
}

pub struct CityModel {
    pub meshes: Vec<MeshData>,
    pub vertices_of_meshes: Vec<Vec<VertexOfCityObject>>,
    pub city_objects: Vec<GroundContact>,
    pub srs_name: Option<String>,
}

#[derive(Default, Clone)]
struct Ring {
    id: Option<Rc<str>>,
    corners: Vec<[f64; 3]>,
}

#[derive(Default, Clone)]
struct CityPolygon {
    level_of_detail: Option<u8>,
    is_of_ground_surface: bool,
    surface_ids_from_the_innermost: Vec<Rc<str>>,
    rings: Vec<Ring>,
}

// GML nests a polygon in a surface, a composite and a solid, and files can nest them without end
const MOST_SURFACES_AROUND_A_POLYGON: usize = 8;

struct OpenCityObject {
    city_object: u32,
    polygons: Vec<CityPolygon>,
}

#[derive(Default)]
struct ImplicitGeometry {
    shape_id: Option<Rc<str>>,
    polygons: Vec<CityPolygon>,
    shape_of_another: Option<String>,
    matrix: Vec<f64>,
    reference_point: Vec<f64>,
}

impl ImplicitGeometry {
    fn placed(
        self,
        shapes: &mut HashMap<String, Vec<CityPolygon>>,
        corners_left: &mut u64,
    ) -> Result<Vec<CityPolygon>, IngestError> {
        let mut polygons = match self.shape_of_another {
            Some(id) => {
                let shape = shapes.get(&id).ok_or_else(|| {
                    IngestError::ParseError(format!(
                        "CityGML: an implicit geometry takes the shape {id}, which the file has not named before it"
                    ))
                })?;
                // rings and polygons without corners take memory too
                let corners: usize = shape
                    .iter()
                    .map(|polygon| {
                        let corners = polygon.rings.iter().map(|ring| ring.corners.len().max(1));
                        corners.sum::<usize>().max(1)
                    })
                    .sum();
                // small files can name a large shape any number of times
                *corners_left = corners_left.checked_sub(corners as u64).ok_or_else(|| {
                    IngestError::TooLarge(
                        "the repeated shapes of the CityGML are past the memory of its job"
                            .to_string(),
                    )
                })?;
                shape.clone()
            }
            None => self.polygons,
        };
        if let Some(id) = self.shape_id {
            shapes.insert(id.to_string(), polygons.clone());
        }
        // CityGML matrices are row major, https://docs.ogc.org/is/12-019/12-019.html
        let (Some(rows), Some(&point)) = (
            self.matrix.first_chunk::<16>(),
            self.reference_point.first_chunk::<3>(),
        ) else {
            return Err(IngestError::ParseError(
                "CityGML: an implicit geometry has no transformation matrix or reference point"
                    .to_string(),
            ));
        };
        let corners = polygons
            .iter_mut()
            .flat_map(|polygon| &mut polygon.rings)
            .flat_map(|ring| &mut ring.corners);
        for corner in corners {
            let [x, y, z] = *corner;
            *corner = std::array::from_fn(|row| {
                let at = row * 4;
                rows[at] * x + rows[at + 1] * y + rows[at + 2] * z + rows[at + 3] + point[row]
            });
        }
        Ok(polygons)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ElementKind {
    Member,
    CityObject,
    GroundSurface,
    Other,
}

fn element_kind(name: &[u8], parent: Option<ElementKind>) -> ElementKind {
    match name {
        b"BuildingPart" | b"BridgePart" | b"TunnelPart" => ElementKind::CityObject,
        b"cityObjectMember" | b"featureMember" | b"featureMembers" => ElementKind::Member,
        b"GroundSurface" => ElementKind::GroundSurface,
        _ if parent == Some(ElementKind::Member) => ElementKind::CityObject,
        _ => ElementKind::Other,
    }
}

// cesium ion clamps these types, https://api.cesium.com CityGmlOptions
fn ground_contact(name: &[u8]) -> GroundContact {
    match name {
        b"CityFurniture" => GroundContact::StandsOnLowestCorners,
        b"Track"
        | b"Road"
        | b"Railway"
        | b"Square"
        | b"ReliefFeature"
        | b"LandUse"
        | b"TransportationComplex" => GroundContact::Lies,
        _ => GroundContact::Unknown,
    }
}

struct RingTexture {
    image: usize,
    texcoords: Vec<[f32; 2]>,
}

#[derive(Default)]
struct Appearances {
    drawn_theme: Option<String>,
    color_of_surface: HashMap<String, [f32; 4]>,
    texture_of_ring: HashMap<String, RingTexture>,
    images: Vec<String>,
    index_of_image: HashMap<String, usize>,
}

enum SurfaceData {
    Material {
        color: [f32; 3],
        transparency: f32,
        targets: Vec<String>,
    },
    Texture {
        image: Option<usize>,
        rings: Vec<(String, Vec<[f32; 2]>)>,
    },
}

fn numbers(text: &str) -> Option<Vec<f32>> {
    text.split_whitespace()
        .map(|number| number.parse::<f32>().ok().filter(|value| value.is_finite()))
        .collect()
}

fn attribute(element: &BytesStart<'_>, name: &[u8]) -> Option<String> {
    let found = element
        .attributes()
        .flatten()
        .find(|attribute| local_name(attribute.key.as_ref()) == name)?;
    Some(String::from_utf8_lossy(&found.value).into_owned())
}

fn without_hash(reference: &str) -> String {
    reference.trim().trim_start_matches('#').to_string()
}

impl Appearances {
    fn read_appearance_after_its_start(
        &mut self,
        reader: &mut Reader<&[u8]>,
    ) -> Result<(), IngestError> {
        let mut is_drawn = true;
        let mut surface_data: Option<SurfaceData> = None;
        let mut ring = String::new();
        let mut text = String::new();
        loop {
            match reader.read_event().map_err(xml_error)? {
                Event::Start(element) => {
                    text.clear();
                    match local_name(element.name().as_ref()) {
                        b"X3DMaterial" => {
                            surface_data = Some(SurfaceData::Material {
                                color: [0.8; 3],
                                transparency: 0.0,
                                targets: Vec::new(),
                            });
                        }
                        b"ParameterizedTexture" => {
                            surface_data = Some(SurfaceData::Texture {
                                image: None,
                                rings: Vec::new(),
                            });
                        }
                        b"textureCoordinates" => {
                            ring = attribute(&element, b"ring").unwrap_or_default();
                        }
                        _ => {}
                    }
                }
                Event::Text(part) => text.push_str(&part.decode().unwrap_or_default()),
                Event::End(element) => {
                    match local_name(element.name().as_ref()) {
                        b"Appearance" => return Ok(()),
                        b"theme" => {
                            let theme = text.trim();
                            is_drawn =
                                *self.drawn_theme.get_or_insert_with(|| theme.to_string()) == theme;
                        }
                        b"X3DMaterial" | b"ParameterizedTexture" => {
                            if let Some(finished) = surface_data.take()
                                && is_drawn
                            {
                                self.keep(finished);
                            }
                        }
                        name => self.read_field(name, &text, &ring, &mut surface_data),
                    }
                    text.clear();
                }
                Event::Eof => return Ok(()),
                _ => {}
            }
        }
    }

    fn read_field(
        &mut self,
        name: &[u8],
        text: &str,
        ring: &str,
        surface_data: &mut Option<SurfaceData>,
    ) {
        match (name, surface_data) {
            (b"diffuseColor", Some(SurfaceData::Material { color, .. })) => {
                if let Some(&[red, green, blue]) = numbers(text).as_deref() {
                    *color = [red, green, blue].map(|part| part.clamp(0.0, 1.0));
                }
            }
            (b"transparency", Some(SurfaceData::Material { transparency, .. })) => {
                if let Some(&[value]) = numbers(text).as_deref() {
                    *transparency = value.clamp(0.0, 1.0);
                }
            }
            (b"target", Some(SurfaceData::Material { targets, .. })) => {
                targets.push(without_hash(text));
            }
            (b"imageURI", Some(SurfaceData::Texture { image, .. })) => {
                let name = text.trim();
                let index = self.index_of_image.entry(name.to_string());
                *image = Some(*index.or_insert_with(|| {
                    self.images.push(name.to_string());
                    self.images.len() - 1
                }));
            }
            (b"textureCoordinates", Some(SurfaceData::Texture { rings, .. })) => {
                let texcoords = numbers(text).map(|values| {
                    values
                        .as_chunks::<2>()
                        .0
                        .iter()
                        // CityGML counts t from the bottom of the image and glTF from the top
                        .map(|&[s, t]| [s, 1.0 - t])
                        .collect()
                });
                rings.push((without_hash(ring), texcoords.unwrap_or_default()));
            }
            _ => {}
        }
    }

    fn keep(&mut self, surface_data: SurfaceData) {
        match surface_data {
            SurfaceData::Material {
                color: [red, green, blue],
                transparency,
                targets,
            } => {
                for target in targets {
                    self.color_of_surface.entry(target).or_insert([
                        red,
                        green,
                        blue,
                        1.0 - transparency,
                    ]);
                }
            }
            SurfaceData::Texture { image, rings } => {
                let Some(image) = image else {
                    return;
                };
                for (ring, texcoords) in rings {
                    self.texture_of_ring
                        .entry(ring)
                        .or_insert(RingTexture { image, texcoords });
                }
            }
        }
    }

    fn color(&self, polygon: &CityPolygon) -> Option<[f32; 4]> {
        polygon
            .surface_ids_from_the_innermost
            .iter()
            .find_map(|id| self.color_of_surface.get(id.as_ref()))
            .copied()
    }

    fn ring_texture(&self, ring: &Ring) -> Option<&RingTexture> {
        let texture = self.texture_of_ring.get(ring.id.as_deref()?)?;
        // CityGML repeats the first corner of a ring, and ring_corners drops the repetition
        (texture.texcoords.len() == ring.corners.len() + 1).then_some(texture)
    }

    fn image(&self, polygon: &CityPolygon) -> Option<usize> {
        let mut images = polygon
            .rings
            .iter()
            .map(|ring| self.ring_texture(ring).map(|texture| texture.image));
        let image = images.next()??;
        images.all(|other| other == Some(image)).then_some(image)
    }
}

fn xml_error(error: quick_xml::Error) -> IngestError {
    IngestError::ParseError(format!("CityGML XML parse error: {error}"))
}

#[derive(Default)]
struct Triangles {
    positions: Vec<[f64; 3]>,
    texcoords: Vec<[f32; 2]>,
    indices: Vec<u32>,
    vertices: Vec<VertexOfCityObject>,
}

struct DrawnPolygon {
    city_object: u32,
    polygon: CityPolygon,
}

fn keep_highest_level(drawn: &mut Vec<DrawnPolygon>, city_object: OpenCityObject) {
    let highest = city_object
        .polygons
        .iter()
        .map(|polygon| polygon.level_of_detail)
        .max()
        .flatten();
    drawn.extend(
        city_object
            .polygons
            .into_iter()
            .filter(|polygon| polygon.level_of_detail == highest)
            .map(|polygon| DrawnPolygon {
                city_object: city_object.city_object,
                polygon,
            }),
    );
}

fn level_of_detail(element: &[u8]) -> Option<u8> {
    // CityGML names geometry properties lod0FootPrint, lod2Solid and lod3MultiSurface
    let digit = element.strip_prefix(b"lod")?.first()?;
    digit.is_ascii_digit().then(|| digit - b'0')
}

fn coordinates(text: &str) -> Result<Vec<f64>, IngestError> {
    text.split_whitespace()
        .map(|number| {
            let value = number.parse::<f64>().ok().filter(|value| value.is_finite());
            value.ok_or_else(|| {
                IngestError::ParseError(format!("CityGML: {number} is not a coordinate"))
            })
        })
        .collect()
}

fn ring_corners(text: &str) -> Result<Vec<[f64; 3]>, IngestError> {
    let numbers = coordinates(text)?;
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
    fn add_polygon(
        &mut self,
        city_object: u32,
        mut polygon: CityPolygon,
        textured_by: Option<&Appearances>,
    ) -> bool {
        const FEWEST_CORNERS: usize = 3;
        let Some(exterior) = polygon
            .rings
            .first()
            .map(|ring| ring.corners.as_slice())
            .filter(|corners| corners.len() >= FEWEST_CORNERS)
        else {
            return false;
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
            return false;
        }
        let rings = &mut polygon.rings;
        rings.retain(|ring| ring.corners.len() >= FEWEST_CORNERS);

        let (across, along) = ((steepest + 1) % 3, (steepest + 2) % 3);
        let corners: Vec<[f64; 3]> = rings
            .iter()
            .flat_map(|ring| ring.corners.iter().copied())
            .collect();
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
            next_ring_start += ring.corners.len();
            hole_starts.push(next_ring_start);
        }
        let flat: Vec<f64> = plan.iter().flatten().copied().collect();
        let triangles =
            earcutr::earcut(&flat, &hole_starts, 2).expect("earcut takes finite flat rings");

        let base = self.positions.len() as u32;
        self.vertices
            .extend(corners.iter().map(|_| VertexOfCityObject {
                city_object,
                is_of_ground_surface: polygon.is_of_ground_surface,
            }));
        self.positions.extend(corners);
        if let Some(appearances) = textured_by {
            for ring in rings.iter() {
                let texture = appearances
                    .ring_texture(ring)
                    .expect("Appearances::image checked every ring");
                self.texcoords
                    .extend(&texture.texcoords[..ring.corners.len()]);
            }
        }
        for &[a, b, c] in triangles.as_chunks::<3>().0 {
            let turn = (plan[b][0] - plan[a][0]) * (plan[c][1] - plan[a][1])
                - (plan[b][1] - plan[a][1]) * (plan[c][0] - plan[a][0]);
            let faces_the_other_way = turn * normal[steepest] < 0.0;
            let (b, c) = if faces_the_other_way { (c, b) } else { (b, c) };
            self.indices
                .extend([a, b, c].map(|corner| base + corner as u32));
        }
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Look {
    image: Option<usize>,
    // f32 has no Eq
    color_bits: Option<[u32; 4]>,
}

pub fn read(path: &Path, max_bytes_held: u64) -> Result<Vec<MeshData>, IngestError> {
    Ok(read_city_model(path, max_bytes_held, IgnoredAppearance::default())?.meshes)
}

pub fn read_city_model(
    path: &Path,
    max_bytes_held: u64,
    ignored: IgnoredAppearance,
) -> Result<CityModel, IngestError> {
    let data = std::fs::read_to_string(path)?;
    let mut reader = Reader::from_str(&data);

    let mut drawn: Vec<DrawnPolygon> = Vec::new();
    let mut appearances = Appearances::default();
    let mut city_objects: Vec<GroundContact> = Vec::new();
    let mut srs_name: Option<String> = None;
    let mut open_elements: Vec<ElementKind> = Vec::new();
    let mut open_ids: Vec<Option<Rc<str>>> = Vec::new();
    let mut outside_city_objects: Vec<CityPolygon> = Vec::new();
    let mut open_city_objects: Vec<OpenCityObject> = Vec::new();
    let mut polygon = CityPolygon::default();
    let mut current_level_of_detail = None;
    let mut implicit: Option<ImplicitGeometry> = None;
    let mut implicit_shapes: HashMap<String, Vec<CityPolygon>> = HashMap::new();
    let mut repeated_corners_left = max_bytes_held / BYTES_HELD_PER_VERTEX;
    let mut open_ground_surfaces = 0;
    let mut in_position = false;
    let mut ring_id = None;
    let mut ring_text = String::new();

    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(ref e) => {
                let qname = e.name();
                let name = local_name(qname.as_ref());
                if name == b"Appearance" {
                    appearances.read_appearance_after_its_start(&mut reader)?;
                    continue;
                }
                if srs_name.is_none() {
                    srs_name = attribute(e, b"srsName");
                }
                let kind = element_kind(name, open_elements.last().copied());
                open_elements.push(kind);
                let id: Option<Rc<str>> = attribute(e, b"id").map(Rc::from);
                open_ids.push(id.clone());
                open_ground_surfaces += u32::from(kind == ElementKind::GroundSurface);
                if kind == ElementKind::CityObject {
                    let city_object = match open_city_objects.last() {
                        Some(outer) => outer.city_object,
                        None => {
                            city_objects.push(ground_contact(name));
                            city_objects.len() as u32 - 1
                        }
                    };
                    open_city_objects.push(OpenCityObject {
                        city_object,
                        polygons: Vec::new(),
                    });
                }
                match name {
                    b"Polygon" | b"PolygonPatch" | b"Triangle" | b"Rectangle" => {
                        let is_of_ground_surface = open_ground_surfaces > 0;
                        if is_of_ground_surface
                            && let Some(open) = open_city_objects.last()
                            && let contact = &mut city_objects[open.city_object as usize]
                            && *contact == GroundContact::Unknown
                        {
                            *contact = GroundContact::StandsOnGroundSurface;
                        }
                        polygon = CityPolygon {
                            level_of_detail: current_level_of_detail,
                            is_of_ground_surface,
                            surface_ids_from_the_innermost: open_ids
                                .iter()
                                .rev()
                                .flatten()
                                .take(MOST_SURFACES_AROUND_A_POLYGON)
                                .cloned()
                                .collect(),
                            rings: Vec::new(),
                        };
                    }
                    b"ImplicitGeometry" => implicit = Some(ImplicitGeometry::default()),
                    b"relativeGMLGeometry" => {
                        if let Some(implicit) = &mut implicit {
                            implicit.shape_of_another =
                                attribute(e, b"href").map(|href| without_hash(&href));
                        }
                    }
                    b"transformationMatrix" | b"referencePoint" => {
                        ring_text.clear();
                        in_position = name == b"transformationMatrix";
                    }
                    b"LinearRing" => {
                        ring_id = id;
                        ring_text.clear();
                    }
                    b"posList" | b"pos" => {
                        in_position = true;
                        ring_text.push(' ');
                    }
                    element => {
                        if let Some(level) = level_of_detail(element) {
                            current_level_of_detail = Some(level);
                        } else if let Some(implicit) = &mut implicit
                            && implicit.shape_id.is_none()
                            && implicit.polygons.is_empty()
                        {
                            implicit.shape_id = id;
                        }
                    }
                }
            }
            Event::Empty(ref e) if local_name(e.name().as_ref()) == b"relativeGMLGeometry" => {
                if let Some(implicit) = &mut implicit {
                    implicit.shape_of_another =
                        attribute(e, b"href").map(|href| without_hash(&href));
                }
            }
            Event::Text(ref e) if in_position => {
                ring_text.push_str(&e.decode().unwrap_or_default());
            }
            Event::End(ref e) => {
                let qname = e.name();
                match local_name(qname.as_ref()) {
                    b"posList" | b"pos" => in_position = false,
                    b"LinearRing" => polygon.rings.push(Ring {
                        id: ring_id.take(),
                        corners: ring_corners(&ring_text)?,
                    }),
                    b"Polygon" | b"PolygonPatch" | b"Triangle" | b"Rectangle" => {
                        let finished = std::mem::take(&mut polygon);
                        match &mut implicit {
                            Some(implicit) => implicit.polygons.push(finished),
                            None => open_city_objects
                                .last_mut()
                                .map_or(&mut outside_city_objects, |open| &mut open.polygons)
                                .push(finished),
                        }
                    }
                    b"transformationMatrix" => {
                        in_position = false;
                        if let Some(implicit) = &mut implicit {
                            implicit.matrix = coordinates(&ring_text)?;
                        }
                    }
                    b"referencePoint" => {
                        if let Some(implicit) = &mut implicit {
                            implicit.reference_point = coordinates(&ring_text)?;
                        }
                    }
                    b"ImplicitGeometry" => {
                        if let Some(implicit) = implicit.take() {
                            open_city_objects
                                .last_mut()
                                .map_or(&mut outside_city_objects, |open| &mut open.polygons)
                                .extend(
                                    implicit
                                        .placed(&mut implicit_shapes, &mut repeated_corners_left)?,
                                );
                        }
                    }
                    element => {
                        if level_of_detail(element).is_some() {
                            current_level_of_detail = None;
                        }
                    }
                }
                open_ids.pop();
                let closed = open_elements.pop();
                open_ground_surfaces -= u32::from(closed == Some(ElementKind::GroundSurface));
                if closed == Some(ElementKind::CityObject) {
                    keep_highest_level(
                        &mut drawn,
                        open_city_objects
                            .pop()
                            .expect("each open city object has a polygon list"),
                    );
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    // quick-xml reports no error for elements still open at the end of a cut-off file
    for city_object in open_city_objects {
        keep_highest_level(&mut drawn, city_object);
    }
    if !outside_city_objects.is_empty() {
        city_objects.push(GroundContact::Unknown);
        let outside = OpenCityObject {
            city_object: city_objects.len() as u32 - 1,
            polygons: outside_city_objects,
        };
        keep_highest_level(&mut drawn, outside);
    }

    let mesh_dir = path.parent().unwrap_or(Path::new("."));
    let mut image_bytes = 0;
    let textures = appearances
        .images
        .iter()
        .map(|name| {
            if ignored.textures {
                return Ok(None);
            }
            let Some(texture) = texture_image::resolve(mesh_dir, name)
                .and_then(|path| texture_image::from_file(&path))
            else {
                return Ok(None);
            };
            image_bytes += texture.image_data.len() as u64;
            if image_bytes > max_bytes_held {
                return Err(IngestError::TooLarge(format!(
                    "the images of its textures are over the {max_bytes_held} bytes of one job: leave them out, or raise the memory for tiling jobs"
                )));
            }
            Ok(Some(texture))
        })
        .collect::<Result<Vec<_>, IngestError>>()?;

    let mut skipped_polygons = 0;
    let mut mesh_of_look: HashMap<Look, usize> = HashMap::new();
    let mut looks: Vec<(Look, Triangles)> = Vec::new();
    for DrawnPolygon {
        city_object,
        polygon,
    } in drawn
    {
        let image = appearances
            .image(&polygon)
            .filter(|&image| textures[image].is_some());
        let color = match (ignored.colors, image) {
            (true, _) => Some([1.0; 4]),
            (false, Some(_)) => Some([1.0; 4]),
            (false, None) => appearances.color(&polygon),
        };
        let look = Look {
            image,
            color_bits: color.map(|color| color.map(f32::to_bits)),
        };
        let index = *mesh_of_look.entry(look).or_insert_with(|| {
            looks.push((look, Triangles::default()));
            looks.len() - 1
        });
        let textured_by = image.map(|_| &appearances);
        let has_area = looks[index]
            .1
            .add_polygon(city_object, polygon, textured_by);
        skipped_polygons += usize::from(!has_area);
    }
    if skipped_polygons > 0 {
        tracing::warn!(
            "{}: skipped {skipped_polygons} polygons whose outer ring has no area",
            path.display(),
        );
    }

    let name = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("citygml");
    let mut meshes: Vec<MeshData> = Vec::new();
    let mut vertices = Vec::new();
    for (look, triangles) in looks {
        if triangles.positions.is_empty() {
            continue;
        }
        vertices.push(triangles.vertices);
        meshes.push(MeshData {
            positions: triangles.positions,
            normals: Vec::new(),
            texcoords: triangles.texcoords,
            indices: triangles.indices,
            name: name.to_string(),
            material: look.color_bits.map(|bits| Material {
                base_color_factor: bits.map(f32::from_bits),
                texture: look.image.and_then(|image| textures[image].clone()),
            }),
            asset_id: None,
            class: None,
            storey: None,
            element_color: None,
            drawing: None,
            double_sided: false,
        });
    }

    tracing::info!(
        "Read {} meshes from {} ({} total vertices)",
        meshes.len(),
        path.display(),
        meshes.iter().map(|m| m.positions.len()).sum::<usize>(),
    );

    Ok(CityModel {
        meshes,
        vertices_of_meshes: vertices,
        city_objects,
        srs_name,
    })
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

    const NO_LIMIT: u64 = u64::MAX;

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

        let meshes = read(&path, NO_LIMIT).unwrap();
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

        let meshes = read(&path, NO_LIMIT).unwrap();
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
        read(&path, NO_LIMIT).unwrap().swap_remove(0)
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
        let mesh = read(&path, NO_LIMIT).unwrap().swap_remove(0);

        assert_eq!(square_heights(&mesh), [10.0, 30.0]);
    }

    #[test]
    fn a_ring_that_is_not_x_y_z_corners_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("flat.gml");
        for (corners, expected) in [("0 0 1 0 1 1 0 0", "8 numbers"), ("0 0 up", "up")] {
            std::fs::write(&path, polygon(&pos_list(corners), &[])).unwrap();
            let message = read(&path, NO_LIMIT).unwrap_err().to_string();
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
        let _ = read(&path, NO_LIMIT);

        std::fs::remove_dir_all(&dir).ok();
    }

    fn city_model(body: &str, ignored: IgnoredAppearance) -> CityModel {
        let dir = tempfile::tempdir().unwrap();
        let image = image::RgbImage::from_pixel(2, 2, image::Rgb([200, 10, 10]));
        image.save(dir.path().join("wall.png")).unwrap();
        let path = dir.path().join("city.gml");
        std::fs::write(
            &path,
            format!(
                "<CityModel xmlns:gml=\"http://www.opengis.net/gml\" \
                 xmlns:app=\"http://www.opengis.net/citygml/appearance/2.0\">{body}</CityModel>"
            ),
        )
        .unwrap();
        read_city_model(&path, NO_LIMIT, ignored).unwrap()
    }

    fn identified_square(id: &str, height: u32) -> String {
        format!(
            "<gml:Polygon gml:id=\"{id}\"><gml:exterior><gml:LinearRing gml:id=\"{id}_ring\">\
             <gml:posList>0 0 {height} 1 0 {height} 1 1 {height} 0 1 {height} 0 0 {height}</gml:posList>\
             </gml:LinearRing></gml:exterior></gml:Polygon>"
        )
    }

    fn painted_house() -> String {
        let house = format!(
            "<cityObjectMember><Building><lod2MultiSurface><gml:MultiSurface gml:id=\"roof\">{}{}\
             </gml:MultiSurface></lod2MultiSurface><lod2MultiSurface>{}</lod2MultiSurface>\
             </Building></cityObjectMember>",
            identified_square("red", 1),
            identified_square("tiled", 2),
            identified_square("bare", 3),
        );
        let appearance = "<app:appearanceMember><app:Appearance><app:theme>summer</app:theme>\
             <app:surfaceDataMember><app:X3DMaterial><app:diffuseColor>1 0 0.5</app:diffuseColor>\
             <app:transparency>0.25</app:transparency><app:target>#roof</app:target></app:X3DMaterial>\
             </app:surfaceDataMember><app:surfaceDataMember><app:ParameterizedTexture>\
             <app:imageURI>wall.png</app:imageURI><app:target uri=\"#tiled\"><app:TexCoordList>\
             <app:textureCoordinates ring=\"#tiled_ring\">0 0 1 0 1 1 0 1 0 0</app:textureCoordinates>\
             </app:TexCoordList></app:target></app:ParameterizedTexture></app:surfaceDataMember>\
             </app:Appearance></app:appearanceMember><app:appearanceMember><app:Appearance>\
             <app:theme>winter</app:theme><app:surfaceDataMember><app:X3DMaterial>\
             <app:diffuseColor>0 0 1</app:diffuseColor><app:target>#bare</app:target></app:X3DMaterial>\
             </app:surfaceDataMember></app:Appearance></app:appearanceMember>";
        house + appearance
    }

    fn mesh_at_height(model: &CityModel, height: f64) -> &MeshData {
        model
            .meshes
            .iter()
            .find(|mesh| mesh.positions.iter().any(|position| position[2] == height))
            .unwrap()
    }

    #[test]
    fn surfaces_have_the_colours_and_textures_of_the_first_theme() {
        let model = city_model(&painted_house(), IgnoredAppearance::default());

        let red = mesh_at_height(&model, 1.0).material.as_ref().unwrap();
        assert_eq!(red.base_color_factor, [1.0, 0.0, 0.5, 0.75]);
        assert!(red.texture.is_none());
        let tiled = mesh_at_height(&model, 2.0);
        assert_eq!(
            tiled.texcoords,
            [[0.0, 1.0], [1.0, 1.0], [1.0, 0.0], [0.0, 0.0]]
        );
        let material = tiled.material.as_ref().unwrap();
        assert_eq!(material.base_color_factor, [1.0; 4]);
        assert_eq!(material.texture.as_ref().unwrap().width, 2);
        assert!(mesh_at_height(&model, 3.0).material.is_none());
    }

    #[test]
    fn ignored_colours_are_white_and_ignored_textures_show_the_colour_below() {
        let without_colors = city_model(
            &painted_house(),
            IgnoredAppearance {
                colors: true,
                textures: false,
            },
        );
        for height in [1.0, 3.0] {
            let material = mesh_at_height(&without_colors, height).material.as_ref();
            assert_eq!(material.unwrap().base_color_factor, [1.0; 4]);
        }
        let tiled = mesh_at_height(&without_colors, 2.0).material.as_ref();
        assert!(tiled.unwrap().texture.is_some());

        let without_textures = city_model(
            &painted_house(),
            IgnoredAppearance {
                colors: false,
                textures: true,
            },
        );
        let tiled = mesh_at_height(&without_textures, 2.0);
        assert!(tiled.texcoords.is_empty());
        let material = tiled.material.as_ref().unwrap();
        assert_eq!(material.base_color_factor, [1.0, 0.0, 0.5, 0.75]);
        assert!(material.texture.is_none());
    }

    #[test]
    fn an_implicit_geometry_is_placed_by_its_matrix_and_reference_point() {
        let placed = |shape: &str, x: u32| {
            format!(
                "<cityObjectMember><CityFurniture><lod3ImplicitRepresentation><ImplicitGeometry>\
                 <transformationMatrix>2 0 0 0 0 2 0 0 0 0 2 1 0 0 0 1</transformationMatrix>{shape}\
                 <referencePoint><gml:Point><gml:pos>{x} 50 7</gml:pos></gml:Point></referencePoint>\
                 </ImplicitGeometry></lod3ImplicitRepresentation></CityFurniture></cityObjectMember>"
            )
        };
        let shape = format!(
            "<relativeGMLGeometry><gml:MultiSurface gml:id=\"lamp\">{}</gml:MultiSurface>\
             </relativeGMLGeometry>",
            square_at(3)
        );
        let reused = "<relativeGMLGeometry xlink:href=\"#lamp\"/>";
        let model = city_model(
            &(placed(&shape, 100) + &placed(reused, 200)),
            IgnoredAppearance::default(),
        );

        let positions = &model.meshes[0].positions;
        assert_eq!(positions[0], [100.0, 50.0, 14.0]);
        assert_eq!(positions[2], [102.0, 52.0, 14.0]);
        assert_eq!(positions[4], [200.0, 50.0, 14.0]);
        assert_eq!(positions.len(), 8);
        assert_eq!(model.vertices_of_meshes[0][4].city_object, 1);
    }

    #[test]
    fn a_shape_repeated_past_the_memory_of_the_job_is_refused() {
        let implicit = |shape: &str| {
            format!(
                "<cityObjectMember><CityFurniture><lod3ImplicitRepresentation><ImplicitGeometry>\
                 <transformationMatrix>1 0 0 0 0 1 0 0 0 0 1 0 0 0 0 1</transformationMatrix>{shape}\
                 <referencePoint><gml:Point><gml:pos>0 0 0</gml:pos></gml:Point></referencePoint>\
                 </ImplicitGeometry></lod3ImplicitRepresentation></CityFurniture></cityObjectMember>"
            )
        };
        let shape = format!(
            "<relativeGMLGeometry><gml:MultiSurface gml:id=\"lamp\">{}</gml:MultiSurface>\
             </relativeGMLGeometry>",
            square_at(3)
        );
        let repeated = implicit("<relativeGMLGeometry xlink:href=\"#lamp\"/>").repeat(100);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lamps.gml");
        std::fs::write(
            &path,
            format!("<CityModel>{}{repeated}</CityModel>", implicit(&shape)),
        )
        .unwrap();

        assert!(read(&path, 400 * BYTES_HELD_PER_VERTEX).is_ok());
        let error = read(&path, 399 * BYTES_HELD_PER_VERTEX).unwrap_err();
        assert!(matches!(error, IngestError::TooLarge(_)), "{error}");

        let empty_shape = "<relativeGMLGeometry><gml:MultiSurface gml:id=\"lamp\">\
             <gml:Polygon></gml:Polygon></gml:MultiSurface></relativeGMLGeometry>";
        std::fs::write(
            &path,
            format!("<CityModel>{}{repeated}</CityModel>", implicit(empty_shape)),
        )
        .unwrap();
        let error = read(&path, 99 * BYTES_HELD_PER_VERTEX).unwrap_err();
        assert!(matches!(error, IngestError::TooLarge(_)), "{error}");
    }

    #[test]
    fn vertices_name_their_city_object_and_how_it_meets_the_ground() {
        let ground = format!(
            "<boundedBy><GroundSurface><lod2MultiSurface>{}</lod2MultiSurface></GroundSurface></boundedBy>",
            square_at(1)
        );
        let members = [
            format!(
                "<Building>{}<consistsOfBuildingPart><BuildingPart>{ground}</BuildingPart></consistsOfBuildingPart></Building>",
                solid(2, 5)
            ),
            format!("<Building>{}</Building>", solid(1, 6)),
            format!("<CityFurniture>{}</CityFurniture>", solid(1, 7)),
            format!("<LandUse><lod1MultiSurface>{}</lod1MultiSurface></LandUse>", square_at(8)),
        ]
        .map(|object| format!("<cityObjectMember>{object}</cityObjectMember>"))
        .concat();
        let envelope =
            "<gml:boundedBy><gml:Envelope srsName=\"EPSG:25832\"></gml:Envelope></gml:boundedBy>";
        let model = city_model(
            &format!("{envelope}{members}"),
            IgnoredAppearance::default(),
        );

        assert_eq!(model.srs_name.as_deref(), Some("EPSG:25832"));
        assert_eq!(
            model.city_objects,
            [
                GroundContact::StandsOnGroundSurface,
                GroundContact::Unknown,
                GroundContact::StandsOnLowestCorners,
                GroundContact::Lies,
            ]
        );
        let mesh = &model.meshes[0];
        for (position, vertex) in mesh.positions.iter().zip(&model.vertices_of_meshes[0]) {
            let (city_object, is_of_ground_surface) = match position[2] as u32 {
                1 => (0, true),
                5 => (0, false),
                height => (height - 5, false),
            };
            assert_eq!(vertex.city_object, city_object);
            assert_eq!(vertex.is_of_ground_surface, is_of_ground_surface);
        }
    }
}
