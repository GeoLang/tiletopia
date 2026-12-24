use std::collections::BTreeMap;

use tiletopia_core::glb_writer::{
    GlbMesh, MetadataProperty, MetadataValues, TileMetadata, write_glb,
};
use tiletopia_core::spatial::{WGS84_A, WGS84_F, geodetic_to_ecef};

use super::elements::{AreaElement, Building, Footprint, Tags};
use super::volume::{RoofAxis, RoofShape, Surface, Volume};

// cesium osm buildings documents 3 metres per level and at least 1 level
const METRES_PER_LEVEL: f64 = 3.0;
// the tallest building has 163 levels and 828 metres, and taller tags are typing errors
const HIGHEST_BUILDING: f64 = 1000.0;
const MOST_LEVELS: f64 = 200.0;
const METRES_PER_FOOT: f64 = 0.3048;

fn metres(raw: &str) -> Option<f64> {
    // openstreetmap heights are metres with an optional unit, or feet and inches such as 40'6"
    let raw = raw.trim();
    let number = |text: &str| text.trim().parse::<f64>().ok();
    let value = if let Some((feet, inches)) = raw.split_once('\'') {
        let inches = match inches.trim().trim_end_matches('"') {
            "" => 0.0,
            inches => number(inches)?,
        };
        (number(feet)? + inches / 12.0) * METRES_PER_FOOT
    } else if let Some(feet) = raw.strip_suffix("ft") {
        number(feet)? * METRES_PER_FOOT
    } else {
        number(raw.strip_suffix('m').unwrap_or(raw))?
    };
    (value > 0.0 && value <= HIGHEST_BUILDING).then_some(value)
}

fn levels(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|levels| *levels > 0.0 && *levels <= MOST_LEVELS)
}

struct Heights {
    floor: f64,
    top: f64,
    roof: f64,
}

fn roof_shape(tags: &Tags) -> RoofShape {
    match tags.get("roof:shape").map(String::as_str) {
        Some("skillion") => RoofShape::Skillion,
        Some("gabled") => RoofShape::Gabled,
        Some("hipped") => RoofShape::Hipped,
        Some("pyramidal") => RoofShape::Pyramidal,
        Some("dome") => RoofShape::Dome,
        _ => RoofShape::Flat,
    }
}

fn roof_axis(tags: &Tags) -> RoofAxis {
    if let Some(degrees) = tags.get("roof:direction").and_then(|raw| bearing(raw)) {
        return RoofAxis::SlopeBearing(degrees);
    }
    match tags.get("roof:orientation").map(String::as_str) {
        Some("across") => RoofAxis::AcrossLongSide,
        _ => RoofAxis::AlongLongSide,
    }
}

fn bearing(raw: &str) -> Option<f64> {
    const POINTS: [&str; 16] = [
        "N", "NNE", "NE", "ENE", "E", "ESE", "SE", "SSE", "S", "SSW", "SW", "WSW", "W", "WNW",
        "NW", "NNW",
    ];
    let raw = raw.trim();
    if let Some(point) = POINTS
        .iter()
        .position(|point| point.eq_ignore_ascii_case(raw))
    {
        return Some(point as f64 * 22.5);
    }
    raw.trim_end_matches('°')
        .parse::<f64>()
        .ok()
        .filter(|degrees| degrees.is_finite())
}

