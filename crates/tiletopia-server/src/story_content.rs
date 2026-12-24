use std::fmt;

use jiff::Timestamp;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MOST_TITLE_CHARS: usize = 200;
const MOST_DESCRIPTION_CHARS: usize = 2_000;
const MOST_SLIDES: usize = 200;
const MOST_ASSETS_PER_SLIDE: usize = 50;
const MOST_LABELS_PER_SLIDE: usize = 100;
const MOST_BLOCKS_PER_SLIDE: usize = 200;
const MOST_STYLE_CATEGORIES: usize = 50;
const STYLE_COLORS: std::ops::RangeInclusive<usize> = 2..=12;
const SLIDE_SECONDS: std::ops::RangeInclusive<f32> = 1.0..=3600.0;
const TRANSITION_SECONDS: std::ops::RangeInclusive<f32> = 0.0..=60.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slide {
    pub id: Uuid,
    pub title: String,
    #[serde(default)]
    pub text: Vec<TextBlock>,
    pub camera: CameraPosition,
    #[serde(default)]
    pub assets: Vec<SlideAsset>,
    #[serde(default)]
    pub terrain: SlideTerrain,
    #[serde(default)]
    pub buildings: bool,
    #[serde(default)]
    pub annotations: Vec<SlideAnnotation>,
    #[serde(default)]
    pub time: Option<SlideTime>,
    pub duration_seconds: f32,
    pub transition: SlideTransition,
    pub transition_seconds: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TextBlock {
    Heading {
        runs: Vec<TextRun>,
    },
    Paragraph {
        runs: Vec<TextRun>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<TextRun>>,
    },
    Image {
        image_id: Uuid,
        alt: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextRun {
    pub text: String,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
    #[serde(default)]
    pub link: Option<WebLink>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct WebLink(Url);

impl TryFrom<String> for WebLink {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let url = Url::parse(&text).map_err(|error| format!("link {text:?}: {error}"))?;
        match url.scheme() {
            "http" | "https" | "mailto" => Ok(Self(url)),
            scheme => Err(format!(
                "link {text:?} has the scheme {scheme}, expected http, https or mailto"
            )),
        }
    }
}

impl From<WebLink> for String {
    fn from(link: WebLink) -> Self {
        link.0.into()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CameraPosition {
    pub longitude: f64,
    pub latitude: f64,
    pub height: f64,
    pub heading: f64,
    pub pitch: f64,
    pub roll: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlideAsset {
    pub id: Uuid,
    #[serde(default)]
    pub style: Option<AssetStyle>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssetStyle {
    Solid {
        color: HexColor,
        opacity: f32,
    },
    Graduated {
        property: String,
        legend_title: String,
        minimum: f64,
        maximum: f64,
        colors: Vec<HexColor>,
        #[serde(default)]
        stepped: bool,
    },
    Categorized {
        property: String,
        legend_title: String,
        categories: Vec<StyleCategory>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StyleCategory {
    pub value: String,
    pub label: String,
    pub color: HexColor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct HexColor(String);

impl TryFrom<String> for HexColor {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let is_hex_color = text.strip_prefix('#').is_some_and(|digits| {
            digits.len() == 6 && digits.bytes().all(|byte| byte.is_ascii_hexdigit())
        });
        if is_hex_color {
            Ok(Self(text))
        } else {
            Err(format!("color {text:?}, expected #rrggbb"))
        }
    }
}

impl From<HexColor> for String {
    fn from(color: HexColor) -> Self {
        color.0
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlideTerrain {
    #[default]
    Flat,
    Global,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlideAnnotation {
    pub text: String,
    pub longitude: f64,
    pub latitude: f64,
    pub height: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlideTime {
    #[serde(serialize_with = "crate::rfc3339::serialize")]
    pub start: Timestamp,
    #[serde(default, serialize_with = "crate::rfc3339::serialize_optional")]
    pub stop: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SlideTransition {
    Fly,
    Cut,
    Fade,
}

impl Slide {
    pub(crate) fn image_ids(&self) -> impl Iterator<Item = Uuid> {
        self.text.iter().filter_map(|block| match block {
            TextBlock::Image { image_id, .. } => Some(*image_id),
            TextBlock::Heading { .. } | TextBlock::Paragraph { .. } | TextBlock::List { .. } => {
                None
            }
        })
    }

    fn check(&self) -> Result<(), String> {
        check_length("title", &self.title, MOST_TITLE_CHARS)?;
        check_count("text blocks", self.text.len(), MOST_BLOCKS_PER_SLIDE)?;
        check_count("assets", self.assets.len(), MOST_ASSETS_PER_SLIDE)?;
        check_count("annotations", self.annotations.len(), MOST_LABELS_PER_SLIDE)?;
        check_place(self.camera.longitude, self.camera.latitude)?;
        for annotation in &self.annotations {
            check_place(annotation.longitude, annotation.latitude)?;
        }
        for style in self.assets.iter().filter_map(|asset| asset.style.as_ref()) {
            style.check()?;
        }
        if let Some(SlideTime {
            start,
            stop: Some(stop),
        }) = self.time
            && stop <= start
        {
            return Err("time.stop has to be after time.start".to_string());
        }
        check_range("duration_seconds", self.duration_seconds, SLIDE_SECONDS)?;
        check_range(
            "transition_seconds",
            self.transition_seconds,
            TRANSITION_SECONDS,
        )
    }
}

impl AssetStyle {
    fn check(&self) -> Result<(), String> {
        match self {
            Self::Solid { opacity, .. } => check_range("opacity", *opacity, 0.0..=1.0),
            Self::Graduated {
                minimum,
                maximum,
                colors,
                ..
            } => {
                if minimum >= maximum {
                    return Err("a graduated style's minimum has to be below its maximum".into());
                }
                check_range("the number of style colors", colors.len(), STYLE_COLORS)
            }
            Self::Categorized { categories, .. } => {
                check_count("style categories", categories.len(), MOST_STYLE_CATEGORIES)
            }
        }
    }
}

pub(crate) fn check_story(title: &str, description: &str, slides: &[Slide]) -> Result<(), String> {
    check_length("title", title, MOST_TITLE_CHARS)?;
    check_length("description", description, MOST_DESCRIPTION_CHARS)?;
    check_count("slides", slides.len(), MOST_SLIDES)?;
    for (index, slide) in slides.iter().enumerate() {
        slide
            .check()
            .map_err(|problem| format!("slide {}: {problem}", index + 1))?;
    }
    Ok(())
}

pub(crate) fn check_length(name: &str, text: &str, most_chars: usize) -> Result<(), String> {
    if text.chars().count() > most_chars {
        return Err(format!("{name} is longer than {most_chars} characters"));
    }
    Ok(())
}

fn check_count(name: &str, count: usize, most: usize) -> Result<(), String> {
    if count > most {
        return Err(format!("{count} {name}, at most {most} are stored"));
    }
    Ok(())
}

fn check_range<T: PartialOrd + fmt::Debug>(
    name: &str,
    value: T,
    allowed: std::ops::RangeInclusive<T>,
) -> Result<(), String> {
    if !allowed.contains(&value) {
        return Err(format!("{name} is {value:?}, expected {allowed:?}"));
    }
    Ok(())
}

fn check_place(longitude: f64, latitude: f64) -> Result<(), String> {
    check_range("longitude", longitude, -180.0..=180.0)?;
    check_range("latitude", latitude, -90.0..=90.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn slide_with(field: &str, value: serde_json::Value) -> Result<Slide, serde_json::Error> {
        let mut slide = json!({
            "id": Uuid::new_v4(),
            "title": "harbour",
            "camera": {
                "longitude": 7.4, "latitude": 43.7, "height": 900.0,
                "heading": 0.0, "pitch": -40.0, "roll": 0.0,
            },
            "duration_seconds": 5.0,
            "transition": "fly",
            "transition_seconds": 2.0,
        });
        slide[field] = value;
        serde_json::from_value(slide)
    }

    #[test]
    fn a_link_that_runs_script_does_not_parse() {
        let linked = |link: &str| {
            slide_with(
                "text",
                json!([{"type": "paragraph", "runs": [{"text": "read", "link": link}]}]),
            )
        };
        for link in [
            "javascript:alert(1)",
            " JaVaScRiPt:alert(1)",
            "java\nscript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:x",
            "/relative",
        ] {
            assert!(linked(link).is_err(), "{link:?}");
        }
        assert!(linked("https://example.com/a").is_ok());
        assert!(linked("mailto:someone@example.com").is_ok());
    }

    #[test]
    fn a_style_colour_is_six_hex_digits() {
        let colored = |color: &str| {
            slide_with(
                "assets",
                json!([{"id": Uuid::new_v4(), "style": {"type": "solid", "color": color, "opacity": 0.5}}]),
            )
        };
        assert!(colored("#a1B2c3").is_ok());
        for color in ["red", "#abc", "#12345g", "') || true"] {
            assert!(colored(color).is_err(), "{color}");
        }
    }

    #[test]
    fn values_out_of_range_are_refused_with_the_slide_number() {
        for (field, value) in [
            ("duration_seconds", json!(0.0)),
            ("transition_seconds", json!(61.0)),
            (
                "time",
                json!({"start": "2026-06-21T12:00:00Z", "stop": "2026-06-21T12:00:00Z"}),
            ),
            (
                "annotations",
                json!([{"text": "a", "longitude": 181.0, "latitude": 0.0, "height": 0.0}]),
            ),
            (
                "assets",
                json!([{"id": Uuid::new_v4(), "style": {
                    "type": "graduated", "property": "Year", "legend_title": "", "minimum": 9.0,
                    "maximum": 1.0, "colors": ["#000000", "#ffffff"],
                }}]),
            ),
        ] {
            let slide = slide_with(field, value).unwrap();
            let refusal = check_story("a", "", &[slide]).unwrap_err();
            assert!(refusal.starts_with("slide 1: "), "{field}: {refusal}");
        }
    }
}
