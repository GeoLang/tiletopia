use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;

use dgn_export::{Drawing, Shape};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tiletopia_ingest::ifc_edit::ifc_guid_of;
use tiletopia_ingest::ifc_property_write::step_string;
use tokio_util::sync::CancellationToken;

use crate::asset_failure::AssetFailure;

pub(crate) const DGN_EXTENSION: &str = "dgn";
// dgn-read and the tiling took 16 bytes of memory per byte of a 28 MB house
pub(crate) const DGN_PEAK_PER_SOURCE_BYTE: u64 = 20;

const MOST_DGN_BYTES: u64 = 50_000_000;
const COMPOUND_FILE_SIGNATURE: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
// type 9 at level 8, with the bit of a 3D file in the first of them
const V7_SIGNATURES: [[u8; 4]; 2] = [[0x08, 0x09, 0xFE, 0x02], [0xC8, 0x09, 0xFE, 0x02]];
const FARTHEST_FROM_LOCAL_ORIGIN_METRES: f64 = 10_000.0;
const SHOWN_PROPERTIES: [&str; 7] = [
    "DGN element",
    "Level",
    "Element ID",
    "Cell",
    "Graphic group",
    "Reference",
    "Text",
];

type Point = [f64; 3];
type FacesByColor<'a> = BTreeMap<[u8; 3], Vec<&'a [Point; 3]>>;

pub(crate) fn check_file(path: &Path) -> Result<(), String> {
    let mut file = File::open(path).map_err(|error| error.to_string())?;
    let bytes = file.metadata().map_err(|error| error.to_string())?.len();
    if bytes > MOST_DGN_BYTES {
        return Err(format!(
            "a DGN file can have up to {} MB, this one has {} MB",
            MOST_DGN_BYTES / 1_000_000,
            bytes.div_ceil(1_000_000)
        ));
    }
    let mut start = [0; 8];
    let is_dgn = file.read_exact(&mut start).is_ok()
        && (start == COMPOUND_FILE_SIGNATURE
            || V7_SIGNATURES
                .iter()
                .any(|signature| start.starts_with(signature)));
    if !is_dgn {
        return Err("this is not a DGN file".to_string());
    }
    Ok(())
}

pub(crate) fn write_ifc(
    dgn_path: &Path,
    ifc_path: &Path,
    crs: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, AssetFailure> {
    let source = std::fs::read(dgn_path)?;
    let design = dgn_read::read(&source)
        .map_err(|error| AssetFailure::UploadedData(format!("the DGN file: {}", error.0)))?;
    drop(source);
    let drawing = dgn_export::draw(&design);
    if drawing.full() {
        return Err(AssetFailure::UploadedData(format!(
            "the DGN file has more than {} triangles",
            dgn_export::MAX_TRIANGLES
        )));
    }
    if cancellation.is_cancelled() {
        return Err(AssetFailure::Cancelled);
    }

    let mut elements: BTreeMap<u64, FacesByColor> = BTreeMap::new();
    for prim in &drawing.prims {
        if let Shape::Faces(faces) = &prim.shape {
            elements
                .entry(prim.id)
                .or_default()
                .entry(prim.color)
                .or_default()
                .extend(faces);
        }
    }
    if elements.is_empty() {
        return Err(AssetFailure::UploadedData(
            "the DGN file has no surfaces or solids. A drawing can be uploaded as DXF".to_string(),
        ));
    }
    let map_origin = match crs {
        Some(_) => southwest_corner(&elements).map(f64::floor),
        None => {
            check_local_coordinates(&elements)?;
            [0.0; 2]
        }
    };

    let model = design.default_model();
    let name = model
        .and_then(|model| model.name.as_deref())
        .unwrap_or("DGN model");
    let mut writer = IfcWriter {
        ifc: BufWriter::new(File::create(ifc_path)?),
        last_id: 0,
        styles: HashMap::new(),
        used_keys: HashMap::new(),
        map_origin,
    };
    writer.write(&drawing, &elements, name, crs)?;

    let mut left_out = Vec::new();
    let without_faces = drawing.props.len() - elements.len();
    if without_faces > 0 {
        left_out.push(format!(
            "Lines, texts and dimensions were left out: {without_faces}."
        ));
    }
    if !drawing.skipped.is_empty() {
        left_out.push(format!(
            "Not shown, or shown in part: {}.",
            skipped_parts(&drawing)
        ));
    }
    let attached: Vec<&str> = design
        .references
        .iter()
        .filter(|reference| reference.model.is_none() || reference.model == model.map(|m| m.id))
        .map(|reference| reference.file_name.as_str())
        .filter(|file_name| !file_name.is_empty())
        .collect();
    if !attached.is_empty() {
        left_out.push(format!(
            "Attached files were not read: {}.",
            attached.join(", ")
        ));
    }
    Ok(left_out)
}

fn skipped_parts(drawing: &Drawing) -> String {
    let parts: Vec<String> = drawing
        .skipped
        .iter()
        .map(|(part, count)| {
            // dgn-read adds what it drew in parentheses, and lines are not in the tiles
            let name = part.split(" (").next().unwrap_or(part);
            format!("{name} {count}")
        })
        .collect();
    parts.join(", ")
}

fn corners<'a>(
    elements: &'a BTreeMap<u64, FacesByColor<'a>>,
) -> impl Iterator<Item = &'a Point> + 'a {
    elements
        .values()
        .flat_map(|by_color| by_color.values())
        .flatten()
        .flat_map(|face| face.iter())
}

