use super::appearance::LAYER_TRANSPARENCY_APPLICATION;
use super::{
    POLYLINE_3D, POLYLINE_CLOSED_IN_M, POLYLINE_POLYFACE_MESH, POLYLINE_POLYGON_MESH,
    VERTEX_HAS_POSITION,
};
use crate::IngestError;
use opendwg::bits::BitReader;
use opendwg::codec::{lz77_2007, rs2007, xor_r2004_file_header};
use opendwg::container::{self, SectionName};
use opendwg::object::{
    AcisPayload, DecodeCtx, Entity, EntityCommon, EntityList, Insert, LwPolyline, NonGraphical,
    ObjReader, Object, RawObject, XDataItem, decode_object, type_code,
};
use opendwg::section::acds::ACIS_SCHEMA;
use opendwg::section::{DataStorage, DxfClass, HeaderVars, classes, header, objmap};
use opendwg::{Color, Handle, Version};
use std::collections::HashMap;
use std::fmt::Display;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

const DATA_PAGE_BYTES: u64 = 0x7400;
const R2007_DATA_PAGE_BYTES: u64 = 0x1F000;

// opendwg's object map has 16 bytes for each entry, and a DWG stores one in 2 or more
const MAP_BYTES_PER_STORED_BYTE: u64 = 8;
// an LWPOLYLINE vertex that repeats the one before it takes 4 bits, and 16 bytes once decoded
const DECODED_BYTES_PER_STORED_BYTE: u64 = 32;

// a SAT line past this length goes on in a group 3
const SAT_GROUP_CHARACTERS: usize = 255;
const BINARY_GROUP_BYTES: usize = 127;

struct DwgFile {
    version: Version,
    code_page: u16,
    header: HeaderVars,
    classes: Vec<DxfClass>,
    objects: Vec<u8>,
    objects_base: u64,
    locations: Vec<(Handle, u64)>,
    modeler_data: Vec<u8>,
    bytes_held: u64,
}

fn dwg_error(error: opendwg::Error) -> IngestError {
    IngestError::ParseError(match error {
        opendwg::Error::UnsupportedVersion(version) if version.starts_with("AC") => format!(
            "the DWG has version {version}, and versions from AC1015 (AutoCAD 2000) to AC1032 \
             (AutoCAD 2018) are read: save the drawing as one of those"
        ),
        opendwg::Error::UnsupportedVersion(_) => {
            "the file does not start with a DWG version".to_string()
        }
        other => format!("DWG: {other}"),
    })
}

fn little_endian(bytes: &[u8], at: u64, count: usize) -> Option<u64> {
    let at = usize::try_from(at).ok()?;
    let mut value = [0; 8];
    value[..count].copy_from_slice(bytes.get(at..at.checked_add(count)?)?);
    Some(u64::from_le_bytes(value))
}

fn most_unpacked_bytes(bytes: &[u8]) -> Option<u64> {
    // opendwg unpacks a file to at most a full data page for each entry of its page map
    let page_bytes = match bytes.get(..6)? {
        b"AC1015" => 0,
        b"AC1021" => {
            const CODEWORDS: usize = 3;
            let encoded = bytes.get(0x80..0x80 + CODEWORDS * 255)?;
            let decoded = rs2007::decode(encoded, CODEWORDS, 239, CODEWORDS).ok()?;
            let packed_bytes = little_endian(&decoded, 0x18, 4)? as u32 as i32;
            let packed = decoded.get(0x20..)?;
            let file_header = if packed_bytes < 0 {
                packed.to_vec()
            } else {
                lz77_2007::decompress(packed.get(..packed_bytes as usize)?, 0x110).ok()?
            };
            let page_map_bytes = little_endian(&file_header, 0x58, 8)?;
            (page_map_bytes / 16).saturating_mul(R2007_DATA_PAGE_BYTES)
        }
        _ => {
            let mut file_header: [u8; 0x6C] = bytes.get(0x80..0xEC)?.try_into().ok()?;
            xor_r2004_file_header(&mut file_header);
            let page_map_address = little_endian(&file_header, 0x54, 8)?.checked_add(0x100)?;
            let page_map_bytes = little_endian(bytes, page_map_address.checked_add(4)?, 4)?;
            (page_map_bytes / 8).saturating_mul(DATA_PAGE_BYTES)
        }
    };
    Some(page_bytes.saturating_add(bytes.len() as u64))
}

fn check_bytes(what: &str, bytes: u64, max_bytes_held: u64) -> Result<(), IngestError> {
    if bytes > max_bytes_held {
        return Err(IngestError::TooLarge(format!(
            "{what} up to {bytes} bytes, past the {max_bytes_held} byte limit"
        )));
    }
    Ok(())
}

