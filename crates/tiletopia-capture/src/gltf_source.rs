use std::borrow::Cow;
use std::path::{Path, PathBuf};

use gltf::mesh::Mode;
use memmap2::Mmap;
use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::gltf_reader::{
    mesh_instances_in_default_scene, refuse_files_outside_the_mesh_directory,
};

use crate::CaptureError;
use crate::records::map_file;
use crate::source::{Corner, Face, NO_TEXCOORD, SourceMaterial, SourceWriter};

// the parsed document takes several times its JSON
const MOST_JSON_BYTES: usize = 64 * 1024 * 1024;

enum BufferBytes<'a> {
    Borrowed(&'a [u8]),
    Mapped(Mmap),
    Decoded(Vec<u8>),
}

impl BufferBytes<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Mapped(mapping) => mapping,
            Self::Decoded(bytes) => bytes,
        }
    }
}

struct OpenedGltf<'a> {
    document: gltf::Document,
    buffers: Vec<BufferBytes<'a>>,
    directory: PathBuf,
}

fn sidecar_path(directory: &Path, uri: &str) -> PathBuf {
    directory.join(
        percent_encoding::percent_decode_str(uri)
            .decode_utf8_lossy()
            .as_ref(),
    )
}

fn open<'a>(path: &Path, file: &'a [u8]) -> Result<OpenedGltf<'a>, CaptureError> {
    let unreadable = |error: gltf::Error| CaptureError::Input(format!("glTF error: {error}"));
    let (json, binary) = if file.starts_with(b"glTF") {
        let glb = gltf::binary::Glb::from_slice(file).map_err(unreadable)?;
        (glb.json, glb.bin)
    } else {
        (Cow::Borrowed(file), None)
    };
    if json.len() > MOST_JSON_BYTES {
        return Err(CaptureError::Input(format!(
            "the glTF JSON is {} bytes, and at most {MOST_JSON_BYTES} are read: keep the buffers outside it",
            json.len()
        )));
    }
    let root = gltf::json::deserialize::from_slice(&json)
        .map_err(|error| unreadable(gltf::Error::Deserialize(error)))?;
    let document = gltf::Document::from_json(root).map_err(unreadable)?;
    refuse_files_outside_the_mesh_directory(&document)?;

    let directory = path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut binary = binary;
    let mut buffers = Vec::new();
    for buffer in document.buffers() {
        let bytes =
            match buffer.source() {
                gltf::buffer::Source::Bin => match binary.take() {
                    Some(Cow::Borrowed(bytes)) => BufferBytes::Borrowed(bytes),
                    Some(Cow::Owned(bytes)) => BufferBytes::Decoded(bytes),
                    None => return Err(unreadable(gltf::Error::MissingBlob)),
                },
                gltf::buffer::Source::Uri(uri) if uri.starts_with("data:") => {
                    let decoded = gltf::buffer::Data::from_source(buffer.source(), None)
                        .map_err(unreadable)?;
                    BufferBytes::Decoded(decoded.0)
                }
                gltf::buffer::Source::Uri(uri) => {
                    let sidecar = sidecar_path(&directory, uri);
                    BufferBytes::Mapped(map_file(&sidecar).map_err(|error| {
                        CaptureError::Input(format!("glTF buffer {uri}: {error}"))
                    })?)
                }
            };
        if bytes.bytes().len() < buffer.length() {
            return Err(CaptureError::Input(format!(
                "glTF buffer {} has {} bytes, not the {} it declares",
                buffer.index(),
                bytes.bytes().len(),
                buffer.length()
            )));
        }
        buffers.push(bytes);
    }
    Ok(OpenedGltf {
        document,
        buffers,
        directory,
    })
}

fn image_bytes<'a>(opened: &'a OpenedGltf<'_>, image: &gltf::Image<'_>) -> Option<&'a [u8]> {
    match image.source() {
        gltf::image::Source::View { view, .. } => opened.buffers[view.buffer().index()]
            .bytes()
            .get(view.offset()..view.offset() + view.length()),
        gltf::image::Source::Uri { .. } => None,
    }
}