fn southwest_corner(elements: &BTreeMap<u64, FacesByColor>) -> [f64; 2] {
    corners(elements).fold([f64::INFINITY; 2], |least, point| {
        [least[0].min(point[0]), least[1].min(point[1])]
    })
}

fn check_local_coordinates(elements: &BTreeMap<u64, FacesByColor>) -> Result<(), AssetFailure> {
    let nearest = corners(elements)
        .map(|point| point[0].hypot(point[1]))
        .fold(f64::INFINITY, f64::min);
    if nearest > FARTHEST_FROM_LOCAL_ORIGIN_METRES {
        return Err(AssetFailure::UploadedData(format!(
            "the model is {:.0} km from the origin of its DGN file, so it has the coordinates of a map. Upload it with their crs, such as EPSG:25832, in place of longitude and latitude",
            nearest / 1000.0
        )));
    }
    Ok(())
}

fn guid_of(key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    ifc_guid_of(u128::from_be_bytes(bytes))
}

fn references_to(ids: &[u64]) -> String {
    let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
    format!("({})", ids.join(","))
}

fn coordinates([x, y, z]: Point) -> String {
    format!("({x:.6},{y:.6},{z:.6})")
}

struct IfcWriter {
    ifc: BufWriter<File>,
    last_id: u64,
    styles: HashMap<[u8; 3], u64>,
    used_keys: HashMap<String, usize>,
    map_origin: [f64; 2],
}

impl IfcWriter {
    fn add(&mut self, entity: &str) -> std::io::Result<u64> {
        self.last_id += 1;
        writeln!(self.ifc, "#{}={entity};", self.last_id)?;
        Ok(self.last_id)
    }

