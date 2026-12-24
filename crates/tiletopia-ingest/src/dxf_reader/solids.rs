use super::groups::{EntityAttributes, GroupReader, is_end_of_section};
use super::{Appearance, Geometry, Part, StoredEntities, Surface, count_one};
use crate::acis::{AcisError, FaceColor, VertexBudget, tessellate};
use crate::{BYTES_HELD_PER_VERTEX, IngestError};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;

const ENTITY_TYPES: [&str; 10] = [
    "3DSOLID",
    "BODY",
    "REGION",
    "SURFACE",
    "PLANESURFACE",
    "EXTRUDEDSURFACE",
    "REVOLVEDSURFACE",
    "SWEPTSURFACE",
    "LOFTEDSURFACE",
    "NURBSURFACE",
];

const MOST_REASONS: usize = 5;

pub(super) fn entity_type(kind: &str) -> Option<&'static str> {
    ENTITY_TYPES.into_iter().find(|known| *known == kind)
}

pub(super) struct Solid {
    pub kind: &'static str,
    pub handle: Option<String>,
    pub appearance: Appearance,
    text: Vec<u8>,
    pub surfaces: Vec<Surface>,
    pub loss: Option<String>,
}

pub(super) type BinaryShapes = HashMap<String, Vec<u8>>;

fn handle_key(handle: &str) -> String {
    handle.trim().trim_start_matches('0').to_ascii_uppercase()
}

impl StoredEntities {
    fn hold_shape_data(&mut self, bytes: usize) -> Result<(), IngestError> {
        self.shape_data_bytes += bytes as u64;
        let held = self.bytes + self.shape_data_bytes;
        if held > self.max_bytes_held {
            return Err(IngestError::TooLarge(format!(
                "the drawing's surfaces and ACIS data take {held} bytes, past the {} byte limit",
                self.max_bytes_held
            )));
        }
        Ok(())
    }
}

pub(super) fn read_solid<R: BufRead>(
    kind: &'static str,
    reader: &mut GroupReader<R>,
    stored: &mut StoredEntities,
) -> Result<Option<Solid>, IngestError> {
    let mut attributes = EntityAttributes::default();
    let mut text = Vec::new();
    while let Some(group) = reader.next_in_entity(&mut attributes)? {
        // group 1 starts a line of SAT text and group 3 carries it on
        if group.code == 1 || group.code == 3 {
            stored.hold_shape_data(group.value.len() + 1)?;
            if group.code == 1 {
                text.push(b'\n');
            }
            // dxf writes the character ^ as ^ and a space
            text.extend(group.value.replace("^ ", "^").into_bytes());
        }
    }
    if stored.leaves_out(kind, &attributes) {
        return Ok(None);
    }
    Ok(Some(Solid {
        kind,
        handle: attributes.handle,
        appearance: attributes.appearance,
        text,
        surfaces: Vec::new(),
        loss: None,
    }))
}

pub(super) fn read_binary_shapes<R: BufRead>(
    reader: &mut GroupReader<R>,
    shapes: &mut BinaryShapes,
    stored: &mut StoredEntities,
) -> Result<(), IngestError> {
    // autocad 2013 and later write a solid's SAB here, under the solid's handle
    loop {
        let group = reader.required()?;
        if is_end_of_section(&group) {
            return Ok(());
        }
        if group.code != 0 || group.value.trim() != "ACDSRECORD" {
            continue;
        }
        let mut handle = String::new();
        let mut is_shape = false;
        let mut shape = Vec::new();
        while let Some(group) = reader.next_in_record()? {
            match group.code {
                2 => is_shape = group.value.trim() == "ASM_Data",
                320 => handle = handle_key(&group.value),
                310 if is_shape => {
                    let bytes = reader.hexadecimal(&group)?;
                    stored.hold_shape_data(bytes.len())?;
                    shape.extend(bytes);
                }
                _ => {}
            }
        }
        if !shape.is_empty() {
            shapes.insert(handle, shape);
        }
    }
}

