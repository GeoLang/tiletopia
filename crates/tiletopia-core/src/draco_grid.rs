use std::io;

use draco_core::draco_types::DataType;
use draco_core::encoder_buffer::EncoderBuffer;
use draco_core::encoder_options::EncoderOptions;
use draco_core::geometry_attribute::{GeometryAttributeType, PointAttribute};
use draco_core::mesh::Mesh;
use draco_core::mesh_encoder::MeshEncoder;

const NORMAL_BITS: i32 = 10;
const TEXCOORD_BITS: i32 = 12;

pub(crate) struct GridMesh<'a> {
    pub positions: &'a [[f32; 3]],
    pub normals: Option<&'a [[f32; 3]]>,
    pub texcoords: Option<&'a [[f32; 2]]>,
    pub indices: &'a [u32],
    pub position_step: f64,
}

pub(crate) struct EncodedGridMesh {
    pub bytes: Vec<u8>,
    pub vertex_count: usize,
    pub index_count: usize,
    pub attribute_ids: Vec<(&'static str, u32)>,
}

fn add_attribute(
    mesh: &mut Mesh,
    attribute_type: GeometryAttributeType,
    components: u8,
    bytes: &[u8],
) -> io::Result<i32> {
    let mut attribute = PointAttribute::new();
    attribute
        .try_init(
            attribute_type,
            components,
            DataType::Float32,
            false,
            mesh.num_points(),
        )
        .map_err(io::Error::other)?;
    if !attribute.buffer_mut().try_write(0, bytes) {
        return Err(io::Error::other(
            "a Draco attribute has fewer values than the mesh has vertices",
        ));
    }
    Ok(mesh.add_attribute(attribute))
}

// draco-gltf spreads its position bits over each mesh's own box, so neighbouring tiles round a shared vertex apart
pub(crate) fn encode(grid_mesh: &GridMesh<'_>) -> io::Result<EncodedGridMesh> {
    let mut mesh = Mesh::new();
    mesh.set_num_points(grid_mesh.positions.len());
    let position = add_attribute(
        &mut mesh,
        GeometryAttributeType::Position,
        3,
        bytemuck::cast_slice(grid_mesh.positions),
    )?;
    mesh.try_set_num_faces(grid_mesh.indices.len() / 3)
        .map_err(io::Error::other)?;
    mesh.set_faces_from_flat_indices(grid_mesh.indices);
    let mut options = EncoderOptions::new();
    let mut semantics = vec![("POSITION", position)];
    if let Some(normals) = grid_mesh.normals {
        let bytes = bytemuck::cast_slice(normals);
        let normal = add_attribute(&mut mesh, GeometryAttributeType::Normal, 3, bytes)?;
        options.set_attribute_int(normal, "quantization_bits", NORMAL_BITS);
        semantics.push(("NORMAL", normal));
    }
    if let Some(texcoords) = grid_mesh.texcoords {
        let bytes = bytemuck::cast_slice(texcoords);
        let texcoord = add_attribute(&mut mesh, GeometryAttributeType::TexCoord, 2, bytes)?;
        options.set_attribute_int(texcoord, "quantization_bits", TEXCOORD_BITS);
        semantics.push(("TEXCOORD_0", texcoord));
    }
    mesh.finalize().map_err(io::Error::other)?;
    options
        .set_attribute_grid_quantization(&mesh, position, grid_mesh.position_step as f32)
        .map_err(io::Error::other)?;

    let mut encoder = MeshEncoder::new();
    encoder.set_mesh(mesh);
    let mut output = EncoderBuffer::new();
    let info = encoder
        .encode_with_info(&options, &mut output)
        .map_err(io::Error::other)?;
    let attribute_ids = semantics
        .into_iter()
        .map(|(semantic, source_id)| {
            let encoded = info
                .attributes
                .iter()
                .find(|attribute| attribute.source_attribute_id == source_id)
                .expect("Draco encodes every attribute of the mesh");
            (semantic, encoded.unique_id)
        })
        .collect();
    Ok(EncodedGridMesh {
        bytes: output.data().to_vec(),
        vertex_count: info.num_encoded_points,
        index_count: info.num_encoded_faces * 3,
        attribute_ids,
    })
}
