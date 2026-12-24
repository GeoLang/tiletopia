use super::groups::GroupReader;
use crate::IngestError;
use std::collections::HashMap;
use std::io::BufRead;

const WHITE: [u8; 3] = [255; 3];

// color indexes 10 to 249 have a hue in their first two digits and one of these brightnesses in their last
const BRIGHTNESS_BY_SHADE: [f64; 5] = [255.0, 165.75, 127.5, 76.5, 38.25];
const HUES: i32 = 24;

pub(super) const LAYER_TRANSPARENCY_APPLICATION: &str = "AcCmTransparency";

// the top byte of a transparency whose low byte is an alpha
const ALPHA_VALUE: i64 = 2;

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum EntityColor {
    #[default]
    ByLayer,
    ByBlock,
    Rgb([u8; 3]),
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
enum EntityOpacity {
    #[default]
    ByLayer,
    ByBlock,
    Alpha(u8),
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Appearance {
    pub layer: String,
    color: EntityColor,
    has_true_color: bool,
    opacity: EntityOpacity,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            layer: "0".to_string(),
            color: EntityColor::ByLayer,
            has_true_color: false,
            opacity: EntityOpacity::ByLayer,
        }
    }
}

impl Appearance {
    pub(super) fn set_color_index(&mut self, index: i64) -> Result<(), String> {
        let color = match index {
            0 => EntityColor::ByBlock,
            256 => EntityColor::ByLayer,
            index => EntityColor::Rgb(indexed_color(index)?),
        };
        if !self.has_true_color {
            self.color = color;
        }
        Ok(())
    }

    pub(super) fn with_color_index(self, index: i64) -> Result<Self, String> {
        Ok(Self {
            color: EntityColor::Rgb(indexed_color(index)?),
            has_true_color: false,
            ..self
        })
    }

    pub(super) fn set_true_color(&mut self, value: i64) {
        self.has_true_color = true;
        self.color = EntityColor::Rgb(true_color(value));
    }

    pub(super) fn set_transparency(&mut self, value: i64) -> Result<(), String> {
        self.opacity = match value >> 24 {
            0 => EntityOpacity::ByLayer,
            1 => EntityOpacity::ByBlock,
            ALPHA_VALUE => EntityOpacity::Alpha(value as u8),
            _ => return Err(format!("{value} is not a transparency")),
        };
        Ok(())
    }
}

pub(super) struct Layer {
    color: [u8; 3],
    alpha: u8,
    is_off: bool,
    pub is_frozen: bool,
}

impl Layer {
    pub(super) fn is_hidden(&self) -> bool {
        self.is_off || self.is_frozen
    }
}

static UNLISTED_LAYER: Layer = Layer {
    color: WHITE,
    alpha: u8::MAX,
    is_off: false,
    is_frozen: false,
};

#[derive(Clone, Copy)]
pub(super) struct ResolvedAppearance<'a> {
    pub layer_name: &'a str,
    pub layer: &'a Layer,
    color: [u8; 3],
    alpha: u8,
}

impl ResolvedAppearance<'_> {
    pub(super) const OUTSIDE_BLOCKS: ResolvedAppearance<'static> = ResolvedAppearance {
        layer_name: "0",
        layer: &UNLISTED_LAYER,
        color: WHITE,
        alpha: u8::MAX,
    };

    pub(super) fn vertex_color(&self) -> [u8; 4] {
        let [red, green, blue] = self.color.map(linear);
        [red, green, blue, self.alpha]
    }
}

fn linear(srgb: u8) -> u8 {
    // gltf's COLOR_0 is linear, and dxf colors are srgb
    let srgb = f64::from(srgb) / 255.0;
    let linear = if srgb <= 0.04045 {
        srgb / 12.92
    } else {
        ((srgb + 0.055) / 1.055).powf(2.4)
    };
    (linear * 255.0).round() as u8
}

fn true_color(value: i64) -> [u8; 3] {
    [16, 8, 0].map(|shift| (value >> shift) as u8)
}

