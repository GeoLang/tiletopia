use serde::{Deserialize, Serialize};

type Rgba = [u8; 4];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum RasterStyle {
    Values {
        band: usize,
        matching: Matching,
        colors: Vec<(f64, HexColor)>,
        #[serde(default)]
        clear: Vec<[f64; 2]>,
    },
    Stretch {
        band: usize,
        colors: Vec<HexColor>,
        #[serde(default)]
        clear: Vec<[f64; 2]>,
    },
    Rgb {
        channels: [ChannelStyle; 3],
        #[serde(default)]
        clear: Vec<[f64; 2]>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Matching {
    Between,
    UpTo,
    Exact,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ChannelStyle {
    band: usize,
    low: Option<f64>,
    high: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct HexColor(Rgba);

impl TryFrom<String> for HexColor {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let is_hex = text.len() == 8 && text.bytes().all(|digit| digit.is_ascii_hexdigit());
        u32::from_str_radix(&text, 16)
            .ok()
            .filter(|_| is_hex)
            .map(|color| Self(color.to_be_bytes()))
            .ok_or_else(|| format!("colour {text}: expected 8 hex digits, such as 21918cff"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CellColors {
    scheme: Scheme,
    clear: Vec<[f64; 2]>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scheme {
    Values {
        band: usize,
        matching: Matching,
        colors: Vec<(f64, Rgba)>,
    },
    Rgb([BandRange; 3]),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct BandRange {
    band: usize,
    low: f64,
    high: f64,
}

impl RasterStyle {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        serde_json::from_str(text).map_err(|error| format!("style: {error}"))
    }

    pub(crate) fn has_classes(&self) -> bool {
        matches!(
            self,
            Self::Values {
                matching: Matching::UpTo | Matching::Exact,
                ..
            }
        )
    }

    pub(super) fn for_file(
        self,
        band_count: usize,
        range_of: impl Fn(usize) -> Result<(f64, f64), String>,
    ) -> Result<CellColors, String> {
        let index = |band: usize| {
            (1..=band_count)
                .contains(&band)
                .then(|| band - 1)
                .ok_or_else(|| format!("style: band {band} is not one of the {band_count} bands"))
        };
        let some_colors = |count: usize| match count {
            0 => Err("style: colors has no colour".to_string()),
            _ => Ok(()),
        };
        let (scheme, clear) = match self {
            Self::Values {
                band,
                matching,
                colors,
                clear,
            } => {
                some_colors(colors.len())?;
                let mut colors: Vec<(f64, Rgba)> = colors
                    .into_iter()
                    .map(|(value, HexColor(color))| (value, color))
                    .collect();
                colors.sort_by(|one, other| one.0.total_cmp(&other.0));
                let band = index(band)?;
                (
                    Scheme::Values {
                        band,
                        matching,
                        colors,
                    },
                    clear,
                )
            }
            Self::Stretch {
                band,
                colors,
                clear,
            } => {
                some_colors(colors.len())?;
                let band = index(band)?;
                let (low, high) = range_of(band)?;
                let steps = (colors.len() - 1).max(1) as f64;
                let place = |(step, HexColor(color)): (usize, HexColor)| {
                    (low + (high - low) * step as f64 / steps, color)
                };
                let colors = colors.into_iter().enumerate().map(place).collect();
                (
                    Scheme::Values {
                        band,
                        matching: Matching::Between,
                        colors,
                    },
                    clear,
                )
            }
            Self::Rgb { channels, clear } => {
                let [red, green, blue] = channels.map(|channel| {
                    let band = index(channel.band)?;
                    let (low, high) = match (channel.low, channel.high) {
                        (Some(low), Some(high)) => (low, high),
                        _ => range_of(band)?,
                    };
                    Ok::<_, String>(BandRange { band, low, high })
                });
                (Scheme::Rgb([red?, green?, blue?]), clear)
            }
        };
        Ok(CellColors { scheme, clear })
    }
}

fn is_same_value(one: f64, other: f64) -> bool {
    // 32 bit cells differ slightly from the decimal numbers in a project file
    (one - other).abs() <= one.abs().max(other.abs()) * 1e-6
}

fn mixed(from: Rgba, to: Rgba, share: f64) -> Rgba {
    std::array::from_fn(|channel| {
        let [from, to] = [from[channel], to[channel]].map(f64::from);
        (from + (to - from) * share).round() as u8
    })
}

fn color_of_value(value: f64, matching: Matching, colors: &[(f64, Rgba)]) -> Option<Rgba> {
    let above = colors.partition_point(|&(stop, _)| stop < value);
    match matching {
        Matching::Exact => {
            let neighbours = &colors[above.saturating_sub(1)..(above + 1).min(colors.len())];
            neighbours
                .iter()
                .find(|&&(stop, _)| is_same_value(stop, value))
                .map(|&(_, color)| color)
        }
        Matching::UpTo => {
            let below = above.checked_sub(1).map(|index| colors[index]);
            below
                .filter(|&(stop, _)| is_same_value(stop, value))
                .or_else(|| colors.get(above).copied())
                .map(|(_, color)| color)
        }
        Matching::Between => Some(match (above.checked_sub(1), colors.get(above)) {
            (None, _) => colors[0].1,
            (Some(last), None) => colors[last].1,
            (Some(below), Some(&(high, to))) => {
                let (low, from) = colors[below];
                mixed(from, to, (value - low) / (high - low))
            }
        }),
    }
}

impl CellColors {
    pub(super) fn has_classes(&self) -> bool {
        matches!(
            self.scheme,
            Scheme::Values {
                matching: Matching::UpTo | Matching::Exact,
                ..
            }
        )
    }

    pub(super) fn color(&self, value_of: impl Fn(usize) -> f64) -> Option<Rgba> {
        let is_clear = |value: f64| {
            let in_range = |&[low, high]: &[f64; 2]| {
                (low..=high).contains(&value)
                    || is_same_value(value, low)
                    || is_same_value(value, high)
            };
            value.is_nan() || self.clear.iter().any(in_range)
        };
        match &self.scheme {
            Scheme::Values {
                band,
                matching,
                colors,
            } => {
                let value = value_of(*band);
                if is_clear(value) {
                    return None;
                }
                color_of_value(value, *matching, colors)
            }
            Scheme::Rgb(channels) => {
                let values = channels.map(|channel| value_of(channel.band));
                if values.iter().all(|&value| is_clear(value)) {
                    return None;
                }
                let [red, green, blue] = std::array::from_fn(|channel| {
                    let BandRange { low, high, .. } = channels[channel];
                    super::to_channel(values[channel], low, high)
                });
                Some([red, green, blue, 255])
            }
        }
    }
}