    fn write(
        &mut self,
        drawing: &Drawing,
        elements: &BTreeMap<u64, FacesByColor>,
        name: &str,
        crs: Option<&str>,
    ) -> std::io::Result<()> {
        let name = step_string(name);
        write!(
            self.ifc,
            "ISO-10303-21;\nHEADER;\nFILE_DESCRIPTION(('ViewDefinition [ReferenceView]'),'2;1');\n\
             FILE_NAME({name},'1970-01-01T00:00:00',(''),(''),'tiletopia','MicroStation','');\n\
             FILE_SCHEMA(('IFC4'));\nENDSEC;\nDATA;\n"
        )?;
        let origin = self.add("IFCCARTESIANPOINT((0.,0.,0.))")?;
        let axes = self.add(&format!("IFCAXIS2PLACEMENT3D(#{origin},$,$)"))?;
        let context = self.add(&format!(
            "IFCGEOMETRICREPRESENTATIONCONTEXT($,'Model',3,1.E-05,#{axes},$)"
        ))?;
        let units = [
            "IFCSIUNIT(*,.LENGTHUNIT.,$,.METRE.)",
            "IFCSIUNIT(*,.AREAUNIT.,$,.SQUARE_METRE.)",
            "IFCSIUNIT(*,.VOLUMEUNIT.,$,.CUBIC_METRE.)",
            "IFCSIUNIT(*,.PLANEANGLEUNIT.,$,.RADIAN.)",
        ]
        .map(|unit| self.add(unit))
        .into_iter()
        .collect::<Result<Vec<u64>, _>>()?;
        let units = self.add(&format!("IFCUNITASSIGNMENT({})", references_to(&units)))?;
        if let Some(crs) = crs {
            let target = self.add(&format!(
                "IFCPROJECTEDCRS({},$,$,$,$,$,$)",
                step_string(crs)
            ))?;
            let [east, north] = self.map_origin;
            self.add(&format!(
                "IFCMAPCONVERSION(#{context},#{target},{east:.1},{north:.1},0.,1.,0.,1.)"
            ))?;
        }
        let project = self.add(&format!(
            "IFCPROJECT('{}',$,{name},$,$,$,$,(#{context}),#{units})",
            guid_of("project")
        ))?;
        let placement = self.add(&format!("IFCLOCALPLACEMENT($,#{axes})"))?;
        let building = self.add(&format!(
            "IFCBUILDING('{}',$,{name},$,$,#{placement},$,$,.ELEMENT.,$,$,$)",
            guid_of("building")
        ))?;
        self.add(&format!(
            "IFCRELAGGREGATES('{}',$,$,$,#{project},(#{building}))",
            guid_of("project contents")
        ))?;

        let mut written = Vec::new();
        for (id, _, properties) in &drawing.props {
            if let Some(faces) = elements.get(id)
                && let Some(shape) = self.write_shape(context, faces)?
            {
                written.push(self.write_element(*id, shape, properties)?);
            }
        }
        self.add(&format!(
            "IFCRELCONTAINEDINSPATIALSTRUCTURE('{}',$,$,$,{},#{building})",
            guid_of("building contents"),
            references_to(&written)
        ))?;
        self.ifc.write_all(b"ENDSEC;\nEND-ISO-10303-21;\n")?;
        self.ifc.flush()
    }

    fn write_shape(
        &mut self,
        context: u64,
        faces: &FacesByColor,
    ) -> std::io::Result<Option<PlacedShape>> {
        let Some(first) = faces.values().flatten().next().map(|face| face[0]) else {
            return Ok(None);
        };
        let [east, north] = self.map_origin;
        let mut items = Vec::new();
        for (color, faces) in faces {
            if let Some(item) = self.write_faces(faces, first)? {
                let style = self.style_of(*color)?;
                self.add(&format!("IFCSTYLEDITEM(#{item},(#{style}),$)"))?;
                items.push(item);
            }
        }
        if items.is_empty() {
            return Ok(None);
        }
        let point = self.add(&format!(
            "IFCCARTESIANPOINT({})",
            coordinates([first[0] - east, first[1] - north, first[2]])
        ))?;
        let axes = self.add(&format!("IFCAXIS2PLACEMENT3D(#{point},$,$)"))?;
        let placement = self.add(&format!("IFCLOCALPLACEMENT($,#{axes})"))?;
        let representation = self.add(&format!(
            "IFCSHAPEREPRESENTATION(#{context},'Body','Tessellation',{})",
            references_to(&items)
        ))?;
        let shape = self.add(&format!(
            "IFCPRODUCTDEFINITIONSHAPE($,$,(#{representation}))"
        ))?;
        Ok(Some(PlacedShape { placement, shape }))
    }