fn image_path(
    opened: &OpenedGltf<'_>,
    image: &gltf::Image<'_>,
    writer: &SourceWriter,
    file_index: usize,
) -> Result<Option<PathBuf>, CaptureError> {
    let extracted = writer
        .scratch_dir()
        .join(format!("gltf-{file_index}-image-{}", image.index()));
    match image.source() {
        gltf::image::Source::Uri { uri, .. } if !uri.starts_with("data:") => {
            let path = sidecar_path(&opened.directory, uri);
            if !path.is_file() {
                tracing::warn!("glTF image {uri} not found, its faces stay untextured");
                return Ok(None);
            }
            Ok(Some(path))
        }
        gltf::image::Source::Uri { uri, .. } => {
            let decoded = gltf::buffer::Data::from_source(gltf::buffer::Source::Uri(uri), None)
                .map_err(|error| CaptureError::Input(format!("glTF image: {error}")))?;
            std::fs::write(&extracted, &decoded.0)?;
            Ok(Some(extracted))
        }
        gltf::image::Source::View { .. } => {
            let Some(bytes) = image_bytes(opened, image) else {
                return Err(CaptureError::Input(format!(
                    "glTF image {} runs past its buffer",
                    image.index()
                )));
            };
            if !extracted.exists() {
                std::fs::write(&extracted, bytes)?;
            }
            Ok(Some(extracted))
        }
    }
}

fn add_materials(
    opened: &OpenedGltf<'_>,
    writer: &mut SourceWriter,
    file_index: usize,
) -> Result<Vec<u32>, CaptureError> {
    let mut indices = Vec::new();
    for material in opened.document.materials() {
        let pbr = material.pbr_metallic_roughness();
        let texture_path = match pbr.base_color_texture() {
            Some(info) => image_path(opened, &info.texture().source(), writer, file_index)?,
            None => None,
        };
        let [red, green, blue, _] = pbr.base_color_factor();
        indices.push(writer.add_material(SourceMaterial {
            linear_color: [red, green, blue],
            texture_path,
        }));
    }
    Ok(indices)
}

struct TriangleCorners {
    mode: Mode,
    recent: [u32; 3],
    seen: u64,
}

impl TriangleCorners {
    fn next(&mut self, vertex: u32) -> Option<[u32; 3]> {
        let seen = self.seen;
        self.seen += 1;
        match self.mode {
            Mode::Triangles => {
                self.recent[(seen % 3) as usize] = vertex;
                (seen % 3 == 2).then_some(self.recent)
            }
            Mode::TriangleFan => {
                if seen == 0 {
                    self.recent[0] = vertex;
                    return None;
                }
                let triangle = [self.recent[0], self.recent[2], vertex];
                self.recent[2] = vertex;
                (seen >= 2).then_some(triangle)
            }
            _ => {
                let [_, second, third] = self.recent;
                self.recent = [second, third, vertex];
                let triangle = if seen.is_multiple_of(2) {
                    [second, third, vertex]
                } else {
                    [third, second, vertex]
                };
                (seen >= 2).then_some(triangle)
            }
        }
    }
}