fn heights(tags: &Tags, building: &Tags) -> Heights {
    let has_height = |tags: &Tags| {
        tags.get("height").and_then(|raw| metres(raw)).is_some()
            || tags
                .get("building:levels")
                .and_then(|raw| levels(raw))
                .is_some()
    };
    let sizes = if has_height(tags) { tags } else { building };
    let tagged = |tags: &Tags, metres_key: &str, levels_key: &str| {
        tags.get(metres_key)
            .and_then(|raw| metres(raw))
            .or_else(|| Some(levels(tags.get(levels_key)?)? * METRES_PER_LEVEL))
    };
    let floor = tagged(tags, "min_height", "building:min_level").unwrap_or(0.0);
    let is_flat = roof_shape(tags) == RoofShape::Flat;
    let tagged_roof = tagged(tags, "roof:height", "roof:levels").filter(|_| !is_flat);
    let level_count = sizes.get("building:levels").and_then(|raw| levels(raw));
    let (top, default_roof) = match sizes.get("height").and_then(|raw| metres(raw)) {
        Some(top) => (top, METRES_PER_LEVEL.min((top - floor) * 0.5)),
        None => {
            let default_roof = METRES_PER_LEVEL;
            // building:levels leaves out the levels under the roof
            let roof = if is_flat {
                0.0
            } else {
                tagged_roof.unwrap_or(default_roof)
            };
            let walls = level_count.unwrap_or(1.0) * METRES_PER_LEVEL;
            (walls + roof, default_roof)
        }
    };
    let top = if top > floor {
        top
    } else {
        floor + METRES_PER_LEVEL
    };
    let roof = if is_flat {
        0.0
    } else {
        tagged_roof.unwrap_or(default_roof)
    };
    Heights {
        floor,
        top,
        // a spire's roof:height is its whole height, and some tags are larger still
        roof: roof.clamp(0.0, top - floor),
    }
}

type Colour = [u8; 3];

fn colour(tags: &Tags, building: &Tags, key: &str) -> Option<Colour> {
    let raw = tags.get(key).or_else(|| building.get(key))?;
    let [red, green, blue, _] = csscolorparser::parse(raw.trim()).ok()?.to_rgba8();
    Some([red, green, blue])
}

fn hex([red, green, blue]: Colour) -> String {
    format!("#{red:02x}{green:02x}{blue:02x}")
}

const WHITE: Colour = [255; 3];

fn linear(colour: Colour) -> [u8; 4] {
    // gltf vertex colours are linear, and css colours are srgb
    let [red, green, blue] = colour.map(|channel| {
        let encoded = f64::from(channel) / 255.0;
        let linear = if encoded <= 0.04045 {
            encoded / 12.92
        } else {
            ((encoded + 0.055) / 1.055).powf(2.4)
        };
        (linear * 255.0).round() as u8
    });
    [red, green, blue, u8::MAX]
}

struct Feature<'a> {
    building: &'a Building,
    drawn: &'a AreaElement,
    base: f64,
    heights: Heights,
    wall_colour: Option<Colour>,
    roof_colour: Option<Colour>,
}

impl Feature<'_> {
    fn is_part(&self) -> bool {
        !std::ptr::eq(self.drawn, &self.building.outline)
    }

    fn has_two_colours(&self) -> bool {
        // cesium multiplies a style's cesium#color into every face, roofs too
        self.roof_colour
            .is_some_and(|roof| roof != self.wall_colour.unwrap_or(WHITE))
    }

    fn vertex_colour(&self, surface: Surface) -> [u8; 4] {
        if !self.has_two_colours() {
            return linear(WHITE);
        }
        linear(
            match surface {
                Surface::Wall => self.wall_colour,
                Surface::Roof => self.roof_colour,
            }
            .unwrap_or(WHITE),
        )
    }
}

fn features<'a>(buildings: &'a [Building], bases: &[f64]) -> Vec<Feature<'a>> {
    buildings
        .iter()
        .zip(bases)
        .flat_map(|(building, &base)| {
            let outline = building.outline_is_drawn.then_some(&building.outline);
            outline
                .into_iter()
                .chain(&building.parts)
                .map(move |drawn| {
                    let tags = &building.outline.tags;
                    Feature {
                        building,
                        drawn,
                        base,
                        heights: heights(&drawn.tags, tags),
                        wall_colour: colour(&drawn.tags, tags, "building:colour"),
                        roof_colour: colour(&drawn.tags, tags, "roof:colour"),
                    }
                })
        })
        .collect()
}

struct LocalPlan {
    origin: [f64; 2],
    metres_per_degree: [f64; 2],
}

