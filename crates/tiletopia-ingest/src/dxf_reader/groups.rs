use super::appearance::Appearance;
use super::{dwg, object_to_world};
use crate::IngestError;
use crate::fbx_reader::Affine;
use encoding_rs::{Encoding, UTF_8};
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor, ErrorKind};
use std::path::Path;

const BINARY_DXF_SENTINEL: &[u8] = b"AutoCAD Binary DXF\r\n\x1a\0";

pub(super) struct Group {
    pub code: i32,
    pub value: String,
}

#[derive(Default)]
pub(super) struct HeaderVariables {
    pub insertion_units: Option<i64>,
    release: String,
    code_page: String,
}

pub(super) struct EntityAttributes {
    pub handle: Option<String>,
    pub appearance: Appearance,
    pub thickness: f64,
    pub extrusion: [f64; 3],
    pub is_invisible: bool,
    pub is_in_paper_space: bool,
}

impl Default for EntityAttributes {
    fn default() -> Self {
        Self {
            handle: None,
            appearance: Appearance::default(),
            thickness: 0.0,
            extrusion: [0.0, 0.0, 1.0],
            is_invisible: false,
            is_in_paper_space: false,
        }
    }
}

#[derive(Clone, Copy)]
enum GroupFormat {
    Text,
    TextOfDwg,
    Binary { one_byte_codes: bool },
}

pub(super) struct GroupReader<R> {
    source: R,
    format: GroupFormat,
    // a line number in a text DXF and a byte offset in a binary one
    position: usize,
    held: Option<Group>,
    encoding: Option<&'static Encoding>,
    dwg_handle: String,
    pub source_bytes_held: u64,
}

pub(super) fn is_dwg(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("dwg"))
}

pub(super) fn open_groups(
    path: &Path,
    max_bytes_held: u64,
) -> Result<GroupReader<Box<dyn BufRead>>, IngestError> {
    if is_dwg(path) {
        let text = dwg::as_dxf(path, max_bytes_held)?;
        return Ok(GroupReader {
            source_bytes_held: text.len() as u64,
            source: Box::new(Cursor::new(text)),
            format: GroupFormat::TextOfDwg,
            position: 0,
            held: None,
            encoding: Some(UTF_8),
            dwg_handle: String::new(),
        });
    }
    let mut source = BufReader::new(File::open(path)?);
    let mut format = GroupFormat::Text;
    let mut position = 0;
    if source.fill_buf()?.starts_with(BINARY_DXF_SENTINEL) {
        position = BINARY_DXF_SENTINEL.len();
        source.consume(position);
        format = GroupFormat::Binary {
            // autocad r12 writes a binary DXF's group codes in one byte, later releases in two
            one_byte_codes: source.fill_buf()?.starts_with(b"\0SECTION"),
        };
    }
    Ok(GroupReader {
        source: Box::new(source),
        format,
        position,
        held: None,
        encoding: Some(UTF_8),
        dwg_handle: String::new(),
        source_bytes_held: 0,
    })
}

fn text_encoding(release: &str, code_page: &str) -> Option<&'static Encoding> {
    // autocad writes utf-8 from release AC1021 on, and leaves $DWGCODEPAGE at the windows code page
    if release >= "AC1021" {
        return Some(UTF_8);
    }
    let label = match code_page.strip_prefix("ANSI_") {
        Some("932") => "shift_jis".to_string(),
        Some("936") => "gbk".to_string(),
        Some("949") => "euc-kr".to_string(),
        Some("950") => "big5".to_string(),
        Some(number) => format!("windows-{number}"),
        None => code_page.to_string(),
    };
    Encoding::for_label(label.as_bytes())
}

fn decode_unicode_escapes(text: &str) -> String {
    // autocad writes a character its code page lacks as \U+ and four hex digits
    let mut parts = text.split("\\U+");
    let mut decoded = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let character = part
            .get(..4)
            .and_then(|digits| u32::from_str_radix(digits, 16).ok())
            .and_then(char::from_u32);
        match character {
            Some(character) => {
                decoded.push(character);
                decoded.push_str(&part[4..]);
            }
            None => {
                decoded.push_str("\\U+");
                decoded.push_str(part);
            }
        }
    }
    decoded
}

pub(super) fn is_end_of_section(group: &Group) -> bool {
    group.code == 0 && group.value.trim() == "ENDSEC"
}

