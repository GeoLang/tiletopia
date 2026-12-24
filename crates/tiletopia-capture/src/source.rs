use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bytemuck::{Pod, Zeroable};
use tiletopia_core::bounding_volume::Aabb;

use crate::CaptureError;
use crate::records::{RecordFile, RecordWriter};

pub const NO_TEXCOORD: u32 = u32::MAX;
// an honest 4 GiB upload holds fewer: an OBJ triangle takes about 70 bytes, a GLB one about 40
const MOST_TRIANGLES: u64 = 120_000_000;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Corner {
    pub position: u32,
    pub texcoord: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct Face {
    pub corners: [Corner; 3],
    pub material: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceMaterial {
    pub linear_color: [f32; 3],
    pub texture_path: Option<PathBuf>,
}

pub const DEFAULT_MATERIAL: u32 = 0;

pub struct SourceWriter {
    positions: RecordWriter<[f64; 3]>,
    texcoords: RecordWriter<[f32; 2]>,
    faces: RecordWriter<Face>,
    materials: Vec<SourceMaterial>,
    is_used: Vec<bool>,
    bounds: Aabb,
    scratch_dir: PathBuf,
}

pub struct SourceMesh {
    pub positions: RecordFile<[f64; 3]>,
    pub texcoords: RecordFile<[f32; 2]>,
    pub faces: RecordFile<Face>,
    pub materials: Vec<SourceMaterial>,
    pub is_used: Vec<bool>,
    pub bounds: Aabb,
}

fn next_index(count: u64, what: &str) -> Result<u32, CaptureError> {
    u32::try_from(count)
        .ok()
        .filter(|&index| index != NO_TEXCOORD)
        .ok_or_else(|| CaptureError::Input(format!("the model has over {count} {what}")))
}

impl SourceWriter {
    pub fn create(scratch_dir: &Path) -> Result<Self, CaptureError> {
        Ok(Self {
            positions: RecordWriter::create(scratch_dir.join("positions"))?,
            texcoords: RecordWriter::create(scratch_dir.join("texcoords"))?,
            faces: RecordWriter::create(scratch_dir.join("faces"))?,
            materials: vec![SourceMaterial {
                linear_color: [1.0; 3],
                texture_path: None,
            }],
            is_used: vec![false],
            bounds: Aabb::empty(),
            scratch_dir: scratch_dir.to_path_buf(),
        })
    }

    pub fn scratch_dir(&self) -> &Path {
        &self.scratch_dir
    }

    pub fn position_count(&self) -> Result<u32, CaptureError> {
        next_index(self.positions.count(), "vertices")
    }

    pub fn texcoord_count(&self) -> Result<u32, CaptureError> {
        next_index(self.texcoords.count(), "texture coordinates")
    }

    pub fn add_position(&mut self, position: [f64; 3]) -> Result<(), CaptureError> {
        if position.iter().any(|value| !value.is_finite()) {
            return Err(CaptureError::Input(format!(
                "vertex {} is not finite",
                self.positions.count() + 1
            )));
        }
        self.bounds.expand_point(position);
        self.positions.push(&position)
    }

    pub fn add_texcoord(&mut self, texcoord: [f32; 2]) -> Result<(), CaptureError> {
        let texcoord = texcoord.map(|value| if value.is_finite() { value } else { 0.0 });
        self.texcoords.push(&texcoord)
    }

    pub fn add_face(&mut self, face: Face) -> Result<(), CaptureError> {
        if self.faces.count() == MOST_TRIANGLES {
            return Err(CaptureError::Input(format!(
                "the model has over {MOST_TRIANGLES} triangles"
            )));
        }
        self.is_used[face.material as usize] = true;
        self.faces.push(&face)
    }

    pub fn add_material(&mut self, material: SourceMaterial) -> u32 {
        self.materials.push(material);
        self.is_used.push(false);
        (self.materials.len() - 1) as u32
    }

    pub fn finish(self) -> Result<SourceMesh, CaptureError> {
        Ok(SourceMesh {
            positions: self.positions.finish()?,
            texcoords: self.texcoords.finish()?,
            faces: self.faces.finish()?,
            materials: self.materials,
            is_used: self.is_used,
            bounds: self.bounds,
        })
    }
}

#[derive(Default)]
pub struct MaterialsByName {
    by_name: HashMap<String, SourceMaterial>,
    added: HashMap<String, u32>,
}

impl MaterialsByName {
    pub fn define(&mut self, name: String, material: SourceMaterial) {
        self.by_name.insert(name, material);
    }

    pub fn index_of(&mut self, name: &str, writer: &mut SourceWriter) -> u32 {
        if let Some(&index) = self.added.get(name) {
            return index;
        }
        let index = match self.by_name.get(name) {
            Some(material) => writer.add_material(material.clone()),
            None => DEFAULT_MATERIAL,
        };
        self.added.insert(name.to_string(), index);
        index
    }
}