    fn write_faces(
        &mut self,
        faces: &[&[Point; 3]],
        origin: Point,
    ) -> std::io::Result<Option<u64>> {
        let mut places: HashMap<[i64; 3], usize> = HashMap::new();
        let mut points = Vec::new();
        let mut triangles = Vec::new();
        for face in faces {
            let corners = face.map(|corner| {
                let local: Point = std::array::from_fn(|axis| corner[axis] - origin[axis]);
                let micrometres = local.map(|value| (value * 1e6).round() as i64);
                *places.entry(micrometres).or_insert_with(|| {
                    points.push(coordinates(local));
                    points.len()
                })
            });
            let [a, b, c] = corners;
            if a != b && b != c && c != a {
                triangles.push(format!("({a},{b},{c})"));
            }
        }
        if triangles.is_empty() {
            return Ok(None);
        }
        let points = self.add(&format!("IFCCARTESIANPOINTLIST3D(({}))", points.join(",")))?;
        let faces = self.add(&format!(
            "IFCTRIANGULATEDFACESET(#{points},$,$,({}),$)",
            triangles.join(",")
        ))?;
        Ok(Some(faces))
    }

    fn style_of(&mut self, color: [u8; 3]) -> std::io::Result<u64> {
        if let Some(style) = self.styles.get(&color) {
            return Ok(*style);
        }
        let [red, green, blue] = color.map(|channel| f64::from(channel) / 255.0);
        let rgb = self.add(&format!("IFCCOLOURRGB($,{red:.6},{green:.6},{blue:.6})"))?;
        let shading = self.add(&format!("IFCSURFACESTYLESHADING(#{rgb},0.)"))?;
        let style = self.add(&format!("IFCSURFACESTYLE($,.BOTH.,(#{shading}))"))?;
        self.styles.insert(color, style);
        Ok(style)
    }

    fn write_element(
        &mut self,
        id: u64,
        PlacedShape { placement, shape }: PlacedShape,
        properties: &Value,
    ) -> std::io::Result<u64> {
        // v7 files have no element ids, so their elements are told apart by their order
        let key = match properties.get("Element ID") {
            Some(element_id) => format!(
                "element {element_id} {}",
                properties["Reference"].as_str().unwrap_or_default()
            ),
            None => format!("element at {id}"),
        };
        let uses = self.used_keys.entry(key.clone()).or_default();
        *uses += 1;
        let guid = guid_of(&format!("{key} {uses}"));

        let kind = properties["DGN element"].as_str().unwrap_or_default();
        let name = properties["Cell"]
            .as_str()
            .filter(|cell| !cell.is_empty())
            .unwrap_or(kind);
        let element = self.add(&format!(
            "IFCBUILDINGELEMENTPROXY('{guid}',$,{},$,{},#{placement},#{shape},$,$)",
            step_string(name),
            step_string(kind)
        ))?;
        let mut values = Vec::new();
        for property in SHOWN_PROPERTIES {
            let value = match &properties[property] {
                Value::Null => continue,
                Value::String(text) if text.is_empty() => continue,
                Value::String(text) => format!("IFCTEXT({})", step_string(text)),
                number => format!("IFCINTEGER({number})"),
            };
            values.push(self.add(&format!("IFCPROPERTYSINGLEVALUE('{property}',$,{value},$)"))?);
        }
        let set = self.add(&format!(
            "IFCPROPERTYSET('{}',$,'DGN',$,{})",
            guid_of(&format!("properties {guid}")),
            references_to(&values)
        ))?;
        self.add(&format!(
            "IFCRELDEFINESBYPROPERTIES('{}',$,$,$,(#{element}),#{set})",
            guid_of(&format!("defines {guid}"))
        ))?;
        Ok(element)
    }
}

struct PlacedShape {
    placement: u64,
    shape: u64,
}