fn read_file(path: &Path, max_bytes_held: u64) -> Result<DwgFile, IngestError> {
    check_bytes(
        "the DWG takes",
        std::fs::metadata(path)?.len(),
        max_bytes_held,
    )?;
    let bytes = std::fs::read(path)?;
    if let Some(unpacked) = most_unpacked_bytes(&bytes) {
        check_bytes("the DWG unpacks to", unpacked, max_bytes_held)?;
    }
    let mut raw = container::read(&bytes).map_err(dwg_error)?;
    drop(bytes);
    for warning in &raw.warnings {
        tracing::warn!("{}: {warning}", path.display());
    }

    let mut section = |name| raw.sections.remove(&name).unwrap_or_default();
    let object_map = section(SectionName::Handles);
    let header_section = section(SectionName::Header);
    let classes_section = section(SectionName::Classes);
    let objects = section(SectionName::Objects);
    let modeler_data = section(SectionName::AcDsPrototype);
    let bytes_held = (object_map.len() as u64 * MAP_BYTES_PER_STORED_BYTE)
        .saturating_add(objects.len() as u64)
        // opendwg copies each solid's data out of its section
        .saturating_add(2 * modeler_data.len() as u64);
    check_bytes("the DWG's objects take", bytes_held, max_bytes_held)?;

    let mut locations = objmap::decode(&object_map).map_err(dwg_error)?;
    locations.sort_by_key(|&(handle, _)| handle);
    Ok(DwgFile {
        version: raw.version,
        code_page: raw.codepage,
        header: header::decode(&header_section, raw.version, raw.codepage).map_err(dwg_error)?,
        classes: classes::decode(&classes_section, raw.version, raw.codepage).map_err(dwg_error)?,
        objects,
        objects_base: raw.objects_base,
        locations,
        modeler_data,
        bytes_held,
    })
}

pub(super) fn insertion_units(path: &Path, max_bytes_held: u64) -> Result<i64, IngestError> {
    // uploads are checked side by side, and each unpacked drawing may fill the limit
    static UNPACKING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = UNPACKING.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(i64::from(read_file(path, max_bytes_held)?.header.insunits))
}

struct Objects<'a> {
    file: &'a DwgFile,
    context: DecodeCtx<'a>,
    most_object_bytes: u64,
    // every object is read once, and an entity list that loops or repeats uses this up
    unread_bytes: u64,
}

impl<'a> Objects<'a> {
    fn stored(&self, handle: Handle) -> Option<&'a [u8]> {
        let file = self.file;
        let first = file.locations.partition_point(|&(other, _)| other < handle);
        let &(found, location) = file.locations.get(first)?;
        let start = usize::try_from(location.checked_sub(file.objects_base)?).ok()?;
        file.objects.get(start..).filter(|_| found == handle)
    }

    fn read(&mut self, handle: Handle) -> Result<Object, IngestError> {
        let file = self.file;
        let malformed =
            |problem: String| IngestError::ParseError(format!("DWG object {handle}: {problem}"));
        let stored = self
            .stored(handle)
            .ok_or_else(|| malformed("another object names it, and the file lacks it".into()))?;
        let (_, preamble) = ObjReader::split(stored, file.version, file.code_page)
            .map_err(|error| malformed(error.to_string()))?;
        let object_bytes = u64::from(preamble.size_bytes);
        if object_bytes > self.most_object_bytes {
            return Err(IngestError::TooLarge(format!(
                "DWG object {handle} has {object_bytes} bytes, past the {} byte limit",
                self.most_object_bytes
            )));
        }
        self.unread_bytes = self
            .unread_bytes
            .checked_sub(object_bytes)
            .ok_or_else(|| malformed("the entity lists name objects more than once".into()))?;
        self.context.diagnostics.clear();
        decode_object(stored, handle, &mut self.context)
            .map_err(|error| malformed(error.to_string()))
    }

    fn read_record(&mut self, handle: Handle) -> Result<NonGraphical, IngestError> {
        match self.read(handle)? {
            Object::Other { object, .. } => Ok(object),
            _ => Err(IngestError::ParseError(format!(
                "DWG object {handle} is an entity where a table record belongs"
            ))),
        }
    }

    fn table_entries(&mut self, control: Handle) -> Result<Vec<Handle>, IngestError> {
        match self.read_record(control)? {
            NonGraphical::TableControl(table) => Ok(table.entries),
            _ => Err(IngestError::ParseError(format!(
                "DWG object {control} is not a table"
            ))),
        }
    }

    fn undecoded(&self, handle: Handle, kind: &str) -> IngestError {
        let reasons: Vec<&str> = self
            .context
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        IngestError::ParseError(format!(
            "DWG object {handle}, a {kind}: {}",
            reasons.join(", ")
        ))
    }
}

#[derive(Default)]
struct EntityWalk {
    place: usize,
    next: Handle,
}

impl EntityWalk {
    fn first(list: &EntityList) -> Self {
        Self {
            place: 0,
            next: match list {
                EntityList::Linked { first, .. } => *first,
                EntityList::Owned(handles) => handles.first().copied().unwrap_or_default(),
            },
        }
    }

    fn handle(&self, list: &EntityList) -> Option<Handle> {
        match list {
            EntityList::Linked { .. } => Some(self.next).filter(|&next| next != Handle(0)),
            EntityList::Owned(handles) => handles.get(self.place).copied(),
        }
    }