impl LocalPlan {
    fn new(origin: [f64; 2]) -> Self {
        let latitude = origin[1].to_radians();
        let eccentricity_squared = WGS84_F * (2.0 - WGS84_F);
        let curvature = 1.0 - eccentricity_squared * latitude.sin().powi(2);
        let east_radius = WGS84_A / curvature.sqrt();
        let north_radius = east_radius * (1.0 - eccentricity_squared) / curvature;
        LocalPlan {
            origin,
            metres_per_degree: [
                (east_radius * latitude.cos()).to_radians(),
                north_radius.to_radians(),
            ],
        }
    }

    fn metres(&self, [longitude, latitude]: [f64; 2]) -> [f64; 2] {
        [
            (longitude - self.origin[0]) * self.metres_per_degree[0],
            (latitude - self.origin[1]) * self.metres_per_degree[1],
        ]
    }

    fn degrees(&self, [east, north]: [f64; 2]) -> [f64; 2] {
        [
            self.origin[0] + east / self.metres_per_degree[0],
            self.origin[1] + north / self.metres_per_degree[1],
        ]
    }
}

pub(super) fn largest_extent(building: &Building) -> f64 {
    let plan = LocalPlan::new(building.centre());
    let mut low = [f64::INFINITY; 2];
    let mut high = [f64::NEG_INFINITY; 2];
    for corner in building.outer_corners() {
        let point = plan.metres(corner);
        for axis in 0..2 {
            low[axis] = low[axis].min(point[axis]);
            high[axis] = high[axis].max(point[axis]);
        }
    }
    let tallest = features(std::slice::from_ref(building), &[0.0])
        .iter()
        .map(|feature| feature.heights.top)
        .fold(0.0, f64::max);
    (high[0] - low[0]).hypot(high[1] - low[1]).max(tallest)
}

fn volume(feature: &Feature, footprint: &Footprint, plan: &LocalPlan) -> Volume {
    let ring = |ring: &Vec<[f64; 2]>| ring.iter().map(|&corner| plan.metres(corner)).collect();
    Volume {
        outer: ring(&footprint.outer),
        holes: footprint.holes.iter().map(ring).collect(),
        floor: feature.heights.floor,
        top: feature.heights.top,
        roof_height: feature.heights.roof,
        roof_shape: roof_shape(&feature.drawn.tags),
        roof_axis: roof_axis(&feature.drawn.tags),
    }
}

pub(super) fn tile_glb(
    buildings: &[Building],
    bases: &[f64],
    [west, south, east, north]: [f64; 4],
) -> Vec<u8> {
    if buildings.is_empty() {
        return empty_glb();
    }
    let centre = geodetic_to_ecef(
        ((south + north) * 0.5).to_radians(),
        ((west + east) * 0.5).to_radians(),
        0.0,
    );
    let mut glb = Vec::new();
    write_glb(
        &features_mesh(&features(buildings, bases), centre),
        &mut glb,
    )
    .expect("a glb writes into memory");
    glb
}

fn empty_glb() -> Vec<u8> {
    // cesium fails a tile whose content does not parse, and a gltf scene lists at least one node
    let mut json =
        br#"{"asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0]}],"nodes":[{}]}"#.to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    let total = 12 + 8 + json.len();
    let mut glb = Vec::with_capacity(total);
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&(total as u32).to_le_bytes());
    glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json);
    glb
}

fn z_up_to_y_up([x, y, z]: [f64; 3]) -> [f64; 3] {
    // cesium turns a gltf (x, y, z) into (x, -z, y), so z-up (x, y, z) is written as (x, z, -y)
    [x, z, -y]
}