impl<R: BufRead> GroupReader<R> {
    pub(super) fn next_group(&mut self) -> Result<Option<Group>, IngestError> {
        if let Some(group) = self.held.take() {
            return Ok(Some(group));
        }
        match self.format {
            GroupFormat::Text | GroupFormat::TextOfDwg => self.next_text_group(),
            GroupFormat::Binary { one_byte_codes } => self.next_binary_group(one_byte_codes),
        }
    }

    fn next_text_group(&mut self) -> Result<Option<Group>, IngestError> {
        let Some(code_line) = self.read_line()? else {
            return Ok(None);
        };
        let code: i32 = code_line
            .trim()
            .parse()
            .map_err(|_| self.error(format!("group code {code_line:?} is not a number")))?;
        let value = self
            .read_line()?
            .ok_or_else(|| self.error(format!("group code {code} has no value")))?;
        if code == 5 && matches!(self.format, GroupFormat::TextOfDwg) {
            self.dwg_handle.clone_from(&value);
        }
        Ok(Some(Group { code, value }))
    }

    fn next_binary_group(&mut self, one_byte_codes: bool) -> Result<Option<Group>, IngestError> {
        if self.source.fill_buf()?.is_empty() {
            return Ok(None);
        }
        let code = if one_byte_codes {
            match self.bytes::<1>()? {
                // autocad r12 writes 255 before a group code of two bytes
                [255] => i32::from(i16::from_le_bytes(self.bytes()?)),
                [code] => i32::from(code),
            }
        } else {
            i32::from(i16::from_le_bytes(self.bytes()?))
        };
        // gdal's OGRDXFReaderBinary has the same value type for each group code
        let value = match code {
            290..300 => self.bytes::<1>()?[0].to_string(),
            60..80 | 170..180 | 270..290 | 370..390 | 400..410 | 1060..1071 => {
                i16::from_le_bytes(self.bytes()?).to_string()
            }
            90..100 | 420..430 | 440..460 | 1071 => i32::from_le_bytes(self.bytes()?).to_string(),
            160..170 => i64::from_le_bytes(self.bytes()?).to_string(),
            10..60 | 110..150 | 210..240 | 460..470 | 1010..1060 => {
                f64::from_le_bytes(self.bytes()?).to_string()
            }
            310..320 | 1004 => {
                let [length] = self.bytes::<1>()?;
                let mut hexadecimal = String::with_capacity(2 * usize::from(length));
                for _ in 0..length {
                    let [byte] = self.bytes::<1>()?;
                    // a text DXF has the same bytes as hexadecimal digits
                    hexadecimal.push_str(&format!("{byte:02X}"));
                }
                hexadecimal
            }
            _ => {
                let mut bytes = Vec::new();
                self.position += self.source.read_until(0, &mut bytes)?;
                if bytes.pop() != Some(0) {
                    return Err(self.error(format!("the file ends inside group {code}")));
                }
                self.decoded(&bytes)
            }
        };
        Ok(Some(Group { code, value }))
    }

    fn bytes<const COUNT: usize>(&mut self) -> Result<[u8; COUNT], IngestError> {
        let mut bytes = [0; COUNT];
        self.source
            .read_exact(&mut bytes)
            .map_err(|error| match error.kind() {
                ErrorKind::UnexpectedEof => self.error("the file ends inside a group".to_string()),
                _ => error.into(),
            })?;
        self.position += COUNT;
        Ok(bytes)
    }

    fn read_line(&mut self) -> Result<Option<String>, IngestError> {
        let mut bytes = Vec::new();
        if self.source.read_until(b'\n', &mut bytes)? == 0 {
            return Ok(None);
        }
        self.position += 1;
        Ok(Some(
            self.decoded(&bytes)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ))
    }

    fn decoded(&self, bytes: &[u8]) -> String {
        let text = match self.encoding {
            Some(encoding) => encoding.decode_without_bom_handling(bytes).0,
            None => String::from_utf8_lossy(bytes),
        };
        if text.contains("\\U+") {
            decode_unicode_escapes(&text)
        } else {
            text.into_owned()
        }
    }

    pub(super) fn required(&mut self) -> Result<Group, IngestError> {
        self.next_group()?
            .ok_or_else(|| self.error("the file ends inside a section".to_string()))
    }

    pub(super) fn next_in_record(&mut self) -> Result<Option<Group>, IngestError> {
        let group = self.required()?;
        if group.code == 0 {
            self.held = Some(group);
            return Ok(None);
        }
        Ok(Some(group))
    }

