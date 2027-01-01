use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceOptions {
    pub base_terrain: Option<BaseTerrain>,
    pub clamps_to_terrain: bool,
    pub height_reference: Option<HeightReference>,
    pub metres_per_height_unit: Option<f64>,
    pub water_at_sea_level: Option<bool>,
    pub crs_overrides_the_files: bool,
    pub ignores_colors: bool,
    pub ignores_textures: bool,
    pub x_axis_from_east_degrees: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum BaseTerrain {
    Global,
    Asset(Uuid),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HeightReference {
    MeanSeaLevel,
    Wgs84,
}