fn features_mesh(features: &[Feature], centre: [f64; 3]) -> GlbMesh {
    let mut positions = Vec::new();
    let mut normals = Vec::new();
    let mut feature_ids = Vec::new();
    let mut colours = features.iter().any(Feature::has_two_colours).then(Vec::new);
    for (index, feature) in features.iter().enumerate() {
        for footprint in &feature.drawn.footprints {
            let plan = LocalPlan::new(footprint.outer[0]);
            for triangle in volume(feature, footprint, &plan).triangles() {
                let corners = triangle.corners.map(|[east, north, up]| {
                    let [longitude, latitude] = plan.degrees([east, north]);
                    let point = geodetic_to_ecef(
                        latitude.to_radians(),
                        longitude.to_radians(),
                        feature.base + up,
                    );
                    [0, 1, 2].map(|axis| point[axis] - centre[axis])
                });
                let Some(normal) = face_normal(corners) else {
                    continue;
                };
                for corner in corners {
                    positions.push(z_up_to_y_up(corner).map(|value| value as f32));
                    normals.push(z_up_to_y_up(normal).map(|value| value as f32));
                    feature_ids.push(index as u32);
                }
                if let Some(colours) = &mut colours {
                    colours.extend([feature.vertex_colour(triangle.surface); 3]);
                }
            }
        }
    }
    GlbMesh {
        positions,
        normals: Some(normals),
        indices: None,
        colors: colours,
        texcoords: None,
        metadata: Some(TileMetadata {
            class_name: "building".to_string(),
            properties: properties(features),
        }),
        feature_ids: Some(feature_ids),
        texture: None,
        base_color_factor: None,
        double_sided: false,
        node_translation: Some(z_up_to_y_up(centre)),
        instanced_meshes: Vec::new(),
        edge_visibility: None,
    }
}

// cesium osm buildings puts this before the names of a building:part's tags
const PART_PREFIX: &str = "part#";

fn properties(features: &[Feature]) -> Vec<MetadataProperty> {
    let text = |value: &dyn Fn(&Feature) -> Option<String>| {
        MetadataValues::OptionalString(features.iter().map(value).collect())
    };
    let number = |value: &dyn Fn(&Feature) -> Option<f64>| {
        MetadataValues::OptionalFloat64(features.iter().map(value).collect())
    };
    let mut columns = BTreeMap::from([
        (
            "elementType".to_string(),
            text(&|feature| Some(feature.building.outline.element_type.name().to_string())),
        ),
        (
            "elementId".to_string(),
            number(&|feature| Some(feature.building.outline.id as f64)),
        ),
        (
            "cesium#color".to_string(),
            text(&|feature| {
                feature
                    .wall_colour
                    .filter(|_| !feature.has_two_colours())
                    .map(hex)
            }),
        ),
        (
            "cesium#estimatedHeight".to_string(),
            MetadataValues::Float32(
                features
                    .iter()
                    .map(|feature| feature.heights.top as f32)
                    .collect(),
            ),
        ),
        (
            "cesium#longitude".to_string(),
            number(&|feature| Some(feature.building.centre()[0])),
        ),
        (
            "cesium#latitude".to_string(),
            number(&|feature| Some(feature.building.centre()[1])),
        ),
    ]);
    if features.iter().any(Feature::is_part) {
        columns.insert(
            format!("{PART_PREFIX}elementType"),
            text(&|feature| {
                feature
                    .is_part()
                    .then(|| feature.drawn.element_type.name().to_string())
            }),
        );
        columns.insert(
            format!("{PART_PREFIX}elementId"),
            number(&|feature| feature.is_part().then_some(feature.drawn.id as f64)),
        );
    }
    insert_tag_columns(&mut columns, "", features, |feature| {
        Some(&feature.building.outline.tags)
    });
    insert_tag_columns(&mut columns, PART_PREFIX, features, |feature| {
        feature.is_part().then_some(&feature.drawn.tags)
    });
    columns
        .into_iter()
        .map(|(name, values)| MetadataProperty { name, values })
        .collect()
}