    fn step(&mut self, list: &EntityList, current: Handle, common: &EntityCommon) {
        self.place += 1;
        if let EntityList::Linked { last, .. } = list {
            self.next = match common.prev_next {
                _ if current == *last => Handle(0),
                Some((_, next)) => next,
                // an R2000 entity that stores no links is followed by the next handle
                None => Handle(current.0.saturating_add(1)),
            };
        }
    }
}

struct DxfText {
    text: String,
    max_bytes: u64,
}

impl DxfText {
    fn group(&mut self, code: i32, value: impl Display) {
        self.text.push_str(&format!("{code}\n{value}\n"));
    }

    fn name(&mut self, code: i32, name: &str) {
        self.group(code, name.replace(['\r', '\n'], " "));
    }

    fn real(&mut self, code: i32, value: f64) {
        self.group(code, format_args!("{value:?}"));
    }

    fn point(&mut self, code: i32, point: [f64; 3]) {
        for (axis, value) in (0..).zip(point) {
            self.real(code + 10 * axis, value);
        }
    }

    fn check_length(&self) -> Result<(), IngestError> {
        check_bytes(
            "the DWG's objects and entities take",
            self.text.len() as u64,
            self.max_bytes,
        )
    }

    fn color(&mut self, color: &Color) {
        match color {
            Color::ByBlock => self.group(62, 0),
            Color::Index(index) => self.group(62, index),
            Color::Rgb { r, g, b } => {
                self.group(420, u32::from_be_bytes([0, *r, *g, *b]));
            }
            Color::Book { rgb, .. } => self.group(420, rgb & 0xFF_FFFF),
            _ => {}
        }
    }

    fn extrusion(&mut self, thickness: f64, direction: [f64; 3]) {
        if thickness != 0.0 {
            self.real(39, thickness);
        }
        self.point(210, direction);
    }

    fn binary(&mut self, code: i32, bytes: &[u8]) {
        for chunk in bytes.chunks(BINARY_GROUP_BYTES) {
            let digits: String = chunk.iter().map(|byte| format!("{byte:02X}")).collect();
            self.group(code, digits);
        }
    }

    fn sat(&mut self, encrypted: &[u8]) {
        self.group(70, 1);
        let text: String = encrypted.iter().map(|&byte| char::from(byte)).collect();
        for line in text.lines() {
            // a DXF has the text encrypted as a DWG does, with a space after each caret
            let characters: Vec<char> = line.replace('^', "^ ").chars().collect();
            let mut code = 1;
            for part in characters.chunks(SAT_GROUP_CHARACTERS) {
                self.group(code, part.iter().collect::<String>());
                code = 3;
            }
        }
    }

    fn lightweight_polyline(&mut self, polyline: &LwPolyline) {
        self.extrusion(polyline.thickness, polyline.extrusion);
        if polyline.closed() {
            self.group(70, POLYLINE_CLOSED_IN_M);
        }
        self.real(38, polyline.elevation);
        self.real(43, polyline.const_width);
        for (place, [x, y]) in polyline.points.iter().enumerate() {
            self.real(10, *x);
            self.real(20, *y);
            if let Some(&[start, end]) = polyline.widths.get(place) {
                self.real(40, start);
                self.real(41, end);
            }
            if let Some(&bulge) = polyline.bulges.get(place) {
                self.real(42, bulge);
            }
        }
    }

    fn subdivision_mesh(&mut self, mesh: &RawObject) -> opendwg::Result<()> {
        // ACadSharp (MIT) reads these fields in this order, and the DWG specification leaves MESH out
        let mut data = BitReader::with_bit_limit(&mesh.data, mesh.data_bits);
        let _version = data.read_bs()?;
        let _blends_creases = data.read_b()?;
        self.group(91, data.read_bl()?);
        let vertices = data.read_bl()?;
        self.group(92, vertices);
        for _ in 0..vertices {
            self.point(10, data.read_3bd()?);
        }
        let face_entries = data.read_bl()?;
        self.group(93, face_entries);
        for _ in 0..face_entries {
            self.group(90, data.read_bl()?);
        }
        Ok(())
    }
}

fn dxf_type_name(name: &str) -> &str {
    match name {
        "MINSERT" => "INSERT",
        "LARGE_RADIAL_DIMENSION" | "ARC_DIMENSION" => name,
        _ if name.starts_with("DIMENSION_") => "DIMENSION",
        _ if name.starts_with("POLYLINE_") => "POLYLINE",
        _ if name.starts_with("VERTEX_") => "VERTEX",
        _ => name,
    }
}

struct Converter<'a> {
    objects: Objects<'a>,
    dxf: DxfText,
    layer_names: HashMap<Handle, String>,
    block_names: HashMap<Handle, String>,
    book_colors: HashMap<Handle, u32>,
    binary_solids: Vec<(Handle, Vec<u8>)>,
}

impl<'a> Converter<'a> {
    fn new(file: &'a DwgFile, bytes_left: u64) -> Self {
        Self {
            objects: Objects {
                context: DecodeCtx::new(file.version, file.code_page, &file.classes),
                most_object_bytes: bytes_left / DECODED_BYTES_PER_STORED_BYTE,
                unread_bytes: 2 * file.objects.len() as u64,
                file,
            },
            dxf: DxfText {
                text: String::new(),
                max_bytes: bytes_left,
            },
            layer_names: HashMap::new(),
            block_names: HashMap::new(),
            book_colors: HashMap::new(),
            binary_solids: Vec::new(),
        }
    }