pub(super) fn shape_solids<'a>(
    parts: impl Iterator<Item = &'a mut Part>,
    shapes: &BinaryShapes,
    stored: &mut StoredEntities,
) -> Result<(), IngestError> {
    let mut solids: Vec<&mut Solid> = parts.flat_map(|part| &mut part.solids).collect();
    let bytes_left = stored
        .max_bytes_held
        .saturating_sub(stored.bytes + stored.shape_data_bytes);
    let budget = VertexBudget::new((bytes_left / BYTES_HELD_PER_VERTEX) as usize);
    solids
        .par_iter_mut()
        .try_for_each(|solid| solid.shape(shapes, &budget))?;
    stored.shape_data_bytes = 0;
    for surface in solids.iter().flat_map(|solid| &solid.surfaces) {
        stored.bytes = stored.bytes_with_surface(surface.geometry.positions.len())?;
    }
    Ok(())
}

impl Solid {
    fn shape(&mut self, shapes: &BinaryShapes, budget: &VertexBudget) -> Result<(), IngestError> {
        let text = std::mem::take(&mut self.text);
        let binary = self
            .handle
            .as_deref()
            .and_then(|handle| shapes.get(&handle_key(handle)));
        let data = if text.iter().all(u8::is_ascii_whitespace) {
            match binary {
                Some(binary) => binary,
                None => {
                    self.loss = Some("the drawing has no ACIS data for it".to_string());
                    return Ok(());
                }
            }
        } else {
            &text
        };
        let mesh = match tessellate(data, budget) {
            Ok(mesh) => mesh,
            Err(error @ AcisError::TooLarge(_)) => {
                return Err(IngestError::TooLarge(format!(
                    "{}: {error}",
                    self.description()
                )));
            }
            Err(error) => {
                self.loss = Some(error.to_string());
                return Ok(());
            }
        };
        if let Some(first) = mesh.missing_faces.first() {
            self.loss = Some(format!(
                "{} of {} faces are missing, first {first}",
                mesh.missing_faces.len(),
                mesh.missing_faces.len() + mesh.faces.len()
            ));
        }
        let mut by_color: BTreeMap<Option<FaceColor>, Geometry> = BTreeMap::new();
        for face in mesh.faces {
            by_color.entry(face.color).or_default().append(&Geometry {
                positions: face.positions,
                normals: face.normals,
                triangles: face.triangles,
            });
        }
        for (color, geometry) in by_color {
            let mut appearance = self.appearance.clone();
            match color {
                Some(FaceColor::Rgb([red, green, blue])) => {
                    appearance.set_true_color(i64::from(u32::from_be_bytes([0, red, green, blue])))
                }
                Some(FaceColor::AutocadIndex(index)) => {
                    appearance = appearance
                        .with_color_index(i64::from(index))
                        .map_err(IngestError::ParseError)?;
                }
                None => {}
            }
            self.surfaces.push(Surface {
                kind: self.kind,
                handle: self.handle.clone(),
                appearance,
                geometry,
            });
        }
        Ok(())
    }

    fn description(&self) -> String {
        match &self.handle {
            Some(handle) => format!("{} {handle}", self.kind),
            None => self.kind.to_string(),
        }
    }
}

#[derive(Default)]
pub(super) struct Losses {
    counts: BTreeMap<String, usize>,
    reasons: BTreeMap<String, String>,
}

impl Losses {
    pub fn record(&mut self, solid: &Solid) {
        let Some(loss) = &solid.loss else {
            return;
        };
        let description = solid.description();
        // each INSERT of a block draws the block's solids again
        if solid.handle.is_some() && self.reasons.contains_key(&description) {
            return;
        }
        count_one(&mut self.counts, solid.kind);
        self.reasons.insert(description, loss.clone());
    }

    pub fn summary(&self) -> Option<String> {
        if self.reasons.is_empty() {
            return None;
        }
        let first: Vec<String> = self
            .reasons
            .iter()
            .take(MOST_REASONS)
            .map(|(solid, reason)| format!("{solid}: {reason}"))
            .collect();
        Some(format!(
            "{} lost geometry, first reasons: {}",
            super::describe(&self.counts),
            first.join(" | ")
        ))
    }
}