    pub(super) fn next_in_entity(
        &mut self,
        attributes: &mut EntityAttributes,
    ) -> Result<Option<Group>, IngestError> {
        while let Some(group) = self.next_in_record()? {
            match group.code {
                5 => attributes.handle = Some(group.value.trim().to_string()),
                8 => attributes.appearance.layer = group.value.trim().to_string(),
                39 => attributes.thickness = self.real(&group)?,
                60 => attributes.is_invisible = self.integer(&group)? != 0,
                62 => attributes
                    .appearance
                    .set_color_index(self.integer(&group)?)
                    .map_err(|problem| self.error(problem))?,
                67 => attributes.is_in_paper_space = self.integer(&group)? != 0,
                210 | 220 | 230 => self.read_axis(&group, &mut attributes.extrusion)?,
                420 => attributes.appearance.set_true_color(self.integer(&group)?),
                440 => attributes
                    .appearance
                    .set_transparency(self.integer(&group)?)
                    .map_err(|problem| self.error(problem))?,
                _ => return Ok(Some(group)),
            }
        }
        Ok(None)
    }

    pub(super) fn rest_of_entity(
        &mut self,
        attributes: &mut EntityAttributes,
    ) -> Result<(), IngestError> {
        while self.next_in_entity(attributes)?.is_some() {}
        Ok(())
    }

    pub(super) fn read_header(&mut self) -> Result<HeaderVariables, IngestError> {
        let mut variables = HeaderVariables::default();
        loop {
            let group = self.required()?;
            if is_end_of_section(&group) {
                return Ok(variables);
            }
            if group.code != 9 {
                continue;
            }
            match group.value.trim() {
                "$INSUNITS" => {
                    let value = self.required()?;
                    variables.insertion_units = Some(self.integer(&value)?);
                }
                "$ACADVER" => variables.release = self.required()?.value.trim().to_string(),
                "$DWGCODEPAGE" => {
                    variables.code_page = self.required()?.value.trim().to_ascii_uppercase();
                }
                _ => {}
            }
        }
    }

    pub(super) fn decode_text_as_in(&mut self, header: &HeaderVariables) {
        self.encoding = text_encoding(&header.release, &header.code_page);
    }

    pub(super) fn read_axis(&self, group: &Group, point: &mut [f64; 3]) -> Result<(), IngestError> {
        // dxf writes a point's x, y and z ten codes apart, such as 11, 21 and 31
        point[(group.code / 10 % 10 - 1) as usize] = self.real(group)?;
        Ok(())
    }

    pub(super) fn object_axes(&self, attributes: &EntityAttributes) -> Result<Affine, IngestError> {
        if attributes.extrusion == [0.0; 3] {
            return Err(self.error("the entity has a zero extrusion direction".to_string()));
        }
        Ok(object_to_world(attributes.extrusion))
    }

    pub(super) fn real(&self, group: &Group) -> Result<f64, IngestError> {
        group
            .value
            .trim()
            .parse()
            .ok()
            .filter(|value: &f64| value.is_finite())
            .ok_or_else(|| {
                self.error(format!(
                    "group {} value {:?} is not a number",
                    group.code, group.value
                ))
            })
    }

    pub(super) fn integer(&self, group: &Group) -> Result<i64, IngestError> {
        group.value.trim().parse().map_err(|_| {
            self.error(format!(
                "group {} value {:?} is not an integer",
                group.code, group.value
            ))
        })
    }

    pub(super) fn hexadecimal(&self, group: &Group) -> Result<Vec<u8>, IngestError> {
        let digits = group.value.trim().as_bytes();
        digits
            .chunks(2)
            .map(|pair| {
                std::str::from_utf8(pair)
                    .ok()
                    .filter(|pair| pair.len() == 2)
                    .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                    .ok_or_else(|| {
                        self.error(format!("group {} is not hexadecimal bytes", group.code))
                    })
            })
            .collect()
    }

    pub(super) fn count(&self, group: &Group) -> Result<usize, IngestError> {
        usize::try_from(self.integer(group)?).map_err(|_| {
            self.error(format!(
                "group {} value {} is not a count",
                group.code, group.value
            ))
        })
    }

    pub(super) fn error(&self, message: String) -> IngestError {
        let place = match self.format {
            GroupFormat::Text => format!("DXF line {}", self.position),
            GroupFormat::TextOfDwg => format!("DWG object {}", self.dwg_handle),
            GroupFormat::Binary { .. } => format!("DXF byte {}", self.position),
        };
        IngestError::ParseError(format!("{place}: {message}"))
    }
}