    fn layers(&mut self) -> Result<(), IngestError> {
        self.dxf.group(0, "SECTION");
        self.dxf.group(2, "TABLES");
        let header = &self.objects.file.header;
        let mut transparency_application = None;
        for handle in self.objects.table_entries(header.appid_control)? {
            // autocad leaves the handle of an erased record in its table, or a null one
            if self.objects.stored(handle).is_none() {
                continue;
            }
            if let NonGraphical::AppId(application) = self.objects.read_record(handle)?
                && application.entry.name == LAYER_TRANSPARENCY_APPLICATION
            {
                transparency_application = Some(handle);
            }
        }
        for handle in self.objects.table_entries(header.layer_control)? {
            if self.objects.stored(handle).is_none() {
                continue;
            }
            let Object::Other {
                common,
                object: NonGraphical::Layer(layer),
            } = self.objects.read(handle)?
            else {
                return Err(self.objects.undecoded(handle, "layer"));
            };
            self.dxf.group(0, "LAYER");
            self.dxf.name(2, &layer.entry.name);
            self.dxf.group(70, i32::from(layer.frozen));
            let index = match layer.color {
                Color::Index(index) => i32::from(index),
                _ => 7,
            };
            self.dxf.group(62, if layer.off { -index } else { index });
            if !matches!(layer.color, Color::Index(_)) {
                self.dxf.color(&layer.color);
            }
            for extended in &common.xdata {
                if Some(extended.app) != transparency_application {
                    continue;
                }
                self.dxf.group(1001, LAYER_TRANSPARENCY_APPLICATION);
                for item in &extended.items {
                    if let XDataItem::Long(value) = item {
                        self.dxf.group(1071, value);
                    }
                }
            }
            self.layer_names.insert(handle, layer.entry.name);
            self.dxf.check_length()?;
        }
        self.dxf.group(0, "ENDSEC");
        Ok(())
    }

    fn blocks(&mut self) -> Result<(), IngestError> {
        let header = &self.objects.file.header;
        let drawn_as_entities = [
            header.block_record_model_space,
            header.block_record_paper_space,
        ];
        let entries = self.objects.table_entries(header.block_control)?;
        let mut blocks = Vec::new();
        for (place, handle) in entries.into_iter().enumerate() {
            if self.objects.stored(handle).is_none() || drawn_as_entities.contains(&handle) {
                continue;
            }
            let NonGraphical::BlockRecord(record) = self.objects.read_record(handle)? else {
                return Err(self.objects.undecoded(handle, "block"));
            };
            let mut name = record.entry.name;
            let is_paper = name.to_uppercase().starts_with("*PAPER_SPACE");
            // autocad leaves the number of a block such as *U7 out of a DWG, and writes its place in the table to a DXF
            if name.starts_with('*') && !name.ends_with(|end: char| end.is_ascii_digit()) {
                name.push_str(&place.to_string());
            }
            blocks.push((name.clone(), record.base_point, record.entities, is_paper));
            self.block_names.insert(handle, name);
        }

        self.dxf.group(0, "SECTION");
        self.dxf.group(2, "BLOCKS");
        for (name, base_point, entities, is_paper) in blocks {
            self.dxf.group(0, "BLOCK");
            self.dxf.name(2, &name);
            self.dxf.point(10, base_point);
            self.entity_list(&entities, is_paper)?;
            self.dxf.group(0, "ENDBLK");
        }
        self.dxf.group(0, "ENDSEC");
        Ok(())
    }

    fn drawn_entities(&mut self) -> Result<(), IngestError> {
        let header = &self.objects.file.header;
        self.dxf.group(0, "SECTION");
        self.dxf.group(2, "ENTITIES");
        for (space, is_paper) in [
            (header.block_record_model_space, false),
            (header.block_record_paper_space, true),
        ] {
            let NonGraphical::BlockRecord(record) = self.objects.read_record(space)? else {
                return Err(self.objects.undecoded(space, "block"));
            };
            self.entity_list(&record.entities, is_paper)?;
        }
        self.dxf.group(0, "ENDSEC");
        Ok(())
    }

    fn entity_list(&mut self, list: &EntityList, is_paper: bool) -> Result<(), IngestError> {
        let mut walk = EntityWalk::first(list);
        while let Some(handle) = walk.handle(list) {
            let object = self.objects.read(handle)?;
            let name = object.type_name().into_owned();
            let Object::Entity { common, entity } = object else {
                return Err(self.objects.undecoded(handle, "entity of a block"));
            };
            self.dxf.group(0, dxf_type_name(&name));
            if is_paper {
                self.dxf.group(67, 1);
            }
            self.common_groups(handle, &common)?;
            self.entity_groups(handle, &name, &entity, is_paper)?;
            self.dxf.check_length()?;
            walk.step(list, handle, &common);
        }
        Ok(())
    }