pub fn read(
    path: &Path,
    file_index: usize,
    writer: &mut SourceWriter,
    progress: &TilingProgress<'_>,
) -> Result<(), CaptureError> {
    const VERTICES_PER_REPORT: u64 = 1 << 20;
    let file = map_file(path)?;
    let opened = open(path, &file)?;
    let materials = add_materials(&opened, writer, file_index)?;

    let mesh_instances = mesh_instances_in_default_scene(&opened.document)?;
    let steps = progress.steps(mesh_instances.len());
    for (mesh, world) in mesh_instances {
        steps.finish(1)?;
        for primitive in mesh.primitives() {
            let mode = primitive.mode();
            if !matches!(
                mode,
                Mode::Triangles | Mode::TriangleStrip | Mode::TriangleFan
            ) {
                tracing::warn!("glTF mesh {:?}: {mode:?} is skipped", mesh.name());
                continue;
            }
            let reader = primitive.reader(|buffer| Some(opened.buffers[buffer.index()].bytes()));
            let unreadable = |what: &str| {
                CaptureError::Input(format!(
                    "glTF mesh {}: its {what} run past their buffer",
                    mesh.index()
                ))
            };
            let first_position = writer.position_count()?;
            let vertices = reader
                .read_positions()
                .ok_or_else(|| unreadable("positions"))?;
            for position in vertices {
                let [x, y, z] = world.apply(position.map(f64::from));
                writer.add_position([x, -z, y])?;
            }
            let vertex_count = writer.position_count()? - first_position;

            let texcoord_set = primitive
                .material()
                .pbr_metallic_roughness()
                .base_color_texture()
                .map(|info| info.tex_coord());
            let first_texcoord = writer.texcoord_count()?;
            if let Some(texcoords) = texcoord_set.and_then(|set| reader.read_tex_coords(set)) {
                for texcoord in texcoords.into_f32() {
                    writer.add_texcoord(texcoord)?;
                }
            }
            let has_texcoords = writer.texcoord_count()? - first_texcoord == vertex_count;

            let material = primitive
                .material()
                .index()
                .map_or(crate::source::DEFAULT_MATERIAL, |index| materials[index]);
            let is_mirrored = world.is_mirroring();
            let mut triangles = TriangleCorners {
                mode,
                recent: [0; 3],
                seen: 0,
            };
            let mut on_vertex = |vertex: u32| {
                if vertex >= vertex_count {
                    return Err(CaptureError::Input(format!(
                        "glTF mesh {} names vertex {vertex} of {vertex_count}",
                        mesh.index()
                    )));
                }
                if triangles.seen.is_multiple_of(VERTICES_PER_REPORT) {
                    steps.finish(0)?;
                }
                let Some(mut corners) = triangles.next(vertex) else {
                    return Ok(());
                };
                // glTF makes clockwise triangles front-facing under a negative determinant
                if is_mirrored {
                    corners.swap(1, 2);
                }
                writer.add_face(Face {
                    corners: corners.map(|corner| Corner {
                        position: first_position + corner,
                        texcoord: if has_texcoords {
                            first_texcoord + corner
                        } else {
                            NO_TEXCOORD
                        },
                    }),
                    material,
                })
            };
            match (primitive.indices(), reader.read_indices()) {
                (None, _) => (0..vertex_count).try_for_each(&mut on_vertex)?,
                (Some(_), Some(indices)) => indices.into_u32().try_for_each(&mut on_vertex)?,
                (Some(_), None) => return Err(unreadable("indices")),
            }
        }
    }
    Ok(())
}

pub fn bytes_read_into_memory(path: &Path) -> Result<u64, CaptureError> {
    // a position, normal and texcoord of the reader, the tiler's copy of them, and its simplification position
    const BYTES_PER_VERTEX: u64 = 120;
    const BYTES_PER_INDEX: u64 = 12;
    const BYTES_PER_PIXEL: u64 = 4;
    let file = map_file(path)?;
    let opened = open(path, &file)?;
    let mut bytes = opened
        .buffers
        .iter()
        .map(|buffer| buffer.bytes().len() as u64)
        .sum::<u64>();
    for (mesh, _) in mesh_instances_in_default_scene(&opened.document)? {
        for primitive in mesh.primitives() {
            let vertices = primitive
                .get(&gltf::Semantic::Positions)
                .map_or(0, |accessor| accessor.count() as u64);
            let indices = primitive
                .indices()
                .map_or(vertices, |accessor| accessor.count() as u64);
            bytes += vertices * BYTES_PER_VERTEX + indices * BYTES_PER_INDEX;
        }
    }
    for image in opened.document.images() {
        let dimensions = match image.source() {
            gltf::image::Source::Uri { uri, .. } if uri.starts_with("data:") => None,
            gltf::image::Source::Uri { uri, .. } => {
                image::image_dimensions(sidecar_path(&opened.directory, uri)).ok()
            }
            gltf::image::Source::View { .. } => image_bytes(&opened, &image).and_then(|bytes| {
                image::ImageReader::new(std::io::Cursor::new(bytes))
                    .with_guessed_format()
                    .ok()?
                    .into_dimensions()
                    .ok()
            }),
        };
        if let Some((width, height)) = dimensions {
            bytes += u64::from(width) * u64::from(height) * BYTES_PER_PIXEL;
        }
    }
    Ok(bytes)
}