fn insert_tag_columns<'a>(
    columns: &mut BTreeMap<String, MetadataValues>,
    prefix: &str,
    features: &'a [Feature<'a>],
    tags_of: impl Fn(&'a Feature<'a>) -> Option<&'a Tags>,
) {
    let mut values_by_key = BTreeMap::<&str, Vec<Option<&String>>>::new();
    for (index, feature) in features.iter().enumerate() {
        for (key, value) in tags_of(feature).into_iter().flatten() {
            values_by_key
                .entry(key)
                .or_insert_with(|| vec![None; features.len()])[index] = Some(value);
        }
    }
    for (key, values) in values_by_key {
        let column = if key == "height" {
            // cesium's style operators such as > raise an error on text
            MetadataValues::OptionalFloat32(
                values
                    .into_iter()
                    .map(|raw| metres(raw?).map(|height| height as f32))
                    .collect(),
            )
        } else {
            MetadataValues::OptionalString(values.into_iter().map(|value| value.cloned()).collect())
        };
        columns.entry(format!("{prefix}{key}")).or_insert(column);
    }
}

fn face_normal([first, second, third]: [[f64; 3]; 3]) -> Option<[f64; 3]> {
    let edge_a = [0, 1, 2].map(|axis| second[axis] - first[axis]);
    let edge_b = [0, 1, 2].map(|axis| third[axis] - first[axis]);
    let cross = [
        edge_a[1] * edge_b[2] - edge_a[2] * edge_b[1],
        edge_a[2] * edge_b[0] - edge_a[0] * edge_b[2],
        edge_a[0] * edge_b[1] - edge_a[1] * edge_b[0],
    ];
    let length = cross.iter().map(|value| value * value).sum::<f64>().sqrt();
    (length > 1e-9).then(|| cross.map(|value| value / length))
}

#[cfg(test)]
mod tests {
    use super::super::elements::ElementType;
    use super::*;