    fn common_groups(&mut self, handle: Handle, common: &EntityCommon) -> Result<(), IngestError> {
        self.dxf.group(5, handle);
        // writers other than autocad leave an entity's layer null, which autocad's AUDIT sets to layer 0
        if common.layer != Handle(0) {
            let layer = self.layer_names.get(&common.layer).ok_or_else(|| {
                IngestError::ParseError(format!(
                    "DWG object {handle} is on layer {}, which the file lacks",
                    common.layer
                ))
            })?;
            self.dxf.name(8, layer);
        }
        if common.invisible {
            self.dxf.group(60, 1);
        }
        self.dxf.color(&common.color);
        if let Some(book_color) = common.color_book {
            let rgb = self.book_color(book_color)?;
            self.dxf.group(420, rgb);
        }
        if let Some(transparency) = common.transparency {
            self.dxf.group(440, transparency);
        }
        Ok(())
    }

    fn book_color(&mut self, handle: Handle) -> Result<u32, IngestError> {
        if let Some(&rgb) = self.book_colors.get(&handle) {
            return Ok(rgb);
        }
        let NonGraphical::Unknown(color) = self.objects.read_record(handle)? else {
            return Err(self.objects.undecoded(handle, "color of a color book"));
        };
        let mut data = BitReader::with_bit_limit(&color.data, color.data_bits);
        let rgb = data
            .read_bs()
            .and_then(|_index| data.read_bl())
            .map_err(dwg_error)? as u32
            & 0xFF_FFFF;
        self.book_colors.insert(handle, rgb);
        Ok(rgb)
    }

    fn entity_groups(
        &mut self,
        handle: Handle,
        name: &str,
        entity: &Entity,
        is_paper: bool,
    ) -> Result<(), IngestError> {
        let dxf = &mut self.dxf;
        match entity {
            Entity::Line(line) => {
                dxf.extrusion(line.thickness, line.extrusion);
                dxf.point(10, line.start);
                dxf.point(11, line.end);
            }
            Entity::Circle(circle) => {
                dxf.extrusion(circle.thickness, circle.extrusion);
                dxf.point(10, circle.center);
                dxf.real(40, circle.radius);
            }
            Entity::Arc(arc) => {
                dxf.extrusion(arc.circle.thickness, arc.circle.extrusion);
                dxf.point(10, arc.circle.center);
                dxf.real(40, arc.circle.radius);
                dxf.real(50, arc.start_angle.to_degrees());
                dxf.real(51, arc.end_angle.to_degrees());
            }
            Entity::Solid(solid) => {
                dxf.extrusion(solid.thickness, solid.extrusion);
                for (code, [x, y]) in (10..).zip(solid.corners) {
                    dxf.point(code, [x, y, solid.elevation]);
                }
            }
            Entity::Trace(trace) => {
                dxf.extrusion(trace.thickness, trace.extrusion);
                for (code, [x, y]) in (10..).zip(trace.corners) {
                    dxf.point(code, [x, y, trace.elevation]);
                }
            }
            Entity::Face3d(face) => {
                for (code, corner) in (10..).zip(face.corners) {
                    dxf.point(code, corner);
                }
            }
            Entity::LwPolyline(polyline) => dxf.lightweight_polyline(polyline),
            Entity::Polyline2d(polyline) => {
                dxf.extrusion(polyline.thickness, polyline.extrusion);
                dxf.group(70, polyline.flags);
                dxf.real(30, polyline.elevation);
                dxf.real(40, polyline.start_width);
                dxf.real(41, polyline.end_width);
                self.vertices(&polyline.vertices)?;
            }
            Entity::Polyline3d(polyline) => {
                let closed = i64::from(polyline.closed_flags) & POLYLINE_CLOSED_IN_M;
                dxf.group(70, POLYLINE_3D | closed);
                self.vertices(&polyline.vertices)?;
            }
            Entity::PolyfaceMesh(mesh) => {
                dxf.group(70, POLYLINE_POLYFACE_MESH);
                self.vertices(&mesh.vertices)?;
            }
            Entity::PolygonMesh(mesh) => {
                dxf.group(70, i64::from(mesh.flags) | POLYLINE_POLYGON_MESH);
                dxf.group(71, mesh.m_count);
                dxf.group(72, mesh.n_count);
                self.vertices(&mesh.vertices)?;
            }
            Entity::Insert(insert) => self.insert(handle, insert, is_paper)?,
            Entity::MInsert(array) => {
                dxf.group(70, array.columns);
                dxf.group(71, array.rows);
                dxf.real(44, array.column_spacing);
                dxf.real(45, array.row_spacing);
                self.insert(handle, &array.insert, is_paper)?;
            }
            Entity::Text(text) => dxf.real(39, text.thickness),
            Entity::Attrib(attribute) => dxf.real(39, attribute.text.thickness),
            Entity::AttDef(definition) => dxf.real(39, definition.attrib.text.thickness),
            Entity::Point(point) => dxf.real(39, point.thickness),
            Entity::Shape(shape) => dxf.real(39, shape.thickness),
            Entity::Acis(solid) => match &solid.payload {
                AcisPayload::SatBlocks { data, .. } => dxf.sat(data),
                AcisPayload::Inline { data, .. } => {
                    self.binary_solids.push((handle, data.clone()));
                }
                AcisPayload::DataStorage { .. } | AcisPayload::Empty => {}
            },
            Entity::Unknown(mesh) if mesh.class_name.as_deref() == Some("MESH") => dxf
                .subdivision_mesh(mesh)
                .map_err(|error| IngestError::ParseError(format!("DWG MESH {handle}: {error}")))?,
            // opendwg 0.1.0 cannot decode some solids of AutoCAD 2018, and their SAB is outside the entity
            Entity::Unknown(solid)
                if self.objects.file.version >= Version::R2013
                    && [type_code::REGION, type_code::SOLID3D, type_code::BODY]
                        .contains(&solid.type_code) => {}
            Entity::Unknown(entity) if entity.class_name.is_none() => {
                return Err(self.objects.undecoded(handle, name));
            }
            _ => {}
        }
        Ok(())
    }