fn indexed_color(index: i64) -> Result<[u8; 3], String> {
    Ok(match index {
        1 => [255, 0, 0],
        2 => [255, 255, 0],
        3 => [0, 255, 0],
        4 => [0, 255, 255],
        5 => [0, 0, 255],
        6 => [255, 0, 255],
        7 => WHITE,
        8 => [128; 3],
        9 => [192; 3],
        10..250 => {
            let brightest = BRIGHTNESS_BY_SHADE[index as usize % 10 / 2];
            let darkest = if index % 2 == 0 { 0.0 } else { brightest / 2.0 };
            let hue = index as i32 / 10 - 1;
            // red, green and blue peak at hues 0, 8 and 16
            [0, 8, 16].map(|peak| {
                let steps_apart = (hue - peak).rem_euclid(HUES);
                let steps_apart = steps_apart.min(HUES - steps_apart);
                let strength = (f64::from(8 - steps_apart) / 4.0).clamp(0.0, 1.0);
                (darkest + (brightest - darkest) * strength) as u8
            })
        }
        250 => [0; 3],
        251 => [101; 3],
        252 => [102; 3],
        253 => [153; 3],
        254 => [204; 3],
        255 => WHITE,
        _ => return Err(format!("{index} is not a color index")),
    })
}

pub(super) fn table_key(name: &str) -> String {
    // autocad matches layer and block names without regard to case
    name.to_uppercase()
}

#[derive(Default)]
pub(super) struct Layers(HashMap<String, Layer>);

impl Layers {
    pub(super) fn read_from_tables<R: BufRead>(
        &mut self,
        reader: &mut GroupReader<R>,
    ) -> Result<(), IngestError> {
        loop {
            let group = reader.required()?;
            if group.code != 0 {
                continue;
            }
            match group.value.trim() {
                "ENDSEC" => return Ok(()),
                "LAYER" => self.read_layer(reader)?,
                _ => {}
            }
        }
    }

    fn read_layer<R: BufRead>(&mut self, reader: &mut GroupReader<R>) -> Result<(), IngestError> {
        const FROZEN: i64 = 1;
        let mut name = String::new();
        let mut layer = Layer { ..UNLISTED_LAYER };
        let mut true_layer_color = None;
        let mut application = String::new();
        while let Some(group) = reader.next_in_record()? {
            match group.code {
                2 => name = group.value.trim().to_string(),
                62 => {
                    let index = reader.integer(&group)?;
                    // a layer that is off has its color index negated
                    layer.is_off = index < 0;
                    // libredwg writes 0 for a layer without a color
                    if index != 0 {
                        layer.color = indexed_color(index.saturating_abs())
                            .map_err(|problem| reader.error(problem))?;
                    }
                }
                70 => layer.is_frozen = reader.integer(&group)? & FROZEN != 0,
                420 => true_layer_color = Some(true_color(reader.integer(&group)?)),
                1001 => application = group.value.trim().to_string(),
                // autocad stores a layer's transparency in extended data, and only entities have a group 440
                1071 if application == LAYER_TRANSPARENCY_APPLICATION => {
                    // autocad writes 0 for a layer with no transparency
                    let value = reader.integer(&group)?;
                    if value >> 24 == ALPHA_VALUE {
                        layer.alpha = value as u8;
                    }
                }
                _ => {}
            }
        }
        layer.color = true_layer_color.unwrap_or(layer.color);
        self.0.insert(table_key(&name), layer);
        Ok(())
    }

    pub(super) fn resolve<'a>(
        &'a self,
        appearance: &'a Appearance,
        insert: Option<ResolvedAppearance<'a>>,
    ) -> ResolvedAppearance<'a> {
        let around = insert.unwrap_or(ResolvedAppearance::OUTSIDE_BLOCKS);
        // autocad draws layer 0 entities of a block on the layer of the block's insert
        let (layer_name, layer) = if insert.is_some() && appearance.layer == "0" {
            (around.layer_name, around.layer)
        } else {
            let listed = self.0.get(&table_key(&appearance.layer));
            (appearance.layer.as_str(), listed.unwrap_or(&UNLISTED_LAYER))
        };
        ResolvedAppearance {
            layer_name,
            layer,
            color: match appearance.color {
                EntityColor::ByLayer => layer.color,
                EntityColor::ByBlock => around.color,
                EntityColor::Rgb(color) => color,
            },
            alpha: match appearance.opacity {
                EntityOpacity::ByLayer => layer.alpha,
                EntityOpacity::ByBlock => around.alpha,
                EntityOpacity::Alpha(alpha) => alpha,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_indexes_have_the_autocad_palette_colors() {
        // from the AutoCAD 2020 palette in ezdxf 1.4.5
        for (index, color) in [
            (1, 0xFF0000),
            (8, 0x808080),
            (11, 0xFF7F7F),
            (12, 0xA50000),
            (20, 0xFF3F00),
            (33, 0xA57C52),
            (62, 0x7CA500),
            (95, 0x3F7F3F),
            (170, 0x0000FF),
            (241, 0xFF7F9F),
            (254, 0xCCCCCC),
        ] {
            assert_eq!(indexed_color(index).unwrap(), true_color(color), "{index}");
        }
        assert!(indexed_color(257).is_err());
    }
}