    fn tags(pairs: &[(&str, &str)]) -> Tags {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn block(id: i64, pairs: &[(&str, &str)]) -> AreaElement {
        AreaElement {
            element_type: ElementType::Way,
            id,
            tags: tags(pairs),
            footprints: vec![Footprint {
                outer: vec![
                    [7.004, 46.002],
                    [7.005, 46.002],
                    [7.005, 46.003],
                    [7.004, 46.003],
                ],
                holes: Vec::new(),
            }],
        }
    }

    #[test]
    fn heights_read_metres_and_feet_and_refuse_typing_errors() {
        assert_eq!(metres("12 m"), Some(12.0));
        assert_eq!(metres("553.33"), Some(553.33));
        assert!((metres("40'6\"").unwrap() - 12.3444).abs() < 1e-9);
        assert!((metres("10 ft").unwrap() - 3.048).abs() < 1e-9);
        for raw in ["", "-3", "tall", "12000", "0", "NaN"] {
            assert_eq!(metres(raw), None, "{raw}");
        }
    }

    fn floor_top_roof(own: &[(&str, &str)], building: &[(&str, &str)]) -> [f64; 3] {
        let heights = heights(&tags(own), &tags(building));
        [heights.floor, heights.top, heights.roof]
    }

    #[test]
    fn a_part_takes_its_height_from_its_tags_then_its_building() {
        assert_eq!(floor_top_roof(&[], &[]), [0.0, 3.0, 0.0]);
        assert_eq!(
            floor_top_roof(&[("building:levels", "4")], &[]),
            [0.0, 12.0, 0.0]
        );
        assert_eq!(
            floor_top_roof(&[("height", "20"), ("building:levels", "4")], &[]),
            [0.0, 20.0, 0.0]
        );
        let raised = [("min_height", "10")];
        assert_eq!(
            floor_top_roof(&raised, &[("height", "60")]),
            [10.0, 60.0, 0.0]
        );
        assert_eq!(floor_top_roof(&raised, &[]), [10.0, 13.0, 0.0]);
        assert_eq!(
            floor_top_roof(
                &[("building:levels", "5"), ("building:min_level", "2")],
                &[]
            ),
            [6.0, 15.0, 0.0]
        );
    }

    #[test]
    fn a_tagged_height_includes_the_roof_and_levels_do_not() {
        let gabled = |tag| [("roof:shape", "gabled"), ("roof:height", "2"), tag];
        assert_eq!(
            floor_top_roof(&gabled(("height", "10")), &[]),
            [0.0, 10.0, 2.0]
        );
        assert_eq!(
            floor_top_roof(&gabled(("building:levels", "3")), &[]),
            [0.0, 11.0, 2.0]
        );
        let spire = [
            ("roof:shape", "pyramidal"),
            ("height", "30"),
            ("roof:height", "40"),
        ];
        assert_eq!(floor_top_roof(&spire, &[]), [0.0, 30.0, 30.0]);
    }

    #[test]
    fn roof_directions_are_compass_points_or_degrees() {
        assert_eq!(bearing("SSW"), Some(202.5));
        assert_eq!(bearing("e"), Some(90.0));
        assert_eq!(bearing("135"), Some(135.0));
        assert_eq!(bearing("across"), None);
    }

    fn mesh_of(building: Building) -> GlbMesh {
        let buildings = [building];
        let centre = geodetic_to_ecef(46.0025f64.to_radians(), 7.0045f64.to_radians(), 0.0);
        features_mesh(&features(&buildings, &[100.0]), centre)
    }

    fn whole(outline: AreaElement) -> Building {
        Building {
            outline,
            outline_is_drawn: true,
            parts: Vec::new(),
        }
    }

    fn colour_column(mesh: &GlbMesh) -> Vec<Option<String>> {
        let property = mesh
            .metadata
            .as_ref()
            .unwrap()
            .properties
            .iter()
            .find(|property| property.name == "cesium#color")
            .unwrap();
        let MetadataValues::OptionalString(values) = &property.values else {
            panic!("cesium#color is text");
        };
        values.clone()
    }

    #[test]
    fn a_roof_of_another_colour_moves_both_colours_to_the_vertices() {
        let one = mesh_of(whole(block(1, &[("building:colour", "Red")])));
        assert_eq!(colour_column(&one), [Some("#ff0000".to_string())]);
        assert!(one.colors.is_none());

        let wrong = mesh_of(whole(block(1, &[("building:colour", "brickish")])));
        assert_eq!(colour_column(&wrong), [None]);

        let two = mesh_of(whole(block(
            1,
            &[("building:colour", "red"), ("roof:colour", "#0000ff")],
        )));
        assert_eq!(colour_column(&two), [None]);
        let colours = two.colors.unwrap();
        // two roof triangles and four walls of two
        let count = |colour: [u8; 4]| colours.iter().filter(|&&other| other == colour).count();
        assert_eq!(count([0, 0, 255, 255]), 6);
        assert_eq!(count([255, 0, 0, 255]), 24);
    }

    #[test]
    fn walls_face_out_and_roofs_face_up() {
        let mesh = mesh_of(whole(block(1, &[("height", "10")])));
        let y_up_to_z_up = |[x, y, z]: [f32; 3]| [f64::from(x), -f64::from(z), f64::from(y)];
        let (latitude, longitude) = (46.0025f64.to_radians(), 7.0045f64.to_radians());
        let up = [
            latitude.cos() * longitude.cos(),
            latitude.cos() * longitude.sin(),
            latitude.sin(),
        ];
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let normals = mesh.normals.as_ref().unwrap();
        let mut roof_vertices = 0;
        for (position, normal) in mesh.positions.iter().zip(normals) {
            let normal = y_up_to_z_up(*normal);
            // the origin of the positions is on the ellipsoid under the building's middle
            let height = dot(y_up_to_z_up(*position), up);
            let outward = [0, 1, 2].map(|axis| y_up_to_z_up(*position)[axis] - up[axis] * height);
            if dot(normal, up) > 0.99 {
                assert!((height - 110.0).abs() < 0.1, "a roof at {height}");
                roof_vertices += 1;
            } else {
                assert!(dot(normal, outward) > 0.0, "a wall faces into the building");
            }
        }
        assert_eq!(roof_vertices, 6);
    }
}
