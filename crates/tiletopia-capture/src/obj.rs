use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use tiletopia_core::tiling_progress::TilingProgress;
use tiletopia_ingest::texture_image;

use crate::source::{
    Corner, DEFAULT_MATERIAL, Face, MaterialsByName, NO_TEXCOORD, SourceMaterial, SourceWriter,
};
use crate::{CaptureError, UpAxis};

const MOST_LINE_BYTES: u64 = 1 << 20;

struct FileRange {
    first: u32,
    highest_named: u64,
}

impl FileRange {
    fn resolve(&mut self, text: &str, count_so_far: u32) -> Option<u32> {
        let number: i64 = text.parse().ok()?;
        // obj counts a negative index back from the latest element
        let within_file = match number {
            1.. => number - 1,
            0 => return None,
            _ => i64::from(count_so_far - self.first) + number,
        };
        let within_file = u64::try_from(within_file).ok()?;
        self.highest_named = self.highest_named.max(within_file + 1);
        u32::try_from(u64::from(self.first) + within_file).ok()
    }

    fn check(&self, count: u32, what: &str) -> Result<(), CaptureError> {
        let in_file = u64::from(count - self.first);
        if self.highest_named > in_file {
            return Err(CaptureError::Input(format!(
                "a face names {what} {}, and the file has {in_file}",
                self.highest_named
            )));
        }
        Ok(())
    }
}

fn numbers<const COUNT: usize>(text: &str) -> Option<[f64; COUNT]> {
    let mut words = text.split_ascii_whitespace();
    let mut values = [0.0; COUNT];
    for value in &mut values {
        *value = words.next()?.parse().ok()?;
    }
    Some(values)
}

fn read_material_library(path: &Path, name: &str, materials: &mut MaterialsByName) {
    let directory = path.parent().unwrap_or(Path::new("."));
    if !texture_image::stays_inside_the_mesh_directory(name) {
        tracing::warn!(
            "mtllib {name} is outside {}, its materials are not read",
            directory.display()
        );
        return;
    }
    let library = match tobj::load_mtl(directory.join(name)) {
        Ok((library, _)) => library,
        Err(error) => {
            tracing::warn!(
                "{}: mtllib {name} not read, its faces stay untextured: {error}",
                path.display()
            );
            return;
        }
    };
    for material in library {
        let texture_path = material.diffuse_texture.as_deref().and_then(|texture| {
            let resolved = texture_image::resolve(directory, texture);
            if resolved.is_none() {
                tracing::warn!("{}: texture {texture} not found", path.display());
            }
            resolved
        });
        // exporters write any Kd beside map_Kd, so the texture alone gives the colour
        let linear_color = match (&texture_path, material.diffuse) {
            (None, Some(diffuse)) => diffuse.map(|value| value as f32),
            _ => [1.0; 3],
        };
        materials.define(
            material.name,
            SourceMaterial {
                linear_color,
                texture_path,
            },
        );
    }
}

pub fn read(
    path: &Path,
    up_axis: UpAxis,
    writer: &mut SourceWriter,
    progress: &TilingProgress<'_>,
) -> Result<(), CaptureError> {
    const LINES_PER_REPORT: u64 = 1 << 18;
    let file_bytes = std::fs::metadata(path)?.len().max(1) as f64;
    let mut bytes_read = 0u64;
    let name = path.file_name().unwrap_or_default().display();
    let mut reader = BufReader::with_capacity(1 << 20, File::open(path)?);
    let mut positions = FileRange {
        first: writer.position_count()?,
        highest_named: 0,
    };
    let mut texcoords = FileRange {
        first: writer.texcoord_count()?,
        highest_named: 0,
    };
    let mut materials = MaterialsByName::default();
    let mut material = DEFAULT_MATERIAL;
    let mut corners: Vec<Corner> = Vec::new();
    let mut bytes = Vec::new();
    let mut line_number = 0u64;

    loop {
        bytes.clear();
        let read = (&mut reader)
            .take(MOST_LINE_BYTES)
            .read_until(b'\n', &mut bytes)?;
        if read == 0 {
            break;
        }
        bytes_read += read as u64;
        if line_number.is_multiple_of(LINES_PER_REPORT) {
            progress.reach(bytes_read as f64 / file_bytes)?;
        }
        line_number += 1;
        let first_line = line_number;
        let at_line =
            |reason: &str| CaptureError::Input(format!("{name} line {first_line}: {reason}"));
        if read as u64 == MOST_LINE_BYTES {
            return Err(at_line("the line is over 1 MiB"));
        }
        while bytes.ends_with(b"\\\n") || bytes.ends_with(b"\\\r\n") {
            let kept = bytes.iter().rposition(|&byte| byte == b'\\').unwrap_or(0);
            bytes.truncate(kept);
            bytes.push(b' ');
            let left = MOST_LINE_BYTES.saturating_sub(bytes.len() as u64);
            if left == 0 {
                return Err(at_line("the line is over 1 MiB"));
            }
            line_number += 1;
            if (&mut reader).take(left).read_until(b'\n', &mut bytes)? == 0 {
                break;
            }
        }
        let line = String::from_utf8_lossy(&bytes);
        let line = line.trim();
        let (keyword, rest) = line
            .split_once(|character: char| character.is_ascii_whitespace())
            .unwrap_or((line, ""));
        match keyword {
            "v" => {
                let [x, y, z] = numbers(rest).ok_or_else(|| at_line("v takes three numbers"))?;
                writer.add_position(match up_axis {
                    UpAxis::Z => [x, y, z],
                    UpAxis::Y => [x, -z, y],
                })?;
            }
            "vt" => {
                let [u, v] = numbers(rest)
                    .or_else(|| numbers::<1>(rest).map(|[u]| [u, 0.0]))
                    .ok_or_else(|| at_line("vt takes one or two numbers"))?;
                // obj counts v from the bottom of the image, glTF from the top
                writer.add_texcoord([u as f32, (1.0 - v) as f32])?;
            }
            "f" => {
                corners.clear();
                let position_count = writer.position_count()?;
                let texcoord_count = writer.texcoord_count()?;
                for word in rest.split_ascii_whitespace() {
                    let mut parts = word.split('/');
                    let position = parts
                        .next()
                        .and_then(|text| positions.resolve(text, position_count))
                        .ok_or_else(|| at_line("a face names no such vertex"))?;
                    let texcoord = match parts.next() {
                        None | Some("") => NO_TEXCOORD,
                        Some(text) => texcoords
                            .resolve(text, texcoord_count)
                            .ok_or_else(|| at_line("a face names no such texture coordinate"))?,
                    };
                    corners.push(Corner { position, texcoord });
                }
                for corner in 1..corners.len().saturating_sub(1) {
                    writer.add_face(Face {
                        corners: [corners[0], corners[corner], corners[corner + 1]],
                        material,
                    })?;
                }
            }
            "usemtl" => material = materials.index_of(rest.trim(), writer),
            "mtllib" => read_material_library(path, rest.trim(), &mut materials),
            _ => {}
        }
    }

    let in_file = |error: CaptureError| CaptureError::Input(format!("{name}: {error}"));
    positions
        .check(writer.position_count()?, "vertex")
        .map_err(in_file)?;
    texcoords
        .check(writer.texcoord_count()?, "texture coordinate")
        .map_err(in_file)
}