    fn insert(
        &mut self,
        handle: Handle,
        insert: &Insert,
        is_paper: bool,
    ) -> Result<(), IngestError> {
        let name = self.block_names.get(&insert.block).ok_or_else(|| {
            IngestError::ParseError(format!(
                "DWG INSERT {handle} names block {}, which the file lacks",
                insert.block
            ))
        })?;
        self.dxf.name(2, name);
        self.dxf.point(10, insert.insertion);
        for (code, scale) in (41..).zip(insert.scale) {
            self.dxf.real(code, scale);
        }
        self.dxf.real(50, insert.rotation.to_degrees());
        self.dxf.point(210, insert.extrusion);
        self.entity_list(&insert.attribs, is_paper)
    }

    fn vertices(&mut self, list: &EntityList) -> Result<(), IngestError> {
        let mut walk = EntityWalk::first(list);
        while let Some(handle) = walk.handle(list) {
            let Object::Entity { common, entity } = self.objects.read(handle)? else {
                return Err(self.objects.undecoded(handle, "vertex of a polyline"));
            };
            self.dxf.group(0, "VERTEX");
            match &entity {
                Entity::Vertex2d(vertex) => {
                    self.dxf.group(70, vertex.flags);
                    self.dxf.point(10, vertex.point);
                    self.dxf.real(40, vertex.start_width);
                    self.dxf.real(41, vertex.end_width);
                    self.dxf.real(42, vertex.bulge);
                }
                Entity::Vertex3d(vertex) => {
                    self.dxf.group(70, vertex.flags);
                    self.dxf.point(10, vertex.point);
                }
                Entity::VertexMesh(vertex) | Entity::VertexPface(vertex) => {
                    self.dxf
                        .group(70, i64::from(vertex.flags) | VERTEX_HAS_POSITION);
                    self.dxf.point(10, vertex.point);
                }
                Entity::VertexPfaceFace(face) => {
                    self.dxf.group(70, 128);
                    for (code, index) in (71..).zip(face.indices) {
                        self.dxf.group(code, index);
                    }
                }
                _ => return Err(self.objects.undecoded(handle, "vertex of a polyline")),
            }
            self.dxf.check_length()?;
            walk.step(list, handle, &common);
        }
        self.dxf.group(0, "SEQEND");
        Ok(())
    }

    fn modeler_records(&mut self) -> Result<(), IngestError> {
        let stored = match self.objects.file.modeler_data.as_slice() {
            [] => None,
            section => DataStorage::parse(section)
                .inspect_err(|error| {
                    tracing::warn!("the DWG's solids have no data that can be read: {error}");
                })
                .ok(),
        };
        let records = stored.iter().flat_map(|stored| {
            let schema = stored.schema_index(ACIS_SCHEMA);
            stored
                .records
                .iter()
                .filter(move |record| Some(record.schema) == schema)
                .map(|record| (record.handle, record.data.as_slice()))
        });
        let inline = self
            .binary_solids
            .iter()
            .map(|(handle, data)| (*handle, data.as_slice()));
        self.dxf.group(0, "SECTION");
        self.dxf.group(2, "ACDSDATA");
        for (handle, data) in inline.chain(records) {
            self.dxf.group(0, "ACDSRECORD");
            self.dxf.group(2, "AcDbDs::ID");
            self.dxf.group(320, handle);
            self.dxf.group(2, "ASM_Data");
            self.dxf.group(94, data.len());
            self.dxf.binary(310, data);
            self.dxf.check_length()?;
        }
        self.dxf.group(0, "ENDSEC");
        Ok(())
    }
}

pub(super) fn as_dxf(path: &Path, max_bytes_held: u64) -> Result<String, IngestError> {
    let file = read_file(path, max_bytes_held)?;
    let bytes_left = max_bytes_held.saturating_sub(file.bytes_held);
    let mut converter = Converter::new(&file, bytes_left);
    converter.dxf.group(0, "SECTION");
    converter.dxf.group(2, "HEADER");
    converter.dxf.group(9, "$INSUNITS");
    converter.dxf.group(70, file.header.insunits);
    // GroupReader decodes text as utf-8 from this release on
    converter.dxf.group(9, "$ACADVER");
    converter.dxf.group(1, "AC1032");
    converter.dxf.group(0, "ENDSEC");
    converter.layers()?;
    converter.blocks()?;
    converter.drawn_entities()?;
    converter.modeler_records()?;
    converter.dxf.group(0, "EOF");
    Ok(converter.dxf.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MeshData;
    use crate::dxf_reader::{DrawingUnit, read};
    use opendwg::Drawing;
    use opendwg::object::{AcisEntity, AcisGuid, AcisKind, Layer, Line, MInsert};
    use std::path::PathBuf;

    const METRES: i16 = 6;
    const ENOUGH: u64 = 1 << 28;
    const SQUARE: [[f64; 2]; 4] = [[0.0, 0.0], [3.0, 0.0], [3.0, 3.0], [0.0, 3.0]];

    fn save(directory: &tempfile::TempDir, drawing: &Drawing) -> PathBuf {
        let path = directory.path().join("drawing.dwg");
        std::fs::write(&path, drawing.to_bytes().unwrap()).unwrap();
        path
    }

    fn drawing_in(unit: i16) -> Drawing {
        let mut drawing = Drawing::new();
        drawing.header.insunits = unit;
        drawing
    }

    fn thick_line(thickness: f64) -> Entity {
        let mut line = Line::new([0.0, 0.0, 1.0], [2.0, 0.0, 1.0]);
        line.thickness = thickness;
        line.into()
    }

    fn drawing_with_a_block() -> (Drawing, String) {
        let mut drawing = drawing_in(METRES);
        let mut walls = Layer::new("Wände");
        walls.color = Color::Index(1);
        let walls = drawing.add_layer(walls).unwrap();
        let mut hidden = Layer::new("hidden");
        hidden.off = true;
        let hidden = drawing.add_layer(hidden).unwrap();

        let column = drawing.add_block("column").unwrap();
        let outline = LwPolyline {
            flags: opendwg::object::LWPOLYLINE_CLOSED,
            const_width: 0.0,
            elevation: 0.0,
            thickness: 5.0,
            extrusion: [0.0, 0.0, 1.0],
            points: SQUARE.to_vec(),
            bulges: Vec::new(),
            vertex_ids: Vec::new(),
            widths: Vec::new(),
            read_points: Default::default(),
        };
        let mut common = EntityCommon::new(walls);
        common.color = Color::Rgb { r: 0, g: 0, b: 255 };
        let outline = drawing
            .add_entity(column, common, Entity::LwPolyline(Box::new(outline)))
            .unwrap();

        let model_space = drawing.model_space();
        let array = MInsert {
            insert: Insert::new(column, [10.0, 0.0, 0.0]),
            columns: 2,
            rows: 1,
            column_spacing: 20.0,
            row_spacing: 0.0,
            read_attrib_code: Default::default(),
        };
        for (layer, entity) in [
            (walls, Entity::MInsert(array)),
            (walls, thick_line(4.0)),
            (hidden, thick_line(4.0)),
            (walls, thick_line(0.0)),
        ] {
            drawing
                .add_entity(model_space, EntityCommon::new(layer), entity)
                .unwrap();
        }
        (drawing, outline.to_string())
    }

    fn corners(mesh: &MeshData) -> [[f64; 3]; 2] {
        let far = |pick: fn(f64, f64) -> f64| {
            [0, 1, 2].map(|axis| {
                mesh.positions
                    .iter()
                    .map(|position| position[axis])
                    .reduce(pick)
                    .unwrap()
            })
        };
        [far(f64::min), far(f64::max)]
    }

    #[test]
    fn blocks_layers_colors_and_thickness_of_a_dwg_are_tiled() {
        let directory = tempfile::tempdir().unwrap();
        let (drawing, outline_handle) = drawing_with_a_block();
        let meshes = read(&save(&directory, &drawing), ENOUGH, None).unwrap();

        assert_eq!(meshes.len(), 3);
        let line = meshes[0].drawing.as_ref().unwrap();
        assert_eq!((line.entity_type.as_str(), &line.block), ("LINE", &None));
        assert_eq!(meshes[0].element_color, Some([255, 0, 0, 255]));
        assert_eq!(corners(&meshes[0]), [[0.0, 0.0, 1.0], [2.0, 0.0, 5.0]]);
        for (mesh, x) in meshes[1..].iter().zip([10.0, 30.0]) {
            let outline = mesh.drawing.as_ref().unwrap();
            assert_eq!(outline.layer, "Wände");
            assert_eq!(outline.entity_type, "LWPOLYLINE");
            assert_eq!(outline.block.as_deref(), Some("column"));
            assert_eq!(outline.handle.as_ref(), Some(&outline_handle));
            assert_eq!(mesh.element_color, Some([0, 0, 255, 255]));
            assert_eq!(corners(mesh), [[x, 0.0, 0.0], [x + 3.0, 3.0, 5.0]]);
        }
    }

    #[test]
    fn a_dwg_with_no_unit_needs_one_and_an_old_dwg_names_the_versions_read() {
        let directory = tempfile::tempdir().unwrap();
        let mut unitless = drawing_in(0);
        let (layer, model_space) = (unitless.header.clayer, unitless.model_space());
        unitless
            .add_entity(model_space, EntityCommon::new(layer), thick_line(1.0))
            .unwrap();
        let path = save(&directory, &unitless);
        let error = read(&path, ENOUGH, None).unwrap_err().to_string();
        assert!(error.contains("units field"), "{error}");
        let inches = DrawingUnit::named("inches").unwrap();
        let meshes = read(&path, ENOUGH, Some(inches)).unwrap();
        assert_eq!(corners(&meshes[0])[1][0], 2.0 * 0.0254);

        for (start, expected) in [("AC1014", "AC1015"), ("%PDF-1.7", "does not start with")] {
            std::fs::write(&path, start).unwrap();
            let error = read(&path, ENOUGH, None).unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_dwg_that_unpacks_past_the_limit_is_refused_before_it_is_unpacked() {
        let directory = tempfile::tempdir().unwrap();
        let (drawing, _) = drawing_with_a_block();
        let path = save(&directory, &drawing);
        let mut bytes = std::fs::read(&path).unwrap();
        let unpacked = most_unpacked_bytes(&bytes).unwrap();
        let error = read(&path, unpacked - 1, None).unwrap_err();
        assert!(matches!(error, IngestError::TooLarge(_)), "{error}");

        let mut file_header: [u8; 0x6C] = bytes[0x80..0xEC].try_into().unwrap();
        xor_r2004_file_header(&mut file_header);
        let page_map = little_endian(&file_header, 0x54, 8).unwrap() as usize + 0x100;
        // the page map's unpacked size, 100 thousand pages
        bytes[page_map + 4..page_map + 8].copy_from_slice(&800_000u32.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let error = read(&path, ENOUGH, None).unwrap_err().to_string();
        assert!(error.contains("unpacks to up to 29"), "{error}");
    }

    #[test]
    fn an_entity_list_that_repeats_an_entity_ends() {
        let directory = tempfile::tempdir().unwrap();
        let (drawing, _) = drawing_with_a_block();
        let file = read_file(&save(&directory, &drawing), ENOUGH).unwrap();
        let mut converter = Converter::new(&file, ENOUGH);
        converter.layers().unwrap();
        let line = drawing
            .entities_in(drawing.model_space())
            .find(|&handle| matches!(drawing.entity(handle), Some((_, Entity::Line(_)))))
            .unwrap();
        let error = converter
            .entity_list(&EntityList::Owned(vec![line; 100_000]), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than once"), "{error}");
    }

    #[test]
    fn damaged_dwgs_never_panic() {
        let directory = tempfile::tempdir().unwrap();
        let (drawing, _) = drawing_with_a_block();
        let path = save(&directory, &drawing);
        let bytes = std::fs::read(&path).unwrap();
        for at in (6..bytes.len()).step_by(bytes.len() / 200) {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0xFF;
            std::fs::write(&path, &damaged).unwrap();
            let _ = read(&path, ENOUGH, None);
            std::fs::write(&path, &bytes[..at]).unwrap();
            let outcome = read(&path, ENOUGH, None);
            assert!(outcome.is_err() || at > bytes.len() / 2, "cut at {at}");
        }
    }

    #[test]
    fn solids_have_their_modeler_data_where_a_dxf_has_it() {
        let directory = tempfile::tempdir().unwrap();
        let mut drawing = drawing_in(METRES);
        let (layer, model_space) = (drawing.header.clayer, drawing.model_space());
        let region = AcisEntity {
            kind: AcisKind::Region,
            payload: AcisPayload::DataStorage {
                flag_290: true,
                guid: AcisGuid::default(),
                unknown: 0,
            },
            wireframe: vec![0],
            wireframe_bits: 1,
            unknown: 0,
            history: None,
        };
        let handle = drawing
            .add_entity(
                model_space,
                EntityCommon::new(layer),
                Entity::Acis(Box::new(region)),
            )
            .unwrap();
        let mut storage = DataStorage::with_default_schemas();
        storage.set_acis_data(handle, b"ACIS BinaryFile".to_vec());
        drawing.data_storage = Some(storage);

        let path = save(&directory, &drawing);
        let dxf = as_dxf(&path, ENOUGH).unwrap();
        let record = format!(
            "0\nACDSRECORD\n2\nAcDbDs::ID\n320\n{handle}\n2\nASM_Data\n94\n15\n\
             310\n414349532042696E61727946696C65\n"
        );
        assert!(dxf.contains(&record), "{dxf}");
        let error = read(&path, ENOUGH, None).unwrap_err().to_string();
        assert!(error.contains("REGION"), "{error}");
    }

    #[test]
    fn sat_lines_past_255_characters_go_on_in_a_group_3() {
        let mut dxf = DxfText {
            text: String::new(),
            max_bytes: ENOUGH,
        };
        dxf.sat(format!("^k\r\n{}", "l".repeat(256)).as_bytes());
        let long = "l".repeat(255);
        assert_eq!(dxf.text, format!("70\n1\n1\n^ k\n1\n{long}\n3\nl\n"));
    }
}
